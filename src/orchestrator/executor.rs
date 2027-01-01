//! DAG Execution Engine
//!
//! Executes a resolved DOT DAG by:
//! 1. Discovering and downloading cartridges that provide the required caps
//! 2. Connecting all cartridges to a single CartridgeHostRuntime
//! 3. Routing cap requests through a RelaySwitch
//! 4. Executing edge groups in topological order, streaming frames between caps
//!
//! Fan-in: multiple edges pointing to the same `(to, cap_urn)` are grouped and
//! executed as ONE cap invocation with multiple input streams. The cartridge handler
//! receives all streams and decides how to handle partial availability — it may
//! wait for all, use whatever arrives, or fail.
//!
//! Architecture:
//! ```text
//!   capdag CLI ←→ RelaySwitch ←→ RelaySlave ←→ CartridgeHostRuntime ←→ Cartridge A
//!                                                             ←→ Cartridge B
//!                                                             ←→ Cartridge C
//! ```

use super::stream_io::{PipelineLogFn, PipelineLogRecord, PipelineProgressTracker, RunNote, RunNoteFn, TerminalMeta};
use super::installed::{self, FromDev, FromRegistry, Need, NotUsed};
use super::types::{ResolvedGraph, ResolvedStep, StepSource};
use crate::cartridge_discovery::DiscoveredCartridge;
use crate::{
    CapManifest, CapUrn, CartridgeHostRuntime, CartridgeRepo, FabricRegistry, RegisteredDirSpec,
    Frame, FrameReader, FrameType, FrameWriter, Limits, MessageId, RelayNotifyCapabilitiesPayload,
    RelaySlave, RelaySwitch, DEFAULT_MAX_CHUNK,
};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use thiserror::Error;

/// Detect the current platform in the format used by the registry (e.g., "darwin-arm64").
/// Thin alias over the shared [`crate::host_platform`] — the single source of
/// truth for the host {os}-{arch} string.
fn detect_platform() -> String {
    crate::host_platform()
}

fn platform_binary_name(cartridge_id: &str) -> String {
    if cfg!(target_os = "windows") {
        format!("{cartridge_id}.exe")
    } else {
        cartridge_id.to_string()
    }
}

/// Default cap-level activity timeout in seconds. A cap that sends no frame
/// (chunk, LOG, progress, peer request) for this long is warned about once,
/// and the run keeps waiting: stopping it is a cancel.
const DEFAULT_ACTIVITY_TIMEOUT_SECS: u64 = 120;

/// Cap metadata key for per-cap activity timeout override.
const ACTIVITY_TIMEOUT_METADATA_KEY: &str = "activity_timeout_secs";

/// How long a run waits for a cartridge that is being started to become
/// ready to take a request: a cap to become dispatchable, or a cartridge to
/// inspect a file. Only a start is waited on ([`RelaySwitch::wait_for_cap`]):
/// a cartridge that could not be started, a host that failed, and a cap
/// nothing provides end the wait at once. It is the identity probe's own
/// bound, which holds the host's start bound, and a little more, so the
/// switch's verdict on a start always comes before this runs out.
pub(crate) const CAP_DISPATCH_READY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(
    crate::bifaci::relay_switch::IDENTITY_PROBE_TIMEOUT.as_secs() + 5,
);
use crate::bifaci::local_socket::UnixStream;
use crate::bifaci::relay_switch::MasterRetirement;
use crate::planner::StepToken;
use tokio::io::{BufReader, BufWriter};

/// Callback for reporting per-cap progress.
/// Parameters: (progress 0.0–1.0, cap URN string, human-readable message)
pub type CapProgressFn = Arc<dyn Fn(f32, &str, &str) + Send + Sync>;

/// Side-channel callback reporting a single cap's OWN completion fraction (the
/// mapper's un-mapped child value, before it is folded into the overall progress).
/// Parameters: (step_progress 0.0–1.0, cap URN string, step token_id). The token_id
/// is the stable per-step identity (`StrandStep.token_id`) of the reporting cap —
/// the unambiguous key a consumer uses to attribute this fraction to the exact
/// strand step (a cap URN alone is ambiguous when the same URN repeats). Attached
/// only to the per-cap group mappers so a consumer can persist each section's own
/// progress distinct from the whole-strand `overall` carried by `CapProgressFn`.
pub type CapStepProgressFn = Arc<dyn Fn(f32, &str, &str) + Send + Sync>;

/// Maps child progress [0.0, 1.0] into a parent range [base, base + weight].
///
/// This is the single progress mapping computation used everywhere:
/// - DAG execution: per-group subdivision
/// - ForEach plans: per-item subdivision
/// - Peer calls: caller's progress range delegation
/// - LLM cartridge client: frame-to-callback mapping
///
/// All child progress values are clamped to [0.0, 1.0] before mapping.
/// The mapped result is `base + child_progress.clamp(0.0, 1.0) * weight`.

/// Map child progress [0.0, 1.0] into parent range [base, base + weight].
///
/// This is the canonical progress mapping formula. Every place in the system
/// that subdivides progress must use this function — no ad-hoc derivations.
#[inline]
pub fn map_progress(child_progress: f32, base: f32, weight: f32) -> f32 {
    base + child_progress.clamp(0.0, 1.0) * weight
}

/// Wraps a `CapProgressFn` with a progress range subdivision.
#[derive(Clone)]
pub struct ProgressMapper {
    base: f32,
    weight: f32,
    parent: CapProgressFn,
    /// When set, every `report` also emits the raw (un-mapped) child value — this
    /// cap's OWN completion fraction — so a per-step consumer sees each section's
    /// progress, paired with the reporting cap's stable per-step identity so the
    /// consumer can attribute the fraction unambiguously. Attached only to the
    /// per-cap group mappers; sub-mappers created via `sub_mapper` deliberately do
    /// NOT inherit it (their child is an intra-cap phase fraction, not the cap's own
    /// progress).
    ///
    /// Sink and token live in ONE option because neither is meaningful alone: a sink
    /// with no step to attribute to has nothing to say, and a token with no sink has
    /// nowhere to say it.
    step_sink: Option<(CapStepProgressFn, StepToken)>,
}

impl ProgressMapper {
    /// Create a mapper that maps child [0.0, 1.0] into parent [base, base + weight].
    pub fn new(parent: &CapProgressFn, base: f32, weight: f32) -> Self {
        Self {
            base,
            weight,
            parent: Arc::clone(parent),
            step_sink: None,
        }
    }

    /// Attach a per-step sink that receives this mapper's raw child value (the cap's
    /// own completion fraction) on every `report`, tagged with `token_id` — the
    /// reporting cap step's stable identity.
    pub fn with_step_sink(mut self, sink: &CapStepProgressFn, token_id: &StepToken) -> Self {
        self.step_sink = Some((Arc::clone(sink), token_id.clone()));
        self
    }

    /// Report child progress. The value is clamped to [0.0, 1.0] and mapped.
    pub fn report(&self, child_progress: f32, cap_urn: &str, msg: &str) {
        let clamped = child_progress.clamp(0.0, 1.0);
        // Emit the cap's own fraction BEFORE the overall so a consumer that reads a
        // shared "latest step" cell inside the parent callback sees the fresh value.
        if let Some((sink, token_id)) = &self.step_sink {
            sink(clamped, cap_urn, token_id);
        }
        let overall = map_progress(clamped, self.base, self.weight);
        (self.parent)(overall, cap_urn, msg);
    }

    /// Convert into a `CapProgressFn` for passing to APIs that expect one.
    pub fn as_cap_progress_fn(&self) -> CapProgressFn {
        let mapper = self.clone();
        Arc::new(move |p: f32, cap_urn: &str, msg: &str| {
            mapper.report(p, cap_urn, msg);
        })
    }

    /// Create a sub-mapper over a part of this mapper's range: the part from
    /// `sub_base` of it, `sub_weight` long, each a fraction of this range.
    ///
    /// `sub_base` is clamped to `[0, 1]`, and `sub_weight` to `[0, 1]` and
    /// then to what remains after `sub_base`, so the part always lies within
    /// this mapper's range and never reports into a sibling's share.
    /// Example: of a mapper over [0.2, 0.8] (base=0.2, weight=0.6),
    /// `sub_mapper(0.5, 0.5)` maps to [0.5, 0.8], and `sub_mapper(0.8, 0.5)`
    /// to [0.68, 0.8]. A NaN `sub_base` or `sub_weight` is refused: it names
    /// no part of the range.
    ///
    /// The sub-mapper does NOT inherit `step_sink`: it flattens onto this mapper's
    /// `parent` (the grandparent), and its child is an intra-cap phase fraction, not
    /// the cap's own progress. The live per-step value is sourced from the per-cap
    /// group mappers' direct reports, which the machine streaming path drives; this
    /// intra-cap subdivision is used by non-streaming phases only.
    pub fn sub_mapper(&self, sub_base: f32, sub_weight: f32) -> Result<Self, ProgressRangeError> {
        for (argument, value) in [("sub_base", sub_base), ("sub_weight", sub_weight)] {
            if value.is_nan() {
                return Err(ProgressRangeError { argument, value });
            }
        }
        let sub_base = sub_base.clamp(0.0, 1.0);
        let sub_weight = sub_weight.clamp(0.0, 1.0).min(1.0 - sub_base);
        Ok(Self {
            base: map_progress(sub_base, self.base, self.weight),
            weight: sub_weight * self.weight,
            parent: Arc::clone(&self.parent),
            step_sink: None,
        })
    }
}

/// A part of a progress range that names no part of it: the argument of
/// [`ProgressMapper::sub_mapper`] that is not a number.
#[derive(Debug, Clone, Copy, PartialEq, Error)]
#[error("a progress sub-range's {argument} is {value}, which is not a number")]
pub struct ProgressRangeError {
    pub argument: &'static str,
    pub value: f32,
}


// =============================================================================
// Error Types
// =============================================================================

#[derive(Debug, Error)]
pub enum ExecutionError {
    /// An execution failure attributed to the exact immutable strand step.
    #[error("Step {step_token_id} failed: {source}")]
    StepFailed {
        step_token_id: StepToken,
        #[source]
        source: Box<ExecutionError>,
    },

    #[error("no cartridge provides {cap_urn}")]
    CartridgeNotFound { cap_urn: String },

    /// Several of the registry's cartridges provide a cap and none of them
    /// is installed. Which one to install is the person's to say, and is
    /// never chosen for them. Several installed ones are each attached, and
    /// the router chooses among them for every call.
    #[error("several cartridges provide {cap_urn} ({}), and none of them is installed: install the one to use", providers.join(", "))]
    CartridgeNotChosen { cap_urn: String, providers: Vec<String> },

    #[error("Cartridge download failed: {0}")]
    CartridgeDownloadFailed(String),

    /// The installed cartridge a cap needs is one this host does not attach,
    /// by the rule every host decides by
    /// ([`crate::cartridge_discovery::admission`]): it is never run, and never
    /// quietly installed over.
    #[error("the installed cartridge {cartridge_id} at {} is not used: {reason}", version_dir.display())]
    CartridgeRefused {
        cartridge_id: String,
        version_dir: PathBuf,
        reason: String,
    },

    /// The cartridge a needed capability would be taken from, or may be provided
    /// by, is installed and is not used: the run stops before anything runs, and
    /// takes no other in its place.
    #[error("{0}")]
    CartridgeNotUsed(Box<super::installed::NotUsed>),

    /// An installed cartridge was built for another fabric manifest than this
    /// host reads, and its registry has no build for this one: there is nothing
    /// to bring it up to date with, and what is installed stays as it is.
    #[error("{reason}")]
    CartridgeNotUpdated { reason: String, hint: String },

    /// A cartridge of the registry cannot be run with no network — the
    /// command is offline, or the registry cannot be reached — on what this
    /// machine last verified: it is not installed, or no manifest of the
    /// registry is kept, or the kept manifest does not list the installed
    /// version. `reason` says which, naming the cartridge; `hint` is the
    /// command that brings it once connected.
    #[error("{reason}")]
    CartridgeOffline { reason: String, hint: String },

    /// The cartridge registry this host depends on gave an answer it could
    /// not verify, or none it could read: an HTTP error, a manifest that is
    /// malformed or unsigned, a charter or signature refused. `state` says
    /// which, and decides what is said of it and what a person does next
    /// ([`RegistryVerdictState::cause`](crate::bifaci::registry_verdict::RegistryVerdictState::cause),
    /// [`RegistryRemedy::hint`](crate::bifaci::registry_verdict::RegistryRemedy::hint));
    /// `detail` is what was wrong with the answer, for machines and logs. A
    /// registry that gave no answer is not this: the host goes on without
    /// the network.
    #[error("{}", state.cause(registry_url, detail))]
    RegistryNotVerified {
        registry_url: String,
        state: crate::bifaci::registry_verdict::RegistryVerdictState,
        detail: String,
    },

    /// A cap invocation failed. `code`/`class` carry the failure identity
    /// DECLARED at the emit source (docs/failure-taxonomy.md) — read from the
    /// ERR frame, never re-derived from message text. Engine-detected
    /// failures carry `None` + `Internal`. `arg_urn` is the emit source's
    /// argument attribution (the media URN of the ONE argument the failure
    /// is about), threaded from the ERR frame; `None` when the source did
    /// not attribute — never inferred here. `hint` is what a person does
    /// next, threaded from the ERR frame's `hint` when the source gave one.
    #[error("Cartridge execution failed for cap {cap_urn}: {details}")]
    CartridgeExecutionFailed {
        cap_urn: String,
        code: Option<String>,
        class: crate::failure::AttributionClass,
        details: String,
        arg_urn: Option<String>,
        hint: Option<String>,
    },

    /// A cap emitted an output STREAM_START whose media URN violates its
    /// declared effect contract (`CapUrn::is_conformant_runtime_output`).
    /// The plan's downstream type refinement was built on that promise, so
    /// the violation fails hard at receipt — before the stream is forwarded
    /// or collected — attributed Internal: the cartridge broke its own
    /// declared contract, not a user input problem.
    #[error(
        "Cap '{cap_urn}' violated its effect contract: effect={effect}, runtime input '{runtime_input}', expected output '{expected}', emitted '{actual}'"
    )]
    EffectContractViolation {
        cap_urn: String,
        effect: String,
        runtime_input: String,
        expected: String,
        actual: String,
    },

    /// A cap emitted an output STREAM_START whose shape violates its declared
    /// stream contract (15.2 §Streaming Contracts): an UNBOUNDED stream from
    /// an output declared `streaming: false`, or a cardinality mode other
    /// than the declared `is_sequence`. The executor's hop rule and every
    /// whole-value consumer downstream were built on that declaration, so
    /// the violation fails hard at receipt — attributed Internal: the
    /// cartridge broke its own declaration, not a user input problem.
    #[error(
        "Cap '{cap_urn}' violated its stream contract: declared is_sequence={declared_is_sequence} streaming={declared_streaming}, emitted is_sequence={emitted_is_sequence} unbounded={emitted_unbounded}"
    )]
    StreamContractViolation {
        cap_urn: String,
        declared_is_sequence: bool,
        declared_streaming: bool,
        emitted_is_sequence: bool,
        emitted_unbounded: bool,
    },

    /// A cap's response broke what its definition declares of its outputs
    /// (13.2 §Outputs): a stream for a main output the cap does not have, a
    /// stream naming an undeclared output or the main one, a second stream
    /// for one output, an output carrying a type it does not
    /// declare, or a request that ended without a stream for a required
    /// output. Fails hard at receipt — attributed Internal: the cartridge
    /// broke its own declaration, not a user input problem.
    #[error("Cap '{cap_urn}' violated its output contract: {detail}")]
    OutputContractViolation { cap_urn: String, detail: String },

    #[error("Node {node} has no incoming data")]
    NoIncomingData { node: String },

    /// A step names an abstract cap, and what it is sent is taken by no
    /// concrete cap that specializes it, or by several: a call to an abstract
    /// cap runs the one specialization for what it is sent, and nothing is
    /// asked. Attributed Input: the value is one the abstract cap's
    /// specializations do not tell apart.
    #[error("{detail}")]
    AbstractCapNotNarrowed { cap_urn: String, input: String, detail: String },

    #[error("IO error: {0}")]
    IoError(#[from] std::io::Error),

    #[error("Host error: {0}")]
    HostError(String),

    /// A live input the host opens could not be opened, or failed while it
    /// was read. `code` and `class` are what the capture declared: a device
    /// that is not there, not allowed, held by another app or taken away is
    /// the input's, and only a person can put it right; a failure the capture
    /// did not classify is the host's own.
    #[error("{details}")]
    LiveInputFailed {
        code: Option<String>,
        class: crate::failure::AttributionClass,
        details: String,
    },

    /// The cartridge that would serve this step is not available — it left its
    /// host's inventory and did not return within the admission grace window.
    /// Its own class because the deployment changed under a valid request; the
    /// engine did nothing wrong, so this is not `HostError`/`internal`.
    #[error("Cartridge unavailable for cap '{cap_urn}': {details}")]
    CartridgeUnavailable { cap_urn: String, details: String },

    #[error("Registry error: {0}")]
    FabricRegistryError(String),

    /// A cap declares a metadata value the executor reads and cannot use:
    /// `activity_timeout_secs` that is not a whole number of seconds greater
    /// than 0. Absent is the documented default; a malformed value is the
    /// cap's own declaration broken, so it fails rather than being replaced
    /// by the default. Attributed Internal, as every broken declaration is.
    #[error("cap '{cap_urn}' declares {key} = '{value}': a whole number of seconds greater than 0 is required")]
    CapMetadataInvalid {
        cap_urn: String,
        key: String,
        value: String,
    },

    /// The sequences a map zips are of different lengths (15.2 §Maps): run
    /// `i` of the map is given item `i` of each, so there is no run to give
    /// the items one has and another lacks. Each source is named with how
    /// many items it gave. The run's data is what is wrong: `input`.
    #[error("{}", zip_length_mismatch_message(foreach_token_id, sources))]
    ZipLengthMismatch {
        foreach_token_id: StepToken,
        /// `(source node, items it gave)`, in the map's source order.
        sources: Vec<(String, usize)>,
    },

    /// A person stopped the run while `what` was still being downloaded: the
    /// download was dropped, and what needed it did not run.
    #[error("stopped while {what} was being downloaded")]
    NotFetched { what: String },

    /// This step did not fail: it was stopped because another did. Carries
    /// the class of the failure it is the collateral of, and what failed.
    #[error("stopped as collateral: {detail}")]
    Collateral {
        class: crate::failure::AttributionClass,
        detail: String,
    },
}

fn zip_length_mismatch_message(foreach_token_id: &StepToken, sources: &[(String, usize)]) -> String {
    let lengths: Vec<String> = sources
        .iter()
        .map(|(node, items)| format!("'{node}' gave {items}"))
        .collect();
    format!(
        "map {foreach_token_id} zips sequences of different lengths: {}",
        lengths.join(", ")
    )
}

impl ExecutionError {
    /// The failure class this error DECLARES (docs/failure-taxonomy.md).
    /// `CartridgeExecutionFailed` and `LiveInputFailed` carry the class the
    /// emit source declared;
    /// every other variant declares its class here, at its definition:
    /// missing/undownloadable cartridges and registry failures are deployment
    /// problems (Environment); everything else is ours (Internal).
    pub fn attribution_class(&self) -> crate::failure::AttributionClass {
        use crate::failure::AttributionClass;
        match self {
            ExecutionError::StepFailed { source, .. } => source.attribution_class(),
            ExecutionError::CartridgeExecutionFailed { class, .. } => *class,
            ExecutionError::LiveInputFailed { class, .. } => *class,
            ExecutionError::Collateral { class, .. } => *class,
            ExecutionError::NotFetched { .. } => AttributionClass::User,
            ExecutionError::ZipLengthMismatch { .. }
            | ExecutionError::AbstractCapNotNarrowed { .. } => AttributionClass::Input,
            ExecutionError::CartridgeNotFound { .. }
            | ExecutionError::CartridgeDownloadFailed(_)
            | ExecutionError::CartridgeNotChosen { .. }
            | ExecutionError::CartridgeRefused { .. }
            | ExecutionError::CartridgeNotUsed(_)
            | ExecutionError::CartridgeOffline { .. }
            | ExecutionError::CartridgeNotUpdated { .. }
            | ExecutionError::RegistryNotVerified { .. }
            | ExecutionError::CartridgeUnavailable { .. }
            | ExecutionError::FabricRegistryError(_) => AttributionClass::Environment,
            ExecutionError::NoIncomingData { .. }
            | ExecutionError::IoError(_)
            | ExecutionError::HostError(_)
            | ExecutionError::EffectContractViolation { .. }
            | ExecutionError::StreamContractViolation { .. }
            | ExecutionError::OutputContractViolation { .. }
            | ExecutionError::CapMetadataInvalid { .. } => AttributionClass::Internal,
        }
    }

    /// The machine-readable code declared at the emit source, when carried.
    pub fn failure_code(&self) -> Option<&str> {
        match self {
            ExecutionError::StepFailed { source, .. } => source.failure_code(),
            ExecutionError::CartridgeExecutionFailed { code, .. }
            | ExecutionError::LiveInputFailed { code, .. } => code.as_deref(),
            ExecutionError::CartridgeOffline { .. } => Some(crate::EngineCode::CartridgeOffline.as_str()),
            ExecutionError::CartridgeNotUpdated { .. } | ExecutionError::CartridgeNotUsed(_) => {
                Some(crate::EngineCode::CartridgeRefused.as_str())
            }
            ExecutionError::RegistryNotVerified { .. } => {
                Some(crate::EngineCode::CartridgeRegistryUnavailable.as_str())
            }
            _ => None,
        }
    }

    /// The cartridge registry this failure is about, when it is one whose
    /// answer could not be used: its URL, its state and the verdict's detail,
    /// which a `--json` record carries as the state's wire name.
    pub fn failure_registry(
        &self,
    ) -> Option<(&str, crate::bifaci::registry_verdict::RegistryVerdictState, &str)> {
        match self {
            ExecutionError::StepFailed { source, .. } => source.failure_registry(),
            ExecutionError::RegistryNotVerified { registry_url, state, detail } => {
                Some((registry_url, *state, detail))
            }
            _ => None,
        }
    }

    /// Media URN of the argument the failure is attributed to, when the
    /// emit source declared one on the ERR frame. Every other variant is
    /// not about one argument and returns `None` — never a guess.
    pub fn failure_arg_urn(&self) -> Option<&str> {
        match self {
            ExecutionError::StepFailed { source, .. } => source.failure_arg_urn(),
            ExecutionError::CartridgeExecutionFailed { arg_urn, .. } => arg_urn.as_deref(),
            _ => None,
        }
    }

    /// What a person does next, when the emit source put a hint on its ERR
    /// frame. Every other variant returns `None` — never a guess; whoever
    /// shows the failure says its own next step then.
    pub fn failure_hint(&self) -> Option<&str> {
        match self {
            ExecutionError::StepFailed { source, .. } => source.failure_hint(),
            ExecutionError::CartridgeExecutionFailed { hint, .. } => hint.as_deref(),
            ExecutionError::CartridgeOffline { hint, .. } | ExecutionError::CartridgeNotUpdated { hint, .. } => Some(hint),
            ExecutionError::RegistryNotVerified { state, .. } => state.remedy().hint(),
            ExecutionError::CartridgeNotUsed(refused) => Some(&refused.hint),
            _ => None,
        }
    }

    /// The LEAF human reason — the emit source's own message for cap
    /// failures, the Display chain otherwise.
    pub fn failure_reason(&self) -> String {
        match self {
            ExecutionError::StepFailed { source, .. } => source.failure_reason(),
            ExecutionError::CartridgeExecutionFailed { details, .. } => details.clone(),
            other => other.to_string(),
        }
    }

    /// The installed cartridge this failure refused, and where it is, when
    /// that is what it is.
    pub fn refused_cartridge(&self) -> Option<(&str, &Path)> {
        match self {
            ExecutionError::StepFailed { source, .. } => source.refused_cartridge(),
            ExecutionError::CartridgeRefused { cartridge_id, version_dir, .. } => {
                Some((cartridge_id, version_dir))
            }
            _ => None,
        }
    }

    /// The installed cartridge that is not used, when this failure is for want of it.
    pub fn not_used(&self) -> Option<&super::installed::NotUsed> {
        match self {
            ExecutionError::StepFailed { source, .. } => source.not_used(),
            ExecutionError::CartridgeNotUsed(refused) => Some(refused),
            _ => None,
        }
    }

    pub fn step_token_id(&self) -> Option<&StepToken> {
        match self {
            ExecutionError::StepFailed { step_token_id, .. } => Some(step_token_id),
            _ => None,
        }
    }

    pub fn failure_cap_urn(&self) -> Option<&str> {
        match self {
            ExecutionError::StepFailed { source, .. } => source.failure_cap_urn(),
            ExecutionError::CartridgeExecutionFailed { cap_urn, .. } => Some(cap_urn),
            ExecutionError::EffectContractViolation { cap_urn, .. } => Some(cap_urn),
            ExecutionError::StreamContractViolation { cap_urn, .. } => Some(cap_urn),
            ExecutionError::OutputContractViolation { cap_urn, .. } => Some(cap_urn),
            _ => None,
        }
    }

    /// Every URN this error's own text holds, a cap's or a type's: what a
    /// command that calls each by its short name writes the name in place of.
    /// What a cartridge said in its own words holds what it holds.
    pub fn urns(&self) -> Vec<&str> {
        match self {
            ExecutionError::StepFailed { source, .. } => source.urns(),
            ExecutionError::CartridgeNotFound { cap_urn }
            | ExecutionError::CartridgeNotChosen { cap_urn, .. }
            | ExecutionError::CartridgeExecutionFailed { cap_urn, .. }
            | ExecutionError::StreamContractViolation { cap_urn, .. }
            | ExecutionError::OutputContractViolation { cap_urn, .. }
            | ExecutionError::CartridgeUnavailable { cap_urn, .. }
            | ExecutionError::CapMetadataInvalid { cap_urn, .. } => vec![cap_urn],
            ExecutionError::CartridgeNotUsed(refused) => vec![&refused.cap_urn],
            ExecutionError::EffectContractViolation { cap_urn, runtime_input, expected, actual, .. } => {
                vec![cap_urn, runtime_input, expected, actual]
            }
            ExecutionError::AbstractCapNotNarrowed { cap_urn, input, .. } => vec![cap_urn, input],
            _ => Vec::new(),
        }
    }

    /// Whether this is a download a stop dropped before its step ran.
    pub fn is_not_fetched(&self) -> bool {
        match self {
            ExecutionError::StepFailed { source, .. } => source.is_not_fetched(),
            ExecutionError::NotFetched { .. } => true,
            _ => false,
        }
    }

    /// Whether this is not a failure of its own but the end of something
    /// stopped because another step failed.
    pub fn is_collateral(&self) -> bool {
        match self {
            ExecutionError::StepFailed { source, .. } => source.is_collateral(),
            ExecutionError::Collateral { .. } => true,
            _ => false,
        }
    }

    pub(crate) fn at_step(self, step_token_id: &StepToken) -> Self {
        if matches!(self, ExecutionError::StepFailed { .. }) {
            self
        } else {
            ExecutionError::StepFailed {
                step_token_id: step_token_id.clone(),
                source: Box::new(self),
            }
        }
    }
}

// =============================================================================
// Ending a run's other work when a step fails
// =============================================================================

/// What a stopped step is the collateral of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollateralCause {
    /// The class of the failure that ended the run: what is stopped because
    /// of it is attributed to what it was attributed to.
    pub class: crate::failure::AttributionClass,
    /// The step that failed and why, for the cancelled requests' record.
    pub detail: String,
}

impl CollateralCause {
    /// The cause a failure is, for everything stopped because of it.
    pub fn of(failure: &ExecutionError) -> Self {
        Self {
            class: failure.attribution_class(),
            detail: format!(
                "step {} ({}) failed: {}",
                failure
                    .step_token_id()
                    .map(|t| t.to_string())
                    .unwrap_or_else(|| "?".to_string()),
                failure.failure_cap_urn().unwrap_or("?"),
                failure.failure_reason()
            ),
        }
    }

    /// A person aborted the run (15.2 §Runs stop): everything still running
    /// is cancelled as the user's own cancel.
    pub fn aborted() -> Self {
        Self {
            class: crate::failure::AttributionClass::User,
            detail: "aborted by the user".to_string(),
        }
    }
}

/// The signal that something has failed for good and what runs beside it is
/// to end as its collateral (15.2 §Scheduling).
///
/// A run has one for the machine, and one more for every run of a map's body
/// ([`child`](Self::child)). A failure raises the signal of the scope it
/// happened in: that ends everything in the scope and in every scope inside
/// it. Whether it goes further is decided where the scope's failure is
/// received — a map whose host drops a failed item stops there; anything
/// else raises the signal of the scope around it, and so on out to the
/// machine.
///
/// A signal is raised once: the first failure is the cause, later ones are
/// consequences.
#[derive(Clone)]
pub struct RunCancel {
    tx: Arc<tokio::sync::watch::Sender<Option<CollateralCause>>>,
    /// The signal of the scope around this one. Raised there, raised here.
    parent: Option<Arc<RunCancel>>,
}

impl Default for RunCancel {
    fn default() -> Self {
        Self::new()
    }
}

impl RunCancel {
    pub fn new() -> Self {
        Self {
            tx: Arc::new(tokio::sync::watch::channel(None).0),
            parent: None,
        }
    }

    /// The signal of a scope inside this one: raised when this is, and
    /// raised on its own without raising this.
    pub fn child(&self) -> Self {
        Self {
            tx: Arc::new(tokio::sync::watch::channel(None).0),
            parent: Some(Arc::new(self.clone())),
        }
    }

    /// Say that this scope has failed, and of what. The first cause stands.
    pub fn raise(&self, cause: CollateralCause) {
        self.tx.send_if_modified(|current| {
            if current.is_some() {
                return false;
            }
            *current = Some(cause);
            true
        });
    }

    /// The cause, if this scope or one around it has failed: the outermost
    /// one's, which is what everything inside is the collateral of.
    pub fn cause(&self) -> Option<CollateralCause> {
        self.parent
            .as_ref()
            .and_then(|parent| parent.cause())
            .or_else(|| self.tx.borrow().clone())
    }

    /// Resolves when this scope or one around it has failed, with the cause.
    /// Never resolves for a scope that does not fail.
    pub fn raised(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = CollateralCause> + Send + '_>> {
        Box::pin(async move {
            let own = async {
                let mut rx = self.tx.subscribe();
                loop {
                    if let Some(cause) = rx.borrow_and_update().clone() {
                        return cause;
                    }
                    if rx.changed().await.is_err() {
                        // Unreachable while `self` holds the sender.
                        std::future::pending::<()>().await;
                    }
                }
            };
            match &self.parent {
                None => own.await,
                Some(parent) => tokio::select! {
                    biased;
                    cause = parent.raised() => cause,
                    cause = own => cause,
                },
            }
        })
    }
}

// =============================================================================
// Step ordering and chains
// =============================================================================

/// The step that produces each node of a graph: a step produces its own node
/// (its main output) and the node of every other output of it something takes.
fn producers_of(steps: &[ResolvedStep]) -> HashMap<&str, usize> {
    let mut produced_by: HashMap<&str, usize> = HashMap::new();
    for (index, step) in steps.iter().enumerate() {
        for node in step.produced_nodes() {
            produced_by.insert(node.as_str(), index);
        }
    }
    produced_by
}

/// Topological sort of steps.
///
/// A step can run when every step that produces a node it reads has
/// completed. Returns step indices in an order that respects that, the same
/// for the same graph every time; a cycle is refused.
pub(crate) fn topological_sort_steps(steps: &[ResolvedStep]) -> Result<Vec<usize>, ExecutionError> {
    let n = steps.len();
    let produced_by = producers_of(steps);

    let mut in_degree: Vec<usize> = vec![0; n];
    // dependents[i] = the steps that wait on step i.
    let mut dependents: Vec<std::collections::BTreeSet<usize>> =
        (0..n).map(|_| std::collections::BTreeSet::new()).collect();
    for (i, step) in steps.iter().enumerate() {
        for source in step.source_nodes() {
            if let Some(&dep) = produced_by.get(source.as_str()) {
                // A step that reads what it produces waits on itself: a cycle.
                if dependents[dep].insert(i) {
                    in_degree[i] += 1;
                }
            }
        }
    }

    let mut ready: std::collections::VecDeque<usize> =
        (0..n).filter(|&i| in_degree[i] == 0).collect();
    let mut sorted: Vec<usize> = Vec::with_capacity(n);
    while let Some(i) = ready.pop_front() {
        sorted.push(i);
        for &j in &dependents[i] {
            in_degree[j] -= 1;
            if in_degree[j] == 0 {
                ready.push_back(j);
            }
        }
    }

    if sorted.len() != n {
        // A cyclic graph reached execution — planner bug, ours: Internal.
        return Err(ExecutionError::CartridgeExecutionFailed {
            cap_urn: String::new(),
            code: None,
            class: crate::failure::AttributionClass::Internal,
            details: "Cycle detected in graph".to_string(),
            arg_urn: None,
            hint: None,
        });
    }

    Ok(sorted)
}

/// Decompose topologically-ordered steps into maximal PIPELINED chains (lists
/// of indices into `steps`).
///
/// Inside a chain every step's response streams live into the next step's
/// main input: nothing of it is held. That is only right for a hop where
/// nothing else needs what the producer emits and nothing about the hop can
/// change once it has begun. A step continues its producer's chain iff:
///
/// - it has exactly one input stream, and that is the producer's MAIN output
///   as it is (not a gather, not another output of it);
/// - nothing else in the graph reads anything the producer produces, the
///   producer has no other output that something takes, and its main output
///   is not in `keep` (what something outside this graph reads);
/// - the producer's main output is not `optional` — an output that may not
///   fire is absent or present only once its request ends, so the consumer
///   is opened only then (15.2 §Absent values and skipped steps);
/// - neither step has a policy — a step that may be attempted again, or
///   whose failure is tolerated, runs alone: nothing it emits is forwarded
///   before an attempt has ended, and what it is given must be there to give
///   again (15.2 §Error handling);
/// - the step does not name an abstract cap — such a step is narrowed for
///   what it is sent, so it is sent a value that is there, with its label
///   (07 §Narrowing).
///
/// Every other step heads a chain, and is fed from materialised values.
/// Chains are returned in head-topological order, so every chain's head
/// inputs are produced by an earlier chain's last step.
pub(crate) fn decompose_step_chains(
    steps: &[ResolvedStep],
    step_order: &[usize],
    keep: &HashSet<String>,
) -> Vec<Vec<usize>> {
    let n = steps.len();
    let produced_by = producers_of(steps);

    // readers[i] = how many input streams in the graph read something step i
    // produces (a gather member counts).
    let mut readers: Vec<usize> = vec![0; n];
    for step in steps {
        for source in step.source_nodes() {
            if let Some(&src) = produced_by.get(source.as_str()) {
                readers[src] += 1;
            }
        }
    }

    // The step whose chain `i` continues, if it continues one.
    let continues: Vec<Option<usize>> = (0..n)
        .map(|i| {
            let step = &steps[i];
            let [input] = step.inputs.as_slice() else {
                return None;
            };
            let StepSource::Node(from) = &input.source else {
                return None;
            };
            let src = *produced_by.get(from.as_str())?;
            let producer = &steps[src];
            // A producer with no other taken output produces one node, its
            // main output: `from` is that.
            let pipelined = src != i
                && readers[src] == 1
                && producer.outputs.is_empty()
                && !keep.contains(&producer.node)
                && !producer.cap.main_output().is_some_and(|output| output.optional)
                && producer.policy.is_default()
                && step.policy.is_default()
                && !step.cap.is_abstract;
            pipelined.then_some(src)
        })
        .collect();
    let mut continued_by: Vec<Option<usize>> = vec![None; n];
    for (i, src) in continues.iter().enumerate() {
        if let Some(src) = src {
            continued_by[*src] = Some(i);
        }
    }

    let mut chains: Vec<Vec<usize>> = Vec::new();
    for &start in step_order {
        if continues[start].is_some() {
            continue;
        }
        let mut chain = vec![start];
        let mut tail = start;
        while let Some(next) = continued_by[tail] {
            chain.push(next);
            tail = next;
        }
        chains.push(chain);
    }
    chains
}

// =============================================================================
// Cartridge Manager
// =============================================================================

/// Where the cap a cartridge's peer call named is provided from
/// ([`CartridgeManager::peer_provider_of`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeerSource {
    /// A dev cartridge this manager was given: its binary.
    Dev(PathBuf),
    /// A cartridge of this manager's registry: its id. It is installed, or
    /// installed when it is brought ([`CartridgeManager::installed_cartridge`]).
    Registry(String),
}

/// A version of a cartridge installed from a registry: the directory its
/// `cartridge.json` is in, and the entry point that file names under it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledCartridge {
    pub version_dir: PathBuf,
    pub entry_point: PathBuf,
}

/// A cartridge a [`CartridgeManager`] hosts: a dev cartridge it was given, by
/// its entry point, or a version installed from its registry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CartridgeRef {
    Dev(PathBuf),
    Installed(InstalledCartridge),
}

impl CartridgeRef {
    /// The executable the host starts, which a host keys a cartridge by.
    pub fn entry_point(&self) -> &Path {
        match self {
            CartridgeRef::Dev(path) => path,
            CartridgeRef::Installed(installed) => &installed.entry_point,
        }
    }
}

/// A dev cartridge a [`CartridgeManager`] was given: the version directory it
/// is installed in, when it was given as one (`None` for a bare binary), and
/// the manifest its HELLO reports.
#[derive(Debug, Clone)]
struct DevCartridge {
    version_dir: Option<PathBuf>,
    /// The interpreter its install recorded for a script entry
    /// ([`crate::CartridgeJson::interpreter`]); `None` for a bare binary.
    interpreter: Option<PathBuf>,
    manifest: CapManifest,
}

use crate::bifaci::registry_verdict::registry_host;

/// Manages cartridge discovery, download, and caching.
pub struct CartridgeManager {
    cartridge_repo: CartridgeRepo,
    /// Channel-partitioned root: cartridges install under
    /// `{cartridge_dir}/{channel}/{cartridge_id}/{version}/`.
    cartridge_dir: PathBuf,
    /// The cartridge registry this manager installs from. `None` = a build
    /// with no baked registry (dev): only dev binaries and bundled cartridges
    /// exist, and any cap that would need a registry download hard-errors.
    registry_url: Option<String>,
    /// Signing trust anchors (baked roots + environment). Required for every
    /// registry operation: the manifest chain-verifies on sync, and every
    /// downloaded/installed binary verifies under a certificate-authorized
    /// release key. `Some(registry) + None(trust)` cannot happen in a
    /// product build (capdag's build.rs enforces the triple); the runtime
    /// guard below covers library/test misuse.
    trust: Option<mg_srel::Trust>,
    /// Channel this manager is operating in. The orchestrator can only
    /// install/run cartridges that match its channel — release builds
    /// never touch nightly artefacts and vice versa.
    channel: crate::bifaci::cartridge_repo::CartridgeChannel,
    /// Fabric registry manifest version stamped into every cartridge.json
    /// this manager writes. Typically the engine's build-time-baked
    /// `capdag::FABRIC_MANIFEST_VERSION`; passed in at construction so
    /// tests can write provenance at arbitrary versions.
    fabric_manifest_version: u32,
    /// The dev cartridges this manager was given, by entry point.
    dev_cartridges: HashMap<PathBuf, DevCartridge>,
    /// Whether the registry may be asked: [`Reach::Online`] until the
    /// command says it is offline ([`Self::offline`]) or `init` finds the
    /// registry unreachable. With no network, the cartridges installed from
    /// it run as its manifest kept on this machine lists them.
    reach: Reach,
    /// Whether the registry's manifest kept on this machine is held: read and
    /// verified at `init` when the manager has no network.
    held: bool,
    /// What the run this manager installs for has asked of its downloads.
    downloads: Arc<Downloads>,
    /// The installed versions this manager answered with, each held while it
    /// lives, so no other host removes one a run of it uses.
    holding: std::sync::Mutex<HashMap<PathBuf, fs::File>>,
    charter_trust: mg_srel::CharterTrust,
    /// What the installed cartridges said they can do.
    greetings: Arc<crate::Greetings>,
    here: tokio::sync::Mutex<Here>,
    /// The cartridges the run was said to be without, by their version folders:
    /// each is said once.
    said_without: std::sync::Mutex<HashSet<PathBuf>>,
}

/// The cartridges that are installed, as they were last looked at.
#[derive(Default)]
struct Here {
    found: Option<Arc<Vec<DiscoveredCartridge>>>,
    /// Whether those that had never said what they can do were waited for.
    waited: bool,
}

/// What this host makes of a registry cartridge that is installed.
enum Installed {
    /// A version it runs.
    Runs(InstalledCartridge),
    /// Versions for other fabric manifests alone: this is the newest.
    NeedsUpdate(Former),
}

/// The version of a cartridge that this host's own build is installed for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Former {
    pub version: String,
    /// Whether it is a newer host's: built for a later fabric manifest. It then
    /// stays, beside this host's own.
    pub for_newer_host: bool,
}

/// The downloads of a run, or of a command: ended together when a person stops
/// it. What is being downloaded is not work that started, so a stop does not
/// wait for it (15.2 §Runs stop): it is dropped at once, and leaves nothing.
///
/// Whoever shows the run hears what they come to ([`Self::tell`]).
pub struct Downloads {
    stopped: tokio::sync::watch::Sender<bool>,
    told: std::sync::OnceLock<Box<dyn Fn(DownloadNews) + Send + Sync>>,
    /// The cartridge's download last said something of, and when.
    last: std::sync::Mutex<Option<(std::time::Instant, CartridgeDownload)>>,
}

/// What is said of what a run fetches before its steps can start.
#[derive(Debug, Clone, PartialEq)]
pub enum DownloadNews {
    /// The registry's list of cartridges is waited for, and has been for
    /// [`WAIT_SAID_AFTER`].
    List,
    /// A cartridge's download, where it is.
    Cartridge(CartridgeDownload),
    /// The download of a model a step's cartridge asked for, where it is.
    Model(ModelDownload),
    /// An installed cartridge the run goes on without, and why.
    Without(super::installed::NotUsed),
}

/// Where the download of a model is.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelDownload {
    /// The model's spec, as the step asked for it.
    pub model: String,
    pub state: ModelDownloadState,
    /// How much of it has come, from 0 to 1.
    pub progress: f32,
    /// What the cartridge that downloads it says: what the model takes, then the
    /// file, how much of how much came and how fast.
    pub said: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelDownloadState {
    Coming,
    /// All of it came, and the step has it.
    Downloaded,
    /// It ended without the model. What came of it is kept.
    Dropped,
}

/// How long a wait for the network goes unsaid.
pub const WAIT_SAID_AFTER: std::time::Duration = std::time::Duration::from_secs(1);

/// Where a cartridge's download is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CartridgeDownload {
    pub cartridge: String,
    pub version: String,
    pub state: DownloadState,
    /// How much of it has come.
    pub bytes: u64,
    /// How much there is of it: its binary and the libraries it loads.
    /// `None` when nothing says.
    pub of: Option<u64>,
    /// The version installed for another fabric manifest that this download is
    /// made for; `None` when the cartridge was not installed.
    pub updates: Option<Former>,
    /// The versions for earlier fabric manifests that were removed once this
    /// one was installed. One a host still uses stays, for a later update.
    pub removed: Vec<crate::cartridge_versions::RemovedVersion>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadState {
    Started,
    /// Some of it came: said at most every tenth of a second.
    Coming,
    /// All of a file came, and it is being checked.
    Checking,
    Installed,
    /// It ended without the cartridge: it failed, or was stopped.
    Dropped,
}

/// A download being told: one that ends any other way than installed is told
/// dropped.
struct Telling<'a> {
    downloads: &'a Downloads,
    at: CartridgeDownload,
}

impl Telling<'_> {
    fn is(&mut self, state: DownloadState) {
        self.at.state = state;
        self.downloads.say(DownloadNews::Cartridge(self.at.clone()));
    }
}

impl Drop for Telling<'_> {
    fn drop(&mut self) {
        if self.at.state != DownloadState::Installed {
            self.is(DownloadState::Dropped);
        }
    }
}

impl Default for Downloads {
    fn default() -> Self {
        Self { stopped: tokio::sync::watch::channel(false).0, told: std::sync::OnceLock::new(), last: std::sync::Mutex::new(None) }
    }
}

impl Downloads {
    /// Tell `heard` what the downloads come to from now on. The first to ask
    /// is told; a run is shown in one place.
    pub fn tell(&self, heard: impl Fn(DownloadNews) + Send + Sync + 'static) {
        let _ = self.told.set(Box::new(heard));
    }

    /// Say `news` to whoever asked to be told.
    pub fn say(&self, news: DownloadNews) {
        if let DownloadNews::Cartridge(download) = &news {
            *self.last.lock().expect("the last download") = Some((std::time::Instant::now(), download.clone()));
        }
        if let Some(told) = self.told.get() {
            told(news);
        }
    }

    /// `listing`, the wait for the registry's list, said when it goes on for
    /// [`WAIT_SAID_AFTER`].
    pub async fn listing<T>(&self, listing: impl std::future::Future<Output = T>) -> T {
        tokio::pin!(listing);
        tokio::select! {
            biased;
            listed = &mut listing => return listed,
            () = tokio::time::sleep(WAIT_SAID_AFTER) => {}
        }
        self.say(DownloadNews::List);
        listing.await
    }

    /// When a cartridge's download last moved on.
    pub fn last_moved(&self) -> Option<std::time::Instant> {
        self.last.lock().expect("the last download").as_ref().map(|(at, _)| *at)
    }

    /// Where the download of `cartridge` is, when it is the last that moved.
    pub fn at(&self, cartridge: &str) -> Option<CartridgeDownload> {
        let last = self.last.lock().expect("the last download");
        last.as_ref().map(|(_, download)| download).filter(|download| download.cartridge == cartridge).cloned()
    }

    /// Drop what is being downloaded, and let nothing more be.
    pub fn stop(&self) {
        self.stopped.send_replace(true);
    }

    /// `download`, unless it is stopped first, or was before: it is then
    /// dropped where it stands — waiting for an answer, part way through a
    /// file, or between two — and `what` was not fetched. One that is done
    /// when the stop comes stays done.
    pub async fn unless_stopped<T>(
        &self,
        what: &str,
        download: impl std::future::Future<Output = Result<T, ExecutionError>>,
    ) -> Result<T, ExecutionError> {
        let mut stopped = self.stopped.subscribe();
        tokio::select! {
            biased;
            done = download => done,
            () = async { let _ = stopped.wait_for(|stopped| *stopped).await; } => {
                Err(ExecutionError::NotFetched { what: what.to_string() })
            }
        }
    }
}

/// Whether a [`CartridgeManager`] asks its registry.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Reach {
    Online,
    /// The command is offline: nothing is fetched.
    Offline,
    /// The registry gave no answer at `init`: what its sync came to.
    Unreachable(String),
}

/// The commands that replace a refused installed cartridge with the registry's:
/// `version_dir` is `{slug}/v{n}/{channel}/{id}/{version}`, and only the copy in
/// that registry's folder is removed.
pub fn replace_refused_cartridge(id: &str, version_dir: &Path) -> String {
    let from = version_dir
        .ancestors()
        .nth(4)
        .and_then(Path::file_name)
        .map(|folder| format!(" --from={}", folder.to_string_lossy()))
        .unwrap_or_default();
    format!("capdag cartridge remove {id}{from} && capdag cartridge install {id}")
}

/// The registries this process has said are unreachable: each is said once,
/// however many managers find it so.
static SAID_UNREACHABLE: std::sync::Mutex<std::collections::BTreeSet<String>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());

impl CartridgeManager {
    pub fn new(
        cartridge_dir: PathBuf,
        registry_url: Option<String>,
        channel: crate::bifaci::cartridge_repo::CartridgeChannel,
        fabric_manifest_version: u32,
        dev_binaries: Vec<PathBuf>,
        trust: Option<mg_srel::Trust>,
        // The fabric registry this client resolves caps against. Every cartridge
        // registry fetched must declare this same fabric (enforced in
        // `CartridgeRepoServer::new`) so all registries share one fabric.
        fabric_registry_url: String,
        // The roots every registry's charter must chain to: the build's own
        // (`trust::charter_trust`).
        charter_trust: mg_srel::CharterTrust,
    ) -> Self {
        use crate::bifaci::cartridge_json::CartridgeJson;

        // Resolve dev paths: a directory with cartridge.json is an installed
        // version, hosted by that directory and the entry point its
        // cartridge.json names under it. A file is a bare binary, and so is
        // each executable file in a directory without cartridge.json.
        let mut resolved: Vec<(PathBuf, Option<PathBuf>, Option<PathBuf>)> = Vec::new();
        // Dev cartridges resolved via this code path always live under
        // the dev tree, so the folder they are held to is `dev`.
        // Registry-installed cartridges go through CartridgeManager's
        // download path, not here.
        let dev_folder = crate::bifaci::charter::RegistryFolder::Dev;
        for p in dev_binaries {
            if p.is_file() {
                resolved.push((p, None, None));
            } else if p.is_dir() {
                match CartridgeJson::read_from_dir(&p, &dev_folder) {
                    Ok(cj) => {
                        let entry_point = cj.resolve_entry_point(&p);
                        resolved.push((entry_point, Some(p), cj.interpreter_path()));
                    }
                    Err(crate::bifaci::cartridge_json::CartridgeJsonError::NotFound(_)) => {
                        // No cartridge.json — treat each executable file as a separate binary cartridge
                        if let Ok(entries) = std::fs::read_dir(&p) {
                            for entry in entries.flatten() {
                                let path = entry.path();
                                if path.is_file() {
                                    #[cfg(unix)]
                                    {
                                        use std::os::unix::fs::PermissionsExt;
                                        if let Ok(meta) = std::fs::metadata(&path) {
                                            if meta.permissions().mode() & 0o111 != 0 {
                                                resolved.push((path, None, None));
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    Err(e) => {
                        tracing::error!(
                            "[DevMode] Invalid cartridge.json in {:?}: {} — skipping",
                            p,
                            e
                        );
                    }
                }
            }
        }

        Self {
            cartridge_repo: CartridgeRepo::new(3600, fabric_registry_url, charter_trust.clone()),
            cartridge_dir,
            registry_url,
            trust,
            channel,
            fabric_manifest_version,
            dev_cartridges: resolved
                .into_iter()
                .map(|(entry_point, version_dir, interpreter)| {
                    (
                        entry_point,
                        DevCartridge {
                            version_dir,
                            interpreter,
                            manifest: CapManifest::new(
                                String::new(),
                                String::new(),
                                crate::bifaci::cartridge_repo::CartridgeChannel::Release,
                                None,
                                String::new(),
                                Vec::new(),
                            ),
                        },
                    )
                })
                .collect(),
            reach: Reach::Online,
            held: false,
            downloads: Arc::default(),
            holding: std::sync::Mutex::default(),
            charter_trust,
            greetings: Arc::default(),
            here: tokio::sync::Mutex::default(),
            said_without: std::sync::Mutex::default(),
        }
    }

    /// The same manager, which knows of the installed cartridges what its command
    /// found already.
    pub fn with_installed(mut self, known: super::installed::KnownInstalled) -> Self {
        let waited = known.found.is_some();
        self.greetings = known.greetings;
        self.here = tokio::sync::Mutex::new(Here { found: known.found.map(Arc::new), waited });
        self
    }

    /// The installed cartridges, each with where it stands. With `heard`, those that
    /// have never said what they can do are started for it, together, and waited for;
    /// otherwise none is started.
    async fn here(&self, heard: bool) -> Result<Arc<Vec<DiscoveredCartridge>>, ExecutionError> {
        use crate::cartridge_discovery::{discover_cartridges, look, OpenPolicy};
        let mut here = self.here.lock().await;
        if let Some(found) = here.found.as_ref().filter(|_| here.waited || !heard) {
            return Ok(found.clone());
        }
        let identity = crate::DiscoveryIdentity::of_installs(
            self.channel,
            self.registry_url.clone(),
            self.fabric_manifest_version,
            self.trust.as_ref().map(|trust| trust.label.clone()),
            self.charter_trust.clone(),
        );
        let found = match heard {
            true => discover_cartridges(&self.cartridge_dir, &identity, &OpenPolicy, &self.greetings).await,
            false => look(&self.cartridge_dir, &identity, &OpenPolicy, &self.greetings)
                .await
                .map(|found| found.picture(&[], |_| false, &self.greetings).cartridges()),
        };
        let found = Arc::new(found.map_err(|e| ExecutionError::HostError(format!("the installed cartridges could not be read: {e}")))?);
        *here = Here { found: Some(found.clone()), waited: heard };
        Ok(found)
    }

    /// What is installed has changed: it is looked at again when it is next needed.
    async fn installs_changed(&self) {
        *self.here.lock().await = Here::default();
    }

    /// Say that the run goes on without these, each once.
    fn say_without(&self, refused: Vec<NotUsed>) {
        for one in refused {
            if self.said_without.lock().expect("who the run is without").insert(one.version_dir.clone()) {
                self.downloads.say(DownloadNews::Without(one));
            }
        }
    }

    /// This manager's downloads: to be told of them, or to stop them.
    pub fn downloads(&self) -> &Arc<Downloads> {
        &self.downloads
    }

    /// End this manager's downloads with those of `downloads`.
    pub fn with_downloads(mut self, downloads: Arc<Downloads>) -> Self {
        self.downloads = downloads;
        self
    }

    /// The same manager, offline: it asks its registry nothing, and runs the
    /// cartridges installed from it as the registry's manifest kept on this
    /// machine lists them ([`Self::init`]).
    pub fn offline(mut self) -> Self {
        self.reach = Reach::Offline;
        self.cartridge_repo.set_offline(true);
        self
    }

    /// What the registry's sync came to when it gave no answer at `init`:
    /// the manager then runs as if offline.
    pub fn unreachable(&self) -> Option<&str> {
        match &self.reach {
            Reach::Unreachable(why) => Some(why),
            Reach::Online | Reach::Offline => None,
        }
    }

    /// Whether the registry is asked nothing: the command is offline, or the
    /// registry gave no answer.
    fn without_network(&self) -> bool {
        self.reach != Reach::Online
    }

    /// Why the registry is not asked, said as the end of a sentence.
    fn why_not_asked(&self) -> String {
        match &self.reach {
            Reach::Offline => "--offline was given".to_string(),
            Reach::Unreachable(_) => format!(
                "{} cannot be reached",
                self.registry_url.as_deref().map(registry_host).unwrap_or("the registry")
            ),
            Reach::Online => "the registry is asked".to_string(),
        }
    }

    /// The registry's state while this manager runs without the network,
    /// whose remedy is what is said to bring what it could not: the command
    /// is offline, or the registry gave no answer. Asked only of a manager
    /// without the network ([`Self::without_network`]).
    fn without_network_state(&self) -> crate::bifaci::registry_verdict::RegistryVerdictState {
        use crate::bifaci::registry_verdict::RegistryVerdictState;
        match &self.reach {
            Reach::Offline => RegistryVerdictState::Offline,
            Reach::Unreachable(_) => RegistryVerdictState::Unreachable,
            Reach::Online => unreachable!("a manager that asks its registry is not without the network"),
        }
    }

    /// What brings a cartridge that cannot be run with no network, once
    /// connected.
    fn when_connected(&self, then: &str) -> String {
        self.without_network_state()
            .remedy()
            .hint_bringing(then)
            .expect("a registry not asked has a remedy")
    }

    /// The same manager, fetching its registry and the cartridge artifacts it
    /// installs with `client` — one that trusts the certificate authorities a
    /// deployment serves its registries and artifacts under, and goes through
    /// the proxy it is set up for.
    pub fn with_http_client(mut self, client: reqwest::Client) -> Self {
        self.cartridge_repo = self.cartridge_repo.with_http_client(client);
        self
    }

    pub async fn init(&mut self) -> Result<(), ExecutionError> {
        self.learn_dev_cartridges().await?;
        self.sync_registry().await
    }

    /// Learn what the dev cartridges this manager was given provide: each is
    /// started once and asked. No registry is asked anything. One that cannot
    /// be started or asked is an error: it was given to be used.
    pub async fn learn_dev_cartridges(&mut self) -> Result<(), ExecutionError> {
        let dev_paths: Vec<PathBuf> = self.dev_cartridges.keys().cloned().collect();
        for bin_path in &dev_paths {
            let interpreter = self.dev_cartridges[bin_path].interpreter.clone();
            match self.discover_manifest(bin_path, interpreter.as_deref()).await {
                Ok(manifest) => {
                    self.dev_cartridges
                        .get_mut(bin_path)
                        .expect("the keys were just read from this map")
                        .manifest = manifest;
                }
                Err(e) => {
                    tracing::error!("[DevMode] Failed: {:?}: {}", bin_path, e);
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    /// The dev cartridges of a run, as a host is given them: those this manager was
    /// given, in the order of their entry points, once
    /// [`Self::learn_dev_cartridges`] learned what each provides; then those that are
    /// installed and used.
    pub async fn hostable_dev_cartridges(&self) -> Result<Vec<HostableCartridge>, ExecutionError> {
        let given = self.given().into_iter().map(|(path, dev)| HostableCartridge {
            entry_point: path.clone(),
            version_dir: dev.version_dir.clone(),
            identity: Some((dev.manifest.name.clone(), dev.manifest.version.clone(), dev.manifest.channel)),
            cap_groups: dev.manifest.cap_groups.clone(),
            bundle_sha256: None,
        });
        let here = self.here(true).await?;
        let installed = here.iter().filter(|found| installed::is_dev(found)).filter_map(hostable_install);
        Ok(given.chain(installed).collect())
    }

    /// The dev cartridges this manager was given, in the order of their entry points.
    fn given(&self) -> Vec<(&PathBuf, &DevCartridge)> {
        let mut given: Vec<(&PathBuf, &DevCartridge)> = self.dev_cartridges.iter().collect();
        given.sort_by_key(|(path, _)| *path);
        given
    }

    /// What each dev cartridge this manager was given provides, in that order.
    fn given_caps(&self) -> Vec<Vec<CapUrn>> {
        self.given().iter().map(|(_, dev)| crate::cartridge_greetings::cap_urns(&dev.manifest.cap_groups)).collect()
    }

    /// The dev cartridge that meets `need`, when one does. One that is refused, and is
    /// the one it would be taken from, is the error.
    async fn dev_for(&self, need: Need<'_>) -> Result<Option<CartridgeRef>, ExecutionError> {
        let here = self.here(true).await?;
        match installed::from_dev(&self.given_caps(), &here, need).map_err(ExecutionError::CartridgeNotUsed)? {
            FromDev::Given(at) => Ok(Some(CartridgeRef::Dev(self.given()[at].0.clone()))),
            FromDev::Installed(found) => {
                Ok(hostable_install(found).map(|hostable| CartridgeRef::Dev(hostable.entry_point)))
            }
            FromDev::Nobody => Ok(None),
        }
    }

    /// Whether a run takes `cap_urn` from a dev cartridge or the bundle, which
    /// provides it when `bundled`; it is otherwise the registry's. A refused dev
    /// cartridge that it would be taken from is the error, and one that may provide
    /// it is said.
    pub async fn provided_locally(&self, cap_urn: &str, bundled: bool) -> Result<bool, ExecutionError> {
        // One that does not parse is neither's; the registry's resolution names it.
        let Ok(cap) = CapUrn::from_string(cap_urn) else { return Ok(false) };
        let local = self.dev_for(Need::Cap(&cap)).await?.is_some() || bundled;
        if local {
            self.say_without(installed::unknown_dev(&*self.here(true).await?, Need::Cap(&cap)));
        }
        Ok(local)
    }

    /// Sync this manager's registry and verify it, or, with no network, load
    /// the manifest of it kept on this machine. A manager bound to no registry
    /// has nothing to sync.
    pub async fn sync_registry(&mut self) -> Result<(), ExecutionError> {
        fs::create_dir_all(&self.cartridge_dir)?;
        let Some(registry_url) = self.registry_url.clone() else {
            return Ok(());
        };
        // Manifest verification happens inside the fetch when trust is set:
        // the `<url>.sig` sidecar must chain-verify over the exact fetched
        // bytes before the manifest is cached.
        self.cartridge_repo.set_trust(self.trust.clone()).await;
        if self.reach == Reach::Online {
            self.cartridge_repo.sync_repos(&[registry_url.clone()]).await;
            // This manager's registry is mandatory — a sync failure (parse,
            // or SIGNATURE) surfaces here with its real cause instead of a
            // later misleading "cartridge not found". A registry this manager
            // depends on must have VERIFIED. Any other verdict — unsigned, a
            // signature this build cannot read — means the cartridges it
            // lists have unconfirmed provenance, and the state says which so
            // the operator is not sent to the wrong remedy. A registry that
            // gave no answer is not one whose answer was refused: what this
            // machine last verified of it stands (no answer keeps the verdict
            // held), and the manager goes on without the network, saying so
            // once.
            let verdict = self.cartridge_repo.registry_verdict(&registry_url).await;
            if verdict.permits_attachment() {
                if self.trust.is_some() {
                    self.cartridge_repo.keep(&registry_url, &self.cartridge_dir).await.map_err(|e| {
                        ExecutionError::HostError(format!(
                            "the manifest of cartridge registry '{registry_url}' could not be kept on this machine: {e}"
                        ))
                    })?;
                }
                return Ok(());
            }
            if verdict.state != crate::bifaci::registry_verdict::RegistryVerdictState::Unreachable {
                return Err(ExecutionError::RegistryNotVerified {
                    registry_url: registry_url.clone(),
                    state: verdict.state,
                    detail: if verdict.detail.is_empty() {
                        "no verdict has been reached yet".to_string()
                    } else {
                        verdict.detail.clone()
                    },
                });
            }
            self.reach = Reach::Unreachable(verdict.detail.clone());
            self.cartridge_repo.set_offline(true);
            let first = SAID_UNREACHABLE
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(registry_url.clone());
            if first {
                tracing::warn!(
                    "{} cannot be reached; installed cartridges run as it last verified them",
                    registry_host(&registry_url)
                );
            }
        }
        // With no network, the registry is what this machine last verified
        // of it: the manifest kept beside its charter. A kept manifest that
        // does not verify is refused, as a fetched one would be.
        self.held = self.cartridge_repo.load_kept(&registry_url, &self.cartridge_dir).await.map_err(|e| {
            ExecutionError::HostError(format!(
                "the manifest of cartridge registry '{registry_url}' kept on this machine cannot be used: {e}"
            ))
        })?;
        Ok(())
    }

    /// The configured registry URL, or the hard error every registry
    /// operation raises in a registry-less (dev) build.
    /// This manager's registry, and the folder its cartridges live in —
    /// opened through the registry's charter, which the last sync verified.
    /// A registry whose charter was never verified has no folder: nothing is
    /// installed from it or run out of it.
    async fn registry_charter(
        &self,
        context: &str,
    ) -> Result<(String, mg_srel::VerifiedCharter), ExecutionError> {
        let registry_url = self.registry_url_required(context)?.to_string();
        let charter = self.cartridge_repo.charter(&registry_url).await.ok_or_else(|| {
            ExecutionError::CartridgeDownloadFailed(format!(
                "{context}: the registry {registry_url} has no verified charter — it has not \
                 been synced, or its charter was refused (its verdict says why)"
            ))
        })?;
        Ok((registry_url, charter))
    }

    fn registry_url_required(&self, context: &str) -> Result<&str, ExecutionError> {
        self.registry_url.as_deref().ok_or_else(|| {
            ExecutionError::CartridgeDownloadFailed(format!(
                "{context}: this build bakes no cartridge registry — registry installs and \
                 downloads are disabled in dev builds (use --dev-bin or a bundled cartridge)"
            ))
        })
    }

    /// The signing trust anchors, or the hard error raised when a registry
    /// operation is attempted without them.
    fn trust_required(
        &self,
        context: &str,
    ) -> Result<&mg_srel::Trust, ExecutionError> {
        self.trust.as_ref().ok_or_else(|| {
            ExecutionError::CartridgeDownloadFailed(format!(
                "{context}: this build bakes no cartridge signing root keys — registry \
                 downloads are disabled without them (a product build bakes \
                 MFR_CARTRIDGE_ROOT_PUBKEYS beside the registry URL)"
            ))
        })
    }

    async fn discover_manifest(
        &self,
        bin_path: &Path,
        interpreter: Option<&Path>,
    ) -> Result<CapManifest, ExecutionError> {
        use crate::bifaci::launch::{greeted_manifest, NotGreeted};
        let limit = crate::bifaci::host_runtime::CARTRIDGE_START_TIMEOUT;
        let manifest = greeted_manifest(bin_path, interpreter, limit).await.map_err(|error| match error {
            NotGreeted::NotStarted(_) => ExecutionError::CartridgeExecutionFailed {
                cap_urn: "manifest-discovery".to_string(),
                code: None,
                // An unspawnable cartridge binary is a deployment problem.
                class: crate::failure::AttributionClass::Environment,
                details: format!("cartridge {bin_path:?}: {error}"),
                arg_urn: None,
                hint: None,
            },
            NotGreeted::Failed(_) | NotGreeted::Late(_) => {
                ExecutionError::HostError(format!("cartridge {bin_path:?}: {error}"))
            }
        })?;
        CapManifest::from_advertised(&manifest)
            .map_err(|e| ExecutionError::HostError(format!("Bad manifest: {}", e)))
    }

    /// Resolve all cap URNs from the graph to unique (binary_path, cap_groups) pairs.
    ///
    /// For dev cartridges (with discovered manifests), forwards the
    /// cartridge's full `cap_groups` to the host so every cap declared
    /// in the manifest is registered — not just the DAG-edge caps.
    /// This is critical because cartridges send peer requests for caps
    /// that aren't in the DAG (e.g. candlecartridge peer-invokes
    /// modelcartridge's `download-model` cap during ML inference).
    /// Without full cap registration, the `CartridgeHostRuntime` can't
    /// route these peer requests.
    ///
    /// `adapter_urns` declared by the cartridge propagate verbatim
    /// inside the cap groups so the engine can register
    /// content-inspection adapters per cartridge once the host's
    /// RelayNotify reaches the relay.
    pub async fn resolve_cartridges(
        &self,
        cap_urns: &[&str],
    ) -> Result<Vec<HostableCartridge>, ExecutionError> {
        // The cartridges the DAG needs, each once, by entry point: in that
        // order they are attached, and the router takes the first attached
        // of equal providers.
        let mut cartridges: BTreeMap<PathBuf, HostableCartridge> = BTreeMap::new();

        for &cap_urn in cap_urns {
            for cartridge in self.find_cartridges(cap_urn).await? {
                let hostable = self.hostable(cartridge, cap_urn).await?;
                cartridges.insert(hostable.entry_point.clone(), hostable);
            }
        }

        // Also include ALL dev cartridges — they may be needed for peer request
        // routing even if they don't directly appear in the DAG.
        for dev in self.hostable_dev_cartridges().await? {
            cartridges.insert(dev.entry_point.clone(), dev);
        }

        // Every cartridge is hosted with the full cap_groups it declares —
        // adapter_urns and all — so the host advertises its caps before it
        // runs and a request for any of them starts it.
        Ok(cartridges.into_values().collect())
    }

    /// `cartridge` — a dev cartridge, or a version installed from this manager's
    /// registry, that `cap_urn` is taken from — as a host is given it: with the
    /// version directory it is installed in and every cap group it declares. An
    /// installed one's are what it said when it greeted, which is asked of it once:
    /// one installed for this run is started for that here.
    pub async fn hostable(&self, cartridge: CartridgeRef, cap_urn: &str) -> Result<HostableCartridge, ExecutionError> {
        let entry_point = cartridge.entry_point();
        if let Some(given) = self.hostable_dev_cartridges().await?.into_iter().find(|dev| dev.entry_point == entry_point) {
            return Ok(given);
        }
        let CartridgeRef::Installed(InstalledCartridge { version_dir, .. }) = &cartridge else {
            return Err(ExecutionError::HostError(format!("{} is not a dev cartridge of this run", entry_point.display())));
        };
        let here = self.here(true).await?;
        let found = here.iter().find(|found| found.version_dir() == version_dir).ok_or_else(|| {
            ExecutionError::HostError(format!("{} was installed, and is not there", version_dir.display()))
        })?;
        hostable_install(found).ok_or_else(|| {
            let refused = installed::not_used(found, cap_urn, true).expect("one that is not attached is refused");
            ExecutionError::CartridgeNotUsed(Box::new(refused))
        })
    }

    /// What provides `cap_urn` — the cap a cartridge's peer call named — by
    /// the rule a run of a cap follows for its own cartridge: a dev cartridge
    /// this manager was given, else this manager's registry. Unlike a run's
    /// own cap, which names exactly one cap ([`Self::resolve_cartridges`]
    /// matches it by equivalence), a peer call is routed: any cap that serves
    /// the request may answer it (`is_dispatchable`), and the proved ranking
    /// chooses among them ([`CapUrn::select`]), as the switch does among the
    /// masters it has.
    pub async fn peer_provider_of(&self, cap_urn: &str) -> Result<PeerSource, ExecutionError> {
        let request = CapUrn::from_string(cap_urn).map_err(|e| ExecutionError::CartridgeNotFound {
            cap_urn: format!("Invalid URN: {}: {}", cap_urn, e),
        })?;

        if let Some(dev) = self.dev_for(Need::Call(&request)).await? {
            return Ok(PeerSource::Dev(dev.entry_point().to_path_buf()));
        }

        // What nobody knows to provide it may, and is named: where nothing else
        // does, as the reason.
        let here = self.here(true).await?;
        let unknown = installed::unknown_dev(&here, Need::Call(&request));
        let nobody = |unknown: Vec<NotUsed>, otherwise: ExecutionError| match unknown.into_iter().next() {
            Some(one) => ExecutionError::CartridgeNotUsed(Box::new(one)),
            None => otherwise,
        };
        let not_found = || ExecutionError::CartridgeNotFound { cap_urn: cap_urn.to_string() };
        let Some(registry_url) = self.registry_url.as_deref() else {
            return Err(nobody(unknown, not_found()));
        };
        if let Err(not_known) = self.registry_known(cap_urn) {
            let of_registry = installed::unknown_of_registry(Some(registry_url), &here, Need::Call(&request));
            return Err(nobody(unknown.into_iter().chain(of_registry).collect(), not_known));
        }
        let mut serving = self
            .cartridge_repo
            .get_cartridges_serving(registry_url, self.channel, &request)
            .await;
        let listed: Vec<String> = serving.iter().map(|(id, _)| id.clone()).collect();
        let here = self.mended(&listed, here).await?;
        let (from, without) = installed::from_registry(&listed, Some(registry_url), &here, Need::Call(&request))
            .map_err(ExecutionError::CartridgeNotUsed)?;
        // One that is refused is passed over; of the others the ranking chooses,
        // installed or not.
        if from != FromRegistry::Nobody {
            serving.retain(|(id, _)| without.iter().all(|refused| refused.id != *id));
        }
        let caps: Vec<CapUrn> = serving.iter().map(|(_, cap)| cap.clone()).collect();
        match CapUrn::select(&caps, &request) {
            Some(chosen) => {
                self.say_without(without.into_iter().chain(unknown).collect());
                Ok(PeerSource::Registry(serving[chosen].0.clone()))
            }
            None => Err(nobody(unknown, not_found())),
        }
    }

    /// Registry suggestions for a cap URN (which cartridges provide it),
    /// resolved from the synced, signature-verified manifest — no download.
    /// What `capdag info` names as a cap's provider, and the cartridge
    /// `capdag cartridge install` installs for a cap.
    pub async fn suggestions_for_cap(
        &self,
        cap_urn: &str,
    ) -> Vec<crate::bifaci::cartridge_repo::CartridgeSuggestion> {
        self.cartridge_repo.get_suggestions_for_cap(cap_urn).await
    }

    /// The synced registry's entry for a cartridge id in this manager's
    /// channel, if any. `capdag cartridge install` asks it whether a name is a
    /// cartridge id rather than a cap alias.
    pub async fn registry_cartridge(
        &self,
        cartridge_id: &str,
    ) -> Option<crate::bifaci::cartridge_repo::CartridgeInfo> {
        let registry_url = self.registry_url.as_deref()?;
        self.cartridge_repo
            .get_cartridge(registry_url, self.channel, cartridge_id)
            .await
    }

    /// The ids of the synced registry's cartridges in this manager's channel,
    /// sorted. `capdag cartridge install` looks among them for the one a
    /// mistyped id was meant to be.
    pub async fn registry_cartridge_ids(&self) -> Vec<String> {
        let Some(registry_url) = self.registry_url.as_deref() else {
            return Vec::new();
        };
        self.cartridge_repo.get_cartridge_ids(registry_url, self.channel).await
    }

    /// Whether what the registry lists is known, to look for what provides
    /// `cap_urn` in: online, the manifest the sync verified; with no network,
    /// the one kept on this machine. With no network and none kept, nothing
    /// installed from the registry can be verified, and the refusal says so.
    fn registry_known(&self, cap_urn: &str) -> Result<(), ExecutionError> {
        if !self.without_network() || self.held {
            return Ok(());
        }
        let registry = self.registry_url.as_deref().unwrap_or("the registry");
        Err(ExecutionError::CartridgeOffline {
            reason: format!(
                "no cartridge on this machine is known to provide {cap_urn}: no manifest of {registry} is kept here, \
                 and {}",
                self.why_not_asked()
            ),
            hint: self
                .without_network_state()
                .remedy()
                .hint()
                .expect("a registry not asked has a remedy")
                .to_string(),
        })
    }

    /// The cartridges that provide a cap URN: a dev cartridge this manager
    /// was given, else its registry's. Of the registry's, the one that
    /// provides it, installed when it is not; of several, every one that is
    /// installed, each to be attached so the router chooses among them for
    /// every call. Several and none installed is refused, naming them:
    /// which to install is the person's to say.
    async fn find_cartridges(&self, cap_urn: &str) -> Result<Vec<CartridgeRef>, ExecutionError> {
        let requested_urn =
            CapUrn::from_string(cap_urn).map_err(|e| ExecutionError::CartridgeNotFound {
                cap_urn: format!("Invalid URN: {}: {}", cap_urn, e),
            })?;

        // This is RESOLUTION, not dispatch: `requested_urn` is a fully-resolved,
        // concrete cap (an alias resolved to exactly one cap URN), and we must
        // run the cartridge that implements THAT cap — never silently substitute
        // a merely-dispatchable one. So we match with `is_equivalent` (symmetric
        // exact match), the SAME relation the registry path uses in
        // `get_suggestions_for_cap`. Using the looser `is_dispatchable` here
        // would let a dev cartridge declaring a more-general cap short-circuit
        // the exact cap the alias named. See ../docs/07-dispatch.md,
        // "Resolution vs. dispatch: which predicate?".
        let need = Need::Cap(&requested_urn);
        if let Some(dev) = self.dev_for(need).await? {
            return Ok(vec![dev]);
        }

        // Else the registry's: the one cartridge that provides it, installed
        // when it is not; or, of several, every one installed.
        let here = self.here(true).await?;
        let unknown = installed::unknown_dev(&here, need);
        let nobody = |unknown: Vec<NotUsed>, otherwise: ExecutionError| match unknown.into_iter().next() {
            Some(one) => ExecutionError::CartridgeNotUsed(Box::new(one)),
            None => otherwise,
        };
        if self.registry_url.is_some() {
            if let Err(not_known) = self.registry_known(cap_urn) {
                let of_registry = installed::unknown_of_registry(self.registry_url.as_deref(), &here, need);
                return Err(nobody(unknown.into_iter().chain(of_registry).collect(), not_known));
            }
        }
        let suggestions = self.cartridge_repo.get_suggestions_for_cap(cap_urn).await;
        let listed: Vec<String> = suggestions.into_iter().map(|suggestion| suggestion.cartridge_id).collect();
        if listed.is_empty() {
            return Err(nobody(unknown, ExecutionError::CartridgeNotFound { cap_urn: cap_urn.to_string() }));
        }
        let here = self.mended(&listed, here).await?;
        let (from, without) = installed::from_registry(&listed, self.registry_url.as_deref(), &here, need)
            .map_err(ExecutionError::CartridgeNotUsed)?;
        let not_chosen = |mut providers: Vec<String>| {
            providers.sort();
            ExecutionError::CartridgeNotChosen { cap_urn: cap_urn.to_string(), providers }
        };
        let takes = match from {
            FromRegistry::Installed(ids) => ids,
            // The person chose the one that is installed: it is brought up
            // to date, and nothing is asked again.
            FromRegistry::Outdated(ids) if ids.len() == 1 => ids,
            FromRegistry::Outdated(ids) => return Err(not_chosen(ids)),
            FromRegistry::Nobody if listed.len() == 1 => listed,
            FromRegistry::Nobody => return Err(not_chosen(listed)),
        };
        self.say_without(without.into_iter().chain(unknown).collect());
        let mut found = Vec::with_capacity(takes.len());
        for id in &takes {
            found.push(CartridgeRef::Installed(self.installed_cartridge(id).await?));
        }
        Ok(found)
    }

    /// Whether the files of the installed cartridge `cartridge_id` are what the registry
    /// published, by its signed manifest. Nothing is fetched or changed.
    pub async fn is_as_published(&self, cartridge_id: &str) -> Result<bool, ExecutionError> {
        Ok(match self.installed(cartridge_id).await? {
            Some(Installed::Runs(installed)) => self.verify_cartridge_integrity(cartridge_id, &installed).await.is_ok(),
            Some(Installed::NeedsUpdate(_)) | None => false,
        })
    }

    /// The installed cartridges, `here`, once those of `listed` that did not answer when
    /// they were started are held to the registry's signed manifest: one whose files are
    /// not what was published is fetched again, as it is before any use, and may then
    /// answer. One that cannot be brought is as it was.
    async fn mended(
        &self,
        listed: &[String],
        here: Arc<Vec<DiscoveredCartridge>>,
    ) -> Result<Arc<Vec<DiscoveredCartridge>>, ExecutionError> {
        for id in installed::silent_of_registry(listed, self.registry_url.as_deref(), &here) {
            match self.brought(&id).await {
                Err(stopped) if stopped.is_not_fetched() => return Err(stopped),
                Err(error) => tracing::info!(cartridge = %id, %error, "a cartridge that did not answer could not be verified"),
                Ok(_) => {}
            }
        }
        self.here(true).await
    }

    /// What this host makes of cartridge `cartridge_id` as it is installed from
    /// this manager's registry, or `None` when no version is.
    /// Nothing is verified, downloaded or replaced: what is installed is only
    /// looked at.
    async fn installed(&self, cartridge_id: &str) -> Result<Option<Installed>, ExecutionError> {
        let (registry_url, charter) = self.registry_charter(cartridge_id).await?;
        let folder = crate::bifaci::charter::RegistryFolder::Chartered(charter);
        let name_dir = self
            .cartridge_dir
            .join(folder.slug())
            .join(format!("v{}", crate::CARTRIDGE_REGISTRY_VERSION))
            .join(self.channel.as_str())
            .join(cartridge_id);
        self.installed_version(cartridge_id, &name_dir, &folder, &registry_url).await
    }

    /// The entry point of cartridge `cartridge_id`'s installed version
    /// ([`Self::installed_cartridge`]).
    pub async fn get_cartridge_path(&self, cartridge_id: &str) -> Result<PathBuf, ExecutionError> {
        Ok(self.installed_cartridge(cartridge_id).await?.entry_point)
    }

    /// The installed version of cartridge `cartridge_id` from this manager's
    /// registry, installed first when none is, or when those there are built
    /// for other fabric manifests alone: it is then brought up to date. It is held while
    /// this manager lives, so no other host removes it from under a run.
    pub async fn installed_cartridge(&self, cartridge_id: &str) -> Result<InstalledCartridge, ExecutionError> {
        let installed = self.brought(cartridge_id).await?;
        let mut holding = self.holding.lock().expect("the versions this manager holds");
        if !holding.contains_key(&installed.version_dir) {
            let held = crate::cartridge_versions::hold(&installed.version_dir)?;
            holding.insert(installed.version_dir.clone(), held);
        }
        Ok(installed)
    }

    /// [`Self::installed_cartridge`], before it is held. An installed version is
    /// verified against the registry's signed manifest before it is
    /// answered; one that fails is removed and installed again. With no
    /// network, nothing is installed or removed ([`Self::installed_offline`]).
    async fn brought(&self, cartridge_id: &str) -> Result<InstalledCartridge, ExecutionError> {
        if self.without_network() {
            return self.installed_offline(cartridge_id).await;
        }
        // Look for an existing installed cartridge in the registry-partitioned,
        // version-partitioned, channel-partitioned versioned layout:
        // `{cartridge_dir}/{slug}/v{cartridge_registry_version}/{channel}/{cartridge_id}/{version}/cartridge.json`.
        // The orchestrator's manager is bound to a single registry — that's
        // the registry it just fetched the manifest from, so the folder it
        // walks is that registry's charter slug.
        let (registry_url, charter) = self.registry_charter(cartridge_id).await?;
        let folder = crate::bifaci::charter::RegistryFolder::Chartered(charter);
        let name_dir = self
            .cartridge_dir
            .join(folder.slug())
            .join(format!("v{}", crate::CARTRIDGE_REGISTRY_VERSION))
            .join(self.channel.as_str())
            .join(cartridge_id);
        let mut updates = None;
        if name_dir.is_dir() {
            let there = self.installed_version(cartridge_id, &name_dir, &folder, &registry_url).await?;
            if let Some(Installed::NeedsUpdate(former)) = &there {
                self.has_update(&registry_url, cartridge_id, former).await?;
                updates = Some(former.clone());
            }
            if let Some(Installed::Runs(installed)) = there {
                // Re-verify the installed binary against the registry's
                // signed manifest on every use — a post-install tamper of
                // the on-disk executable must never run. A FAILED
                // verification is not a dead end, though: whether the local
                // bytes rotted or the registry re-published this version
                // with new bytes (staging does, via --overwrite), the
                // remedy is identical and fully gated — discard the stale
                // install and re-download through the same
                // sha256+size+signature pipeline. Only a fresh download
                // that ALSO fails verification is terminal (the registry
                // itself is inconsistent).
                match self
                    .verify_cartridge_integrity(cartridge_id, &installed)
                    .await
                {
                    Ok(()) => return Ok(installed),
                    Err(e) => {
                        tracing::warn!(
                            cartridge_id,
                            entry_point = %installed.entry_point.display(),
                            error = %e,
                            "installed cartridge failed integrity verification against the \
                             current signed manifest — discarding the stale install and \
                             re-downloading (every byte re-verifies before it can run)"
                        );
                        if let Err(rm) = fs::remove_dir_all(&installed.version_dir) {
                            // If the stale install cannot even be removed,
                            // the original verification failure stands —
                            // never run unverified bytes.
                            tracing::error!(
                                version_dir = %installed.version_dir.display(),
                                error = %rm,
                                "failed to remove stale cartridge install"
                            );
                            return Err(e);
                        }
                        self.installs_changed().await;
                    }
                }
            }
        }

        let brought = self.downloads.unless_stopped(cartridge_id, self.download_cartridge(cartridge_id, updates)).await;
        self.installs_changed().await;
        brought
    }

    /// Refused when the registry holds no build of `cartridge_id` for this host,
    /// which is installed as `former`: there is nothing to update it with.
    async fn has_update(&self, registry_url: &str, cartridge_id: &str, former: &Former) -> Result<(), ExecutionError> {
        let listed = self.cartridge_repo.get_cartridge(registry_url, self.channel, cartridge_id).await;
        let held = listed.is_some_and(|info| {
            info.resolve_for_host(
                &detect_platform(),
                self.fabric_manifest_version,
                crate::bifaci::cartridge_repo::InstallFrom::Binary,
            )
            .resolved_version
            .is_some()
        });
        if held {
            return Ok(());
        }
        Err(ExecutionError::CartridgeNotUpdated {
            reason: format!(
                "{cartridge_id} {} was installed for {}, and {} has no version of it for this one yet; what is installed \
                 was left as it is",
                former.version,
                if former.for_newer_host { "a newer capdag" } else { "an earlier capdag" },
                registry_host(registry_url),
            ),
            hint: format!("once there is one: capdag cartridge install {cartridge_id}"),
        })
    }

    /// The installed version of cartridge `cartridge_id`, with no network:
    /// verified against the registry's manifest kept on this machine — the
    /// entry of the installed version itself, its binary and every library
    /// its build loads, each by sha256, size and signature under a release
    /// key that manifest authorizes. Nothing is downloaded or removed.
    ///
    /// Refused, saying why and what brings it once connected: when no
    /// manifest of the registry is kept, when no version is installed, when
    /// the kept manifest does not list the installed version or lists no
    /// build of it for this platform. An installed version whose files do not
    /// verify is [`ExecutionError::CartridgeRefused`]: what replaces it is the
    /// registry's.
    async fn installed_offline(&self, cartridge_id: &str) -> Result<InstalledCartridge, ExecutionError> {
        let registry_url = self.registry_url_required(cartridge_id)?.to_string();
        let install = format!("capdag cartridge install {cartridge_id}");
        let refused = |reason: String| ExecutionError::CartridgeOffline { reason, hint: self.when_connected(&install) };
        if !self.held {
            return Err(refused(format!(
                "{cartridge_id} cannot be verified: no manifest of {registry_url} is kept on this machine, and {}",
                self.why_not_asked()
            )));
        }
        let installed = match self.installed(cartridge_id).await? {
            Some(Installed::Runs(installed)) => installed,
            Some(Installed::NeedsUpdate(former)) => {
                return Err(refused(format!(
                    "{cartridge_id} {} needs an update for this capdag, and {}",
                    former.version,
                    self.why_not_asked()
                )))
            }
            None => {
                return Err(refused(format!(
                    "{cartridge_id} is not installed on this machine, and {}",
                    self.why_not_asked()
                )))
            }
        };
        let version = installed
            .version_dir
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| {
                ExecutionError::HostError(format!(
                    "the installed {cartridge_id} is in {}, which names no version",
                    installed.version_dir.display()
                ))
            })?
            .to_string();
        let info = self.cartridge_repo.get_cartridge(&registry_url, self.channel, cartridge_id).await;
        let Some(listed) = info.as_ref().and_then(|info| info.versions.get(&version)) else {
            return Err(refused(format!(
                "{cartridge_id} {version} is not listed by the manifest {registry_url} last gave"
            )));
        };
        let platform = detect_platform();
        let build = listed.builds.iter().find(|build| build.platform == platform);
        let Some(binary) = build.and_then(|build| build.binary.as_ref()) else {
            return Err(refused(format!(
                "{cartridge_id} {version} has no signed binary for {platform} in the manifest {registry_url} last gave"
            )));
        };
        let artifacts =
            Artifact::of_build(cartridge_id, binary, &build.expect("the binary is the build's").libraries);
        let release_keys = self.release_keys(&registry_url, cartridge_id).await?;
        for artifact in &artifacts {
            let path = installed.version_dir.join(&artifact.installed_as);
            let verified = artifact.verify(&release_keys, &registry_url, &path);
            if let Err(reason) = verified.map_err(|e| {
                format!(
                    "its {} at {} failed verification against the manifest {registry_url} last gave: {e}",
                    artifact.what,
                    path.display()
                )
            }) {
                return Err(ExecutionError::CartridgeRefused {
                    cartridge_id: cartridge_id.to_string(),
                    version_dir: installed.version_dir.clone(),
                    reason,
                });
            }
        }
        Ok(installed)
    }

    /// A cartridge's installed version, or `None` when no version is
    /// installed. `folder` is the registry folder the caller reached
    /// through (the one `self.registry_url`'s charter names), and `name_dir` the
    /// cartridge's folder in it.
    ///
    /// The installed version, and whether its files are as they should be, is what
    /// the look at the installed cartridges says. Where there are versions for other
    /// fabric manifests alone, the cartridge needs an update. One that is refused for
    /// its files is refused here too, naming it and why: it is not run, and it is not
    /// quietly installed over, since the person decides to replace it. What it did
    /// when it was started is no matter here; nothing is started.
    async fn installed_version(
        &self,
        cartridge_id: &str,
        name_dir: &Path,
        folder: &crate::bifaci::charter::RegistryFolder,
        registry_url: &str,
    ) -> Result<Option<Installed>, ExecutionError> {
        use crate::cartridge_versions::{held_version, version_of, HeldVersion};

        if !name_dir.is_dir() {
            return Ok(None);
        }
        let of_it = |here: Arc<Vec<DiscoveredCartridge>>| {
            here.iter().find(|found| found.version_dir().parent() == Some(name_dir)).cloned()
        };
        let mut found = of_it(self.here(false).await?);
        if found.is_none() {
            // Another process may have installed it since.
            self.installs_changed().await;
            found = of_it(self.here(false).await?);
        }
        let Some(found) = found else { return Ok(None) };
        let version_dir = found.version_dir().to_path_buf();
        let refused = |reason: String| ExecutionError::CartridgeRefused {
            cartridge_id: cartridge_id.to_string(),
            version_dir: version_dir.clone(),
            reason,
        };
        if found.needs_update() {
            let built_for = match held_version(&version_dirs_in(name_dir)?, folder, self.fabric_manifest_version) {
                Some(HeldVersion::OtherManifest { built_for, .. }) => built_for,
                _ => return Err(refused("it was changed while it was looked at".to_string())),
            };
            return Ok(Some(Installed::NeedsUpdate(Former {
                version: version_of(&version_dir),
                for_newer_host: built_for > self.fabric_manifest_version,
            })));
        }
        match &found {
            DiscoveredCartridge::Incompatible { error, .. } if !installed::is_of_its_start(error) => {
                return Err(refused(error.message.clone()));
            }
            // Three-place rule: cartridge.json's registry_url must be the
            // registry this manager installs from. Discovery proves only
            // folder ⇔ json; this proves json ⇔ manager.
            _ if found.address().registry_url.as_deref() != Some(registry_url) => {
                return Err(refused(format!(
                    "its cartridge.json records the registry {:?}, and this host installs from '{registry_url}'",
                    found.address().registry_url
                )));
            }
            _ => {}
        }
        let cj = crate::bifaci::cartridge_json::CartridgeJson::read_from_dir(&version_dir, folder)
            .map_err(|e| refused(e.to_string()))?;
        Ok(Some(Installed::Runs(InstalledCartridge { entry_point: cj.resolve_entry_point(&version_dir), version_dir })))
    }

    /// Remove the versions in `name_dir` that this host's own build, now
    /// installed, replaces: those built for an earlier fabric manifest, that no
    /// host uses. What was removed, and how much it gave back. One that cannot
    /// be removed stays, and the next update takes it: the cartridge is up to
    /// date either way.
    fn remove_replaced(
        &self,
        name_dir: &Path,
        folder: &crate::bifaci::charter::RegistryFolder,
    ) -> Vec<crate::cartridge_versions::RemovedVersion> {
        use crate::cartridge_versions::{finish_removals, remove_version, replaced_versions};
        finish_removals(&self.cartridge_dir);
        let there = match version_dirs_in(name_dir) {
            Ok(there) => there,
            Err(error) => {
                tracing::warn!(folder = %name_dir.display(), %error, "the versions an update replaces could not be read");
                return Vec::new();
            }
        };
        replaced_versions(&there, folder, self.fabric_manifest_version)
            .into_iter()
            .filter_map(|dir| match remove_version(&self.cartridge_dir, &dir) {
                Ok(removed) => removed,
                Err(error) => {
                    tracing::warn!(version = %dir.display(), %error, "a version an update replaces could not be removed");
                    None
                }
            })
            .collect()
    }

    /// Clear `version_dir` for this host's own build of the same version: a
    /// registry may hold builds for two fabric manifests under one version. An
    /// earlier host's is removed, as an update removes it; one that is in use, or
    /// a newer host's, is not, and this host's own then has no place.
    fn make_way(
        &self,
        version_dir: &Path,
        folder: &crate::bifaci::charter::RegistryFolder,
    ) -> Result<Option<crate::cartridge_versions::RemovedVersion>, ExecutionError> {
        use crate::cartridge_versions::{remove_version, replaced_versions};
        if !version_dir.exists() {
            return Ok(None);
        }
        let there = version_dir.to_path_buf();
        if !replaced_versions(std::slice::from_ref(&there), folder, self.fabric_manifest_version).is_empty() {
            if let Some(removed) = remove_version(&self.cartridge_dir, version_dir)? {
                return Ok(Some(removed));
            }
        }
        Err(ExecutionError::CartridgeDownloadFailed(format!(
            "{} is another capdag's, and an installed version is never written over while it is used",
            version_dir.display()
        )))
    }

    /// The build of a cartridge this host installs, and its signed
    /// artifacts: its pure binary and the libraries it loads. The build is
    /// the one [`crate::bifaci::cartridge_repo::CartridgeInfo::resolve_for_host`]
    /// resolves: of the newest version holding a build for this platform,
    /// recorded at this host's fabric manifest version, that publishes a
    /// signed binary. A host admits a cartridge only at its own fabric
    /// manifest version, so a build recorded at another one is never
    /// installed: when no version holds one, this is a hard error naming the
    /// manifests the platform's builds are for. There is NO installer
    /// fallback: the pure binary is the only artifact this execution path
    /// runs.
    async fn registry_artifacts(
        &self,
        registry_url: &str,
        cartridge_id: &str,
    ) -> Result<(RegistryBuild, Vec<Artifact>), ExecutionError> {
        use crate::bifaci::cartridge_repo::InstallFrom;
        let cartridge_info = self
            .cartridge_repo
            .get_cartridge(registry_url, self.channel, cartridge_id)
            .await
            .ok_or_else(|| ExecutionError::CartridgeNotFound {
                cap_urn: format!(
                    "Cartridge {} not found in {} registry",
                    cartridge_id, self.channel
                ),
            })?;

        let platform = detect_platform();
        let resolution =
            cartridge_info.resolve_for_host(&platform, self.fabric_manifest_version, InstallFrom::Binary);
        let (Some(version), Some(build)) = (resolution.resolved_version, resolution.resolved_build) else {
            // A build for this host that ships only installer packages is
            // named as such: this path installs the signed pure binary alone.
            let packaged = cartridge_info.resolve_for_host(
                &platform,
                self.fabric_manifest_version,
                InstallFrom::Package,
            );
            if let Some(version) = packaged.resolved_version {
                return Err(ExecutionError::CartridgeDownloadFailed(format!(
                    "Cartridge {cartridge_id} v{version} for '{platform}' publishes no signed \
                     pure-binary artifact — refusing installer fallback."
                )));
            }
            let reason = resolution.reason.unwrap_or_else(|| {
                panic!("BUG: a resolution that installs nothing carries a reason, for {cartridge_id}")
            });
            return Err(ExecutionError::CartridgeDownloadFailed(format!(
                "{reason}. The capdag CLI installs a build's signed pure binary, built for this \
                 host's fabric manifest {}.",
                self.fabric_manifest_version
            )));
        };
        let built_for = build.fabric_manifest_version.ok_or_else(|| {
            ExecutionError::CartridgeDownloadFailed(format!(
                "Cartridge {cartridge_id} v{version} for '{platform}' records no fabric manifest"
            ))
        })?;
        if built_for != self.fabric_manifest_version {
            return Err(ExecutionError::CartridgeDownloadFailed(format!(
                "Cartridge {cartridge_id} v{version} for '{platform}' was built for fabric \
                 manifest {built_for}, and this host reads {}",
                self.fabric_manifest_version
            )));
        }
        let binary = build.binary.as_ref().ok_or_else(|| {
            ExecutionError::CartridgeDownloadFailed(format!(
                "Cartridge {cartridge_id} v{version} for '{platform}' publishes no signed \
                 pure-binary artifact — refusing installer fallback."
            ))
        })?;
        let artifacts = Artifact::of_build(cartridge_id, binary, &build.libraries);
        Ok((RegistryBuild { version, fabric_manifest_version: built_for }, artifacts))
    }

    /// The release keys a download from `registry_url` is verified under:
    /// those the registry's chain-verified certificate list authorizes. The
    /// list is populated by the verified sidecar at sync; empty means the sync
    /// didn't verify, which init() already turns into a hard error, so this is
    /// a defense-in-depth check with its own message.
    async fn release_keys(
        &self,
        registry_url: &str,
        cartridge_id: &str,
    ) -> Result<Vec<(String, String)>, ExecutionError> {
        // Trust must exist for any registry operation.
        self.trust_required(cartridge_id)?;
        let release_keys = self.cartridge_repo.verified_release_keys(registry_url).await;
        if release_keys.is_empty() {
            return Err(ExecutionError::CartridgeDownloadFailed(format!(
                "SECURITY: no certificate-authorized release keys for registry '{}' — the \
                 manifest signature sidecar was never verified; refusing to trust {}'s \
                 signatures",
                registry_url, cartridge_id
            )));
        }
        Ok(release_keys)
    }

    /// Re-verify an INSTALLED cartridge against the registry's signed
    /// manifest: recompute the sha256 of the on-disk executable and of every
    /// library its build loads, and check each one's signature chain. Runs on
    /// every reuse of an installed registry cartridge — a post-install tamper
    /// of anything it loads must never execute.
    async fn verify_cartridge_integrity(
        &self,
        cartridge_id: &str,
        installed: &InstalledCartridge,
    ) -> Result<(), ExecutionError> {
        let registry_url = self.registry_url_required(cartridge_id)?.to_string();
        let (_build, artifacts) = self.registry_artifacts(&registry_url, cartridge_id).await?;
        let release_keys = self.release_keys(&registry_url, cartridge_id).await?;
        // An installed artifact that cannot be read, or does not verify, is a
        // deployment problem — Environment.
        let failed = |details: String| ExecutionError::CartridgeExecutionFailed {
            cap_urn: cartridge_id.to_string(),
            code: None,
            class: crate::failure::AttributionClass::Environment,
            details,
            arg_urn: None,
            hint: None,
        };
        for artifact in &artifacts {
            let path = installed.version_dir.join(&artifact.installed_as);
            artifact.verify(&release_keys, &registry_url, &path).map_err(|e| {
                failed(format!(
                    "installed {} at {:?} failed integrity verification: {}",
                    artifact.what, path, e
                ))
            })?;
        }
        Ok(())
    }

    /// Download a cartridge's signed PURE-BINARY artifact, and every library
    /// its build loads, from the registry and install them into the versioned
    /// directory layout:
    /// `{cartridge_dir}/{slug}/v{N}/{channel}/{id}/{version}/cartridge.json + binary + libraries`.
    ///
    /// Each artifact is written, as it comes, to a staging folder no host
    /// scans, and must pass sha256, size, and the minisign signature under
    /// a certificate-authorized release key (chain: baked roots → release-key
    /// certificate from the verified manifest sidecar → artifact signature)
    /// there. The staging folder is renamed to the version's folder once every
    /// artifact has passed and the `cartridge.json` is there: a download that
    /// fails or is dropped leaves nothing, and no host ever sees part of a
    /// version, or a byte that was not verified. Installer packages are never a
    /// fallback.
    ///
    /// Where it brings the cartridge up to date (`updates`), the versions for
    /// earlier fabric manifests are removed once this one is in its place, and
    /// never before: a download that fails or is stopped leaves them.
    async fn download_cartridge(
        &self,
        cartridge_id: &str,
        updates: Option<Former>,
    ) -> Result<InstalledCartridge, ExecutionError> {
        let registry_url = self.registry_url_required(cartridge_id)?.to_string();
        let release_keys = self.release_keys(&registry_url, cartridge_id).await?;
        let (resolved, artifacts) = self.registry_artifacts(&registry_url, cartridge_id).await?;

        // A hidden folder at the top of the cartridges root, named for this
        // process: no host scans it (each scans `{slug}/v{N}/{channel}`), and
        // two processes installing at once never share it.
        let staging = Staging::new(
            self.cartridge_dir
                .join(format!(".download-{}-{}", cartridge_id, std::process::id())),
        )?;
        let mut telling = Telling {
            downloads: &self.downloads,
            at: CartridgeDownload {
                cartridge: cartridge_id.to_string(),
                version: resolved.version.clone(),
                state: DownloadState::Started,
                bytes: 0,
                of: Some(artifacts.iter().map(|artifact| artifact.size).sum()),
                updates,
                removed: Vec::new(),
            },
        };
        telling.is(DownloadState::Started);
        for artifact in &artifacts {
            let path = staging.path.join(&artifact.installed_as);
            let before = telling.at.bytes;
            {
                // Said often enough to be followed, not for every piece.
                let last = std::sync::Mutex::new(std::time::Instant::now());
                let at = telling.at.clone();
                let came = |bytes: u64| {
                    let mut last = last.lock().expect("when it was last said");
                    if last.elapsed() >= std::time::Duration::from_millis(100) {
                        *last = std::time::Instant::now();
                        self.downloads.say(DownloadNews::Cartridge(CartridgeDownload {
                            state: DownloadState::Coming,
                            bytes: before + bytes,
                            ..at.clone()
                        }));
                    }
                };
                fetch_artifact(&self.cartridge_repo, artifact, &path, &came).await?;
            }
            telling.at.bytes = before + artifact.size;
            telling.is(DownloadState::Checking);
            // Checked off the async threads: it takes seconds for a large
            // artifact, and a stop is heard meanwhile.
            let (checked, keys, registry) = (artifact.clone(), release_keys.clone(), registry_url.clone());
            tokio::task::spawn_blocking(move || {
                checked.verify(&keys, &registry, &path)?;
                checked.permit(&path).map_err(|e| format!("the {} could not be made ready to run: {e}", checked.what))
            })
            .await
            .map_err(|e| ExecutionError::HostError(format!("checking the {} ended unexpectedly: {e}", artifact.what)))?
            .map_err(ExecutionError::CartridgeDownloadFailed)?;
        }

        // Write cartridge.json. `registry_url` is verbatim the manager's
        // registry's anchor; the cartridge was downloaded from there, so the
        // charter rule (folder ⇔ provenance ⇔ HELLO) is satisfied by
        // construction. sha/size describe the BINARY artifact.
        let binary = &artifacts[0];
        let cj = crate::CartridgeJson {
            name: cartridge_id.to_string(),
            version: resolved.version.clone(),
            channel: self.channel,
            registry_url: Some(registry_url.clone()),
            entry: binary.installed_as.clone(),
            installed_at: crate::bifaci::cartridge_json::install_timestamp_now(),
            installed_from: Some(crate::CartridgeInstallSource::Registry),
            // Provenance records the URL the publisher committed to, not the
            // content-keyed fetch URL.
            source_url: binary.url.clone(),
            package_sha256: binary.sha256.clone(),
            package_size: binary.size,
            // The manifest the build records it was built for, never this
            // host's own: what is installed says what it is.
            fabric_manifest_version: resolved.fabric_manifest_version,
            interpreter: None,
        };
        cj.write_to_dir(&staging.path).map_err(|e| {
            ExecutionError::CartridgeDownloadFailed(format!(
                "Failed to write cartridge.json: {}",
                e
            ))
        })?;

        // Registry-partitioned, version-partitioned, channel-partitioned
        // layout. The orchestrator only ever installs from its own configured
        // registry, into the folder its charter names — and stores the charter
        // there, so the folder proves itself to every host that scans it.
        let (_, charter) = self.registry_charter(cartridge_id).await?;
        let registry_root = self.cartridge_dir.join(&charter.charter.slug);
        mg_srel::store(&charter, &registry_root).map_err(|e| {
            ExecutionError::CartridgeDownloadFailed(format!(
                "Failed to store the charter of {} in {}: {}",
                registry_url,
                registry_root.display(),
                e
            ))
        })?;
        let name_dir = registry_root
            .join(format!("v{}", crate::CARTRIDGE_REGISTRY_VERSION))
            .join(self.channel.as_str())
            .join(cartridge_id);
        fs::create_dir_all(&name_dir)?;
        let version_dir = name_dir.join(&resolved.version);
        let entry_point = version_dir.join(&binary.installed_as);
        let folder = crate::bifaci::charter::RegistryFolder::Chartered(charter);
        telling.at.removed.extend(self.make_way(&version_dir, &folder)?);
        staging.place(&version_dir)?;
        telling.at.removed.extend(self.remove_replaced(&name_dir, &folder));
        telling.is(DownloadState::Installed);
        Ok(InstalledCartridge { version_dir, entry_point })
    }
}

/// The version directories of a cartridge's folder.
fn version_dirs_in(name_dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut version_dirs: Vec<PathBuf> = Vec::new();
    for entry in fs::read_dir(name_dir)? {
        let path = entry?.path();
        if path.is_dir() {
            version_dirs.push(path);
        }
    }
    Ok(version_dirs)
}

/// The registry build a host installs: its version, and the fabric manifest
/// version the build records it was built for.
#[derive(Debug, Clone)]
struct RegistryBuild {
    version: String,
    fabric_manifest_version: u32,
}

/// One signed artifact of a registry build, as its manifest describes it: the
/// cartridge's pure binary, or a library the binary loads. Each is installed
/// in the version's folder under its own name.
#[derive(Debug, Clone)]
struct Artifact {
    /// What it is, for messages: the cartridge, or one of its libraries.
    what: String,
    /// The file name it is installed under.
    installed_as: String,
    /// Whether it is the executable the cartridge is started as.
    executable: bool,
    url: String,
    sha256: String,
    size: u64,
    signature: String,
}

impl Artifact {
    /// The build's binary first, then its libraries in the manifest's order.
    fn of_build(
        cartridge_id: &str,
        binary: &crate::bifaci::cartridge_repo::CartridgeBinaryInfo,
        libraries: &[crate::bifaci::cartridge_repo::CartridgeLibraryInfo],
    ) -> Vec<Artifact> {
        let mut artifacts = vec![Artifact {
            what: format!("binary of {cartridge_id}"),
            installed_as: platform_binary_name(cartridge_id),
            executable: true,
            url: binary.url.clone(),
            sha256: binary.sha256.clone(),
            size: binary.size,
            signature: binary.signature.clone(),
        }];
        artifacts.extend(libraries.iter().map(|library| Artifact {
            what: format!("library {} of {cartridge_id}", library.name),
            installed_as: library.name.clone(),
            executable: false,
            url: library.url.clone(),
            sha256: library.sha256.clone(),
            size: library.size,
            signature: library.signature.clone(),
        }));
        artifacts
    }

    /// Verify the file at `path` against this artifact's manifest entry: size,
    /// sha256, and the minisign signature under one of `release_keys`. The file
    /// is read once, in pieces, and never held whole, whatever its size. Every
    /// failure is a hard, named error. The one place that decides whether a
    /// file of a registry's cartridge is trusted: what was just fetched, and
    /// what is installed, before every run.
    fn verify(
        &self,
        release_keys: &[(String, String)],
        registry_url: &str,
        path: &Path,
    ) -> Result<(), String> {
        let unread = |e: std::io::Error| format!("it could not be read: {e}");
        let file = fs::File::open(path).map_err(unread)?;
        let (sha256, size, signed) = read_beside_sha256(file, |bytes| self.signed(release_keys, bytes)).map_err(unread)?;
        if sha256 != self.sha256 {
            return Err(format!(
                "SECURITY: SHA256 mismatch for the {}!\n  Expected: {}\n  Computed: {}",
                self.what, self.sha256, sha256
            ));
        }
        if size != self.size {
            return Err(format!(
                "SECURITY: size mismatch for the {} (manifest says {} bytes, got {})",
                self.what, self.size, size
            ));
        }
        signed.map_err(|refused| {
            format!(
                "SECURITY: the signature of the {} does not verify under any of the {} \
                 certificate-authorized release key(s) of registry '{}': {}",
                self.what,
                release_keys.len(),
                registry_url,
                refused
            )
        })
    }

    /// Whether what `bytes` gives is signed under one of `release_keys`, with
    /// the last key's refusal when it is under none. A signature names its key,
    /// and one another key made is refused before anything is read, so only
    /// the key it names reads `bytes`.
    fn signed(
        &self,
        release_keys: &[(String, String)],
        bytes: &mut dyn std::io::Read,
    ) -> std::io::Result<Result<(), mg_srel::SignatureError>> {
        let mut refused = None;
        for (_key_id, pubkey) in release_keys {
            match mg_srel::verify_minisign_reader(pubkey, &self.signature, &mut *bytes) {
                Ok(()) => return Ok(Ok(())),
                Err(mg_srel::ReaderSignatureError::Read(e)) => return Err(e),
                Err(mg_srel::ReaderSignatureError::Signature(e)) => refused = Some(e),
            }
        }
        Ok(Err(refused.expect("the caller holds a non-empty key list")))
    }

    /// Give the verified file at `path` its permissions: the binary is made
    /// executable.
    fn permit(&self, path: &Path) -> std::io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = if self.executable { 0o755 } else { 0o644 };
            fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
        }
        #[cfg(not(unix))]
        let _ = path;
        Ok(())
    }
}

/// How many pieces of a file wait for its sha256 at most: with the piece each
/// side holds, all of a file that is in memory while it is checked.
const PIECES_AHEAD: usize = 4;

/// Read `file` once, to its end, giving `check` its bytes and making their
/// sha256 from the same pieces on a thread beside it: a check that is itself a
/// sum of the bytes takes about as long as the slower of the two. What `check`
/// leaves unread is read after it. Answers the sha256 in hex, the number of
/// bytes, and what `check` said; a read that fails, for `check` or after it,
/// is the error.
fn read_beside_sha256<T>(
    file: impl std::io::Read,
    check: impl FnOnce(&mut dyn std::io::Read) -> std::io::Result<T>,
) -> std::io::Result<(String, u64, T)> {
    use sha2::{Digest, Sha256};

    struct Handing<R> {
        file: R,
        size: u64,
        pieces: std::sync::mpsc::SyncSender<Vec<u8>>,
    }
    impl<R: std::io::Read> std::io::Read for Handing<R> {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            let read = self.file.read(buffer)?;
            if read > 0 {
                self.size += read as u64;
                self.pieces.send(buffer[..read].to_vec()).expect("the sha256 takes every piece");
            }
            Ok(read)
        }
    }

    std::thread::scope(|scope| {
        let (pieces, taken) = std::sync::mpsc::sync_channel::<Vec<u8>>(PIECES_AHEAD);
        let sha256 = scope.spawn(move || {
            let mut sha256 = Sha256::new();
            for piece in taken {
                sha256.update(&piece);
            }
            format!("{:x}", sha256.finalize())
        });
        let mut handing = Handing { file, size: 0, pieces };
        let checked = check(&mut handing)?;
        std::io::copy(&mut handing, &mut std::io::sink())?;
        // The sha256 ends when no more pieces can come.
        let Handing { size, pieces, .. } = handing;
        drop(pieces);
        Ok((sha256.join().expect("a sha256 of bytes in memory"), size, checked))
    })
}

/// Fetch an artifact into the file `into` from the URL its manifest commits to, with the
/// client the registry is read with — the one a deployment hands the manager
/// — so an artifact served under the deployment's own certificate authority,
/// or behind its proxy, is reached as the registry that names it is. The
/// manifest also pins the artifact's sha256: appending it as a query param
/// keys any CDN cache to the CONTENT, so a republished (byte-different)
/// artifact at the same path gets a new cache entry instead of serving the
/// stale object until TTL expiry. No URL derivation: a wrong URL fails
/// against the URL the publisher actually committed to.
async fn fetch_artifact(
    repo: &CartridgeRepo,
    artifact: &Artifact,
    into: &Path,
    came: &(dyn Fn(u64) + Send + Sync),
) -> Result<(), ExecutionError> {
    let download_url = format!(
        "{}{}sha256={}",
        artifact.url,
        if artifact.url.contains('?') { "&" } else { "?" },
        artifact.sha256
    );
    repo.fetch_artifact(&download_url, into, artifact.size, came).await.map_err(|e| {
        ExecutionError::CartridgeDownloadFailed(format!(
            "Download of the {} failed: {}",
            artifact.what, e
        ))
    })
}

/// The folder a download is assembled in. Removed when dropped, unless it was
/// placed as the version's folder.
struct Staging {
    path: PathBuf,
    placed: bool,
}

impl Staging {
    /// An empty staging folder at `path`; one an interrupted download of this
    /// process's id left there is removed first.
    fn new(path: PathBuf) -> Result<Self, ExecutionError> {
        if path.exists() {
            fs::remove_dir_all(&path)?;
        }
        fs::create_dir_all(&path)?;
        Ok(Staging { path, placed: false })
    }

    /// Rename the staging folder to `version_dir`, which must not exist.
    fn place(mut self, version_dir: &Path) -> Result<(), ExecutionError> {
        if version_dir.exists() {
            return Err(ExecutionError::CartridgeDownloadFailed(format!(
                "{} already exists: an installed version is never written over",
                version_dir.display()
            )));
        }
        fs::rename(&self.path, version_dir)?;
        self.placed = true;
        Ok(())
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        if !self.placed {
            if let Err(e) = fs::remove_dir_all(&self.path) {
                tracing::error!(
                    staging = %self.path.display(),
                    error = %e,
                    "failed to remove a cartridge download's staging folder"
                );
            }
        }
    }
}

// =============================================================================
// Execution Context — Arc<RelaySwitch> for concurrent DAG execution
// =============================================================================

/// The relay between the switch and a cartridge host this context added, as
/// the task that runs it: the relay's end is said by [`say_host_task_end`].
async fn relay_for_host<R, W>(
    slave: RelaySlave<BufReader<R>, BufWriter<W>>,
    socket_read: crate::bifaci::local_socket::OwnedReadHalf,
    socket_write: crate::bifaci::local_socket::OwnedWriteHalf,
    initial_caps_json: Vec<u8>,
    retirement: Arc<std::sync::OnceLock<MasterRetirement>>,
) where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let ended = slave
        .run(
            FrameReader::new(BufReader::new(socket_read)),
            FrameWriter::new(BufWriter::new(socket_write)),
            Some((&initial_caps_json, &Limits::default())),
        )
        .await;
    say_host_task_end("[RelaySlave]", ended, &retirement);
}

/// How a task of a cartridge host this context added ended. A failure is
/// said as an error, unless the host's master was retired first: then the
/// context is ending the host, and what its end looked like on the way (a
/// connection reset with frames still unread) is said at debug, as the
/// switch says the end of a retired master's connection.
fn say_host_task_end<E: std::fmt::Display>(
    task: &str,
    ended: Result<(), E>,
    retirement: &std::sync::OnceLock<MasterRetirement>,
) {
    let Err(error) = ended else { return };
    if retirement.get().is_some_and(MasterRetirement::is_retired) {
        tracing::debug!("{task} ended after its master was retired: {error}");
    } else {
        tracing::error!("{task} Fatal: {error}");
    }
}

/// Handle for cleanup of a master's associated resources.
struct MasterCleanupHandle {
    /// The master's retirement mark, set before its tasks are aborted so the
    /// switch and the host's own tasks take the end of its connection as
    /// expected.
    retirement: MasterRetirement,
    /// Task handles to abort after shutdown.
    task_handles: Vec<tokio::task::JoinHandle<()>>,
}

/// Execution context for DAG execution.
///
/// Each `ExecutionContext` is an isolated execution environment that:
/// - Shares the `RelaySwitch` via `Arc` for concurrent access
/// - Owns its own `node_data` HashMap (isolated per execution)
/// - Tracks cleanup handles for managed tasks
///
/// This design enables concurrent DAG executions:
/// - Multiple contexts can share the same switch
/// - Each context has isolated node data
/// - The switch handles concurrent frame routing internally
pub struct ExecutionContext {
    /// Shared relay switch (interior mutability)
    switch: Arc<RelaySwitch>,
    /// Raw bytes at each DAG node. Isolated per execution context.
    node_data: HashMap<String, Vec<u8>>,
    /// Per-node stream metadata. Carries provenance context (e.g. {"title": "page_3"})
    /// through ForEach splits so body caps receive the upstream item's metadata.
    node_meta: HashMap<String, crate::StreamMeta>,
    /// Tracks which nodes hold sequence data (CBOR sequence of items).
    /// When true, the node's data is an RFC 8742 CBOR sequence that should be
    /// sent with is_sequence=true on STREAM_START so the receiver gets
    /// properly framed per-item chunks.
    node_is_sequence: HashMap<String, bool>,
    /// Nodes whose data is a LIVE-FEED REFERENCE selector (13.2 §Reference
    /// Media, live family): node id → reference urn. The send path labels
    /// such a node's outgoing stream with the REFERENCE urn (never the
    /// consuming edge's in_media) so the receiving cartridge's demux
    /// intercepts and resolves capture — the op stays transport-blind.
    node_live_reference: HashMap<String, String>,
    /// Nodes holding a DEVICE FEED the host opened (13.2 §Live feeds): the
    /// send path streams the feed's items to the step that reads the node,
    /// as that step's ordinary input stream.
    node_feed: HashMap<String, crate::orchestrator::host_feed::FeedInput>,
    /// Nodes whose data lives in a DISK SPOOL, not in `node_data`: an
    /// UNBOUNDED intermediate at a mandatory chain-split boundary streams to
    /// a temp file (L16 — never unbounded memory) and downstream chain heads
    /// feed from the file (`send_file_stream`). node id → spool path.
    node_spool: HashMap<String, std::path::PathBuf>,
    /// What each node's value is (13.2 §Response media labeling): the label
    /// the run was given it with, or the audited label of what the step that
    /// produced it gave. The next step's effect is applied to it.
    node_label: HashMap<String, crate::MediaUrn>,
    /// Cached max chunk size from the relay.
    max_chunk: usize,
    /// Cleanup handles for masters added via add_cartridge_host.
    cleanup_handles: Vec<MasterCleanupHandle>,
}

impl ExecutionContext {
    /// Create a new ExecutionContext with an empty RelaySwitch.
    ///
    /// The RelaySwitch starts with no masters. Use `add_master()` or
    /// `add_cartridge_host()` to add masters before executing caps.
    ///
    /// Requires a `FabricRegistry` for the RelaySwitch to use when building
    /// the LiveCapFab for path finding queries. The registry is read at
    /// every LiveCapFab sync for the graph's bookends, the media definitions
    /// that list file extensions.
    ///
    /// `policy` is what the cartridges it runs may do (12.2 §Policy); the
    /// switch gives it to every host added to it.
    pub async fn new(
        fabric_registry: Arc<FabricRegistry>,
        policy: crate::bifaci::policy::HostPolicy,
    ) -> Result<Self, ExecutionError> {
        let switch = RelaySwitch::new(vec![], fabric_registry, policy)
            .await
            .map_err(|e| ExecutionError::HostError(format!("RelaySwitch init: {}", e)))?;

        let max_chunk = switch.limits().await.max_chunk as usize;
        let max_chunk = if max_chunk == 0 {
            DEFAULT_MAX_CHUNK as usize
        } else {
            max_chunk
        };

        let switch = Arc::new(switch);
        // Start the background frame pump so master-side frames (notably
        // RelayNotify capability updates) are continuously dispatched
        // through `handle_master_frame` even while the orchestrator is
        // not actively executing a cap. Without this, `wait_for_cap`
        // polls a master.caps that never updates because no consumer is
        // draining `frame_rx`.
        switch.start_background_pump();

        Ok(Self {
            switch,
            node_data: HashMap::new(),
            node_live_reference: HashMap::new(),
            node_feed: HashMap::new(),
            node_meta: HashMap::new(),
            node_is_sequence: HashMap::new(),
            node_spool: HashMap::new(),
            node_label: HashMap::new(),
            max_chunk,
            cleanup_handles: Vec::new(),
        })
    }

    /// Create a new ExecutionContext from an existing shared RelaySwitch.
    ///
    /// This is used for concurrent DAG executions that share the same infrastructure.
    /// Each context has its own isolated node_data.
    pub async fn from_switch(switch: Arc<RelaySwitch>) -> Result<Self, ExecutionError> {
        let max_chunk = switch.limits().await.max_chunk as usize;
        let max_chunk = if max_chunk == 0 {
            DEFAULT_MAX_CHUNK as usize
        } else {
            max_chunk
        };

        Ok(Self {
            switch,
            node_data: HashMap::new(),
            node_live_reference: HashMap::new(),
            node_feed: HashMap::new(),
            node_meta: HashMap::new(),
            node_is_sequence: HashMap::new(),
            node_spool: HashMap::new(),
            node_label: HashMap::new(),
            max_chunk,
            cleanup_handles: Vec::new(),
        })
    }

    /// Get the shared RelaySwitch.
    pub fn switch(&self) -> &Arc<RelaySwitch> {
        &self.switch
    }

    /// Add a master connection from an externally managed socket.
    ///
    /// `id` is the stable identity of the cardinality slot — see
    /// [`crate::bifaci::RelaySwitch::add_master`] for the contract
    /// (reattach on reconnect, cardinality enforcement).
    ///
    /// The caller is responsible for the lifecycle of the connected endpoint
    /// (e.g., an InProcessCartridgeHost or external cartridge connection).
    ///
    /// Returns the master index on success.
    pub async fn add_master(
        &mut self,
        id: impl Into<String>,
        socket: UnixStream,
    ) -> Result<usize, ExecutionError> {
        let idx = self
            .switch
            .add_master(id, socket)
            .await
            .map_err(|e| ExecutionError::HostError(format!("add_master: {}", e)))?;

        self.update_max_chunk().await;
        Ok(idx)
    }

    /// Add a CartridgeHostRuntime as a master, spawning all required infrastructure.
    ///
    /// This creates:
    /// - CartridgeHostRuntime (async, in tokio task)
    /// - RelaySlave (async, in tokio task)
    /// - Socket pairs connecting them to the switch
    ///
    /// The ExecutionContext manages cleanup of these resources.
    pub async fn add_cartridge_host(
        &mut self,
        cartridges: Vec<HostableCartridge>,
    ) -> Result<usize, ExecutionError> {
        // Create socket pairs:
        //   switch_sock <-> slave_ext_sock (switch to slave)
        //   slave_int_sock <-> host_sock (slave to host runtime)
        let (switch_sock, slave_ext_sock) = UnixStream::pair().map_err(ExecutionError::IoError)?;
        let (slave_int_sock, host_sock) = UnixStream::pair().map_err(ExecutionError::IoError)?;

        // --- CartridgeHostRuntime (async, in tokio task) ---
        // Identity comes from one of two sources, and each cartridge says
        // which (`HostableCartridge::version_dir`):
        //
        //   1. An installed cartridge — from a registry, `capdag dev
        //      install`, or a bundle — is given with its version directory,
        //      `.../{slug}/v{registry_version}/{channel}/{name}/{version}/`,
        //      which holds its cartridge.json. Its entry point is wherever
        //      that file names under it: a compiled dev install keeps its
        //      binary where its build put it (`target/release/<name>`), so
        //      the version directory is never taken from the entry point. We
        //      open the registry folder through its stored charter and verify
        //      the charter rule (folder anchor ⇔ provenance registry_url).
        //
        //   2. A bare dev binary (`--dev-bin`, wherever cargo dropped it) has
        //      no version directory and no cartridge.json. Its identity is
        //      the one its HELLO reported, and its registry_url is `None`.
        //
        // A version directory without a readable cartridge.json, and a bare
        // binary without an identity, fail hard — we never silently guess.
        let mut host = CartridgeHostRuntime::new();
        for HostableCartridge { entry_point: path, version_dir, identity: manifest_identity, cap_groups, bundle_sha256 } in &cartridges {
            if let Some(version_dir) = version_dir {
                let version_dir = version_dir.as_path();
                // Installed-cartridge path. Walk up: version → name →
                // channel → v{registry_version} → registry folder. The folder
                // is FOUR levels up from the version dir (the registry-version
                // level sits between it and the channel); it is opened through
                // its stored charter so the charter rule is enforced inside
                // read_from_dir.
                let folder_path = version_dir.ancestors().nth(4).ok_or_else(|| {
                    ExecutionError::HostError(format!(
                        "the version directory {} of {} is not under a valid \
                         {{slug}}/v{{registry_version}}/{{channel}}/{{name}}/{{version}}/ tree",
                        version_dir.display(),
                        path.display()
                    ))
                })?;
                let folder = crate::bifaci::charter::RegistryFolder::open(
                    folder_path,
                    &crate::bifaci::trust::charter_trust(),
                    crate::SIGNING_ENVIRONMENT,
                    mg_srel::unix_now(),
                )
                .map_err(|e| {
                    ExecutionError::HostError(format!(
                        "the registry folder of {}: {}",
                        path.display(),
                        e
                    ))
                })?;
                let provenance = crate::bifaci::cartridge_json::CartridgeJson::read_from_dir(
                    version_dir,
                    &folder,
                )
                .map_err(|e| {
                    ExecutionError::HostError(format!(
                        "reading cartridge.json for {}: {}",
                        path.display(),
                        e
                    ))
                })?;
                match bundle_sha256 {
                    // A bundled cartridge is registered by its directory, so
                    // the host holds that directory to the hash its build
                    // recorded each time it starts the cartridge.
                    Some(recorded) => host.register_cartridge_dir(RegisteredDirSpec {
                        entry_point: path.clone(),
                        interpreter: provenance.interpreter_path(),
                        version_dir: version_dir.to_path_buf(),
                        id: provenance.name,
                        channel: provenance.channel,
                        registry_url: provenance.registry_url,
                        version: provenance.version,
                        cap_groups: cap_groups.clone(),
                        sha256: recorded.clone(),
                        bundled: true,
                        replaced: false,
                    }),
                    None => host.register_cartridge(
                        path,
                        provenance.interpreter_path().as_deref(),
                        &provenance.name,
                        &provenance.version,
                        provenance.channel,
                        provenance.registry_url.as_deref(),
                        cap_groups,
                    ),
                }
            } else {
                // A bare dev binary: no installer placed it, so it has no
                // cartridge.json. Identity comes from the manifest the
                // cartridge reported during the pre-registration HELLO probe.
                // registry_url is None (a dev cartridge claims no registry).
                let (name, version, channel) = manifest_identity.as_ref().ok_or_else(|| {
                    ExecutionError::HostError(format!(
                        "dev binary {} has no manifest identity \
                         (discover_manifest should have populated this)",
                        path.display()
                    ))
                })?;
                if bundle_sha256.is_some() {
                    return Err(ExecutionError::HostError(format!(
                        "bundled cartridge {} was given with no version directory",
                        path.display()
                    )));
                }
                host.register_cartridge(path, None, name, version, *channel, None, cap_groups);
            }
        }

        // The retirement mark the switch gives this host's master once it
        // has added it, which this context sets before it ends the host's
        // tasks (`into_node_data`): an end of the host or its relay after
        // that is this context's doing, not a failure of either.
        let retirement: Arc<std::sync::OnceLock<MasterRetirement>> = Arc::default();

        let (host_read, host_write) = host_sock.into_split();

        let host_retirement = Arc::clone(&retirement);
        let host_handle = tokio::spawn(async move {
            let ended = host.run(host_read, host_write, || Vec::new()).await;
            say_host_task_end("[CartridgeHostRuntime]", ended, &host_retirement);
        });

        // --- RelaySlave (async, in tokio task) ---
        let (slave_int_read, slave_int_write) = slave_int_sock.into_split();
        let slave = RelaySlave::new(
            BufReader::new(slave_int_read),
            BufWriter::new(slave_int_write),
        );

        // The connection opens before the host has spoken: it says that
        // nothing has been looked at yet, and the host's own announcement
        // follows. The
        // relay's `add_master` path treats an empty cap set as
        // "host present, no handler chain to probe yet" and skips
        // identity verification at this point. The RelayNotify the
        // CartridgeHostRuntime sends after spawning each cartridge
        // (with that cartridge's real cap_groups) is what triggers
        // the engine's identity probe, end-to-end through the
        // cartridge process.
        let initial_caps_json =
            serde_json::to_vec(&RelayNotifyCapabilitiesPayload::new(false, Vec::new()))
                .map_err(|e| ExecutionError::HostError(format!("serialize caps: {}", e)))?;

        let (slave_ext_read, slave_ext_write) = slave_ext_sock.into_split();

        let slave_handle = tokio::spawn(relay_for_host(
            slave,
            slave_ext_read,
            slave_ext_write,
            initial_caps_json,
            Arc::clone(&retirement),
        ));

        // --- Add to switch ---
        //
        // Synthesise a stable per-host id from the cartridges this
        // host wraps. Each call to `add_cartridge_host` creates a
        // new orchestrator-owned slot; the id distinguishes one
        // host's slot from another in logs / telemetry. For
        // single-cartridge hosts the id is the cartridge binary's
        // path; for multi-cartridge hosts it's the joined sorted
        // path list. Same input → same id, so a reconnect under
        // the same set of cartridges reattaches in place.
        let host_id: String = {
            let mut paths: Vec<String> = cartridges
                .iter()
                .map(|cartridge| cartridge.entry_point.display().to_string())
                .collect();
            paths.sort();
            format!("cartridge-host:{}", paths.join("|"))
        };
        let master_idx = self
            .switch
            .add_master(host_id.clone(), switch_sock)
            .await
            .map_err(|e| ExecutionError::HostError(format!("add_master: {}", e)))?;

        // Its cartridges are known once the host has said so, in a
        // RelayNotify of its own: nothing waits on them before that.
        self.switch.wait_for_host(master_idx).await.map_err(|not_ready| {
            ExecutionError::HostError(format!("the cartridge host of {host_id}: {not_ready}"))
        })?;

        // Store cleanup handles
        let master_retirement = self
            .switch
            .master_retirement(master_idx)
            .await
            .map_err(|e| ExecutionError::HostError(format!("master_retirement: {}", e)))?;
        retirement.set(master_retirement.clone()).map_err(|_| {
            ExecutionError::HostError(format!("the retirement of master {master_idx} was given twice"))
        })?;
        self.cleanup_handles.push(MasterCleanupHandle {
            retirement: master_retirement,
            task_handles: vec![host_handle, slave_handle],
        });

        self.update_max_chunk().await;
        Ok(master_idx)
    }

    /// Update max_chunk from current switch limits.
    async fn update_max_chunk(&mut self) {
        let chunk = self.switch.limits().await.max_chunk as usize;
        self.max_chunk = if chunk == 0 {
            DEFAULT_MAX_CHUNK as usize
        } else {
            chunk
        };
    }

    /// Get the current max chunk size.
    pub fn max_chunk(&self) -> usize {
        self.max_chunk
    }

    /// Get the aggregate capabilities of all connected masters.
    pub async fn capabilities(&self) -> Vec<u8> {
        self.switch.capabilities().await
    }

    /// Get the negotiated limits.
    pub async fn limits(&self) -> Limits {
        self.switch.limits().await
    }

    /// Set data for a node.
    pub fn set_node_data(&mut self, node: String, data: Vec<u8>) {
        self.node_data.insert(node, data);
    }

    /// Mark a node as carrying a live-feed reference selector (see
    /// `node_live_reference`).
    pub fn set_node_live_reference(&mut self, node: String, reference_urn: String) {
        self.node_live_reference.insert(node, reference_urn);
    }

    /// Get the full node → live-reference-urn map.
    pub fn node_live_reference(&self) -> &HashMap<String, String> {
        &self.node_live_reference
    }

    /// Give a node a host-opened device feed (see `node_feed`).
    pub fn set_node_feed(&mut self, node: String, feed: crate::orchestrator::host_feed::FeedInput) {
        self.node_feed.insert(node, feed);
    }

    /// Get the full node → host feed map.
    pub fn node_feed(&self) -> &HashMap<String, crate::orchestrator::host_feed::FeedInput> {
        &self.node_feed
    }

    /// Mark a node's data as living in a disk spool (unbounded intermediate
    /// at a chain-split boundary); downstream feeds stream from the file.
    pub fn set_node_spool(&mut self, node: String, path: std::path::PathBuf) {
        self.node_spool.insert(node, path);
    }

    /// Get the full node → spool-path map.
    pub fn node_spool(&self) -> &HashMap<String, std::path::PathBuf> {
        &self.node_spool
    }

    /// Record what a node's value is: its label (13.2 §Response media labeling).
    pub fn set_node_label(&mut self, node: String, label: crate::MediaUrn) {
        self.node_label.insert(node, label);
    }

    /// Get the full node → label map.
    pub fn node_label(&self) -> &HashMap<String, crate::MediaUrn> {
        &self.node_label
    }

    /// Set stream metadata for a node (provenance context for ForEach propagation).
    pub fn set_node_meta(&mut self, node: String, meta: crate::StreamMeta) {
        self.node_meta.insert(node, meta);
    }

    /// Get stream metadata for a node.
    pub fn get_node_meta(&self, node: &str) -> Option<&crate::StreamMeta> {
        self.node_meta.get(node)
    }

    /// Get immutable reference to node_meta map.
    pub fn node_meta(&self) -> &HashMap<String, crate::StreamMeta> {
        &self.node_meta
    }

    /// Get mutable reference to node_meta map.
    pub fn node_meta_mut(&mut self) -> &mut HashMap<String, crate::StreamMeta> {
        &mut self.node_meta
    }

    /// Mark a node as holding sequence data.
    pub fn set_node_is_sequence(&mut self, node: String, is_sequence: bool) {
        self.node_is_sequence.insert(node, is_sequence);
    }

    /// Check if a node holds sequence data.
    pub fn is_node_sequence(&self, node: &str) -> bool {
        self.node_is_sequence.get(node).copied().unwrap_or(false)
    }

    /// Get the full node_is_sequence map.
    pub fn node_is_sequence(&self) -> &HashMap<String, bool> {
        &self.node_is_sequence
    }

    /// Get data for a node.
    pub fn get_node_data(&self, node: &str) -> Option<&Vec<u8>> {
        self.node_data.get(node)
    }

    /// Get immutable reference to node_data map.
    pub fn node_data(&self) -> &HashMap<String, Vec<u8>> {
        &self.node_data
    }

    /// Get mutable reference to node_data map.
    pub fn node_data_mut(&mut self) -> &mut HashMap<String, Vec<u8>> {
        &mut self.node_data
    }

    /// Consume and return the node_data map.
    pub fn into_node_data(self) -> HashMap<String, Vec<u8>> {
        // Retire each master this context added, then abort its tasks: the
        // switch takes the end of its connection as this context's doing.
        for handle in self.cleanup_handles {
            handle.retirement.retire();
            for task in handle.task_handles {
                task.abort();
            }
        }
        self.node_data
    }

    /// Shut down the infrastructure and return accumulated node data.
    ///
    /// This:
    /// 1. Drops the switch reference (may or may not release the switch)
    /// 2. Retires each master it added and aborts its tasks, so the switch
    ///    takes the end of those connections as expected, not as deaths
    ///
    /// For masters added via `add_master()`, the caller is responsible for
    /// shutting down their endpoints.
    pub fn shutdown(self) -> HashMap<String, Vec<u8>> {
        self.into_node_data()
    }
}

// =============================================================================
// DAG Executor
// =============================================================================

/// Run one resolved graph on an already-built [`ExecutionContext`]. This is
/// THE segment executor, behind [`EngineRuntime::run_segment`] for every
/// backend.
///
/// The graph's steps are decomposed into pipelined chains
/// ([`decompose_step_chains`]) and the chains run in dependency order. Inside
/// a chain all invocations open up front and frames stream cap→cap live
/// (downstream consumes upstream chunks before END exists) with credit
/// flowing per hop (L9–L15). At a chain's end every output of its last step
/// that is kept — the main one, and each other output something takes — is
/// collected on its own: to disk through a writer for a persisted sink, to a
/// spool file when it turns out unbounded, in memory otherwise; an output
/// that may not fire and did not is recorded absent. A step nothing is wired
/// into is sent its argument values and END.
///
/// `execute_plan` hands this one chain at a time and runs independent chains
/// at once; a graph of several chains is run chain after chain. Either way a
/// pipelined intermediate is never materialised, so the graph given must be
/// one whose intermediates nothing else needs.
///
/// `observer` correlates each invocation's request id to its strand step for
/// the run's flow snapshots. `cancel` is the run's failure signal: a chain
/// that is running when it is raised cancels its requests as the collateral
/// of that failure and ends with [`ExecutionError::Collateral`]; one about to
/// start does not start.
///
/// [`EngineRuntime::run_segment`]: super::execute_plan::EngineRuntime::run_segment
#[allow(clippy::too_many_arguments)]
pub async fn run_dag_on_context(
    ctx: &mut ExecutionContext,
    graph: &ResolvedGraph,
    cap_arguments: &HashMap<String, Vec<(String, Vec<u8>)>>,
    progress_fn: Option<&CapProgressFn>,
    step_progress_fn: Option<&CapStepProgressFn>,
    log_fn: Option<&PipelineLogFn>,
    note_fn: Option<&RunNoteFn>,
    stall_tracker: Option<Arc<PipelineProgressTracker>>,
    writer_factory: Option<&super::stream_io::SegmentWriterFactory>,
    body_coordinate: Option<super::execute_plan::ForEachBodyCoordinate>,
    persist_sinks: &HashSet<String>,
    activity_timeout_secs: u64,
    observer: Option<&dyn super::stream_io::FlowObserver>,
    // Transient-artifact capture (engine only): root + publication hook.
    // Intermediate chain sinks are captured HERE, mid-run, the moment they
    // materialize. ForEach bodies never capture (body guts are excluded by
    // design — region items/outputs have their own surfaces).
    transient_root: Option<&std::path::Path>,
    on_transient: Option<
        &(dyn Fn(&super::transient::TransientArtifact) -> Result<(), ExecutionError> + Sync),
    >,
    cancel: Option<&RunCancel>,
) -> Result<DagOutput, ExecutionError> {
    let body_index = body_coordinate
        .as_ref()
        .map(|coordinate| coordinate.body_index);
    let steps = &graph.steps;
    let step_order = topological_sort_steps(steps)?;

    // Seed the outputs with every already-materialised node (the graph's inputs).
    let mut node_data: HashMap<String, Vec<Vec<u8>>> = ctx
        .node_data()
        .iter()
        .map(|(k, v)| (k.clone(), vec![v.clone()]))
        .collect();
    let mut node_is_sequence: HashMap<String, bool> = ctx.node_is_sequence().clone();
    let mut writer_results: HashMap<String, Vec<super::execute_plan::WriterResult>> =
        HashMap::new();
    let mut terminal_meta: HashMap<String, TerminalMeta> = HashMap::new();
    let mut absent: HashSet<String> = HashSet::new();
    let mut node_label: HashMap<String, crate::MediaUrn> = ctx.node_label().clone();

    if steps.is_empty() {
        return Ok(DagOutput {
            node_data,
            node_is_sequence,
            writer_results,
            terminal_meta,
            node_spool: HashMap::new(),
            node_label,
            absent,
        });
    }

    // A materialisation boundary is ALSO forced between two ADJACENT caps
    // that resolve to the SAME capacity-bounded cartridge: opening both
    // invocations before feeding the chain head deadlocks — the first
    // invocation owns the permit but has no input while opening the second
    // waits for that permit before the feed and relay pump exist. That is
    // the ONLY capacity case that must split: bounded caps sharing NO
    // bounded pool contend for nothing, and splitting them anyway would
    // materialise every intermediate — which an UNBOUNDED live pipeline
    // (13.2 §Reference Media) cannot survive (its intermediates must
    // stream; collection refuses unbounded, L16). The permit domain is the
    // POOL CHAIN (master + cartridge identity + pool), NOT the master
    // index: one relay slot can aggregate many cartridge processes
    // (floom-engine's external-cartridges RelaySlave), each with independent
    // pools — comparing master indices there would split every junction
    // and break live pipelines. Two same-cartridge caps in disjoint
    // bounded pools likewise share no permit and must NOT split.
    let linear_chains = decompose_step_chains(steps, &step_order, &HashSet::new());
    let mut cap_admission: HashMap<
        String,
        Vec<(crate::bifaci::request_state::PoolKey, usize)>,
    > = HashMap::new();
    let mut step_admission: Vec<Vec<(crate::bifaci::request_state::PoolKey, usize)>> =
        Vec::with_capacity(steps.len());
    for step in steps.iter() {
        let admission_chain = if let Some(cached) = cap_admission.get(&step.cap_urn) {
            cached.clone()
        } else {
            if let Err(not_ready) = ctx.switch().wait_for_cap(&step.cap.urn, CAP_DISPATCH_READY_TIMEOUT).await {
                return Err(ExecutionError::HostError(format!(
                    "resolve admission capacity for cap '{}': {not_ready}",
                    step.cap_urn,
                )));
            }
            let target = ctx
                .switch()
                .admission_target_for_cap(&step.cap_urn)
                .await
                .map_err(|error| {
                    ExecutionError::HostError(format!(
                        "resolve admission capacity for cap '{}': {}",
                        step.cap_urn, error
                    ))
                })?;
            cap_admission.insert(step.cap_urn.clone(), target.clone());
            target
        };
        step_admission.push(admission_chain);
    }
    // The declared stream shape of every step's cap (15.2 §Streaming
    // Contracts): the output contract every receipt point audits against,
    // and the main input's `streaming` flag the hop rule reads. Resolved
    // from the fabric definition the plan was built on; a cap the plan names
    // that the registry cannot produce is a plan/registry inconsistency and
    // fails here, before anything is dispatched.
    let mut cap_shapes: HashMap<String, (CapStreamShape, super::stream_io::ResponseContract)> =
        HashMap::new();
    let mut step_shapes: Vec<CapStreamShape> = Vec::with_capacity(steps.len());
    // What each step's response is held to: every output its cap declares.
    let mut step_contracts: Vec<super::stream_io::ResponseContract> =
        Vec::with_capacity(steps.len());
    for step in steps.iter() {
        let (shape, contract) = if let Some(cached) = cap_shapes.get(&step.cap_urn) {
            cached.clone()
        } else {
            let cap = ctx
                .switch()
                .fabric_registry()
                .get_cap(&step.cap_urn)
                .await
                .map_err(|e| {
                    ExecutionError::FabricRegistryError(format!(
                        "resolve stream contract for cap '{}': {}",
                        step.cap_urn, e
                    ))
                })?;
            let shape = CapStreamShape::of(&cap);
            let contract = super::stream_io::ResponseContract::of(&cap)
                .map_err(|e| ExecutionError::HostError(e.to_string()))?;
            cap_shapes.insert(step.cap_urn.clone(), (shape, contract.clone()));
            (shape, contract)
        };
        step_shapes.push(shape);
        step_contracts.push(contract);
    }
    let chains = split_chains_at_shared_bounded_pool(linear_chains, &step_admission);
    let chains = split_chains_at_streaming_boundary(chains, &step_shapes);
    let chain_ranges = chain_progress_ranges(&chains);

    // Spool files created for unbounded intermediates this segment; consumed
    // by later chains in THIS loop, removed when the segment completes —
    // success or error (Drop), a leftover spool is temp litter, not state.
    struct SpoolCleanup(Vec<std::path::PathBuf>);
    impl Drop for SpoolCleanup {
        fn drop(&mut self) {
            for path in &self.0 {
                let _ = std::fs::remove_file(path);
            }
        }
    }
    let mut spool_files = SpoolCleanup(Vec::new());
    let mut node_spool: HashMap<String, std::path::PathBuf> = HashMap::new();

    for (ci, chain_idxs) in chains.iter().enumerate() {
        // A run that has already failed starts nothing more.
        if let Some(cause) = cancel.and_then(|cancel| cancel.cause()) {
            return Err(ExecutionError::Collateral {
                class: cause.class,
                detail: cause.detail,
            });
        }

        let chain_steps: Vec<&ResolvedStep> = chain_idxs.iter().map(|&i| &steps[i]).collect();
        let last_idx = *chain_idxs.last().expect("a chain has at least one step");
        let last = &steps[last_idx];
        let last_contract = &step_contracts[last_idx];

        // Every output of the chain's last step that is kept: its main one,
        // stored at the step's node, and each other output something takes,
        // stored at that output's node. One sink each.
        //
        // A sink persists to disk iff its node is a plan terminal AND a writer
        // factory was supplied (the engine persists; the in-memory path does
        // not). Any other sink gets a lazy disk spool: the collector engages
        // it only if the stream declares UNBOUNDED, so a materialisation
        // boundary never buffers unbounded data in memory (L16) and never
        // refuses a legitimate machine. Terminals keep the strict contract:
        // unbounded without a persisted sink is refused.
        let mut slots: Vec<SinkSlot> = Vec::with_capacity(1 + last.outputs.len());
        let slot = |node: &str, declared: usize| SinkSlot {
            node: node.to_string(),
            declared,
            writer: match writer_factory {
                Some(f) if persist_sinks.contains(node) => Some(f(node, body_coordinate.clone())),
                _ => None,
            },
            spool: if persist_sinks.contains(node) {
                None
            } else {
                Some(super::stream_io::SpoolWriter::new(std::env::temp_dir().join(
                    format!(
                        "capdag-spool-{}-{}",
                        std::process::id(),
                        uuid::Uuid::new_v4()
                    ),
                )))
            },
        };
        if let Some(main) = last_contract.outputs().iter().position(|o| o.main) {
            slots.push(slot(&last.node, main));
        }
        for output in &last.outputs {
            let urn = crate::MediaUrn::from_string(&output.output_media_urn).map_err(|e| {
                ExecutionError::HostError(format!(
                    "step '{}' takes output '{}' of cap '{}', which is not a media URN: {e}",
                    last.node, output.output_media_urn, last.cap_urn
                ))
            })?;
            let declared = last_contract
                .outputs()
                .iter()
                .position(|o| !o.main && o.urn.is_equivalent(&urn))
                .ok_or_else(|| {
                    ExecutionError::HostError(format!(
                        "step '{}' takes output '{}', which cap '{}' does not declare beside \
                         its main one",
                        last.node, output.output_media_urn, last.cap_urn
                    ))
                })?;
            slots.push(slot(&output.node, declared));
        }

        let (progress_base, progress_span) = chain_ranges[ci];

        let chain_contracts: Vec<super::stream_io::ResponseContract> =
            chain_idxs.iter().map(|&i| step_contracts[i].clone()).collect();
        let chain_result = run_step_chain(
            ctx,
            &chain_steps,
            &chain_contracts,
            cap_arguments,
            progress_fn,
            progress_base,
            progress_span,
            step_progress_fn,
            log_fn,
            note_fn,
            body_index,
            stall_tracker.clone(),
            &mut slots,
            activity_timeout_secs,
            observer,
            cancel,
        )
        .await;
        let results = match chain_result {
            Ok(v) => v,
            Err(e) => {
                // Nothing a failed chain wrote stands: a terminal's writer
                // discards what it took, and an engaged spool is removed.
                // Later chains' spools are handled by the Drop guard.
                for slot in slots {
                    if let Some(writer) = slot.writer {
                        writer.abort();
                    }
                    if let Some(sp) = slot.spool {
                        if sp.engaged() {
                            let _ = std::fs::remove_file(sp.path());
                        }
                    }
                }
                return Err(e);
            }
        };

        let capture_transients = body_coordinate.is_none();
        for (slot, result) in slots.into_iter().zip(results) {
            let SinkSlot {
                node,
                writer,
                spool,
                ..
            } = slot;
            // An output that may not fire and did not: the node is absent —
            // which is not empty, and not a value of any cardinality.
            if !result.fired {
                absent.insert(node);
                continue;
            }
            // What the value is: the audited label of what the step gave.
            let label = result.label.clone().ok_or_else(|| {
                ExecutionError::HostError(format!(
                    "node '{node}' was produced without the label of what it holds"
                ))
            })?;
            let media_urn = label.to_string();
            let has_writer = writer.is_some();
            if let Some(w) = writer {
                let mut written = w.finish();
                written.media_urn = media_urn.clone();
                writer_results.entry(node.clone()).or_default().push(written);
            }
            ctx.set_node_label(node.clone(), label.clone());
            node_label.insert(node.clone(), label);

            let spool_engaged = spool.as_ref().is_some_and(|s| s.engaged());
            if spool_engaged {
                let sp = spool.expect("engaged spool exists");
                let path = sp.path().to_path_buf();
                if let Some(m) = sp.stream_meta() {
                    ctx.set_node_meta(node.clone(), m.clone());
                }
                ctx.set_node_is_sequence(node.clone(), sp.is_sequence());
                match transient_root {
                    Some(root) if capture_transients => {
                        // The spool IS the artifact: adopt it under the transient
                        // root — downstream chains and region drivers read the
                        // adopted path; the TTL reaper owns its lifetime, so it
                        // is NOT registered for segment-end deletion.
                        let artifact = super::transient::adopt_spool_as_transient(
                            root,
                            &node,
                            &media_urn,
                            &path,
                            sp.is_sequence(),
                        )?;
                        ctx.set_node_spool(node.clone(), artifact.data_path.clone());
                        node_spool.insert(node.clone(), artifact.data_path.clone());
                        if let Some(publish) = on_transient {
                            publish(&artifact)?;
                        }
                    }
                    _ => {
                        ctx.set_node_spool(node.clone(), path.clone());
                        spool_files.0.push(path.clone());
                        node_spool.insert(node.clone(), path);
                    }
                }
            }

            // Materialise this sink so later chains' heads can read it (via
            // send_step_input from node_data). When persisted to a writer there
            // are no in-memory items and nothing downstream reads it; a
            // spool-engaged sink's data is on disk and downstream feeds stream
            // from the file. Sequences re-assemble to the CBOR sequence the
            // next head will re-split.
            if !has_writer && !spool_engaged {
                // Sequence node_data is an RFC 8742 CBOR sequence of self-delimiting
                // values; `items` are the raw, unwrapped item bytes from
                // `decode_terminal_output`, so each must be re-encoded as a `CBOR::Bytes`
                // value here (scalar node_data stays raw — `send_one_stream` wraps it at
                // send). Dropping this re-encode is what broke sequence chains: raw PNG /
                // JSON bytes are not themselves CBOR.
                let bytes = if result.is_sequence {
                    crate::orchestrator::cbor_util::wrap_raw_items_as_cbor_sequence(&result.items)
                        .map_err(|e| {
                            ExecutionError::HostError(format!(
                                "materialise chain output '{node}': {e}"
                            ))
                        })?
                } else {
                    result.items.first().cloned().unwrap_or_default()
                };
                ctx.set_node_data(node.clone(), bytes);
                ctx.set_node_is_sequence(node.clone(), result.is_sequence);
                if let (Some(root), true) = (transient_root, capture_transients) {
                    // A bounded intermediate: one write, and the mid-strand node
                    // becomes inspectable while later chains still run.
                    let artifact = super::transient::capture_memory_intermediate(
                        root,
                        &node,
                        &media_urn,
                        &result.items,
                        result.is_sequence,
                    )?;
                    if let Some(publish) = on_transient {
                        publish(&artifact)?;
                    }
                }
            }

            node_is_sequence.insert(node.clone(), result.is_sequence);
            terminal_meta.insert(node.clone(), result.meta);
            // A spool-engaged sink's data lives ON DISK (`node_spool`) — the
            // in-memory `items` is only the pre-spool remainder. Recording it
            // here would present an (empty) in-memory value for a node that
            // produced a full stream, and any consumer that prefers memory over
            // spool (the ForEach region driver) would silently run on nothing.
            // One node, one truth: memory OR spool, never both.
            if !spool_engaged {
                node_data.insert(node, result.items);
            }
        }
    }

    // The segment completed: ownership of the spool files transfers to the
    // caller through `DagOutput.node_spool` (a ForEach region driver may
    // still stream from them) — disarm the error-path guard instead of
    // deleting. The caller (execute_plan) removes them at plan end.
    spool_files.0.clear();
    drop(spool_files);

    Ok(DagOutput {
        node_data,
        node_is_sequence,
        writer_results,
        terminal_meta,
        node_spool,
        node_label,
        absent,
    })
}

/// One output of a chain's last step that is kept: where its value is stored
/// and how it is taken as it arrives.
struct SinkSlot {
    /// The node the value is stored at.
    node: String,
    /// Its index among the outputs the cap declares.
    declared: usize,
    /// Streams it to disk, when its node is a persisted plan terminal.
    writer: Option<Box<dyn super::stream_io::IncrementalWriter>>,
    /// Engaged if the stream turns out unbounded, when it is not persisted.
    spool: Option<super::stream_io::SpoolWriter>,
}

/// What a chain's last step produced on one kept output.
struct SinkResult {
    /// Decoded items: one for a single value, any number for a sequence.
    /// Empty when a writer or the spool took the stream.
    items: Vec<Vec<u8>>,
    is_sequence: bool,
    meta: TerminalMeta,
    /// False only for an optional output that did not fire.
    fired: bool,
    /// What the value is; `None` for an output that did not fire.
    label: Option<crate::MediaUrn>,
}

/// Output of running a resolved graph on a context: every materialised node's
/// decoded output items, each node's cardinality, and — for persisted
/// terminal sinks — the writer results and per-sink terminal metadata.
pub struct DagOutput {
    /// Node id → decoded output items (one for a scalar, N for a sequence). Persisted
    /// terminal sinks carry an empty vec (their data is on disk, in `writer_results`).
    pub node_data: HashMap<String, Vec<Vec<u8>>>,
    /// Node id → whether its output is a sequence.
    pub node_is_sequence: HashMap<String, bool>,
    /// Persisted terminal sink node id → its writer result(s).
    pub writer_results: HashMap<String, Vec<super::execute_plan::WriterResult>>,
    /// Terminal sink node id → its terminal metadata (titles, final progress, …).
    pub terminal_meta: HashMap<String, TerminalMeta>,
    /// UNBOUNDED intermediates spooled to disk at chain-split boundaries
    /// (L16): node id → spool path, in the node_data byte form. The caller
    /// owns the files (a ForEach region driver streams items from them) and
    /// removes them when the plan completes.
    pub node_spool: HashMap<String, std::path::PathBuf>,
    /// Node id → what its value is (13.2 §Response media labeling): the label
    /// it was given with, or the audited label of what its step gave.
    pub node_label: HashMap<String, crate::MediaUrn>,
    /// The nodes of outputs that may not fire and did not. A node here is in
    /// none of the maps above: it is absent, which is not empty.
    pub absent: HashSet<String>,
}

/// Split each linear chain at the permit-deadlock boundary: between two
/// ADJACENT groups whose admission chains share a capacity-BOUNDED pool
/// (opening both invocations up front would have the second wait on the
/// pool slot the first holds while neither has input). A bounded
/// invocation owns a concrete pool slot from REQ through terminal
/// response, so it must receive its input and finish before a dependent
/// invocation contending for the same pool is acquired. Groups sharing no
/// bounded pool — different cartridges, or same-cartridge caps in
/// disjoint bounded pools — share no permit and keep streaming in one
/// live chain: the property unbounded (live-feed) pipelines depend on,
/// since only chain SINKS are collected/persisted and unbounded
/// intermediates cannot be materialised (L16).
/// The declared stream shape of a cap at its boundary (15.2 §Streaming
/// Contracts): whether its main input consumes without a length promise, and
/// the output contract (cardinality + boundedness) its emissions are audited
/// against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CapStreamShape {
    pub input_streams: bool,
    pub output: super::stream_io::OutputContract,
}

impl CapStreamShape {
    pub fn of(cap: &crate::Cap) -> Self {
        let (input_streams, _) = cap.streaming_shape();
        Self {
            input_streams,
            output: super::stream_io::OutputContract::of(cap),
        }
    }
}

/// The progress range of each pipeline of a segment: its share is the
/// steps it holds over the segment's steps, as a run's units share the
/// run (15.2 §Progress subdivision). `(base, span)` per pipeline, in order.
fn chain_progress_ranges(chains: &[Vec<usize>]) -> Vec<(f32, f32)> {
    let total: usize = chains.iter().map(Vec::len).sum();
    let mut before = 0usize;
    chains
        .iter()
        .map(|chain| {
            let range = (before as f32 / total as f32, chain.len() as f32 / total as f32);
            before += chain.len();
            range
        })
        .collect()
}

/// Split chains at every hop where the producer MAY emit without a length
/// promise and the consumer does not consume without one — the streaming
/// contract boundary (15.2 §Streaming Contracts). Such a hop is never
/// pipelined: the producer runs to completion, its output is materialised
/// (spooled, when it turns out unbounded), and the consumer is fed the bounded
/// whole once the upstream ends. Forwarding an unbounded stream live into a
/// whole-value consumer can only end in the consumer's L16 refusal; deciding
/// it here, from the declarations, is what makes the same machine behave the
/// same way whatever cartridges happen to serve it.
fn split_chains_at_streaming_boundary(
    chains: Vec<Vec<usize>>,
    shapes: &[CapStreamShape],
) -> Vec<Vec<usize>> {
    let mut split = Vec::new();
    for chain in chains {
        let mut segment: Vec<usize> = Vec::new();
        for group_idx in chain {
            let contract_boundary = segment.last().is_some_and(|&prev| {
                shapes[prev].output.streaming && !shapes[group_idx].input_streams
            });
            if contract_boundary {
                split.push(std::mem::take(&mut segment));
            }
            segment.push(group_idx);
        }
        if !segment.is_empty() {
            split.push(segment);
        }
    }
    split
}

fn split_chains_at_shared_bounded_pool<K: PartialEq>(
    chains: Vec<Vec<usize>>,
    group_chain: &[Vec<(K, usize)>],
) -> Vec<Vec<usize>> {
    let mut split = Vec::new();
    for chain in chains {
        let mut segment: Vec<usize> = Vec::new();
        for group_idx in chain {
            let deadlock_boundary = segment.last().is_some_and(|&prev| {
                group_chain[prev].iter().any(|(pool, prev_capacity)| {
                    group_chain[group_idx]
                        .iter()
                        .any(|(other, capacity)| {
                            pool == other && (*prev_capacity > 0 || *capacity > 0)
                        })
                })
            });
            if deadlock_boundary {
                split.push(std::mem::take(&mut segment));
            }
            segment.push(group_idx);
        }
        if !segment.is_empty() {
            split.push(segment);
        }
    }
    split
}

/// Send an upstream CREDIT grant, tolerating exactly one failure mode: the
/// request no longer existing because it TERMINATED while the grant was being
/// prepared. Credits for a finished request are moot — failing the body for
/// one would turn the ordinary teardown race of credit-based flow control
/// into a spurious execution failure. Every other send failure is a real
/// host error and stays hard.
async fn send_upstream_credit(
    switch: &std::sync::Arc<crate::bifaci::relay_switch::RelaySwitch>,
    rid: crate::bifaci::frame::MessageId,
    stream_id: String,
    n: u64,
    context: &str,
) -> Result<(), ExecutionError> {
    let credit = crate::bifaci::frame::Frame::credit(
        rid,
        Some(stream_id),
        n,
        crate::bifaci::frame::CreditDirection::Response,
    );
    match switch.send_to_master(credit, None).await {
        Ok(()) => Ok(()),
        Err(crate::bifaci::relay_switch::RelaySwitchError::UnknownRequest(rid)) => {
            tracing::debug!(
                rid = %rid,
                context,
                "upstream grant arrived after the request terminated — moot, not an error"
            );
            Ok(())
        }
        Err(e) => Err(ExecutionError::HostError(format!("{context}: {e}"))),
    }
}

/// What the value a step forwards down a pipelined hop is, when its stream's
/// label cannot say it: for a step that passes on or patches what it is sent
/// (`effect=none`, `effect=patch`), what its node holds in `holds`. `None` for
/// a step whose main output is given: its audited label is what it gives.
/// The label of what `step` is sent on its main input, from the labels of the
/// nodes it reads: its node's label, or for a gather the least type holding
/// every member's. A step whose main input nothing is wired into, and a gather
/// of no members, is fed nothing that says more than its declared `in=`.
fn main_input_label(
    step: &ResolvedStep,
    labels: &HashMap<String, crate::MediaUrn>,
) -> Result<crate::MediaUrn, ExecutionError> {
    let declared_in = step.cap.urn.in_media_urn().map_err(|e| {
        ExecutionError::HostError(format!(
            "step '{}': cap '{}' declares an input that is not a media URN: {e}",
            step.node, step.cap_urn
        ))
    })?;
    let mut main = None;
    for input in &step.inputs {
        let stream = crate::MediaUrn::from_string(&input.stream_urn).map_err(|e| {
            ExecutionError::HostError(format!(
                "step '{}' is sent a stream under '{}', which is not a media URN: {e}",
                step.node, input.stream_urn
            ))
        })?;
        if stream.is_equivalent(&declared_in) {
            main = Some(&input.source);
            break;
        }
    }
    let label_of = |node: &String| {
        labels.get(node).cloned().ok_or_else(|| {
            ExecutionError::HostError(format!(
                "step '{}' reads '{node}', whose value has no label",
                step.node
            ))
        })
    };
    match main {
        None => Ok(declared_in),
        Some(StepSource::Node(node)) => label_of(node),
        Some(StepSource::Gather(nodes)) if nodes.is_empty() => Ok(declared_in),
        Some(StepSource::Gather(nodes)) => Ok(crate::MediaUrn::least_upper_bound(
            &nodes.iter().map(label_of).collect::<Result<Vec<_>, _>>()?,
        )),
    }
}

/// Execute ONE pipelined chain of steps as a live pipeline: the head's inputs
/// are read from `ctx`'s materialised node_data ([`send_step_input`] sends
/// one stream per input — none for a step nothing is wired into),
/// intermediate hops stream cap-to-cap through [`forward_frames`] with
/// per-hop credit, and every kept output of the last step is collected into
/// its sink in `slots`. Returns one [`SinkResult`] per slot, with the label of
/// what it holds. Progress is scaled into
/// `[progress_base, progress_base + progress_span]`.
///
/// Labels follow the values (13.2 §Response media labeling): the head is fed
/// the labels `ctx` holds, and each hop, once its producer's stream has
/// started, hands the label of what it forwards to the hop after it.
#[allow(clippy::too_many_arguments)]
async fn run_step_chain(
    ctx: &ExecutionContext,
    chain: &[&ResolvedStep],
    contracts: &[super::stream_io::ResponseContract],
    cap_arguments: &HashMap<String, Vec<(String, Vec<u8>)>>,
    progress_fn: Option<&CapProgressFn>,
    progress_base: f32,
    progress_span: f32,
    step_progress_fn: Option<&CapStepProgressFn>,
    log_fn: Option<&PipelineLogFn>,
    note_fn: Option<&RunNoteFn>,
    body_index: Option<usize>,
    stall_tracker: Option<Arc<PipelineProgressTracker>>,
    slots: &mut [SinkSlot],
    activity_timeout_secs: u64,
    observer: Option<&dyn super::stream_io::FlowObserver>,
    cancel: Option<&RunCancel>,
) -> Result<Vec<SinkResult>, ExecutionError> {
    use tokio::sync::mpsc;

    let n = chain.len();

    // Per-step progress base within this chain, scaled into the chain's span.
    let step_base = |i: usize| progress_base + progress_span * (i as f32 / n as f32);
    let step_weight = progress_span / n as f32;

    let switch = ctx.switch().clone();
    let max_chunk = ctx.max_chunk();
    let initial_credit = switch.limits().await.initial_credit;

    // ── Labels: what each step is fed on its main input ──
    // The head's is what the nodes it reads hold; each later step's is said
    // by the hop that feeds it, once its producer's stream has started.
    let head_label = main_input_label(chain[0], ctx.node_label())
        .map_err(|e| e.at_step(&chain[0].token_id))?;
    let mut input_labels: Vec<super::stream_io::InputLabel> =
        vec![super::stream_io::InputLabel::Known(head_label)];
    let mut label_senders: Vec<tokio::sync::oneshot::Sender<crate::MediaUrn>> =
        Vec::with_capacity(n - 1);
    for _ in 1..n {
        let (said, coming) = tokio::sync::oneshot::channel();
        label_senders.push(said);
        input_labels.push(super::stream_io::InputLabel::Coming(coming));
    }
    let mut input_labels = input_labels.into_iter();
    let mut label_senders = label_senders.into_iter();

    // ── Step 1: Set up all cap invocations ──
    // Each execute_cap sends REQ and returns (rid, response_rx). Each invocation
    // gets a CreditRouter: inbound CREDIT frames on its response channel route to
    // the gates registered by whoever feeds that cap (L14).
    let mut invocations: Vec<(MessageId, mpsc::UnboundedReceiver<Frame>, String)> =
        Vec::with_capacity(n);
    let mut credit_routers: Vec<crate::bifaci::credit::CreditRouter> = Vec::with_capacity(n);
    // The taps of the device feeds the host streams to the head: a failed
    // chain closes them, so the sender ends with the chain however the feed
    // is read, and the device is released. What they give reaches every step of
    // the chain, so each keeps what it captures while a step of it starts.
    let head_feed_taps: Vec<crate::bifaci::live_feed::LiveFeedHandle> = chain[0]
        .source_nodes()
        .filter_map(|node| ctx.node_feed().get(node))
        .map(|input| input.feed.handle().clone())
        .collect();
    for step in chain {
        let cap_urn = &step.cap_urn;
        // A freshly attached cartridge host's cartridge is started and checked
        // by the switch's identity probe before its caps route. Wait while
        // that is under way, until some master advertises a cap this request
        // is dispatchable to (`find_master_for_cap` matches by tagged-URN
        // dispatchability, never string equality). On the engine's long-lived
        // switch the cap is already present and this returns at once; a
        // cartridge that could not be started, and a cap nothing provides,
        // are said at once too.
        if let Err(not_ready) = switch.wait_for_cap(&step.cap.urn, CAP_DISPATCH_READY_TIMEOUT).await {
            return Err(ExecutionError::HostError(format!("execute_cap '{cap_urn}': {not_ready}")).at_step(&step.token_id));
        }
        let (rid, rx) = switch
            .execute_cap(cap_urn, vec![], "application/cbor")
            .await
            .map_err(|e| match e {
                // Preserve the switch's classification instead of flattening
                // every switch failure into `internal`.
                crate::bifaci::relay_switch::RelaySwitchError::CartridgeUnavailable(details) => {
                    ExecutionError::CartridgeUnavailable {
                        cap_urn: cap_urn.clone(),
                        details,
                    }
                }
                other => {
                    ExecutionError::HostError(format!("execute_cap '{}': {}", cap_urn, other))
                }
            })
            .map_err(|e| e.at_step(&step.token_id))?;
        // Correlate this invocation to its strand step for the run's live flow
        // snapshots (L8): the only point where both ids exist.
        if let Some(obs) = observer {
            obs.record(&rid, &step.token_id);
        }
        invocations.push((rid, rx, cap_urn.clone()));
        credit_routers.push(crate::bifaci::credit::CreditRouter::reading(
            head_feed_taps.iter().map(|tap| tap.step()).collect(),
        ));
    }

    // The chain HEAD is FEED-BEARING when any of its inputs is a live
    // reference: the selector we send it resolves into a tap of the receiving
    // cartridge's own family. It is HOST-FED when any of its inputs is a
    // device feed the host opened: the host holds that tap. Recorded so the
    // stop-input control (15.2 §Runs Stop) sends a CloseStream to exactly the
    // feed-bearing requests, closes the host's taps, and awaits both kinds'
    // terminals, without touching other requests.
    if let Some(obs) = observer {
        if chain[0]
            .source_nodes()
            .any(|node| ctx.node_live_reference().contains_key(node))
        {
            obs.record_feed_bearing(&invocations[0].0);
        }
        if chain[0].source_nodes().any(|node| ctx.node_feed().contains_key(node)) {
            obs.record_host_fed(&invocations[0].0);
        }
    }

    // ── Step 2: Start the frame pump ──
    // Reads the switch's masters to route peer requests. Without this,
    // cartridge→cartridge peer calls would deadlock. The pump is stopped, at
    // once, when the chain is collected — never aborted (aborting can drop a
    // frame mid-route).
    let pump = crate::bifaci::relay_switch::FramePump::start(switch.clone(), "pipeline pump");

    // A chain fault channel: the FIRST task of the chain to fail (input send
    // or an intermediate forward) reports its step and error here, so the
    // terminal collect does not sit waiting for an END that will never come
    // while an upstream cap has already failed — the chain is torn down the
    // moment the originating failure is known (design: teardown before join).
    let (chain_fault_tx, mut chain_fault_rx) =
        mpsc::unbounded_channel::<(usize, ExecutionError)>();

    // ── Step 3: Feed the first step's input CONCURRENTLY (L15) ──
    let send_task = {
        let switch = switch.clone();
        let fault_tx = chain_fault_tx.clone();
        let first_rid = invocations[0].0.clone();
        let first_step = chain[0].clone();
        let cap_arguments = cap_arguments.clone();
        let node_data = ctx.node_data().clone();
        let node_meta = ctx.node_meta().clone();
        let node_is_sequence = ctx.node_is_sequence().clone();
        let node_live_reference = ctx.node_live_reference().clone();
        let node_feed = ctx.node_feed().clone();
        let node_spool = ctx.node_spool().clone();
        let router = credit_routers[0].clone();
        tokio::spawn(async move {
            let result = send_step_input(
                &switch,
                &first_rid,
                &first_step,
                &cap_arguments,
                &node_data,
                &node_meta,
                &node_is_sequence,
                &node_live_reference,
                &node_feed,
                &node_spool,
                max_chunk,
                Some((&router, initial_credit)),
            )
            .await;
            // The typed error travels on the fault channel (it is not
            // Clone); the join handle only says whether the task faulted.
            match result {
                Ok(()) => Ok(()),
                Err(e) => {
                    let _ = fault_tx.send((0, e));
                    Err(())
                }
            }
        })
    };

    // ── Step 4: Spawn forwarding tasks for intermediate steps ──
    let mut forwarding_handles: Vec<tokio::task::JoinHandle<Result<(), ()>>> = Vec::new();
    for i in 0..(n - 1) {
        let next_rid = invocations[i + 1].0.clone();
        let next = chain[i + 1];
        let prev_cap_urn = invocations[i].2.clone();
        let prev_contract = contracts[i].clone();

        // The downstream cap demuxes input streams by arg URN equivalence
        // (spec 13.2) — every stream the orchestrator sends is labeled with
        // the input's declared stream URN (`send_step_input` does this for
        // chain heads). The pipelined hop must do the same: a step inside a
        // chain has ONE input stream, its producer's main output, and
        // STREAM_START is relabeled from the producer's (richer) output URN
        // to that stream URN.
        let prev_node = &chain[i].node;
        let next_in_media = match next.inputs.as_slice() {
            [input] if input.source == StepSource::Node(prev_node.clone()) => {
                input.stream_urn.clone()
            }
            _ => {
                return Err(ExecutionError::HostError(format!(
                    "pipelined forward: chain wiring bug — step '{}' (cap '{}') is not fed \
                     by exactly the main output of '{}'",
                    next.node, next.cap_urn, prev_node
                )));
            }
        };

        let prev_input = input_labels
            .next()
            .expect("every step of the chain has the label of its main input");
        let forwarded_label = label_senders
            .next()
            .expect("every hop says the label of what it forwards");

        let (dummy_tx, dummy_rx) = mpsc::unbounded_channel();
        let taken_rx = std::mem::replace(&mut invocations[i].1, dummy_rx);
        drop(dummy_tx);

        let fwd_switch = switch.clone();
        let extra_args: Vec<(String, Vec<u8>)> = cap_arguments
            .get(&next.node)
            .cloned()
            .unwrap_or_default();

        let step_token_id = chain[i].token_id.clone();
        let fwd_step_token_id = step_token_id.clone();
        let pfn: Option<CapProgressFn> = progress_fn.map(|parent| {
            let base = step_base(i);
            let weight = step_weight;
            let mapper = ProgressMapper::new(parent, base, weight);
            let mapper = match step_progress_fn {
                Some(sink) => mapper.with_step_sink(sink, &step_token_id),
                None => mapper,
            };
            mapper.as_cap_progress_fn()
        });
        let fwd_max_chunk = max_chunk;
        let fwd_log_fn = log_fn.cloned();
        let fwd_note_fn = note_fn.cloned();
        let fwd_body_index = body_index;
        let fwd_stall_tracker = stall_tracker.clone();
        let prev_rid = invocations[i].0.clone();
        let router_up = credit_routers[i].clone();
        let router_down = credit_routers[i + 1].clone();

        let fault_tx = chain_fault_tx.clone();
        let fault_index = i;
        forwarding_handles.push(tokio::spawn(async move {
            let result = forward_frames(
                taken_rx,
                &fwd_switch,
                prev_rid,
                next_rid,
                router_up,
                router_down,
                initial_credit,
                &extra_args,
                fwd_max_chunk,
                pfn.as_ref(),
                &prev_cap_urn,
                prev_contract,
                &fwd_step_token_id,
                &next_in_media,
                prev_input,
                forwarded_label,
                fwd_log_fn.as_ref(),
                fwd_note_fn.as_ref(),
                fwd_body_index,
                fwd_stall_tracker,
                activity_timeout_secs,
            )
            .await;
            match result {
                Ok(()) => Ok(()),
                Err(e) => {
                    let _ = fault_tx.send((fault_index, e));
                    Err(())
                }
            }
        }));
    }
    drop(chain_fault_tx);

    // ── Step 5: Collect the last step's outputs ──
    let last_idx = n - 1;
    let last_cap_urn_owned = invocations[last_idx].2.clone();
    let last_cap_urn = last_cap_urn_owned.as_str();
    let last_rid = invocations[last_idx].0.clone();
    let (dummy_tx2, dummy_rx2) = mpsc::unbounded_channel();
    let taken_last_rx = std::mem::replace(&mut invocations[last_idx].1, dummy_rx2);
    drop(dummy_tx2);

    let last_step_token_id = chain[last_idx].token_id.clone();
    let mut last_input = input_labels
        .next()
        .expect("the last step has the label of its main input");
    let last_pfn: Option<CapProgressFn> = progress_fn.map(|parent| {
        let base = step_base(last_idx);
        let weight = step_weight;
        let mapper = ProgressMapper::new(parent, base, weight);
        let mapper = match step_progress_fn {
            Some(sink) => mapper.with_step_sink(sink, &last_step_token_id),
            None => mapper,
        };
        mapper.as_cap_progress_fn()
    });

    // Terminal credit plumbing: grant the last cap's output as we consume it, and
    // route its inbound CREDIT frames to the gates feeding it (L10/L14).
    let terminal_plumbing = {
        let grant_switch = switch.clone();
        let grant_rid = last_rid.clone();
        let grant: super::stream_io::CreditGrantFn = Arc::new(move |stream_id, n| {
            let switch = grant_switch.clone();
            let rid = grant_rid.clone();
            tokio::spawn(async move {
                let frame = Frame::credit(
                    rid,
                    stream_id,
                    n,
                    crate::bifaci::frame::CreditDirection::Response,
                );
                match switch.send_to_master(frame, None).await {
                    Ok(()) => {}
                    Err(crate::bifaci::relay_switch::RelaySwitchError::UnknownRequest(rid)) => {
                        // The request terminated while this grant was in
                        // flight — the ordinary teardown race, moot.
                        tracing::debug!(
                            rid = %rid,
                            "[pipeline] terminal grant after termination — moot"
                        );
                    }
                    Err(e) => {
                        // Any OTHER failure is a real host problem; a debug
                        // line would bury it. It cannot propagate from this
                        // spawned task, so it is at least loud.
                        tracing::error!("[pipeline] terminal grant failed: {}", e);
                    }
                }
            });
        });
        super::stream_io::CreditPlumbing {
            router: credit_routers[last_idx].clone(),
            grant,
            window: initial_credit,
        }
    };

    // Scoped so the collect future (which holds the sinks' `&mut`) is
    // dropped the moment the race resolves.
    let collect_result: Result<Vec<super::stream_io::CollectedOutput>, ExecutionError> = {
    let mut sinks: Vec<super::stream_io::OutputSink<'_>> = slots
        .iter_mut()
        .map(|slot| super::stream_io::OutputSink {
            output: slot.declared,
            writer: slot
                .writer
                .as_mut()
                .map(|w| w.as_mut() as &mut dyn super::stream_io::IncrementalWriter),
            spool: slot
                .spool
                .as_mut()
                .map(|s| s as &mut dyn super::stream_io::IncrementalWriter),
        })
        .collect();
    let collect = super::stream_io::collect_response(
        taken_last_rx,
        last_pfn.as_ref(),
        last_cap_urn,
        &contracts[last_idx],
        &last_step_token_id,
        log_fn,
        note_fn,
        body_index,
        stall_tracker.as_ref(),
        &mut sinks,
        activity_timeout_secs,
        Some(&terminal_plumbing),
        &mut last_input,
    );
    let map_collect_err = |e: super::stream_io::StreamIoError| match e {
        // The terminal cap failure keeps its declared identity
        // (docs/failure-taxonomy.md) — never flattened into HostError.
        super::stream_io::StreamIoError::Terminal {
            cap_urn,
            code,
            class,
            details,
            arg_urn,
            hint,
        } => ExecutionError::CartridgeExecutionFailed {
            cap_urn,
            code,
            class,
            details,
            arg_urn,
            hint,
        }
        .at_step(&last_step_token_id),
        // An effect-contract violation keeps its typed identity (the audit
        // fired at receipt inside collect) — never flattened into HostError.
        super::stream_io::StreamIoError::EffectContract {
            cap_urn,
            effect,
            runtime_input,
            expected,
            actual,
        } => ExecutionError::EffectContractViolation {
            cap_urn,
            effect,
            runtime_input,
            expected,
            actual,
        }
        .at_step(&last_step_token_id),
        super::stream_io::StreamIoError::StreamContract {
            cap_urn,
            declared_is_sequence,
            declared_streaming,
            emitted_is_sequence,
            emitted_unbounded,
        } => ExecutionError::StreamContractViolation {
            cap_urn,
            declared_is_sequence,
            declared_streaming,
            emitted_is_sequence,
            emitted_unbounded,
        }
        .at_step(&last_step_token_id),
        super::stream_io::StreamIoError::OutputContract { cap_urn, detail } => {
            ExecutionError::OutputContractViolation { cap_urn, detail }.at_step(&last_step_token_id)
        }
        other => ExecutionError::HostError(other.to_string()),
    };

    // The terminal collect, the chain's fault channel and the run's failure
    // signal race: whichever speaks first decides the chain. An upstream
    // failure wins immediately — the terminal is not awaited for an END that
    // cannot come — and so does a failure elsewhere in the run.
    let mut collect = std::pin::pin!(collect);
    let mut faults_open = true;
    loop {
        tokio::select! {
            biased;
            fault = chain_fault_rx.recv(), if faults_open => match fault {
                Some((i, e)) => break Err(e.at_step(&chain[i].token_id)),
                // Every upstream task finished without fault; the terminal
                // collect alone decides from here.
                None => faults_open = false,
            },
            cause = async {
                match cancel {
                    Some(cancel) => cancel.raised().await,
                    None => std::future::pending().await,
                }
            } => break Err(ExecutionError::Collateral {
                class: cause.class,
                detail: cause.detail,
            }),
            collected = &mut collect => break collected.map_err(map_collect_err),
        }
    }
    };

    // ── Step 6: Teardown BEFORE join ──
    //
    // On failure the chain is torn down FIRST: every still-live request of
    // this chain is cancelled as COLLATERAL of the failing step (the cause
    // names it), live feeds close, credit waiters release. Only then are the
    // send/forward tasks joined — they end promptly because their requests
    // are gone, so a live source upstream of a failed cap can never hold the
    // run in RUNNING. The ORIGINATING error is what this chain returns; the
    // collateral errors the joined tasks report are consequences, not causes.
    let teardown = |originating: &ExecutionError| {
        // The collateral cancel carries the ORIGINATING failure's class: the
        // cancelled steps are consequences of that failure, attributed to
        // whatever it was attributed to — never to the user, never "ours"
        // because a cancel happened. A chain stopped by a failure elsewhere in
        // the run passes that failure's cause on as it was given.
        let cause = match originating {
            ExecutionError::Collateral { class, detail } => CollateralCause {
                class: *class,
                detail: detail.clone(),
            },
            other => CollateralCause::of(other),
        };
        // A person's abort is the user's own cancel, never the collateral of
        // anything: the requests end CANCELLED, as an operator's cancel does.
        let reason = if cause.class == crate::failure::AttributionClass::User {
            crate::bifaci::frame::CancelReason::user(false)
        } else {
            crate::bifaci::frame::CancelReason::collateral(cause.class, cause.detail)
        };
        let switch = switch.clone();
        let rids: Vec<MessageId> = invocations.iter().map(|(rid, _, _)| rid.clone()).collect();
        async move {
            for rid in &rids {
                switch.cancel_request(rid, &reason).await;
            }
        }
    };
    if let Err(e) = &collect_result {
        teardown(e).await;
        for tap in &head_feed_taps {
            tap.discard();
        }
    }

    for ((rid, _, _), router) in invocations.iter().zip(credit_routers.iter()) {
        router.close_request(rid, "terminal");
    }
    let _ = pump.stop().await;

    // Join: a task's own error is on the fault channel (drained below, in
    // fault order); a join failure is a panic, reported as its own error.
    let mut first_error: Option<ExecutionError> = None;
    if let Err(e) = send_task.await {
        first_error.get_or_insert(
            ExecutionError::HostError(format!("Input send task panicked: {}", e))
                .at_step(&chain[0].token_id),
        );
    }
    for (i, handle) in forwarding_handles.into_iter().enumerate() {
        if let Err(e) = handle.await {
            first_error.get_or_insert(
                ExecutionError::HostError(format!("Forwarding task {} panicked: {}", i, e))
                    .at_step(&chain[i].token_id),
            );
        }
    }
    // Every sender is gone once the tasks are joined, so this drains to None.
    while let Some((i, e)) = chain_fault_rx.recv().await {
        let e = e.at_step(&chain[i].token_id);
        if first_error.is_none() {
            first_error = Some(e);
        } else {
            tracing::debug!(error = %e, "[pipeline] further chain fault after the first");
        }
    }

    let collected = match collect_result {
        Ok(ok) => {
            if let Some(err) = first_error {
                // The chain broke upstream after the terminal had already
                // ENDed — a terminal END is not trustworthy. Tear down the
                // chain as collateral of that failure and fail hard with it.
                teardown(&err).await;
                return Err(err);
            }
            ok
        }
        Err(e) => {
            if let Some(consequence) = first_error {
                tracing::debug!(
                    originating = %e,
                    consequence = %consequence,
                    "[pipeline] chain torn down; joined task reported a consequence of the originating failure"
                );
            }
            return Err(e);
        }
    };

    if let Some(pfn) = &progress_fn {
        pfn(progress_base + progress_span, last_cap_urn, "Completed");
    }

    // ── Step 7: Decode each kept output ──
    //
    // A writer present (or the spool engaged) ⇒ the data is on disk, no
    // in-memory items. An output that did not fire has none either. Otherwise
    // decode the accumulated bytes (CBOR transport stripped).
    let mut results: Vec<SinkResult> = Vec::with_capacity(slots.len());
    for (slot, output) in slots.iter().zip(collected) {
        let on_disk = slot.writer.is_some() || slot.spool.as_ref().is_some_and(|s| s.engaged());
        let items = if on_disk || !output.fired {
            Vec::new()
        } else {
            super::stream_io::decode_terminal_output(&output.bytes, output.is_sequence)
                .map_err(|e| ExecutionError::HostError(e.to_string()).at_step(&last_step_token_id))?
        };
        results.push(SinkResult {
            items,
            is_sequence: output.is_sequence.unwrap_or(false),
            meta: output.meta,
            fired: output.fired,
            label: output.label,
        });
    }
    Ok(results)
}

/// Send a step's input frames from `node_data`: one named STREAM per input,
/// then the step's argument values, then END. A step nothing is wired into
/// is sent its argument values and END. Provenance meta on a source node is
/// forwarded on STREAM_START. Every source node MUST carry a sequence flag —
/// a missing flag is a wiring bug and fails hard.
#[allow(clippy::too_many_arguments)]
async fn send_step_input(
    switch: &Arc<RelaySwitch>,
    rid: &MessageId,
    step: &ResolvedStep,
    cap_arguments: &HashMap<String, Vec<(String, Vec<u8>)>>,
    node_data: &HashMap<String, Vec<u8>>,
    node_meta: &HashMap<String, crate::StreamMeta>,
    node_is_sequence: &HashMap<String, bool>,
    node_live_reference: &HashMap<String, String>,
    node_feed: &HashMap<String, crate::orchestrator::host_feed::FeedInput>,
    node_spool: &HashMap<String, std::path::PathBuf>,
    max_chunk: usize,
    credit: Option<(&crate::bifaci::credit::CreditRouter, u64)>,
) -> Result<(), ExecutionError> {
    /// Where a node's value is read from.
    enum Held<'a> {
        Mem(&'a [u8]),
        /// The value lives in a disk spool (an unbounded intermediate at a
        /// materialisation boundary) — streamed, never loaded.
        Spool(&'a std::path::Path),
    }
    let held = |node: &'_ str| -> Result<(Held<'_>, bool), ExecutionError> {
        let data = match node_spool.get(node) {
            Some(path) => Held::Spool(path.as_path()),
            None => Held::Mem(
                node_data
                    .get(node)
                    .ok_or_else(|| {
                        ExecutionError::HostError(format!(
                            "Missing input data at node '{}' for cap '{}'",
                            node, step.cap_urn
                        ))
                    })?
                    .as_slice(),
            ),
        };
        let is_sequence = *node_is_sequence.get(node).ok_or_else(|| {
            ExecutionError::HostError(format!(
                "Missing sequence flag at node '{}' for cap '{}'. Either the input \
                 map was constructed without a flag for this node, or an intermediate \
                 cap completed without setting its sequence flag — both are bugs.",
                node, step.cap_urn,
            ))
        })?;
        Ok((data, is_sequence))
    };

    let extra_args = cap_arguments
        .get(&step.node)
        .map(|v| v.as_slice())
        .unwrap_or(&[]);

    // The cartridge tells its inputs apart by stream URN (tagged-URN
    // equivalence), so exactly ONE stream per distinct URN may go out: an
    // input stream, a live reference and an argument value never share one.
    let mut sent_urns: Vec<crate::MediaUrn> = Vec::new();
    let mut claim = |urn_str: &str, what: &str| -> Result<(), ExecutionError> {
        let urn = crate::MediaUrn::from_string(urn_str).map_err(|e| {
            ExecutionError::HostError(format!(
                "{what} URN '{urn_str}' for cap '{}' is not a valid media URN: {e}",
                step.cap_urn
            ))
        })?;
        if sent_urns.iter().any(|sent| sent.is_equivalent(&urn)) {
            return Err(ExecutionError::HostError(format!(
                "cap '{}' would receive two input streams with the same URN '{urn_str}'; \
                 each stream carries a distinct URN — a cap has one main input, each arg \
                 one stream, and an arg a node is wired into takes no value beside it",
                step.cap_urn
            )));
        }
        sent_urns.push(urn);
        Ok(())
    };

    for input in &step.inputs {
        match &input.source {
            // A device feed the host opened: its items are streamed to the
            // step as its ordinary input stream, labelled with what they are
            // (13.2 §Live feeds).
            StepSource::Node(node) if node_feed.contains_key(node) => {
                let input = &node_feed[node];
                claim(&input.stream_urn, "input stream")?;
                let reader = input.feed.take(&format!("step '{}'", step.node))?;
                super::stream_io::send_feed_stream(
                    switch,
                    rid,
                    &input.stream_urn,
                    reader,
                    input.feed.reference_urn(),
                    input.live,
                    input.keep.as_deref(),
                    max_chunk,
                    credit,
                )
                .await
                .map_err(|e| match e {
                    super::stream_io::StreamIoError::LiveInput { code, class, details } => {
                        ExecutionError::LiveInputFailed { code, class, details }
                    }
                    other => ExecutionError::HostError(other.to_string()),
                })?;
            }
            StepSource::Node(node) => {
                let (data, is_sequence) = held(node)?;
                let meta = node_meta.get(node);
                // A live-feed reference node of a cartridge's own family sends
                // its selector labeled with the REFERENCE urn — never
                // relabeled to the input's stream URN — so the receiving
                // cartridge's demux intercepts it and resolves its family
                // (13.2 §Reference Media). The reference is ONE record: wire
                // is_sequence=false regardless of the node's content
                // cardinality.
                let (stream_urn, is_sequence) = match node_live_reference.get(node) {
                    Some(reference_urn) => (reference_urn.as_str(), false),
                    None => (input.stream_urn.as_str(), is_sequence),
                };
                claim(stream_urn, "input stream")?;
                match data {
                    Held::Mem(bytes) => super::stream_io::send_one_stream(
                        switch,
                        rid,
                        stream_urn,
                        bytes,
                        meta.cloned(),
                        is_sequence,
                        max_chunk,
                        credit,
                    )
                    .await,
                    Held::Spool(path) => super::stream_io::send_file_stream(
                        switch,
                        rid,
                        stream_urn,
                        path,
                        meta.cloned(),
                        is_sequence,
                        max_chunk,
                        credit,
                    )
                    .await,
                }
                .map_err(|e| ExecutionError::HostError(e.to_string()))?;
            }
            // A gather: the members' values in order as ONE sequence. A single
            // value contributes one item, a sequence its items, and a SPOOLED
            // member (an ended unbounded intermediate) streams its data from
            // the file — a gather never re-buffers an unbounded stream into
            // memory. No members is an empty sequence.
            StepSource::Gather(nodes) => {
                claim(&input.stream_urn, "input stream")?;
                let mut members: Vec<super::stream_io::GatherMember> =
                    Vec::with_capacity(nodes.len());
                for node in nodes {
                    if node_feed.contains_key(node) {
                        return Err(ExecutionError::HostError(format!(
                            "cap '{}' gathers live source '{}' — a device feed is streamed to \
                             the one cap that reads it, never gathered",
                            step.cap_urn, node
                        )));
                    }
                    if node_live_reference.contains_key(node) {
                        return Err(ExecutionError::HostError(format!(
                            "cap '{}' gathers live-feed reference '{}' — a device capture \
                             is resolved by the one cap it is sent to, never gathered",
                            step.cap_urn, node
                        )));
                    }
                    let (data, is_sequence) = held(node)?;
                    members.push(match data {
                        Held::Mem(bytes) => super::stream_io::GatherMember::Memory {
                            data: bytes.to_vec(),
                            is_sequence,
                        },
                        Held::Spool(path) => super::stream_io::GatherMember::Spooled {
                            path: path.to_path_buf(),
                            is_sequence,
                        },
                    });
                }
                super::stream_io::send_gathered_stream(
                    switch,
                    rid,
                    &input.stream_urn,
                    members,
                    max_chunk,
                    credit,
                )
                .await
                .map_err(|e| ExecutionError::HostError(e.to_string()))?;
            }
        }
    }
    for (media_urn, data) in extra_args {
        claim(media_urn, "argument")?;
        super::stream_io::send_one_stream(
            switch, rid, media_urn, data, None, false, max_chunk, credit,
        )
        .await
        .map_err(|e| ExecutionError::HostError(e.to_string()))?;
    }

    let end_frame = Frame::end(rid.clone(), None);
    switch
        .send_to_master(end_frame, None)
        .await
        .map_err(|e| ExecutionError::HostError(format!("END: {}", e)))?;

    Ok(())
}

/// Forward one cap's response frames live into the next cap's input, re-stamping
/// request/stream ids for wire fidelity. STREAM_START is relabeled from the
/// producer's output URN to `next_in_media` — the downstream edge's declared
/// input arg URN — because the consumer demuxes args by URN equivalence
/// (spec 13.2). The value keeps its own label: what the producer's audited
/// emission says, or what its effect makes of `prev_input` (the label of
/// what the producer was fed). That label must satisfy `next_in_media` (a
/// value that does not is a wiring bug, failed hard), and it is handed to the
/// next hop through `forwarded_label`. Credit flows both ways per hop (L10/L14):
/// forwarded chunks acquire from the downstream cap's window; consumed upstream
/// chunks are granted back. On the upstream END, the next group's extra-arg
/// streams are sent, then END. LOG frames drive progress/log callbacks. Activity
/// silence surfaces as a one-shot warning — never an abort (long caps are legit;
/// cancellation is the user's explicit path).
#[allow(clippy::too_many_arguments)]
async fn forward_frames(
    mut prev_rx: tokio::sync::mpsc::UnboundedReceiver<Frame>,
    switch: &Arc<RelaySwitch>,
    prev_rid: MessageId,
    next_rid: MessageId,
    router_up: crate::bifaci::credit::CreditRouter,
    router_down: crate::bifaci::credit::CreditRouter,
    initial_credit: u64,
    extra_args: &[(String, Vec<u8>)],
    max_chunk: usize,
    progress_fn: Option<&CapProgressFn>,
    prev_cap_urn: &str,
    prev_contract: super::stream_io::ResponseContract,
    prev_step_token_id: &StepToken,
    next_in_media: &str,
    mut prev_input: super::stream_io::InputLabel,
    forwarded_label: tokio::sync::oneshot::Sender<crate::MediaUrn>,
    log_fn: Option<&PipelineLogFn>,
    note_fn: Option<&RunNoteFn>,
    body_index: Option<usize>,
    stall_tracker: Option<Arc<PipelineProgressTracker>>,
    activity_timeout_secs: u64,
) -> Result<(), ExecutionError> {
    use crate::bifaci::credit::CreditGate;
    use std::time::Duration;

    let target_arg_urn = crate::MediaUrn::from_string(next_in_media).map_err(|e| {
        ExecutionError::HostError(format!(
            "pipelined forward: downstream arg URN '{}' is not a valid media URN: {}",
            next_in_media, e
        ))
    })?;

    // The producer's emission is audited against its declared effect
    // contract BEFORE the relabel below — the relabel deliberately coarsens
    // the label to the downstream declared arg URN for demux (spec 13.2),
    // so an unaudited relabel would substitute the plan's belief for the
    // cartridge's claim and mask a lying cap.
    let mut effect_audit = super::stream_io::ResponseAudit::new(prev_cap_urn, prev_contract)
        .map_err(|e| ExecutionError::HostError(format!("pipelined forward: {}", e)))?;

    // The hop carries the producer's MAIN output. A stream of another output
    // is audited and consumed here — the producer is credited for it so it
    // never stalls on a window nobody reads — and is not forwarded.
    let mut consumed_only: HashMap<String, crate::bifaci::credit::CreditWindow> = HashMap::new();

    // Per upstream stream: its downstream stream id, the gate on the downstream
    // window, and the upstream window — what has been consumed of the producer
    // and is owed back to it as grants.
    let mut stream_id_map: HashMap<String, (String, Arc<CreditGate>, crate::bifaci::credit::CreditWindow)> =
        HashMap::new();
    let mut timer = super::stream_io::ActivityTimer::new(activity_timeout_secs);
    let mut activity_warning_logged = false;
    // Said once, when the producer's main stream starts.
    let mut forwarded_label = Some(forwarded_label);

    loop {
        let frame = tokio::time::timeout(Duration::from_millis(500), prev_rx.recv()).await;

        match frame {
            Ok(Some(frame)) => {
                if let Some(ref tracker) = stall_tracker {
                    tracker.touch();
                }
                activity_warning_logged = false;
                match frame.frame_type {
                    FrameType::StreamStart => {
                        timer.touch();
                        let prev_sid = frame.stream_id.clone().unwrap_or_default();

                        // The audit FIRST, on the producer's own claim: the
                        // stream must name a declared output and carry what
                        // that output carries, in its declared shape, before
                        // anything else touches it.
                        let output = effect_audit
                            .audit_stream_start(&frame)
                            .map_err(|e| match e {
                                super::stream_io::StreamIoError::EffectContract {
                                    cap_urn,
                                    effect,
                                    runtime_input,
                                    expected,
                                    actual,
                                } => ExecutionError::EffectContractViolation {
                                    cap_urn,
                                    effect,
                                    runtime_input,
                                    expected,
                                    actual,
                                },
                                super::stream_io::StreamIoError::StreamContract {
                                    cap_urn,
                                    declared_is_sequence,
                                    declared_streaming,
                                    emitted_is_sequence,
                                    emitted_unbounded,
                                } => ExecutionError::StreamContractViolation {
                                    cap_urn,
                                    declared_is_sequence,
                                    declared_streaming,
                                    emitted_is_sequence,
                                    emitted_unbounded,
                                },
                                super::stream_io::StreamIoError::OutputContract {
                                    cap_urn,
                                    detail,
                                } => ExecutionError::OutputContractViolation { cap_urn, detail },
                                other => ExecutionError::HostError(format!(
                                    "pipelined forward: {}",
                                    other
                                )),
                            })?;
                        if !effect_audit.contract().outputs()[output].main {
                            consumed_only.insert(
                                prev_sid,
                                crate::bifaci::credit::CreditWindow::new(initial_credit),
                            );
                            continue;
                        }

                        let new_sid = uuid::Uuid::new_v4().to_string();
                        let gate = Arc::new(CreditGate::new(initial_credit));
                        router_down.register(
                            next_rid.clone(),
                            Some(new_sid.clone()),
                            Arc::clone(&gate),
                        );
                        stream_id_map.insert(
                            prev_sid,
                            (
                                new_sid.clone(),
                                gate,
                                crate::bifaci::credit::CreditWindow::new(initial_credit),
                            ),
                        );

                        // What the value is: the producer's audited emission,
                        // or what its effect makes of what it was fed — a
                        // producer that passes on or patches what it is sent
                        // labels its stream from the declared in= it was sent
                        // under, which says less than what it was really sent.
                        let fed = prev_input.resolve().await.map_err(|e| {
                            ExecutionError::HostError(format!("pipelined forward: {}", e))
                        })?;
                        let label = effect_audit.value_label(output, &frame, &fed).map_err(|e| {
                            ExecutionError::HostError(format!("pipelined forward: {}", e))
                        })?;
                        // A value is complete in its tags; the arg it feeds is a
                        // declared type. So the value's label is asked to
                        // SATISFY the type, not to refine it as one type refines
                        // another. A violation is a wiring/type bug that must
                        // surface here, not as a missing-arg error inside the
                        // cartridge.
                        if !label.satisfies(&target_arg_urn) {
                            return Err(ExecutionError::HostError(format!(
                                "pipelined forward: cap '{}' gives '{}', which does not \
                                 conform to the downstream declared arg URN '{}'",
                                prev_cap_urn, label, next_in_media
                            )));
                        }
                        // The next step is fed this value: its label is what
                        // the next hop applies that step's effect to. That hop
                        // may already have failed and gone, which its own error
                        // reports.
                        if let Some(said) = forwarded_label.take() {
                            let _ = said.send(label);
                        }

                        // Then relabel the wire to the downstream edge's
                        // declared arg URN: the consumer matches input streams
                        // by arg-URN equivalence (spec 13.2). The relabel
                        // changes only the label the consumer demuxes by.
                        let mut new_frame = frame.clone();
                        new_frame.id = next_rid.clone();
                        new_frame.routing_id = None;
                        new_frame.seq = 0;
                        new_frame.stream_id = Some(new_sid);
                        new_frame.media_urn = Some(next_in_media.to_string());
                        switch.send_to_master(new_frame, None).await.map_err(|e| {
                            ExecutionError::HostError(format!("forward STREAM_START: {}", e))
                        })?;
                    }
                    FrameType::Chunk => {
                        timer.touch();
                        let prev_sid = frame.stream_id.clone().unwrap_or_default();
                        if let Some(upstream) = consumed_only.get(&prev_sid) {
                            if let Some(n) = upstream.consumed() {
                                send_upstream_credit(
                                    &switch,
                                    prev_rid.clone(),
                                    prev_sid.clone(),
                                    n,
                                    "consumed-output upstream CREDIT",
                                )
                                .await?;
                            }
                            continue;
                        }
                        let has_window = {
                            let (_, gate, _) = stream_id_map.get(&prev_sid).ok_or_else(|| {
                                ExecutionError::HostError(format!(
                                    "forward CHUNK: unknown stream_id '{}'",
                                    prev_sid
                                ))
                            })?;
                            match gate.try_acquire(1) {
                                Ok(w) => w,
                                // A closed downstream gate means the consumer's
                                // request terminated (Step 6 `close_request`) or was
                                // cancelled. By the credit contract the sender must
                                // stop; the cap's real outcome is carried by its own
                                // END/ERR (collected separately), so stopping here is
                                // success, not a forwarding failure. Turning it into an
                                // ExecutionError is what broke fan-in/fan-out chains
                                // (a cap that ends before draining its input closes the
                                // gate while the upstream is still forwarding).
                                Err(closed) => {
                                    tracing::debug!(
                                        "[pipeline] forwarding stops early: downstream credit gate closed ({})",
                                        closed.reason
                                    );
                                    return Ok(());
                                }
                            }
                        };
                        if !has_window {
                            // Flush-before-block (L10 corollary): the downstream
                            // acquire is about to wait, and the upstream producer
                            // may be stalled on exactly the sub-batch grants we hold.
                            for (flush_sid, (_, _, upstream)) in stream_id_map.iter() {
                                if let Some(n) = upstream.flush() {
                                    send_upstream_credit(
                                        &switch,
                                        prev_rid.clone(),
                                        flush_sid.clone(),
                                        n,
                                        "flush upstream CREDIT",
                                    )
                                    .await?;
                                }
                            }
                            let (_, gate, _) = stream_id_map.get(&prev_sid).ok_or_else(|| {
                                ExecutionError::HostError(format!(
                                    "forward CHUNK: unknown stream_id '{}'",
                                    prev_sid
                                ))
                            })?;
                            // Hard block on downstream credit — but never
                            // silently: this await is outside the main loop's
                            // 500ms heartbeat, so a starved credit edge here
                            // is otherwise invisible (the exact shape of the
                            // rare pipelined-chain deadlock). Surface the
                            // blocked state with its credit balance at the
                            // activity-timeout cadence while continuing to
                            // wait (L8: stalls are observable, never silent).
                            loop {
                                match tokio::time::timeout(
                                    Duration::from_secs(activity_timeout_secs.max(1)),
                                    gate.acquire(1),
                                )
                                .await
                                {
                                    Ok(Ok(())) => break,
                                    Ok(Err(closed)) => {
                                        // Downstream consumer terminated while we
                                        // waited for credit — stop forwarding
                                        // gracefully (see the try_acquire arm
                                        // above for the rationale).
                                        tracing::debug!(
                                            "[pipeline] forwarding stops early: downstream credit gate closed ({})",
                                            closed.reason
                                        );
                                        return Ok(());
                                    }
                                    Err(_elapsed) => {
                                        tracing::warn!(
                                            cap_urn = %prev_cap_urn,
                                            stream_id = %prev_sid,
                                            downstream_available = gate.available(),
                                            gate_closed = gate.is_closed(),
                                            "[pipeline] forwarder blocked on downstream credit for {}s — \
                                             the consumer is not consuming (or its grants are not arriving); \
                                             continuing to wait",
                                            activity_timeout_secs.max(1)
                                        );
                                    }
                                }
                            }
                        }
                        let (new_sid, _, upstream) =
                            stream_id_map.get(&prev_sid).ok_or_else(|| {
                                ExecutionError::HostError(format!(
                                    "forward CHUNK: unknown stream_id '{}'",
                                    prev_sid
                                ))
                            })?;

                        let mut new_frame = frame.clone();
                        new_frame.id = next_rid.clone();
                        new_frame.routing_id = None;
                        new_frame.seq = 0;
                        new_frame.stream_id = Some(new_sid.clone());
                        switch.send_to_master(new_frame, None).await.map_err(|e| {
                            ExecutionError::HostError(format!("forward CHUNK: {}", e))
                        })?;

                        if let Some(n) = upstream.consumed() {
                            send_upstream_credit(
                                &switch,
                                prev_rid.clone(),
                                prev_sid.clone(),
                                n,
                                "forward upstream CREDIT",
                            )
                            .await?;
                        }
                    }
                    FrameType::StreamEnd => {
                        timer.touch();
                        let prev_sid = frame.stream_id.as_deref().unwrap_or("");
                        if consumed_only.contains_key(prev_sid) {
                            continue;
                        }
                        let (new_sid, _, _) = stream_id_map.get(prev_sid).ok_or_else(|| {
                            ExecutionError::HostError(format!(
                                "forward STREAM_END: unknown stream_id '{}'",
                                prev_sid
                            ))
                        })?;

                        let mut new_frame = frame.clone();
                        new_frame.id = next_rid.clone();
                        new_frame.routing_id = None;
                        new_frame.seq = 0;
                        new_frame.stream_id = Some(new_sid.clone());
                        switch.send_to_master(new_frame, None).await.map_err(|e| {
                            ExecutionError::HostError(format!("forward STREAM_END: {}", e))
                        })?;
                    }
                    FrameType::Credit => {
                        router_up.grant(&frame);
                    }
                    FrameType::End => {
                        if frame.exit_code() != Some(0) {
                            let details = format!(
                                "Cap '{}' END without success: exit_code={:?}",
                                prev_cap_urn,
                                frame.exit_code()
                            );
                            return Err(ExecutionError::CartridgeExecutionFailed {
                                cap_urn: prev_cap_urn.to_string(),
                                code: None,
                                class: crate::failure::AttributionClass::Internal,
                                details,
                                arg_urn: None,
                                hint: None,
                            });
                        }
                        // A request that succeeded owes a stream for every
                        // required single value; a required sequence without
                        // one is empty. When that is the main output, the hop
                        // carries an empty sequence: the next step is sent a
                        // stream of no items, labelled as the downstream arg.
                        let empty = effect_audit.audit_end().map_err(|e| match e {
                            super::stream_io::StreamIoError::OutputContract { cap_urn, detail } => {
                                ExecutionError::OutputContractViolation { cap_urn, detail }
                            }
                            other => ExecutionError::HostError(format!("pipelined forward: {}", other)),
                        })?;
                        if let Some(&main) = empty
                            .iter()
                            .find(|&&index| effect_audit.contract().outputs()[index].main)
                        {
                            let fed = prev_input.resolve().await.map_err(|e| {
                                ExecutionError::HostError(format!("pipelined forward: {}", e))
                            })?;
                            let label = effect_audit.empty_sequence_label(main, &fed).map_err(|e| {
                                ExecutionError::HostError(format!("pipelined forward: {}", e))
                            })?;
                            if !label.satisfies(&target_arg_urn) {
                                return Err(ExecutionError::HostError(format!(
                                    "pipelined forward: cap '{}' gives '{}', which does not \
                                     conform to the downstream declared arg URN '{}'",
                                    prev_cap_urn, label, next_in_media
                                )));
                            }
                            if let Some(said) = forwarded_label.take() {
                                let _ = said.send(label);
                            }
                            let new_sid = uuid::Uuid::new_v4().to_string();
                            for frame in [
                                Frame::stream_start(
                                    next_rid.clone(),
                                    new_sid.clone(),
                                    next_in_media.to_string(),
                                    Some(true),
                                ),
                                Frame::stream_end(next_rid.clone(), new_sid.clone(), 0),
                            ] {
                                switch.send_to_master(frame, None).await.map_err(|e| {
                                    ExecutionError::HostError(format!("forward empty sequence: {}", e))
                                })?;
                            }
                        }
                        let final_progress = frame.final_progress().unwrap_or(1.0) as f32;
                        if let Some(pfn) = &progress_fn {
                            pfn(
                                final_progress,
                                prev_cap_urn,
                                frame.final_message().unwrap_or(""),
                            );
                        }
                        for (media_urn, data) in extra_args {
                            super::stream_io::send_one_stream(
                                switch,
                                &next_rid,
                                media_urn,
                                data,
                                None,
                                false,
                                max_chunk,
                                Some((&router_down, initial_credit)),
                            )
                            .await
                            .map_err(|e| ExecutionError::HostError(e.to_string()))?;
                        }
                        let end_frame = Frame::end(next_rid.clone(), None);
                        switch.send_to_master(end_frame, None).await.map_err(|e| {
                            ExecutionError::HostError(format!("forward END: {}", e))
                        })?;
                        return Ok(());
                    }
                    FrameType::Log => match frame.log_record().map_err(|error| {
                        ExecutionError::HostError(format!("Cap '{prev_cap_urn}' sent {error}"))
                    })? {
                        crate::LogRecord::Progress { progress, message } => {
                            timer.handle_log_level("progress");
                            if let Some(pfn) = &progress_fn {
                                pfn(progress, prev_cap_urn, message);
                            }
                        }
                        crate::LogRecord::Diagnostic {
                            level,
                            message,
                            class,
                            arg_urn,
                        } => {
                            timer.handle_log_level(level);
                            if let Some(lfn) = &log_fn {
                                let mut record = PipelineLogRecord::attributed(
                                    prev_step_token_id,
                                    prev_cap_urn,
                                    level,
                                    class,
                                    message,
                                );
                                record.meta = frame.meta.clone();
                                record.body_index = body_index;
                                record.arg_urn = arg_urn.map(str::to_string);
                                lfn(record);
                            }
                        }
                    },
                    FrameType::Err => {
                        let class = frame.attribution_class().map_err(|error| {
                            ExecutionError::HostError(format!(
                                "Cap '{}' emitted an invalid ERR frame: {}",
                                prev_cap_urn, error
                            ))
                        })?;
                        let code = frame.error_code().ok_or_else(|| {
                            ExecutionError::HostError(format!(
                                "Cap '{}' emitted an ERR frame without required text code",
                                prev_cap_urn
                            ))
                        })?;
                        let msg = frame
                            .error_message()
                            .ok_or_else(|| {
                                ExecutionError::HostError(format!(
                                    "Cap '{}' emitted an ERR frame without required text message",
                                    prev_cap_urn
                                ))
                            })?
                            .to_string();
                        let arg_urn = frame
                            .attribution_arg_urn()
                            .map_err(|error| {
                                ExecutionError::HostError(format!(
                                    "Cap '{}' emitted an invalid ERR frame: {}",
                                    prev_cap_urn, error
                                ))
                            })?
                            .map(str::to_string);
                        let hint = frame
                            .error_hint()
                            .map_err(|error| {
                                ExecutionError::HostError(format!(
                                    "Cap '{}' emitted an invalid ERR frame: {}",
                                    prev_cap_urn, error
                                ))
                            })?
                            .map(str::to_string);
                        return Err(ExecutionError::CartridgeExecutionFailed {
                            cap_urn: prev_cap_urn.to_string(),
                            code: Some(code.to_string()),
                            class,
                            details: msg,
                            arg_urn,
                            hint,
                        });
                    }
                    _ => {}
                }
            }
            Ok(None) => {
                let msg = format!("Cap '{}' response channel closed without END", prev_cap_urn);
                return Err(ExecutionError::HostError(msg));
            }
            Err(_timeout) => {
                for (prev_sid, (_, _, upstream)) in stream_id_map.iter() {
                    if let Some(n) = upstream.flush() {
                        send_upstream_credit(
                            &switch,
                            prev_rid.clone(),
                            prev_sid.clone(),
                            n,
                            "flush upstream CREDIT",
                        )
                        .await?;
                    }
                }
                if timer.is_expired() && !activity_warning_logged {
                    // Credit-state dump (L8): a silent pipelined stall is a
                    // starved credit edge somewhere in the per-hop loop; the
                    // per-stream gate balance and pending upstream grants
                    // name the starved edge directly. `available` is the
                    // downstream window this forwarder can still send into;
                    // `pending_upstream_grants` are consumed-but-ungranted
                    // credits the producer is owed (should be 0 after the
                    // flush above).
                    let credit_state: Vec<String> = stream_id_map
                        .iter()
                        .map(|(prev_sid, (new_sid, gate, upstream))| {
                            format!(
                                "stream {}→{}: downstream_available={} pending_upstream_grants={} gate_closed={}",
                                prev_sid,
                                new_sid,
                                gate.available(),
                                upstream.pending(),
                                gate.is_closed(),
                            )
                        })
                        .collect();
                    // A stall is the run's own observation, said once in its
                    // own form, never as a diagnostic (13.4); the credit
                    // state that locates a starved edge is the debug detail.
                    if let Some(note_fn) = note_fn {
                        note_fn(RunNote::Stalled {
                            step_token_id: prev_step_token_id.clone(),
                            cap_urn: Some(prev_cap_urn.to_string()),
                            body_index,
                            seconds: activity_timeout_secs,
                        });
                    }
                    tracing::debug!(
                        cap_urn = %prev_cap_urn,
                        credit_state = ?credit_state,
                        "[cap] No activity for {}s; continuing to wait for completion or cancel",
                        activity_timeout_secs
                    );
                    activity_warning_logged = true;
                }
            }
        }
    }
}

/// The activity timeout for a segment, read from the `activity_timeout_secs`
/// metadata of the segment's terminal cap (the last step of its order), and
/// applied to every step of the segment. It is the documented default when the
/// key is absent, and an error naming the cap when it is not a whole number of
/// seconds greater than 0. A segment whose steps cannot be ordered is refused.
pub(crate) fn segment_activity_timeout(graph: &ResolvedGraph) -> Result<u64, ExecutionError> {
    let order = topological_sort_steps(&graph.steps)?;
    let Some(&terminal) = order.last() else {
        return Ok(DEFAULT_ACTIVITY_TIMEOUT_SECS);
    };
    let step = &graph.steps[terminal];
    let Some(value) = step.cap.metadata.get(ACTIVITY_TIMEOUT_METADATA_KEY) else {
        return Ok(DEFAULT_ACTIVITY_TIMEOUT_SECS);
    };
    match value.parse::<u64>() {
        Ok(secs) if secs > 0 => Ok(secs),
        _ => Err(ExecutionError::CapMetadataInvalid {
            cap_urn: step.cap.urn.to_string(),
            key: ACTIVITY_TIMEOUT_METADATA_KEY.to_string(),
            value: value.clone(),
        }),
    }
}

/// One cartridge a host is given: its entry point; the version directory it is
/// installed in, whose `cartridge.json` states its identity and provenance
/// (`None` only for a bare dev binary, which no installer placed); its identity
/// (a bare dev binary's from its HELLO, which is the only identity it has, a
/// bundled cartridge's from discovery, `None` for a registry install); the cap
/// groups it serves; and, for a bundled cartridge, the directory hash its
/// build's signed bundle manifest records, which the host holds the directory
/// to each time it starts it.
///
/// The version directory is never derived from the entry point: an installed
/// cartridge's `cartridge.json` names its entry by a path relative to the
/// version directory, and a compiled dev install keeps its binary where its
/// build put it (`target/release/<name>`, `.build/release/<name>`).
#[derive(Debug, Clone)]
pub struct HostableCartridge {
    pub entry_point: PathBuf,
    pub version_dir: Option<PathBuf>,
    pub identity: Option<(
        String,
        String,
        crate::bifaci::cartridge_repo::CartridgeChannel,
    )>,
    pub cap_groups: Vec<crate::bifaci::manifest::CapGroup>,
    pub bundle_sha256: Option<String>,
}

/// An installed cartridge as a host is given it, where it is attached.
fn hostable_install(found: &DiscoveredCartridge) -> Option<HostableCartridge> {
    let DiscoveredCartridge::Directory { entry_point, version_dir, id, channel, version, cap_groups, .. } = found else {
        return None;
    };
    Some(HostableCartridge {
        entry_point: entry_point.clone(),
        version_dir: Some(version_dir.clone()),
        identity: Some((id.clone(), version.clone(), *channel)),
        cap_groups: cap_groups.clone(),
        bundle_sha256: None,
    })
}

/// Discover the host's BUNDLED cartridges (shipped beside the executor, e.g. the capdag
/// CLI's own `bundled-cartridges/` tree) as hostable cartridges. Uses the shared
/// `discover_cartridges`, so they pass the same identity checks the engine applies and
/// are held to the same signed bundle manifest. Each `Incompatible` entry is logged and
/// skipped (discovery already surfaced the reason). An absent directory yields an empty
/// list.
///
/// The bundle's proof is established HERE, once, from the roots this build bakes: a
/// build that trusts no roots can host no bundled cartridge, and every refusal names
/// the same reason rather than each cartridge discovering it separately.
pub async fn discover_bundled_cartridges(
    bundled_cartridges_dir: &std::path::Path,
    channel: crate::bifaci::cartridge_repo::CartridgeChannel,
    registry_url: Option<&str>,
    fabric_manifest_version: u32,
) -> Result<Vec<HostableCartridge>, ExecutionError> {
    let trust = crate::bifaci::trust::content_trust();
    let identity = crate::cartridge_discovery::DiscoveryIdentity {
        channel,
        registry_url: registry_url.map(str::to_string),
        fabric_manifest_version,
        cartridge_registry_version: crate::CARTRIDGE_REGISTRY_VERSION,
        signing_environment: crate::SIGNING_ENVIRONMENT.map(str::to_string),
        charter_trust: crate::bifaci::trust::charter_trust(),
        now_unix: mg_srel::unix_now(),
        bundle: crate::bifaci::bundle_manifest::BundleProof::load(
            bundled_cartridges_dir,
            trust.as_ref(),
            mg_srel::unix_now(),
        ),
    };
    let mut out = Vec::new();
    for discovered in crate::cartridge_discovery::discover_cartridges(
        bundled_cartridges_dir,
        &identity,
        &crate::cartridge_discovery::OpenPolicy,
        &crate::Greetings::default(),
    )
            .await
            .map_err(|e| {
                ExecutionError::HostError(format!("bundled cartridge discovery failed: {e}"))
            })?
    {
        match discovered {
            crate::cartridge_discovery::DiscoveredCartridge::Directory {
                entry_point,
                version_dir,
                id,
                channel: cart_channel,
                version,
                cap_groups,
                sha256,
                bundled,
                ..
            } => {
                out.push(HostableCartridge {
                    entry_point,
                    version_dir: Some(version_dir),
                    identity: Some((id, version, cart_channel)),
                    cap_groups,
                    bundle_sha256: bundled.then_some(sha256),
                });
            }
            crate::cartridge_discovery::DiscoveredCartridge::Incompatible {
                id,
                version,
                error,
                ..
            } => {
                tracing::error!(
                    cartridge = %id, version = %version, reason = %error.message,
                    "bundled cartridge rejected at discovery — not hosted"
                );
            }
        }
    }
    Ok(out)
}

/// A bundled cartridge that declares a cap: what `capdag cartridge install`
/// and `capdag info` report for it in place of a registry download.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BundledProvider {
    pub id: String,
    pub version: String,
    pub entry_point: PathBuf,
}

/// The bundled cartridges that declare `cap_urn` itself (`is_equivalent`, the
/// relation a run resolves a cap to a cartridge by). A cap the bundle provides
/// is the bundle's: a run hosts it from the bundle and never looks it up in a
/// registry. Discovery holds each one to the build's signed bundle manifest,
/// as for a run.
pub async fn bundled_providers_of(
    bundled_cartridges_dir: &std::path::Path,
    channel: crate::bifaci::cartridge_repo::CartridgeChannel,
    registry_url: Option<&str>,
    fabric_manifest_version: u32,
    cap_urn: &CapUrn,
) -> Result<Vec<BundledProvider>, ExecutionError> {
    let found = discover_bundled_cartridges(
        bundled_cartridges_dir,
        channel,
        registry_url,
        fabric_manifest_version,
    )
    .await?;
    Ok(found
        .into_iter()
        .filter(|cartridge| {
            cartridge
                .cap_groups
                .iter()
                .any(|group| group.caps.iter().any(|cap| cap.urn.is_equivalent(cap_urn)))
        })
        .map(|cartridge| {
            let (id, version, _) = cartridge
                .identity
                .expect("discovery gives every hostable bundled cartridge its identity");
            BundledProvider { id, version, entry_point: cartridge.entry_point }
        })
        .collect())
}

/// A cartridge, and the adapter groups of its own a host refuses to register.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CartridgeAdapterGroups {
    pub id: String,
    pub version: String,
    pub refused: Vec<RefusedAdapterGroup>,
}

/// An adapter group a host refuses: one of its adapter URNs conforms to
/// another of its own, or to another cartridge's, so which adapter inspects a
/// file would be ambiguous. None of the group's adapter URNs is registered;
/// its caps still run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefusedAdapterGroup {
    pub group: String,
    pub adapter_urn: String,
    pub conflicting_adapter_urn: String,
    pub conflicting_cartridge_id: String,
    pub conflicting_group: String,
}

impl RefusedAdapterGroup {
    /// What happened, what was done, and that the manifest of `cartridge_id`
    /// (the cartridge that declares the group) should be fixed.
    pub fn statement(&self, cartridge_id: &str) -> String {
        let owner = if self.conflicting_cartridge_id == cartridge_id && self.conflicting_group == self.group {
            "by the same group".to_string()
        } else {
            format!("by the group '{}' of {}", self.conflicting_group, self.conflicting_cartridge_id)
        };
        format!(
            "adapter group '{}' is not registered: its adapter URN {} conflicts with {}, declared {}, \
             so which adapter inspects a file would be ambiguous. None of the group's adapter URNs is \
             registered, so its adapter inspects no file; its caps still run. The manifest of {} should be fixed.",
            self.group, self.adapter_urn, self.conflicting_adapter_urn, owner, cartridge_id
        )
    }
}

/// Register the adapter groups `cartridges` declare, in the order given, as a
/// host registers them (`MediaAdapterRegistry::register_cap_group`), and
/// return each cartridge with the groups refused. Of two conflicting
/// cartridges, the one registered second is refused.
pub fn adapter_groups_as_registered(
    fabric_registry: std::sync::Arc<crate::FabricRegistry>,
    cartridges: &[(String, String, Vec<crate::CapGroup>)],
) -> Vec<CartridgeAdapterGroups> {
    let mut registry = crate::input_resolver::MediaAdapterRegistry::new(fabric_registry);
    cartridges
        .iter()
        .map(|(id, version, groups)| CartridgeAdapterGroups {
            id: id.clone(),
            version: version.clone(),
            refused: groups
                .iter()
                .filter(|group| !group.adapter_urns.is_empty())
                .filter_map(|group| {
                    registry
                        .register_cap_group(&group.name, &group.adapter_urns, id)
                        .err()
                        .map(|error| RefusedAdapterGroup {
                            group: group.name.clone(),
                            adapter_urn: error.new_adapter_urn,
                            conflicting_adapter_urn: error.existing_adapter_urn,
                            conflicting_cartridge_id: error.existing_cartridge_id,
                            conflicting_group: error.existing_group_name,
                        })
                })
                .collect(),
        })
        .collect()
}

/// The cartridges bundled in `bundled_cartridges_dir`, as a host registers
/// their adapter groups: in identity order (id, then version — the order the
/// engine sorts one registry and channel's cartridges in), each with the
/// groups of its own that are refused.
pub async fn bundled_cartridge_adapter_groups(
    bundled_cartridges_dir: &std::path::Path,
    channel: crate::bifaci::cartridge_repo::CartridgeChannel,
    registry_url: Option<&str>,
    fabric_manifest_version: u32,
    fabric_registry: std::sync::Arc<crate::FabricRegistry>,
) -> Result<Vec<CartridgeAdapterGroups>, ExecutionError> {
    let mut found: Vec<(String, String, Vec<crate::CapGroup>)> = discover_bundled_cartridges(
        bundled_cartridges_dir,
        channel,
        registry_url,
        fabric_manifest_version,
    )
    .await?
    .into_iter()
    .map(|cartridge| {
        let (id, version, _) = cartridge
            .identity
            .expect("discovery gives every hostable bundled cartridge its identity");
        (id, version, cartridge.cap_groups)
    })
    .collect();
    found.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
    Ok(adapter_groups_as_registered(fabric_registry, &found))
}

#[cfg(test)]
mod tests {
    /// A cartridge host's relay, run as an execution context runs it, that
    /// fails (its host side sends a policy toward the switch, which the relay
    /// ends on), its master retired first or not: what was logged at warn
    /// and above.
    async fn a_failed_host_relay(retire: bool) -> Vec<(tracing::Level, String)> {
        use crate::bifaci::local_socket::UnixStream;
        use crate::bifaci::policy::{HostPolicy, NetworkPolicy};
        use crate::bifaci::relay_switch::MasterRetirement;
        use crate::{Frame, FrameReader, FrameWriter, RelaySlave};
        use std::sync::Arc;
        use tokio::io::{BufReader, BufWriter};

        // Every task of this test runs on this thread, so the thread's
        // subscriber sees what the relay's task logs.
        let (_collecting, logged) = crate::bifaci::logged::collect();

        let (switch_sock, slave_ext_sock) = UnixStream::pair().unwrap();
        let (slave_int_sock, host_sock) = UnixStream::pair().unwrap();
        let (slave_int_read, slave_int_write) = slave_int_sock.into_split();
        let slave = RelaySlave::new(BufReader::new(slave_int_read), BufWriter::new(slave_int_write));
        let (slave_ext_read, slave_ext_write) = slave_ext_sock.into_split();
        let retirement = Arc::new(std::sync::OnceLock::new());
        let mark = MasterRetirement::default();
        retirement.set(mark.clone()).unwrap();
        let relay = tokio::spawn(super::relay_for_host(
            slave,
            slave_ext_read,
            slave_ext_write,
            b"{\"installed_cartridges\":[]}".to_vec(),
            Arc::clone(&retirement),
        ));

        let (switch_read, switch_write) = switch_sock.into_split();
        let mut switch_reader = FrameReader::new(BufReader::new(switch_read));
        switch_reader.read().await.unwrap().expect("the relay's initial RelayNotify");
        if retire {
            mark.retire();
        }
        let (_host_read, host_write) = host_sock.into_split();
        let mut host_writer = FrameWriter::new(BufWriter::new(host_write));
        host_writer.write(&Frame::policy(&HostPolicy::new(NetworkPolicy::Full))).await.unwrap();
        drop(switch_reader);
        drop(switch_write);
        relay.await.expect("the relay's task ends");

        let logged = logged.lock().unwrap();
        logged.iter().filter(|(level, _)| *level <= tracing::Level::WARN).cloned().collect()
    }

    // TEST23680: a cartridge host's relay that ends failing after the
    // execution context retired its master (a run's hosts shut down at the
    // run's end, with requests still on the way) says nothing at warn or
    // above. The same failure with the master not retired is said as an
    // error, once, with what failed.
    #[tokio::test]
    async fn test23680_a_host_relay_ended_after_its_master_is_retired_is_no_error() {
        let retired = a_failed_host_relay(true).await;
        assert!(retired.is_empty(), "a retired host's relay ends below warn: {retired:?}");

        let failed = a_failed_host_relay(false).await;
        assert_eq!(failed.len(), 1, "the failure is said once: {failed:?}");
        let (level, message) = &failed[0];
        assert_eq!(*level, tracing::Level::ERROR, "{message}");
        assert!(
            message.contains("[RelaySlave] Fatal") && message.contains("a policy travels only toward cartridges"),
            "it names the relay and what failed: {message}"
        );
    }

    // TEST8513: a step whose cap several of the registry's cartridges provide,
    // none of them installed, is refused naming each of them: which one to
    // install is the person's to say, and none is chosen for them.
    #[tokio::test]
    async fn test8513_several_registry_providers_and_none_installed_is_refused_naming_them() {
        use crate::bifaci::cartridge_repo::tests::{
            build_cap, build_cap_group, build_cartridge_info, hold_synced, test_charter_trust,
        };
        const REGISTRY: &str = "https://example.com/cartridges";
        const SERVED: &str = "cap:in=\"media:void\";stamp;out=\"media:void\"";
        let stamper = |id: &str| {
            build_cartridge_info(
                id,
                id,
                vec![build_cap_group(
                    "stamp",
                    vec![
                        build_cap(crate::standard::caps::CAP_IDENTITY, "Identity", "identity"),
                        build_cap(SERVED, "Stamp", "stamp"),
                    ],
                    vec![],
                )],
            )
        };

        let cartridges = tempfile::tempdir().unwrap();
        let manager = super::CartridgeManager::new(
            cartridges.path().to_path_buf(),
            Some(REGISTRY.to_string()),
            crate::bifaci::cartridge_repo::CartridgeChannel::Release,
            1,
            Vec::new(),
            None,
            "https://fabric.example".to_string(),
            test_charter_trust(),
        );
        hold_synced(
            &manager.cartridge_repo,
            REGISTRY,
            "stamp",
            crate::bifaci::cartridge_repo::CartridgeRegistryResponse {
                cartridges: vec![stamper("stamper-b"), stamper("stamper-a")],
            },
        )
        .await;

        let refusal = manager
            .resolve_cartridges(&[SERVED])
            .await
            .err()
            .expect("a step no installed cartridge provides, and several could, is refused");
        let message = refusal.to_string();
        match refusal {
            super::ExecutionError::CartridgeNotChosen { cap_urn, providers } => {
                assert_eq!(cap_urn, SERVED);
                assert_eq!(providers, vec!["stamper-a".to_string(), "stamper-b".to_string()]);
            }
            other => panic!("expected CartridgeNotChosen, got {other}"),
        }
        assert!(message.contains("stamper-a, stamper-b"), "{message}");
    }

    // TEST1448: chains split ONLY at the permit-deadlock boundary — two
    // adjacent groups whose admission chains SHARE a bounded pool (the
    // pool behind the cartridge behind the master, never the master
    // index: one relay slot can aggregate many cartridges). Bounded caps
    // sharing no pool keep streaming in one live chain (the property
    // unbounded live pipelines depend on: only chain sinks are collected,
    // and unbounded intermediates cannot be materialised, L16).
    #[test]
    fn test1448_chain_split_only_at_shared_bounded_pool_adjacency() {
        // encode(audiocartridge) → transcribe(candle) → generate(candle),
        // both candle caps in the shared bounded "gpu" pool: the electron
        // shape — ONE aggregated master slot, THREE caps, TWO cartridges.
        // The only boundary is between the two candle caps;
        // encode|transcribe streams.
        let chains = vec![vec![0, 1, 2]];
        let group_chain = vec![
            vec![("audio/encode", 0), ("audio/all", 0)],
            vec![("candle/transcribe", 0), ("candle/gpu", 1), ("candle/all", 0)],
            vec![("candle/generate", 0), ("candle/gpu", 1), ("candle/all", 0)],
        ];
        let split = super::split_chains_at_shared_bounded_pool(chains, &group_chain);
        assert_eq!(
            split,
            vec![vec![0, 1], vec![2]],
            "split exactly at the shared bounded-pool junction"
        );

        // Different cartridges everywhere — ONE live chain, no
        // materialisation, even with a bounded singleton in the middle.
        let chains = vec![vec![0, 1, 2]];
        let group_chain = vec![
            vec![("a/x", 0), ("a/all", 0)],
            vec![("b/y", 3), ("b/all", 0)],
            vec![("c/z", 0), ("c/all", 0)],
        ];
        let split = super::split_chains_at_shared_bounded_pool(chains, &group_chain);
        assert_eq!(split, vec![vec![0, 1, 2]], "different cartridges never split");

        // Same cartridge but every shared pool UNBOUNDED: no permit to
        // contend — stays one chain.
        let chains = vec![vec![0, 1]];
        let group_chain = vec![
            vec![("d/x", 0), ("d/all", 0)],
            vec![("d/y", 0), ("d/all", 0)],
        ];
        let split = super::split_chains_at_shared_bounded_pool(chains, &group_chain);
        assert_eq!(split, vec![vec![0, 1]], "unbounded same-cartridge streams");

        // Same cartridge, both caps bounded, but in DISJOINT bounded pools
        // (cpu vs gpu) with `all` unbounded: no shared permit — the pool
        // refinement over the old whole-cartridge domain. Streams.
        let chains = vec![vec![0, 1]];
        let group_chain = vec![
            vec![("e/x", 1), ("e/cpu", 2), ("e/all", 0)],
            vec![("e/y", 1), ("e/gpu", 1), ("e/all", 0)],
        ];
        let split = super::split_chains_at_shared_bounded_pool(chains, &group_chain);
        assert_eq!(
            split,
            vec![vec![0, 1]],
            "disjoint bounded pools on one cartridge stream"
        );

        // Same cap twice in a row: the bounded SINGLETON is shared — split.
        let chains = vec![vec![0, 1]];
        let group_chain = vec![
            vec![("f/x", 1), ("f/all", 0)],
            vec![("f/x", 1), ("f/all", 0)],
        ];
        let split = super::split_chains_at_shared_bounded_pool(chains, &group_chain);
        assert_eq!(split, vec![vec![0], vec![1]], "shared bounded singleton splits");
    }

    // TEST1956: the streaming-boundary split is decided by the DECLARED
    // contracts alone — the incident shape encode(streaming out) →
    // transcribe(streaming in, streaming out) → generate(whole-value in)
    // splits exactly before generate, whatever pool topology serves it; a
    // streaming producer into a streaming consumer pipelines; a bounded
    // producer into a whole-value consumer pipelines (there is nothing
    // unbounded to refuse).
    #[test]
    fn test1956_chain_split_at_declared_streaming_boundary() {
        use crate::orchestrator::stream_io::OutputContract;
        let shape = |input_streams: bool, out_streaming: bool| super::CapStreamShape {
            input_streams,
            output: OutputContract {
                is_sequence: out_streaming,
                streaming: out_streaming,
            },
        };
        let shapes = vec![shape(true, true), shape(true, true), shape(false, false)];
        let split = super::split_chains_at_streaming_boundary(vec![vec![0, 1, 2]], &shapes);
        assert_eq!(
            split,
            vec![vec![0, 1], vec![2]],
            "split exactly where a streaming producer meets a whole-value consumer"
        );

        let shapes = vec![shape(false, false), shape(false, false), shape(false, false)];
        let split = super::split_chains_at_streaming_boundary(vec![vec![0, 1, 2]], &shapes);
        assert_eq!(split, vec![vec![0, 1, 2]], "bounded hops never split");

        let shapes = vec![shape(true, true), shape(true, true), shape(true, true)];
        let split = super::split_chains_at_streaming_boundary(vec![vec![0, 1, 2]], &shapes);
        assert_eq!(split, vec![vec![0, 1, 2]], "streaming into streaming pipelines");

        // A pool split already made upstream is respected: a boundary inside
        // the second segment splits that segment only.
        let shapes = vec![shape(false, false), shape(false, true), shape(false, false)];
        let split =
            super::split_chains_at_streaming_boundary(vec![vec![0], vec![1, 2]], &shapes);
        assert_eq!(split, vec![vec![0], vec![1], vec![2]]);
    }

    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// A step for chain tests: `node` runs `urn`, fed on its main input by
    /// `from` (none for a step nothing is wired into).
    fn step(node: &str, urn: &str, from: Option<&str>) -> ResolvedStep {
        let cap_urn = crate::CapUrn::from_string(urn).unwrap();
        let out_media = cap_urn.out_spec().to_string();
        let mut cap = crate::Cap::new(cap_urn.clone(), "t".to_string(), vec!["t".to_string()]);
        cap.outputs = vec![crate::cap::definition::CapOutput::new(
            out_media.clone(),
            "output",
            "out".to_string(),
        )];
        ResolvedStep {
            token_id: format!("tok-{node}").parse().unwrap(),
            node: node.to_string(),
            cap_urn: urn.to_string(),
            cap,
            inputs: from
                .map(|from| crate::orchestrator::types::StepInput {
                    stream_urn: cap_urn.in_spec().to_string(),
                    source: StepSource::Node(from.to_string()),
                })
                .into_iter()
                .collect(),
            outputs: Vec::new(),
            out_media,
            policy: crate::machine::StepPolicy::default(),
        }
    }

    const OP_A: &str = "cap:in=\"media:document;ext=pdf\";op-a;out=\"media:enc=utf8\"";
    const OP_B: &str = "cap:in=\"media:ext=md;text=prose\";op-b;out=\"media:enc=utf8\"";
    const OP_D: &str = "cap:in=\"media:enc=utf8\";op-d;out=\"media:enc=utf8;ext=txt;text=prose\"";
    const FOLD: &str = "cap:in=\"media:enc=utf8\";fold;out=\"media:enc=utf8;ext=txt;text=prose\"";

    fn chains_of(steps: &[ResolvedStep], keep: &[&str]) -> Vec<Vec<String>> {
        let order = topological_sort_steps(steps).expect("acyclic");
        let keep: HashSet<String> = keep.iter().map(|s| s.to_string()).collect();
        decompose_step_chains(steps, &order, &keep)
            .into_iter()
            .map(|chain| chain.into_iter().map(|i| steps[i].node.clone()).collect())
            .collect()
    }

    // TEST1433: a step fed by a gather ALWAYS heads its own chain — a
    // pipelined hop forwards exactly one producer stream, so a gather must be
    // fed from materialised values. So does a step with a second input
    // stream. A step with one dedicated producer still chains.
    #[test]
    fn test1433_a_gather_or_a_second_input_heads_a_chain() {
        // Gather shape: in→A, in2→B, then (A, B) gathered → C.
        let mut c = step("C", FOLD, None);
        c.inputs.push(crate::orchestrator::types::StepInput {
            stream_urn: "media:enc=utf8".to_string(),
            source: StepSource::Gather(vec!["A".to_string(), "B".to_string()]),
        });
        let steps = vec![step("A", OP_A, Some("in")), step("B", OP_B, Some("in2")), c];
        assert_eq!(
            chains_of(&steps, &[]),
            vec![vec!["A".to_string()], vec!["B".to_string()], vec!["C".to_string()]],
            "the gathered step heads its own chain, never continuing A's or B's"
        );

        // A gather of ONE member is still a gather: its value is delivered as
        // a one-item sequence, not forwarded as it streams.
        let mut d = step("D", OP_D, None);
        d.inputs.push(crate::orchestrator::types::StepInput {
            stream_urn: "media:enc=utf8".to_string(),
            source: StepSource::Gather(vec!["A".to_string()]),
        });
        assert_eq!(
            chains_of(&[step("A", OP_A, Some("in")), d], &[]),
            vec![vec!["A".to_string()], vec!["D".to_string()]]
        );

        // Two input streams: the main input from A and an arg from a graph input.
        let mut d = step("D", OP_D, Some("A"));
        d.inputs.push(crate::orchestrator::types::StepInput {
            stream_urn: "media:context".to_string(),
            source: StepSource::Node("ctx".to_string()),
        });
        assert_eq!(
            chains_of(&[step("A", OP_A, Some("in")), d], &[]),
            vec![vec!["A".to_string()], vec!["D".to_string()]]
        );

        // Control: a dedicated single-stream consumer fuses into one chain,
        // whatever order the steps are listed in.
        let linear = vec![step("D", OP_D, Some("A")), step("A", OP_A, Some("in"))];
        assert_eq!(chains_of(&linear, &[]), vec![vec!["A".to_string(), "D".to_string()]]);
        // And a step nothing is wired into heads a chain it can be the whole of.
        assert_eq!(
            chains_of(&[step("now", "cap:in=\"media:void\";now;out=\"media:stamp\"", None)], &[]),
            vec![vec!["now".to_string()]]
        );
    }

    // TEST12758: a hop is pipelined only when nothing else needs what the
    // producer emits and nothing about the hop can change once it has begun.
    // Each of these breaks the chain A→D into two: a second reader of A; an
    // output of A other than its main one that something takes; a reader of A
    // outside the graph; a main output of A that may not fire; a policy on
    // either step.
    #[test]
    fn test12758_a_hop_is_pipelined_only_when_nothing_else_needs_it() {
        let apart = vec![vec!["A".to_string()], vec!["D".to_string()]];
        let base = || vec![step("A", OP_A, Some("in")), step("D", OP_D, Some("A"))];
        assert_eq!(chains_of(&base(), &[]), vec![vec!["A".to_string(), "D".to_string()]]);

        // A second reader of A.
        let mut steps = base();
        steps.push(step("E", FOLD, Some("A")));
        assert_eq!(
            chains_of(&steps, &[]),
            vec![vec!["A".to_string()], vec!["D".to_string()], vec!["E".to_string()]]
        );

        // Another output of A that something takes (here, nothing in the graph
        // reads it: it is kept for a reader elsewhere).
        let mut steps = base();
        steps[0].outputs.push(crate::orchestrator::types::StepOutput {
            output_media_urn: "media:rest".to_string(),
            node: "A.rest".to_string(),
        });
        assert_eq!(chains_of(&steps, &[]), apart);

        // D reads A's other output, not its main one: not a hop of A's main stream.
        let mut steps = base();
        steps[0].outputs.push(crate::orchestrator::types::StepOutput {
            output_media_urn: "media:enc=utf8;rest".to_string(),
            node: "A.rest".to_string(),
        });
        steps[1].inputs[0].source = StepSource::Node("A.rest".to_string());
        assert_eq!(chains_of(&steps, &[]), apart);

        // Something outside the graph reads A.
        assert_eq!(chains_of(&base(), &["A"]), apart);
        // ...while keeping D, the chain's last step, changes nothing.
        assert_eq!(chains_of(&base(), &["D"]), vec![vec!["A".to_string(), "D".to_string()]]);

        // A's main output may not fire.
        let mut steps = base();
        steps[0].cap.outputs[0].optional = true;
        assert_eq!(chains_of(&steps, &[]), apart);

        // A policy on the producer, and on the consumer.
        for which in [0, 1] {
            for policy in [
                crate::machine::StepPolicy { retry: 1, on_error: crate::machine::OnError::Fail },
                crate::machine::StepPolicy { retry: 0, on_error: crate::machine::OnError::Absent },
            ] {
                let mut steps = base();
                steps[which].policy = policy;
                assert_eq!(chains_of(&steps, &[]), apart, "policy {policy:?} on step {which}");
            }
        }
    }

    // TEST8432: a pipelined hop out of a step that patches what it is sent
    // carries what the patch makes of what the step was fed, not the label its
    // stream was sent under: a JSON list of records converted to YAML reaches a
    // step that takes a YAML list of records, where the wire label alone (the
    // YAML its cap's out= names) does not. A hop out of a declared step
    // carries its audited emission. What a step is fed is the label of the
    // node it reads, and a node without one is refused.
    #[test]
    fn test8432_a_patch_hop_carries_what_the_patch_makes_of_its_input() {
        use crate::bifaci::frame::{Frame, MessageId};
        const JSON_TO_YAML: &str = "cap:convert-format;effect=patch;in=\"media:enc=utf8;fmt=json\";json-to-yaml;out=\"media:enc=utf8;!ext;fmt=yaml\"";
        let media = |urn: &str| crate::MediaUrn::from_string(urn).unwrap();
        let takes = media("media:enc=utf8;fmt=yaml;list;record");
        let to_yaml = step("to_yaml", JSON_TO_YAML, Some("parse"));
        let labels: HashMap<String, crate::MediaUrn> =
            [("parse".to_string(), media("media:enc=utf8;fmt=json;list;record"))].into();
        let fed = main_input_label(&to_yaml, &labels).unwrap();
        assert_eq!(fed, labels["parse"], "a step is fed what the node it reads holds");

        // The stream as the cartridge labels it: the patch over its declared in=.
        let wire = crate::bifaci::cartridge_runtime::derive_response_media(JSON_TO_YAML).unwrap();
        let start = |media_urn: &str| {
            Frame::stream_start(MessageId::Uint(1), "s".to_string(), media_urn.to_string(), Some(false))
        };
        let contract = super::super::stream_io::ResponseContract::of(&to_yaml.cap).unwrap();
        let mut audit = super::super::stream_io::ResponseAudit::new(JSON_TO_YAML, contract).unwrap();
        let output = audit.audit_stream_start(&start(&wire)).unwrap();
        let carried = audit.value_label(output, &start(&wire), &fed).unwrap();
        assert!(carried.satisfies(&takes), "{carried} reaches what takes a YAML list of records");
        assert!(!media(&wire).satisfies(&takes), "the wire label alone, {wire}, says less");

        // A declared step's value is what it emitted, whatever it was fed.
        let a = step("A", OP_A, Some("in"));
        let mut audit = super::super::stream_io::ResponseAudit::new(
            OP_A,
            super::super::stream_io::ResponseContract::of(&a.cap).unwrap(),
        )
        .unwrap();
        let output = audit.audit_stream_start(&start("media:enc=utf8")).unwrap();
        let fed_a = media("media:document;ext=pdf;scanned");
        assert_eq!(audit.value_label(output, &start("media:enc=utf8"), &fed_a).unwrap(), media("media:enc=utf8"));

        match main_input_label(&to_yaml, &HashMap::new()) {
            Err(ExecutionError::HostError(message)) => {
                assert_eq!(message, "step 'to_yaml' reads 'parse', whose value has no label")
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
        // A step nothing is wired into is fed nothing that says more than its in=.
        assert_eq!(main_input_label(&step("B", OP_B, None), &HashMap::new()).unwrap(), media("media:ext=md;text=prose"));
    }

    // TEST12759: steps are ordered so that a step follows every step that
    // produces something it reads — its main output or another — the same way
    // every time, and a graph in which steps wait on one another is refused.
    #[test]
    fn test12759_steps_are_ordered_by_what_they_read() {
        let mut a = step("A", OP_A, Some("in"));
        a.outputs.push(crate::orchestrator::types::StepOutput {
            output_media_urn: "media:enc=utf8;rest".to_string(),
            node: "A.rest".to_string(),
        });
        // E reads A's other output; D reads A's main one; listed consumers first.
        let steps = vec![step("E", FOLD, Some("A.rest")), step("D", OP_D, Some("A")), a];
        let order = topological_sort_steps(&steps).unwrap();
        assert_eq!(order, vec![2, 0, 1]);
        assert_eq!(topological_sort_steps(&steps).unwrap(), order, "the same every time");

        let cyclic = vec![step("A", OP_D, Some("B")), step("B", OP_D, Some("A"))];
        assert!(topological_sort_steps(&cyclic).is_err());
        let own = vec![step("A", OP_D, Some("A"))];
        assert!(topological_sort_steps(&own).is_err(), "a step that reads what it produces");
    }

    // TEST12760: a failure signal is raised once — the first cause stands —
    // and whoever waits on it is told, whether they began waiting before or
    // after it was raised. A scope inside another is told of the outer
    // failure and keeps its own to itself.
    #[tokio::test]
    async fn test12760_the_first_failure_is_the_cause() {
        use crate::failure::AttributionClass;
        let cancel = RunCancel::new();
        assert_eq!(cancel.cause(), None);
        let early = {
            let cancel = cancel.clone();
            tokio::spawn(async move { cancel.raised().await })
        };
        tokio::task::yield_now().await;
        assert!(!early.is_finished(), "nothing has failed yet");

        let first = CollateralCause { class: AttributionClass::Resource, detail: "first".to_string() };
        cancel.raise(first.clone());
        cancel.raise(CollateralCause { class: AttributionClass::Input, detail: "second".to_string() });
        assert_eq!(cancel.cause(), Some(first.clone()));
        assert_eq!(early.await.unwrap(), first);
        assert_eq!(cancel.raised().await, first, "a late waiter is told at once");

        // A scope inside another: raised when the outer one is — with the
        // outer cause — and raised on its own without raising the outer.
        let outer = RunCancel::new();
        let inner = outer.child();
        let sibling = outer.child();
        let inner_cause = CollateralCause { class: AttributionClass::Internal, detail: "inner".to_string() };
        inner.raise(inner_cause.clone());
        assert_eq!(inner.cause(), Some(inner_cause.clone()));
        assert_eq!(inner.raised().await, inner_cause);
        assert_eq!(outer.cause(), None, "a failure inside does not fail what is around it");
        assert_eq!(sibling.cause(), None, "nor what is beside it");
        let waiting = {
            let sibling = sibling.clone();
            tokio::spawn(async move { sibling.raised().await })
        };
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished());
        let outer_cause = CollateralCause { class: AttributionClass::Environment, detail: "outer".to_string() };
        outer.raise(outer_cause.clone());
        assert_eq!(waiting.await.unwrap(), outer_cause);
        assert_eq!(sibling.cause(), Some(outer_cause.clone()));
        assert_eq!(
            inner.cause(),
            Some(outer_cause.clone()),
            "what is inside a failed scope is that failure's collateral"
        );
        assert_eq!(outer.child().child().raised().await, outer_cause, "at any depth");

        // What a failure is the cause of: its class, its step and its reason.
        let failure = ExecutionError::CartridgeExecutionFailed {
            cap_urn: "cap:x".to_string(),
            code: Some("E_FULL".to_string()),
            class: AttributionClass::Resource,
            details: "disk full".to_string(),
            arg_urn: None,
            hint: None,
        }
        .at_step(&"tok-7".parse().unwrap());
        let cause = CollateralCause::of(&failure);
        assert_eq!(cause.class, AttributionClass::Resource);
        assert_eq!(cause.detail, "step tok-7 (cap:x) failed: disk full");
        // And what is stopped because of it is not a failure of its own.
        let stopped = ExecutionError::Collateral { class: cause.class, detail: cause.detail.clone() };
        assert!(stopped.is_collateral());
        assert_eq!(stopped.attribution_class(), AttributionClass::Resource);
        assert!(stopped.at_step(&"tok-9".parse().unwrap()).is_collateral());
        assert!(!failure.is_collateral());
    }

    // TEST1125: map_progress clamps child to [0.0, 1.0] and maps to [base, base+weight]
    #[test]
    fn test1125_map_progress_basic_mapping() {
        // Identity mapping: base=0, weight=1
        assert_eq!(map_progress(0.0, 0.0, 1.0), 0.0);
        assert_eq!(map_progress(0.5, 0.0, 1.0), 0.5);
        assert_eq!(map_progress(1.0, 0.0, 1.0), 1.0);

        // Subdivision: base=0.2, weight=0.6 → range [0.2, 0.8]
        assert_eq!(map_progress(0.0, 0.2, 0.6), 0.2);
        assert_eq!(map_progress(0.5, 0.2, 0.6), 0.5);
        assert_eq!(map_progress(1.0, 0.2, 0.6), 0.8);

        // Clamping: values outside [0, 1] are clamped before mapping
        assert_eq!(map_progress(-0.5, 0.2, 0.6), 0.2); // clamp to 0 → base
        assert_eq!(map_progress(1.5, 0.2, 0.6), 0.8); // clamp to 1 → base+weight
    }

    // TEST1126: map_progress is deterministic — same inputs always produce same output
    #[test]
    fn test1126_map_progress_deterministic() {
        for i in 0..100 {
            let p = i as f32 / 100.0;
            let a = map_progress(p, 0.1, 0.8);
            let b = map_progress(p, 0.1, 0.8);
            assert_eq!(a, b, "map_progress must be deterministic for p={}", p);
        }
    }

    // TEST8058: the pipelines a segment is split into share its progress by the
    // steps each holds, so every step of the segment weighs the same, as every
    // step of a run does.
    #[test]
    fn test8058_a_segments_pipelines_share_its_progress_by_steps() {
        let close = |a: f32, b: f32| (a - b).abs() < 1e-6;

        let ranges = chain_progress_ranges(&[vec![0], vec![1, 2]]);
        assert_eq!(ranges.len(), 2);
        assert!(close(ranges[0].0, 0.0) && close(ranges[0].1, 1.0 / 3.0), "{ranges:?}");
        assert!(close(ranges[1].0, 1.0 / 3.0) && close(ranges[1].1, 2.0 / 3.0), "{ranges:?}");

        let ranges = chain_progress_ranges(&[vec![0, 1, 2]]);
        assert_eq!(ranges.len(), 1);
        assert!(close(ranges[0].0, 0.0) && close(ranges[0].1, 1.0), "{ranges:?}");

        let chains = [vec![0, 1], vec![2], vec![3]];
        let ranges = chain_progress_ranges(&chains);
        let bases: Vec<f32> = ranges.iter().map(|&(base, _)| base).collect();
        assert!(close(bases[0], 0.0) && close(bases[1], 0.5) && close(bases[2], 0.75), "{bases:?}");
        assert!(close(ranges.iter().map(|&(_, span)| span).sum::<f32>(), 1.0), "{ranges:?}");
        for (chain, &(_, span)) in chains.iter().zip(&ranges) {
            assert!(close(span / chain.len() as f32, 0.25), "every step weighs a quarter: {ranges:?}");
        }
    }

    /// A segment of two steps, `a` feeding `d`, listed terminal first so that
    /// the terminal cap is found by the segment's order, not by where it is
    /// listed. `a_metadata` and `d_metadata` are the caps' metadata.
    fn two_step_segment(a_metadata: &[(&str, &str)], d_metadata: &[(&str, &str)]) -> ResolvedGraph {
        let with = |mut step: ResolvedStep, metadata: &[(&str, &str)]| {
            for (key, value) in metadata {
                step.cap.metadata.insert(key.to_string(), value.to_string());
            }
            step
        };
        ResolvedGraph {
            nodes: HashMap::new(),
            steps: vec![
                with(step("d", OP_D, Some("a")), d_metadata),
                with(step("a", OP_A, None), a_metadata),
            ],
            graph_name: None,
        }
    }

    // TEST8059: a segment takes its activity timeout from the metadata of its
    // last cap, and that alone: the key on an earlier cap is not read.
    #[test]
    fn test8059_a_segment_takes_its_timeout_from_its_last_cap() {
        let graph = two_step_segment(&[], &[(ACTIVITY_TIMEOUT_METADATA_KEY, "600")]);
        assert_eq!(segment_activity_timeout(&graph).unwrap(), 600);

        let graph = two_step_segment(&[(ACTIVITY_TIMEOUT_METADATA_KEY, "600")], &[]);
        assert_eq!(segment_activity_timeout(&graph).unwrap(), DEFAULT_ACTIVITY_TIMEOUT_SECS);
        assert_eq!(DEFAULT_ACTIVITY_TIMEOUT_SECS, 120);
    }

    // TEST8069: an activity timeout a cap declares that is not a whole number of
    // seconds greater than 0 is refused, naming the cap, the key and the value;
    // it is never replaced by the default. A cap that declares none gets the
    // default.
    #[test]
    fn test8069_a_malformed_activity_timeout_is_refused_naming_the_cap() {
        for value in ["0", "10m", "-5", "", "1.5"] {
            let graph = two_step_segment(&[], &[(ACTIVITY_TIMEOUT_METADATA_KEY, value)]);
            let error = segment_activity_timeout(&graph)
                .expect_err(&format!("activity_timeout_secs = '{value}' must be refused"));
            let ExecutionError::CapMetadataInvalid { cap_urn, key, value: declared } = &error else {
                panic!("activity_timeout_secs = '{value}' must be refused as CapMetadataInvalid, got {error:?}");
            };
            assert_eq!(cap_urn, &graph.steps[0].cap.urn.to_string(), "the terminal cap is named");
            assert_eq!(key, ACTIVITY_TIMEOUT_METADATA_KEY);
            assert_eq!(declared, value);
            assert_eq!(
                error.attribution_class(),
                crate::failure::AttributionClass::Internal,
                "a broken declaration is the cap's own defect"
            );
            let message = error.to_string();
            assert!(message.contains(&format!("'{value}'")) && message.contains("op-d"), "{message}");
        }

        let graph = two_step_segment(&[], &[(ACTIVITY_TIMEOUT_METADATA_KEY, "30")]);
        assert_eq!(segment_activity_timeout(&graph).unwrap(), 30);
        let graph = two_step_segment(&[], &[]);
        assert_eq!(segment_activity_timeout(&graph).unwrap(), DEFAULT_ACTIVITY_TIMEOUT_SECS);
    }

    // TEST910: map_progress output is monotonic for monotonically increasing input
    #[test]
    fn test910_map_progress_monotonic() {
        let mut prev = map_progress(0.0, 0.1, 0.7);
        for i in 1..=100 {
            let p = i as f32 / 100.0;
            let curr = map_progress(p, 0.1, 0.7);
            assert!(
                curr >= prev,
                "map_progress must be monotonic: p={}, prev={}, curr={}",
                p,
                prev,
                curr
            );
            prev = curr;
        }
    }

    // TEST911: map_progress output is bounded within [base, base+weight]
    #[test]
    fn test911_map_progress_bounded() {
        let base = 0.15;
        let weight = 0.55;
        for i in -10..=110 {
            let p = i as f32 / 100.0;
            let result = map_progress(p, base, weight);
            assert!(
                result >= base && result <= base + weight,
                "map_progress({}, {}, {}) = {} must be in [{}, {}]",
                p,
                base,
                weight,
                result,
                base,
                base + weight
            );
        }
    }

    // TEST912: ProgressMapper correctly maps through a CapProgressFn
    #[test]
    fn test912_progress_mapper_reports_through_parent() {
        let reported = Arc::new(std::sync::Mutex::new(Vec::new()));
        let reported_clone = Arc::clone(&reported);
        let parent: CapProgressFn = Arc::new(move |p: f32, _cap: &str, msg: &str| {
            reported_clone.lock().unwrap().push((p, msg.to_string()));
        });

        let mapper = ProgressMapper::new(&parent, 0.2, 0.6);
        mapper.report(0.0, "", "start");
        mapper.report(0.5, "", "half");
        mapper.report(1.0, "", "done");

        let reports = reported.lock().unwrap();
        assert_eq!(reports.len(), 3);
        assert!((reports[0].0 - 0.2).abs() < 0.001, "0% maps to base=0.2");
        assert!((reports[1].0 - 0.5).abs() < 0.001, "50% maps to 0.5");
        assert!(
            (reports[2].0 - 0.8).abs() < 0.001,
            "100% maps to base+weight=0.8"
        );
    }

    // TEST913: ProgressMapper.as_cap_progress_fn produces same mapping
    #[test]
    fn test913_progress_mapper_as_cap_progress_fn() {
        let reported = Arc::new(std::sync::Mutex::new(Vec::new()));
        let reported_clone = Arc::clone(&reported);
        let parent: CapProgressFn = Arc::new(move |p: f32, _cap: &str, _msg: &str| {
            reported_clone.lock().unwrap().push(p);
        });

        let mapper = ProgressMapper::new(&parent, 0.1, 0.3);
        let pfn = mapper.as_cap_progress_fn();

        pfn(0.0, "", "a");
        pfn(0.5, "", "b");
        pfn(1.0, "", "c");

        let reports = reported.lock().unwrap();
        assert_eq!(reports.len(), 3);
        assert!((reports[0] - 0.1).abs() < 0.001);
        assert!((reports[1] - 0.25).abs() < 0.001);
        assert!((reports[2] - 0.4).abs() < 0.001);
    }

    // TEST914: ProgressMapper.sub_mapper chains correctly
    #[test]
    fn test914_progress_mapper_sub_mapper() {
        let reported = Arc::new(std::sync::Mutex::new(Vec::new()));
        let reported_clone = Arc::clone(&reported);
        let parent: CapProgressFn = Arc::new(move |p: f32, _cap: &str, _msg: &str| {
            reported_clone.lock().unwrap().push(p);
        });

        // Parent maps [0, 1] to [0.2, 0.8] (base=0.2, weight=0.6)
        let mapper = ProgressMapper::new(&parent, 0.2, 0.6);

        // Sub-mapper maps [0, 1] to the second half of parent's range
        // sub_base=0.5, sub_weight=0.5 → [0.2 + 0.5*0.6, 0.2 + (0.5+0.5)*0.6] = [0.5, 0.8]
        let sub = mapper.sub_mapper(0.5, 0.5).unwrap();
        sub.report(0.0, "", "sub_start");
        sub.report(1.0, "", "sub_end");

        let reports = reported.lock().unwrap();
        assert_eq!(reports.len(), 2);
        assert!((reports[0] - 0.5).abs() < 0.001, "sub 0% maps to 0.5");
        assert!((reports[1] - 0.8).abs() < 0.001, "sub 100% maps to 0.8");
    }

    // TEST7395: a sub-mapper's part is clamped to its parent's range: its
    // start and length each to [0, 1], and its length to what remains after
    // its start, so no part reports outside its parent; a NaN start or
    // length is refused, naming it.
    #[test]
    fn test7395_progress_sub_range_lies_within_its_parent() {
        let reported = Arc::new(std::sync::Mutex::new(Vec::new()));
        let reported_clone = Arc::clone(&reported);
        let parent: CapProgressFn = Arc::new(move |p: f32, _cap: &str, _msg: &str| {
            reported_clone.lock().unwrap().push(p);
        });
        // Over [0.2, 0.8].
        let mapper = ProgressMapper::new(&parent, 0.2, 0.6);
        for (sub_base, sub_weight, child, expected) in [
            (1.5, 2.0, 0.0, 0.8),
            (1.5, 2.0, 1.0, 0.8),
            (-0.5, 0.5, 0.0, 0.2),
            (-0.5, 0.5, 1.0, 0.5),
            (0.8, 0.5, 0.0, 0.68),
            (0.8, 0.5, 1.0, 0.8),
            (0.5, f32::INFINITY, 1.0, 0.8),
            (f32::NEG_INFINITY, 0.25, 1.0, 0.35),
        ] {
            reported.lock().unwrap().clear();
            mapper
                .sub_mapper(sub_base, sub_weight)
                .unwrap()
                .report(child, "", "");
            let got = reported.lock().unwrap()[0];
            assert!(
                (got - expected).abs() < 1e-6,
                "sub_mapper({sub_base}, {sub_weight}) maps {child} to {got}, not {expected}"
            );
            assert!(
                (0.2 - 1e-6..=0.8 + 1e-6).contains(&got),
                "{got} lies within the parent's [0.2, 0.8]"
            );
        }
        for (sub_base, sub_weight, argument) in [
            (f32::NAN, 0.5, "sub_base"),
            (0.5, f32::NAN, "sub_weight"),
        ] {
            let error = match mapper.sub_mapper(sub_base, sub_weight) {
                Err(error) => error,
                Ok(_) => panic!("a NaN {argument} must be refused"),
            };
            assert_eq!(error.argument, argument);
            assert_eq!(
                error.to_string(),
                format!("a progress sub-range's {argument} is NaN, which is not a number")
            );
        }
    }

    // TEST914b: ProgressMapper.with_step_sink emits the RAW child (the cap's own
    // fraction) to the step sink while the parent still receives the MAPPED overall.
    #[test]
    fn test914b_progress_mapper_step_sink_reports_raw_child() {
        let overall = Arc::new(std::sync::Mutex::new(Vec::new()));
        let overall_clone = Arc::clone(&overall);
        let parent: CapProgressFn = Arc::new(move |p: f32, _cap: &str, _msg: &str| {
            overall_clone.lock().unwrap().push(p);
        });
        let steps = Arc::new(std::sync::Mutex::new(Vec::new()));
        let steps_clone = Arc::clone(&steps);
        let sink: CapStepProgressFn = Arc::new(move |step: f32, cap: &str, token: &str| {
            steps_clone
                .lock()
                .unwrap()
                .push((step, cap.to_string(), token.to_string()));
        });

        // This cap occupies [0.5, 0.75] of the overall run (base=0.5, weight=0.25).
        let mapper = ProgressMapper::new(&parent, 0.5, 0.25).with_step_sink(&sink, &"tok-cap-x".parse().unwrap());
        mapper.report(0.0, "cap:x", "start");
        mapper.report(0.4, "cap:x", "mid");
        mapper.report(1.0, "cap:x", "end");
        // A sub-mapper of a step-sink mapper does NOT re-fire the sink (intra-cap
        // phase) — its child is not the cap's own progress.
        let sub = mapper.sub_mapper(0.0, 0.5).unwrap();
        sub.report(1.0, "cap:x", "phase");

        let steps = steps.lock().unwrap();
        let overall = overall.lock().unwrap();
        // The sink saw the cap's OWN progress, unmapped, exactly 3 times (not from the sub).
        assert_eq!(
            steps.len(),
            3,
            "only the group mapper fires the sink; sub_mapper does not"
        );
        assert!((steps[0].0 - 0.0).abs() < 0.001);
        assert!(
            (steps[1].0 - 0.4).abs() < 0.001,
            "sink gets the raw child, not the overall"
        );
        assert!((steps[2].0 - 1.0).abs() < 0.001);
        assert_eq!(steps[1].1, "cap:x");
        // Every step report carries the reporting cap's stable identity — the key
        // that disambiguates a repeated cap URN back to its exact strand step.
        assert_eq!(steps[0].2, "tok-cap-x");
        assert_eq!(steps[1].2, "tok-cap-x");
        assert_eq!(steps[2].2, "tok-cap-x");
        // The parent still saw that child mapped into [0.5, 0.75].
        assert!(
            (overall[1] - (0.5 + 0.4 * 0.25)).abs() < 0.001,
            "parent gets the mapped overall"
        );
    }

    // TEST8068: a step's own progress is passed on as its cartridge reports it,
    // and may go down: the step sink sees 0.8 and then 0.3, in that order.
    #[test]
    fn test8068_a_steps_own_progress_may_go_down() {
        let parent: CapProgressFn = Arc::new(|_p: f32, _cap: &str, _msg: &str| {});
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = Arc::clone(&seen);
        let sink: CapStepProgressFn = Arc::new(move |step: f32, _cap: &str, _token: &str| {
            recorded.lock().unwrap().push(step);
        });

        let mapper = ProgressMapper::new(&parent, 0.0, 1.0).with_step_sink(&sink, &"tok-step".parse().unwrap());
        mapper.report(0.8, "cap:x", "second pass");
        mapper.report(0.3, "cap:x", "third pass");

        assert_eq!(*seen.lock().unwrap(), vec![0.8, 0.3]);
    }

    // TEST915: Per-group subdivision produces monotonic, bounded progress for N groups
    //
    // Uses pre-computed boundaries (same pattern as production code) to guarantee
    // monotonicity regardless of f32 rounding.
    #[test]
    fn test915_per_group_subdivision_monotonic_bounded() {
        let all_progress = Arc::new(std::sync::Mutex::new(Vec::new()));
        let all_clone = Arc::clone(&all_progress);
        let parent: CapProgressFn = Arc::new(move |p: f32, _cap: &str, _msg: &str| {
            all_clone.lock().unwrap().push(p);
        });

        let n_groups: usize = 5;
        let boundaries: Vec<f32> = (0..=n_groups).map(|i| i as f32 / n_groups as f32).collect();

        for i in 0..n_groups {
            let base = boundaries[i];
            let weight = boundaries[i + 1] - base;
            let mapper = ProgressMapper::new(&parent, base, weight);

            // Each group reports 0%, 50%, 100%
            mapper.report(0.0, "", "start");
            mapper.report(0.5, "", "half");
            mapper.report(1.0, "", "done");
        }

        let progress = all_progress.lock().unwrap();
        assert_eq!(progress.len(), 15); // 5 groups * 3 reports

        // Verify monotonicity
        for i in 1..progress.len() {
            assert!(
                progress[i] >= progress[i - 1],
                "monotonic violation at index {}: {} < {}",
                i,
                progress[i],
                progress[i - 1]
            );
        }

        // Verify bounded [0.0, 1.0]
        for (i, &p) in progress.iter().enumerate() {
            assert!(
                p >= 0.0 && p <= 1.0,
                "Progress[{}]={} must be in [0.0, 1.0]",
                i,
                p
            );
        }

        // First should be 0.0 (group 0, 0%)
        assert!((progress[0] - 0.0).abs() < 0.001);
        // Last should be 1.0 (group 4, 100%)
        assert!((progress[14] - 1.0).abs() < 0.001);
    }

    // TEST916: ForEach item subdivision produces correct, monotonic ranges
    //
    // Mirrors the production code in interpreter.rs: pre-compute item boundaries
    // from the same formula so the end of item N and the start of item N+1 are
    // the same f32 value (no divergent accumulation paths).
    #[test]
    fn test916_foreach_item_subdivision() {
        let all_progress = Arc::new(std::sync::Mutex::new(Vec::new()));
        let all_clone = Arc::clone(&all_progress);
        let parent: CapProgressFn = Arc::new(move |p: f32, _cap: &str, _msg: &str| {
            all_clone.lock().unwrap().push(p);
        });

        // ForEach: prefix [0.0, 0.05), body [0.05, 0.95), suffix [0.95, 1.0)
        let body_base = 0.05_f32;
        let body_weight = 0.90_f32;
        let item_count: usize = 4;

        // Pre-compute boundaries from a single formula — same as production code
        let item_boundaries: Vec<f32> = (0..=item_count)
            .map(|i| body_base + body_weight * (i as f32 / item_count as f32))
            .collect();

        for i in 0..item_count {
            let item_base = item_boundaries[i];
            let item_weight = item_boundaries[i + 1] - item_base;
            let mapper = ProgressMapper::new(&parent, item_base, item_weight);

            // Each item reports 0% and 100%
            mapper.report(0.0, "", "item_start");
            mapper.report(1.0, "", "item_done");
        }

        let progress = all_progress.lock().unwrap();
        assert_eq!(progress.len(), 8); // 4 items * 2 reports

        // Item 0 start: body_base = 0.05
        assert!(
            (progress[0] - 0.05).abs() < 0.01,
            "item 0 start: got {}",
            progress[0]
        );
        // Item 0 end: boundary[1] = 0.05 + 0.90 * 0.25 = 0.275
        assert!(
            (progress[1] - 0.275).abs() < 0.01,
            "item 0 end: got {}",
            progress[1]
        );
        // Item 3 end: boundary[4] = 0.05 + 0.90 * 1.0 = 0.95
        assert!(
            (progress[7] - 0.95).abs() < 0.01,
            "item 3 end: got {}",
            progress[7]
        );

        // All monotonic — this is the core invariant
        for i in 1..progress.len() {
            assert!(
                progress[i] >= progress[i - 1],
                "monotonic violation at index {}: {} < {}",
                i,
                progress[i],
                progress[i - 1]
            );
        }
    }

    // TEST917: High-frequency progress emission does not violate bounds
    // (Regression test for the deadlock scenario — verifies computation stays bounded)
    #[test]
    fn test917_high_frequency_progress_bounded() {
        let count = Arc::new(AtomicU32::new(0));
        let max_val = Arc::new(std::sync::Mutex::new(f32::MIN));
        let min_val = Arc::new(std::sync::Mutex::new(f32::MAX));

        let count_clone = Arc::clone(&count);
        let max_clone = Arc::clone(&max_val);
        let min_clone = Arc::clone(&min_val);
        let parent: CapProgressFn = Arc::new(move |p: f32, _cap: &str, _msg: &str| {
            count_clone.fetch_add(1, Ordering::Relaxed);
            let mut max = max_clone.lock().unwrap();
            if p > *max {
                *max = p;
            }
            let mut min = min_clone.lock().unwrap();
            if p < *min {
                *min = p;
            }
        });

        let mapper = ProgressMapper::new(&parent, 0.1, 0.8);

        // Simulate 100,000 rapid progress updates (like model download without throttle)
        for i in 0..100_000 {
            let p = i as f32 / 100_000.0;
            mapper.report(p, "", "downloading");
        }

        assert_eq!(count.load(Ordering::Relaxed), 100_000);
        let min = *min_val.lock().unwrap();
        let max = *max_val.lock().unwrap();
        assert!(min >= 0.1, "min {} must be >= base 0.1", min);
        assert!(max <= 0.9, "max {} must be <= base+weight 0.9", max);
    }

    // TEST20078: the adapter groups a host refuses are stated per cartridge,
    // with both URNs of the conflict and whose the other is, what was done,
    // and that the manifest should be fixed.
    //
    // A refusal was only an engine log line. txtcartridge's own text-formats
    // group, whose `media:ext=txt;text=prose` conforms to its
    // `media:text=prose`, was refused on every start, and nothing a person
    // reads said so.
    #[test]
    fn test20078_refused_adapter_groups_are_stated_per_cartridge() {
        let group = |name: &str, urns: &[&str]| crate::CapGroup {
            name: name.to_string(),
            caps: Vec::new(),
            adapter_urns: urns.iter().map(|urn| urn.to_string()).collect(),
        };
        let cartridges = vec![
            ("datacartridge".to_string(), "1.0".to_string(), vec![group("data", &["media:enc=utf8;fmt=json"])]),
            ("jsoncartridge".to_string(), "0.2".to_string(), vec![group("json", &["media:enc=utf8;fmt=json;record"])]),
            ("txtcartridge".to_string(), "1.338.840".to_string(), vec![
                group("text-formats", &["media:ext=txt;text=prose", "media:text=prose"]),
                group("no-adapters", &[]),
            ]),
        ];
        let fabric = std::sync::Arc::new(crate::FabricRegistry::new_for_test());
        let stated = super::adapter_groups_as_registered(fabric, &cartridges);

        assert_eq!(stated.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), ["datacartridge", "jsoncartridge", "txtcartridge"]);
        assert!(stated[0].refused.is_empty(), "registered first, datacartridge keeps its group");
        assert_eq!(stated[1].refused, vec![super::RefusedAdapterGroup {
            group: "json".to_string(),
            adapter_urn: "media:enc=utf8;fmt=json;record".to_string(),
            conflicting_adapter_urn: "media:enc=utf8;fmt=json".to_string(),
            conflicting_cartridge_id: "datacartridge".to_string(),
            conflicting_group: "data".to_string(),
        }]);
        assert_eq!(stated[2].refused, vec![super::RefusedAdapterGroup {
            group: "text-formats".to_string(),
            adapter_urn: "media:ext=txt;text=prose".to_string(),
            conflicting_adapter_urn: "media:text=prose".to_string(),
            conflicting_cartridge_id: "txtcartridge".to_string(),
            conflicting_group: "text-formats".to_string(),
        }]);

        let txt = stated[2].refused[0].statement("txtcartridge");
        assert!(txt.contains("adapter group 'text-formats' is not registered"), "{txt}");
        assert!(txt.contains("media:ext=txt;text=prose conflicts with media:text=prose, declared by the same group"), "{txt}");
        assert!(txt.contains("its caps still run"), "{txt}");
        assert!(txt.contains("The manifest of txtcartridge should be fixed"), "{txt}");
        let json = stated[1].refused[0].statement("jsoncartridge");
        assert!(json.contains("declared by the group 'data' of datacartridge"), "{json}");
    }
}

#[cfg(test)]
#[path = "offline_cartridges_tests.rs"]
mod offline_cartridges_tests;
