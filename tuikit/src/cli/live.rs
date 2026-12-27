//! Showing runs as they go: inline on a terminal, as lines on a pipe, or as
//! JSON events.
//!
//! How is the model's decision ([`Term::run_view`]): the live view, which
//! draws again in place and clears, only where no other program prints.
//!
//! - **Live** (`--progress auto` on a terminal, or `live`): a compact block
//!   drawn under the command in the normal scrollback — never the alternate
//!   screen — with each step's state and progress, a map's items, and the
//!   last thing the selected step's cartridge said, as tall as that takes.
//!   Keys: Ctrl-C stops, Ctrl-C again aborts, Ctrl-Z suspends, `l` shows the
//!   run's log at every level, ↑ ↓ select a step. The block offers a key only
//!   where pressing it does something: what Ctrl-C does is the run's model's,
//!   and `l`, ↑ and ↓ are offered when what they change is drawn differently.
//!   What a run writes for stdout, when stdout
//!   is the same terminal, and the summary of each run that ends are printed
//!   above the block as ordinary lines; when the runs end the block is
//!   cleared, so the scrollback keeps what happened and nothing else, with
//!   no blank rows where the block was.
//! - **Plain** (`auto` on a pipe, or `plain`): a line for a step when what
//!   it shows changes: it starts, ends or fails, or its progress moves (at
//!   most once a second).
//! - **JSON** (`--json`): every change as a record on stdout.
//! - **None** (`--progress none`): only the summary.

use std::collections::HashMap;
use std::io::Write;
use std::time::{Duration, Instant};

use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style as Paint};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use super::error::{CliError, CliResult};
use super::formal as f;
use super::inline::{Stream, Surface};
use super::log::frame_line;
use super::term::{emit_record, Style, Term};
use super::ways::size_said;
use super::watch::{Changed, MapItems, NoteLine, RunWatch, StepState, Watch};
use capdag::formal::run::control as model;
use capdag::orchestrator::executor::{CartridgeDownload, DownloadNews, DownloadState};
use capdag::orchestrator::observe::RunKey;
use capdag::orchestrator::run_control::{RunAct, RunAsk, RunOutcome, RunPhase};

/// `--progress`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum ProgressChoice {
    /// The live view on a terminal, lines otherwise
    Auto,
    /// The live view
    Live,
    /// A line per change
    Plain,
    /// Only the summary
    None,
}

/// What a person asked from the keyboard while the live view holds the
/// terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    /// Ctrl-C, read as a key: asked of the run.
    Interrupt,
    /// Asked of the view.
    View(ViewKey),
}

/// A key that changes what the live view shows, and not the run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewKey {
    /// `l`: the run's log, or the selected step's last line.
    Log,
    /// ↑: the step before.
    Up,
    /// ↓: the step after.
    Down,
}

/// How runs are shown.
pub enum Shower {
    Live(LiveView),
    Plain(PlainLines),
    Json(JsonRecords),
    /// No progress: the summary, and what the run's steps log.
    Quiet(Style),
    /// A lookup's run (a model search, the models listed): nothing of it is
    /// shown, not even its summary; what it found is the command's output.
    Silent,
}

impl Shower {
    /// How runs are shown: as `choice` says, or not at all for a lookup's run
    /// (`None`).
    pub fn new(term: &Term, choice: Option<ProgressChoice>) -> CliResult<Self> {
        let Some(choice) = choice else { return Ok(Shower::Silent) };
        let asked = match choice {
            ProgressChoice::Auto => f::ProgressFlag::Auto,
            ProgressChoice::Live => f::ProgressFlag::Live,
            ProgressChoice::Plain => f::ProgressFlag::Plain,
            ProgressChoice::None => f::ProgressFlag::None,
        };
        let refused = |why: &str, instead: &str| Err(CliError::usage(format!("--progress live {why}")).hint(instead));
        let plainly = "use --progress plain, or leave --progress out";
        match term.run_view(asked) {
            f::RunView::Records => Ok(Shower::Json(JsonRecords::default())),
            f::RunView::Block => Ok(Shower::Live(LiveView::open(term.style)?)),
            f::RunView::Lines => Ok(Shower::Plain(PlainLines::new(term.style))),
            f::RunView::Summary => Ok(Shower::Quiet(term.style)),
            f::RunView::NeedsTerminal => refused("needs a terminal on stderr", plainly),
            f::RunView::NeedsCursor => refused("needs a terminal that can move its cursor, and TERM is dumb", plainly),
            f::RunView::NeedsStdout => refused(
                "cannot be drawn while another program reads stdout: it would clear what that program prints",
                "leave --progress out for plain lines; or, to keep the live view, write the result to a file with -o <dir> or > instead of the pipe",
            ),
        }
    }

    /// Whether keys arrive through this view (raw mode): Ctrl-C is then a key,
    /// not a signal.
    pub fn reads_keys(&self) -> bool {
        matches!(self, Shower::Live(_))
    }

    /// A signal changed a run: a row, and the log line it added. A log line
    /// (one the watch keeps at the verbosity asked) is said on stderr as
    /// `warning: <step>: <message>`, above the live block, and as a record
    /// alone under `--json`.
    pub fn changed(&mut self, watch: &Watch, key: RunKey, changed: Changed) {
        let Some(run) = watch.runs.get(&key) else { return };
        let log = changed.log.map(|index| &run.logs[index]);
        // The live view draws a live input in its block, with its keys,
        // rather than saying it above.
        let note = changed
            .note
            .map(|index| &run.notes[index])
            .filter(|note| !(matches!(self, Shower::Live(_)) && matches!(note, NoteLine::LiveInput { .. })));
        let said = |style: &Style| {
            let log = log.map(|log| frame_line(&log.level, log.step.as_deref().unwrap_or("machine"), &log.message, style));
            let note = note.map(note_line);
            match (log, note) {
                (Some(log), Some(note)) => Some(format!("{log}{note}")),
                (log, note) => log.or(note),
            }
        };
        match self {
            Shower::Silent => {}
            Shower::Live(view) => {
                if let Some(text) = said(&view.style) {
                    view.said.push((Stream::Stderr, text.into_bytes()));
                }
            }
            Shower::Quiet(style) => {
                if let Some(text) = said(style) {
                    eprint!("{text}");
                }
            }
            Shower::Plain(lines) => {
                if let Some(text) = said(&lines.style) {
                    eprint!("{text}");
                }
                lines.changed(run, changed);
            }
            Shower::Json(records) => {
                if let Some(record) = changed.row.and_then(|index| records.step(run, index)) {
                    emit_record(&record);
                }
                if let Some(log) = changed.log.map(|index| &run.logs[index]) {
                    emit_record(&serde_json::json!({
                        "type": "log",
                        "run": key.run, "strand": key.strand,
                        "step": log.step, "level": log.level, "message": log.message,
                    }));
                }
                if let Some(note) = note {
                    emit_record(&note_record(key, note));
                }
            }
        }
    }

    /// What the run waits for before its steps can start. `-q` says nothing of
    /// it, and a lookup's run is not shown.
    pub fn download(&mut self, news: &DownloadNews) {
        let download = match news {
            DownloadNews::List => {
                if !matches!(self, Shower::Quiet(_) | Shower::Silent) {
                    self.say(
                        &super::ctx::fetching_line("the list of cartridges"),
                        super::ctx::fetching_record("the list of cartridges"),
                    );
                }
                return;
            }
            DownloadNews::Cartridge(download) => download,
        };
        match self {
            Shower::Quiet(_) | Shower::Silent => {}
            Shower::Json(_) => emit_record(&download_record(download)),
            Shower::Plain(lines) => {
                if let Some(line) = download_said(download, &lines.style) {
                    eprintln!("{line}");
                }
            }
            Shower::Live(view) => {
                view.download(download);
                // The block shows it while it goes on; how it ended is kept.
                if matches!(download.state, DownloadState::Installed | DownloadState::Dropped) {
                    let line = download_said(download, &view.style);
                    view.say_lines(line.as_slice());
                }
            }
        }
    }

    /// Something to say about the run as a whole: the stop's verdict, a note.
    pub fn say(&mut self, line: &str, record: serde_json::Value) {
        match self {
            Shower::Live(view) => view.say(line),
            Shower::Plain(_) | Shower::Quiet(_) | Shower::Silent => eprintln!("{line}"),
            Shower::Json(_) => emit_record(&record),
        }
    }

    /// Whether what a run writes for stdout is held for the live view: stdout
    /// is the terminal the block is drawn on, and written under it the text
    /// would land inside the block.
    pub fn holds_results(&self, term: &Term) -> bool {
        matches!(self, Shower::Live(_)) && term.stdout_is_terminal
    }

    /// What a run wrote for stdout, held while the live view is drawn: it is
    /// printed above the block.
    pub fn results(&mut self, text: Vec<u8>) {
        if let Shower::Live(view) = self {
            view.results(text);
        }
    }

    /// Redraw the live view; nothing for the others.
    pub fn tick(&mut self, watch: &Watch, phase: RunPhase) -> CliResult<()> {
        match self {
            Shower::Live(view) => view.draw(watch, phase),
            _ => Ok(()),
        }
    }

    /// The next key, for the live view; never resolves for the others.
    pub async fn key(&mut self) -> Key {
        match self {
            Shower::Live(view) => view.key().await,
            _ => std::future::pending().await,
        }
    }

    /// A key asked of the live view: it changes what the view shows of the
    /// run it shows. The others read no keys.
    pub fn press(&mut self, watch: &Watch, key: ViewKey) {
        if let (Shower::Live(view), Some(run)) = (self, shown_run(watch)) {
            view.viewing = view.viewing.press(key, run);
        }
    }

    /// A run ended: its summary goes to the scrollback, naming the files it
    /// wrote when `names_outputs` (the `run_finished` record always names
    /// them).
    pub fn run_ended(&mut self, watch: &Watch, key: RunKey, outputs: &[String], names_outputs: bool) {
        let Some(run) = watch.runs.get(&key) else { return };
        let named: &[String] = if names_outputs { outputs } else { &[] };
        match self {
            Shower::Silent => {}
            Shower::Json(_) => {
                let (outcome, elapsed) = run.ended.clone().expect("a run is shown ended once it is");
                emit_record(&serde_json::json!({
                    "type": "run_finished",
                    "run": key.run, "strand": key.strand,
                    "label": run.label,
                    "outcome": outcome_word(&outcome),
                    "seconds": elapsed.as_secs_f64(),
                    "outputs": outputs,
                }));
            }
            Shower::Live(view) => view.say_lines(&summary(run, named, &view.style)),
            Shower::Plain(lines) => {
                for line in summary(run, named, &lines.style) {
                    eprintln!("{line}");
                }
            }
            Shower::Quiet(style) => {
                for line in summary(run, named, style) {
                    eprintln!("{line}");
                }
            }
        }
    }

    /// Put the terminal back as it was.
    pub fn close(self) -> CliResult<()> {
        match self {
            Shower::Live(view) => view.close(),
            _ => Ok(()),
        }
    }
}

/// The word an outcome is reported as.
pub fn outcome_word(outcome: &RunOutcome) -> &'static str {
    match outcome {
        RunOutcome::Completed => "completed",
        RunOutcome::Tolerated => "tolerated",
        RunOutcome::Stopped => "stopped",
        RunOutcome::Failed => "failed",
        RunOutcome::Aborted => "aborted",
    }
}

fn state_word(state: &StepState) -> &'static str {
    match state {
        StepState::Waiting => "waiting",
        StepState::Running => "running",
        StepState::Done => "done",
        StepState::Skipped => "skipped",
        StepState::Tolerated => "failed (tolerated)",
        StepState::Failed => "failed",
        StepState::NotRun => "not run",
        StepState::Cancelled => "cancelled",
    }
}

fn row_record(run: &RunWatch, index: usize) -> serde_json::Value {
    let row = &run.rows[index];
    serde_json::json!({
        "type": "step",
        "run": run.key.run, "strand": run.key.strand,
        "index": index,
        "step": row.name,
        "token": row.token,
        "state": state_word(&row.state),
        "progress": row.progress,
        "items": row.map.as_ref().map(|m| serde_json::json!({
            "of": m.of, "started": m.started, "done": m.done, "failed": m.failed, "total": m.total,
        })),
    })
}

/// `3/5 pages` for a map's items.
fn items_text(map: &MapItems) -> String {
    let ended = map.done + map.failed;
    let failed = if map.failed > 0 { format!(", {} failed", map.failed) } else { String::new() };
    match map.total {
        Some(total) => format!("{ended}/{total} {}{failed}", map.of),
        None => format!("{ended}/{} {}{failed}", map.started, map.of),
    }
}

/// The lines a run leaves behind: how it ended, how long it took, what each
/// step did when it did not simply complete, and where the outputs went.
pub fn summary(run: &RunWatch, outputs: &[String], style: &Style) -> Vec<String> {
    let Some((outcome, elapsed)) = run.ended.clone() else { return Vec::new() };
    // A run a person stopped or aborted names what each step did, what ran
    // as well as what did not; any other, only what did not simply complete.
    let every = matches!(outcome, RunOutcome::Stopped | RunOutcome::Aborted);
    let mark = match outcome {
        RunOutcome::Completed => style.good(style.glyph("✓", "+")),
        RunOutcome::Tolerated => style.warning(style.glyph("✓", "+")),
        RunOutcome::Stopped => style.warning(style.glyph("■", "#")),
        RunOutcome::Failed | RunOutcome::Aborted => style.bad(style.glyph("✗", "x")),
    };
    let steps = run.steps;
    let items: usize = run.rows.iter().filter_map(|r| r.map.as_ref()).map(|m| m.done).sum();
    let dot = style.glyph(" · ", ", ");
    let mut head = format!(
        "{mark} {}  {} step{}",
        style.name(&run.label),
        steps,
        if steps == 1 { "" } else { "s" }
    );
    if items > 0 {
        head.push_str(&format!("{dot}{items} item{}", if items == 1 { "" } else { "s" }));
    }
    head.push_str(&format!("{dot}{:.1} s", elapsed.as_secs_f64()));
    match outcome {
        RunOutcome::Completed => {}
        other => head.push_str(&format!("{dot}{}", outcome_word(&other))),
    }
    let mut lines = vec![head];
    for row in &run.rows {
        let said = match row.state {
            StepState::Done if !every => continue,
            ref other => state_word(other),
        };
        let items = row.map.as_ref().map(|m| format!(" ({})", items_text(m))).unwrap_or_default();
        lines.push(format!("  {} {said}{items}", row.name));
    }
    for output in outputs {
        lines.push(format!("  {} {}", style.glyph("→", "->"), style.dim(output)));
    }
    lines
}

/// What the run itself observed, as a person reads it (13.4): its own line,
/// never a log line.
pub fn note_line(note: &NoteLine) -> String {
    match note {
        NoteLine::LiveInput { input, urn, step, .. } => {
            let read = step.as_ref().map(|step| format!(", read by {step} until it is stopped")).unwrap_or_default();
            format!("{input} is live ({urn}){read}: Ctrl-C once stops it, and the run finishes and writes what it captured\n")
        }
        NoteLine::FeedGap { input, item, lost } => {
            format!("{input}: the live feed dropped {lost} item(s) before item {}\n", item + 1)
        }
        NoteLine::Stalled { step, seconds, .. } => format!("{step}: no activity for {seconds}s; still waiting\n"),
        NoteLine::Narrowed { alias, cap, .. } => format!("{alias} \u{2192} {cap}\n"),
    }
}

/// What the run itself observed, as its `--json` record.
pub fn note_record(key: RunKey, note: &NoteLine) -> serde_json::Value {
    match note {
        NoteLine::LiveInput { input, urn, step, token } => serde_json::json!({
            "type": "live_input", "run": key.run, "strand": key.strand,
            "input": input, "urn": urn, "step": step, "token": token,
        }),
        NoteLine::FeedGap { input, item, lost } => serde_json::json!({
            "type": "feed_gap", "run": key.run, "strand": key.strand,
            "input": input, "item": item, "lost": lost,
        }),
        NoteLine::Stalled { step, token, seconds } => serde_json::json!({
            "type": "stalled", "run": key.run, "strand": key.strand,
            "step": step, "token": token, "seconds": seconds,
        }),
        NoteLine::Narrowed { alias, cap, cap_urn, token } => serde_json::json!({
            "type": "narrowed", "run": key.run, "strand": key.strand,
            "alias": alias, "cap": cap, "cap_urn": cap_urn, "token": token,
        }),
    }
}

/// A `step` record for a row each time what it says changes: a signal that
/// touches a row without changing its state, progress or items (a log line,
/// a progress figure said again) writes nothing.
#[derive(Default)]
pub struct JsonRecords {
    /// The record last written of each row.
    written: HashMap<(RunKey, usize), serde_json::Value>,
}

impl JsonRecords {
    /// The record a change to row `index` writes, if it says something the
    /// last one of that row did not.
    fn step(&mut self, run: &RunWatch, index: usize) -> Option<serde_json::Value> {
        let record = row_record(run, index);
        let key = (run.key, index);
        if self.written.get(&key) == Some(&record) {
            return None;
        }
        self.written.insert(key, record.clone());
        Some(record)
    }
}

/// One line on stderr for a step each time what it shows changes: it
/// starts, ends or fails, or its progress moves, at most once a second.
pub struct PlainLines {
    style: Style,
    /// What was last said of each row: its line, its state, and when.
    shown: HashMap<(RunKey, usize), (String, StepState, Instant)>,
}

impl PlainLines {
    fn new(style: Style) -> Self {
        Self {
            style,
            shown: HashMap::new(),
        }
    }

    /// A line for a row when what it shows changed: at once when its state
    /// did, and a second after its last line when only its progress did.
    fn changed(&mut self, run: &RunWatch, changed: Changed) {
        for line in self.said(run, changed, Instant::now()) {
            eprintln!("{line}");
        }
    }

    /// What a change to a row says, at `now`: its line, and for a step that
    /// failed, the last thing its cartridge said.
    fn said(&mut self, run: &RunWatch, changed: Changed, now: Instant) -> Vec<String> {
        let Some(index) = changed.row else { return Vec::new() };
        let r = &run.rows[index];
        let key = (run.key, index);
        let line = plain_line(run, index);
        let say = match self.shown.get(&key) {
            None => true,
            Some((last, state, at)) => {
                *last != line && (*state != r.state || now.duration_since(*at) >= Duration::from_secs(1))
            }
        };
        if !say {
            return Vec::new();
        }
        let mut said = vec![match r.state {
            StepState::Failed => self.style.bad(&line),
            _ => line.clone(),
        }];
        if let (StepState::Failed, Some(last)) = (&r.state, &r.last) {
            said.push(format!("    {last}"));
        }
        self.shown.insert(key, (line, r.state.clone(), now));
        said
    }
}

/// A row as a plain line: `[2/4] transcribe-candle  50%`, numbered among the
/// machine's steps as the closing line counts them; what it waits on
/// in place of its progress while a live input it reads is open, and its
/// state once it is not running.
pub fn plain_line(run: &RunWatch, index: usize) -> String {
    let r = &run.rows[index];
    let waits = run.waits_on(r);
    let shown = match (&r.map, &r.state, &waits) {
        (Some(map), StepState::Running, Some(waits)) => format!("{} {waits}", items_text(map)),
        (Some(map), StepState::Running, None) => items_text(map),
        (Some(map), other, _) => format!("{} ({})", state_word(other), items_text(map)),
        (None, StepState::Running, Some(waits)) => format!("running {waits}"),
        (None, StepState::Running, None) => format!("{:>3.0}%", r.progress * 100.0),
        (None, other, _) => state_word(other).to_string(),
    };
    format!("[{}] {}  {shown}", run.number(index), r.name)
}

/// The terminal could not be drawn on: the run is shown as plain lines.
fn undrawn(problem: &str, error: &std::io::Error) -> CliError {
    CliError::failed(problem).context(error.to_string()).hint("run it again with --progress plain, which draws nothing")
}

/// The inline block: drawn in the scrollback under the command.
pub struct LiveView {
    surface: Surface,
    style: Style,
    viewing: Viewing,
    /// What goes above the block at its next draw, in order, and to which
    /// stream.
    said: Vec<(Stream, Vec<u8>)>,
    /// The cartridges being downloaded, each where it is.
    downloading: Vec<CartridgeDownload>,
}

/// How often the live view looks for a key.
const KEYS_EVERY: Duration = Duration::from_millis(50);

impl LiveView {
    fn open(style: Style) -> CliResult<Self> {
        // A header and the keys, until the run's steps are known.
        let surface = Surface::open(2)
            .map_err(|e| undrawn("the terminal could not be set up for the live view", &e))?;
        Ok(Self {
            surface,
            style,
            viewing: Viewing::default(),
            said: Vec::new(),
            downloading: Vec::new(),
        })
    }

    /// A download moved on: it is a line of the block while it goes on.
    fn download(&mut self, download: &CartridgeDownload) {
        self.downloading.retain(|other| other.cartridge != download.cartridge);
        if !matches!(download.state, DownloadState::Installed | DownloadState::Dropped) {
            self.downloading.push(download.clone());
        }
    }

    /// Lines that go to the scrollback above the block.
    fn say_lines(&mut self, lines: &[String]) {
        for line in lines {
            self.say(line);
        }
    }

    fn say(&mut self, line: &str) {
        self.said.push((Stream::Stderr, format!("{line}\n").into_bytes()));
    }

    /// What a run wrote for stdout, held while the block is drawn on the
    /// same terminal: it goes above the block, as it would without it.
    fn results(&mut self, text: Vec<u8>) {
        if !text.is_empty() {
            self.said.push((Stream::Stdout, text));
        }
    }

    /// The next key that asks something of the run or of the view. Keys are
    /// read here, in the run's own task, and never by a thread of their own:
    /// a thread left reading the terminal would take the answer the block's
    /// draw waits for when it asks where the cursor is.
    async fn key(&mut self) -> Key {
        loop {
            while let Ok(true) = crossterm::event::poll(Duration::ZERO) {
                let Ok(Event::Key(KeyEvent { code, modifiers, kind, .. })) = crossterm::event::read() else { continue };
                if kind != KeyEventKind::Press {
                    continue;
                }
                match (code, modifiers) {
                    (KeyCode::Char('c'), m) if m.contains(KeyModifiers::CONTROL) => return Key::Interrupt,
                    (KeyCode::Char('z'), m) if m.contains(KeyModifiers::CONTROL) => {
                        // Stopped, the run waits with this process; a stop
                        // the terminal could not be given back for is not
                        // taken, and the block is drawn on as it was.
                        let _ = self.surface.suspend();
                    }
                    (KeyCode::Char('l'), m) if !m.contains(KeyModifiers::CONTROL) => return Key::View(ViewKey::Log),
                    (KeyCode::Up, _) => return Key::View(ViewKey::Up),
                    (KeyCode::Down, _) => return Key::View(ViewKey::Down),
                    _ => {}
                }
            }
            tokio::time::sleep(KEYS_EVERY).await;
        }
    }

    fn draw(&mut self, watch: &Watch, phase: RunPhase) -> CliResult<()> {
        let failed = |e: std::io::Error| undrawn("the live view could not be drawn", &e);
        for (stream, text) in std::mem::take(&mut self.said) {
            self.surface.print_above(stream, &text).map_err(failed)?;
        }
        let style = self.style;
        let width = self.surface.width().map_err(failed)?;
        let mut lines = block_lines(watch, phase, &mut self.viewing, style, width);
        // Under the run's name, over its steps: they wait for these.
        let under = lines.len().min(1);
        lines.splice(under..under, self.downloading.iter().map(|download| Line::from(download_line(download, &style))));
        // The block grows to show every line, and does not shrink while the
        // run is shown, so it does not jump.
        let needed = u16::try_from(lines.len()).unwrap_or(u16::MAX);
        if needed > self.surface.height() {
            self.surface.resize(needed).map_err(failed)?;
        }
        self.surface
            .draw(|frame| {
                let area = frame.area();
                let height = needed.min(area.height);
                frame.render_widget(Paragraph::new(lines), Rect { height, ..area });
            })
            .map_err(failed)
    }

    /// Clear the block and give the terminal back; what is still to be said
    /// is printed from the row the block began on.
    fn close(mut self) -> CliResult<()> {
        let said = std::mem::take(&mut self.said);
        self.surface
            .close()
            .map_err(|e| {
                CliError::failed("the terminal could not be given back")
                    .context(e.to_string())
                    .hint("type `reset` to set the terminal right; --progress plain draws nothing on it")
            })?;
        for (stream, text) in said {
            let printed = match stream {
                Stream::Stdout => std::io::stdout().lock().write_all(&text),
                Stream::Stderr => std::io::stderr().lock().write_all(&text),
            };
            printed.map_err(|e| {
                CliError::failed("what the run said could not be printed")
                    .context(e.to_string())
                    .hint("write the results to files instead: run it again with -o <dir>")
            })?;
        }
        Ok(())
    }
}

/// A download as the live view draws it: how much of it came, and of how much
/// where that is known.
fn download_line(download: &CartridgeDownload, style: &Style) -> String {
    let mark = style.glyph("↓", "v");
    let far = match (download.state, download.of) {
        (DownloadState::Checking, _) => "checking it".to_string(),
        (_, Some(of)) if of > 0 => format!(
            "{} of {}  {}",
            size_said(download.bytes),
            size_said(of),
            bar(download.bytes as f32 / of as f32, 10, style)
        ),
        (DownloadState::Started, _) => "waiting for it to come".to_string(),
        _ => format!("{} so far", size_said(download.bytes)),
    };
    format!("{mark} downloading {}  {far}", download.cartridge)
}

/// What plain lines say of a download: its start, with its size where that is
/// known, and its end; nothing between.
fn download_said(download: &CartridgeDownload, style: &Style) -> Option<String> {
    let CartridgeDownload { cartridge, version, state, of, .. } = download;
    match state {
        DownloadState::Started => {
            let size = of.map(|of| format!("{}{}", style.glyph(" · ", ", "), size_said(of))).unwrap_or_default();
            Some(format!("Downloading {cartridge} {version}{size}"))
        }
        DownloadState::Coming | DownloadState::Checking => None,
        DownloadState::Installed => Some(format!("Installed and verified {cartridge}")),
        DownloadState::Dropped => Some(format!("{cartridge} was not installed: its download ended, and nothing of it was kept")),
    }
}

/// A download as its `--json` record.
fn download_record(download: &CartridgeDownload) -> serde_json::Value {
    serde_json::json!({
        "type": "download",
        "cartridge": download.cartridge,
        "version": download.version,
        "state": match download.state {
            DownloadState::Started => "started",
            DownloadState::Coming => "coming",
            DownloadState::Checking => "checking",
            DownloadState::Installed => "installed",
            DownloadState::Dropped => "dropped",
        },
        "bytes": download.bytes,
        "of": download.of,
    })
}

/// The run the block shows: the first that has not ended, else the last.
fn shown_run(watch: &Watch) -> Option<&RunWatch> {
    watch.runs.values().find(|r| r.ended.is_none()).or_else(|| watch.runs.values().last())
}

/// What a person has the block show of the run it shows: the selected step,
/// and whether the run's log is shown in place of that step's last line.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Viewing {
    selected: usize,
    show_log: bool,
}

impl Viewing {
    /// What pressing `key` makes of it on `run`: the one rule for what the
    /// view's keys do, which the keys offered are read from.
    fn press(self, key: ViewKey, run: &RunWatch) -> Viewing {
        let last = run.rows.len().saturating_sub(1);
        match key {
            ViewKey::Log => Viewing { show_log: !self.show_log, ..self },
            ViewKey::Up => Viewing { selected: self.selected.min(last).saturating_sub(1), ..self },
            ViewKey::Down => Viewing { selected: (self.selected + 1).min(last), ..self },
        }
    }

    /// Whether pressing `key` changes what a person can read: what the block
    /// draws of the run, and, for showing the log, a line it holds that is
    /// not already printed above the block.
    fn acts(self, key: ViewKey, run: &RunWatch, style: Style, width: u16) -> bool {
        let pressed = self.press(key, run);
        if key == ViewKey::Log && pressed.show_log {
            return run.heard.iter().any(|line| !line.said);
        }
        run_lines(run, pressed, style, width) != run_lines(run, self, style, width)
    }
}

/// How many steps the block shows at once.
const STEPS_SHOWN: usize = 10;

/// The block's lines: the run being watched, its steps, the selected step's
/// last line (or the run's log), the keys that act.
fn block_lines(watch: &Watch, phase: RunPhase, viewing: &mut Viewing, style: Style, width: u16) -> Vec<Line<'static>> {
    let colour = style.is_colour();
    let paint = |color: Color| if colour { Paint::default().fg(color) } else { Paint::default() };
    let bold = if colour { Paint::default().add_modifier(Modifier::BOLD) } else { Paint::default() };
    let Some(run) = shown_run(watch) else {
        return Vec::new();
    };
    let total = watch.runs.keys().map(|k| k.run).max().map(|m| m + 1).unwrap_or(1);
    let elapsed = run.started.elapsed().as_secs_f64();
    let counter = if total > 1 { format!("  run {}/{total}", run.key.run + 1) } else { String::new() };
    let mut lines = vec![Line::from(vec![
        Span::styled(run.label.clone(), bold),
        Span::raw(format!("{counter}  {elapsed:.1} s")),
    ])];
    // Each live input the run reads, while it is open: what stops it.
    for live in run.live_open() {
        lines.push(Line::from(vec![
            Span::styled(format!("{} ", style.glyph("●", "*")), paint(Color::Red)),
            Span::styled(live.name.clone(), bold),
            Span::raw(format!(" is live{}Ctrl-C stops it, and the run finishes what it captured", style.glyph(" · ", ", "))),
        ]));
    }
    // The run shown changes as runs end: what was selected in one is kept
    // within the next one's steps.
    viewing.selected = viewing.selected.min(run.rows.len().saturating_sub(1));
    lines.extend(run_lines(run, *viewing, style, width));
    lines.push(Line::from(Span::styled(keys_line(phase, run, *viewing, style, width), paint(Color::DarkGray))));
    lines
}

/// The lines the view's keys change: the steps, as many as are shown around
/// the selected one, and the selected step's last line or the run's log.
fn run_lines(run: &RunWatch, viewing: Viewing, style: Style, width: u16) -> Vec<Line<'static>> {
    let colour = style.is_colour();
    let paint = |color: Color| if colour { Paint::default().fg(color) } else { Paint::default() };
    let mut lines = Vec::new();
    let first = viewing.selected.saturating_sub(STEPS_SHOWN - 1);
    for (index, row) in run.rows.iter().enumerate().skip(first).take(STEPS_SHOWN) {
        let (mark, color) = match row.state {
            StepState::Waiting => (style.glyph("·", "."), Color::DarkGray),
            StepState::Running => (style.glyph("◐", "*"), Color::Cyan),
            StepState::Done => (style.glyph("✓", "+"), Color::Green),
            StepState::Skipped => (style.glyph("↷", ">"), Color::DarkGray),
            StepState::Tolerated => (style.glyph("⚠", "!"), Color::Yellow),
            StepState::Failed => (style.glyph("✗", "x"), Color::Red),
            StepState::NotRun => (style.glyph("–", "-"), Color::DarkGray),
            StepState::Cancelled => (style.glyph("✗", "x"), Color::Yellow),
        };
        let detail = match (&row.map, &row.state, run.waits_on(row)) {
            (Some(map), _, Some(waits)) => format!("{} {waits}", items_text(map)),
            (Some(map), _, None) => items_text(map),
            (None, _, Some(waits)) => waits,
            (None, StepState::Running, None) => bar(row.progress, 10, &style),
            (None, other, None) => state_word(other).to_string(),
        };
        let pointer = if index == viewing.selected { style.glyph("›", ">") } else { " " };
        let name_width = (width as usize).saturating_sub(detail.chars().count() + 6).clamp(8, 40);
        let name: String = row.name.chars().take(name_width).collect();
        lines.push(Line::from(vec![
            Span::raw(pointer.to_string()),
            Span::styled(format!("{mark} "), paint(color)),
            Span::raw(format!("{name:<name_width$} ")),
            Span::styled(detail, paint(Color::Gray)),
        ]));
    }
    let hidden: usize =
        run.rows.iter().enumerate().filter(|(index, _)| !(first..first + STEPS_SHOWN).contains(index)).map(|(_, row)| row.steps).sum();
    if hidden > 0 {
        lines.push(Line::from(format!("  {} {hidden} more step{}", style.glyph("…", "..."), if hidden == 1 { "" } else { "s" })));
    }
    let log_lines: Vec<String> = if viewing.show_log {
        run.heard
            .iter()
            .map(|l| format!("{}: {}", l.step.as_deref().unwrap_or("machine"), l.message))
            .collect()
    } else {
        run.rows
            .get(viewing.selected)
            .and_then(|row| row.last.as_ref().map(|said| format!("{}: {said}", row.name)))
            .into_iter()
            .collect()
    };
    for line in log_lines {
        let line: String = line.chars().take(width as usize).collect();
        lines.push(Line::from(Span::styled(line, paint(Color::DarkGray))));
    }
    lines
}

/// The keys line: what the run is doing when it is not simply running, and
/// each key that does something now. What Ctrl-C does, now and pressed
/// again, is the run's model's; the view's keys are offered where
/// [`Viewing::acts`].
fn keys_line(phase: RunPhase, run: &RunWatch, viewing: Viewing, style: Style, width: u16) -> String {
    let mut said: Vec<String> = Vec::new();
    match phase {
        RunPhase::Ended => return String::new(),
        RunPhase::Running => {}
        RunPhase::Stopping => said.push("stopping: nothing new starts, what started finishes".into()),
        RunPhase::Aborting => said.push("aborting: the cartridges are ending".into()),
    }
    let interrupt = |phase: RunPhase| {
        let next = model::next(phase, RunAsk::Interrupt);
        let does = match next.act {
            RunAct::Stop => Some("stop"),
            RunAct::Cancel => Some("abort"),
            RunAct::Kill => Some("end now"),
            RunAct::None | RunAct::Finish => None,
        };
        does.map(|does| (does, next.phase))
    };
    // The stop a run with a live input open waits for is that input's.
    let live = matches!(phase, RunPhase::Running) && run.live_open().next().is_some();
    if let Some((does, then)) = interrupt(phase) {
        said.push(format!("Ctrl-C {does}{}", if live { " the live input" } else { "" }));
        if let Some((again, _)) = interrupt(then) {
            said.push(format!("Ctrl-C twice {again}"));
        }
    }
    if viewing.acts(ViewKey::Log, run, style, width) {
        said.push(if viewing.show_log { "l hide log".into() } else { "l log".into() });
    }
    let up = viewing.acts(ViewKey::Up, run, style, width);
    let down = viewing.acts(ViewKey::Down, run, style, width);
    match (up, down) {
        (true, true) => said.push(style.glyph("↑↓ step", "up/down step").into()),
        (true, false) => said.push(style.glyph("↑ step", "up step").into()),
        (false, true) => said.push(style.glyph("↓ step", "down step").into()),
        (false, false) => {}
    }
    said.join(style.glyph(" · ", ", "))
}

/// `███████░░░` for a fraction.
fn bar(fraction: f32, width: usize, style: &Style) -> String {
    let fraction = fraction.clamp(0.0, 1.0);
    let filled = ((fraction * width as f32).round() as usize).min(width);
    format!(
        "{}{} {:>3.0}%",
        style.glyph("█", "#").repeat(filled),
        style.glyph("░", "-").repeat(width - filled),
        fraction * 100.0
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn download(state: DownloadState, bytes: u64, of: Option<u64>) -> CartridgeDownload {
        CartridgeDownload { cartridge: "ggufcartridge".into(), version: "1.451.1462".into(), state, bytes, of }
    }

    // TEST20246: a download says its name, its size and how far it is; of one
    // whose size is not known, only what has come. Plain lines say its start
    // and its end, and nothing between.
    #[test]
    fn test20246_a_download_says_how_far_it_is() {
        let style = Style::plain();
        let live = |state, bytes, of| download_line(&download(state, bytes, of), &style);
        let half = live(DownloadState::Coming, 481_000_000, Some(962_000_000));
        assert!(half.starts_with("↓ downloading ggufcartridge  481 MB of 962 MB  "), "{half}");
        let unknown = live(DownloadState::Coming, 481_000_000, None);
        assert_eq!(unknown, "↓ downloading ggufcartridge  481 MB so far");
        assert!(!unknown.contains('%') && !live(DownloadState::Started, 0, None).contains('0'));

        let said = |state, of| download_said(&download(state, 5, of), &style);
        assert_eq!(said(DownloadState::Started, Some(962_000_000)).unwrap(), "Downloading ggufcartridge 1.451.1462 · 962 MB");
        assert_eq!(said(DownloadState::Started, None).unwrap(), "Downloading ggufcartridge 1.451.1462");
        assert_eq!(said(DownloadState::Coming, Some(9)), None);
        assert_eq!(said(DownloadState::Checking, Some(9)), None);
        assert_eq!(said(DownloadState::Installed, Some(9)).unwrap(), "Installed and verified ggufcartridge");
        assert!(said(DownloadState::Dropped, Some(9)).unwrap().contains("nothing of it was kept"));

        let record = download_record(&download(DownloadState::Coming, 5, None));
        assert_eq!((&record["type"], &record["state"], &record["bytes"]), (&"download".into(), &"coming".into(), &5.into()));
        assert!(record["of"].is_null(), "a size nothing says is null, never a guess: {record}");
    }

    // TEST20116: a map's items read as how many ended of how many, and a
    // failed item is counted as failed.
    #[test]
    fn test20116_items_read_as_ended_of_total() {
        let map = MapItems { started: 5, done: 3, failed: 0, total: None, current: None, of: "pages".into() };
        assert_eq!(items_text(&map), "3/5 pages");
        let map = MapItems { started: 5, done: 3, failed: 1, total: Some(5), current: None, of: "pages".into() };
        assert_eq!(items_text(&map), "4/5 pages, 1 failed");
    }

    fn run_of(steps: usize) -> RunWatch {
        RunWatch {
            key: RunKey { run: 0, strand: 0 },
            label: "report.pdf".into(),
            steps,
            rows: (0..steps)
                .map(|n| super::super::watch::Row {
                    token: format!("step_{n}"),
                    name: format!("step-{n}"),
                    map: None,
                    state: StepState::Waiting,
                    progress: 0.0,
                    last: None,
                    changed: Instant::now(),
                    body: Vec::new(),
                    steps: 1,
                    reads: Vec::new(),
                })
                .collect(),
            logs: Vec::new(),
            heard: Default::default(),
            notes: Vec::new(),
            live: Vec::new(),
            node_names: HashMap::new(),
            started: Instant::now(),
            ended: None,
        }
    }

    fn text(lines: &[Line<'static>]) -> String {
        lines.iter().map(|line| line.spans.iter().map(|s| s.content.as_ref()).collect::<String>() + "\n").collect()
    }

    fn heard(said: bool) -> super::super::watch::LogLine {
        super::super::watch::LogLine { step: Some("step-0".into()), level: "debug".into(), message: "page 1 read".into(), said }
    }

    // TEST24408: the live view offers ↑ and ↓ only where the selection moves,
    // and scrolls its ten steps to keep the selected one drawn, so ↓ reaches
    // the last of twelve; a run of one step offers neither.
    #[test]
    fn test24408_the_arrows_are_offered_where_they_move() {
        let style = Style::plain();
        let run = run_of(12);
        let mut viewing = Viewing::default();
        let keys = keys_line(RunPhase::Running, &run, viewing, style, 100);
        assert!(keys.ends_with("↓ step") && !keys.contains('↑'), "{keys}");
        for _ in 0..11 {
            assert!(viewing.acts(ViewKey::Down, &run, style, 100));
            viewing = viewing.press(ViewKey::Down, &run);
        }
        let drawn = text(&run_lines(&run, viewing, style, 100));
        assert!(drawn.contains("›· step-11"), "the selected step is drawn:\n{drawn}");
        assert!(!drawn.contains("step-0 "), "the first steps have scrolled away:\n{drawn}");
        assert!(!viewing.acts(ViewKey::Down, &run, style, 100), "nothing is after the last step");
        let keys = keys_line(RunPhase::Running, &run, viewing, style, 100);
        assert!(keys.ends_with("↑ step") && !keys.contains('↓'), "{keys}");
        let one = run_of(1);
        let keys = keys_line(RunPhase::Running, &one, Viewing::default(), style, 100);
        assert_eq!(keys, "Ctrl-C stop · Ctrl-C twice abort", "a run of one step that logs nothing offers Ctrl-C alone");
    }

    // TEST24409: l is offered once the run has logged a line not printed above
    // the block, shows the run's log in place of the selected step's last line,
    // and is offered again to hide it; Ctrl-C is offered as what the run's
    // model does with it in each phase, and nothing once the run has ended.
    #[test]
    fn test24409_l_is_offered_for_what_is_not_printed_and_ctrl_c_as_the_model_says() {
        let style = Style::plain();
        let mut run = run_of(1);
        run.heard.push_back(heard(true));
        let viewing = Viewing::default();
        assert!(!viewing.acts(ViewKey::Log, &run, style, 100), "a line printed above the block is nothing more to show");
        run.heard.push_back(heard(false));
        assert!(keys_line(RunPhase::Running, &run, viewing, style, 100).ends_with("l log"));
        let shown = viewing.press(ViewKey::Log, &run);
        assert!(text(&run_lines(&run, shown, style, 100)).contains("step-0: page 1 read"));
        assert!(!text(&run_lines(&run, viewing, style, 100)).contains("page 1 read"));
        assert!(keys_line(RunPhase::Running, &run, shown, style, 100).ends_with("l hide log"));
        assert_eq!(shown.press(ViewKey::Log, &run), viewing);
        let quiet = run_of(1);
        let phases = [
            (RunPhase::Running, "Ctrl-C stop · Ctrl-C twice abort"),
            (RunPhase::Stopping, "stopping: nothing new starts, what started finishes · Ctrl-C abort · Ctrl-C twice end now"),
            (RunPhase::Aborting, "aborting: the cartridges are ending · Ctrl-C end now"),
            (RunPhase::Ended, ""),
        ];
        for (phase, keys) in phases {
            assert_eq!(keys_line(phase, &quiet, Viewing::default(), style, 100), keys);
        }
    }

    /// A live transcription, watched: `mic` is the
    /// microphone, read by frames2wav, transcribed, collected and saved.
    async fn live_transcription() -> (Watch, RunKey, String) {
        use capdag::orchestrator::machine_plan::{ResolvedNotation, RunInputs};
        let scenarios = crate::scenario::world::Scenarios::bundled();
        let world = scenarios.world("ordinary").expect("the ordinary world");
        let fabric = scenarios.fabric(&world.fabric).expect("its fabric");
        let host = crate::scenario::host::ScenarioHost::new("ordinary", world, fabric, std::path::Path::new("/nonexistent"), 1.0)
            .expect("the world is served");
        let registry = host.registry();
        let notation = "[mic -> frames2wav -> wav][wav -> transcribe-candle -> windows]\
                        [windows -> collect-json2array -> list][list -> save-as-json -> transcript]";
        let resolved = ResolvedNotation::resolve(notation, registry.clone()).await.expect("the machine resolves");
        let inputs = RunInputs { sequences: ["mic".to_string()].into(), media: HashMap::new() };
        let strand = resolved.plan(0, &inputs).await.expect("the machine plans with mic live");
        let mic = strand.input_slots()["mic"].clone();
        let key = RunKey { run: 0, strand: 0 };
        let mut watch = Watch::new(0);
        watch.add_run(key, "transcribe".into(), &strand, &registry).expect("the run is watched");
        (watch, key, mic)
    }

    fn token(watch: &Watch, key: RunKey, step: &str) -> String {
        watch.runs[&key].rows.iter().find(|row| row.name == step).expect("the step is a row").token.clone()
    }

    fn progress(key: RunKey, token: &str, progress: f32) -> capdag::orchestrator::observe::RunEvent {
        capdag::orchestrator::observe::RunEvent {
            key,
            signal: capdag::orchestrator::observe::RunSignal::StepProgress {
                token_id: token.to_string(),
                cap_urn: String::new(),
                progress,
            },
        }
    }

    fn opened(key: RunKey, token: &str, mic: &str) -> capdag::orchestrator::observe::RunEvent {
        capdag::orchestrator::observe::RunEvent {
            key,
            signal: capdag::orchestrator::observe::RunSignal::Note(capdag::RunNote::LiveInput {
                step_token_id: token.parse().expect("a step token"),
                input: mic.to_string(),
                reference_urn: "media:audio;live;microphone".to_string(),
            }),
        }
    }

    // TEST8979: a run with a live input, on plain lines, says once as the
    // input opens which input is live and that one Ctrl-C stops it; shows
    // the step reading it, and each step after it, running until the input
    // is stopped, once each however often their progress repeats; and once
    // the input is stopped, shows progress again. Its summary, stopped,
    // names what ran: every step done, none "not run".
    #[tokio::test]
    async fn test8979_a_live_input_run_says_what_is_live_and_its_summary_names_what_ran() {
        let (mut watch, key, mic) = live_transcription().await;
        let steps = ["frames2wav", "transcribe-candle", "collect-json2array", "save-as-json"];
        let names: Vec<&str> = watch.runs[&key].rows.iter().map(|row| row.name.as_str()).collect();
        assert_eq!(names, steps);
        let tokens: Vec<String> = steps.iter().map(|step| token(&watch, key, step)).collect();
        let mut lines = PlainLines::new(Style::plain());
        let start = Instant::now();
        let mut said: Vec<String> = Vec::new();
        let mut play = |watch: &mut Watch, event: capdag::orchestrator::observe::RunEvent, at: u64| {
            let changed = watch.apply(&event).expect("the signal folds in");
            let run = &watch.runs[&key];
            if let Some(note) = changed.note {
                said.push(note_line(&run.notes[note]).trim_end().to_string());
            }
            said.extend(lines.said(run, changed, start + Duration::from_secs(at)));
        };
        // The executor starts every step of the chain, and the head's
        // request carries the live reference.
        play(&mut watch, opened(key, &tokens[0], &mic), 0);
        for token in &tokens {
            play(&mut watch, progress(key, token, 0.0), 0);
        }
        // The transcriber's own progress, and its keepalive repeating 50%
        // every few seconds while the microphone stays open.
        for (at, value) in [(1, 0.0), (2, 0.05), (4, 0.5), (9, 0.5), (14, 0.5), (19, 0.5)] {
            play(&mut watch, progress(key, &tokens[1], value), at);
        }
        // Ctrl-C: the live input closes; what started finishes.
        watch.close_live_inputs();
        play(&mut watch, progress(key, &tokens[1], 0.5), 25);
        play(&mut watch, progress(key, &tokens[1], 1.0), 27);
        assert_eq!(
            said,
            [
                "mic is live (media:audio;live;microphone), read by frames2wav until it is stopped: Ctrl-C once \
                 stops it, and the run finishes and writes what it captured",
                "[1/4] frames2wav  running until mic is stopped",
                "[2/4] transcribe-candle  running until mic is stopped",
                "[3/4] collect-json2array  running until mic is stopped",
                "[4/4] save-as-json  running until mic is stopped",
                "[2/4] transcribe-candle   50%",
                "[2/4] transcribe-candle  done",
            ]
        );
        watch.end_run(key, RunOutcome::Stopped).expect("the run ends");
        let summary = summary(&watch.runs[&key], &[], &Style::plain());
        assert!(summary[0].ends_with("· stopped"), "{summary:?}");
        assert_eq!(
            &summary[1..],
            ["  frames2wav done", "  transcribe-candle done", "  collect-json2array done", "  save-as-json done"]
        );
    }

    // TEST8980: the live input as the other modes show it: under --json, one
    // `live_input` record naming the input, its source and the step reading
    // it; in the live view, a line in the block while it is open and the
    // keys that stop it, both gone once it is stopped, and the step reading
    // it shown running until it is stopped.
    #[tokio::test]
    async fn test8980_json_and_the_live_view_show_the_live_input() {
        let (mut watch, key, mic) = live_transcription().await;
        let frames = token(&watch, key, "frames2wav");
        let changed = watch.apply(&opened(key, &frames, &mic)).expect("the note folds in");
        watch.apply(&progress(key, &frames, 0.0)).expect("the start folds in");
        let run = &watch.runs[&key];
        assert_eq!(
            note_record(key, &run.notes[changed.note.expect("a note")]),
            serde_json::json!({
                "type": "live_input", "run": 0, "strand": 0, "input": "mic",
                "urn": "media:audio;live;microphone", "step": "frames2wav", "token": frames,
            })
        );
        let block = |watch: &Watch| -> Vec<String> {
            block_lines(watch, RunPhase::Running, &mut Viewing::default(), Style::plain(), 120)
                .into_iter()
                .map(|line| line.spans.iter().map(|span| span.content.to_string()).collect::<String>())
                .collect()
        };
        let open = block(&watch);
        assert_eq!(open[1], "● mic is live · Ctrl-C stops it, and the run finishes what it captured", "{open:?}");
        assert!(open[2].contains("frames2wav") && open[2].ends_with("until mic is stopped"), "{open:?}");
        assert_eq!(open.last().unwrap(), "Ctrl-C stop the live input · Ctrl-C twice abort · ↓ step");
        watch.close_live_inputs();
        let closed = block(&watch);
        assert!(closed.iter().all(|line| !line.contains("is live") && !line.contains("until mic")), "{closed:?}");
        assert_eq!(closed.last().unwrap(), "Ctrl-C stop · Ctrl-C twice abort · ↓ step");
    }

    // TEST24884: a plain line numbers a step among the machine's steps, as
    // many as the closing line counts: of three steps, two of them in a map
    // over what the first gives, the first is 1/3 and the map 2-3/3.
    #[tokio::test]
    async fn test24884_plain_lines_number_the_steps_the_closing_line_counts() {
        use capdag::orchestrator::machine_plan::{ResolvedNotation, RunInputs};
        let scenarios = crate::scenario::world::Scenarios::bundled();
        let world = scenarios.world("ordinary").expect("the ordinary world");
        let registry = scenarios.fabric(&world.fabric).expect("its fabric").registry().expect("its registry");
        let notation = "[doc -> disbind-pdf -> pages]\
                        [(pages, for=\"a reader in a hurry\") -> summarize-en -> short]\
                        [(short, for=\"a child\") -> summarize-en -> shorter]";
        let resolved = ResolvedNotation::resolve(notation, registry.clone()).await.expect("the machine resolves");
        let strand = resolved.plan(0, &RunInputs::declared()).await.expect("the machine plans");
        let key = RunKey { run: 0, strand: 0 };
        let mut watch = Watch::new(0);
        watch.add_run(key, "report.pdf".into(), &strand, &registry).expect("the run is watched");
        let run = &watch.runs[&key];
        assert_eq!(run.rows.len(), 2, "the step, and the map of the other two");
        assert_eq!(plain_line(run, 0), "[1/3] disbind-pdf  waiting");
        assert!(plain_line(run, 1).starts_with("[2-3/3] summarize-en → summarize-en  "), "{}", plain_line(run, 1));
        watch.end_run(key, RunOutcome::Completed).expect("the run ends");
        let closing = summary(&watch.runs[&key], &[], &Style::plain());
        assert!(closing[0].contains("  3 steps"), "{closing:?}");
    }

    // TEST24882: an input is live only while it can still give: one whose
    // feed ended by itself is no longer waited on, and one a step starts to
    // read after the run was asked to stop is never said to be live.
    #[tokio::test]
    async fn test24882_an_input_that_ended_or_opens_after_a_stop_is_not_live() {
        use capdag::orchestrator::observe::{RunEvent, RunSignal};
        let (mut watch, key, mic) = live_transcription().await;
        let frames = token(&watch, key, "frames2wav");
        watch.apply(&opened(key, &frames, &mic)).expect("the note folds in");
        watch.apply(&progress(key, &frames, 0.0)).expect("the start folds in");
        assert_eq!(watch.runs[&key].waits_on(&watch.runs[&key].rows[0]).as_deref(), Some("until mic is stopped"));
        let tally = capdag::bifaci::live_feed::LiveFeedTally {
            reference_urn: "media:audio;live;microphone".to_string(),
            device: None,
            items: 2,
            bytes: 8,
            overruns: 0,
        };
        let ended = RunEvent { key, signal: RunSignal::Note(capdag::RunNote::LiveFeedEnded { input: mic.clone(), tally }) };
        watch.apply(&ended).expect("the end folds in");
        assert_eq!(watch.runs[&key].live_open().count(), 0);
        assert_eq!(watch.runs[&key].waits_on(&watch.runs[&key].rows[0]), None);

        let (mut watch, key, mic) = live_transcription().await;
        let frames = token(&watch, key, "frames2wav");
        watch.close_live_inputs();
        let changed = watch.apply(&opened(key, &frames, &mic)).expect("the note folds in");
        assert_eq!(changed, Changed::NOTHING, "nothing says Ctrl-C stops what is already stopped");
        assert_eq!(watch.runs[&key].live_open().count(), 0);
    }

    // TEST8981: under --json a step record is written each time what it
    // says changes and at no other time: the start the executor reports and
    // the cartridge's own progress 0 after it, a keepalive repeating 50%, and
    // a warning the step logs, write one record each for what is new.
    #[tokio::test]
    async fn test8981_json_writes_a_step_record_only_when_it_changes() {
        let (mut watch, key, _) = live_transcription().await;
        let transcribe = token(&watch, key, "transcribe-candle");
        let warning = capdag::orchestrator::observe::RunEvent {
            key,
            signal: capdag::orchestrator::observe::RunSignal::Log(capdag::PipelineLogRecord {
                step_token_id: Some(transcribe.parse().expect("a step token")),
                cap_urn: None,
                level: "warn".into(),
                attribution_class: capdag::failure::AttributionClass::Input,
                message: "the window is short".into(),
                meta: None,
                body_index: None,
                arg_urn: None,
            }),
        };
        let mut records = JsonRecords::default();
        let mut written: Vec<(String, f64)> = Vec::new();
        let events = [0.0, 0.0, 0.05, 0.5, 0.5, 0.5]
            .into_iter()
            .map(|value| progress(key, &transcribe, value))
            .chain([warning])
            .chain([progress(key, &transcribe, 0.5), progress(key, &transcribe, 1.0)]);
        for event in events {
            let changed = watch.apply(&event).expect("the signal folds in");
            let run = &watch.runs[&key];
            if let Some(record) = changed.row.and_then(|index| records.step(run, index)) {
                written.push((record["state"].as_str().unwrap().to_string(), record["progress"].as_f64().unwrap()));
            }
        }
        let said: Vec<(&str, f64)> = written.iter().map(|(state, progress)| (state.as_str(), *progress)).collect();
        assert_eq!(said, [("running", 0.0), ("running", 0.05f32 as f64), ("running", 0.5), ("done", 1.0)]);
    }

    // TEST20117: the progress bar fills in proportion and states the percent,
    // never past the whole.
    #[test]
    fn test20117_progress_bar() {
        let style = Style::plain();
        assert_eq!(bar(0.5, 10, &style), "█████░░░░░  50%");
        assert_eq!(bar(1.2, 4, &style), "████ 100%", "progress past the whole is shown as the whole");
    }
}
