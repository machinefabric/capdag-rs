//! Orchestrator: running a machine.
//!
//! Machine notation resolves to a [`MachinePlan`](crate::planner::MachinePlan)
//! ([`build_plans_from_notation`]); [`execute_plan`] runs a plan on an
//! [`EngineRuntime`] — the capdag CLI's is [`CliRuntime`] — deciding what runs
//! when, what maps, and what is skipped, and handing each pipelined chain of
//! steps to the segment executor as a [`ResolvedGraph`].
//!
//! # Example
//!
//! ```ignore
//! use capdag::orchestrator::{build_plans_from_notation, execute_plan};
//!
//! let notation = r#"
//!     [extract cap:in="media:document;ext=pdf";extract;out="media:enc=utf8;ext=txt;text=prose"]
//!     [doc -> extract -> text]
//! "#;
//! let plans = build_plans_from_notation(notation, registry.clone()).await?;
//! ```

pub mod cbor_util;
pub mod cli_cap;
pub mod lineage;
pub mod cli_output;
pub mod cli_runtime;
pub mod cli_session;
pub mod cli_writer;
pub mod execute_plan;
pub mod executor;
pub mod host_feed;
pub mod installed;
pub mod live_output;
pub mod machine_plan;
mod model_downloads;
pub mod observe;
pub mod plan_converter;
pub mod plan_view;
pub mod run_arguments;
pub mod run_control;
pub mod run_flow;
pub mod stream_io;
pub mod transient;
pub mod types;

// Re-export key types
pub use types::{
    ParseOrchestrationError, ResolvedGraph, ResolvedStep, StepInput, StepOutput, StepSource,
};

pub use live_output::{bind_live_outputs, LiveOutputBinding};

pub use observe::{RunEvent, RunKey, RunObserver, RunSignal};

pub use machine_plan::{
    build_plans_from_notation, build_plans_from_notation_from, MachineAnchor, PlannedResult, ResolvedNotation,
    PlanMismatch, RunInputs, StrandPlan,
};

pub use execute_plan::{
    execute_plan, BodyOutcomeFn, EngineRuntime, ForEachBodyCoordinate, ForEachItemSnapshot,
    BodyStepEnd, ForEachItemsFn, MapFailurePolicy, MapReport, MapReportFn, MapReports, OutputItem, PipelineResult, PlanInput, ProducedTerminal,
    RunCallbacks, RunVerdict, SegmentOutput, StepFailure, StepOutcome, StepReport, StepReportFn,
    PlanTerminal, WriterResult,
};

pub use cli_cap::{
    one_step_machine, render_cap_interface, synthesize_single_cap_notation, InterfaceNames,
    SINGLE_CAP_INPUT_NODE, SINGLE_CAP_OUTPUT_NODE, SINGLE_CAP_STEP_NAME,
};
pub use cli_output::{
    emit_terminals, emit_terminals_by_output, extension_for_media, is_text_media, EmitOptions, EmitRefusal, FileEndings, OutputNaming,
    UnsavedContent,
    UnsavedItem, WrittenPaths,
};
pub use cli_runtime::{CliRunScope, CliRuntime, RegistryReach, TransientSink, CLI_PEER_HOLD, CLI_UNSCOPED_FLOW};
pub use cli_session::{
    finish_strand, spawn_strand, EmitTarget, EmittedOutput, PlannedStrand, StrandFailure,
    StrandHandle, StrandNote, StrandReport, StrandRun,
};
pub use cli_writer::{CliDiskWriter, PART_FILE_PREFIX};
pub use run_control::{
    exit_status, join_outcomes, stop_runs, RunAct, RunAsk, RunControl, RunOutcome, RunPhase,
    ABORT_GRACE,
};
pub use transient::{
    read_sidecar, read_transient_item, TransientArtifact, TransientSidecar, TRANSIENT_DATA_FILE,
    TRANSIENT_SIDECAR, TRANSIENT_STAGING_SUFFIX,
};

pub use plan_converter::{plan_to_resolved_graph, steps_to_resolved_graph};
pub use plan_view::{
    plan_media, PlanView, PlanViewConstant, PlanViewEdge, PlanViewEdgeKind, PlanViewError,
    PlanViewKind, PlanViewMedia, PlanViewNode, PlanViewStep,
};

pub use run_arguments::{
    AppliedArgumentUpdate, ArgumentUpdate, ArgumentUpdateDisposition, ArgumentUpdateOutcome,
    RunArgumentError, RunArgumentLedger,
};

pub use run_flow::{
    join_flow_states, FlowRecorder, FlowScopeGuard, RunFlowRegistry, RunFlowState, RunStreamFlow,
    StepFlowTotals,
};

pub use cbor_util::{
    assemble_cbor_array, assemble_cbor_sequence, split_cbor_array, split_cbor_sequence,
    wrap_raw_items_as_cbor_sequence, CborUtilError,
};

pub use executor::{
    adapter_groups_as_registered, bundled_cartridge_adapter_groups, bundled_providers_of,
    map_progress, run_dag_on_context, BundledProvider, CapProgressFn, CartridgeAdapterGroups,
    RefusedAdapterGroup,
    CapStepProgressFn, CartridgeManager, CartridgeRef, CollateralCause, DagOutput, ExecutionContext,
    ExecutionError, HostableCartridge, InstalledCartridge, PeerSource, ProgressMapper, ProgressRangeError, RunCancel,
};

pub use stream_io::{
    collect_response, collect_terminal_output, decode_terminal_output, send_one_stream,
    unwrap_cbor_value, ActivityTimer, CollectedOutput, CreditGrantFn, CreditPlumbing,
    FlowObserver, IncrementalWriter, OutputSink, PipelineLogFn,
    PipelineLogRecord, PipelineProgressTracker, RunNote, RunNoteFn, SegmentWriterFactory,
    StreamIoError, TerminalItem, TerminalMeta, TerminalOutput, PIPELINE_STALL_TIMEOUT_SECS,
};
