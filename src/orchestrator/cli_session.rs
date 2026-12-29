//! Running planned machine runs from the command line.
//!
//! What the CLI does with a machine once it is planned is the same whether it
//! prints the run as text or draws it in a terminal: each run's strands are
//! started side by side on their own scopes of one [`CliRuntime`]
//! ([`spawn_strand`]), and once a strand returns, what it produced is written
//! by the pipe discipline and what did not simply complete is said
//! ([`finish_strand`]). The two front ends differ only in how they show the
//! run meanwhile and where they say what they say.

use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

use crate::orchestrator::cli_output::{emit_terminals_by_output, EmitOptions, EmitRefusal, FileEndings, OutputNaming, UnsavedContent, WrittenPaths};
use crate::orchestrator::cli_runtime::{CliRuntime, TransientSink};
use crate::orchestrator::execute_plan::{
    execute_plan, EngineRuntime, ForEachBodyCoordinate, PipelineResult, PlanInput, RunVerdict, StepFailure,
    StepOutcome, StepReport,
};
use crate::orchestrator::machine_plan::StrandPlan;
use crate::orchestrator::observe::{RunKey, RunObserver};
use crate::orchestrator::run_arguments::RunArgumentLedger;
use crate::planner::ExecutionNodeType;
use crate::orchestrator::run_control::RunControl;
use crate::{AttributionClass, ExecutionError};

/// One strand of one run, planned: its plan, what each input slot is given
/// and whether it is a sequence, and the values of the arguments the machine
/// leaves unbound.
#[derive(Debug, Clone)]
pub struct PlannedStrand {
    pub strand: StrandPlan,
    pub inputs: HashMap<String, PlanInput>,
    pub is_sequence: HashMap<String, bool>,
    pub cap_arguments: HashMap<String, Vec<(String, Vec<u8>)>>,
}

/// One strand of one run, returned: its plan and how it ended.
pub type StrandRun = (StrandPlan, Result<PipelineResult, ExecutionError>);

/// A started strand: the ledger its argument values are read from and
/// changed through, and the task running it.
pub struct StrandHandle {
    pub key: RunKey,
    pub ledger: Arc<RunArgumentLedger>,
    pub task: tokio::task::JoinHandle<StrandRun>,
}

/// Start one strand of one run on its own scope of `runtime`, every signal it
/// gives reported to `observer` under `key`, stopped and aborted through
/// `control` (15.2 §Runs stop). A run whose observer was lost while it spoke
/// failed: what it said is not known.
pub fn spawn_strand(
    runtime: &Arc<CliRuntime>,
    observer: &RunObserver,
    key: RunKey,
    planned: PlannedStrand,
    on_transient: Option<TransientSink>,
    control: Arc<RunControl>,
) -> Result<StrandHandle, (StrandPlan, ExecutionError)> {
    let ledger = match RunArgumentLedger::new(&planned.strand.plan, planned.cap_arguments) {
        Ok(ledger) => Arc::new(ledger),
        Err(e) => {
            return Err((
                planned.strand,
                ExecutionError::HostError(format!("argument values refused: {e}")),
            ))
        }
    };
    let scope: Arc<dyn EngineRuntime> = Arc::new(runtime.scope(key, on_transient));
    let observer = observer.clone();
    let run_ledger = ledger.clone();
    let strand = planned.strand;
    let inputs = planned.inputs;
    let is_sequence = planned.is_sequence;
    let task = tokio::spawn(async move {
        let result = execute_plan(
            &strand.plan,
            scope,
            inputs,
            is_sequence,
            run_ledger,
            observer.callbacks(key),
            control,
        )
        .await;
        if observer.lost() {
            return (
                strand,
                Err(ExecutionError::HostError(format!(
                    "what run {} strand {} said was lost: its observer went away while it ran",
                    key.run, key.strand
                ))),
            );
        }
        (strand, result)
    });
    Ok(StrandHandle { key, ledger, task })
}

/// Where a strand's outputs are written.
#[derive(Debug, Clone)]
pub struct EmitTarget {
    /// The directory `--output` gives, as given, or `None` for the working
    /// directory.
    pub output_dir: Option<PathBuf>,
    /// The file in it `--output` names, when it names one: what the run's one
    /// result is written as ([`EmitOptions::file`]).
    pub file: Option<String>,
    /// Whether a result of one single value may go raw to stdout: no
    /// `--output` was given, and the run has one strand.
    pub to_stdout: bool,
    pub force: bool,
    /// Whether stdout is read on a terminal, where the stdout fast path
    /// takes only text: a single result that is not text is written as a file.
    pub stdout_is_terminal: bool,
    /// What the run gave each input slot of the strand: positions among
    /// `sources`, in the order given.
    pub slots: Vec<(String, Vec<usize>)>,
    /// What each source of the run is named, by position: what the produced
    /// files are named after ([`OutputNaming::sources`]).
    pub sources: Vec<String>,
    /// What each source of the run is, as the caller gave it, by position.
    pub given: Vec<String>,
    /// What a result that reads no input is named: the machine's name.
    pub machine_name: String,
    /// The endings files have ([`OutputNaming::endings`]).
    pub endings: FileEndings,
    /// Whether the strand is all the invocation runs ([`OutputNaming::alone`]).
    pub alone: bool,
    /// What the invocation has written so far, shared by all its strands.
    pub written: WrittenPaths,
}

/// What became of one output of a finished strand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EmittedOutput {
    /// Written as these files, under their final names.
    Files(Vec<PathBuf>),
    /// Streamed raw to stdout: the run's one scalar result.
    Stdout,
    /// The branch that would have produced it did not fire.
    NotProduced,
}

/// Something a finished strand did other than simply complete, as data: the
/// command line says it in its own words, naming steps by their caps' aliases.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StrandNote {
    /// An output was not produced: the branch that makes it did not fire.
    NotProduced { output: String, media_urn: String },
    /// A step did not run: a required input of it was absent. `item` is the
    /// map item it was in; `absent` names what was absent, as the machine
    /// names it.
    Skipped { cap_urn: String, item: Option<usize>, absent: Vec<String> },
    /// A step failed and was run again, and the attempt after it completed.
    Retried { cap_urn: String, item: Option<usize>, attempt: usize, failure: StepFailure },
    /// A step failed for good and its policy tolerated that.
    Tolerated { cap_urn: String, item: Option<usize>, failure: StepFailure, earlier_attempts: usize },
    /// An item of a map failed and was dropped: the map collected the rest,
    /// and the run went on. `cap_urn` is the step that failed; `message` what
    /// it said.
    Dropped { cap_urn: String, item: usize, message: String },
    /// The run was stopped before a step outside every map could finish.
    Stopped { cap_urn: String },
}

/// A finished strand, reported: the failure that ended it, whether a step's
/// policy tolerated a failure, what did not simply complete, and what became
/// of each output.
#[derive(Debug)]
pub struct StrandReport {
    pub failure: Option<StrandFailure>,
    pub tolerated: bool,
    pub notes: Vec<StrandNote>,
    /// By plan `Output` node id. Empty when the strand failed.
    pub outputs: BTreeMap<String, EmittedOutput>,
}

/// Why a strand did not complete.
#[derive(Debug)]
pub enum StrandFailure {
    /// The run failed, or was aborted: the error it ended with.
    Run(ExecutionError),
    /// What the run produced could not be written: why, what was written
    /// before, and every item that was not, handed back.
    Emit(EmitRefusal),
}

/// Write what a finished strand produced, by the pipe discipline, to `stdout`
/// and the output directory, and report what did not simply complete: the
/// failure that ended it, outputs that were not produced, steps skipped,
/// attempted again or tolerated. Whatever the run persisted and did not turn
/// into an output — everything, when it failed — is removed: nothing of a run
/// is left behind but its outputs, and what could not be written where it
/// was asked to be, which the report hands back ([`EmitRefusal::unsaved`])
/// for the caller to give on and remove.
pub fn finish_strand(
    strand: &StrandPlan,
    result: Result<PipelineResult, ExecutionError>,
    target: &EmitTarget,
    stdout: &mut dyn Write,
    runtime: &CliRuntime,
) -> StrandReport {
    let report = emit_strand(strand, result, target, stdout);
    if let Some(StrandFailure::Emit(refusal)) = &report.failure {
        let handed_back = refusal.unsaved.iter().filter_map(|item| match &item.content {
            UnsavedContent::Part(path) => Some(path.as_path()),
            UnsavedContent::Bytes(_) => None,
        });
        runtime.keep_parts(handed_back);
    }
    runtime.discard_parts(&strand.plan);
    report
}

/// Write what a finished strand produced, by the pipe discipline, to `stdout`
/// and the output directory, and report what did not simply complete: what
/// [`finish_strand`] does for a strand no runtime persisted any part of.
pub fn emit_strand(
    strand: &StrandPlan,
    result: Result<PipelineResult, ExecutionError>,
    target: &EmitTarget,
    stdout: &mut dyn Write,
) -> StrandReport {
    let failed = |failure: StrandFailure, notes: Vec<StrandNote>, outputs| StrandReport {
        failure: Some(failure),
        tolerated: false,
        notes,
        outputs,
    };
    let result = match result {
        Ok(result) => result,
        Err(e) => return failed(StrandFailure::Run(e), Vec::new(), BTreeMap::new()),
    };
    let options = EmitOptions {
        output_dir: target.output_dir.clone(),
        file: target.file.clone(),
        to_stdout: target.to_stdout,
        force: target.force,
        stdout_is_terminal: target.stdout_is_terminal,
        naming: OutputNaming {
            plan: strand.plan.clone(),
            slots: target.slots.clone(),
            sources: target.sources.clone(),
            given: target.given.clone(),
            machine_name: target.machine_name.clone(),
            endings: target.endings.clone(),
            alone: target.alone,
        },
        output_names: strand.output_names(),
        written: target.written.clone(),
    };
    let written = match emit_terminals_by_output(&result, &options, stdout) {
        Ok(written) => written,
        Err(refusal) => {
            // What was written is an output all the same.
            let mut outputs: BTreeMap<String, EmittedOutput> = BTreeMap::new();
            for (node, path) in &refusal.written {
                if let EmittedOutput::Files(files) = outputs.entry(node.clone()).or_insert_with(|| EmittedOutput::Files(Vec::new())) {
                    files.push(path.clone());
                }
            }
            return failed(StrandFailure::Emit(refusal), Vec::new(), outputs);
        }
    };
    let mut notes: Vec<StrandNote> = Vec::new();
    let mut outputs: BTreeMap<String, EmittedOutput> = BTreeMap::new();
    for (node, path) in written {
        match outputs.entry(node).or_insert_with(|| EmittedOutput::Files(Vec::new())) {
            EmittedOutput::Files(files) => files.push(path),
            _ => unreachable!("only files are recorded from what was written"),
        }
    }
    let output_names = strand.output_names();
    for terminal in &result.terminals {
        match terminal.produced() {
            Some(_) => {
                // Produced and not written as a file: the stdout fast path.
                outputs
                    .entry(terminal.output_node_id().to_string())
                    .or_insert(EmittedOutput::Stdout);
            }
            None => {
                // Every output of a plan is one the notation named.
                let Some(name) = output_names.get(terminal.output_node_id()) else {
                    return failed(
                        StrandFailure::Emit(EmitRefusal {
                            reason: format!(
                                "the run reports output '{}', which its plan does not name",
                                terminal.output_node_id()
                            ),
                            written: Vec::new(),
                            unsaved: Vec::new(),
                        }),
                        notes,
                        outputs,
                    );
                };
                notes.push(StrandNote::NotProduced {
                    output: name.clone(),
                    media_urn: terminal.media_urn().to_string(),
                });
                outputs.insert(terminal.output_node_id().to_string(), EmittedOutput::NotProduced);
            }
        }
    }
    // A value is named as the machine named it. An item of a map is named
    // by the sequence it is an item of.
    let name_of = |node: &String| -> String {
        if let Some(name) = strand.node_names.get(node) {
            return format!("'{name}'");
        }
        match strand.plan.nodes.get(node).map(|n| &n.node_type) {
            Some(ExecutionNodeType::Item { source, .. }) => match strand.node_names.get(source) {
                Some(name) => format!("an item of '{name}'"),
                None => format!("an item of {source}"),
            },
            _ => node.clone(),
        }
    };
    // What a stop kept from finishing did not fail, and is not said as if it
    // had: an item of a map is counted among those not done, and a step
    // outside every map is said to have been stopped.
    let by_a_stop = |report: &StepReport| match &report.outcome {
        StepOutcome::Skipped { absent } => absent.is_empty(),
        StepOutcome::FailedTolerated { failure, .. } => failure.class == AttributionClass::User,
        StepOutcome::Completed { .. } => false,
    };
    let cut: Vec<&ForEachBodyCoordinate> =
        result.steps.iter().filter(|report| by_a_stop(report)).filter_map(|report| report.body.as_ref()).collect();
    for report in &result.steps {
        let item = report.body.as_ref().map(|body| body.body_index);
        // A later step of an item the stop cut short is skipped for it.
        if report.body.as_ref().is_some_and(|body| cut.contains(&body)) {
            continue;
        }
        if by_a_stop(report) {
            notes.push(StrandNote::Stopped { cap_urn: report.cap_urn.clone() });
            continue;
        }
        match &report.outcome {
            StepOutcome::Skipped { absent } => notes.push(StrandNote::Skipped {
                cap_urn: report.cap_urn.clone(),
                item,
                absent: absent.iter().map(name_of).collect(),
            }),
            StepOutcome::Completed { failed_attempts } => {
                for (attempt, failure) in failed_attempts.iter().enumerate() {
                    notes.push(StrandNote::Retried {
                        cap_urn: report.cap_urn.clone(),
                        item,
                        attempt: attempt + 1,
                        failure: failure.clone(),
                    });
                }
            }
            StepOutcome::FailedTolerated {
                failure,
                failed_attempts,
            } => notes.push(StrandNote::Tolerated {
                cap_urn: report.cap_urn.clone(),
                item,
                failure: failure.clone(),
                earlier_attempts: failed_attempts.len(),
            }),
        }
    }
    // An item of a map that failed and was dropped is said by its run of the
    // map, unless its step's own policy tolerated the failure, which is said
    // above.
    for body in result.body_outcomes.iter().filter(|body| !body.success && body.foreach_token_id.is_some()) {
        let said = notes.iter().any(|note| matches!(note, StrandNote::Tolerated { item: Some(item), .. } if *item == body.body_index));
        let stopped = cut.iter().any(|at| {
            at.body_index == body.body_index
                && Some(&at.foreach_token_id) == body.foreach_token_id.as_ref()
                && at.enclosing == body.enclosing
        });
        // A run of a map around one the stop cut short was cut short with it.
        let around = cut.iter().any(|at| {
            at.enclosing.iter().any(|run| {
                Some(&run.foreach_token_id) == body.foreach_token_id.as_ref() && run.body_index == body.body_index
            })
        });
        if said || stopped || around {
            continue;
        }
        let cap_urn = body
            .failed_token_id
            .as_ref()
            .and_then(|token| {
                strand.plan.nodes.values().find_map(|node| match &node.node_type {
                    ExecutionNodeType::Cap { token_id, cap_urn, .. } if token_id == token => Some(cap_urn.clone()),
                    _ => None,
                })
            })
            .or_else(|| body.cap_urns.last().cloned())
            .unwrap_or_default();
        notes.push(StrandNote::Dropped { cap_urn, item: body.body_index, message: body.error.clone().unwrap_or_default() });
    }
    StrandReport {
        failure: None,
        tolerated: result.verdict == RunVerdict::CompletedWithToleratedFailures,
        notes,
        outputs,
    }
}
