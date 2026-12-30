//! What is known of the runs a command started, folded from their signals.
//!
//! Every way a run is shown — the live view, the plain lines, the JSON events —
//! reads the same [`Watch`]. A run is a list of rows in the order its steps
//! run: one for each step of the machine, those a map runs for each item among
//! them. A map says how many items it runs before the first, wherever that is
//! known, and how far each step of its body is.
//!
//! What a row shows of its step — waiting, running, done, skipped, failed —
//! is the model's decision (`CapDAG.Run.Step.on`, `capdag/formal`). A signal
//! the model refuses for the step's state is a run other than the one being
//! watched, and is an error, never drawn.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::time::{Duration, Instant};

use capdag::fabric::registry::FabricRegistry;

use super::error::CliResult;
use capdag::formal::run::step as model;
use capdag::orchestrator::observe::{RunEvent, RunKey, RunSignal};
use capdag::orchestrator::run_control::RunOutcome;
use capdag::orchestrator::machine_plan::StrandPlan;
use capdag::orchestrator::{BodyStepEnd, ForEachBodyCoordinate, MapReport, RunNote, StepOutcome};
use capdag::planner::{ExecutionNodeType, MachinePlan, StepToken};

pub use model::StepState;

/// One row of a run: a step of its machine.
#[derive(Debug, Clone)]
pub struct Row {
    /// The step's token: what the executor reports it under.
    pub token: String,
    /// What a person reads: the cap's alias.
    pub name: String,
    /// For a step run once per item: its items.
    pub items: Option<RowItems>,
    /// Whether that is in a map opened inside another's body.
    pub nested: bool,
    pub state: StepState,
    /// 0..=1, never going back.
    pub progress: f32,
    /// The latest thing its cartridge said, at the level shown.
    pub last: Option<String>,
    pub changed: Instant,
    /// The machine's inputs it reads, itself or through the steps before
    /// it: the plan's input nodes, by id.
    pub reads: Vec<String>,
}

/// How far a step run once per item is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RowItems {
    /// The map of the machine it runs in, by its place in the run's maps.
    pub map: usize,
    /// What the items are called: the machine's name for the sequence.
    pub of: String,
    /// How many there are, where that is known. Never for a step of a map
    /// opened inside another's body, which opens again for each item.
    pub total: Option<usize>,
    pub started: usize,
    /// How many it ended, however it did.
    pub ended: usize,
    /// How many of those it failed.
    pub failed: usize,
    /// How many of those a stop kept it from finishing.
    pub stopped: usize,
    /// The maps it runs in, by token, outermost first.
    pub within: Vec<String>,
    /// Whether a stop came with items still to come: it never started them.
    pub cut: bool,
}

impl RowItems {
    /// How many it ended that no stop cut short.
    pub fn finished(&self) -> usize {
        self.ended - self.stopped
    }

    /// Whether a stop kept it from an item, started or not.
    pub fn was_stopped(&self) -> bool {
        self.cut || self.stopped > 0
    }
}

/// Why an item did not come through a map.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemFailure {
    /// The step it failed at, by name.
    pub step: Option<String>,
    pub reason: String,
}

/// A map of the machine: its items, and how each ended.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MapWatch {
    pub token: String,
    /// Its body's steps, as a person reads them.
    pub name: String,
    /// What its items are called: the machine's name for the sequence.
    pub of: String,
    /// The plan's node its items come from, by id.
    pub source: String,
    /// How many there are, where that is known before they are run.
    pub total: Option<usize>,
    /// How many came through every step.
    pub done: usize,
    /// The items a step failed, by place, tolerated or not.
    pub failed: BTreeMap<usize, ItemFailure>,
    /// The items a stop kept from finishing.
    pub stopped: BTreeSet<usize>,
    /// What each item is called, in order, where the run was given them.
    pub names: Vec<String>,
}

impl MapWatch {
    /// Whether every item came through, as far as is known.
    pub fn whole(&self) -> bool {
        self.failed.is_empty() && self.stopped.is_empty() && self.total.map_or(true, |total| self.done == total)
    }

    /// What item `at` is called: its name where the run was given one.
    pub fn item(&self, at: usize) -> String {
        self.names.get(at).cloned().unwrap_or_else(|| format!("item {} of {}", at + 1, self.of))
    }
}

/// How many of a run's last log lines are kept at every level.
pub const HEARD: usize = 6;

/// One line a cartridge said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogLine {
    /// The row it is of, by name; `None` for the machine.
    pub step: Option<String>,
    pub level: String,
    pub message: String,
    /// Whether it is at the verbosity asked, and so said where the run is
    /// shown as it comes.
    pub said: bool,
}

/// What the run itself observed (13.4): said once, in its own form, never as
/// a cartridge's log line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoteLine {
    /// A live input opened: `input` (its name in the machine), the live
    /// source `urn`, read by the row `step` (none when the step reading it is
    /// inside a map's body) until the run is stopped.
    LiveInput { input: String, urn: String, step: Option<String>, token: String },
    /// A live feed dropped `lost` items at its capture edge before item `item`
    /// (from 0) of `input`.
    FeedGap { input: String, item: usize, lost: u64 },
    /// A step with no activity for `seconds`, still waited for: `step` is its
    /// row's name, or "machine". `downloads` are the cartridges and models
    /// whose download stood still as long, if any is what it waits for.
    Stalled { step: String, token: String, seconds: u64, downloads: Vec<String> },
    /// A call to an abstract cap ran `cap`, the one concrete cap that
    /// specializes `alias` for what it was sent; `cap_urn` is its URN.
    Narrowed { alias: String, cap: String, cap_urn: String, token: String },
}

/// One run of a machine, watched.
#[derive(Debug, Clone)]
pub struct RunWatch {
    pub key: RunKey,
    /// What the run is of: its input file, or the machine.
    pub label: String,
    /// The model it downloads, by its spec, when that is all it does: what its
    /// cartridge says of its progress is then what a person is shown.
    pub downloads: Option<String>,
    /// The steps of its machine: every cap it runs, a map's body's among them.
    pub rows: Vec<Row>,
    pub maps: Vec<MapWatch>,
    /// The log lines at the verbosity asked: each is said once.
    pub logs: Vec<LogLine>,
    /// The last [`HEARD`] log lines its cartridges said, at every level,
    /// whatever the verbosity: the log the live view shows on request.
    pub heard: VecDeque<LogLine>,
    pub notes: Vec<NoteLine>,
    /// The live inputs the run reads, in the order they opened.
    pub live: Vec<LiveRead>,
    /// What the plan names its nodes: an input by its name in the machine.
    pub node_names: HashMap<String, String>,
    pub started: Instant,
    pub ended: Option<(RunOutcome, Duration)>,
}

/// A live input a run reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveRead {
    /// The plan's input node, by id.
    pub node: String,
    /// Its name in the machine.
    pub name: String,
    /// Open until it ends, or the run is stopped or aborted: it then closes,
    /// and what it captured is finished.
    pub open: bool,
}

impl RunWatch {
    /// Keep `line` among the last [`HEARD`], and among the lines said when it
    /// is at the verbosity asked: its place there.
    fn hear(&mut self, line: LogLine) -> Option<usize> {
        if self.heard.len() == HEARD {
            self.heard.pop_front();
        }
        self.heard.push_back(line.clone());
        if !line.said {
            return None;
        }
        self.logs.push(line);
        Some(self.logs.len() - 1)
    }
}

/// What a watcher could not fold.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WatchError {
    #[error("a signal for run {run} strand {strand}, which this command did not start")]
    UnknownRun { run: usize, strand: usize },
    #[error("the run reports step {token}, which its plan does not have")]
    UnknownStep { token: String },
    #[error("the run reports its input {node}, which its plan does not name")]
    UnnamedInput { node: String },
    #[error("the run reports {report:?} for step '{name}', which is {state:?}: a step in that state cannot have it")]
    Refused { name: String, state: StepState, report: model::StepReport },
}

/// What one signal changed in a run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Changed {
    /// The rows it changed, by index, in order.
    pub rows: Vec<usize>,
    /// The log line it added, by index in the run's logs: each is said once,
    /// on the signal that added it.
    pub log: Option<usize>,
    /// The note it added, by index in the run's notes: said once, likewise.
    pub note: Option<usize>,
}

impl Changed {
    pub const NOTHING: Changed = Changed { rows: Vec::new(), log: None, note: None };

    pub fn row(index: usize) -> Changed {
        Changed { rows: vec![index], log: None, note: None }
    }
}

/// Every run a command started.
#[derive(Debug, Default)]
pub struct Watch {
    pub runs: BTreeMap<RunKey, RunWatch>,
    /// Lowest log level shown: 0 warnings and errors, 1 info, 2 debug.
    verbosity: i8,
    /// Whether the runs were asked to stop, or to abort: no input is live
    /// from then on.
    stopping: bool,
}

impl Watch {
    pub fn new(verbosity: i8) -> Self {
        Self {
            runs: BTreeMap::new(),
            verbosity,
            stopping: false,
        }
    }

    /// Start watching a run: its rows are its plan's steps and maps, in the
    /// order they run, named as a person names them.
    pub fn add_run(&mut self, key: RunKey, label: String, strand: &StrandPlan, registry: &FabricRegistry) -> CliResult<()> {
        let now = Instant::now();
        let (rows, maps) = rows_of(&strand.plan, &strand.node_names, registry, now)?;
        self.runs.insert(
            key,
            RunWatch {
                key,
                label,
                downloads: None,
                rows,
                maps,
                logs: Vec::new(),
                heard: VecDeque::new(),
                notes: Vec::new(),
                live: Vec::new(),
                node_names: strand.node_names.clone(),
                started: now,
                ended: None,
            },
        );
        Ok(())
    }

    /// Fold one signal in. Returns what it changed: a row, and the log line
    /// it added.
    pub fn apply(&mut self, event: &RunEvent) -> Result<Changed, WatchError> {
        let verbosity = self.verbosity;
        let stopping = self.stopping;
        let run = self.runs.get_mut(&event.key).ok_or(WatchError::UnknownRun {
            run: event.key.run,
            strand: event.key.strand,
        })?;
        let now = Instant::now();
        match &event.signal {
            RunSignal::Progress { progress, message, .. } => {
                let (Some(_), Some(row)) = (&run.downloads, run.rows.first_mut()) else { return Ok(Changed::NOTHING) };
                if message.is_empty() || over(&row.state) {
                    return Ok(Changed::NOTHING);
                }
                if row.state == StepState::Waiting {
                    row.state = report(row, model::StepReport::Progress { complete: false })?;
                }
                row.progress = row.progress.max(progress.clamp(0.0, 1.0));
                row.last = Some(message.clone());
                row.changed = now;
                Ok(Changed::row(0))
            }
            RunSignal::StepProgress { token_id, progress, .. } => {
                let complete = *progress >= 1.0;
                // A map's own progress: how far it is, its steps' items say;
                // the whole is said once every item has ended.
                if let Some(map) = run.maps.iter().position(|map| map.token == *token_id) {
                    if !complete {
                        return Ok(Changed::NOTHING);
                    }
                    let mut rows = Vec::new();
                    for (index, row) in run.rows.iter_mut().enumerate() {
                        if row.items.as_ref().is_some_and(|items| items.map == map) && !ended_for_good(&row.state) {
                            row.state = report(row, model::StepReport::Progress { complete })?;
                            row.progress = 1.0;
                            row.changed = now;
                            rows.push(index);
                        }
                    }
                    return Ok(Changed { rows, log: None, note: None });
                }
                let index = run.row(token_id)?;
                let row = &mut run.rows[index];
                row.state = report(row, model::StepReport::Progress { complete })?;
                row.progress = row.progress.max(progress.clamp(0.0, 1.0));
                row.changed = now;
                Ok(Changed::row(index))
            }
            RunSignal::StepReport(step) => {
                let index = run.row(step.step_token_id.as_str())?;
                if let Some(body) = &step.body {
                    // Of one item: how many the step ended is said by its
                    // map; why it failed one is said here.
                    if let StepOutcome::FailedTolerated { failure, .. } = &step.outcome {
                        let name = run.rows[index].name.clone();
                        if let Some((map, item)) = run.item_of(body) {
                            if !map.stopped.contains(&item) && failure.class != capdag::AttributionClass::User {
                                map.failed
                                    .entry(item)
                                    .or_insert(ItemFailure { step: Some(name), reason: failure.message.clone() });
                            }
                        }
                    }
                    return Ok(Changed::NOTHING);
                }
                let row = &mut run.rows[index];
                let report_of = match &step.outcome {
                    StepOutcome::Skipped { .. } => Some(model::StepReport::Skipped),
                    StepOutcome::FailedTolerated { .. } => Some(model::StepReport::Tolerated),
                    StepOutcome::Completed { .. } => None,
                };
                if let Some(report_of) = report_of {
                    row.state = report(row, report_of)?;
                    row.changed = now;
                }
                Ok(Changed::row(index))
            }
            RunSignal::MapReport(MapReport::Opened { foreach_token_id, enclosing, total }) => {
                // A map inside another's body opens again for each item:
                // what it says is of one item, not of the run.
                if !enclosing.is_empty() {
                    return Ok(Changed::NOTHING);
                }
                let at = run
                    .maps
                    .iter()
                    .position(|map| map.token == foreach_token_id.as_str())
                    .ok_or_else(|| WatchError::UnknownStep { token: foreach_token_id.to_string() })?;
                run.maps[at].total = *total;
                let mut rows = Vec::new();
                for (index, row) in run.rows.iter_mut().enumerate() {
                    if row.nested {
                        continue;
                    }
                    if let Some(items) = row.items.as_mut().filter(|items| items.map == at) {
                        items.total = *total;
                        rows.push(index);
                    }
                }
                Ok(Changed { rows, log: None, note: None })
            }
            RunSignal::MapReport(MapReport::StepStarted { step_token_id, .. }) => {
                let index = run.row(step_token_id.as_str())?;
                let row = &mut run.rows[index];
                if row.state == StepState::Waiting {
                    row.state = report(row, model::StepReport::Progress { complete: false })?;
                }
                if let Some(items) = &mut row.items {
                    items.started += 1;
                }
                row.changed = now;
                Ok(Changed::row(index))
            }
            RunSignal::MapReport(MapReport::StepEnded { step_token_id, body, end }) => {
                let index = run.row(step_token_id.as_str())?;
                let row = &mut run.rows[index];
                if let Some(items) = &mut row.items {
                    items.ended += 1;
                    match end {
                        BodyStepEnd::Failed => items.failed += 1,
                        BodyStepEnd::Stopped => items.stopped += 1,
                        BodyStepEnd::Completed | BodyStepEnd::Skipped => {}
                    }
                    // How far the step is, is how many of the items it is
                    // through; the whole is the map's to say, as it ends.
                    if let Some(total) = items.total.filter(|total| items.ended < *total) {
                        row.progress = row.progress.max(items.ended as f32 / total as f32);
                    }
                }
                row.changed = now;
                if *end == BodyStepEnd::Stopped {
                    if let Some((map, item)) = run.item_of(body) {
                        map.stopped.insert(item);
                    }
                }
                Ok(Changed::row(index))
            }
            // Every step inside the map was stopped with items to come; and,
            // where the map is inside another's body, so was the item around it.
            RunSignal::MapReport(MapReport::CutShort { foreach_token_id, enclosing }) => {
                let mut rows = Vec::new();
                for (index, row) in run.rows.iter_mut().enumerate() {
                    if let Some(items) = row.items.as_mut().filter(|items| items.within.iter().any(|map| map == foreach_token_id.as_str())) {
                        items.cut = true;
                        row.changed = now;
                        rows.push(index);
                    }
                }
                if let Some(around) = enclosing.first() {
                    if let Some(map) = run.maps.iter_mut().find(|map| map.token == around.foreach_token_id.as_str()) {
                        map.stopped.insert(around.body_index);
                    }
                }
                Ok(Changed { rows, log: None, note: None })
            }
            // An item is told by what each step does with it.
            RunSignal::ForEachItems { .. } => Ok(Changed::NOTHING),
            RunSignal::BodyOutcomes(outcomes) => {
                let names: HashMap<String, String> =
                    run.rows.iter().map(|row| (row.token.clone(), row.name.clone())).collect();
                for map in &mut run.maps {
                    map.done = 0;
                    let mine = outcomes.iter().filter(|o| {
                        o.enclosing.is_empty() && o.foreach_token_id.as_ref().is_some_and(|t| t.as_str() == map.token)
                    });
                    for outcome in mine {
                        let at = outcome.body_index;
                        if !outcome.success && !map.stopped.contains(&at) {
                            map.failed.entry(at).or_insert_with(|| ItemFailure {
                                step: outcome.failed_token_id.as_ref().and_then(|token| names.get(token.as_str()).cloned()),
                                reason: outcome.error.clone().unwrap_or_default(),
                            });
                        }
                        if outcome.success && !map.failed.contains_key(&at) && !map.stopped.contains(&at) {
                            map.done += 1;
                        }
                    }
                }
                Ok(Changed::NOTHING)
            }
            RunSignal::Log(record) => {
                let level_rank = match record.level.as_str() {
                    "error" | "warn" | "warning" => 0,
                    "info" => 1,
                    _ => 2,
                };
                let index = record
                    .step_token_id
                    .as_ref()
                    .and_then(|token| run.rows.iter().position(|row| row.token == token.as_str()));
                let line = LogLine {
                    step: index.map(|i| run.rows[i].name.clone()),
                    level: record.level.clone(),
                    message: record.message.clone(),
                    said: level_rank <= verbosity,
                };
                let Some(log) = run.hear(line) else {
                    return Ok(Changed::NOTHING);
                };
                if let Some(i) = index {
                    run.rows[i].last = Some(record.message.clone());
                    run.rows[i].changed = now;
                }
                Ok(Changed { rows: index.into_iter().collect(), log: Some(log), note: None })
            }
            // How a device feed the host opened ended: said as a cartridge's
            // report of a feed it opened is, one info line of the machine.
            RunSignal::Note(RunNote::LiveFeedEnded { input, tally }) => {
                for live in run.live.iter_mut().filter(|live| live.node == *input) {
                    live.open = false;
                }
                let line = LogLine {
                    step: None,
                    level: "info".to_string(),
                    message: tally.message(),
                    said: verbosity >= 1,
                };
                Ok(run.hear(line).map_or(Changed::NOTHING, |log| Changed { rows: Vec::new(), log: Some(log), note: None }))
            }
            RunSignal::Note(note) => {
                // The run reads a live input from now on, whatever is said;
                // unless it was already asked to stop, which closed it.
                if let RunNote::LiveInput { input, .. } = note {
                    let name = run.name_of_input(input)?;
                    if stopping {
                        return Ok(Changed::NOTHING);
                    }
                    if run.live.iter().all(|live| live.node != *input) {
                        run.live.push(LiveRead { node: input.clone(), name, open: true });
                    }
                }
                // Not failures: -q says none of them.
                if verbosity < 0 {
                    return Ok(Changed::NOTHING);
                }
                let line = match note {
                    RunNote::LiveInput { step_token_id, input, reference_urn } => {
                        let token = step_token_id.as_str().to_string();
                        NoteLine::LiveInput {
                            input: run.name_of_input(input)?,
                            urn: reference_urn.clone(),
                            step: run.rows.iter().find(|row| row.token == token).map(|row| row.name.clone()),
                            token,
                        }
                    }
                    RunNote::FeedGap { input, item, lost, .. } => {
                        NoteLine::FeedGap { input: run.name_of_input(input)?, item: *item, lost: *lost }
                    }
                    RunNote::Stalled { step_token_id, seconds, downloads, .. } => {
                        let token = step_token_id.as_str().to_string();
                        let step = run
                            .rows
                            .iter()
                            .find(|row| row.token == token)
                            .map(|row| row.name.clone())
                            .unwrap_or_else(|| "machine".to_string());
                        NoteLine::Stalled { step, token, seconds: *seconds, downloads: downloads.clone() }
                    }
                    RunNote::Narrowed { step_token_id, alias, cap, cap_urn, .. } => NoteLine::Narrowed {
                        alias: alias.clone(),
                        cap: cap.clone(),
                        cap_urn: cap_urn.clone(),
                        token: step_token_id.as_str().to_string(),
                    },
                    RunNote::LiveFeedEnded { .. } => unreachable!("folded as a log line above"),
                };
                run.notes.push(line);
                Ok(Changed { rows: Vec::new(), log: None, note: Some(run.notes.len() - 1) })
            }
        }
    }

    /// The step a run failed at, by its token: shown failed.
    pub fn failed_at(&mut self, key: RunKey, token: &str) -> Result<(), WatchError> {
        let Some(run) = self.runs.get_mut(&key) else {
            return Err(WatchError::UnknownRun { run: key.run, strand: key.strand });
        };
        let index = run.row(token)?;
        let row = &mut run.rows[index];
        row.state = report(row, model::StepReport::Failed)?;
        Ok(())
    }

    /// The runs were asked to stop, or to abort: every live input they read
    /// closes, and no step waits on one any more.
    pub fn close_live_inputs(&mut self) {
        self.stopping = true;
        for run in self.runs.values_mut() {
            for live in &mut run.live {
                live.open = false;
            }
        }
    }

    /// A run ended: no row is left waiting or running.
    pub fn end_run(&mut self, key: RunKey, outcome: RunOutcome) -> Result<(), WatchError> {
        let Some(run) = self.runs.get_mut(&key) else {
            return Err(WatchError::UnknownRun { run: key.run, strand: key.strand });
        };
        let completed = matches!(outcome, RunOutcome::Completed | RunOutcome::Tolerated);
        let aborted = matches!(outcome, RunOutcome::Aborted | RunOutcome::Failed);
        for row in &mut run.rows {
            row.state = report(row, model::StepReport::RunEnded { completed, aborted })?;
        }
        run.ended = Some((outcome, run.started.elapsed()));
        Ok(())
    }
}

impl RunWatch {
    /// What a running row waits on: the live inputs it reads that are still
    /// open, as "until <input> is stopped". None for a row in any other
    /// state, or that reads none.
    pub fn waits_on(&self, row: &Row) -> Option<String> {
        if row.state != StepState::Running {
            return None;
        }
        let names: Vec<&str> = self
            .live
            .iter()
            .filter(|live| live.open && row.reads.contains(&live.node))
            .map(|live| live.name.as_str())
            .collect();
        (!names.is_empty()).then(|| format!("until {} {} stopped", names.join(" and "), if names.len() == 1 { "is" } else { "are" }))
    }

    /// Which of the machine's steps the row at `index` is, counted from 1, of
    /// how many: `2/3`. The count is the closing line's.
    pub fn number(&self, index: usize) -> String {
        format!("{}/{}", index + 1, self.rows.len())
    }

    /// The items the run was given at the input `node`, by name, for the maps
    /// that run on them.
    pub fn name_items(&mut self, node: &str, names: &[String]) {
        for map in self.maps.iter_mut().filter(|map| map.source == node) {
            map.names = names.to_vec();
        }
    }

    /// The map of the machine a run of a map's body is in, and which of its
    /// items that is.
    fn item_of(&mut self, body: &ForEachBodyCoordinate) -> Option<(&mut MapWatch, usize)> {
        let (token, item) = match body.enclosing.first() {
            Some(outer) => (&outer.foreach_token_id, outer.body_index),
            None => (&body.foreach_token_id, body.body_index),
        };
        self.maps.iter_mut().find(|map| map.token == token.as_str()).map(|map| (map, item))
    }

    /// The live inputs still open.
    pub fn live_open(&self) -> impl Iterator<Item = &LiveRead> {
        self.live.iter().filter(|live| live.open)
    }

    /// An input of the run by its name in the machine.
    fn name_of_input(&self, node: &str) -> Result<String, WatchError> {
        self.node_names
            .get(node)
            .cloned()
            .ok_or_else(|| WatchError::UnnamedInput { node: node.to_string() })
    }

    fn row(&self, token: &str) -> Result<usize, WatchError> {
        self.rows
            .iter()
            .position(|row| row.token == token)
            .ok_or_else(|| WatchError::UnknownStep { token: token.to_string() })
    }
}

/// Whether a step in this state is told no more of its progress.
/// Whether a step in this state has ended.
pub fn over(state: &StepState) -> bool {
    !matches!(state, StepState::Waiting | StepState::Running)
}

fn ended_for_good(state: &StepState) -> bool {
    !matches!(state, StepState::Waiting | StepState::Running | StepState::Done)
}

/// The model's decision about one report for a row.
fn report(row: &Row, report: model::StepReport) -> Result<StepState, WatchError> {
    model::on(row.state.clone(), report.clone()).ok_or_else(|| WatchError::Refused {
        name: row.name.clone(),
        state: row.state.clone(),
        report,
    })
}

/// The steps a map's `body` runs, by the plan's node: its own, and those of the
/// maps opened inside it, whose bodies list theirs; each with the maps it is
/// in, outermost first.
fn steps_in<'a>(plan: &'a MachinePlan, maps: &[&'a str], body: &'a [String]) -> Vec<(&'a str, Vec<&'a str>)> {
    body.iter()
        .filter_map(|id| plan.nodes.get(id).map(|node| (id.as_str(), node)))
        .flat_map(|(id, node)| match &node.node_type {
            ExecutionNodeType::Cap { .. } => vec![(id, maps.to_vec())],
            ExecutionNodeType::ForEach { body, .. } => steps_in(plan, &[maps, &[id]].concat(), body),
            _ => Vec::new(),
        })
        .collect()
}

/// The rows of a plan, one for each step in the order they run, a map's where
/// the map is; and its maps that are in no other.
fn rows_of(
    plan: &MachinePlan,
    node_names: &HashMap<String, String>,
    registry: &FabricRegistry,
    now: Instant,
) -> CliResult<(Vec<Row>, Vec<MapWatch>)> {
    let in_a_body: std::collections::HashSet<&str> = plan
        .nodes
        .values()
        .filter_map(|node| match &node.node_type {
            ExecutionNodeType::ForEach { body, .. } => Some(body.iter().map(String::as_str)),
            _ => None,
        })
        .flatten()
        .collect();
    let order: Vec<&str> = match plan.topological_order() {
        Ok(nodes) => nodes.iter().map(|node| node.id.as_str()).collect(),
        Err(_) => {
            let mut ids: Vec<&str> = plan.nodes.keys().map(String::as_str).collect();
            ids.sort();
            ids
        }
    };
    let names: HashMap<&str, String> = plan
        .nodes
        .iter()
        .filter_map(|(id, node)| match &node.node_type {
            ExecutionNodeType::Cap { cap_urn, .. } => {
                Some(super::names::cap_urn(registry, cap_urn).map(|name| (id.as_str(), name)))
            }
            _ => None,
        })
        .collect::<CliResult<_>>()?;
    // What each node is computed from, to find the inputs a row reads.
    let mut from: HashMap<&str, Vec<&str>> = HashMap::new();
    for edge in &plan.edges {
        from.entry(edge.to_node.as_str()).or_default().push(edge.from_node.as_str());
    }
    let reads = |id: &str| -> Vec<String> {
        let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
        let mut todo = vec![id];
        let mut inputs = Vec::new();
        while let Some(node) = todo.pop() {
            if !seen.insert(node) {
                continue;
            }
            if let Some(found) = plan.nodes.get(node) {
                if matches!(found.node_type, ExecutionNodeType::InputSlot { .. }) {
                    inputs.push(node.to_string());
                }
            }
            todo.extend(from.get(node).into_iter().flatten().copied());
        }
        inputs.sort();
        inputs
    };
    // What a map's items are called: the machine's name for what it runs over.
    let of = |map: &str| -> String {
        match plan.nodes.get(map).map(|node| &node.node_type) {
            Some(ExecutionNodeType::ForEach { sources, .. }) => sources
                .iter()
                .map(|source| node_names.get(&source.node).cloned().unwrap_or_else(|| source.node.clone()))
                .collect::<Vec<_>>()
                .join(", "),
            _ => String::new(),
        }
    };
    let map_token = |map: &str| match plan.nodes.get(map).map(|node| &node.node_type) {
        Some(ExecutionNodeType::ForEach { token_id, .. }) => Some(token_id.as_str().to_string()),
        _ => None,
    };
    let row = |token: &StepToken, id: &str, reads: Vec<String>, items: Option<RowItems>, nested: bool| Row {
        token: token.as_str().to_string(),
        name: names[id].clone(),
        items,
        nested,
        state: StepState::Waiting,
        progress: 0.0,
        last: None,
        changed: now,
        reads,
    };
    let mut rows = Vec::new();
    let mut maps: Vec<MapWatch> = Vec::new();
    for id in &order {
        if in_a_body.contains(id) {
            continue;
        }
        match &plan.nodes[*id].node_type {
            ExecutionNodeType::Cap { token_id, .. } => rows.push(row(token_id, id, reads(id), None, false)),
            ExecutionNodeType::ForEach { token_id, sources, body } => {
                let inside: HashMap<&str, Vec<&str>> = steps_in(plan, &[id], body).into_iter().collect();
                let steps: Vec<&str> = order.iter().copied().filter(|step| inside.contains_key(step)).collect();
                let own: Vec<String> =
                    steps.iter().filter(|step| inside[*step] == [*id]).map(|step| names[step].clone()).collect();
                for step in steps {
                    let ExecutionNodeType::Cap { token_id, .. } = &plan.nodes[step].node_type else { continue };
                    let around = &inside[step];
                    let within = around.iter().filter_map(|map| map_token(map)).collect();
                    let of = of(around.last().expect("a step of a map is in one"));
                    let items = RowItems { map: maps.len(), of, within, ..RowItems::default() };
                    rows.push(row(token_id, step, reads(id), Some(items), around.len() > 1));
                }
                maps.push(MapWatch {
                    token: token_id.as_str().to_string(),
                    name: own.join(" → "),
                    of: of(id),
                    source: sources.first().map(|source| source.node.clone()).unwrap_or_default(),
                    ..MapWatch::default()
                });
            }
            _ => {}
        }
    }
    Ok((rows, maps))
}

#[cfg(test)]
mod tests {
    use super::*;

    // TEST24886: every step of a machine is a row, those a map runs for each
    // item where the map is, and those of a map opened inside it, whose items
    // are its own.
    #[test]
    fn test24886_every_step_a_map_runs_is_found_with_the_map_it_is_in() {
        use capdag::planner::MachineNode;
        let mut plan = MachinePlan::new("m");
        plan.add_node(MachineNode::cap("first", "cap:first"));
        plan.add_node(MachineNode::cap("second", "cap:second"));
        plan.add_node(MachineNode::cap("inner", "cap:inner"));
        plan.add_node(MachineNode::for_each("inside", Vec::new(), vec!["inner".into()]));
        let outer = ["first".to_string(), "inside".to_string(), "second".to_string()];
        assert_eq!(
            steps_in(&plan, &["map"], &outer),
            [("first", vec!["map"]), ("inner", vec!["map", "inside"]), ("second", vec!["map"])]
        );
    }

    // TEST22280: a log line is said on the signal that adds it and on no other:
    // the signals after it change nothing it says, so a failure's message is
    // said once however many signals follow it.
    #[test]
    fn test22280_a_log_line_is_said_once() {
        let registry = FabricRegistry::new_for_test();
        let key = RunKey { run: 0, strand: 0 };
        let mut watch = Watch::new(0);
        let strand = StrandPlan { strand: 0, plan: MachinePlan::new("m"), node_names: HashMap::new() };
        watch.add_run(key, "in.txt".into(), &strand, &registry).unwrap();
        let log = |message: &str| RunEvent {
            key,
            signal: RunSignal::Log(capdag::PipelineLogRecord {
                step_token_id: None,
                cap_urn: None,
                level: "error".into(),
                attribution_class: capdag::failure::AttributionClass::Input,
                message: message.into(),
                meta: None,
                body_index: None,
                arg_urn: None,
            }),
        };
        let progress = RunEvent {
            key,
            signal: RunSignal::Progress { progress: 0.5, cap_urn: String::new(), message: String::new() },
        };
        let changes: Vec<Changed> = [log("one"), progress.clone(), progress.clone(), log("two"), progress]
            .iter()
            .map(|event| watch.apply(event).expect("the signal folds in"))
            .collect();
        assert_eq!(
            changes,
            [
                Changed { rows: Vec::new(), log: Some(0), note: None },
                Changed::NOTHING,
                Changed::NOTHING,
                Changed { rows: Vec::new(), log: Some(1), note: None },
                Changed::NOTHING,
            ]
        );
        let said: Vec<&str> = watch.runs[&key].logs.iter().map(|log| log.message.as_str()).collect();
        assert_eq!(said, ["one", "two"]);
        // Quiet (-q) shows no log line: one adds nothing to say.
        let mut quiet = Watch::new(-1);
        quiet.add_run(key, "in.txt".into(), &strand, &registry).unwrap();
        assert_eq!(quiet.apply(&log("not shown")).unwrap(), Changed::NOTHING);
    }

    // TEST24407: every log line is kept to be shown on request, at every
    // level and whatever the verbosity, the last few of them; only those at
    // the verbosity asked are said, and each kept line says whether it was.
    #[test]
    fn test24407_every_log_line_is_heard_and_only_those_asked_for_are_said() {
        let registry = FabricRegistry::new_for_test();
        let key = RunKey { run: 0, strand: 0 };
        let mut watch = Watch::new(0);
        let strand = StrandPlan { strand: 0, plan: MachinePlan::new("m"), node_names: HashMap::new() };
        watch.add_run(key, "in.txt".into(), &strand, &registry).unwrap();
        let log = |level: &str, message: &str| RunEvent {
            key,
            signal: RunSignal::Log(capdag::PipelineLogRecord {
                step_token_id: None,
                cap_urn: None,
                level: level.into(),
                attribution_class: capdag::failure::AttributionClass::Internal,
                message: message.into(),
                meta: None,
                body_index: None,
                arg_urn: None,
            }),
        };
        assert_eq!(watch.apply(&log("info", "loading the model")).unwrap(), Changed::NOTHING);
        assert_eq!(watch.apply(&log("loading_model", "Loading: q4.gguf")).unwrap(), Changed::NOTHING);
        assert_eq!(watch.apply(&log("warn", "the page is blank")).unwrap(), Changed { rows: Vec::new(), log: Some(0), note: None });
        let run = &watch.runs[&key];
        let heard: Vec<(&str, bool)> = run.heard.iter().map(|l| (l.message.as_str(), l.said)).collect();
        assert_eq!(heard, [("loading the model", false), ("Loading: q4.gguf", false), ("the page is blank", true)]);
        let said: Vec<&str> = run.logs.iter().map(|l| l.message.as_str()).collect();
        assert_eq!(said, ["the page is blank"]);
        for n in 0..HEARD {
            watch.apply(&log("debug", &format!("token {n}"))).unwrap();
        }
        let heard: Vec<&str> = watch.runs[&key].heard.iter().map(|l| l.message.as_str()).collect();
        assert_eq!(heard.len(), HEARD, "only the last few are kept");
        assert_eq!(heard.last(), Some(&format!("token {}", HEARD - 1).as_str()));
    }

    // TEST24724: how a device feed the host opened ended is said as a
    // cartridge's report of its own feed is: one info line of the machine,
    // in the same words, said at -v and not below.
    #[test]
    fn test24724_a_host_feeds_end_is_said_as_a_cartridges_is() {
        let registry = FabricRegistry::new_for_test();
        let key = RunKey { run: 0, strand: 0 };
        let strand = StrandPlan { strand: 0, plan: MachinePlan::new("m"), node_names: HashMap::new() };
        let tally = capdag::bifaci::live_feed::LiveFeedTally {
            reference_urn: "media:audio;live;microphone".into(),
            device: Some("MacBook Pro Microphone".into()),
            items: 1522,
            bytes: 3_117_056,
            overruns: 0,
        };
        let ended = RunEvent {
            key,
            signal: RunSignal::Note(RunNote::LiveFeedEnded { input: "input_slot_mic".into(), tally: tally.clone() }),
        };
        let mut watch = Watch::new(1);
        watch.add_run(key, "machine".into(), &strand, &registry).unwrap();
        assert_eq!(watch.apply(&ended).unwrap(), Changed { rows: Vec::new(), log: Some(0), note: None });
        let run = &watch.runs[&key];
        assert_eq!(
            run.logs,
            vec![LogLine { step: None, level: "info".into(), message: tally.message(), said: true }],
            "the words a cartridge's LOG carries"
        );
        assert_eq!(
            tally.message(),
            "live feed media:audio;live;microphone ended from 'MacBook Pro Microphone': 1522 item(s), 3117056 byte(s), 0 lost to overrun"
        );
        assert!(run.notes.is_empty());
        let mut plain = Watch::new(0);
        plain.add_run(key, "machine".into(), &strand, &registry).unwrap();
        assert_eq!(plain.apply(&ended).unwrap(), Changed::NOTHING, "an info line is said at -v");
        let heard: Vec<(&str, bool)> =
            plain.runs[&key].heard.iter().map(|l| (l.message.as_str(), l.said)).collect();
        assert_eq!(heard, [(tally.message().as_str(), false)], "and kept to be shown on request below it");
    }

    // TEST8089: what the run itself observes is said once in its own form and
    // never as a log line: a live feed's gap and a stall each add a note,
    // said as its own line and its own --json record (feed_gap, stalled), and
    // -q says neither.
    #[test]
    fn test8089_a_feed_gap_and_a_stall_are_notes_not_log_lines() {
        let registry = FabricRegistry::new_for_test();
        let key = RunKey { run: 0, strand: 1 };
        let mut watch = Watch::new(0);
        // The plan names its input: the run reports it by the node's id.
        let node_names = HashMap::from([("input_slot_0".to_string(), "camera".to_string())]);
        let strand = StrandPlan { strand: 1, plan: MachinePlan::new("m"), node_names };
        watch.add_run(key, "in.txt".into(), &strand, &registry).unwrap();
        let token: capdag::planner::StepToken = "step_map".parse().unwrap();
        let gap = RunEvent {
            key,
            signal: RunSignal::Note(RunNote::FeedGap { step_token_id: token.clone(), input: "input_slot_0".into(), item: 4, lost: 2 }),
        };
        let stall = RunEvent {
            key,
            signal: RunSignal::Note(RunNote::Stalled { step_token_id: token.clone(), cap_urn: None, body_index: None, seconds: 30, downloads: Vec::new() }),
        };
        assert_eq!(watch.apply(&gap).unwrap(), Changed { rows: Vec::new(), log: None, note: Some(0) });
        assert_eq!(watch.apply(&stall).unwrap(), Changed { rows: Vec::new(), log: None, note: Some(1) });
        let run = &watch.runs[&key];
        assert!(run.logs.is_empty(), "neither is a log line");
        assert_eq!(super::super::live::note_line(&run.notes[0]), "camera: the live feed dropped 2 item(s) before item 5\n");
        assert_eq!(super::super::live::note_line(&run.notes[1]), "machine: no activity for 30s; still waiting\n");
        assert_eq!(
            super::super::live::note_record(key, &run.notes[0]),
            serde_json::json!({"type": "feed_gap", "run": 0, "strand": 1, "input": "camera", "item": 4, "lost": 2})
        );
        assert_eq!(
            super::super::live::note_record(key, &run.notes[1]),
            serde_json::json!({"type": "stalled", "run": 0, "strand": 1, "step": "machine", "token": "step_map", "seconds": 30, "downloads": []})
        );
        // A download that stood still as long is named as what does.
        let waiting = |downloads: &[&str]| {
            let mut watch = Watch::new(0);
            watch.add_run(key, "in.txt".into(), &strand, &registry).unwrap();
            let downloads = downloads.iter().map(|what| what.to_string()).collect();
            let note = RunNote::Stalled { step_token_id: token.clone(), cap_urn: None, body_index: None, seconds: 120, downloads };
            watch.apply(&RunEvent { key, signal: RunSignal::Note(note) }).unwrap();
            let note = &watch.runs[&key].notes[0];
            (super::super::live::note_line(note), super::super::live::note_record(key, note)["downloads"].clone())
        };
        assert_eq!(
            waiting(&["ggufcartridge"]),
            (
                "machine: the download of ggufcartridge has stood still for 120s; still waiting\n".to_string(),
                serde_json::json!(["ggufcartridge"])
            )
        );
        assert_eq!(
            waiting(&["a", "b", "hf:c/d"]).0,
            "machine: the downloads of a, b and hf:c/d have stood still for 120s; still waiting\n"
        );
        // Neither is a failure: -q says neither.
        let mut quiet = Watch::new(-1);
        quiet.add_run(key, "in.txt".into(), &strand, &registry).unwrap();
        assert_eq!(quiet.apply(&gap).unwrap(), Changed::NOTHING);
        assert_eq!(quiet.apply(&stall).unwrap(), Changed::NOTHING);
    }

    // TEST8523: a call to an abstract cap says what it ran, once per call, as
    // a note: "<alias> → <cap>" on its own line, and a `narrowed` --json
    // record naming the concrete cap's alias and URN; never a log line.
    #[test]
    fn test8523_a_narrowed_call_says_what_it_ran() {
        let registry = FabricRegistry::new_for_test();
        let key = RunKey { run: 0, strand: 1 };
        let mut watch = Watch::new(0);
        let strand = StrandPlan { strand: 1, plan: MachinePlan::new("m"), node_names: HashMap::new() };
        watch.add_run(key, "a.pdf".into(), &strand, &registry).unwrap();
        let token: capdag::planner::StepToken = "step_0".parse().unwrap();
        let pdf = r#"cap:disbind;in="media:document;ext=pdf";out="media:enc=utf8;list;page""#;
        let narrowed = |cap: &str, body_index: usize| RunEvent {
            key,
            signal: RunSignal::Note(RunNote::Narrowed {
                step_token_id: token.clone(),
                alias: "disbind".into(),
                cap: cap.into(),
                cap_urn: pdf.into(),
                body_index: Some(body_index),
            }),
        };
        assert_eq!(watch.apply(&narrowed("disbind-pdf", 0)).unwrap(), Changed { rows: Vec::new(), log: None, note: Some(0) });
        assert_eq!(watch.apply(&narrowed("disbind-epub", 1)).unwrap(), Changed { rows: Vec::new(), log: None, note: Some(1) });
        let run = &watch.runs[&key];
        assert!(run.logs.is_empty(), "a narrowing is no log line");
        assert_eq!(super::super::live::note_line(&run.notes[0]), "disbind \u{2192} disbind-pdf\n");
        assert_eq!(super::super::live::note_line(&run.notes[1]), "disbind \u{2192} disbind-epub\n");
        assert_eq!(
            super::super::live::note_record(key, &run.notes[0]),
            serde_json::json!({
                "type": "narrowed", "run": 0, "strand": 1, "alias": "disbind",
                "cap": "disbind-pdf", "cap_urn": pdf, "token": "step_0",
            })
        );
    }
}
