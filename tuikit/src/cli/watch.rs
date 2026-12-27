//! What is known of the runs a command started, folded from their signals.
//!
//! Every way a run is shown — the live view, the plain lines, the JSON events —
//! reads the same [`Watch`]. A run is a list of rows in the order its steps
//! run: each step of the machine, and each map with the steps of its body
//! (a map runs its body once per item; the executor reports a map's progress
//! under the map, and its items as they are dispatched and as they end).
//!
//! What a row shows of its step — waiting, running, done, skipped, failed —
//! is the model's decision (`CapDAG.Run.Step.on`, `capdag/formal`). A signal
//! the model refuses for the step's state is a run other than the one being
//! watched, and is an error, never drawn.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::time::{Duration, Instant};

use capdag::fabric::registry::FabricRegistry;

use super::error::CliResult;
use capdag::formal::run::step as model;
use capdag::orchestrator::observe::{RunEvent, RunKey, RunSignal};
use capdag::orchestrator::run_control::RunOutcome;
use capdag::orchestrator::machine_plan::StrandPlan;
use capdag::orchestrator::{RunNote, StepOutcome};
use capdag::planner::{ExecutionNodeType, MachinePlan};

pub use model::StepState;

/// One row of a run: a step, or a map with its body.
#[derive(Debug, Clone)]
pub struct Row {
    /// The step's or the map's token: what the executor reports it under.
    pub token: String,
    /// What a person reads: the cap's alias; for a map, its body's caps.
    pub name: String,
    pub map: Option<MapItems>,
    pub state: StepState,
    /// 0..=1, never going back.
    pub progress: f32,
    /// The latest thing its cartridge said, at the level shown.
    pub last: Option<String>,
    pub changed: Instant,
    /// For a map, its body's steps' tokens: a log line one of them says is
    /// the map's.
    pub body: Vec<String>,
    /// How many of the machine's steps it is: one, or every step a map runs
    /// for an item, those of the maps inside it among them.
    pub steps: usize,
    /// The machine's inputs it reads, itself or through the steps before
    /// it: the plan's input nodes, by id.
    pub reads: Vec<String>,
}

/// A map's items: how many were started, ended, failed, and of how many.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MapItems {
    pub started: usize,
    pub done: usize,
    pub failed: usize,
    /// Known once the source has ended, or from the start for a bounded one.
    pub total: Option<usize>,
    /// The item being run, as the executor previews it.
    pub current: Option<String>,
    /// What the items are called: the machine's name for the sequence.
    pub of: String,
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
    /// row's name, or "machine".
    Stalled { step: String, token: String, seconds: u64 },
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
    /// How many steps its machine has: every cap it runs, a map's body's
    /// among them. A map is one row, however many steps its body holds.
    pub steps: usize,
    pub rows: Vec<Row>,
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
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Changed {
    /// The row it changed, by index.
    pub row: Option<usize>,
    /// The log line it added, by index in the run's logs: each is said once,
    /// on the signal that added it.
    pub log: Option<usize>,
    /// The note it added, by index in the run's notes: said once, likewise.
    pub note: Option<usize>,
}

impl Changed {
    pub const NOTHING: Changed = Changed { row: None, log: None, note: None };

    pub fn row(index: usize) -> Changed {
        Changed { row: Some(index), log: None, note: None }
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
        let rows = rows_of(&strand.plan, &strand.node_names, registry, now)?;
        let steps = strand.plan.nodes.values().filter(|node| node.is_cap()).count();
        self.runs.insert(
            key,
            RunWatch {
                key,
                label,
                steps,
                rows,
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
            RunSignal::Progress { .. } => Ok(Changed::NOTHING),
            RunSignal::StepProgress { token_id, progress, .. } => {
                let index = run.row(token_id)?;
                let row = &mut run.rows[index];
                let complete = *progress >= 1.0;
                row.state = report(row, model::StepReport::Progress { complete })?;
                row.progress = row.progress.max(progress.clamp(0.0, 1.0));
                row.changed = now;
                Ok(Changed::row(index))
            }
            RunSignal::StepReport(step) => {
                let Ok(index) = run.row(step.step_token_id.as_str()) else {
                    // A step inside a map's body: its report is its map's
                    // item's, and the body outcome says how the item ended.
                    return Ok(Changed::NOTHING);
                };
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
            RunSignal::ForEachItems { map_token, items } => {
                let Ok(index) = run.row(map_token) else {
                    // A map inside another map's body: shown as its outer map's items.
                    return Ok(Changed::NOTHING);
                };
                let row = &mut run.rows[index];
                if let Some(map) = &mut row.map {
                    map.started += items.iter().filter(|item| item.enclosing.is_empty()).count();
                    if let Some(last) = items.last() {
                        map.current = last.item_preview_text.clone();
                    }
                }
                if row.state == StepState::Waiting {
                    row.state = report(row, model::StepReport::Progress { complete: false })?;
                }
                row.changed = now;
                Ok(Changed::row(index))
            }
            RunSignal::BodyOutcomes(outcomes) => {
                let mut changed = None;
                for (index, row) in run.rows.iter_mut().enumerate() {
                    let Some(map) = &mut row.map else { continue };
                    let mine = outcomes.iter().filter(|o| {
                        o.enclosing.is_empty()
                            && o.foreach_token_id.as_ref().map(|t| t.as_str()) == Some(row.token.as_str())
                    });
                    let (done, failed) = mine.fold((0, 0), |(d, f), o| if o.success { (d + 1, f) } else { (d, f + 1) });
                    if (done, failed) != (map.done, map.failed) {
                        map.done = done;
                        map.failed = failed;
                        row.changed = now;
                        changed = Some(index);
                    }
                }
                Ok(Changed { row: changed, log: None, note: None })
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
                let speaker = index.or_else(|| {
                    let token = record.step_token_id.as_ref()?;
                    run.rows.iter().position(|row| row.body.iter().any(|step| step == token.as_str()))
                });
                let line = LogLine {
                    step: speaker.map(|i| run.rows[i].name.clone()),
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
                Ok(Changed { row: index, log: Some(log), note: None })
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
                Ok(run.hear(line).map_or(Changed::NOTHING, |log| Changed { row: None, log: Some(log), note: None }))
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
                    RunNote::Stalled { step_token_id, seconds, .. } => {
                        let token = step_token_id.as_str().to_string();
                        let step = run
                            .rows
                            .iter()
                            .find(|row| row.token == token)
                            .map(|row| row.name.clone())
                            .unwrap_or_else(|| "machine".to_string());
                        NoteLine::Stalled { step, token, seconds: *seconds }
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
                Ok(Changed { row: None, log: None, note: Some(run.notes.len() - 1) })
            }
        }
    }

    /// The step a run failed at, by its token: shown failed.
    pub fn failed_at(&mut self, key: RunKey, token: &str) -> Result<(), WatchError> {
        let Some(run) = self.runs.get_mut(&key) else {
            return Err(WatchError::UnknownRun { run: key.run, strand: key.strand });
        };
        let Ok(index) = run.row(token) else {
            // A step inside a map's body: its map failed.
            return Ok(());
        };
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
            if let Some(map) = &mut row.map {
                if completed {
                    map.total = Some(map.started);
                }
            }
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

    /// Which of the machine's steps the row at `index` is, counted from 1 in
    /// the order the rows are shown, of how many: `2/3`, and `2-3/3` for a map
    /// of two. The count is the closing line's.
    pub fn number(&self, index: usize) -> String {
        let first = self.rows[..index].iter().map(|row| row.steps).sum::<usize>() + 1;
        match self.rows[index].steps {
            0 | 1 => format!("{first}/{}", self.steps),
            several => format!("{first}-{}/{}", first + several - 1, self.steps),
        }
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

/// The model's decision about one report for a row.
fn report(row: &Row, report: model::StepReport) -> Result<StepState, WatchError> {
    model::on(row.state.clone(), report.clone()).ok_or_else(|| WatchError::Refused {
        name: row.name.clone(),
        state: row.state.clone(),
        report,
    })
}

/// How many steps a map's `body` runs: its own, and those of the maps opened
/// inside it, whose bodies list theirs.
fn steps_in(plan: &MachinePlan, body: &[String]) -> usize {
    body.iter()
        .filter_map(|id| plan.nodes.get(id))
        .map(|node| match &node.node_type {
            ExecutionNodeType::Cap { .. } => 1,
            ExecutionNodeType::ForEach { body, .. } => steps_in(plan, body),
            _ => 0,
        })
        .sum()
}

/// The rows of a plan: its steps outside every map, and its maps outside every
/// other map, in the order they run.
fn rows_of(
    plan: &MachinePlan,
    node_names: &HashMap<String, String>,
    registry: &FabricRegistry,
    now: Instant,
) -> CliResult<Vec<Row>> {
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
    let mut rows = Vec::new();
    for id in order {
        if in_a_body.contains(id) {
            continue;
        }
        let node = &plan.nodes[id];
        match &node.node_type {
            ExecutionNodeType::Cap { token_id, .. } => rows.push(Row {
                token: token_id.as_str().to_string(),
                name: names[id].clone(),
                map: None,
                state: StepState::Waiting,
                progress: 0.0,
                last: None,
                changed: now,
                body: Vec::new(),
                steps: 1,
                reads: reads(id),
            }),
            ExecutionNodeType::ForEach { token_id, sources, body } => {
                let body_ids: std::collections::HashSet<&str> = body.iter().map(String::as_str).collect();
                let steps: Vec<String> = plan
                    .topological_order()
                    .map(|nodes| nodes.iter().map(|n| n.id.clone()).collect::<Vec<_>>())
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|n| body_ids.contains(n.as_str()))
                    .filter_map(|n| names.get(n.as_str()).cloned())
                    .collect();
                let of = sources
                    .iter()
                    .map(|source| node_names.get(&source.node).cloned().unwrap_or_else(|| source.node.clone()))
                    .collect::<Vec<_>>()
                    .join(", ");
                rows.push(Row {
                    token: token_id.as_str().to_string(),
                    name: steps.join(" → "),
                    map: Some(MapItems {
                        of,
                        ..MapItems::default()
                    }),
                    state: StepState::Waiting,
                    progress: 0.0,
                    last: None,
                    changed: now,
                    body: body
                        .iter()
                        .filter_map(|id| match &plan.nodes.get(id)?.node_type {
                            ExecutionNodeType::Cap { token_id, .. } => Some(token_id.as_str().to_string()),
                            _ => None,
                        })
                        .collect(),
                    steps: steps_in(plan, body),
                    reads: reads(id),
                });
            }
            _ => {}
        }
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    // TEST24886: a map is as many steps as it runs for an item: its body's,
    // and those of a map opened inside it.
    #[test]
    fn test24886_a_map_counts_the_steps_of_the_maps_inside_it() {
        use capdag::planner::MachineNode;
        let mut plan = MachinePlan::new("m");
        plan.add_node(MachineNode::cap("first", "cap:first"));
        plan.add_node(MachineNode::cap("second", "cap:second"));
        plan.add_node(MachineNode::cap("inner", "cap:inner"));
        plan.add_node(MachineNode::for_each("inside", Vec::new(), vec!["inner".into()]));
        let outer = ["first".to_string(), "inside".to_string(), "second".to_string()];
        assert_eq!(steps_in(&plan, &outer), 3);
        assert_eq!(steps_in(&plan, &["inner".to_string()]), 1);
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
                Changed { row: None, log: Some(0), note: None },
                Changed::NOTHING,
                Changed::NOTHING,
                Changed { row: None, log: Some(1), note: None },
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
        assert_eq!(watch.apply(&log("warn", "the page is blank")).unwrap(), Changed { row: None, log: Some(0), note: None });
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
        assert_eq!(watch.apply(&ended).unwrap(), Changed { row: None, log: Some(0), note: None });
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
            signal: RunSignal::Note(RunNote::Stalled { step_token_id: token, cap_urn: None, body_index: None, seconds: 30 }),
        };
        assert_eq!(watch.apply(&gap).unwrap(), Changed { row: None, log: None, note: Some(0) });
        assert_eq!(watch.apply(&stall).unwrap(), Changed { row: None, log: None, note: Some(1) });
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
            serde_json::json!({"type": "stalled", "run": 0, "strand": 1, "step": "machine", "token": "step_map", "seconds": 30})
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
        assert_eq!(watch.apply(&narrowed("disbind-pdf", 0)).unwrap(), Changed { row: None, log: None, note: Some(0) });
        assert_eq!(watch.apply(&narrowed("disbind-epub", 1)).unwrap(), Changed { row: None, log: None, note: Some(1) });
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
