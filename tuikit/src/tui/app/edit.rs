//! The machine editor: a machine's notation, drawn and edited structurally,
//! with its source beside it.
//!
//! Every structural edit is a transaction, as in the desktop's editor: it is
//! applied to a copy of the draft ([`MachineDraft`]), written back as
//! notation, and resolved against the fabric. A draft that resolves is
//! committed — onto the undo history, into the picture — and one that does
//! not is rolled back exactly, its diagnostic shown. Nothing partial, nothing
//! silent. The source pane edits the text directly; applying it is one
//! transaction too. Saving writes the file atomically.
//!
//! What a key would do in the state the editor is in is asked in one place
//! ([`Editor::acts`]): the footer, the card of keys and the command palette
//! show a key only when it says the key does something, and a key pressed that
//! does nothing says why by the same rule ([`Editor::refusal`]). An edit made
//! by one press is resolved ahead of the press, so one the fabric would refuse
//! is known not to act before it is offered.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use futures_util::StreamExt;
use ratatui::layout::{Constraint, Layout as Split, Margin, Rect as Area};
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Widget, Wrap};
use ratatui::Frame;
use tokio::sync::mpsc;

use capdag::machine::syntax::{parse_syntax, SyntaxStatementKind, SyntaxValue};
use capdag::orchestrator::ResolvedNotation;
use crate::tui::app::graph::{GraphAction, GraphView};
use crate::tui::app::palette::{Command, Palette, PaletteResult};
use crate::tui::app::source::SourceBuffer;
use crate::tui::app::{too_small, Display, Tui, TuiError, TuiSettings};
use crate::tui::layout::LayoutError;
use crate::tui::edit::{CapChoice, DraftHeader, DraftValue, EditError, MachineDraft};
use crate::tui::scene::{machine_scene, DraftCap, DraftInfo, Scene, SceneError};
use crate::tui::text;
use crate::tui::theme::{Theme, Tone};
use capdag::{AliasTargetKind, CapUrn, FabricRegistry, MachineSource, MediaUrn};

/// A cap the palette offers.
#[derive(Debug, Clone)]
pub struct CatalogCap {
    /// Canonical.
    pub urn: String,
    pub title: String,
    /// The fabric alias a person names it by, when it has one.
    pub alias: Option<String>,
    /// What its main input takes.
    pub input: MediaUrn,
}

impl CatalogCap {
    /// Every cap of the fabric, as the palette offers them.
    pub async fn from_registry(registry: &FabricRegistry) -> Result<Vec<CatalogCap>, String> {
        let caps = registry
            .manifest_caps()
            .await
            .map_err(|e| format!("the fabric's caps cannot be read: {e}"))?;
        let mut out = Vec::with_capacity(caps.len());
        for cap in caps {
            let input = MediaUrn::from_string(cap.urn.in_spec())
                .map_err(|e| format!("cap '{}' takes an invalid media URN: {e}", cap.urn))?;
            let urn = cap.urn.to_string();
            out.push(CatalogCap {
                alias: registry
                    .display_alias_for_urn(&urn)
                    .map_err(|e| format!("the alias of cap '{urn}' cannot be read: {e}"))?,
                urn,
                title: cap.title.clone(),
                input,
            });
        }
        out.sort_by(|a, b| a.title.cmp(&b.title).then_with(|| a.urn.cmp(&b.urn)));
        Ok(out)
    }
}

/// What the editor is given.
pub struct EditorSpec {
    pub path: PathBuf,
    /// The file's text; empty for a machine not written yet.
    pub text: String,
    /// `view`: nothing is changed or saved.
    pub read_only: bool,
    pub registry: Arc<FabricRegistry>,
    /// Where the machines it includes are read from, and its own id there.
    pub machines: Arc<dyn MachineSource>,
    pub machine_id: Option<String>,
    pub catalog: Vec<CatalogCap>,
    /// Whether the command line gave inputs to run the machine on: a
    /// machine with inputs runs from the editor only when it did.
    pub inputs_given: bool,
}

/// How the editor ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditorOutcome {
    /// Closed; `saved` when the file was written at least once.
    Closed { saved: bool },
    /// Asked to run (after saving, when editing): the notation to run.
    Run(String),
}

/// What resolving `text` says of it: what each node holds, which cap each
/// step runs. A text of no steps is an empty machine: a start, with nothing to
/// resolve. An error is the resolver's diagnostic, said as it said it.
async fn resolve(
    text: &str,
    registry: Arc<FabricRegistry>,
    machines: &dyn MachineSource,
    machine_id: Option<&str>,
    catalog: &[CatalogCap],
) -> Result<DraftInfo, String> {
    let draft = MachineDraft::parse(text).map_err(|e| e.to_string())?;
    if draft.wirings.is_empty() {
        return Ok(DraftInfo::default());
    }
    let resolved = ResolvedNotation::resolve_from(text, registry.clone(), machines, machine_id)
        .await
        .map_err(|e| e.to_string())?;
    let payload = resolved.render_payload_json().map_err(|e| e.to_string())?;
    let payload: serde_json::Value = serde_json::from_str(&payload)
        .map_err(|e| format!("the machine's render payload is not JSON: {e}"))?;
    let mut info = DraftInfo::default();
    for strand in payload["strands"].as_array().into_iter().flatten() {
        for node in strand["nodes"].as_array().into_iter().flatten() {
            let (Some(name), Some(urn), Some(title)) = (node["name"].as_str(), node["urn"].as_str(), node["title"].as_str())
            else {
                return Err(format!("the machine's render payload has a node without a name, type or title: {node}"));
            };
            let urn = MediaUrn::from_string(urn).map_err(|e| format!("node '{name}' holds an invalid media URN: {e}"))?;
            info.media_of.insert(name.to_string(), (urn, title.to_string()));
        }
    }
    info.caps = step_caps(&draft, &registry, catalog).await;
    Ok(info)
}

/// The cap each step of `draft` runs, by the name it runs it by, each found
/// on its own — so a draft that does not resolve as a whole still shows which
/// of its steps name a cap and which name nothing. A header names its cap; any
/// other name is the fabric's alias for one, or names nothing.
async fn step_caps(draft: &MachineDraft, registry: &FabricRegistry, catalog: &[CatalogCap]) -> HashMap<String, DraftCap> {
    let mut caps = HashMap::new();
    for wiring in &draft.wirings {
        let name = &wiring.cap_alias;
        if caps.contains_key(name) {
            continue;
        }
        let urn = match draft.headers.iter().find(|h| h.alias() == name) {
            Some(DraftHeader::Cap { cap_urn, .. }) => match CapUrn::from_string(cap_urn) {
                Ok(urn) => urn.to_string(),
                Err(_) => continue,
            },
            Some(DraftHeader::Machine { .. }) => continue,
            None => match registry.resolve_alias_typed(name, Some(AliasTargetKind::Cap)).await {
                Ok(urn) => urn,
                Err(_) => continue,
            },
        };
        let known = catalog.iter().find(|c| c.urn == urn);
        caps.insert(
            name.clone(),
            DraftCap {
                title: known.map_or_else(|| name.clone(), |c| c.title.clone()),
                alias: known.and_then(|c| c.alias.clone()).unwrap_or_else(|| name.clone()),
                urn,
            },
        );
    }
    caps
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pane {
    Graph,
    Source,
}

/// What has focus in the graph.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Focused {
    /// A step, by its wiring's index.
    Step(usize),
    /// A node, by name.
    Node(String),
}

/// What a cap chosen from the palette is for.
#[derive(Debug, Clone, PartialEq, Eq)]
enum CapPurpose {
    Connect { from: String },
    InsertBefore { wiring: usize, source: usize },
    SetCap { wiring: usize },
    NewStrand,
}

/// What a node name typed into the prompt is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NamePurpose {
    RewireSource { wiring: usize, source: usize },
    RewireTarget { wiring: usize },
    JoinSource { wiring: usize },
}

impl NamePurpose {
    fn label(self) -> &'static str {
        match self {
            NamePurpose::RewireSource { .. } => "Read the source from node",
            NamePurpose::RewireTarget { .. } => "Write the output into node",
            NamePurpose::JoinSource { .. } => "Read another node",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    AddStep,
    NewStrand,
    DeleteStep,
    Disconnect,
    ReplaceCap,
    NewInput,
    JoinSource,
    RemoveSource,
    InsertBefore,
    RewireSource,
    RewireOutput,
    NextSource,
    PreviousSource,
    Undo,
    Redo,
    Save,
    Run,
    ToggleSource,
    DiscardSource,
    Commands,
    Help,
    Quit,
}

impl Action {
    /// Whether it changes the machine: what a view, an unsettled change and a
    /// source not applied all stand in the way of.
    fn changes(self) -> bool {
        match self {
            Action::AddStep
            | Action::NewStrand
            | Action::DeleteStep
            | Action::Disconnect
            | Action::ReplaceCap
            | Action::NewInput
            | Action::JoinSource
            | Action::RemoveSource
            | Action::InsertBefore
            | Action::RewireSource
            | Action::RewireOutput
            | Action::Undo
            | Action::Redo => true,
            Action::NextSource
            | Action::PreviousSource
            | Action::Save
            | Action::Run
            | Action::ToggleSource
            | Action::DiscardSource
            | Action::Commands
            | Action::Help
            | Action::Quit => false,
        }
    }

    /// Whether it is done to the focused step.
    fn of_a_step(self) -> bool {
        matches!(
            self,
            Action::DeleteStep
                | Action::Disconnect
                | Action::ReplaceCap
                | Action::NewInput
                | Action::JoinSource
                | Action::RemoveSource
                | Action::InsertBefore
                | Action::RewireSource
                | Action::RewireOutput
                | Action::NextSource
                | Action::PreviousSource
        )
    }
}

/// The keys of the actions while the graph is in use.
const GRAPH_KEYS: &[(char, Action)] = &[
    ('a', Action::AddStep),
    ('A', Action::NewStrand),
    ('d', Action::DeleteStep),
    ('D', Action::Disconnect),
    ('r', Action::ReplaceCap),
    ('I', Action::NewInput),
    ('N', Action::JoinSource),
    ('X', Action::RemoveSource),
    ('i', Action::InsertBefore),
    ('s', Action::RewireSource),
    ('o', Action::RewireOutput),
    ('.', Action::NextSource),
    (',', Action::PreviousSource),
    ('u', Action::Undo),
    ('U', Action::Redo),
    ('x', Action::Run),
    ('e', Action::ToggleSource),
    (':', Action::Commands),
    ('?', Action::Help),
    ('q', Action::Quit),
];

/// The keys pressed with Ctrl, in the graph and in the source alike — except
/// that ^S applies a source with changes, where the source is in use.
const CTRL_KEYS: &[(char, Action)] = &[
    ('s', Action::Save),
    ('z', Action::Undo),
    ('y', Action::Redo),
    ('k', Action::Commands),
    ('t', Action::ToggleSource),
];

fn action_of(keys: &[(char, Action)], pressed: char) -> Option<Action> {
    keys.iter().find(|(key, _)| *key == pressed).map(|(_, action)| *action)
}

/// The actions the command palette names.
const COMMANDS: &[(&str, Action)] = &[
    ("Show or hide the source", Action::ToggleSource),
    ("Select the step's next source", Action::NextSource),
    ("Select the step's previous source", Action::PreviousSource),
    ("Keys", Action::Help),
    ("Quit", Action::Quit),
    ("Add a step reading the focused node", Action::AddStep),
    ("Add an independent step", Action::NewStrand),
    ("Delete the step, reconnecting around it", Action::DeleteStep),
    ("Disconnect the step", Action::Disconnect),
    ("Replace the step's cap", Action::ReplaceCap),
    ("Give the step a new input", Action::NewInput),
    ("Read another node into the step", Action::JoinSource),
    ("Remove the selected source", Action::RemoveSource),
    ("Insert a step before the selected source", Action::InsertBefore),
    ("Rewire the selected source", Action::RewireSource),
    ("Rewire the step's output", Action::RewireOutput),
    ("Undo", Action::Undo),
    ("Redo", Action::Redo),
    ("Save", Action::Save),
    ("Discard the source's unapplied changes", Action::DiscardSource),
    ("Run", Action::Run),
];

/// The edits one press makes whole, with nothing more asked: each is resolved
/// ahead, so whether the press would do anything is known before it.
const ONE_PRESS: &[Action] = &[
    Action::DeleteStep,
    Action::Disconnect,
    Action::NewInput,
    Action::RemoveSource,
    Action::Undo,
    Action::Redo,
];

/// A key as it is shown: how it is written, and what it does.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Hint {
    keys: String,
    does: &'static str,
}

impl Hint {
    fn new(keys: impl Into<String>, does: &'static str) -> Self {
        Hint { keys: keys.into(), does }
    }

    fn text(&self) -> String {
        format!("{} {}", self.keys, self.does)
    }
}

/// `hints` on one line of `width` cells, `last` at its end: as many as fit
/// whole, so a key is never shown without what it does.
fn on_one_line(hints: &[Hint], last: &[Hint], width: usize) -> String {
    const BETWEEN: &str = " · ";
    let ending: Vec<String> = last.iter().map(Hint::text).collect();
    let mut shown: Vec<String> = Vec::new();
    for hint in hints {
        shown.push(hint.text());
        let line = shown.iter().chain(&ending).cloned().collect::<Vec<_>>().join(BETWEEN);
        if text::width(&line) > width {
            shown.pop();
            break;
        }
    }
    shown.extend(ending);
    shown.join(BETWEEN)
}

fn pressed(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

const ARROWS: [(&str, KeyCode); 4] =
    [("←", KeyCode::Left), ("↑", KeyCode::Up), ("↓", KeyCode::Down), ("→", KeyCode::Right)];

const TOAST_FOR: Duration = Duration::from_secs(6);

const SOURCE_NOT_APPLIED: &str = "The source has changes not applied: apply them (^S in the source) or discard them first.";
const STILL_CHECKING: &str = "The last change is still being checked.";

/// Why an action does nothing now, and the tone to say it in.
type Refusal = (String, Tone);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum History {
    Edit,
    Undo,
    Redo,
}

/// The verdict on a transaction, as the resolving task sends it back.
struct Verdict {
    history: History,
    /// The committed text when the transaction started.
    previous: String,
    text: String,
    result: Result<DraftInfo, String>,
}

/// What a resolving task sends back.
enum Answer {
    Verdict(Verdict),
    /// Whether `text`, which one press would make the machine, resolves.
    Checked { text: String, resolves: bool },
}

struct Editor {
    spec: EditorSpec,
    settings: TuiSettings,
    /// The committed text: what the picture shows.
    text: String,
    saved_text: String,
    saved_once: bool,
    draft: MachineDraft,
    info: DraftInfo,
    /// Why the committed text is not a machine yet — only ever the text the
    /// editor opened, since a commit is a text that resolved.
    diagnostic: Option<String>,
    undo: Vec<String>,
    redo: Vec<String>,
    graph: GraphView,
    pane: Pane,
    source_open: bool,
    source: SourceBuffer,
    /// The source pane's text differs from the committed text.
    source_dirty: bool,
    /// The selected source member of the focused step.
    selected_source: usize,
    cap_palette: Option<(CapPurpose, Palette<CapChoice>)>,
    name_prompt: Option<(NamePurpose, String)>,
    command_palette: Option<Palette<Action>>,
    toasts: Vec<(String, Tone, Instant)>,
    confirm_quit: bool,
    help: bool,
    /// A transaction is resolving.
    pending: bool,
    /// The texts one press would make the machine, each with whether it
    /// resolves; `None` while that is being found out.
    checked: HashMap<String, Option<bool>>,
    quit: Option<EditorOutcome>,
    results: mpsc::UnboundedSender<Answer>,
}

impl Editor {
    fn toast(&mut self, text: impl Into<String>, tone: Tone) {
        self.toasts.push((text.into(), tone, Instant::now()));
    }

    fn dirty(&self) -> bool {
        self.text != self.saved_text
    }

    fn focused(&self) -> Option<Focused> {
        let id = self.graph.focus.as_ref()?;
        if let Some(index) = id.strip_prefix("step-") {
            return index.parse().ok().map(Focused::Step);
        }
        id.strip_prefix("node-").map(|name| Focused::Node(name.to_string()))
    }

    fn focused_wiring(&self) -> Option<usize> {
        match self.focused()? {
            Focused::Step(w) => (w < self.draft.wirings.len()).then_some(w),
            Focused::Node(_) => None,
        }
    }

    fn media_of(&self, name: &str) -> Option<&MediaUrn> {
        self.info.media_of.get(name).map(|(urn, _)| urn)
    }

    /// The caps whose main input takes `media`; every cap when `media` is
    /// not known (an independent step, a replaced cap, an unresolved node).
    fn caps_accepting<'a>(&'a self, media: Option<&'a MediaUrn>) -> impl Iterator<Item = &'a CatalogCap> {
        self.spec
            .catalog
            .iter()
            .filter(move |cap| media.is_none_or(|m| cap.input.accepts(m)))
    }

    /// Member `source` of step `wiring`.
    fn member(&self, wiring: usize, source: usize) -> Option<&DraftValue> {
        self.draft.wirings.get(wiring)?.sources.get(source).map(|m| &m.value)
    }

    /// What a cap chosen for `purpose` must take, when that is known.
    fn media_for(&self, purpose: &CapPurpose) -> Option<&MediaUrn> {
        match purpose {
            CapPurpose::Connect { from } => self.media_of(from),
            CapPurpose::InsertBefore { wiring, source } => match self.member(*wiring, *source) {
                Some(DraftValue::Node(node)) => self.media_of(node),
                _ => None,
            },
            CapPurpose::SetCap { .. } | CapPurpose::NewStrand => None,
        }
    }

    /// Why no cap can be chosen for `purpose`, when none can.
    fn no_cap_for(&self, purpose: &CapPurpose) -> Option<Refusal> {
        let media = self.media_for(purpose);
        if self.caps_accepting(media).next().is_some() {
            return None;
        }
        Some((
            match media {
                Some(m) => format!("No cap in the fabric takes {m}."),
                None => "The fabric holds no caps.".to_string(),
            },
            Tone::Warning,
        ))
    }

    fn open_cap_palette(&mut self, purpose: CapPurpose) {
        let caps = self
            .caps_accepting(self.media_for(&purpose))
            .map(|cap| Command {
                name: cap.title.clone(),
                keys: cap.alias.clone().unwrap_or_default(),
                action: CapChoice { urn: cap.urn.clone(), alias: cap.alias.clone() },
            })
            .collect();
        self.cap_palette = Some((purpose, Palette::new(caps)));
    }

    /// Why the machine may not be changed now, when it may not.
    fn unchangeable(&self) -> Option<Refusal> {
        let why = if self.spec.read_only {
            "This is a view: nothing in it changes (open it with `capdag edit`)."
        } else if self.pending {
            STILL_CHECKING
        } else {
            return None;
        };
        Some((why.to_string(), Tone::Warning))
    }

    /// Why `action` would do nothing in the state the editor is in; `None`
    /// when it would do something, as far as is known without resolving.
    fn refusal(&self, action: Action) -> Option<Refusal> {
        let warning = |why: &str| Some((why.to_string(), Tone::Warning));
        if action.changes() {
            if let Some(why) = self.unchangeable() {
                return Some(why);
            }
            if self.source_dirty {
                return warning(SOURCE_NOT_APPLIED);
            }
        }
        if action.of_a_step() && self.focused_wiring().is_none() {
            return warning("Focus a step first.");
        }
        if let Some(Err(why)) = self.one_press(action) {
            return Some((why.to_string(), Tone::Danger));
        }
        let step = self.focused_wiring().and_then(|w| self.draft.wirings.get(w));
        let constant = step
            .and_then(|step| step.sources.get(self.selected_source))
            .is_some_and(|m| matches!(m.value, DraftValue::Constant(_)));
        match action {
            Action::AddStep => match self.focused() {
                Some(Focused::Node(from)) => self.no_cap_for(&CapPurpose::Connect { from }),
                _ => warning("Focus a node: the new step reads it."),
            },
            Action::NewStrand | Action::ReplaceCap => self.no_cap_for(&CapPurpose::NewStrand),
            Action::InsertBefore if constant => Some((EditError::InsertBeforeConstant.to_string(), Tone::Danger)),
            Action::InsertBefore => {
                let wiring = self.focused_wiring()?;
                self.no_cap_for(&CapPurpose::InsertBefore { wiring, source: self.selected_source })
            }
            Action::RewireSource if constant => Some((EditError::RewireConstant.to_string(), Tone::Danger)),
            Action::RewireOutput if step.is_some_and(|step| step.targets.iter().all(|t| t.name.is_some())) => {
                Some((EditError::NoMainOutput.to_string(), Tone::Danger))
            }
            Action::NextSource | Action::PreviousSource if step.is_none_or(|step| step.sources.len() < 2) => {
                warning("The step has no other source.")
            }
            Action::Undo if self.undo.is_empty() => Some(("Nothing to undo.".to_string(), Tone::Muted)),
            Action::Redo if self.redo.is_empty() => Some(("Nothing to redo.".to_string(), Tone::Muted)),
            Action::Save if self.spec.read_only => warning("This is a view: nothing is saved."),
            Action::Save if self.pending => warning(STILL_CHECKING),
            Action::Save if !self.dirty() && self.spec.path.exists() => {
                Some(("Nothing has changed since it was saved.".to_string(), Tone::Muted))
            }
            Action::Run => {
                if !self.spec.inputs_given && !self.draft.input_names().is_empty() {
                    warning("Give the machine's inputs on the command line to run it from here.")
                } else if self.pending {
                    warning(STILL_CHECKING)
                } else if self.draft.wirings.is_empty() {
                    warning("An empty machine has nothing to run.")
                } else if self.diagnostic.is_some() {
                    warning("Only a machine that resolves runs.")
                } else if self.source_dirty {
                    warning(SOURCE_NOT_APPLIED)
                } else {
                    None
                }
            }
            Action::DiscardSource if !self.source_dirty => {
                Some(("The source has no changes to discard.".to_string(), Tone::Muted))
            }
            _ => None,
        }
    }

    /// Whether `action` would do something now. An edit one press makes does
    /// only once the machine it makes is known to resolve.
    fn acts(&self, action: Action) -> bool {
        self.refusal(action).is_none()
            && match self.one_press(action) {
                Some(Ok(text)) => self.checked.get(&text) == Some(&Some(true)),
                Some(Err(_)) => false,
                None => true,
            }
    }

    /// The draft with `op` made on it, as notation.
    fn written(&self, op: impl FnOnce(&mut MachineDraft) -> Result<(), EditError>) -> Result<String, EditError> {
        let mut draft = self.draft.clone();
        op(&mut draft)?;
        Ok(draft.to_notation())
    }

    /// The text pressing `action`'s key once makes the machine; `None` when it
    /// is not such an edit, or there is nothing for it to be made to.
    fn one_press(&self, action: Action) -> Option<Result<String, EditError>> {
        let step = self.focused_wiring();
        let source = self.selected_source;
        match action {
            Action::DeleteStep => step.map(|w| self.written(|d| d.delete_step(w))),
            Action::Disconnect => step.map(|w| self.written(|d| d.disconnect(w))),
            Action::NewInput => step.map(|w| self.written(|d| d.add_source(w))),
            Action::RemoveSource => step.map(|w| self.written(|d| d.remove_source(w, source))),
            Action::Undo => self.undo.last().cloned().map(Ok),
            Action::Redo => self.redo.last().cloned().map(Ok),
            _ => None,
        }
    }

    /// Start finding out whether what each one-press edit would make resolves,
    /// where that is not known yet.
    fn check_ahead(&mut self) {
        for &action in ONE_PRESS {
            if self.refusal(action).is_some() {
                continue;
            }
            let Some(Ok(text)) = self.one_press(action) else { continue };
            if self.checked.contains_key(&text) {
                continue;
            }
            self.checked.insert(text.clone(), None);
            let resolving = self.resolving(text.clone());
            let results = self.results.clone();
            tokio::spawn(async move {
                let resolves = resolving.await.is_ok();
                // The editor gone, there is no one to tell.
                let _ = results.send(Answer::Checked { text, resolves });
            });
        }
    }

    /// `text` being resolved as this editor's machine.
    fn resolving(&self, text: String) -> impl std::future::Future<Output = Result<DraftInfo, String>> + Send + 'static {
        let registry = self.spec.registry.clone();
        let machines = self.spec.machines.clone();
        let machine_id = self.spec.machine_id.clone();
        let catalog = self.spec.catalog.clone();
        async move { resolve(&text, registry, machines.as_ref(), machine_id.as_deref(), &catalog).await }
    }

    /// A structural edit: `op` on a copy of the draft, written out and
    /// resolved before anything is committed.
    fn transact(&mut self, op: impl FnOnce(&mut MachineDraft) -> Result<(), EditError>) {
        if let Some((why, tone)) = self.unchangeable() {
            self.toast(why, tone);
            return;
        }
        if self.source_dirty {
            self.toast(SOURCE_NOT_APPLIED, Tone::Warning);
            return;
        }
        match self.written(op) {
            Err(e) => self.toast(e.to_string(), Tone::Danger),
            Ok(text) if text == self.draft.to_notation() => self.toast("That changes nothing.", Tone::Muted),
            Ok(text) => self.submit(History::Edit, text),
        }
    }

    fn submit(&mut self, history: History, text: String) {
        self.pending = true;
        let previous = self.text.clone();
        let results = self.results.clone();
        let resolving = self.resolving(text.clone());
        tokio::spawn(async move {
            let result = resolving.await;
            // The editor gone, there is no one to tell.
            let _ = results.send(Answer::Verdict(Verdict {
                history,
                previous,
                text,
                result,
            }));
        });
    }

    /// Take in what a resolving task found.
    fn answered(&mut self, answer: Answer) -> Result<(), TuiError> {
        match answer {
            Answer::Verdict(verdict) => return self.settle(verdict),
            Answer::Checked { text, resolves } => {
                // What a commit has dropped since is not asked about any more.
                if let Some(known) = self.checked.get_mut(&text) {
                    *known = Some(resolves);
                }
            }
        }
        Ok(())
    }

    /// Commit a transaction that resolved, or roll back one that did not.
    fn settle(&mut self, verdict: Verdict) -> Result<(), TuiError> {
        self.pending = false;
        let Verdict {
            history,
            previous,
            text,
            result,
        } = verdict;
        match result {
            Ok(info) => {
                let draft = MachineDraft::parse(&text)
                    .map_err(|e| TuiError::Inconsistent(format!("notation that resolved does not parse: {e}")))?;
                match history {
                    History::Edit => {
                        self.undo.push(previous);
                        self.redo.clear();
                    }
                    History::Undo => self.redo.push(previous),
                    History::Redo => self.undo.push(previous),
                }
                self.source = SourceBuffer::new(&text);
                self.source_dirty = false;
                self.text = text;
                self.draft = draft;
                self.info = info;
                self.diagnostic = None;
                self.checked.clear();
                if let Some(w) = self.focused_wiring() {
                    let count = self.draft.wirings.get(w).map_or(0, |w| w.sources.len());
                    self.selected_source = self.selected_source.min(count.saturating_sub(1));
                }
            }
            Err(why) => {
                // The history move is rolled back with the text.
                match history {
                    History::Undo => self.undo.push(text),
                    History::Redo => self.redo.push(text),
                    History::Edit => {}
                }
                self.toast(format!("Not applied — {why}"), Tone::Danger);
            }
        }
        Ok(())
    }

    fn apply_source(&mut self) {
        if let Some((why, tone)) = self.unchangeable() {
            self.toast(why, tone);
            return;
        }
        let text = self.source.text();
        if let Err(e) = MachineDraft::parse(&text) {
            self.toast(format!("Not applied — {e}"), Tone::Danger);
            return;
        }
        self.submit(History::Edit, text);
    }

    /// Write the committed text: beside the file first, then renamed over
    /// it, so the file is the old text or the new one, never part of either.
    fn save(&mut self) -> bool {
        let path = self.spec.path.clone();
        let Some(file_name) = path.file_name() else {
            self.toast(format!("{} names no file.", path.display()), Tone::Danger);
            return false;
        };
        let mut staged_name = std::ffi::OsString::from(".");
        staged_name.push(file_name);
        staged_name.push(".saving");
        let staged = path.with_file_name(staged_name);
        let written = std::fs::write(&staged, &self.text).and_then(|_| std::fs::rename(&staged, &path));
        match written {
            Ok(()) => {
                self.saved_text = self.text.clone();
                self.saved_once = true;
                self.toast(format!("Saved {}", path.display()), Tone::Success);
                true
            }
            Err(e) => {
                let _ = std::fs::remove_file(&staged);
                self.toast(format!("Saving {} failed: {e}", path.display()), Tone::Danger);
                false
            }
        }
    }

    /// Do `action`, or say why it does nothing now.
    fn act(&mut self, action: Action) {
        if let Some((why, tone)) = self.refusal(action) {
            self.toast(why, tone);
            return;
        }
        let source = self.selected_source;
        // What is done to a step is refused above while none is focused.
        let step = |editor: &Self| editor.focused_wiring().expect("an action on a step has a step focused");
        match action {
            Action::AddStep => match self.focused() {
                Some(Focused::Node(from)) => self.open_cap_palette(CapPurpose::Connect { from }),
                _ => unreachable!("a step is added only after a focused node"),
            },
            Action::NewStrand => self.open_cap_palette(CapPurpose::NewStrand),
            Action::ReplaceCap => self.open_cap_palette(CapPurpose::SetCap { wiring: step(self) }),
            Action::InsertBefore => self.open_cap_palette(CapPurpose::InsertBefore { wiring: step(self), source }),
            Action::DeleteStep
            | Action::Disconnect
            | Action::NewInput
            | Action::RemoveSource
            | Action::Undo
            | Action::Redo => {
                let Some(Ok(text)) = self.one_press(action) else {
                    unreachable!("an edit that cannot be made is refused");
                };
                let history = match action {
                    Action::Undo => {
                        self.undo.pop();
                        History::Undo
                    }
                    Action::Redo => {
                        self.redo.pop();
                        History::Redo
                    }
                    _ => History::Edit,
                };
                self.submit(history, text);
            }
            Action::JoinSource => self.ask_name(NamePurpose::JoinSource { wiring: step(self) }),
            Action::RewireSource => self.ask_name(NamePurpose::RewireSource { wiring: step(self), source }),
            Action::RewireOutput => self.ask_name(NamePurpose::RewireTarget { wiring: step(self) }),
            Action::NextSource | Action::PreviousSource => {
                let count = self.draft.wirings[step(self)].sources.len();
                self.selected_source = if action == Action::NextSource {
                    (source + 1) % count
                } else {
                    (source + count - 1) % count
                };
            }
            Action::Save => {
                self.save();
            }
            Action::Run => {
                if self.spec.read_only || !self.dirty() || self.save() {
                    self.quit = Some(EditorOutcome::Run(self.text.clone()));
                }
            }
            Action::ToggleSource => {
                if self.source_open && self.pane == Pane::Source {
                    self.source_open = false;
                    self.pane = Pane::Graph;
                } else {
                    self.source_open = true;
                    self.pane = Pane::Source;
                }
            }
            Action::DiscardSource => {
                self.source = SourceBuffer::new(&self.text);
                self.source_dirty = false;
            }
            Action::Commands => self.command_palette = Some(Palette::new(self.commands())),
            Action::Help => self.help = true,
            Action::Quit => {
                if !self.spec.read_only && (self.dirty() || self.source_dirty) {
                    self.confirm_quit = true;
                } else {
                    self.quit = Some(EditorOutcome::Closed { saved: self.saved_once });
                }
            }
        }
    }

    fn ask_name(&mut self, purpose: NamePurpose) {
        self.name_prompt = Some((purpose, String::new()));
    }

    /// The first node whose name starts with `typed`, when it is not all typed.
    fn completion(&self, typed: &str) -> Option<String> {
        self.draft.node_names().into_iter().find(|n| n.starts_with(typed)).filter(|n| n != typed)
    }

    /// The edit a node named `name` makes for `purpose`.
    fn named(purpose: NamePurpose, name: &str) -> impl FnOnce(&mut MachineDraft) -> Result<(), EditError> + '_ {
        move |d| match purpose {
            NamePurpose::RewireSource { wiring, source } => d.rewire_source(wiring, source, name),
            NamePurpose::RewireTarget { wiring } => d.rewire_target(wiring, name),
            NamePurpose::JoinSource { wiring } => d.add_existing_source(wiring, name),
        }
    }

    fn on_key(&mut self, key: KeyEvent) {
        if key.kind == KeyEventKind::Release {
            return;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && key.code == KeyCode::Char('c') {
            self.act(Action::Quit);
            return;
        }
        if self.confirm_quit {
            self.confirm_quit = false;
            match key.code {
                KeyCode::Char('y') => self.quit = Some(EditorOutcome::Closed { saved: self.saved_once }),
                KeyCode::Char('s') if !self.source_dirty => {
                    if self.save() {
                        self.quit = Some(EditorOutcome::Closed { saved: true });
                    }
                }
                _ => {}
            }
            return;
        }
        if self.help {
            self.help = false;
            return;
        }
        if let Some((purpose, palette)) = &mut self.cap_palette {
            match palette.on_key(key) {
                PaletteResult::Continue => {}
                PaletteResult::Close => self.cap_palette = None,
                PaletteResult::Run(cap) => {
                    let purpose = purpose.clone();
                    self.cap_palette = None;
                    match purpose {
                        CapPurpose::Connect { from } => self.transact(move |d| d.connect(&from, &cap)),
                        CapPurpose::InsertBefore { wiring, source } => {
                            self.transact(move |d| d.insert_cap(wiring, source, &cap))
                        }
                        CapPurpose::SetCap { wiring } => self.transact(move |d| d.set_cap(wiring, &cap)),
                        CapPurpose::NewStrand => self.transact(move |d| d.create_strand(&cap)),
                    }
                }
            }
            return;
        }
        if let Some((purpose, typed)) = &mut self.name_prompt {
            let purpose = *purpose;
            match key.code {
                KeyCode::Esc => self.name_prompt = None,
                KeyCode::Backspace => {
                    typed.pop();
                }
                KeyCode::Tab => {
                    let typed = typed.clone();
                    if let Some(name) = self.completion(&typed) {
                        self.name_prompt = Some((purpose, name));
                    }
                }
                KeyCode::Char(c) if !ctrl => typed.push(c),
                KeyCode::Enter => {
                    let name = typed.clone();
                    self.name_prompt = None;
                    self.transact(Self::named(purpose, &name));
                }
                _ => {}
            }
            return;
        }
        if let Some(palette) = &mut self.command_palette {
            match palette.on_key(key) {
                PaletteResult::Continue => {}
                PaletteResult::Close => self.command_palette = None,
                PaletteResult::Run(action) => {
                    self.command_palette = None;
                    self.act(action);
                }
            }
            return;
        }
        if ctrl {
            let action = match key.code {
                KeyCode::Char('s') if self.pane == Pane::Source && self.source_dirty => {
                    self.apply_source();
                    return;
                }
                KeyCode::Char(c) => action_of(CTRL_KEYS, c),
                _ => None,
            };
            if let Some(action) = action {
                self.act(action);
            } else if self.pane == Pane::Source {
                self.source_key(key);
            }
            return;
        }
        if self.pane == Pane::Source {
            match key.code {
                KeyCode::Esc => self.pane = Pane::Graph,
                // A view's source is not typed in: `e` is the key it is in the graph.
                KeyCode::Char('e') if self.spec.read_only => self.act(Action::ToggleSource),
                _ => self.source_key(key),
            }
            return;
        }
        if let KeyCode::Char(c) = key.code {
            if let Some(action) = action_of(GRAPH_KEYS, c) {
                self.act(action);
                return;
            }
        }
        let before = self.graph.focus.clone();
        if self.graph.on_key(key) != GraphAction::Ignored && self.graph.focus != before {
            self.selected_source = 0;
        }
    }

    /// The commands that do something now, each with the keys that do it in the
    /// pane in use.
    fn commands(&self) -> Vec<Command<Action>> {
        COMMANDS
            .iter()
            .filter(|(_, action)| self.acts(*action))
            .map(|(name, action)| Command {
                name: name.to_string(),
                keys: self.keys_of(*action),
                action: *action,
            })
            .collect()
    }

    /// The keys that do `action` in the pane in use, as they are shown.
    fn keys_of(&self, action: Action) -> String {
        let written = |keys: &[(char, Action)], ctrl: bool| -> Vec<String> {
            keys.iter()
                .filter(|(_, a)| *a == action)
                .map(|(key, _)| if ctrl { format!("^{}", key.to_ascii_uppercase()) } else { key.to_string() })
                .collect()
        };
        let mut keys = match self.pane {
            Pane::Graph => written(GRAPH_KEYS, false),
            Pane::Source if self.spec.read_only && action == Action::ToggleSource => vec!["e".to_string()],
            Pane::Source => Vec::new(),
        };
        // ^S applies a source with changes, where the source is in use.
        if !(action == Action::Save && self.pane == Pane::Source && self.source_dirty) {
            keys.extend(written(CTRL_KEYS, true));
        }
        keys.join(" ")
    }

    /// `action`'s first key, saying `does`, when it would do something.
    fn hint(&self, action: Action, does: &'static str) -> Option<Hint> {
        let keys = self.keys_of(action);
        let first = keys.split(' ').next()?;
        self.acts(action).then(|| Hint::new(first, does))
    }

    /// The keys among `keys` that change what is drawn of the graph.
    fn graph_hint(
        &self,
        scene: &Scene,
        keys: &[(&str, KeyCode)],
        between: &str,
        does: &'static str,
    ) -> Result<Option<Hint>, LayoutError> {
        let mut acting = Vec::new();
        for (name, code) in keys {
            if self.graph.acts(pressed(*code), scene)? {
                acting.push(*name);
            }
        }
        Ok((!acting.is_empty()).then(|| Hint::new(acting.join(between), does)))
    }

    /// The footer's keys: those that do something in the state the editor is
    /// in, most telling first, and those that always stand at its end.
    fn footer_hints(&self, scene: Option<&Scene>) -> Result<(Vec<Hint>, Vec<Hint>), LayoutError> {
        // In the order a key is given to them.
        if self.confirm_quit {
            // The question names its own keys.
            return Ok((Vec::new(), Vec::new()));
        }
        if self.help {
            return Ok((vec![Hint::new("any key", "closes")], Vec::new()));
        }
        if let Some((_, palette)) = &self.cap_palette {
            return Ok(palette_hints(palette.can_move(), palette.can_run(), "choose"));
        }
        if let Some((purpose, typed)) = &self.name_prompt {
            let mut hints = Vec::new();
            if self.written(Self::named(*purpose, typed)).is_ok_and(|text| text != self.draft.to_notation()) {
                hints.push(Hint::new("enter", "apply"));
            }
            if self.completion(typed).is_some() {
                hints.push(Hint::new("tab", "complete"));
            }
            return Ok((hints, vec![Hint::new("esc", "cancel")]));
        }
        if let Some(palette) = &self.command_palette {
            return Ok(palette_hints(palette.can_move(), palette.can_run(), "do it"));
        }
        match self.pane {
            Pane::Source => Ok((self.source_hints(), Vec::new())),
            Pane::Graph => self.graph_hints(scene),
        }
    }

    fn source_hints(&self) -> Vec<Hint> {
        let mut hints = Vec::new();
        let arrows: String = ARROWS.iter().filter(|(_, code)| self.source.moves(pressed(*code))).map(|(name, _)| *name).collect();
        if !arrows.is_empty() {
            hints.push(Hint::new(arrows, "move"));
        }
        if !self.spec.read_only {
            hints.push(Hint::new("type", "to edit"));
            if self.source_dirty && !self.pending {
                hints.push(Hint::new("^S", "apply"));
            }
        }
        hints.extend(self.hint(Action::Save, "save").filter(|_| !self.source_dirty));
        hints.extend(self.hint(Action::Undo, "undo"));
        hints.extend(self.hint(Action::Redo, "redo"));
        hints.push(Hint::new("esc", "graph"));
        hints.extend(self.hint(Action::ToggleSource, "hide"));
        hints.extend(self.hint(Action::Commands, "commands"));
        hints
    }

    fn graph_hints(&self, scene: Option<&Scene>) -> Result<(Vec<Hint>, Vec<Hint>), LayoutError> {
        let mut hints = Vec::new();
        if let Some(scene) = scene {
            hints.extend(self.graph_hint(scene, &ARROWS, "", "move")?);
        }
        hints.extend(self.hint(Action::NextSource, "sources").map(|h| Hint::new(format!("{} ,", h.keys), h.does)));
        hints.extend(self.hint(Action::AddStep, "add"));
        hints.extend(self.hint(Action::NewStrand, "new step"));
        hints.extend(self.hint(Action::DeleteStep, "delete"));
        hints.extend(self.hint(Action::ReplaceCap, "replace"));
        hints.extend(self.hint(Action::InsertBefore, "insert"));
        let rewire: Vec<String> = [Action::RewireSource, Action::RewireOutput]
            .into_iter()
            .filter_map(|a| self.hint(a, "rewire").map(|h| h.keys))
            .collect();
        if !rewire.is_empty() {
            hints.push(Hint::new(rewire.join("/"), "rewire"));
        }
        hints.extend(self.hint(Action::Undo, "undo"));
        hints.extend(self.hint(Action::Redo, "redo"));
        hints.extend(self.hint(Action::Save, "save").map(|h| Hint::new(h.keys, h.does)));
        hints.extend(self.hint(Action::Run, "run"));
        hints.extend(self.hint(Action::ToggleSource, "source"));
        if let Some(scene) = scene {
            hints.extend(self.graph_hint(scene, &[("+", KeyCode::Char('+')), ("-", KeyCode::Char('-'))], "/", "detail")?);
            hints.extend(self.graph_hint(scene, &[("f", KeyCode::Char('f'))], "", "fit")?);
        }
        hints.extend(self.hint(Action::Commands, "commands"));
        let last = [self.hint(Action::Help, "keys"), self.hint(Action::Quit, "quit")];
        Ok((hints, last.into_iter().flatten().collect()))
    }

    /// The card of keys: every key that does something in the state the editor
    /// is in, grouped by what it is for.
    fn key_card(&self, scene: Option<&Scene>) -> Result<Vec<(&'static str, Vec<Hint>)>, LayoutError> {
        if self.pane == Pane::Source {
            return Ok(vec![("Source", self.source_hints())]);
        }
        let mut graph = Vec::new();
        if let Some(scene) = scene {
            let key = |name: &'static str| (name, KeyCode::Char(name.chars().next().expect("a key has a name")));
            for (keys, between, does) in [
                (ARROWS.to_vec(), "", "move"),
                (["h", "j", "k", "l"].map(key).to_vec(), "", "move"),
                (["H", "J", "K", "L"].map(key).to_vec(), "", "pan"),
                (vec![("tab", KeyCode::Tab)], "", "next"),
                (["]", "["].map(key).to_vec(), " ", "follow edges"),
                (["+", "-"].map(key).to_vec(), "/", "detail"),
                (vec![key("f")], "", "fit"),
                (vec![key("c")], "", "back to the start"),
                (vec![key("w")], "", "wrap"),
                (vec![key("m")], "", "map"),
            ] {
                graph.extend(self.graph_hint(scene, &keys, between, does)?);
            }
        }
        let of = |actions: &[(Action, &'static str)]| -> Vec<Hint> {
            actions
                .iter()
                .filter(|(action, _)| self.acts(*action))
                .map(|(action, does)| Hint::new(self.keys_of(*action), does))
                .collect()
        };
        let mut groups = vec![
            ("Graph", graph),
            (
                "Steps",
                of(&[
                    (Action::AddStep, "add a step reading the node"),
                    (Action::NewStrand, "an independent step"),
                    (Action::ReplaceCap, "replace the cap"),
                    (Action::DeleteStep, "delete (reconnecting around it)"),
                    (Action::Disconnect, "disconnect"),
                ]),
            ),
            (
                "Sources",
                of(&[
                    (Action::NextSource, "next"),
                    (Action::PreviousSource, "previous"),
                    (Action::NewInput, "new input"),
                    (Action::JoinSource, "read another node"),
                    (Action::RemoveSource, "remove"),
                    (Action::InsertBefore, "insert a step before it"),
                    (Action::RewireSource, "rewire it"),
                    (Action::RewireOutput, "rewire the step's output"),
                ]),
            ),
            ("History", of(&[(Action::Undo, "undo"), (Action::Redo, "redo")])),
            (
                "File",
                of(&[
                    (Action::Save, "save"),
                    (Action::Run, if self.spec.read_only { "run" } else { "save and run" }),
                    (Action::Quit, "quit"),
                ]),
            ),
            ("Source", of(&[(Action::ToggleSource, "show it, in use")])),
            ("Anywhere", of(&[(Action::Commands, "every command by name"), (Action::Help, "these keys")])),
        ];
        groups.retain(|(_, hints)| !hints.is_empty());
        Ok(groups)
    }

    fn source_key(&mut self, key: KeyEvent) {
        let handled = if self.spec.read_only {
            self.source.move_cursor(key)
        } else {
            self.source.on_key(key)
        };
        if handled {
            self.source_dirty = self.source.text() != self.text;
            self.focus_from_source();
        }
    }

    /// Focus, in the graph, what the source's cursor is in: the node whose
    /// name it is on, else the step whose wiring it is in. The source and
    /// the graph agree only while the source is the committed text.
    fn focus_from_source(&mut self) {
        if self.source_dirty {
            return;
        }
        let byte = self.source.cursor_byte();
        let Ok(statements) = parse_syntax(&self.text) else {
            return;
        };
        let wirings = statements.iter().filter_map(|s| match &s.kind {
            SyntaxStatementKind::Wiring(w) => Some((s, w)),
            _ => None,
        });
        for (index, (statement, wiring)) in wirings.enumerate() {
            if !(statement.start..=statement.end).contains(&byte) {
                continue;
            }
            let on_name = wiring
                .sources
                .iter()
                .filter_map(|m| match &m.value {
                    SyntaxValue::Node(n) => Some(n),
                    _ => None,
                })
                .chain(wiring.targets.iter().map(|t| &t.node))
                .find(|n| (n.start..=n.end).contains(&byte))
                .map(|n| format!("node-{}", n.value));
            let id = on_name.unwrap_or_else(|| format!("step-{index}"));
            if self.graph.focus.as_ref() != Some(&id) {
                self.graph.focus = Some(id);
                self.selected_source = 0;
            }
            self.graph.follow = true;
            return;
        }
    }

    /// The byte ranges of the source that are what the graph has focused.
    fn marked(&self) -> Vec<(usize, usize)> {
        if self.source_dirty {
            return Vec::new();
        }
        let Some(focused) = self.focused() else {
            return Vec::new();
        };
        let Ok(statements) = parse_syntax(&self.text) else {
            return Vec::new();
        };
        let wirings = statements.iter().filter_map(|s| match &s.kind {
            SyntaxStatementKind::Wiring(w) => Some((s, w)),
            _ => None,
        });
        let mut out = Vec::new();
        for (index, (statement, wiring)) in wirings.enumerate() {
            match &focused {
                Focused::Step(step) if *step == index => out.push((statement.start, statement.end)),
                Focused::Step(_) => {}
                Focused::Node(name) => {
                    for m in &wiring.sources {
                        if let SyntaxValue::Node(n) = &m.value {
                            if &n.value == name {
                                out.push((n.start, n.end));
                            }
                        }
                    }
                    for t in &wiring.targets {
                        if &t.node.value == name {
                            out.push((t.node.start, t.node.end));
                        }
                    }
                }
            }
        }
        out
    }

    fn draw(&mut self, frame: &mut Frame) -> Result<(), TuiError> {
        let theme = self.settings.theme();
        let area = frame.area();
        frame.buffer_mut().set_style(area, theme.canvas());
        if too_small(frame, &theme) {
            return Ok(());
        }
        let [top, body, footer] =
            Split::vertical([Constraint::Length(1), Constraint::Min(1), Constraint::Length(1)]).areas(area);
        self.draw_top(frame, top, &theme);
        let wide = body.width >= 120;
        let [graph_area, side] = if wide {
            Split::horizontal([Constraint::Percentage(60), Constraint::Percentage(40)]).areas(body)
        } else {
            Split::vertical([Constraint::Percentage(55), Constraint::Percentage(45)]).areas(body)
        };
        let scene = match machine_scene(&self.draft, &self.info) {
            Ok(scene) => {
                self.graph
                    .draw(frame.buffer_mut(), graph_area, &scene, &theme)
                    .map_err(unlaid)?;
                Some(scene)
            }
            Err(SceneError::Empty) => {
                self.graph.clear();
                let hint = if self.acts(Action::NewStrand) {
                    "An empty machine. A adds a step."
                } else {
                    "An empty machine."
                };
                Paragraph::new(hint)
                    .style(theme.fg(Tone::Muted))
                    .render(graph_area.inner(Margin::new(2, 1)), frame.buffer_mut());
                None
            }
            Err(e) => return Err(TuiError::Inconsistent(e.to_string())),
        };
        let block = Block::default()
            .borders(if wide { Borders::LEFT } else { Borders::TOP })
            .border_style(theme.rule())
            .style(theme.chrome());
        let inner = block.inner(side);
        block.render(side, frame.buffer_mut());
        if self.source_open {
            let marked = self.marked();
            self.source
                .draw(frame.buffer_mut(), inner, &theme, self.pane == Pane::Source, &marked);
        } else {
            self.draw_inspector(frame, inner, &theme);
        }
        self.draw_footer(frame, footer, scene.as_ref(), &theme)?;
        if let Some((_, palette)) = &self.cap_palette {
            palette.draw(frame.buffer_mut(), body, &theme);
        }
        if let Some(palette) = &self.command_palette {
            palette.draw(frame.buffer_mut(), body, &theme);
        }
        if let Some((purpose, typed)) = &self.name_prompt {
            let matching: Vec<String> = self
                .draft
                .node_names()
                .into_iter()
                .filter(|n| n.starts_with(typed.as_str()))
                .collect();
            let line = format!(" {}: {typed}▏   {}", purpose.label(), matching.join("  "));
            banner(frame, body, &line, &theme, Tone::Accent);
        }
        if self.confirm_quit {
            let line = if self.source_dirty {
                " The source has changes not applied.  y quit without them · any other key stays"
            } else {
                " The machine has unsaved changes.  s save and quit · y quit without saving · any other key stays"
            };
            banner(frame, body, line, &theme, Tone::Warning);
        }
        if self.help {
            let groups = self.key_card(scene.as_ref()).map_err(unlaid)?;
            let lines = card_lines(&groups, body.width.saturating_sub(4) as usize);
            let w = (lines.iter().map(|l| text::width(l)).max().unwrap_or(0) as u16 + 4).min(body.width);
            let h = (lines.len() as u16 + 2).min(body.height);
            let card = Area::new(body.x + (body.width - w) / 2, body.y + (body.height - h) / 2, w, h);
            Clear.render(card, frame.buffer_mut());
            let block = Block::bordered().border_style(theme.fg(Tone::Border)).style(theme.chrome());
            let inner = block.inner(card);
            block.render(card, frame.buffer_mut());
            let lines: Vec<Line> = lines.iter().map(|l| Line::raw(format!(" {l}"))).collect();
            Paragraph::new(lines).render(inner, frame.buffer_mut());
        }
        Ok(())
    }

    fn draw_top(&self, frame: &mut Frame, top: Area, theme: &Theme) {
        let buffer = frame.buffer_mut();
        buffer.set_style(top, theme.chrome());
        let (state, tone) = if self.pending {
            ("checking…", Tone::Accent)
        } else if self.diagnostic.is_some() {
            ("does not resolve", Tone::Danger)
        } else if self.source_dirty {
            ("source not applied", Tone::Warning)
        } else {
            ("resolves", Tone::Success)
        };
        let right = format!(" {state} · {} steps ", self.draft.wirings.len());
        let right_width = text::width(&right) as u16;
        let mode = if self.spec.read_only { "view" } else { "edit" };
        let title = format!(
            " capdag {mode} ▸ {}{}",
            self.spec.path.display(),
            if self.dirty() { " ●" } else { "" }
        );
        let room = top.width.saturating_sub(right_width + 1) as usize;
        buffer.set_string(
            top.x,
            top.y,
            text::truncate_middle(&title, room),
            theme.chrome().patch(theme.fg(Tone::Ink)).add_modifier(Modifier::BOLD),
        );
        buffer.set_string(
            top.x + top.width.saturating_sub(right_width),
            top.y,
            right,
            theme.soft(tone).patch(theme.fg(tone)),
        );
    }

    fn draw_footer(
        &mut self,
        frame: &mut Frame,
        footer: Area,
        scene: Option<&Scene>,
        theme: &Theme,
    ) -> Result<(), TuiError> {
        let now = Instant::now();
        self.toasts.retain(|(_, _, at)| now.duration_since(*at) < TOAST_FOR);
        let width = footer.width.saturating_sub(2) as usize;
        let (line, tone) = if let Some((t, tone, _)) = self.toasts.last() {
            (t.clone(), *tone)
        } else {
            let (hints, last) = self.footer_hints(scene).map_err(unlaid)?;
            (on_one_line(&hints, &last, width), Tone::Muted)
        };
        let buffer = frame.buffer_mut();
        buffer.set_style(footer, theme.chrome());
        buffer.set_string(
            footer.x + 1,
            footer.y,
            text::truncate(&line, width),
            theme.chrome().patch(theme.fg(tone)),
        );
        Ok(())
    }

    fn draw_inspector(&self, frame: &mut Frame, area: Area, theme: &Theme) {
        let bold = |t: String, tone: Tone| Line::from(Span::styled(t, theme.fg(tone).add_modifier(Modifier::BOLD)));
        let plain = |t: String, tone: Tone| Line::from(Span::styled(t, theme.fg(tone)));
        let list = |names: std::collections::BTreeSet<String>| {
            if names.is_empty() {
                "none".to_string()
            } else {
                names.into_iter().collect::<Vec<_>>().join(", ")
            }
        };
        let mut lines: Vec<Line> = Vec::new();
        if let Some(diagnostic) = &self.diagnostic {
            lines.push(bold("Not a machine yet".to_string(), Tone::Danger));
            lines.push(plain(diagnostic.clone(), Tone::Ink));
            lines.push(Line::raw(""));
        }
        match self.focused() {
            None => {
                lines.push(plain(format!("{} steps", self.draft.wirings.len()), Tone::Secondary));
                lines.push(plain(format!("Inputs: {}", list(self.draft.input_names())), Tone::Source));
                lines.push(plain(format!("Outputs: {}", list(self.draft.output_names())), Tone::Target));
                lines.push(Line::raw(""));
                lines.push(plain("Focus a node or a step to inspect it.".to_string(), Tone::Muted));
            }
            Some(Focused::Step(w)) => {
                let Some(wiring) = self.draft.wirings.get(w) else {
                    return;
                };
                let machine = self
                    .draft
                    .headers
                    .iter()
                    .any(|h| h.alias() == wiring.cap_alias && matches!(h, DraftHeader::Machine { .. }));
                match self.info.caps.get(&wiring.cap_alias) {
                    _ if machine => {
                        lines.push(bold(wiring.cap_alias.clone(), Tone::Ink));
                        lines.push(plain(format!("'{}' is an included machine", wiring.cap_alias), Tone::Muted));
                    }
                    Some(cap) => {
                        lines.push(bold(cap.title.clone(), Tone::Ink));
                        lines.push(plain(cap.alias.clone(), Tone::Secondary));
                        lines.push(plain(cap.urn.clone(), Tone::Muted));
                    }
                    None => {
                        lines.push(bold(wiring.cap_alias.clone(), Tone::Ink));
                        lines.push(plain(
                            format!("'{}' names no cap: no header declares it and the fabric has no such alias", wiring.cap_alias),
                            Tone::Danger,
                        ));
                    }
                }
                let policy = wiring.policy.to_notation();
                if !policy.is_empty() {
                    lines.push(plain(policy, Tone::Warning));
                }
                lines.push(Line::raw(""));
                lines.push(bold("Sources".to_string(), Tone::Ink));
                for (k, member) in wiring.sources.iter().enumerate() {
                    let value = match &member.value {
                        DraftValue::Node(v) => v.clone(),
                        DraftValue::Constant(c) => c.to_string(),
                    };
                    let shown = match &member.name {
                        Some(n) => format!("{n} = {value}"),
                        None => value,
                    };
                    let selected = k == self.selected_source;
                    lines.push(Line::from(Span::styled(
                        format!("{} {shown}", if selected { '›' } else { ' ' }),
                        if selected {
                            theme.soft(Tone::Accent).patch(theme.fg(Tone::Ink))
                        } else {
                            theme.fg(Tone::Secondary)
                        },
                    )));
                }
                lines.push(Line::raw(""));
                lines.push(bold("Outputs".to_string(), Tone::Ink));
                for target in &wiring.targets {
                    lines.push(plain(
                        match &target.name {
                            Some(n) => format!("  {n} → {}", target.node),
                            None => format!("  {}", target.node),
                        },
                        Tone::Secondary,
                    ));
                }
            }
            Some(Focused::Node(name)) => {
                lines.push(bold(name.clone(), Tone::Ink));
                if let Some((urn, title)) = self.info.media_of.get(&name) {
                    lines.push(plain(title.clone(), Tone::Secondary));
                    lines.push(plain(urn.to_string(), Tone::Muted));
                }
                let makers: Vec<&str> = self
                    .draft
                    .wirings
                    .iter()
                    .filter(|w| w.targets.iter().any(|t| t.node == name))
                    .map(|w| w.cap_alias.as_str())
                    .collect();
                let readers: Vec<&str> = self
                    .draft
                    .wirings
                    .iter()
                    .filter(|w| w.source_nodes().contains(&name.as_str()))
                    .map(|w| w.cap_alias.as_str())
                    .collect();
                lines.push(Line::raw(""));
                lines.push(plain(
                    if makers.is_empty() {
                        "An input of the machine".to_string()
                    } else {
                        format!("Made by {}", makers.join(", "))
                    },
                    Tone::Secondary,
                ));
                lines.push(plain(
                    if readers.is_empty() {
                        "An output of the machine".to_string()
                    } else {
                        format!("Read by {}", readers.join(", "))
                    },
                    Tone::Secondary,
                ));
            }
        }
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .render(area.inner(Margin::new(1, 0)), frame.buffer_mut());
    }
}

fn unlaid(e: LayoutError) -> TuiError {
    TuiError::Inconsistent(format!("the machine cannot be laid out: {e}"))
}

/// The keys of an open palette: what they do in it.
fn palette_hints((up, down): (bool, bool), runs: bool, does: &'static str) -> (Vec<Hint>, Vec<Hint>) {
    let mut hints = vec![Hint::new("type", "to find")];
    if up || down {
        hints.push(Hint::new(format!("{}{}", if up { "↑" } else { "" }, if down { "↓" } else { "" }), "select"));
    }
    if runs {
        hints.push(Hint::new("enter", does));
    }
    (hints, vec![Hint::new("esc", "close")])
}

/// The card's lines, each of at most `width` cells: a group's name, then its
/// keys, going on under them where one line does not hold them all.
fn card_lines(groups: &[(&'static str, Vec<Hint>)], width: usize) -> Vec<String> {
    let indent = groups.iter().map(|(name, _)| text::width(name)).max().unwrap_or(0) + 1;
    let mut lines = Vec::new();
    for (name, hints) in groups {
        let mut line = text::pad(name, indent);
        let mut empty = true;
        for hint in hints {
            let hint = hint.text();
            if !empty && text::width(&line) + 3 + text::width(&hint) > width {
                lines.push(std::mem::replace(&mut line, " ".repeat(indent)));
                empty = true;
            }
            if !empty {
                line.push_str(" · ");
            }
            line.push_str(&hint);
            empty = false;
        }
        lines.push(line);
    }
    lines
}

/// One line across the middle of `area`, on a tone's soft ground.
fn banner(frame: &mut Frame, area: Area, line: &str, theme: &Theme, tone: Tone) {
    let width = area.width.saturating_sub(2) as usize;
    frame.buffer_mut().set_string(
        area.x + 1,
        area.y + area.height / 2,
        text::pad(&text::truncate(line, width), width),
        theme.soft(tone).patch(theme.fg(Tone::Ink)).add_modifier(Modifier::BOLD),
    );
}

/// Edit (or view) a machine until the user closes the editor.
pub async fn edit_session(spec: EditorSpec, settings: TuiSettings) -> Result<EditorOutcome, TuiError> {
    let mut tui = Tui::enter()?;
    edit_session_on(&mut tui, EventStream::new(), spec, settings).await
}

/// [`edit_session`] on any display, reading events from `input`.
pub async fn edit_session_on<D, S>(
    display: &mut D,
    mut input: S,
    spec: EditorSpec,
    settings: TuiSettings,
) -> Result<EditorOutcome, TuiError>
where
    D: Display,
    S: futures_util::Stream<Item = std::io::Result<Event>> + Unpin,
{
    let text = spec.text.clone();
    let draft = MachineDraft::parse(&text)
        .map_err(|e| TuiError::Inconsistent(format!("{} is not machine notation: {e}", spec.path.display())))?;
    // Text that does not resolve still opens: the editor is where it is
    // made to.
    let (info, diagnostic) =
        match resolve(&text, spec.registry.clone(), spec.machines.as_ref(), spec.machine_id.as_deref(), &spec.catalog).await {
            Ok(info) => (info, None),
            Err(why) => {
                let caps = step_caps(&draft, &spec.registry, &spec.catalog).await;
                (DraftInfo { caps, ..DraftInfo::default() }, Some(why))
            }
        };
    let (results, mut answers) = mpsc::unbounded_channel();
    let mut editor = Editor {
        settings,
        saved_text: text.clone(),
        saved_once: false,
        source: SourceBuffer::new(&text),
        text,
        draft,
        info,
        diagnostic,
        undo: Vec::new(),
        redo: Vec::new(),
        graph: GraphView::default(),
        pane: Pane::Graph,
        source_open: false,
        source_dirty: false,
        selected_source: 0,
        cap_palette: None,
        name_prompt: None,
        command_palette: None,
        toasts: Vec::new(),
        confirm_quit: false,
        help: false,
        pending: false,
        checked: HashMap::new(),
        quit: None,
        results,
        spec,
    };
    // Toasts expire on their own: a tick while one shows.
    let mut tick = tokio::time::interval(Duration::from_millis(500));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let mut drawn = Ok(());
        display.draw(|frame| drawn = editor.draw(frame))?;
        drawn?;
        if let Some(outcome) = editor.quit.take() {
            return Ok(outcome);
        }
        // Once the focus and the draft are what was drawn.
        editor.check_ahead();
        tokio::select! {
            event = input.next() => match event {
                Some(Ok(Event::Key(key))) => editor.on_key(key),
                Some(Ok(Event::Mouse(mouse))) => {
                    let before = editor.graph.focus.clone();
                    editor.graph.on_mouse(mouse);
                    if editor.graph.focus != before {
                        editor.selected_source = 0;
                    }
                }
                Some(Ok(Event::Paste(value))) => {
                    if let Some((_, typed)) = &mut editor.name_prompt {
                        typed.push_str(value.trim());
                    } else if editor.pane == Pane::Source && !editor.spec.read_only {
                        editor.source.paste(&value);
                        editor.source_dirty = editor.source.text() != editor.text;
                    }
                }
                Some(Ok(_)) => {}
                Some(Err(e)) => return Err(e.into()),
                // The input ended: nothing more can be asked of the editor.
                None => return Ok(EditorOutcome::Closed { saved: editor.saved_once }),
            },
            Some(answer) = answers.recv() => editor.answered(answer)?,
            _ = tick.tick(), if !editor.toasts.is_empty() => {}
        }
    }
}
