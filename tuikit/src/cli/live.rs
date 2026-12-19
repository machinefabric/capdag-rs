//! Showing runs as they go: inline on a terminal, as lines on a pipe, or as
//! JSON events.
//!
//! - **Live** (`--progress auto` on a terminal, or `live`): a compact block
//!   drawn under the command in the normal scrollback — never the alternate
//!   screen — with each step's state and progress, a map's items, and the
//!   last thing the selected step's cartridge said, as tall as that takes.
//!   Keys: Ctrl-C stops, Ctrl-C again aborts, Ctrl-Z suspends, `l` shows more
//!   of the log, ↑ ↓ select a step. What a run writes for stdout, when stdout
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
use super::inline::{Stream, Surface};
use super::log::frame_line;
use super::term::{emit_record, Style, Term};
use super::watch::{Changed, MapItems, NoteLine, RunWatch, StepState, Watch};
use capdag::orchestrator::observe::RunKey;
use capdag::orchestrator::run_control::{RunOutcome, RunPhase};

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

/// What a person asked of the run from the keyboard: Ctrl-C, read as a key
/// while the live view holds the terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Interrupt,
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
        if term.json {
            return Ok(Shower::Json(JsonRecords::default()));
        }
        Ok(match choice {
            ProgressChoice::None => Shower::Quiet(term.style),
            ProgressChoice::Plain => Shower::Plain(PlainLines::new(term.style)),
            ProgressChoice::Auto if !(term.interactive && term.stderr_is_terminal) => {
                if term.verbosity < 0 {
                    Shower::Quiet(term.style)
                } else {
                    Shower::Plain(PlainLines::new(term.style))
                }
            }
            ProgressChoice::Auto | ProgressChoice::Live => {
                if !term.stderr_is_terminal {
                    return Err(CliError::usage("--progress live needs a terminal on stderr")
                        .hint("use --progress plain, or leave --progress out"));
                }
                if term.dumb {
                    return Err(CliError::usage("--progress live needs a terminal that can move its cursor, and TERM is dumb")
                        .hint("use --progress plain, or leave --progress out"));
                }
                Shower::Live(LiveView::open(term.style)?)
            }
        })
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
    pub async fn key(&mut self) -> Option<Key> {
        match self {
            Shower::Live(view) => view.key().await,
            _ => std::future::pending().await,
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
    let steps = run.rows.len();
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

/// A row as a plain line: `[2/4] transcribe-candle  50%`, what it waits on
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
    format!("[{}/{}] {}  {shown}", index + 1, run.rows.len(), r.name)
}

/// The inline block: drawn in the scrollback under the command.
pub struct LiveView {
    surface: Surface,
    style: Style,
    selected: usize,
    show_log: bool,
    /// What goes above the block at its next draw, in order, and to which
    /// stream.
    said: Vec<(Stream, Vec<u8>)>,
}

/// How often the live view looks for a key.
const KEYS_EVERY: Duration = Duration::from_millis(50);

impl LiveView {
    fn open(style: Style) -> CliResult<Self> {
        // A header and the keys, until the run's steps are known.
        let surface = Surface::open(2)
            .map_err(|e| CliError::failed("the terminal could not be set up for the live view").context(e.to_string()))?;
        Ok(Self {
            surface,
            style,
            selected: 0,
            show_log: false,
            said: Vec::new(),
        })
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

    /// The next key that asks something of the run. Keys are read here, in
    /// the run's own task, and never by a thread of their own: a thread left
    /// reading the terminal would take the answer the block's draw waits
    /// for when it asks where the cursor is.
    async fn key(&mut self) -> Option<Key> {
        loop {
            while let Ok(true) = crossterm::event::poll(Duration::ZERO) {
                let Ok(Event::Key(KeyEvent { code, modifiers, kind, .. })) = crossterm::event::read() else { continue };
                if kind != KeyEventKind::Press {
                    continue;
                }
                match (code, modifiers) {
                    (KeyCode::Char('c'), m) if m.contains(KeyModifiers::CONTROL) => return Some(Key::Interrupt),
                    (KeyCode::Char('z'), m) if m.contains(KeyModifiers::CONTROL) => {
                        // Stopped, the run waits with this process; a stop
                        // the terminal could not be given back for is not
                        // taken, and the block is drawn on as it was.
                        let _ = self.surface.suspend();
                    }
                    (KeyCode::Char('l'), _) => self.show_log = !self.show_log,
                    (KeyCode::Up, _) => self.selected = self.selected.saturating_sub(1),
                    (KeyCode::Down, _) => self.selected += 1,
                    _ => {}
                }
            }
            tokio::time::sleep(KEYS_EVERY).await;
        }
    }

    fn draw(&mut self, watch: &Watch, phase: RunPhase) -> CliResult<()> {
        let failed = |e: std::io::Error| CliError::failed("the live view could not be drawn").context(e.to_string());
        for (stream, text) in std::mem::take(&mut self.said) {
            self.surface.print_above(stream, &text).map_err(failed)?;
        }
        let style = self.style;
        let show_log = self.show_log;
        let width = self.surface.width().map_err(failed)?;
        let lines = block_lines(watch, phase, &mut self.selected, show_log, style, width);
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
            .map_err(|e| CliError::failed("the terminal could not be given back").context(e.to_string()))?;
        for (stream, text) in said {
            let printed = match stream {
                Stream::Stdout => std::io::stdout().lock().write_all(&text),
                Stream::Stderr => std::io::stderr().lock().write_all(&text),
            };
            printed.map_err(|e| CliError::failed("what the run said could not be printed").context(e.to_string()))?;
        }
        Ok(())
    }
}

/// The block's lines: the run being watched, its steps, the selected step's
/// last line (or more of the log), the keys.
fn block_lines(
    watch: &Watch,
    phase: RunPhase,
    selected: &mut usize,
    show_log: bool,
    style: Style,
    width: u16,
) -> Vec<Line<'static>> {
    let colour = style.is_colour();
    let paint = |color: Color| if colour { Paint::default().fg(color) } else { Paint::default() };
    let bold = if colour { Paint::default().add_modifier(Modifier::BOLD) } else { Paint::default() };
    let mut lines = Vec::new();
    // The run to show: the first that has not ended, else the last.
    let Some(run) = watch.runs.values().find(|r| r.ended.is_none()).or_else(|| watch.runs.values().last()) else {
        return lines;
    };
    let total = watch.runs.keys().map(|k| k.run).max().map(|m| m + 1).unwrap_or(1);
    let elapsed = run.started.elapsed().as_secs_f64();
    let counter = if total > 1 { format!("  run {}/{total}", run.key.run + 1) } else { String::new() };
    lines.push(Line::from(vec![
        Span::styled(run.label.clone(), bold),
        Span::raw(format!("{counter}  {elapsed:.1} s")),
    ]));
    // Each live input the run reads, while it is open: what stops it.
    for live in run.live_open() {
        lines.push(Line::from(vec![
            Span::styled(format!("{} ", style.glyph("●", "*")), paint(Color::Red)),
            Span::styled(live.name.clone(), bold),
            Span::raw(" is live · Ctrl-C stops it, and the run finishes what it captured"),
        ]));
    }
    *selected = (*selected).min(run.rows.len().saturating_sub(1));
    for (index, row) in run.rows.iter().enumerate().take(10) {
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
        let pointer = if index == *selected { style.glyph("›", ">") } else { " " };
        let name_width = (width as usize).saturating_sub(detail.chars().count() + 6).clamp(8, 40);
        let name: String = row.name.chars().take(name_width).collect();
        lines.push(Line::from(vec![
            Span::raw(format!("{pointer}")),
            Span::styled(format!("{mark} "), paint(color)),
            Span::raw(format!("{name:<name_width$} ")),
            Span::styled(detail, paint(Color::Gray)),
        ]));
    }
    if run.rows.len() > 10 {
        lines.push(Line::from(format!("  … {} more steps", run.rows.len() - 10)));
    }
    let log_lines: Vec<String> = if show_log {
        run.logs
            .iter()
            .rev()
            .take(4)
            .rev()
            .map(|l| format!("{}: {}", l.step.as_deref().unwrap_or("machine"), l.message))
            .collect()
    } else {
        run.rows
            .get(*selected)
            .and_then(|row| row.last.as_ref().map(|said| format!("{}: {said}", row.name)))
            .into_iter()
            .collect()
    };
    for line in log_lines {
        let line: String = line.chars().take(width as usize).collect();
        lines.push(Line::from(Span::styled(line, paint(Color::DarkGray))));
    }
    let live = run.live_open().next().is_some();
    let keys = match phase {
        RunPhase::Running if live => style.glyph(
            "Ctrl-C stop the live input · Ctrl-C twice abort · l log · ↑↓ step",
            "Ctrl-C stop the live input, Ctrl-C twice abort, l log, up/down step",
        ),
        RunPhase::Running => style.glyph("Ctrl-C stop · Ctrl-C twice abort · l log · ↑↓ step", "Ctrl-C stop, Ctrl-C twice abort, l log, up/down step"),
        RunPhase::Stopping => "stopping: nothing new starts, what started finishes · Ctrl-C abort",
        RunPhase::Aborting => "aborting: the cartridges are ending · Ctrl-C end now",
        RunPhase::Ended => "",
    };
    lines.push(Line::from(Span::styled(keys.to_string(), paint(Color::DarkGray))));
    lines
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

    // TEST20116: a map's items read as how many ended of how many, and a
    // failed item is counted as failed.
    #[test]
    fn test20116_items_read_as_ended_of_total() {
        let map = MapItems { started: 5, done: 3, failed: 0, total: None, current: None, of: "pages".into() };
        assert_eq!(items_text(&map), "3/5 pages");
        let map = MapItems { started: 5, done: 3, failed: 1, total: Some(5), current: None, of: "pages".into() };
        assert_eq!(items_text(&map), "4/5 pages, 1 failed");
    }

    /// The run of the musher's live transcription, watched: `mic` is the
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
            block_lines(watch, RunPhase::Running, &mut 0, false, Style::plain(), 120)
                .into_iter()
                .map(|line| line.spans.iter().map(|span| span.content.to_string()).collect::<String>())
                .collect()
        };
        let open = block(&watch);
        assert_eq!(open[1], "● mic is live · Ctrl-C stops it, and the run finishes what it captured", "{open:?}");
        assert!(open[2].contains("frames2wav") && open[2].ends_with("until mic is stopped"), "{open:?}");
        assert_eq!(open.last().unwrap(), "Ctrl-C stop the live input · Ctrl-C twice abort · l log · ↑↓ step");
        watch.close_live_inputs();
        let closed = block(&watch);
        assert!(closed.iter().all(|line| !line.contains("is live") && !line.contains("until mic")), "{closed:?}");
        assert_eq!(closed.last().unwrap(), "Ctrl-C stop · Ctrl-C twice abort · l log · ↑↓ step");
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
