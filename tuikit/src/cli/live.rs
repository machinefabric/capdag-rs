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

use std::collections::{HashMap, HashSet};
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
use super::watch::{over, Changed, MapWatch, NoteLine, Row, RowItems, RunWatch, StepState, Watch};
use capdag::formal::run::control as model;
use capdag::orchestrator::executor::{CartridgeDownload, DownloadNews, DownloadState, ModelDownload, ModelDownloadState};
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
                lines.changed(run, &changed);
            }
            Shower::Json(records) => {
                for index in &changed.rows {
                    if let Some(record) = records.step(run, *index) {
                        emit_record(&record);
                    }
                    if let Some(record) = records.model(run, *index) {
                        emit_record(&record);
                    }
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
            DownloadNews::Model(download) => return self.model_download(download),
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

    /// The download of a model a step asked for, shown as a cartridge's is: by
    /// its name, how much of how much came and how fast, to its end.
    fn model_download(&mut self, download: &ModelDownload) {
        let ended = download.state != ModelDownloadState::Coming;
        match self {
            Shower::Quiet(_) | Shower::Silent => {}
            Shower::Json(_) => emit_record(&model_record(download)),
            Shower::Plain(lines) => {
                if let Some(line) = lines.model_line(download, Instant::now()) {
                    eprintln!("{line}");
                }
            }
            Shower::Live(view) => {
                view.models.retain(|other| other.model != download.model);
                if ended {
                    let line = model_said(download, &view.style);
                    view.say(&line);
                } else {
                    view.models.push(download.clone());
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

    /// A run ended: its summary goes to the scrollback. A run that completed
    /// names the files it wrote when `names_outputs`; any other says how many
    /// it wrote and where. The `run_finished` record always names them.
    pub fn run_ended(&mut self, watch: &Watch, key: RunKey, outputs: &[String], names_outputs: bool) {
        let Some(run) = watch.runs.get(&key) else { return };
        // The command that downloads a model says itself how that ended.
        if run.downloads.is_some() && !matches!(self, Shower::Json(_)) {
            return;
        }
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
                    "items": run.maps.iter().map(map_record).collect::<Vec<_>>(),
                    "outputs": outputs,
                }));
            }
            Shower::Live(view) => view.say_lines(&summary(run, outputs, names_outputs, &view.style)),
            Shower::Plain(lines) => {
                for line in lines.held(run).into_iter().chain(summary(run, outputs, names_outputs, &lines.style)) {
                    eprintln!("{line}");
                }
            }
            Shower::Quiet(style) => {
                for line in summary(run, outputs, names_outputs, style) {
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

/// The word for how a step stands: what its state says, but that a stop ended a
/// step with items it had not done.
fn standing(row: &Row) -> &'static str {
    match (&row.items, &row.state) {
        (Some(items), StepState::Done) if items.was_stopped() => "stopped",
        (_, state) => state_word(state),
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
        "state": standing(row),
        "progress": row.progress,
        "items": row.items.as_ref().map(|items| serde_json::json!({
            "of": items.of,
            "total": items.total,
            "started": items.started,
            "done": items.finished() - items.failed,
            "failed": items.failed,
            "stopped": items.stopped,
        })),
    })
}

/// A map's items as a run ends, as its `run_finished` record has them: how
/// many came through every step, of how many.
fn map_record(map: &MapWatch) -> serde_json::Value {
    let failed: Vec<serde_json::Value> = map
        .failed
        .iter()
        .map(|(at, why)| serde_json::json!({ "item": at, "name": map.item(*at), "step": why.step, "message": why.reason }))
        .collect();
    serde_json::json!({
        "of": map.of, "total": map.total, "done": map.done, "stopped": map.stopped.len(), "failed": failed,
    })
}

/// How far a step's items are: `203/400 notes`, and `203 notes so far` where
/// nothing knows how many there will be; and how many it failed.
fn items_text(items: &RowItems, style: &Style) -> String {
    let count = match items.total {
        Some(total) => format!("{}/{total} {}", items.finished(), items.of),
        None => format!("{} {} so far", items.finished(), items.of),
    };
    format!("{count}{}", failed_text(items.failed, style))
}

fn failed_text(failed: usize, style: &Style) -> String {
    if failed == 0 { String::new() } else { format!("{}{failed} failed", style.glyph(" · ", ", ")) }
}

/// What a step that is not running is said to have come to.
fn row_text(run: &RunWatch, row: &Row, style: &Style) -> String {
    let stopped = matches!(&run.ended, Some((RunOutcome::Stopped, _)));
    match (&row.items, &row.state) {
        (_, StepState::Tolerated) => "failed, and the run went on without it".to_string(),
        (Some(items), StepState::Done)
            if items.was_stopped() || (stopped && items.total.is_some_and(|total| items.finished() < total)) =>
        {
            let counted = match items.total {
                Some(_) => items_text(items, style),
                None => format!("{} {}{}", items.finished(), items.of, failed_text(items.failed, style)),
            };
            format!("stopped at {counted}")
        }
        (Some(items), StepState::Done) => {
            // An item that failed at an earlier step never came to this one.
            let missed = items.total.map_or(0, |total| total.saturating_sub(items.ended));
            let missed = if missed > 0 { format!("{}{missed} not reached", style.glyph(" · ", ", ")) } else { String::new() };
            let counted = match items.total {
                Some(_) => items_text(items, style),
                None => format!("{} {}{}", items.finished(), items.of, failed_text(items.failed, style)),
            };
            format!("done ({counted}{missed})")
        }
        (Some(items), state) if items.started > 0 => format!("{} ({})", state_word(state), items_text(items, style)),
        (_, state) => state_word(state).to_string(),
    }
}

fn plural(count: usize) -> &'static str {
    if count == 1 { "" } else { "s" }
}

/// How many of the items a run was given it did: `158 of 400 notes done`. Of
/// several maps, the first not whole says it.
fn done_text(run: &RunWatch) -> Option<String> {
    let map = run.maps.iter().find(|map| !map.whole()).or(run.maps.last())?;
    Some(match map.total {
        Some(total) => format!("{} of {total} {} done", map.done, map.of),
        None => format!("{} {} done", map.done, map.of),
    })
}

/// The files a run wrote, said without listing them: how many, and the folder
/// that holds them all.
fn files_text(outputs: &[String]) -> Option<String> {
    let (first, rest) = outputs.split_first()?;
    if rest.is_empty() {
        return Some(format!("written: {first}"));
    }
    let mut folder = std::path::Path::new(first).parent().unwrap_or(std::path::Path::new(""));
    while !rest.iter().all(|path| std::path::Path::new(path).starts_with(folder)) {
        folder = folder.parent().unwrap_or(std::path::Path::new(""));
    }
    let place = if folder.as_os_str().is_empty() { "this folder".to_string() } else { format!("{}/", folder.display()) };
    Some(format!("{} files written in {place}", outputs.len()))
}

/// How many of the items that failed a summary names, with why.
const FAILURES_NAMED: usize = 3;

/// The lines a run leaves behind: how it ended, how many of its items it did,
/// how long it took, where the outputs went, and what failed or did not run.
pub fn summary(run: &RunWatch, outputs: &[String], names_outputs: bool, style: &Style) -> Vec<String> {
    let Some((outcome, elapsed)) = run.ended.clone() else { return Vec::new() };
    let completed = outcome == RunOutcome::Completed;
    // A run a person stopped or aborted names what each step did, what ran
    // as well as what did not; any other, only what did not simply complete.
    let every = matches!(outcome, RunOutcome::Stopped | RunOutcome::Aborted);
    let failed: usize = run.maps.iter().map(|map| map.failed.len()).sum();
    let steps_failed = run.rows.iter().filter(|row| row.items.is_none() && row.state == StepState::Tolerated).count();
    let mark = match outcome {
        RunOutcome::Completed => style.good(style.glyph("✓", "+")),
        RunOutcome::Tolerated => style.warning(style.glyph("⚠", "!")),
        RunOutcome::Stopped => style.warning(style.glyph("■", "#")),
        RunOutcome::Failed | RunOutcome::Aborted => style.bad(style.glyph("✗", "x")),
    };
    let steps = run.rows.len();
    let mut head = vec![format!("{steps} step{}", plural(steps))];
    let items: usize = run.maps.iter().map(|map| map.done).sum();
    if completed {
        if items > 0 {
            head.push(format!("{items} item{}", plural(items)));
        }
    } else {
        head.extend(done_text(run));
    }
    if failed > 0 {
        head.push(format!("{failed} failed"));
    }
    if steps_failed > 0 {
        head.push(format!("{steps_failed} step{} failed", plural(steps_failed)));
    }
    head.push(format!("{:.1} s", elapsed.as_secs_f64()));
    match &outcome {
        // What failed is said by its count.
        RunOutcome::Completed | RunOutcome::Tolerated => {}
        other => head.push(outcome_word(other).to_string()),
    }
    let mut lines = vec![format!("{mark} {}  {}", style.name(&run.label), head.join(style.glyph(" · ", ", ")))];
    if !completed {
        lines.extend(files_text(outputs).map(|files| format!("  {files}")));
        // Items done in a run that failed gave nothing a person can open.
        if items > 0 && outputs.is_empty() && matches!(outcome, RunOutcome::Failed | RunOutcome::Aborted) {
            lines.push("  nothing was written".to_string());
        }
    }
    let mut named = 0;
    for map in &run.maps {
        for (at, why) in map.failed.iter().take(FAILURES_NAMED - named) {
            let step = why.step.as_ref().map(|step| format!("{step} failed: ")).unwrap_or_default();
            let reason = why.reason.split_whitespace().collect::<Vec<_>>().join(" ");
            lines.push(format!("  {}: {step}{reason}", map.item(*at)));
            named += 1;
        }
    }
    if failed > named {
        lines.push(format!("  {} and {} more failed", style.glyph("…", "..."), failed - named));
    }
    for row in &run.rows {
        if row.state == StepState::Done && !every {
            continue;
        }
        lines.push(format!("  {} {}", row.name, row_text(run, row, style)));
    }
    if completed && names_outputs {
        for output in outputs {
            lines.push(format!("  {} {}", style.glyph("→", "->"), style.dim(output)));
        }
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
        NoteLine::Stalled { step, seconds, downloads, .. } => match downloads.as_slice() {
            [] => format!("{step}: no activity for {seconds}s; still waiting\n"),
            [one] => format!("{step}: the download of {one} has stood still for {seconds}s; still waiting\n"),
            [first @ .., last] => format!(
                "{step}: the downloads of {} and {last} have stood still for {seconds}s; still waiting\n",
                first.join(", ")
            ),
        },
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
        NoteLine::Stalled { step, token, seconds, downloads } => serde_json::json!({
            "type": "stalled", "run": key.run, "strand": key.strand,
            "step": step, "token": token, "seconds": seconds, "downloads": downloads,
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
    /// What the record last written of a model's download said.
    model: Option<String>,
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

    /// The `download` record of a model, each time its cartridge says something
    /// new of it: how far it is, and what was said, its size among it.
    fn model(&mut self, run: &RunWatch, index: usize) -> Option<serde_json::Value> {
        let (spec, row) = (run.downloads.as_ref()?, &run.rows[index]);
        let said = row.last.as_ref()?;
        if self.model.as_ref() == Some(said) {
            return None;
        }
        self.model = Some(said.clone());
        Some(model_record(&ModelDownload {
            model: spec.clone(),
            state: ModelDownloadState::Coming,
            progress: row.progress,
            said: said.clone(),
        }))
    }
}

/// One line on stderr for a step each time what it shows changes: it
/// starts, ends or fails, or its progress moves, at most once a second. The
/// steps are said in their order: how a step ended is said only once every
/// step before it has been said to have ended, so no line of a step follows
/// the end of a later one.
pub struct PlainLines {
    style: Style,
    /// What was last said of each row: its line, its state, and when.
    shown: HashMap<(RunKey, usize), (String, StepState, Instant)>,
    /// The rows whose end waits for that of an earlier one.
    held: HashSet<(RunKey, usize)>,
    /// When a line was last said of each model that is coming, by its spec, and
    /// whether that said how much of it had come.
    models: HashMap<String, (Instant, bool)>,
}

/// How often a plain line says how far a model is.
const MODEL_SAID_EVERY: Duration = Duration::from_secs(10);

impl PlainLines {
    fn new(style: Style) -> Self {
        Self {
            style,
            shown: HashMap::new(),
            held: HashSet::new(),
            models: HashMap::new(),
        }
    }

    /// The line for a model's download at `now`: its start, the first of it to
    /// come, then at most one every [`MODEL_SAID_EVERY`], and its end.
    fn model_line(&mut self, download: &ModelDownload, now: Instant) -> Option<String> {
        let coming = download.state == ModelDownloadState::Coming;
        if coming {
            let begun = download.progress > 0.0;
            let due = self.models.get(&download.model).map_or(true, |(at, had_begun)| {
                (begun && !had_begun) || now.duration_since(*at) >= MODEL_SAID_EVERY
            });
            if !due {
                return None;
            }
            self.models.insert(download.model.clone(), (now, begun));
        } else {
            self.models.remove(&download.model);
        }
        Some(model_said(download, &self.style))
    }

    /// The lines for the rows a signal changed: at once for one whose state
    /// did, and a second after its last line for one whose progress did.
    fn changed(&mut self, run: &RunWatch, changed: &Changed) {
        for line in self.said(run, changed, Instant::now()) {
            eprintln!("{line}");
        }
    }

    /// What a change says, at `now`: a line for each row it has one for, and
    /// for a step that failed, the last thing its cartridge said.
    fn said(&mut self, run: &RunWatch, changed: &Changed, now: Instant) -> Vec<String> {
        let mut said = Vec::new();
        for &index in &changed.rows {
            if over(&run.rows[index].state) {
                self.held.insert((run.key, index));
            } else {
                said.extend(self.line(run, index, now));
            }
        }
        for (index, row) in run.rows.iter().enumerate() {
            if !over(&row.state) {
                break;
            }
            if self.held.remove(&(run.key, index)) {
                said.extend(self.line(run, index, now));
            }
        }
        said
    }

    /// The ends still held as the run ends, in the steps' order.
    fn held(&mut self, run: &RunWatch) -> Vec<String> {
        let now = Instant::now();
        (0..run.rows.len())
            .filter(|index| self.held.remove(&(run.key, *index)))
            .collect::<Vec<_>>()
            .into_iter()
            .flat_map(|index| self.line(run, index, now))
            .collect()
    }

    fn line(&mut self, run: &RunWatch, index: usize, now: Instant) -> Vec<String> {
        let r = &run.rows[index];
        // A step that has not begun has nothing to say yet, and how a model's
        // download ended is the command's to say.
        if r.state == StepState::Waiting || (run.downloads.is_some() && over(&r.state)) {
            return Vec::new();
        }
        let key = (run.key, index);
        let line = plain_line(run, index, &self.style);
        let say = match self.shown.get(&key) {
            None => true,
            Some((last, state, at)) => {
                // What a model takes is said at once, however soon it is known.
                let taken = run.downloads.is_some() && r.progress == 0.0;
                *last != line && (*state != r.state || taken || now.duration_since(*at) >= Duration::from_secs(1))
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
pub fn plain_line(run: &RunWatch, index: usize, style: &Style) -> String {
    let r = &run.rows[index];
    if let Some(spec) = &run.downloads {
        return model_said(
            &ModelDownload {
                model: spec.clone(),
                state: ModelDownloadState::Coming,
                progress: r.progress,
                said: r.last.clone().unwrap_or_default(),
            },
            style,
        );
    }
    let shown = match (&r.items, &r.state, run.waits_on(r)) {
        (Some(items), StepState::Running, Some(waits)) => format!("{} {waits}", items_text(items, style)),
        (Some(items), StepState::Running, None) => items_text(items, style),
        (None, StepState::Running, Some(waits)) => format!("running {waits}"),
        (None, StepState::Running, None) => format!("{:>3.0}%", r.progress * 100.0),
        _ => row_text(run, r, style),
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
    /// The models being downloaded, each where it is.
    models: Vec<ModelDownload>,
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
            models: Vec::new(),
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
        // The downloads drawn over the steps take lines the steps then have not.
        let (width, height) = self.surface.size().map_err(failed)?;
        let size = (width, height.saturating_sub((self.downloading.len() + self.models.len()) as u16));
        let mut lines = block_lines(watch, phase, &mut self.viewing, style, size);
        // Under the run's name, over its steps: they wait for these.
        let under = lines.len().min(1);
        let cartridges = self.downloading.iter().map(|download| download_line(download, &style));
        let models = self.models.iter().map(|download| model_coming(download, &style));
        lines.splice(under..under, cartridges.chain(models).map(Line::from).collect::<Vec<_>>());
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
    let what = if updates(download).is_some() { "updating" } else { "downloading" };
    format!("{mark} {what} {}  {far}", download.cartridge)
}

/// A model's download as a line of its own, as a cartridge's is said: its name,
/// how far it is and what is said of it; or how it ended.
fn model_said(download: &ModelDownload, style: &Style) -> String {
    let ModelDownload { model, state, progress, said } = download;
    match state {
        ModelDownloadState::Coming => {
            let far = (*progress > 0.0).then(|| format!("{:.0}%", progress * 100.0));
            // That it is being downloaded, by its name, is what the line says.
            let said = (!said.is_empty() && !said.contains(model.as_str())).then(|| said.clone());
            let parts: Vec<String> = [Some(model.clone()), far, said].into_iter().flatten().collect();
            format!("Downloading {}", parts.join(style.glyph(" · ", ", ")))
        }
        ModelDownloadState::Downloaded => format!("Downloaded {model}"),
        ModelDownloadState::Dropped => format!("{model} was not downloaded; the next try goes on from what came"),
    }
}

/// A model's download as the live view draws it: how far it is, then the file
/// that is coming, how much of how much and how fast, which name the model; its
/// name until one is.
fn model_coming(download: &ModelDownload, style: &Style) -> String {
    let name = if download.progress > 0.0 { "a model" } else { super::model::short(&download.model) };
    let said = if download.said.contains(&download.model) { "" } else { &download.said };
    format!("{} downloading {name}  {}  {said}", style.glyph("↓", "v"), bar(download.progress, 10, style)).trim_end().to_string()
}

/// A model's download as its `--json` record.
fn model_record(download: &ModelDownload) -> serde_json::Value {
    serde_json::json!({
        "type": "download",
        "model": download.model,
        "state": match download.state {
            ModelDownloadState::Coming => "coming",
            ModelDownloadState::Downloaded => "downloaded",
            ModelDownloadState::Dropped => "dropped",
        },
        "progress": download.progress,
        "said": download.said,
    })
}

/// The former version a download brings a cartridge up to date from; none for a
/// cartridge that was not here, or one a newer capdag keeps for itself.
fn updates(download: &CartridgeDownload) -> Option<&str> {
    download.updates.as_ref().filter(|former| !former.for_newer_host).map(|former| former.version.as_str())
}

/// What plain lines say of a download: its start, with its size where that is
/// known, and its end; nothing between. One that brings a cartridge up to date
/// says so, and what of the former version was removed, with the room that gave.
fn download_said(download: &CartridgeDownload, style: &Style) -> Option<String> {
    let CartridgeDownload { cartridge, version, state, of, .. } = download;
    match state {
        DownloadState::Started => {
            let size = of.map(|of| format!("{}{}", style.glyph(" · ", ", "), size_said(of))).unwrap_or_default();
            Some(match (updates(download), &download.updates) {
                (Some(former), _) => format!("Updating {cartridge} {former} for this capdag, to {version}{size}"),
                (None, Some(newer)) => format!(
                    "Downloading {cartridge} {version} for this capdag{size}; {} is a newer capdag's, and stays",
                    newer.version
                ),
                (None, None) => format!("Downloading {cartridge} {version}{size}"),
            })
        }
        DownloadState::Coming | DownloadState::Checking => None,
        DownloadState::Installed => Some(match updates(download) {
            None => format!("Installed and verified {cartridge}"),
            Some(former) if download.removed.is_empty() => {
                format!("Updated and verified {cartridge}; {former} is in use or could not be removed, and stays until the next update")
            }
            Some(_) => format!(
                "Updated and verified {cartridge}; removed {}, for an earlier capdag: {} freed",
                download.removed.iter().map(|old| old.version.as_str()).collect::<Vec<_>>().join(", "),
                size_said(download.removed.iter().map(|old| old.bytes).sum())
            ),
        }),
        DownloadState::Dropped => Some(match updates(download) {
            None => format!("{cartridge} was not installed: its download ended, and nothing of it was kept"),
            Some(former) => {
                format!("{cartridge} was not updated: its download ended, nothing of it was kept, and {former} is as it was")
            }
        }),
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
        "updates": download.updates.as_ref().map(|former| &former.version),
        "removed": download.removed.iter().map(|old| {
            serde_json::json!({ "version": old.version, "bytes": old.bytes })
        }).collect::<Vec<_>>(),
    })
}

/// The run the block shows: the first that has not ended, else the last.
fn shown_run(watch: &Watch) -> Option<&RunWatch> {
    watch.runs.values().find(|r| r.ended.is_none()).or_else(|| watch.runs.values().last())
}

/// What a person has the block show of the run it shows: the selected step,
/// none until they select one, and whether the run's log is shown in place of
/// that step's last line.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Viewing {
    selected: Option<usize>,
    show_log: bool,
}

impl Viewing {
    /// What pressing `key` makes of it on `run`: the one rule for what the
    /// view's keys do, which the keys offered are read from.
    fn press(self, key: ViewKey, run: &RunWatch) -> Viewing {
        let last = run.rows.len().saturating_sub(1);
        let at = self.at(run);
        match key {
            ViewKey::Log => Viewing { show_log: !self.show_log, ..self },
            ViewKey::Up => Viewing { selected: Some(at.saturating_sub(1)), ..self },
            ViewKey::Down => Viewing { selected: Some((at + 1).min(last)), ..self },
        }
    }

    /// The step the view is about: the one selected, or, until the person
    /// selects one, the one at work. The model's (`Rows.lean`).
    fn at(self, run: &RunWatch) -> usize {
        f::index(&f::focus(phases(run), self.selected.map(f::nat)))
    }

    /// Whether pressing `key` changes what a person can read: what the block
    /// draws of the run, and, for showing the log, a line it holds that is
    /// not already printed above the block.
    fn acts(self, key: ViewKey, run: &RunWatch, style: Style, size: Size) -> bool {
        let pressed = self.press(key, run);
        if key == ViewKey::Log && pressed.show_log {
            return run.heard.iter().any(|line| !line.said);
        }
        run_lines(run, pressed, style, size) != run_lines(run, self, style, size)
    }
}

/// How far each step of the run is, as the model reads it.
fn phases(run: &RunWatch) -> lungo::List<f::RowPhase> {
    f::list(run.rows.iter().map(|row| match row.state {
        StepState::Waiting => f::RowPhase::Waiting,
        StepState::Running => f::RowPhase::Working,
        _ => f::RowPhase::Ended,
    }))
}

/// The room the block draws in: the terminal's columns, and the lines its
/// steps have, the one saying how many are not shown among them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Size {
    width: u16,
    steps: usize,
}

/// How many lines the steps have at most, however high the terminal.
const STEP_LINES: usize = 10;

impl Size {
    /// The room in a terminal of `width` by `height`, with `others` of its
    /// lines taken by what is not a step.
    fn of(width: u16, height: u16, others: usize) -> Self {
        Size { width, steps: (height as usize).saturating_sub(others).clamp(2, STEP_LINES) }
    }
}

/// The block's lines: the run being watched, its steps, the selected step's
/// last line (or the run's log), the keys that act.
fn block_lines(watch: &Watch, phase: RunPhase, viewing: &mut Viewing, style: Style, (width, height): (u16, u16)) -> Vec<Line<'static>> {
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
    viewing.selected = viewing.selected.map(|at| at.min(run.rows.len().saturating_sub(1)));
    // Beside the steps: what is above, the log or a step's last line, the
    // keys, and the row the shell's cursor is on.
    let size = Size::of(width, height, lines.len() + log_lines(run, *viewing).len() + 2);
    lines.extend(run_lines(run, *viewing, style, size));
    lines.push(Line::from(Span::styled(keys_line(phase, run, *viewing, style, size), paint(Color::DarkGray))));
    lines
}

/// The run's log, or the last line of the step the view is about.
fn log_lines(run: &RunWatch, viewing: Viewing) -> Vec<String> {
    if viewing.show_log {
        run.heard.iter().map(|l| format!("{}: {}", l.step.as_deref().unwrap_or("machine"), l.message)).collect()
    } else {
        run.rows
            .get(viewing.at(run))
            .and_then(|row| row.last.as_ref().map(|said| format!("{}: {said}", row.name)))
            .into_iter()
            .collect()
    }
}

/// The lines the view's keys change: the steps, those the model shows where
/// they do not all fit (`Rows.lean`), and the log's lines.
fn run_lines(run: &RunWatch, viewing: Viewing, style: Style, size: Size) -> Vec<Line<'static>> {
    let width = size.width;
    if let (Some(_), Some(row)) = (&run.downloads, run.rows.first()) {
        let said = row.last.as_deref().unwrap_or("waiting for it to come");
        return vec![Line::from(format!("{} {}  {said}", style.glyph("↓", "v"), bar(row.progress, 10, &style)))];
    }
    let colour = style.is_colour();
    let paint = |color: Color| if colour { Paint::default().fg(color) } else { Paint::default() };
    let mut lines = Vec::new();
    let at = viewing.at(run);
    let shown = f::shown_rows(phases(run), viewing.selected.map(f::nat), f::nat(size.steps));
    for (index, row) in run.rows.iter().enumerate().skip(f::index(&shown.first)).take(f::index(&shown.count)) {
        let (mark, color) = match row.state {
            StepState::Waiting => (style.glyph("·", "."), Color::DarkGray),
            StepState::Running => (style.glyph("◐", "*"), Color::Cyan),
            StepState::Done if standing(row) == "stopped" => (style.glyph("■", "#"), Color::Yellow),
            StepState::Done => (style.glyph("✓", "+"), Color::Green),
            StepState::Skipped => (style.glyph("↷", ">"), Color::DarkGray),
            StepState::Tolerated => (style.glyph("⚠", "!"), Color::Yellow),
            StepState::Failed => (style.glyph("✗", "x"), Color::Red),
            StepState::NotRun => (style.glyph("–", "-"), Color::DarkGray),
            StepState::Cancelled => (style.glyph("✗", "x"), Color::Yellow),
        };
        let detail = match (&row.items, &row.state, run.waits_on(row)) {
            (Some(items), _, Some(waits)) => format!("{} {waits}", items_text(items, &style)),
            (Some(items), StepState::Running, None) => items_text(items, &style),
            (None, _, Some(waits)) => waits,
            (None, StepState::Running, None) => bar(row.progress, 10, &style),
            _ => row_text(run, row, &style),
        };
        let pointer = if index == at { style.glyph("›", ">") } else { " " };
        let name_width = (width as usize).saturating_sub(detail.chars().count() + 6).clamp(8, 40);
        let name: String = row.name.chars().take(name_width).collect();
        lines.push(Line::from(vec![
            Span::raw(pointer.to_string()),
            Span::styled(format!("{mark} "), paint(color)),
            Span::raw(format!("{name:<name_width$} ")),
            Span::styled(detail, paint(Color::Gray)),
        ]));
    }
    let (before, after) = (f::index(&shown.before), f::index(&shown.after));
    if before + after > 0 {
        let place = match (before, after) {
            (0, _) => String::new(),
            (_, 0) => " above".to_string(),
            _ => format!(": {before} above, {after} below"),
        };
        let hidden = before + after;
        lines.push(Line::from(format!("  {} {hidden} more step{}{place}", style.glyph("…", "..."), plural(hidden))));
    }
    for line in log_lines(run, viewing) {
        let line: String = line.chars().take(width as usize).collect();
        lines.push(Line::from(Span::styled(line, paint(Color::DarkGray))));
    }
    lines
}

/// The keys line: what the run is doing when it is not simply running, and
/// each key that does something now. What Ctrl-C does, now and pressed
/// again, is the run's model's; the view's keys are offered where
/// [`Viewing::acts`].
fn keys_line(phase: RunPhase, run: &RunWatch, viewing: Viewing, style: Style, size: Size) -> String {
    if run.downloads.is_some() {
        return match phase {
            RunPhase::Ended => "",
            RunPhase::Running => "Ctrl-C stops it; the next try goes on from what came",
            RunPhase::Stopping | RunPhase::Aborting => "stopping",
        }
        .to_string();
    }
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
    if viewing.acts(ViewKey::Log, run, style, size) {
        said.push(if viewing.show_log { "l hide log".into() } else { "l log".into() });
    }
    let up = viewing.acts(ViewKey::Up, run, style, size);
    let down = viewing.acts(ViewKey::Down, run, style, size);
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
    use capdag::cartridge_versions::RemovedVersion;
    use capdag::orchestrator::executor::Former;

    fn download(state: DownloadState, bytes: u64, of: Option<u64>) -> CartridgeDownload {
        CartridgeDownload { cartridge: "ggufcartridge".into(), version: "1.451.1462".into(), state, bytes, of, updates: None, removed: Vec::new() }
    }

    // TEST20246: a download says its name, its size and how far it is; of one
    // whose size is not known, only what has come. Plain lines say its start
    // and its end, and nothing between; and of one that updates a cartridge,
    // which version, and what became of it.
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

        // One that brings a cartridge up to date says so from its start to its
        // end, and what became of the former version.
        let former = |for_newer_host| Some(Former { version: "1.440.0".into(), for_newer_host });
        let updating = |state, updates, removed| {
            download_said(&CartridgeDownload { updates, removed, ..download(state, 0, Some(962_000_000)) }, &style).unwrap()
        };
        assert_eq!(
            updating(DownloadState::Started, former(false), Vec::new()),
            "Updating ggufcartridge 1.440.0 for this capdag, to 1.451.1462 · 962 MB"
        );
        let gone = vec![RemovedVersion { version: "1.440.0".into(), bytes: 950_000_000 }];
        assert_eq!(
            updating(DownloadState::Installed, former(false), gone),
            "Updated and verified ggufcartridge; removed 1.440.0, for an earlier capdag: 950 MB freed"
        );
        assert!(updating(DownloadState::Installed, former(false), Vec::new()).ends_with("1.440.0 is in use or could not be removed, and stays until the next update"));
        assert!(updating(DownloadState::Dropped, former(false), Vec::new()).ends_with("1.440.0 is as it was"));
        assert!(updating(DownloadState::Started, former(true), Vec::new()).ends_with("1.440.0 is a newer capdag's, and stays"));
        assert_eq!(updating(DownloadState::Installed, former(true), Vec::new()), "Installed and verified ggufcartridge");

        let record = download_record(&download(DownloadState::Coming, 5, None));
        assert_eq!((&record["type"], &record["state"], &record["bytes"]), (&"download".into(), &"coming".into(), &5.into()));
        assert!(record["of"].is_null(), "a size nothing says is null, never a guess: {record}");
    }

    // TEST20320: a model a step asks for is shown as a cartridge's download is:
    // in the live view how far it is, of how much and how fast; in plain lines
    // its start, the first of it to come, a line every ten seconds, and its
    // end; and as a record.
    #[test]
    fn test20320_a_steps_model_is_shown_coming_to_its_end() {
        let style = Style::plain();
        let at = |state, progress, said: &str| ModelDownload { model: "hf:acme/chat-GGUF?include=q4.gguf".into(), state, progress, said: said.into() };
        use ModelDownloadState::*;
        assert_eq!(model_coming(&at(Coming, 0.0, "2.5 GB"), &style), "↓ downloading acme/chat-GGUF  ░░░░░░░░░░   0%  2.5 GB");
        assert_eq!(
            model_coming(&at(Coming, 0.5, "q4.gguf: 1.2 GB of 2.5 GB, 48 MB/s"), &style),
            "↓ downloading a model  █████░░░░░  50%  q4.gguf: 1.2 GB of 2.5 GB, 48 MB/s"
        );
        let mut lines = PlainLines::new(style);
        let began = Instant::now();
        let mut said = Vec::new();
        for (second, news) in [
            (0, at(Coming, 0.0, "2.5 GB")),
            (1, at(Coming, 0.1, "q4.gguf: 250 MB of 2.5 GB, 250 MB/s")),
            (5, at(Coming, 0.5, "q4.gguf: 1.2 GB of 2.5 GB, 250 MB/s")),
            (11, at(Coming, 0.9, "q4.gguf: 2.2 GB of 2.5 GB, 250 MB/s")),
            (12, at(Downloaded, 1.0, "")),
        ] {
            said.extend(lines.model_line(&news, began + Duration::from_secs(second)));
        }
        assert_eq!(
            said,
            [
                "Downloading hf:acme/chat-GGUF?include=q4.gguf · 2.5 GB",
                "Downloading hf:acme/chat-GGUF?include=q4.gguf · 10% · q4.gguf: 250 MB of 2.5 GB, 250 MB/s",
                "Downloading hf:acme/chat-GGUF?include=q4.gguf · 90% · q4.gguf: 2.2 GB of 2.5 GB, 250 MB/s",
                "Downloaded hf:acme/chat-GGUF?include=q4.gguf",
            ]
        );
        assert!(model_said(&at(Dropped, 0.5, ""), &style).ends_with("was not downloaded; the next try goes on from what came"));
        assert_eq!(model_record(&at(Coming, 0.5, "x"))["state"], "coming");
        // Its cartridge first says that it downloads it, by the same name.
        let begun = at(Coming, 0.0, "Downloading: hf:acme/chat-GGUF?include=q4.gguf");
        assert_eq!(model_said(&begun, &style), "Downloading hf:acme/chat-GGUF?include=q4.gguf");
        assert_eq!(model_coming(&begun, &style), "↓ downloading acme/chat-GGUF  ░░░░░░░░░░   0%");
    }

    // TEST20116: a step's items read as how many ended of how many there are,
    // as a count alone where nothing knows how many, and a failed item is
    // counted as failed.
    #[test]
    fn test20116_items_read_as_ended_of_total() {
        let items = RowItems { started: 32, ended: 3, of: "pages".into(), ..RowItems::default() };
        assert_eq!(items_text(&items, &Style::plain()), "3 pages so far", "how many started is no total");
        let items = RowItems { started: 5, ended: 4, failed: 1, total: Some(400), of: "pages".into(), ..RowItems::default() };
        assert_eq!(items_text(&items, &Style::plain()), "4/400 pages · 1 failed");
    }

    fn run_of(steps: usize) -> RunWatch {
        RunWatch {
            key: RunKey { run: 0, strand: 0 },
            downloads: None,
            label: "report.pdf".into(),
            maps: Vec::new(),
            rows: (0..steps)
                .map(|n| super::super::watch::Row {
                    token: format!("step_{n}"),
                    name: format!("step-{n}"),
                    items: None,
                    nested: false,
                    state: StepState::Waiting,
                    progress: 0.0,
                    last: None,
                    changed: Instant::now(),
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

    /// A hundred columns, and room for ten lines of steps.
    const SIZE: Size = Size { width: 100, steps: STEP_LINES };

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
        let keys = keys_line(RunPhase::Running, &run, viewing, style, SIZE);
        assert!(keys.ends_with("↓ step") && !keys.contains('↑'), "{keys}");
        for _ in 0..11 {
            assert!(viewing.acts(ViewKey::Down, &run, style, SIZE));
            viewing = viewing.press(ViewKey::Down, &run);
        }
        let drawn = text(&run_lines(&run, viewing, style, SIZE));
        assert!(drawn.contains("›· step-11"), "the selected step is drawn:\n{drawn}");
        assert!(!drawn.contains("step-0 "), "the first steps have scrolled away:\n{drawn}");
        assert!(!viewing.acts(ViewKey::Down, &run, style, SIZE), "nothing is after the last step");
        let keys = keys_line(RunPhase::Running, &run, viewing, style, SIZE);
        assert!(keys.ends_with("↑ step") && !keys.contains('↓'), "{keys}");
        let one = run_of(1);
        let keys = keys_line(RunPhase::Running, &one, Viewing::default(), style, SIZE);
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
        assert!(!viewing.acts(ViewKey::Log, &run, style, SIZE), "a line printed above the block is nothing more to show");
        run.heard.push_back(heard(false));
        assert!(keys_line(RunPhase::Running, &run, viewing, style, SIZE).ends_with("l log"));
        let shown = viewing.press(ViewKey::Log, &run);
        assert!(text(&run_lines(&run, shown, style, SIZE)).contains("step-0: page 1 read"));
        assert!(!text(&run_lines(&run, viewing, style, SIZE)).contains("page 1 read"));
        assert!(keys_line(RunPhase::Running, &run, shown, style, SIZE).ends_with("l hide log"));
        assert_eq!(shown.press(ViewKey::Log, &run), viewing);
        let quiet = run_of(1);
        let phases = [
            (RunPhase::Running, "Ctrl-C stop · Ctrl-C twice abort"),
            (RunPhase::Stopping, "stopping: nothing new starts, what started finishes · Ctrl-C abort · Ctrl-C twice end now"),
            (RunPhase::Aborting, "aborting: the cartridges are ending · Ctrl-C end now"),
            (RunPhase::Ended, ""),
        ];
        for (phase, keys) in phases {
            assert_eq!(keys_line(phase, &quiet, Viewing::default(), style, SIZE), keys);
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
            said.extend(lines.said(run, &changed, start + Duration::from_secs(at)));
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
        // The transcriber ends first: that is said after the end of the step
        // before it.
        play(&mut watch, progress(key, &tokens[1], 1.0), 27);
        play(&mut watch, progress(key, &tokens[0], 1.0), 28);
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
                "[1/4] frames2wav  done",
                "[2/4] transcribe-candle  done",
            ]
        );
        watch.end_run(key, RunOutcome::Stopped).expect("the run ends");
        let summary = summary(&watch.runs[&key], &[], true, &Style::plain());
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
            block_lines(watch, RunPhase::Running, &mut Viewing::default(), Style::plain(), (120, 40))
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
    // over what the first gives, the lines are of 1/3, 2/3 and 3/3.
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
        assert_eq!(run.rows.len(), 3, "every step is a row, the two of the map among them");
        let lines: Vec<String> = (0..3).map(|index| plain_line(run, index, &Style::plain())).collect();
        assert_eq!(lines, ["[1/3] disbind-pdf  waiting", "[2/3] summarize-en  waiting", "[3/3] summarize-en  waiting"]);
        watch.end_run(key, RunOutcome::Completed).expect("the run ends");
        let closing = summary(&watch.runs[&key], &[], true, &Style::plain());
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
            if let Some(record) = changed.rows.first().and_then(|index| records.step(run, *index)) {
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

    /// A machine of two steps, both run once for each of the notes given.
    async fn over_notes(names: &[String]) -> (Watch, RunKey, String, [String; 2]) {
        use capdag::orchestrator::machine_plan::{ResolvedNotation, RunInputs};
        let scenarios = crate::scenario::world::Scenarios::bundled();
        let world = scenarios.world("ordinary").expect("the ordinary world");
        let registry = scenarios.fabric(&world.fabric).expect("its fabric").registry().expect("its registry");
        let notation = "[(notes, for=\"a reader in a hurry\") -> summarize-en -> short]\
                        [(short, for=\"a child\") -> summarize-en -> shorter]";
        let resolved = ResolvedNotation::resolve(notation, registry.clone()).await.expect("the machine resolves");
        let inputs = RunInputs { sequences: ["notes".to_string()].into(), media: HashMap::new() };
        let strand = resolved.plan(0, &inputs).await.expect("the machine plans over several notes");
        let key = RunKey { run: 0, strand: 0 };
        let mut watch = Watch::new(0);
        watch.add_run(key, "the machine".into(), &strand, &registry).expect("the run is watched");
        let run = watch.runs.get_mut(&key).expect("it is");
        run.name_items(&strand.input_slots()["notes"], names);
        let (map, steps) = (run.maps[0].token.clone(), [run.rows[0].token.clone(), run.rows[1].token.clone()]);
        (watch, key, map, steps)
    }

    /// The signals of a map over notes, as the executor gives them.
    struct Notes {
        key: RunKey,
        map: String,
        steps: [String; 2],
        outcomes: Vec<capdag::planner::BodyOutcome>,
    }

    impl Notes {
        fn event(&self, report: capdag::MapReport) -> capdag::orchestrator::observe::RunEvent {
            let signal = capdag::orchestrator::observe::RunSignal::MapReport(report);
            capdag::orchestrator::observe::RunEvent { key: self.key, signal }
        }

        fn opened(&self, total: Option<usize>) -> capdag::orchestrator::observe::RunEvent {
            let foreach_token_id = self.map.parse().expect("a token");
            self.event(capdag::MapReport::Opened { foreach_token_id, enclosing: Vec::new(), total })
        }

        fn body(&self, item: usize) -> capdag::ForEachBodyCoordinate {
            capdag::ForEachBodyCoordinate {
                foreach_token_id: self.map.parse().expect("a token"),
                body_index: item,
                enclosing: Vec::new(),
            }
        }

        fn started(&self, step: usize, item: usize) -> capdag::orchestrator::observe::RunEvent {
            let step_token_id = self.steps[step].parse().expect("a token");
            self.event(capdag::MapReport::StepStarted { step_token_id, body: self.body(item) })
        }

        fn ended(&self, step: usize, item: usize, end: capdag::BodyStepEnd) -> capdag::orchestrator::observe::RunEvent {
            let step_token_id = self.steps[step].parse().expect("a token");
            self.event(capdag::MapReport::StepEnded { step_token_id, body: self.body(item), end })
        }

        fn outcome(&mut self, item: usize, error: Option<&str>) -> capdag::orchestrator::observe::RunEvent {
            self.outcomes.push(capdag::planner::BodyOutcome {
                foreach_token_id: Some(self.map.parse().expect("a token")),
                body_index: item,
                enclosing: Vec::new(),
                success: error.is_none(),
                cap_urns: Vec::new(),
                failed_token_id: error.map(|_| self.steps[0].parse().expect("a token")),
                error: error.map(str::to_string),
                failed_arg_urn: None,
                title: None,
                saved_paths: Vec::new(),
                total_bytes: 0,
                duration_ms: 0,
                item_preview_text: None,
                item_byte_count: 0,
            });
            let signal = capdag::orchestrator::observe::RunSignal::BodyOutcomes(self.outcomes.clone());
            capdag::orchestrator::observe::RunEvent { key: self.key, signal }
        }
    }

    fn note_names(count: usize) -> Vec<String> {
        (1..=count).map(|n| format!("notes/note-{n}.txt")).collect()
    }

    // TEST20264: over 400 files the view says 400 from the moment the map
    // opens, with 32 of them started; and every step of the machine is there
    // from the start, the one that has not begun saying so.
    #[tokio::test]
    async fn test20264_the_view_says_the_total_and_every_step_from_the_start() {
        let (mut watch, key, map, steps) = over_notes(&note_names(400)).await;
        let notes = Notes { key, map, steps, outcomes: Vec::new() };
        let block = |watch: &Watch| text(&block_lines(watch, RunPhase::Running, &mut Viewing::default(), Style::plain(), (100, 40)));
        let before = block(&watch);
        assert_eq!(before.matches("summarize-en").count(), 2, "{before}");
        assert_eq!(before.matches("waiting").count(), 2, "{before}");
        let changed = watch.apply(&notes.opened(Some(400))).expect("the map opens");
        assert_eq!(changed.rows, [0, 1]);
        for item in 0..32 {
            watch.apply(&notes.started(0, item)).expect("an item starts");
        }
        let drawn = block(&watch);
        assert!(drawn.contains("0/400 notes") && !drawn.contains("32"), "{drawn}");
        assert_eq!(drawn.matches("waiting").count(), 1, "the second step has not begun: {drawn}");
        watch.apply(&notes.ended(0, 0, capdag::BodyStepEnd::Completed)).expect("a step ends an item");
        watch.apply(&notes.started(1, 0)).expect("the next starts it");
        let drawn = block(&watch);
        assert!(drawn.contains("1/400 notes") && drawn.contains("0/400 notes"), "{drawn}");
        let record = row_record(&watch.runs[&key], 0);
        assert_eq!(
            record["items"],
            serde_json::json!({ "of": "notes", "total": 400, "started": 32, "done": 1, "failed": 0, "stopped": 0 })
        );
    }

    // TEST20265: a run a person stopped says how many of how many were done
    // and where what it wrote is; an item the stop dropped is not one done.
    #[tokio::test]
    async fn test20265_a_stopped_run_says_how_many_of_how_many_were_written() {
        let (mut watch, key, map, steps) = over_notes(&note_names(400)).await;
        let mut notes = Notes { key, map, steps, outcomes: Vec::new() };
        watch.apply(&notes.opened(Some(400))).unwrap();
        for item in 0..174 {
            let end = if item < 158 { capdag::BodyStepEnd::Completed } else { capdag::BodyStepEnd::Stopped };
            for step in [0, 1] {
                watch.apply(&notes.started(step, item)).unwrap();
                watch.apply(&notes.ended(step, item, end)).unwrap();
            }
            let error = (item >= 158).then_some("the run was stopped");
            let outcome = notes.outcome(item, error);
            watch.apply(&outcome).unwrap();
        }
        watch.end_run(key, RunOutcome::Stopped).unwrap();
        let outputs: Vec<String> = (1..=158).map(|n| format!("out/note-{n}.txt")).collect();
        let said = summary(&watch.runs[&key], &outputs, true, &Style::plain());
        assert!(said[0].starts_with("■ the machine  2 steps · 158 of 400 notes done · "), "{said:?}");
        assert!(said[0].ends_with(" s · stopped"), "{said:?}");
        assert_eq!(said[1], "  158 files written in out/");
        assert_eq!(said.len(), 4, "and a line for each step: {said:?}");
        assert!(said[2].contains("stopped at 158/400 notes"), "{said:?}");
        assert_eq!(map_record(&watch.runs[&key].maps[0])["done"], 158);
    }

    // TEST20317: a file whose first step gives a sequence is done when the
    // second step has run on all of it. One stopped part of the way is not
    // counted, and the second step says it was stopped, with how many it did,
    // in the plain line, the summary and the records; the step that did all it
    // was given does not.
    #[tokio::test]
    async fn test20317_a_file_stopped_between_its_parts_is_not_done() {
        use capdag::orchestrator::machine_plan::{ResolvedNotation, RunInputs};
        use capdag::orchestrator::observe::{RunEvent, RunSignal};
        let scenarios = crate::scenario::world::Scenarios::bundled();
        let world = scenarios.world("ordinary").expect("the ordinary world");
        let registry = scenarios.fabric(&world.fabric).expect("its fabric").registry().expect("its registry");
        let notation = "[docs -> disbind-pdf -> pages][(pages, for=\"a child\") -> summarize-en -> short]";
        let resolved = ResolvedNotation::resolve(notation, registry.clone()).await.expect("the machine resolves");
        let inputs = RunInputs { sequences: ["docs".to_string()].into(), media: HashMap::new() };
        let strand = resolved.plan(0, &inputs).await.expect("the machine plans over several files");
        let key = RunKey { run: 0, strand: 0 };
        let mut watch = Watch::new(0);
        watch.add_run(key, "the machine".into(), &strand, &registry).expect("the run is watched");
        let run = &watch.runs[&key];
        let docs = capdag::ForEachBodyCoordinate {
            foreach_token_id: run.maps[0].token.parse().unwrap(),
            body_index: 0,
            enclosing: Vec::new(),
        };
        let inner: capdag::planner::StepToken = run.rows[1].items.as_ref().unwrap().within[1].parse().unwrap();
        let steps: Vec<capdag::planner::StepToken> = run.rows.iter().map(|row| row.token.parse().unwrap()).collect();
        let of_doc = |doc: usize| capdag::ForEachBodyCoordinate { body_index: doc, ..docs.clone() };
        let of_page = |doc: usize, page: usize| capdag::ForEachBodyCoordinate {
            foreach_token_id: inner.clone(),
            body_index: page,
            enclosing: vec![capdag::planner::MapRun { foreach_token_id: docs.foreach_token_id.clone(), body_index: doc }],
        };
        let mut reports = vec![capdag::MapReport::Opened {
            foreach_token_id: docs.foreach_token_id.clone(),
            enclosing: Vec::new(),
            total: Some(2),
        }];
        let mut ran = |step: usize, body: capdag::ForEachBodyCoordinate| {
            reports.push(capdag::MapReport::StepStarted { step_token_id: steps[step].clone(), body: body.clone() });
            reports.push(capdag::MapReport::StepEnded { step_token_id: steps[step].clone(), body, end: capdag::BodyStepEnd::Completed });
        };
        // Both files are through the first step; the second did all three
        // pages of one, and one page of the other.
        for (doc, pages) in [(0, 3), (1, 1)] {
            ran(0, of_doc(doc));
            (0..pages).for_each(|page| ran(1, of_page(doc, page)));
        }
        reports.push(capdag::MapReport::CutShort { foreach_token_id: inner.clone(), enclosing: of_page(1, 0).enclosing });
        for report in reports {
            watch.apply(&RunEvent { key, signal: RunSignal::MapReport(report) }).unwrap();
        }
        let mut outcomes = Notes { key, map: docs.foreach_token_id.to_string(), steps: [steps[0].to_string(), steps[1].to_string()], outcomes: Vec::new() };
        for event in [outcomes.outcome(0, None), outcomes.outcome(1, Some("stopped"))] {
            watch.apply(&event).unwrap();
        }
        let whole = RunSignal::StepProgress { token_id: docs.foreach_token_id.to_string(), cap_urn: String::new(), progress: 1.0 };
        watch.apply(&RunEvent { key, signal: whole }).unwrap();
        let line = plain_line(&watch.runs[&key], 1, &Style::plain());
        assert!(line.ends_with("stopped at 4 pages"), "{line}");
        assert_eq!(row_record(&watch.runs[&key], 1)["state"], "stopped");
        assert_eq!(row_record(&watch.runs[&key], 0)["state"], "done");
        watch.end_run(key, RunOutcome::Stopped).unwrap();
        let said = summary(&watch.runs[&key], &["out/a/1.txt".into()], true, &Style::plain());
        assert!(said[0].contains("2 steps · 1 of 2 docs done"), "{said:?}");
        assert!(said[2].ends_with("done (2/2 docs)") && said[3].ends_with("stopped at 4 pages"), "{said:?}");
        let record = map_record(&watch.runs[&key].maps[0]);
        assert_eq!((&record["done"], &record["stopped"]), (&1.into(), &1.into()));
    }

    // TEST20266: items that failed are said as failed, while the run goes on
    // and at its end, the first of them by the file's name with the reason,
    // and how many more there are.
    #[tokio::test]
    async fn test20266_items_that_failed_are_named_with_the_reason() {
        let (mut watch, key, map, steps) = over_notes(&note_names(10)).await;
        let mut notes = Notes { key, map, steps, outcomes: Vec::new() };
        watch.apply(&notes.opened(Some(10))).unwrap();
        for item in 0..10 {
            let failed = item < 5;
            watch.apply(&notes.started(0, item)).unwrap();
            let end = if failed { capdag::BodyStepEnd::Failed } else { capdag::BodyStepEnd::Completed };
            watch.apply(&notes.ended(0, item, end)).unwrap();
            if !failed {
                watch.apply(&notes.started(1, item)).unwrap();
                watch.apply(&notes.ended(1, item, capdag::BodyStepEnd::Completed)).unwrap();
            }
            let outcome = notes.outcome(item, failed.then_some("the note is empty"));
            watch.apply(&outcome).unwrap();
        }
        assert!(plain_line(&watch.runs[&key], 0, &Style::plain()).ends_with("10/10 notes · 5 failed"));
        watch.end_run(key, RunOutcome::Tolerated).unwrap();
        let said = summary(&watch.runs[&key], &["out/a.txt".into(), "out/b.txt".into()], true, &Style::plain());
        assert!(said[0].starts_with("⚠ the machine  2 steps · 5 of 10 notes done · 5 failed · "), "{said:?}");
        assert!(!said[0].contains("tolerated"), "{said:?}");
        assert_eq!(
            &said[1..],
            [
                "  2 files written in out/",
                "  notes/note-1.txt: summarize-en failed: the note is empty",
                "  notes/note-2.txt: summarize-en failed: the note is empty",
                "  notes/note-3.txt: summarize-en failed: the note is empty",
                "  … and 2 more failed",
            ]
        );
    }

    // TEST20267: where the terminal is too low for every step, the view shows
    // the one at work until the person selects another, and says how many are
    // not shown.
    #[test]
    fn test20267_a_low_terminal_shows_the_step_at_work() {
        let mut run = run_of(12);
        for row in &mut run.rows[..7] {
            row.state = StepState::Done;
        }
        run.rows[7].state = StepState::Running;
        let low = Size { width: 100, steps: 4 };
        let drawn = text(&run_lines(&run, Viewing::default(), Style::plain(), low));
        assert!(drawn.contains("›◐ step-7"), "{drawn}");
        assert!(drawn.contains("… 9 more steps: 6 above, 3 below"), "{drawn}");
        let selected = Viewing { selected: Some(0), show_log: false };
        let drawn = text(&run_lines(&run, selected, Style::plain(), low));
        assert!(drawn.contains("›✓ step-0") && !drawn.contains("step-7"), "{drawn}");
        let all = text(&run_lines(&run_of(4), Viewing::default(), Style::plain(), low));
        assert!(!all.contains("more step"), "all four fit: {all}");
    }
}
