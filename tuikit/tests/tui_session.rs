//! The terminal editor, end to end.
//!
//! The real editor session runs on a machine resolved against the real test
//! cartridge's caps and draws every frame into a headless display. The test
//! reads the frames the way a person reads the screen, presses keys the way a
//! person does, and checks what the session hands back and what it wrote
//! against what the edits must have made.

#[path = "../../tests/support/mod.rs"]
mod support;

use std::sync::Arc;
use std::time::Duration;

use capdag::orchestrator::{ResolvedNotation, RunInputs};
use capdag_tuikit::tui::app::edit::{edit_session_on, CatalogCap, EditorOutcome, EditorSpec};
use capdag_tuikit::tui::app::{HeadlessDisplay, TuiSettings};
use capdag_tuikit::tui::theme::{Appearance, ColorDepth, GlyphSet};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use support::{testcartridge_caps, testcartridge_registry};

const TAG: &str = "tui-session";
const SAY: &str = r#"cap:in="media:void";test-dag-say;out="media:dag-said;enc=utf8""#;
const WORDS: &str = r#"cap:in="media:enc=utf8";test-dag-words;out="media:dag-word;enc=utf8""#;

/// The test cartridge's registry, with a media definition for every type its
/// caps take and give — what the fabric holds for a published cap, and what
/// the editor names each node by.
fn registry() -> Arc<capdag::FabricRegistry> {
    let registry = testcartridge_registry(TAG, Vec::new());
    for cap in testcartridge_caps(TAG) {
        for urn in [cap.urn.in_spec().to_string(), cap.urn.out_spec().to_string()] {
            if registry.get_cached_media_def(&urn).is_ok() {
                continue;
            }
            registry.insert_cached_media_def_for_test(capdag::StoredMediaDef {
                version: 0,
                urn: urn.clone(),
                media_type: "application/octet-stream".to_string(),
                title: urn.trim_start_matches("media:").to_string(),
                profile_uri: None,
                schema: None,
                description: None,
                documentation: None,
                dims: Vec::new(),
                validation: None,
                metadata: None,
                extensions: Vec::new(),
            }).expect("the registry cache holds the test media def");
        }
    }
    registry
}

fn text_of(buffer: &ratatui::buffer::Buffer) -> String {
    capdag_tuikit::tui::canvas::to_text(buffer, false)
}

fn key(code: KeyCode) -> std::io::Result<Event> {
    Ok(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)))
}

/// Press keys, read the screen: wait until the last frame says `wanted`.
async fn screen_until(
    frames: &std::sync::Arc<std::sync::Mutex<ratatui::buffer::Buffer>>,
    wanted: impl Fn(&str) -> bool,
    what: &str,
) -> String {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let screen = text_of(&frames.lock().unwrap());
        if wanted(&screen) {
            return screen;
        }
        assert!(tokio::time::Instant::now() < deadline, "the editor never showed {what}:\n{screen}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn ctrl(c: char) -> std::io::Result<Event> {
    Ok(Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)))
}

// TEST13064: the editor commits an edit only once the machine it makes
// resolves, rolls back one that does not — the committed machine, the file
// and the history untouched — undoes and redoes, and saves the committed
// machine to the file. A step added after the last node reads that node, and
// the saved machine resolves with three steps.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test13064_editor_commits_resolvable_edits_and_rolls_back_the_rest() {
    let registry = registry();
    let catalog = CatalogCap::from_registry(&registry).await.expect("the registry's caps are read");
    let notation = format!("[say {SAY}]\n[words {WORDS}]\n[(text=\"hello brave world\") -> say -> s]\n[s -> words -> w]\n");
    let work = tempfile::TempDir::new().unwrap();
    let path = work.path().join("words.machine");
    std::fs::write(&path, &notation).unwrap();
    let spec = EditorSpec {
        path: path.clone(),
        text: notation.clone(),
        read_only: false,
        registry: registry.clone(),
        machines: Arc::new(capdag::NoMachineSource),
        machine_id: None,
        catalog,
        inputs_given: false,
    };
    let settings = TuiSettings {
        appearance: Appearance::Dark,
        glyphs: GlyphSet::Unicode,
        depth: ColorDepth::None,
    };
    let mut display = HeadlessDisplay::new(160, 45);
    let frames = display.frames();
    let (keys, input) = tokio::sync::mpsc::unbounded_channel::<std::io::Result<Event>>();
    let input = Box::pin(futures_util::stream::unfold(input, |mut rx| async move {
        rx.recv().await.map(|event| (event, rx))
    }));
    let session = edit_session_on(&mut display, input, spec, settings);
    tokio::pin!(session);

    let script = async {
        screen_until(&frames, |s| s.contains(" resolves · 2 steps"), "the machine resolving").await;
        // Focus the machine's output: the node no step reads.
        let mut focused = false;
        for _ in 0..8 {
            keys.send(key(KeyCode::Tab)).unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
            if text_of(&frames.lock().unwrap()).contains("An output of the machine") {
                focused = true;
                break;
            }
        }
        assert!(focused, "tab reaches the output node");
        // A step after it, chosen by name from the caps that take what it holds.
        keys.send(key(KeyCode::Char('a'))).unwrap();
        for c in "shout".chars() {
            keys.send(key(KeyCode::Char(c))).unwrap();
        }
        keys.send(key(KeyCode::Enter)).unwrap();
        let screen = screen_until(&frames, |s| s.contains(" resolves · 3 steps"), "the added step").await;
        assert!(screen.contains("words.machine ●"), "the change is not saved yet:\n{screen}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), notation, "nothing is written before saving");

        keys.send(key(KeyCode::Char('u'))).unwrap();
        screen_until(&frames, |s| s.contains(" resolves · 2 steps"), "the undone step").await;
        keys.send(key(KeyCode::Char('U'))).unwrap();
        screen_until(&frames, |s| s.contains(" resolves · 3 steps"), "the redone step").await;
        keys.send(ctrl('s')).unwrap();
        screen_until(&frames, |s| s.contains("Saved "), "the save").await;

        // Source that parses but names a cap no header declares: rolled back.
        keys.send(key(KeyCode::Char('e'))).unwrap();
        keys.send(key(KeyCode::PageDown)).unwrap();
        keys.send(key(KeyCode::End)).unwrap();
        for c in "[w -> nosuch -> z]".chars() {
            keys.send(key(KeyCode::Char(c))).unwrap();
        }
        keys.send(ctrl('s')).unwrap();
        let screen = screen_until(&frames, |s| s.contains("Not applied"), "the rolled-back source").await;
        assert!(screen.contains(" source not applied · 3 steps"), "the committed machine stands:\n{screen}");
        keys.send(key(KeyCode::Esc)).unwrap();
        keys.send(key(KeyCode::Char('q'))).unwrap();
        screen_until(&frames, |s| s.contains("The source has changes not applied."), "the quit question").await;
        keys.send(key(KeyCode::Char('y'))).unwrap();
    };
    let outcome = tokio::select! {
        () = script => tokio::time::timeout(Duration::from_secs(10), &mut session).await.expect("quitting ends the editor"),
        outcome = &mut session => panic!("the editor ended before the script did: {outcome:?}"),
    };
    assert_eq!(outcome.expect("the editor ends without a fault"), EditorOutcome::Closed { saved: true });

    let saved = std::fs::read_to_string(&path).unwrap();
    assert!(!saved.contains("nosuch"), "the rolled-back source never reaches the file:\n{saved}");
    let resolved = ResolvedNotation::resolve(&saved, registry.clone())
        .await
        .unwrap_or_else(|e| panic!("the saved machine resolves: {e}\n{saved}"));
    let plan = resolved.plan(0, &RunInputs::default()).await.expect("the saved machine plans");
    let steps: Vec<String> = plan
        .plan
        .nodes
        .values()
        .filter_map(|node| match &node.node_type {
            capdag::planner::ExecutionNodeType::Cap { cap_urn, .. } => Some(cap_urn.to_string()),
            _ => None,
        })
        .collect();
    assert_eq!(steps.len(), 3, "say, words and the added shout:\n{saved}");
    assert!(
        steps.iter().any(|urn| urn.contains("test-dag-shout")),
        "the added step is the shout chosen:\n{saved}"
    );
    assert!(
        saved.contains("w -> ") && saved.contains("shout"),
        "the shout reads the node it was added after:\n{saved}"
    );
}

// --- the keys the editor and the viewer show ---------------------------------

const SHOUT: &str = r#"cap:in="media:enc=utf8";test-dag-shout;out="media:dag-shout;enc=utf8""#;

/// say (a constant) → words: the first step reads no node, the second reads one.
fn two_steps() -> String {
    format!("[say {SAY}]\n[words {WORDS}]\n[(text=\"hello brave world\") -> say -> s]\n[s -> words -> w]\n")
}

/// One step, reading the machine's input.
fn one_step() -> String {
    format!("[words {WORDS}]\n[doc -> words -> w]\n")
}

/// An input shouted twice over: a step before, one between and one after.
fn chain() -> String {
    format!("[words {WORDS}]\n[shout {SHOUT}]\n[doc -> shout -> a]\n[a -> shout -> b]\n[b -> words -> w]\n")
}

/// The editor, or the viewer, open on a machine.
struct Open {
    keys: tokio::sync::mpsc::UnboundedSender<std::io::Result<Event>>,
    frames: Arc<std::sync::Mutex<ratatui::buffer::Buffer>>,
    session: tokio::task::JoinHandle<EditorOutcome>,
    _work: tempfile::TempDir,
}

/// How a machine is opened.
#[derive(Clone)]
struct Opening {
    /// `None`: a file that is not there yet.
    text: Option<String>,
    read_only: bool,
    inputs_given: bool,
    size: (u16, u16),
}

impl Opening {
    fn edit(text: String) -> Self {
        Opening { text: Some(text), read_only: false, inputs_given: false, size: (240, 45) }
    }

    fn new_file() -> Self {
        Opening { text: None, ..Self::edit(String::new()) }
    }

    fn view(text: String) -> Self {
        Opening { read_only: true, ..Self::edit(text) }
    }

    async fn open(&self, registry: &Arc<capdag::FabricRegistry>) -> Open {
        let catalog = CatalogCap::from_registry(registry).await.expect("the registry's caps are read");
        let work = tempfile::TempDir::new().unwrap();
        let path = work.path().join("m.machine");
        if let Some(text) = &self.text {
            std::fs::write(&path, text).unwrap();
        }
        let spec = EditorSpec {
            path,
            text: self.text.clone().unwrap_or_default(),
            read_only: self.read_only,
            registry: registry.clone(),
            machines: Arc::new(capdag::NoMachineSource),
            machine_id: None,
            catalog,
            inputs_given: self.inputs_given,
        };
        let settings = TuiSettings { appearance: Appearance::Dark, glyphs: GlyphSet::Unicode, depth: ColorDepth::None };
        let mut display = HeadlessDisplay::new(self.size.0, self.size.1);
        let frames = display.frames();
        let (keys, input) = tokio::sync::mpsc::unbounded_channel::<std::io::Result<Event>>();
        let session = tokio::spawn(async move {
            let input = Box::pin(futures_util::stream::unfold(input, |mut rx| async move {
                rx.recv().await.map(|event| (event, rx))
            }));
            edit_session_on(&mut display, input, spec, settings).await.expect("the editor ends without a fault")
        });
        let open = Open { keys, frames, session, _work: work };
        open.until(|s| s.contains(" capdag "), "the editor").await;
        open.still().await;
        open
    }
}

/// The key a footer names: `^S`, `esc`, `a`, `←`.
fn named_key(name: &str) -> std::io::Result<Event> {
    match name {
        "←" => key(KeyCode::Left),
        "→" => key(KeyCode::Right),
        "↑" => key(KeyCode::Up),
        "↓" => key(KeyCode::Down),
        "esc" => key(KeyCode::Esc),
        "enter" => key(KeyCode::Enter),
        "tab" => key(KeyCode::Tab),
        // A blank: the source is changed, and the machine it writes is not.
        "type" => key(KeyCode::Char(' ')),
        _ => match name.strip_prefix('^') {
            Some(c) => ctrl(c.to_ascii_lowercase().chars().next().unwrap()),
            None => key(KeyCode::Char(name.chars().next().unwrap())),
        },
    }
}

impl Open {
    fn screen(&self) -> String {
        text_of(&self.frames.lock().unwrap())
    }

    /// The cells above the footer, each with its style: where the cursor is
    /// and what is selected are in the styles alone.
    fn above_footer(&self) -> Vec<ratatui::buffer::Cell> {
        let frame = self.frames.lock().unwrap();
        frame.content[..frame.content.len() - frame.area.width as usize].to_vec()
    }

    async fn until(&self, wanted: impl Fn(&str) -> bool, what: &str) -> String {
        screen_until(&self.frames, wanted, what).await
    }

    /// The screen once it has stopped changing.
    async fn still(&self) -> String {
        let mut last = self.screen();
        let mut since = tokio::time::Instant::now();
        while since.elapsed() < Duration::from_millis(80) {
            tokio::time::sleep(Duration::from_millis(10)).await;
            let now = self.screen();
            if now != last || now.contains("checking…") {
                last = now;
                since = tokio::time::Instant::now();
            }
        }
        last
    }

    /// Press a key, and wait for what is above the footer to change, the
    /// session to end or the file to be saved: whether one of them came.
    async fn acted(&self, name: &str) -> bool {
        self.still().await;
        let before = self.above_footer();
        self.keys.send(named_key(name)).unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            if self.session.is_finished() || self.above_footer() != before || self.screen().contains("Saved ") {
                // A change that is checked shows that first, and what came of
                // it once it is: not applied, the screen is as it was.
                self.still().await;
                return self.session.is_finished()
                    || self.above_footer() != before
                    || self.screen().contains("Saved ");
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn press(&self, names: &[&str]) -> String {
        for name in names {
            self.acted(name).await;
        }
        self.screen()
    }

    /// Focus what the inspector describes with `says`.
    async fn focus(&self, says: &str) -> String {
        for _ in 0..12 {
            let screen = self.press(&["tab"]).await;
            if screen.contains(says) {
                return screen;
            }
        }
        panic!("tab never focuses '{says}':\n{}", self.screen());
    }

    /// The footer's keys, once no message covers them: each with what it does.
    async fn footer(&self) -> Vec<(Vec<String>, String)> {
        let screen = self
            .until(|s| hints(s).is_some(), "a footer of keys")
            .await;
        hints(&screen).unwrap()
    }

    /// Whether the footer shows `name` as a key now.
    async fn shows(&self, name: &str) -> bool {
        self.still().await;
        self.footer().await.iter().any(|(keys, _)| keys.iter().any(|k| k == name))
    }

    /// Whether the footer comes to show `name` as a key: what an edit would
    /// make is found out after the state it is offered in is drawn.
    async fn comes_to_show(&self, name: &str) -> bool {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while !self.shows(name).await {
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
        }
        true
    }
}

/// The last row of a screen, as keys and what each does; `None` when it is a
/// message.
fn hints(screen: &str) -> Option<Vec<(Vec<String>, String)>> {
    let row = screen.trim_end_matches('\n').lines().last()?.trim();
    let mut out = Vec::new();
    for hint in row.split(" · ") {
        let hint = hint.replacen(". , ", ".|, ", 1);
        let (keys, does) = hint.split_once(' ')?;
        let keys: Vec<String> = if keys.chars().all(|c| "←↑↓→".contains(c)) {
            keys.chars().map(String::from).collect()
        } else {
            keys.split(['/', '|']).map(String::from).collect()
        };
        let known = |k: &String| {
            k.chars().count() == 1 || (k.starts_with('^') && k.chars().count() == 2) || ["esc", "enter", "tab", "type"].contains(&k.as_str())
        };
        if !keys.iter().all(known) {
            return None;
        }
        out.push((keys, does.to_string()));
    }
    Some(out)
}

/// What brings the editor to a state: keys pressed, or a thing focused.
#[derive(Clone, Copy)]
enum To {
    Press(&'static str),
    Focus(&'static str),
}

/// What the inspector says of the focused step: only of a step has it sources.
const A_STEP: &str = "Sources";
const INPUT: &str = "An input of the machine";
const OUTPUT: &str = "An output of the machine";

async fn brought(opening: &Opening, to: &[To], registry: &Arc<capdag::FabricRegistry>) -> Open {
    let open = opening.open(registry).await;
    for step in to {
        match step {
            To::Press(name) => {
                open.press(&[name]).await;
            }
            To::Focus(says) => {
                open.focus(says).await;
            }
        }
    }
    open
}

// TEST24610: every key the footer shows does something when it is pressed: in
// each of the states the editor and the viewer are in, each key its footer
// names, pressed in that state, changes what is above the footer, saves the
// file, or ends the session.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test24610_every_key_the_footer_shows_does_something() {
    use To::{Focus, Press};
    let registry = registry();
    let given = |opening: Opening| Opening { inputs_given: true, ..opening };
    let states: Vec<(&str, Opening, Vec<To>)> = vec![
        ("nothing focused", Opening::edit(two_steps()), vec![]),
        ("an empty machine", Opening::new_file(), vec![]),
        ("the output focused", Opening::edit(two_steps()), vec![Focus(OUTPUT)]),
        ("the input focused", Opening::edit(one_step()), vec![Focus(INPUT)]),
        ("a machine's only step focused", Opening::edit(one_step()), vec![Focus(A_STEP)]),
        ("a step that reads a constant", Opening::edit(two_steps()), vec![Focus("test-dag-say")]),
        ("a step between others", given(Opening::edit(chain())), vec![Focus("Made by"), Focus(A_STEP)]),
        ("after a change", Opening::edit(chain()), vec![Focus(A_STEP), Press("d")]),
        ("after an undo", Opening::edit(chain()), vec![Focus(A_STEP), Press("d"), Press("u")]),
        ("the source in use", Opening::edit(two_steps()), vec![Press("e")]),
        // Without colour the step the cursor is in is reversed, as the cursor is.
        ("in a step's text", Opening::edit(two_steps()), vec![Press("e"), Press("↓"), Press("↓"), Press("→")]),
        ("the source changed", Opening::edit(two_steps()), vec![Press("e"), Press("type")]),
        ("the source changed, the graph in use", Opening::edit(two_steps()), vec![Press("e"), Press("type"), Press("esc")]),
        ("choosing a cap", Opening::edit(two_steps()), vec![Press("A")]),
        ("naming a node", Opening::edit(one_step()), vec![Focus(A_STEP), Press("o")]),
        ("naming a node, completed", Opening::edit(chain()), vec![Focus(A_STEP), Press("N"), Press("tab")]),
        ("the commands", Opening::edit(two_steps()), vec![Press(":")]),
        ("the most detail", Opening::edit(one_step()), vec![Press("+"), Press("+"), Press("+")]),
        ("the least detail", Opening::edit(one_step()), vec![Press("-"), Press("-"), Press("-"), Press("-")]),
        ("a view", Opening::view(two_steps()), vec![]),
        ("a view given inputs", given(Opening::view(one_step())), vec![Focus(A_STEP)]),
        ("a view of an empty machine", Opening::view(String::new()), vec![]),
        ("a view's source", Opening::view(two_steps()), vec![Press("e")]),
    ];
    let mut checks = tokio::task::JoinSet::new();
    // A few sessions at a time: each waits for its screen to stand still.
    let turns = Arc::new(tokio::sync::Semaphore::new(8));
    for (state, opening, to) in states {
        let (registry, turns) = (registry.clone(), turns.clone());
        checks.spawn(async move {
            let shown = {
                let _turn = turns.acquire().await.unwrap();
                brought(&opening, &to, &registry).await.footer().await
            };
            let mut each = Vec::new();
            for (keys, does) in shown {
                each.extend(keys.into_iter().map(|key| (key, does.clone())));
            }
            let mut idle = Vec::new();
            for (name, does) in &each {
                let _turn = turns.acquire().await.unwrap();
                let open = brought(&opening, &to, &registry).await;
                let acted = open.acted(&name).await;
                if !acted {
                    let said = open.screen().trim_end_matches('\n').lines().last().unwrap_or("").trim().to_string();
                    idle.push(format!("{state}: '{name} {does}' does nothing (the footer then: {said})"));
                }
            }
            idle
        });
    }
    let mut idle: Vec<String> = Vec::new();
    while let Some(found) = checks.join_next().await {
        idle.extend(found.expect("a state is checked"));
    }
    idle.sort();
    assert!(idle.is_empty(), "keys shown that do nothing:\n{}", idle.join("\n"));
}

// TEST24611: each key of the graph's footer has a state it does not apply in,
// where the footer does not show it, and one it applies in, where it does.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test24611_a_key_that_does_not_apply_is_not_shown() {
    use To::{Focus, Press};
    let registry = registry();
    let given = |opening: Opening| Opening { inputs_given: true, ..opening };
    let edit = || Opening::edit(two_steps());
    let step = || vec![Focus("Made by"), Focus(A_STEP)];
    let cases: Vec<(&str, (Opening, Vec<To>), (Opening, Vec<To>))> = vec![
        // key, where it applies, where it does not
        ("a", (edit(), vec![Focus(OUTPUT)]), (edit(), vec![])),
        ("A", (edit(), vec![]), (Opening::view(two_steps()), vec![])),
        ("d", (Opening::edit(chain()), step()), (edit(), vec![Focus("test-dag-say")])),
        ("r", (edit(), vec![Focus(A_STEP)]), (edit(), vec![Focus(OUTPUT)])),
        ("i", (Opening::edit(chain()), step()), (edit(), vec![Focus("test-dag-say")])),
        ("s", (Opening::edit(chain()), step()), (edit(), vec![Focus("test-dag-say")])),
        ("o", (edit(), vec![Focus(A_STEP)]), (edit(), vec![])),
        ("u", (Opening::edit(chain()), vec![Focus(A_STEP), Press("d")]), (Opening::edit(chain()), vec![])),
        ("U", (Opening::edit(chain()), vec![Focus(A_STEP), Press("d"), Press("u")]), (Opening::edit(chain()), vec![Focus(A_STEP), Press("d")])),
        ("^S", (Opening::edit(chain()), vec![Focus(A_STEP), Press("d")]), (Opening::edit(chain()), vec![])),
        ("x", (given(Opening::edit(one_step())), vec![]), (Opening::edit(one_step()), vec![])),
        ("←", (edit(), vec![Focus(OUTPUT)]), (Opening::new_file(), vec![])),
        ("→", (edit(), vec![]), (edit(), vec![Focus(OUTPUT)])),
        ("+", (edit(), vec![Press("-"), Press("-")]), (Opening::new_file(), vec![])),
        ("-", (edit(), vec![]), (edit(), vec![Press("-"), Press("-"), Press("-"), Press("-")])),
        ("f", (edit(), vec![Press("-")]), (edit(), vec![])),
        ("e", (edit(), vec![]), (edit(), vec![Press("e")])),
        (":", (edit(), vec![]), (edit(), vec![Press("e")])),
        ("?", (edit(), vec![]), (edit(), vec![Press(":")])),
        ("q", (edit(), vec![]), (edit(), vec![Press("A")])),
    ];
    let mut wrong = Vec::new();
    for (name, applies, does_not) in cases {
        let (shown, hidden) = tokio::join!(
            async { brought(&applies.0, &applies.1, &registry).await.comes_to_show(name).await },
            async { brought(&does_not.0, &does_not.1, &registry).await.shows(name).await },
        );
        if !shown {
            wrong.push(format!("'{name}' is not shown where it applies"));
        }
        if hidden {
            wrong.push(format!("'{name}' is shown where it does not apply"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

// TEST24612: the key the source's footer names for hiding it hides it, in the
// editor, where a letter is typed into the source, and in the viewer, where
// none is.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test24612_the_key_shown_to_hide_the_source_hides_it() {
    let registry = registry();
    for opening in [Opening::edit(two_steps()), Opening::view(two_steps())] {
        let open = opening.open(&registry).await;
        let source = open.press(&["e"]).await;
        assert!(source.contains("-> words -> w"), "e shows the source:\n{source}");
        let footer = open.footer().await;
        let (keys, _) = footer.iter().find(|(_, does)| does == "hide").expect("the footer names a key that hides the source");
        let after = open.press(&[&keys[0]]).await;
        assert!(!after.contains("-> words -> w"), "'{}' hides the source (view: {}):\n{after}", keys[0], opening.read_only);
        assert!(after.contains(" resolves · 2 steps"), "and changes nothing:\n{after}");
    }
}

// TEST24613: a machine's last step can be taken away, and a new machine's
// first step undone: the machine is then empty, as a new one is, and a step is
// added to it again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test24613_a_machine_can_be_emptied_by_an_edit_and_by_an_undo() {
    let registry = registry();
    let open = Opening::edit(one_step()).open(&registry).await;
    open.focus(A_STEP).await;
    let emptied = open.press(&["d"]).await;
    assert!(emptied.contains("An empty machine. A adds a step."), "d takes the only step away:\n{emptied}");
    let back = open.press(&["u"]).await;
    assert!(back.contains(" resolves · 1 steps"), "and u brings it back:\n{back}");

    let open = Opening::new_file().open(&registry).await;
    let added = open.press(&["A", "enter"]).await;
    assert!(added.contains(" resolves · 1 steps"), "a step is added:\n{added}");
    let undone = open.press(&["u"]).await;
    assert!(undone.contains("An empty machine. A adds a step."), "its undo empties the machine:\n{undone}");
}

// TEST24614: on a narrow terminal the footer holds whole keys only, and still
// names the card of keys and the way out.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test24614_a_narrow_footer_keeps_the_way_out() {
    let registry = registry();
    let open = Opening { size: (60, 20), ..Opening::edit(chain()) }.open(&registry).await;
    let row = open.screen().trim_end_matches('\n').lines().last().unwrap().trim().to_string();
    assert!(row.ends_with("? keys · q quit"), "{row}");
    assert!(!row.contains('…'), "no key is cut short: {row}");
}

// TEST24615: the commands and the card of keys offer only what acts too: a
// view's name nothing that changes the machine, and an editor's nothing that
// needs a step while none is focused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test24615_the_commands_and_the_card_offer_only_what_acts() {
    let registry = registry();
    let view = Opening::view(two_steps());
    let commands = view.open(&registry).await.press(&[":"]).await;
    assert!(commands.contains("Show or hide the source") && commands.contains("Quit"), "{commands}");
    for edit in ["Undo", "Save", "Add an independent step", "Delete the step", "Discard"] {
        assert!(!commands.contains(edit), "a view offers '{edit}':\n{commands}");
    }
    let card = view.open(&registry).await.press(&["?"]).await;
    assert!(card.contains("q quit"), "{card}");
    for edit in ["undo", "save", "an independent step", "replace the cap"] {
        assert!(!card.contains(edit), "a view's card names '{edit}':\n{card}");
    }

    let edit = Opening::edit(two_steps());
    let commands = edit.open(&registry).await.press(&[":"]).await;
    assert!(commands.contains("Add an independent step"), "{commands}");
    assert!(!commands.contains("Replace the step's cap"), "no step is focused:\n{commands}");
    let open = edit.open(&registry).await;
    open.focus(A_STEP).await;
    let commands = open.press(&[":"]).await;
    assert!(commands.contains("Replace the step's cap"), "a step is focused:\n{commands}");
}
