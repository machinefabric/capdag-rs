//! Shared stream I/O operations for cap execution.
//!
//! These functions handle the bifaci protocol's CBOR transport layer:
//! sending input streams to cartridges and collecting/decoding their
//! responses. Used by both the floom-engine engine (capdag_service) and
//! the capdag CLI orchestrator executor.
//!
//! The key invariant: node data between caps is stored as raw bytes
//! (unwrapped from CBOR transport). Sequence-mode output is stored
//! as an RFC 8742 CBOR sequence where each item's CBOR Bytes/Text
//! wrapper has been unwrapped to raw bytes, then re-encoded as
//! CBOR Bytes for self-delimiting boundaries.

use crate::bifaci::frame::{Frame, FrameType, LogRecord, MessageId};
use crate::bifaci::relay_switch::RelaySwitch;
use crate::orchestrator::executor::{CapProgressFn, Downloads};
use crate::planner::StepToken;
use crate::StreamMeta;
use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use thiserror::Error;
use tokio::sync::mpsc;

#[derive(Debug, Error)]
pub enum StreamIoError {
    #[error("Stream I/O error: {0}")]
    Transport(String),

    #[error("CBOR encoding error: {0}")]
    CborEncode(String),

    #[error("CBOR decoding error: {0}")]
    CborDecode(String),

    #[error("Protocol error: {0}")]
    Protocol(String),

    #[error("Protocol error: expected Bytes or Text in CBOR transport at item {index}, got {description}")]
    UnexpectedCborType { index: usize, description: String },

    /// Cap-level failure: the cartridge returned END without success, ERR frame,
    /// or the response channel closed without an END. `cap_urn` identifies the
    /// failing cap; `details` carries the cartridge's error message or the
    /// protocol violation detail. `code` and `class` carry the failure identity
    /// DECLARED at the emit source (docs/failure-taxonomy.md): the ERR frame's
    /// code + class when one arrived, `None` + `Internal` for engine-detected
    /// protocol violations. `arg_urn` is the emit source's argument
    /// attribution — the ERR frame's `arg_urn` when it carried one, `None`
    /// otherwise (never inferred here). `hint` is the ERR frame's `hint`: what
    /// a person does next, when the emit source said.
    #[error("Cap '{cap_urn}' failed: {details}")]
    Terminal {
        cap_urn: String,
        code: Option<String>,
        class: crate::failure::AttributionClass,
        details: String,
        arg_urn: Option<String>,
        hint: Option<String>,
    },

    /// A live input the host streams failed: what its capture declared, when
    /// it declared anything (`ExecutionError::LiveInputFailed`).
    #[error("{details}")]
    LiveInput {
        code: Option<String>,
        class: crate::failure::AttributionClass,
        details: String,
    },

    /// Writer failure — the `IncrementalWriter` returned an error while
    /// persisting chunk data.
    #[error("Writer error: {0}")]
    Writer(String),

    /// A cap emitted an output STREAM_START whose media URN violates its
    /// declared effect contract: the emission does not satisfy
    /// `CapUrn::is_conformant_runtime_output` for the runtime input the
    /// engine fed it (the cap's declared main-input URN — spec 13.2 labels
    /// every stream the orchestrator sends with it). The plan was built on
    /// the effect promise, so a violating emission fails hard HERE — at
    /// receipt, before any relabel or forward can mask it — attributed
    /// Internal (the cartridge broke its own declared contract; not a user
    /// input problem).
    #[error(
        "Cap '{cap_urn}' violated its effect contract: effect={effect}, runtime input '{runtime_input}', expected output '{expected}', emitted '{actual}'"
    )]
    EffectContract {
        cap_urn: String,
        effect: String,
        runtime_input: String,
        expected: String,
        actual: String,
    },

    /// A cap emitted an output STREAM_START whose shape violates its
    /// declared stream contract (15.2 §Streaming Contracts): it opened an
    /// UNBOUNDED stream from an output declared `streaming: false` (every
    /// stream bounded — the promise the executor's hop rule and every
    /// whole-value consumer downstream were built on), or it emitted in a
    /// cardinality mode other than the declared `is_sequence`. Fails hard at
    /// receipt, attributed Internal: the cartridge broke its own declaration.
    #[error(
        "Cap '{cap_urn}' violated its stream contract: declared is_sequence={declared_is_sequence} streaming={declared_streaming}, emitted is_sequence={emitted_is_sequence} unbounded={emitted_unbounded}"
    )]
    StreamContract {
        cap_urn: String,
        declared_is_sequence: bool,
        declared_streaming: bool,
        emitted_is_sequence: bool,
        emitted_unbounded: bool,
    },

    /// A cap's response broke what its definition declares of its outputs
    /// (13.2 §Outputs): a stream for a main output the cap does not have; a
    /// stream naming an output the cap does not declare, or its main output;
    /// a second stream for one output; an output that is not the
    /// main one carrying a type other than its own (or other than the input,
    /// when it carries the input); a request that ended without a stream for
    /// a required output. Fails hard at receipt, attributed Internal: the
    /// cartridge broke its own declaration.
    #[error("Cap '{cap_urn}' violated its output contract: {detail}")]
    OutputContract { cap_urn: String, detail: String },
}

/// The declared shape of one output's stream — `CapOutput::is_sequence`
/// and `CapOutput::streaming` — carried to the receipt points so every
/// STREAM_START is audited against the definition the plan was built on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputContract {
    pub is_sequence: bool,
    pub streaming: bool,
}

impl OutputContract {
    /// The shape of a cap definition's MAIN output. A cap with no output
    /// (`out=media:void`) has nothing to audit: both flags are false.
    pub fn of(cap: &crate::Cap) -> Self {
        let (_, streaming) = cap.streaming_shape();
        let (_, is_sequence) = cap.sequence_shape();
        Self { is_sequence, streaming }
    }
}

/// One output a cap declares, as the engine holds the cap's response to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclaredOutput {
    /// The output's media URN: its identity, and — for an output other than
    /// the main one — what its stream names.
    pub urn: crate::MediaUrn,
    /// Its label in the definition (RULE19). Never consulted to find it.
    pub name: String,
    pub shape: OutputContract,
    /// An optional output may send no stream: it did not fire.
    pub optional: bool,
    /// The output carries the cap's input, type unchanged, not its own URN.
    pub carries_input: bool,
    /// The output whose URN is the cap URN's `out=`.
    pub main: bool,
}

/// The outputs a cap declares: what its response is held to (13.2 §Outputs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResponseContract {
    outputs: Vec<DeclaredOutput>,
}

impl ResponseContract {
    /// The contract of a cap definition: every output it declares.
    pub fn of(cap: &crate::Cap) -> Result<Self, StreamIoError> {
        let main = cap.main_output();
        let mut outputs = Vec::with_capacity(cap.get_outputs().len());
        for output in cap.get_outputs() {
            let urn = crate::MediaUrn::from_string(&output.media_urn).map_err(|e| {
                StreamIoError::Protocol(format!(
                    "cap '{}' declares an output that is not a media URN ('{}'): {}",
                    cap.urn, output.media_urn, e
                ))
            })?;
            outputs.push(DeclaredOutput {
                urn,
                name: output.name.clone(),
                shape: OutputContract {
                    is_sequence: output.is_sequence,
                    streaming: output.streaming,
                },
                optional: output.optional,
                carries_input: output.carries.is_some(),
                main: main.map_or(false, |m| std::ptr::eq(m, output)),
            });
        }
        Ok(Self { outputs })
    }

    /// The contract of a cap known by its URN alone: the one output the URN
    /// states, required and in the given shape — none when `out=` is void.
    pub fn main_only(cap_urn: &str, shape: OutputContract) -> Result<Self, StreamIoError> {
        let cap = crate::CapUrn::from_string(cap_urn).map_err(|e| {
            StreamIoError::Protocol(format!("cap URN '{}' does not parse: {}", cap_urn, e))
        })?;
        let out = cap.out_media_urn().map_err(|e| {
            StreamIoError::Protocol(format!(
                "cap '{}' declared output is not a valid media URN: {}",
                cap_urn, e
            ))
        })?;
        let void = crate::MediaUrn::from_string(crate::urn::media_urn::MEDIA_VOID)
            .expect("MEDIA_VOID is a valid MediaUrn");
        if out.is_equivalent(&void) {
            return Ok(Self { outputs: Vec::new() });
        }
        Ok(Self {
            outputs: vec![DeclaredOutput {
                urn: out,
                name: "output".to_string(),
                shape,
                optional: false,
                carries_input: false,
                main: true,
            }],
        })
    }

    /// Every declared output, in declaration order.
    pub fn outputs(&self) -> &[DeclaredOutput] {
        &self.outputs
    }

    /// The main output, if the cap has one.
    pub fn main(&self) -> Option<&DeclaredOutput> {
        self.outputs.iter().find(|o| o.main)
    }

    /// The main output's shape; both flags false for a cap with no output.
    pub fn main_shape(&self) -> OutputContract {
        self.main().map_or(
            OutputContract {
                is_sequence: false,
                streaming: false,
            },
            |o| o.shape,
        )
    }
}

// =============================================================================
// Effect audit
// =============================================================================

/// Audits a cap's emitted output STREAM_START media against its declared
/// effect contract, at the frame boundary where the engine receives it.
///
/// The audit base is the cap's declared main-input media URN (`in=`): the
/// orchestrator labels every stream it feeds a cap with the declared arg URN
/// (spec 13.2 — heads in `send_group_input`, hops via the forward relabel),
/// so that label is the runtime input the cap actually saw and the only
/// basis its emission can honestly be derived from. The decision itself is
/// `CapUrn::is_conformant_runtime_output` — the ONE effect-conformance
/// predicate — never re-derived here. What the value the stream carries is —
/// its label, which the engine keeps — is asked of the audit separately
/// ([`value_label`](Self::value_label)), from what the cap was really fed.
pub struct ResponseAudit {
    cap_urn_str: String,
    cap: crate::CapUrn,
    runtime_input: crate::MediaUrn,
    /// The outputs the cap declares. Each stream is audited against the one
    /// it names — type, cardinality and boundedness on the same STREAM_START,
    /// so a cap lying about any of them fails at the same boundary.
    contract: ResponseContract,
    /// Which declared output each response stream is, by stream id.
    streams: HashMap<String, usize>,
    /// Which declared outputs have a stream.
    opened: Vec<bool>,
}

impl ResponseAudit {
    /// Build the audit for one cap invocation. Fails when the cap URN does
    /// not parse or its declared `in=` is not a valid media URN — engine-side
    /// inconsistencies that must fail hard, not skip the audit.
    pub fn new(cap_urn: &str, contract: ResponseContract) -> Result<Self, StreamIoError> {
        let cap = crate::CapUrn::from_string(cap_urn).map_err(|e| {
            StreamIoError::Protocol(format!(
                "effect audit: cap URN '{}' does not parse: {}",
                cap_urn, e
            ))
        })?;
        let runtime_input = cap.in_media_urn().map_err(|e| {
            StreamIoError::Protocol(format!(
                "effect audit: cap '{}' declared input is not a valid media URN: {}",
                cap_urn, e
            ))
        })?;
        let opened = vec![false; contract.outputs.len()];
        Ok(Self {
            cap_urn_str: cap_urn.to_string(),
            cap,
            runtime_input,
            contract,
            streams: HashMap::new(),
            opened,
        })
    }

    /// The declared outputs this audit enforces.
    pub fn contract(&self) -> &ResponseContract {
        &self.contract
    }

    fn breach(&self, detail: String) -> StreamIoError {
        StreamIoError::OutputContract {
            cap_urn: self.cap_urn_str.clone(),
            detail,
        }
    }

    /// Audit one response STREAM_START and say which declared output it is.
    ///
    /// A stream that names no output is the main output's; one that names an
    /// output is that declared output's, and never the main one. The output
    /// must have no stream yet; what the stream carries must be what that
    /// output carries (the main output per the cap's
    /// effect, another output its own URN, an output that carries the input
    /// the input's type); and its `is_sequence` and `unbounded` flags must be
    /// that output's declared shape. The type is checked before the shape (an
    /// emission of the wrong TYPE is the graver lie).
    pub fn audit_frame(
        &mut self,
        frame: &crate::bifaci::frame::Frame,
    ) -> Result<&DeclaredOutput, StreamIoError> {
        let index = self.audit_stream_start(frame)?;
        Ok(&self.contract.outputs[index])
    }

    /// [`audit_frame`](Self::audit_frame), saying which declared output the
    /// stream is by its index in the contract's outputs.
    pub fn audit_stream_start(
        &mut self,
        frame: &crate::bifaci::frame::Frame,
    ) -> Result<usize, StreamIoError> {
        let stream_id = frame.stream_id.clone().unwrap_or_default();
        let index = match frame.output_urn() {
            // The stream that names no output is the main output's.
            None => self.contract.outputs.iter().position(|o| o.main).ok_or_else(|| {
                self.breach(format!(
                    "response stream '{}' is a main output's (it names no output), and the cap declares none",
                    stream_id
                ))
            })?,
            Some(named) => {
                let named_urn = crate::MediaUrn::from_string(named).map_err(|e| {
                    self.breach(format!(
                        "response stream '{}' names an output that is not a media URN ('{}'): {}",
                        stream_id, named, e
                    ))
                })?;
                let index = self
                    .contract
                    .outputs
                    .iter()
                    .position(|o| o.urn.is_equivalent(&named_urn))
                    .ok_or_else(|| {
                        self.breach(format!(
                            "a response stream names output '{}', which the cap does not declare",
                            named
                        ))
                    })?;
                if self.contract.outputs[index].main {
                    return Err(self.breach(format!(
                        "a response stream names the main output ('{}') — the main output's stream names none",
                        named
                    )));
                }
                index
            }
        };
        let named = self.contract.outputs[index].urn.to_string();
        if self.opened[index] {
            return Err(self.breach(format!("a second response stream for output '{}'", named)));
        }

        let output = &self.contract.outputs[index];
        if output.main {
            self.audit(frame.media_urn.as_deref())?;
        } else {
            let emitted = self.emitted_media(frame.media_urn.as_deref())?;
            let (expected, holds) = if output.carries_input {
                (&self.runtime_input, emitted.is_equivalent(&self.runtime_input))
            } else {
                (&output.urn, emitted.within_complete(&output.urn))
            };
            if !holds {
                return Err(self.breach(format!(
                    "output '{}' carries '{}', expected '{}'{}",
                    named,
                    emitted,
                    expected,
                    if output.carries_input { " (the cap's input, unchanged)" } else { "" }
                )));
            }
        }

        // Every stream a cap's output opens states its cardinality: one that
        // does not is a breach of the output contract, not assumed to match.
        let emitted_is_sequence = frame.is_sequence.ok_or_else(|| {
            self.breach(format!("the stream for output '{}' does not state is_sequence", named))
        })?;
        let emitted_unbounded = frame.is_unbounded();
        let sequence_lie = emitted_is_sequence != output.shape.is_sequence;
        let boundedness_lie = emitted_unbounded && !output.shape.streaming;
        if sequence_lie || boundedness_lie {
            return Err(StreamIoError::StreamContract {
                cap_urn: self.cap_urn_str.clone(),
                declared_is_sequence: output.shape.is_sequence,
                declared_streaming: output.shape.streaming,
                emitted_is_sequence,
                emitted_unbounded,
            });
        }

        self.opened[index] = true;
        self.streams.insert(stream_id, index);
        Ok(index)
    }

    /// The declared output the audited stream `stream_id` is. `None` for a
    /// stream this audit has not seen a STREAM_START for.
    pub fn output_of(&self, stream_id: Option<&str>) -> Option<&DeclaredOutput> {
        self.output_index_of(stream_id)
            .map(|index| &self.contract.outputs[index])
    }

    /// The index, among the contract's outputs, of the declared output the
    /// audited stream `stream_id` is.
    pub fn output_index_of(&self, stream_id: Option<&str>) -> Option<usize> {
        self.streams.get(stream_id.unwrap_or_default()).copied()
    }

    /// Whether `stream_id` is the stream of the cap's main output.
    pub fn is_main_stream(&self, stream_id: Option<&str>) -> bool {
        self.output_of(stream_id).map_or(false, |o| o.main)
    }

    /// Audit a successful end of the request, and say which outputs it gave
    /// as empty sequences. A required output that is one value must have a
    /// stream: an empty value is not known to be of the output's type. A
    /// required sequence without one is empty, and the step gives it so; an
    /// optional output without one did not fire.
    ///
    /// Returns the indices, among the contract's outputs, of the required
    /// sequences that had no stream.
    pub fn audit_end(&self) -> Result<Vec<usize>, StreamIoError> {
        let mut empty = Vec::new();
        for (index, (output, opened)) in self.contract.outputs.iter().zip(&self.opened).enumerate() {
            if output.optional || *opened {
                continue;
            }
            if !output.shape.is_sequence {
                return Err(self.breach(format!(
                    "the request ended without a stream for required output '{}' ({}), which is one value",
                    output.name, output.urn
                )));
            }
            empty.push(index);
        }
        Ok(empty)
    }

    /// What the value a stream carries is: its label, which the engine keeps
    /// and applies the next step's effect to (13.2 §Response media labeling).
    /// Asked once [`audit_stream_start`](Self::audit_stream_start) has accepted
    /// `frame` as the stream of output `index`; `runtime_input` is the label of
    /// what the step was fed on its main input.
    ///
    /// - The main output of a declared cap, and any output that does not
    ///   carry the input: the audited emission.
    /// - The main output of an `effect=none` or `effect=patch` cap: what the
    ///   effect makes of `runtime_input`
    ///   ([`CapUrn::apply_to_runtime_input_media`](crate::CapUrn::apply_to_runtime_input_media)).
    /// - An output that carries the input: `runtime_input`.
    pub fn value_label(
        &self,
        index: usize,
        frame: &crate::bifaci::frame::Frame,
        runtime_input: &crate::MediaUrn,
    ) -> Result<crate::MediaUrn, StreamIoError> {
        let output = self.contract.outputs.get(index).ok_or_else(|| {
            StreamIoError::Protocol(format!(
                "value label: cap '{}' declares no output #{}",
                self.cap_urn_str, index
            ))
        })?;
        if !self.follows_input(output) {
            return self.emitted_media(frame.media_urn.as_deref());
        }
        self.followed_label(output, runtime_input)
    }

    /// What the empty sequence a required output gave without a stream
    /// ([`audit_end`](Self::audit_end)) is: what its stream would have been
    /// labelled with had it stated nothing. An output that carries the input,
    /// or the main output of an `effect=none` or `effect=patch` cap, follows
    /// `runtime_input` as [`value_label`](Self::value_label) says; any other
    /// output is its declared media URN.
    pub fn empty_sequence_label(
        &self,
        index: usize,
        runtime_input: &crate::MediaUrn,
    ) -> Result<crate::MediaUrn, StreamIoError> {
        let output = self.contract.outputs.get(index).ok_or_else(|| {
            StreamIoError::Protocol(format!(
                "empty sequence label: cap '{}' declares no output #{}",
                self.cap_urn_str, index
            ))
        })?;
        if !self.follows_input(output) {
            return Ok(output.urn.clone());
        }
        self.followed_label(output, runtime_input)
    }

    /// Whether what `output` holds is decided by what the cap was fed: it
    /// carries the input, or it is the main output of an `effect=none` or
    /// `effect=patch` cap.
    fn follows_input(&self, output: &DeclaredOutput) -> bool {
        output.carries_input
            || (output.main
                && matches!(
                    self.cap.effect(),
                    crate::urn::cap_urn::CapEffect::None | crate::urn::cap_urn::CapEffect::Patch
                ))
    }

    /// The label of an output that follows its input, given `runtime_input`.
    fn followed_label(
        &self,
        output: &DeclaredOutput,
        runtime_input: &crate::MediaUrn,
    ) -> Result<crate::MediaUrn, StreamIoError> {
        if output.carries_input {
            return Ok(runtime_input.clone());
        }
        self.cap.apply_to_runtime_input_media(runtime_input).map_err(|e| {
            StreamIoError::Protocol(format!(
                "label: what cap '{}' gives for '{}' cannot be known: {}",
                self.cap_urn_str, runtime_input, e
            ))
        })
    }

    /// The media URN a STREAM_START carries, parsed. An unlabeled or
    /// unparseable emission is a `Protocol` error.
    fn emitted_media(&self, emitted: Option<&str>) -> Result<crate::MediaUrn, StreamIoError> {
        let emitted_str = match emitted {
            Some(s) if !s.is_empty() => s,
            _ => {
                return Err(StreamIoError::Protocol(format!(
                    "cap '{}' emitted an output STREAM_START without a media URN \
                     label — every output stream must be labeled",
                    self.cap_urn_str
                )));
            }
        };
        crate::MediaUrn::from_string(emitted_str).map_err(|e| {
            StreamIoError::Protocol(format!(
                "cap '{}' emitted an output STREAM_START with invalid media URN '{}': {}",
                self.cap_urn_str, emitted_str, e
            ))
        })
    }

    /// Audit the label of the MAIN output's STREAM_START. `Ok(())` iff the
    /// emission satisfies the declared effect contract. An unlabeled or
    /// unparseable emission, and an audit that cannot run (inference
    /// impossible — an upstream inconsistency), are `Protocol` errors; a
    /// clean contract violation is `EffectContract`. Both fail hard.
    pub fn audit(&self, emitted: Option<&str>) -> Result<(), StreamIoError> {
        let emitted_urn = self.emitted_media(emitted)?;
        let emitted_str = emitted.unwrap_or_default();
        let conformant = self
            .cap
            .is_conformant_runtime_output(&self.runtime_input, &emitted_urn)
            .map_err(|e| {
                StreamIoError::Protocol(format!(
                    "effect audit for cap '{}' could not run: {}",
                    self.cap_urn_str, e
                ))
            })?;
        if conformant {
            return Ok(());
        }
        // The predicate ran, so the inference is computable; recompute it
        // only to NAME the expectation in the failure (diagnostics — the
        // predicate above is the sole decision-maker).
        let expected = self
            .cap
            .apply_to_runtime_input_media(&self.runtime_input)
            .map(|m| m.to_string())
            .unwrap_or_else(|e| format!("<uninferable: {}>", e));
        Err(StreamIoError::EffectContract {
            cap_urn: self.cap_urn_str.clone(),
            effect: self.cap.effect().as_str().to_string(),
            runtime_input: self.runtime_input.to_string(),
            expected,
            actual: emitted_str.to_string(),
        })
    }
}

// =============================================================================
// Activity tracking
// =============================================================================

/// How long a map may go without progress from any of its runs before it is
/// warned about, once: "This ForEach step has had no progress for 120s;
/// continuing to wait. Use Cancel to abort." The map keeps waiting; stopping
/// it is a cancel.
pub const PIPELINE_STALL_TIMEOUT_SECS: u64 = 120;

/// When a step is said to have stalled: once nothing has come from it for
/// `timeout_secs`, nor has any more of what its run is downloading. A step
/// that waits for a cartridge or a model is silent while the download moves.
#[derive(Clone)]
pub struct ActivityBound {
    pub timeout_secs: u64,
    pub downloads: Arc<Downloads>,
}

/// Per-cap activity timer used by `collect_terminal_output`.
///
/// Tracks time since the last activity frame from a cap. A "queued" LOG frame
/// pauses the timer (the cartridge has confirmed receipt but is waiting for a
/// handler slot), and any other LOG, progress, or data frame unpauses it and
/// resets the clock.
pub struct ActivityTimer {
    last_activity: Instant,
    paused: bool,
    bound: ActivityBound,
}

impl ActivityTimer {
    pub fn new(bound: &ActivityBound) -> Self {
        Self {
            last_activity: Instant::now(),
            paused: false,
            bound: bound.clone(),
        }
    }

    /// Record activity and resume if paused.
    pub fn touch(&mut self) {
        self.last_activity = Instant::now();
        self.paused = false;
    }

    /// Pause the timeout (request is queued, no progress expected).
    pub fn pause(&mut self) {
        self.paused = true;
    }

    /// Handle a LOG frame's level:
    /// - `"queued"` → pause (request waiting in cartridge queue)
    /// - anything else → touch (handler active, reset timer)
    pub fn handle_log_level(&mut self, level: &str) {
        match level {
            "queued" => self.pause(),
            _ => self.touch(),
        }
    }

    /// Whether the timeout has been exceeded with nothing the run waits for
    /// moving: then the downloads that stand still, by name. `None` when
    /// paused.
    pub fn stalled(&self) -> Option<Vec<String>> {
        if self.paused {
            return None;
        }
        self.bound.downloads.standing_still(self.last_activity, Duration::from_secs(self.bound.timeout_secs))
    }
}

/// Shared timestamp for pipeline-level stall detection.
///
/// Stores `Instant::elapsed().as_millis()` of the last progress event.
/// Updated by any body's progress callback. Read by the watchdog task.
pub struct PipelineProgressTracker {
    epoch: Instant,
    last_progress_ms: AtomicU64,
    /// The live feeds a map iterates, until a step of its body answers.
    unread: Vec<crate::bifaci::live_feed::LiveFeedHandle>,
}

impl Default for PipelineProgressTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl PipelineProgressTracker {
    pub fn new() -> Self {
        let epoch = Instant::now();
        Self {
            epoch,
            last_progress_ms: AtomicU64::new(epoch.elapsed().as_millis() as u64),
            unread: Vec::new(),
        }
    }

    /// The tracker of a map over `feeds`: the map's reading of them has
    /// started once a step of its body answers, which is the first progress.
    pub(crate) fn over_feeds(feeds: Vec<crate::bifaci::live_feed::LiveFeedHandle>) -> Self {
        Self { unread: feeds, ..Self::new() }
    }

    /// Record that progress was observed.
    pub fn touch(&self) {
        self.last_progress_ms
            .store(self.epoch.elapsed().as_millis() as u64, Ordering::Relaxed);
        self.unread.iter().for_each(|feed| feed.read());
    }

    /// Whether the stall timeout has been exceeded with nothing of
    /// `downloads`, the run's, moving either: then those that stand still, by
    /// name.
    pub fn stalled(&self, downloads: &Downloads) -> Option<Vec<String>> {
        let last = self.epoch + Duration::from_millis(self.last_progress_ms.load(Ordering::Relaxed));
        downloads.standing_still(last, Duration::from_secs(PIPELINE_STALL_TIMEOUT_SECS))
    }
}

// =============================================================================
// Logging callback
// =============================================================================

/// One transient, non-progress diagnostic emitted while a pipeline is live.
/// The stable step token is the graph address; `body_index` only identifies a
/// ForEach item within that step and is never used as a node address.
#[derive(Debug, Clone)]
pub struct PipelineLogRecord {
    pub step_token_id: Option<StepToken>,
    pub cap_urn: Option<String>,
    pub level: String,
    pub attribution_class: crate::failure::AttributionClass,
    pub message: String,
    pub meta: Option<StreamMeta>,
    pub body_index: Option<usize>,
    pub arg_urn: Option<String>,
}

impl PipelineLogRecord {
    pub fn attributed(
        step_token_id: &StepToken,
        cap_urn: impl Into<String>,
        level: impl Into<String>,
        attribution_class: crate::failure::AttributionClass,
        message: impl Into<String>,
    ) -> Self {
        Self {
            step_token_id: Some(step_token_id.clone()),
            cap_urn: Some(cap_urn.into()),
            level: level.into(),
            attribution_class,
            message: message.into(),
            meta: None,
            body_index: None,
            arg_urn: None,
        }
    }
}

pub type PipelineLogFn = Arc<dyn Fn(PipelineLogRecord) + Send + Sync>;

// =============================================================================
// Run events
// =============================================================================

/// What the run itself observes (13.4): an event of the run, said once in its
/// own form, never as a diagnostic. A run's diagnostics are its cartridges'
/// LOG frames ([`PipelineLogRecord`]), and a step's failure is its report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunNote {
    /// A live input is being read: `input`, a node the run was given the live
    /// source `reference_urn` at, is read by `step_token_id` (the step it is
    /// sent to, or the map whose items it is) from now until the input ends
    /// or the run is stopped. Said once for each step or map that reads it,
    /// whoever opened it: the host a device's, its cartridge any other.
    LiveInput {
        step_token_id: StepToken,
        input: String,
        reference_urn: String,
    },
    /// Items a live feed dropped at its capture edge before the item it
    /// delivered: `lost` of them before item `item` (from 0) of `input`, the
    /// node the map reads it from.
    FeedGap {
        step_token_id: StepToken,
        input: String,
        item: usize,
        lost: u64,
    },
    /// A step with no activity past its timeout, while nothing the run
    /// downloads moved either: said once while the run keeps waiting.
    /// `downloads` are the cartridges, by id, and the models, by spec, whose
    /// download stands still.
    Stalled {
        step_token_id: StepToken,
        cap_urn: Option<String>,
        body_index: Option<usize>,
        seconds: u64,
        downloads: Vec<String>,
    },
    /// A call to an abstract cap, and the one concrete cap that specializes
    /// it for what the call was sent, which ran: `<alias> → <cap>`.
    Narrowed {
        step_token_id: StepToken,
        /// The abstract cap's alias.
        alias: String,
        /// The alias of the concrete cap that ran.
        cap: String,
        /// The URN of the concrete cap that ran.
        cap_urn: String,
        body_index: Option<usize>,
    },
    /// A device feed the host opened for `input`, the node the run was given
    /// it at, ended: what it delivered, as the record a cartridge sends of a
    /// feed it opened (13.2 §Reference Media). Said once, when the feed ends
    /// — stopped, its stop condition reached, its device ended, or the run
    /// let it go.
    LiveFeedEnded {
        input: String,
        tally: crate::bifaci::live_feed::LiveFeedTally,
    },
}

pub type RunNoteFn = Arc<dyn Fn(RunNote) + Send + Sync>;

fn emit_pipeline_log(
    log_fn: Option<&PipelineLogFn>,
    step_token_id: &StepToken,
    cap_urn: &str,
    level: &str,
    attribution_class: crate::failure::AttributionClass,
    message: &str,
    meta: Option<StreamMeta>,
    body_index: Option<usize>,
    arg_urn: Option<String>,
) {
    if let Some(log_fn) = log_fn {
        let mut record = PipelineLogRecord::attributed(
            step_token_id,
            cap_urn,
            level,
            attribution_class,
            message,
        );
        record.meta = meta;
        record.body_index = body_index;
        record.arg_urn = arg_urn;
        log_fn(record);
    }
}

// =============================================================================
// Credit plumbing (flow control, L9–L15)
// =============================================================================

/// Grants credit back to the producing cartridge for consumed response
/// chunks. Arguments: `(stream_id, chunks_consumed)`. Implementations send a
/// CREDIT frame toward the cartridge (via the switch for the engine path,
/// via the forwarding channel for pipelined execution).
pub type CreditGrantFn = Arc<dyn Fn(Option<String>, u64) + Send + Sync>;

/// The receive-side credit plumbing for a collect/forward loop (L10/L14):
/// `router` delivers inbound CREDIT frames (the cartridge crediting OUR input
/// streams) to the engine-side send gates; `grant` replenishes the
/// cartridge's output window as response chunks are consumed; `window` is the
/// negotiated window of each of its streams, which decides how grants are
/// batched (`bifaci::credit::CreditWindow`).
pub struct CreditPlumbing {
    pub router: crate::bifaci::credit::CreditRouter,
    pub grant: CreditGrantFn,
    pub window: u64,
}

/// What a collect/forward loop has consumed of each response stream and not
/// yet granted back. When a grant is due is each stream's
/// [`crate::bifaci::credit::CreditWindow`]; this keeps one per stream.
#[derive(Debug, Default)]
pub struct ConsumedStreams {
    windows: std::collections::HashMap<Option<String>, crate::bifaci::credit::CreditWindow>,
}

impl ConsumedStreams {
    /// A chunk of `stream_id` was consumed: the grant now due, if one is.
    pub fn consumed(&mut self, stream_id: &Option<String>, window: u64) -> Option<u64> {
        self.windows
            .entry(stream_id.clone())
            .or_insert_with(|| crate::bifaci::credit::CreditWindow::new(window))
            .consumed()
    }

    /// Every grant still pending, to send before blocking (L10).
    pub fn flush(&mut self) -> Vec<(Option<String>, u64)> {
        self.windows
            .iter()
            .filter_map(|(stream_id, window)| window.flush().map(|grant| (stream_id.clone(), grant)))
            .collect()
    }

    /// Per stream, the chunks consumed and not yet granted back (diagnostics).
    pub fn pending(&self) -> Vec<(Option<String>, u64)> {
        self.windows
            .iter()
            .map(|(stream_id, window)| (stream_id.clone(), window.pending()))
            .collect()
    }
}

// =============================================================================
// Terminal output meta
// =============================================================================

/// Metadata collected from the terminal cap's output stream.
///
/// `stream_meta` is set from the STREAM_START frame.
/// `item_metas` collects per-item meta from each CHUNK frame that starts a new
/// sequence item (used by ForEach to propagate per-item provenance).
#[derive(Debug, Clone, Default)]
pub struct TerminalMeta {
    pub stream_meta: Option<StreamMeta>,
    pub item_metas: Vec<StreamMeta>,
}

// =============================================================================
// Incremental writer
// =============================================================================

/// Trait for streaming terminal output to disk as it arrives.
///
/// Implementations decide storage policy (blob vs sequence, provenance
/// sidecars, etc.). The collect loop calls these in order:
/// `on_stream_start` → 0..N `on_chunk_payload` → `on_stream_end`.
#[async_trait]
pub trait IncrementalWriter: Send {
    /// Called on STREAM_START. `is_sequence` mirrors the wire flag;
    /// `media_urn` is the stream's declared media URN; `meta` is the
    /// STREAM_START frame's meta map; `stream_id` is the wire stream id.
    async fn on_stream_start(
        &mut self,
        is_sequence: Option<bool>,
        media_urn: &str,
        meta: Option<StreamMeta>,
        stream_id: Option<String>,
    ) -> Result<(), StreamIoError>;

    /// Called on each CHUNK. `payload` is the raw CBOR payload of the chunk;
    /// `meta` is the CHUNK frame's meta (set on first chunk of each sequence
    /// item; None otherwise).
    async fn on_chunk_payload(
        &mut self,
        payload: &[u8],
        meta: Option<StreamMeta>,
    ) -> Result<(), StreamIoError>;

    /// Called on STREAM_END. Flushes buffered state.
    async fn on_stream_end(&mut self) -> Result<(), StreamIoError>;

    /// Consume the writer and return its persisted result (saved paths, byte counts,
    /// cardinality, per-item/stream meta). Called once, after the terminal, by whoever
    /// owns the writer. A multi-sink segment run creates one writer per persisted sink
    /// via a [`SegmentWriterFactory`] and finalises each here.
    fn finish(self: Box<Self>) -> super::execute_plan::WriterResult;

    /// The request this writer was taking did not end in success: it failed,
    /// was cancelled, or is about to be attempted again. Discard everything
    /// written — nothing of a stream that did not end stands. Called instead
    /// of [`finish`](Self::finish), at most once.
    fn abort(self: Box<Self>);
}

/// Creates a fresh [`IncrementalWriter`] for a persisted terminal sink. The segment
/// executor calls it once per persisted sink, passing the sink's node id and, inside a
/// ForEach body, the boundary's stable step token plus local item index. The engine
/// plugs in a factory bound to the run's artifact directory; the reference/in-memory
/// path supplies none.
pub type SegmentWriterFactory = dyn Fn(&str, Option<super::execute_plan::ForEachBodyCoordinate>) -> Box<dyn IncrementalWriter>
    + Send
    + Sync;

/// Disk spool for an UNBOUNDED INTERMEDIATE at a chain split boundary.
///
/// A mandatory materialisation boundary (same-admission-domain bounded caps,
/// fan-out) turns a chain's sink into collected `node_data` — but an
/// unbounded stream must never be collected into memory (L16). The spool is
/// the third leg: the collector engages it LAZILY when STREAM_START declares
/// unbounded and no persist writer exists, streaming the data to a temp file
/// in the exact `node_data` byte form:
/// - sequence: chunk payloads (raw CBOR fragments) appended verbatim — the
///   file IS the RFC 8742 CBOR sequence;
/// - blob: each chunk's CBOR Bytes/Text value unwrapped, raw bytes appended.
///
/// [`send_file_stream`] then feeds the downstream chain head from the file in
/// bounded windows. The stream has ENDED by the time the file is read, so the
/// downstream cap receives an ordinary bounded stream — which is exactly the
/// semantics a split boundary implies (the consumer needed the complete
/// input before its permit could even be acquired).
pub struct SpoolWriter {
    path: std::path::PathBuf,
    file: Option<tokio::fs::File>,
    is_sequence: bool,
    stream_meta: Option<StreamMeta>,
    total_bytes: usize,
    engaged: bool,
}

impl SpoolWriter {
    pub fn new(path: std::path::PathBuf) -> Self {
        Self {
            path,
            file: None,
            is_sequence: false,
            stream_meta: None,
            total_bytes: 0,
            engaged: false,
        }
    }

    /// Whether the collector routed a stream into this spool.
    pub fn engaged(&self) -> bool {
        self.engaged
    }

    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    pub fn is_sequence(&self) -> bool {
        self.is_sequence
    }

    pub fn stream_meta(&self) -> Option<&StreamMeta> {
        self.stream_meta.as_ref()
    }
}

#[async_trait]
impl IncrementalWriter for SpoolWriter {
    async fn on_stream_start(
        &mut self,
        is_sequence: Option<bool>,
        _media_urn: &str,
        meta: Option<StreamMeta>,
        _stream_id: Option<String>,
    ) -> Result<(), StreamIoError> {
        if self.engaged {
            return Err(StreamIoError::Protocol(
                "intermediate spool received a second STREAM_START — a chain sink is \
                 exactly one stream"
                    .to_string(),
            ));
        }
        self.engaged = true;
        self.is_sequence = is_sequence == Some(true);
        self.stream_meta = meta;
        let file = tokio::fs::File::create(&self.path).await.map_err(|e| {
            StreamIoError::Protocol(format!(
                "failed to create spool file '{}': {e}",
                self.path.display()
            ))
        })?;
        self.file = Some(file);
        Ok(())
    }

    async fn on_chunk_payload(
        &mut self,
        payload: &[u8],
        _meta: Option<StreamMeta>,
    ) -> Result<(), StreamIoError> {
        use tokio::io::AsyncWriteExt;
        let Some(file) = self.file.as_mut() else {
            return Err(StreamIoError::Protocol(
                "intermediate spool received a CHUNK before STREAM_START".to_string(),
            ));
        };
        if self.is_sequence {
            // Raw CBOR fragments append verbatim — concatenation of the
            // producer's self-delimiting values is the RFC 8742 form.
            file.write_all(payload).await.map_err(|e| {
                StreamIoError::Protocol(format!(
                    "failed to append to spool '{}': {e}",
                    self.path.display()
                ))
            })?;
            self.total_bytes += payload.len();
        } else {
            // Blob chunks are complete CBOR Bytes/Text values.
            let value: ciborium::Value = ciborium::de::from_reader(payload)
                .map_err(|e| StreamIoError::CborDecode(format!("spool blob chunk: {e}")))?;
            let raw = unwrap_cbor_value(value, 0)?;
            file.write_all(&raw).await.map_err(|e| {
                StreamIoError::Protocol(format!(
                    "failed to append to spool '{}': {e}",
                    self.path.display()
                ))
            })?;
            self.total_bytes += raw.len();
        }
        Ok(())
    }

    async fn on_stream_end(&mut self) -> Result<(), StreamIoError> {
        use tokio::io::AsyncWriteExt;
        if let Some(file) = self.file.as_mut() {
            file.flush().await.map_err(|e| {
                StreamIoError::Protocol(format!(
                    "failed to flush spool '{}': {e}",
                    self.path.display()
                ))
            })?;
        }
        Ok(())
    }

    fn finish(self: Box<Self>) -> super::execute_plan::WriterResult {
        super::execute_plan::WriterResult {
            is_sequence: self.is_sequence,
            media_urn: String::new(),
            saved_paths: vec![self.path.to_string_lossy().into_owned()],
            total_bytes: self.total_bytes,
            stream_meta: self.stream_meta,
            item_metas: Vec::new(),
            body_coordinate: None,
        }
    }

    fn abort(self: Box<Self>) {
        if self.engaged {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// How many bytes of a spool file are resident at once while feeding it
/// downstream — the streaming window, not a size cap.
const SPOOL_READ_WINDOW: usize = 256 * 1024;

/// Send one input stream from a SPOOL FILE (STREAM_START → CHUNKs →
/// STREAM_END), mirroring [`send_one_stream`]'s framing and credit handling
/// while keeping only a bounded window of the file in memory. The file holds
/// the `node_data` byte form written by [`SpoolWriter`].
#[allow(clippy::too_many_arguments)]
/// The negotiated chunk size a sender cuts by: a zero `max_chunk` is a broken
/// negotiation, refused rather than raised to one.
fn nonzero_max_chunk(max_chunk: usize) -> Result<usize, StreamIoError> {
    if max_chunk == 0 {
        return Err(StreamIoError::Protocol("max_chunk is 0".into()));
    }
    Ok(max_chunk)
}

/// The CHUNK payloads one sequence item is sent as: its CBOR bytes cut at
/// `max_chunk`, by every sender alike (12.4); the receiver reassembles them
/// into the item.
fn item_fragments(item: &[u8], max_chunk: usize) -> Result<std::slice::Chunks<'_, u8>, StreamIoError> {
    Ok(item.chunks(nonzero_max_chunk(max_chunk)?))
}

pub async fn send_file_stream(
    switch: &Arc<RelaySwitch>,
    rid: &MessageId,
    media_urn: &str,
    path: &std::path::Path,
    meta: Option<StreamMeta>,
    is_sequence: bool,
    max_chunk: usize,
    credit: Option<(&crate::bifaci::credit::CreditRouter, u64)>,
) -> Result<(), StreamIoError> {
    use tokio::io::AsyncReadExt;

    let stream_id = uuid::Uuid::new_v4().to_string();
    let credit = credit.map(|(router, initial_credit)| {
        let gate = std::sync::Arc::new(crate::bifaci::credit::CreditGate::new(initial_credit));
        router.register(
            rid.clone(),
            Some(stream_id.clone()),
            std::sync::Arc::clone(&gate),
        );
        gate
    });
    let credit = credit.as_deref();
    async fn acquire(
        credit: Option<&crate::bifaci::credit::CreditGate>,
    ) -> Result<(), StreamIoError> {
        if let Some(gate) = credit {
            gate.acquire(1)
                .await
                .map_err(|e| StreamIoError::Transport(e.to_string()))?;
        }
        Ok(())
    }

    let mut file = tokio::fs::File::open(path).await.map_err(|e| {
        StreamIoError::Protocol(format!("failed to open spool '{}': {e}", path.display()))
    })?;

    let mut ss = Frame::stream_start(
        rid.clone(),
        stream_id.clone(),
        media_urn.to_string(),
        Some(is_sequence),
    );
    ss.meta = meta;
    switch
        .send_to_master(ss, None)
        .await
        .map_err(|e| StreamIoError::Transport(format!("STREAM_START: {}", e)))?;

    let mut chunk_index = 0u64;
    let mut send_chunk = |payload: Vec<u8>| {
        let rid = rid.clone();
        let stream_id = stream_id.clone();
        let idx = chunk_index;
        chunk_index += 1;
        let checksum = Frame::compute_checksum(&payload);
        Frame::chunk(rid, stream_id, idx, payload, idx, checksum)
    };

    if is_sequence {
        // Rolling window: read, drain every complete self-delimiting CBOR
        // value as one item chunk, keep the partial tail, repeat.
        let mut buf: Vec<u8> = Vec::with_capacity(SPOOL_READ_WINDOW);
        let mut read_buf = vec![0u8; SPOOL_READ_WINDOW];
        loop {
            let n = file.read(&mut read_buf).await.map_err(|e| {
                StreamIoError::Protocol(format!("failed to read spool '{}': {e}", path.display()))
            })?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&read_buf[..n]);
            loop {
                if buf.is_empty() {
                    break;
                }
                let mut cursor = std::io::Cursor::new(buf.as_slice());
                let ok = ciborium::de::from_reader::<ciborium::Value, _>(&mut cursor).is_ok();
                if !ok {
                    break; // incomplete value — read more
                }
                let consumed = cursor.position() as usize;
                let item: Vec<u8> = buf.drain(..consumed).collect();
                for fragment in item_fragments(&item, max_chunk)? {
                    acquire(credit).await?;
                    let chunk = send_chunk(fragment.to_vec());
                    switch
                        .send_to_master(chunk, None)
                        .await
                        .map_err(|e| StreamIoError::Transport(format!("CHUNK: {}", e)))?;
                }
            }
        }
        if !buf.is_empty() {
            return Err(StreamIoError::Protocol(format!(
                "{} bytes of an incomplete CBOR item at the end of spool '{}' — \
                 truncated intermediate",
                buf.len(),
                path.display()
            )));
        }
    } else {
        let mut read_buf = vec![0u8; nonzero_max_chunk(max_chunk)?];
        let mut sent_any = false;
        loop {
            let n = file.read(&mut read_buf).await.map_err(|e| {
                StreamIoError::Protocol(format!("failed to read spool '{}': {e}", path.display()))
            })?;
            if n == 0 {
                break;
            }
            sent_any = true;
            let cbor_value = ciborium::Value::Bytes(read_buf[..n].to_vec());
            let mut cbor_payload = Vec::new();
            ciborium::into_writer(&cbor_value, &mut cbor_payload)
                .map_err(|e| StreamIoError::CborEncode(format!("{}", e)))?;
            acquire(credit).await?;
            let chunk = send_chunk(cbor_payload);
            switch
                .send_to_master(chunk, None)
                .await
                .map_err(|e| StreamIoError::Transport(format!("CHUNK: {}", e)))?;
        }
        if !sent_any {
            // Mirror send_one_stream: an empty payload still sends one
            // explicit empty chunk.
            let mut cbor_payload = Vec::new();
            ciborium::into_writer(&ciborium::Value::Bytes(vec![]), &mut cbor_payload)
                .map_err(|e| StreamIoError::CborEncode(format!("{}", e)))?;
            acquire(credit).await?;
            let chunk = send_chunk(cbor_payload);
            switch
                .send_to_master(chunk, None)
                .await
                .map_err(|e| StreamIoError::Transport(format!("CHUNK: {}", e)))?;
        }
    }

    let se = Frame::stream_end(rid.clone(), stream_id, chunk_index);
    switch
        .send_to_master(se, None)
        .await
        .map_err(|e| StreamIoError::Transport(format!("STREAM_END: {}", e)))?;
    Ok(())
}

/// Stream a host-opened live feed to a request as one input stream (13.2
/// §Live feeds), labelled `stream_urn`: each item a sequence item carrying its
/// per-item meta (`seq`, `pts_us`, `capture_ts_us`, `gap`) on its first
/// fragment, the device's stream meta (format actuals, `device`) on
/// STREAM_START.
///
/// `live`: the stream is UNBOUNDED, each item sent as it is captured, and it
/// ends when the feed does. Otherwise the items are spooled to a file as they
/// come, never held in memory (L16), and sent as one bounded sequence once the
/// feed ends. `keep`: every item is also written there, as the CBOR sequence
/// of its bytes, for the run's other readers of the feed. Credit stalls the
/// sender, and with it the feed: the feeder stops draining the ring, and the
/// ring's overrun policy applies at the capture edge.
///
/// A feed that fails (a device error, an overrun under `on_overrun=fail`) is
/// this stream's failure, naming the feed's reference.
#[allow(clippy::too_many_arguments)]
pub async fn send_feed_stream(
    switch: &Arc<RelaySwitch>,
    rid: &MessageId,
    stream_urn: &str,
    mut feed: crate::orchestrator::host_feed::HostFeedReader,
    reference_urn: &str,
    live: bool,
    keep: Option<&std::path::Path>,
    max_chunk: usize,
    credit: Option<(&crate::bifaci::credit::CreditRouter, u64)>,
) -> Result<(), StreamIoError> {
    use tokio::io::AsyncWriteExt;
    let max_chunk = nonzero_max_chunk(max_chunk)?;
    let stream_id = uuid::Uuid::new_v4().to_string();
    let credit = credit.map(|(router, initial_credit)| {
        let gate = std::sync::Arc::new(crate::bifaci::credit::CreditGate::new(initial_credit));
        router.register(rid.clone(), Some(stream_id.clone()), std::sync::Arc::clone(&gate));
        gate
    });
    let credit = credit.as_deref();
    let failed = |what: String| StreamIoError::Protocol(format!("live source '{reference_urn}': {what}"));
    let encode = |value: &ciborium::Value| -> Result<Vec<u8>, StreamIoError> {
        let mut bytes = Vec::new();
        ciborium::into_writer(value, &mut bytes).map_err(|e| StreamIoError::CborEncode(e.to_string()))?;
        Ok(bytes)
    };
    let mut kept = match keep {
        None => None,
        Some(path) => Some(tokio::fs::File::create(path).await.map_err(|e| {
            failed(format!("the spool '{}' kept for its other readers cannot be created: {e}", path.display()))
        })?),
    };
    let stream_meta = feed.feed.stream_meta.clone();
    if !live {
        // The spool below is what reads the feed, and it has started.
        feed.feed.handle.read();
    }

    // Whole: the items wait in a spool of their own until the feed ends.
    let whole = if live {
        None
    } else {
        let path = std::env::temp_dir().join(format!("capdag-feed-whole-{}", uuid::Uuid::new_v4()));
        let file = tokio::fs::File::create(&path)
            .await
            .map_err(|e| failed(format!("the spool '{}' it is read whole from cannot be created: {e}", path.display())))?;
        Some((path, tokio::io::BufWriter::new(file)))
    };
    /// Removes the whole-read spool however the send ends.
    struct Removed(Option<std::path::PathBuf>);
    impl Drop for Removed {
        fn drop(&mut self) {
            if let Some(path) = self.0.take() {
                let _ = std::fs::remove_file(path);
            }
        }
    }
    let _removed = Removed(whole.as_ref().map(|(path, _)| path.clone()));
    let mut whole = whole;

    if live {
        let mut ss = Frame::stream_start_unbounded(rid.clone(), stream_id.clone(), stream_urn.to_string(), Some(true));
        ss.meta = stream_meta.clone();
        switch
            .send_to_master(ss, None)
            .await
            .map_err(|e| StreamIoError::Transport(format!("STREAM_START: {}", e)))?;
    }

    let mut chunk_index = 0u64;
    // One item on the wire: its CBOR bytes cut at `max_chunk`, its meta on
    // the first fragment.
    async fn send_item(
        switch: &Arc<RelaySwitch>,
        rid: &MessageId,
        stream_id: &str,
        item: &[u8],
        meta: Option<StreamMeta>,
        chunk_index: &mut u64,
        max_chunk: usize,
        credit: Option<&crate::bifaci::credit::CreditGate>,
    ) -> Result<(), StreamIoError> {
        let mut meta = meta;
        for (index, fragment) in item_fragments(item, max_chunk)?.into_iter().enumerate() {
            if let Some(gate) = credit {
                if index > 0 {
                    gate.continues();
                }
                gate.acquire(1).await.map_err(|e| StreamIoError::Transport(e.to_string()))?;
            }
            let checksum = Frame::compute_checksum(fragment);
            let mut chunk = Frame::chunk(
                rid.clone(),
                stream_id.to_string(),
                *chunk_index,
                fragment.to_vec(),
                *chunk_index,
                checksum,
            );
            chunk.meta = meta.take();
            switch
                .send_to_master(chunk, None)
                .await
                .map_err(|e| StreamIoError::Transport(format!("CHUNK: {}", e)))?;
            *chunk_index += 1;
        }
        Ok(())
    }

    while let Some(delivered) = feed.recv().await {
        let (value, meta) = delivered.map_err(|e| {
            let (code, class, details) = crate::orchestrator::host_feed::feed_failure(reference_urn, e);
            StreamIoError::LiveInput { code, class, details }
        })?;
        if !matches!(value, ciborium::Value::Bytes(_)) {
            return Err(failed(format!(
                "its feed delivered a non-bytes item ({value:?}) — a feed's items are raw bytes"
            )));
        }
        let item = encode(&value)?;
        if let Some(file) = kept.as_mut() {
            file.write_all(&item)
                .await
                .map_err(|e| failed(format!("the spool kept for its other readers cannot be written: {e}")))?;
        }
        match whole.as_mut() {
            None => send_item(switch, rid, &stream_id, &item, meta, &mut chunk_index, max_chunk, credit).await?,
            Some((path, file)) => {
                let meta = match meta {
                    None => ciborium::Value::Null,
                    Some(meta) => ciborium::Value::Map(
                        meta.into_iter().map(|(key, value)| (ciborium::Value::Text(key), value)).collect(),
                    ),
                };
                let entry = encode(&ciborium::Value::Array(vec![value, meta]))?;
                file.write_all(&entry).await.map_err(|e| {
                    failed(format!("the spool '{}' it is read whole from cannot be written: {e}", path.display()))
                })?;
            }
        }
    }
    // The feed ended: let it go at once, so how it ended is said now.
    drop(feed);
    if let Some(mut file) = kept {
        file.flush()
            .await
            .map_err(|e| failed(format!("the spool kept for its other readers cannot be written: {e}")))?;
    }

    match whole {
        None => {
            switch
                .send_to_master(Frame::stream_end_unbounded(rid.clone(), stream_id), None)
                .await
                .map_err(|e| StreamIoError::Transport(format!("STREAM_END: {}", e)))?;
        }
        Some((path, mut file)) => {
            file.flush().await.map_err(|e| {
                failed(format!("the spool '{}' it is read whole from cannot be written: {e}", path.display()))
            })?;
            drop(file);
            let mut ss = Frame::stream_start(rid.clone(), stream_id.clone(), stream_urn.to_string(), Some(true));
            ss.meta = stream_meta;
            switch
                .send_to_master(ss, None)
                .await
                .map_err(|e| StreamIoError::Transport(format!("STREAM_START: {}", e)))?;
            // Read off the runtime's threads, a bounded window at a time.
            let (entries_tx, mut entries) = mpsc::channel::<Result<(Vec<u8>, Option<StreamMeta>), StreamIoError>>(8);
            let spool = path.clone();
            let reference = reference_urn.to_string();
            let reader = tokio::task::spawn_blocking(move || {
                let failed = |what: String| {
                    StreamIoError::Protocol(format!(
                        "live source '{reference}': the spool '{}' it is read whole from {what}",
                        spool.display()
                    ))
                };
                let read = || -> Result<(), StreamIoError> {
                    let file = std::fs::File::open(&spool).map_err(|e| failed(format!("cannot be read: {e}")))?;
                    let mut reader = std::io::BufReader::new(file);
                    loop {
                        let entry: ciborium::Value = match ciborium::from_reader(&mut reader) {
                            Ok(entry) => entry,
                            Err(ciborium::de::Error::Io(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                                return Ok(())
                            }
                            Err(e) => return Err(failed(format!("cannot be read: {e}"))),
                        };
                        let not_a_pair = || failed("holds an entry that is no [item, meta] pair".to_string());
                        let ciborium::Value::Array(mut parts) = entry else {
                            return Err(not_a_pair());
                        };
                        let (Some(meta), Some(value), true) = (parts.pop(), parts.pop(), parts.is_empty()) else {
                            return Err(not_a_pair());
                        };
                        let meta = match meta {
                            ciborium::Value::Null => None,
                            ciborium::Value::Map(entries) => Some(
                                entries
                                    .into_iter()
                                    .map(|(key, value)| match key {
                                        ciborium::Value::Text(key) => Ok((key, value)),
                                        _ => Err(not_a_pair()),
                                    })
                                    .collect::<Result<StreamMeta, StreamIoError>>()?,
                            ),
                            _ => return Err(not_a_pair()),
                        };
                        let mut item = Vec::new();
                        ciborium::into_writer(&value, &mut item)
                            .map_err(|e| StreamIoError::CborEncode(e.to_string()))?;
                        if entries_tx.blocking_send(Ok((item, meta))).is_err() {
                            return Ok(()); // the sender stopped: nothing is left to give
                        }
                    }
                };
                if let Err(failure) = read() {
                    let _ = entries_tx.blocking_send(Err(failure));
                }
            });
            while let Some(entry) = entries.recv().await {
                let (item, meta) = entry?;
                send_item(switch, rid, &stream_id, &item, meta, &mut chunk_index, max_chunk, credit).await?;
            }
            reader
                .await
                .map_err(|e| failed(format!("the reader of the spool it is read whole from failed: {e}")))?;
            switch
                .send_to_master(Frame::stream_end(rid.clone(), stream_id, chunk_index), None)
                .await
                .map_err(|e| StreamIoError::Transport(format!("STREAM_END: {}", e)))?;
        }
    }
    Ok(())
}

/// One member of a GATHER (N producers concatenating into one sequence
/// arg), in the order the resolver declared its sources.
pub enum GatherMember {
    /// In-memory member: `node_data` form — raw bytes for a scalar (wrapped
    /// as one CBOR Bytes item), an RFC 8742 CBOR sequence for a sequence
    /// (items forwarded as-is).
    Memory { data: Vec<u8>, is_sequence: bool },
    /// A spooled member (an UNBOUNDED intermediate whose feed ended): its
    /// items stream from the file in bounded windows — the member's whole
    /// point is never being memory-resident. A sequence spool contributes
    /// its items; a blob spool contributes ONE item whose CBOR byte-string
    /// streams across chunk payloads (receivers reassemble split items by
    /// contract, 12.4 §Streaming).
    Spooled {
        path: std::path::PathBuf,
        is_sequence: bool,
    },
}

/// The CBOR byte-string HEADER for a payload of `len` bytes (major type 2).
/// Streaming a spooled blob as one item = this header followed by the raw
/// file bytes, split across chunk payloads.
fn cbor_bytes_header(len: u64) -> Vec<u8> {
    match len {
        0..=23 => vec![0x40 | len as u8],
        24..=0xFF => vec![0x58, len as u8],
        0x100..=0xFFFF => {
            let mut v = vec![0x59];
            v.extend_from_slice(&(len as u16).to_be_bytes());
            v
        }
        0x1_0000..=0xFFFF_FFFF => {
            let mut v = vec![0x5A];
            v.extend_from_slice(&(len as u32).to_be_bytes());
            v
        }
        _ => {
            let mut v = vec![0x5B];
            v.extend_from_slice(&len.to_be_bytes());
            v
        }
    }
}

/// Send one GATHERED sequence stream assembled from `members` in order
/// (STREAM_START → members' items → STREAM_END), mirroring
/// [`send_one_stream`]'s framing and credit handling. Spooled members
/// stream from their files in bounded windows — a gather over an ended
/// unbounded intermediate never re-buffers it.
#[allow(clippy::too_many_arguments)]
pub async fn send_gathered_stream(
    switch: &Arc<RelaySwitch>,
    rid: &MessageId,
    media_urn: &str,
    members: Vec<GatherMember>,
    max_chunk: usize,
    credit: Option<(&crate::bifaci::credit::CreditRouter, u64)>,
) -> Result<(), StreamIoError> {
    use tokio::io::AsyncReadExt;

    let stream_id = uuid::Uuid::new_v4().to_string();
    let credit = credit.map(|(router, initial_credit)| {
        let gate = std::sync::Arc::new(crate::bifaci::credit::CreditGate::new(initial_credit));
        router.register(
            rid.clone(),
            Some(stream_id.clone()),
            std::sync::Arc::clone(&gate),
        );
        gate
    });
    let credit = credit.as_deref();
    async fn acquire(
        credit: Option<&crate::bifaci::credit::CreditGate>,
    ) -> Result<(), StreamIoError> {
        if let Some(gate) = credit {
            gate.acquire(1)
                .await
                .map_err(|e| StreamIoError::Transport(e.to_string()))?;
        }
        Ok(())
    }

    let ss = Frame::stream_start(
        rid.clone(),
        stream_id.clone(),
        media_urn.to_string(),
        Some(true),
    );
    switch
        .send_to_master(ss, None)
        .await
        .map_err(|e| StreamIoError::Transport(format!("STREAM_START: {}", e)))?;

    let mut chunk_index = 0u64;
    macro_rules! send_payload {
        ($payload:expr) => {{
            let payload: Vec<u8> = $payload;
            acquire(credit).await?;
            let checksum = Frame::compute_checksum(&payload);
            let chunk = Frame::chunk(
                rid.clone(),
                stream_id.clone(),
                chunk_index,
                payload,
                chunk_index,
                checksum,
            );
            switch
                .send_to_master(chunk, None)
                .await
                .map_err(|e| StreamIoError::Transport(format!("CHUNK: {}", e)))?;
            chunk_index += 1;
        }};
    }

    for member in members {
        match member {
            GatherMember::Memory { data, is_sequence } => {
                if is_sequence {
                    // RFC 8742 sequence: forward each self-delimiting value
                    // as its own item payload.
                    let mut cursor = std::io::Cursor::new(data.as_slice());
                    while (cursor.position() as usize) < data.len() {
                        let start = cursor.position() as usize;
                        let _: ciborium::Value =
                            ciborium::de::from_reader(&mut cursor).map_err(|e| {
                                StreamIoError::CborDecode(format!(
                                    "gather sequence member item: {e}"
                                ))
                            })?;
                        let end = cursor.position() as usize;
                        for fragment in item_fragments(&data[start..end], max_chunk)? {
                            send_payload!(fragment.to_vec());
                        }
                    }
                } else {
                    let mut payload = Vec::new();
                    ciborium::into_writer(&ciborium::Value::Bytes(data), &mut payload)
                        .map_err(|e| StreamIoError::CborEncode(format!("{}", e)))?;
                    for fragment in item_fragments(&payload, max_chunk)? {
                        send_payload!(fragment.to_vec());
                    }
                }
            }
            GatherMember::Spooled { path, is_sequence } => {
                let mut file = tokio::fs::File::open(&path).await.map_err(|e| {
                    StreamIoError::Protocol(format!(
                        "failed to open gather spool '{}': {e}",
                        path.display()
                    ))
                })?;
                if is_sequence {
                    // Rolling window: forward each complete value as an item.
                    let mut buf: Vec<u8> = Vec::with_capacity(SPOOL_READ_WINDOW);
                    let mut read_buf = vec![0u8; SPOOL_READ_WINDOW];
                    loop {
                        let n = file.read(&mut read_buf).await.map_err(|e| {
                            StreamIoError::Protocol(format!(
                                "failed to read gather spool '{}': {e}",
                                path.display()
                            ))
                        })?;
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&read_buf[..n]);
                        loop {
                            if buf.is_empty() {
                                break;
                            }
                            let mut cursor = std::io::Cursor::new(buf.as_slice());
                            if ciborium::de::from_reader::<ciborium::Value, _>(&mut cursor)
                                .is_err()
                            {
                                break; // incomplete — read more
                            }
                            let consumed = cursor.position() as usize;
                            let item: Vec<u8> = buf.drain(..consumed).collect();
                            for fragment in item_fragments(&item, max_chunk)? {
                                send_payload!(fragment.to_vec());
                            }
                        }
                    }
                    if !buf.is_empty() {
                        return Err(StreamIoError::Protocol(format!(
                            "{} bytes of an incomplete CBOR item at the end of gather \
                             spool '{}' — truncated intermediate",
                            buf.len(),
                            path.display()
                        )));
                    }
                } else {
                    // A blob spool is ONE item: its CBOR byte-string header,
                    // then the raw file bytes, split across payloads — the
                    // receiver reassembles the split item (12.4 §Streaming).
                    let len = file
                        .metadata()
                        .await
                        .map_err(|e| {
                            StreamIoError::Protocol(format!(
                                "failed to stat gather spool '{}': {e}",
                                path.display()
                            ))
                        })?
                        .len();
                    send_payload!(cbor_bytes_header(len));
                    let mut sent: u64 = 0;
                    let mut read_buf = vec![0u8; nonzero_max_chunk(max_chunk)?];
                    loop {
                        let n = file.read(&mut read_buf).await.map_err(|e| {
                            StreamIoError::Protocol(format!(
                                "failed to read gather spool '{}': {e}",
                                path.display()
                            ))
                        })?;
                        if n == 0 {
                            break;
                        }
                        sent += n as u64;
                        send_payload!(read_buf[..n].to_vec());
                    }
                    if sent != len {
                        return Err(StreamIoError::Protocol(format!(
                            "gather spool '{}' changed size mid-send ({} bytes sent, \
                             header promised {}) — the item on the wire is corrupt",
                            path.display(),
                            sent,
                            len
                        )));
                    }
                }
            }
        }
    }

    let se = Frame::stream_end(rid.clone(), stream_id, chunk_index);
    switch
        .send_to_master(se, None)
        .await
        .map_err(|e| StreamIoError::Transport(format!("STREAM_END: {}", e)))?;
    Ok(())
}

/// Observes the correlation between a cap invocation's request id and its
/// strand-step identity, at the one point both are known (invocation setup).
/// The engine implements this to feed the run's live protocol/flow snapshots
/// (L8); the reference CLI path passes `None` (no observation).
pub trait FlowObserver: Send + Sync {
    /// Record that request `rid` belongs to strand step `token_id`.
    fn record(&self, rid: &crate::bifaci::frame::MessageId, token_id: &str);

    /// Record that request `rid` is FEED-BEARING: its input carries a live
    /// reference of a cartridge's own family, which the receiving cartridge
    /// resolved into a tap of its own. The stop-input control (15.2 §Runs
    /// Stop) sends a CloseStream frame to exactly these requests — the
    /// runtime closes the taps and the machine drains — without touching any
    /// other in-flight request. Default no-op for observers that don't wire
    /// stop.
    fn record_feed_bearing(&self, _rid: &crate::bifaci::frame::MessageId) {}

    /// Record that request `rid` is HOST-FED: the host streams it the items
    /// of a device feed the host opened. The stop-input control closes the
    /// host's tap, which ends the stream, and awaits this request's terminal
    /// as the evidence that the input ended; it sends the request nothing.
    /// Default no-op for observers that don't wire stop.
    fn record_host_fed(&self, _rid: &crate::bifaci::frame::MessageId) {}
}

/// Send a single input stream (STREAM_START → CHUNKs → STREAM_END) to a cartridge.
///
/// Handles both scalar and sequence mode:
/// - Scalar (`is_sequence=false`): wraps each chunk in `CBOR::Bytes`
/// - Sequence (`is_sequence=true`): sends raw CBOR item bytes directly
///   (matching `emit_list_item` semantics on the cartridge side)
pub async fn send_one_stream(
    switch: &Arc<RelaySwitch>,
    rid: &MessageId,
    media_urn: &str,
    data: &[u8],
    meta: Option<StreamMeta>,
    is_sequence: bool,
    max_chunk: usize,
    credit: Option<(&crate::bifaci::credit::CreditRouter, u64)>,
) -> Result<(), StreamIoError> {
    let max_chunk = nonzero_max_chunk(max_chunk)?;
    let stream_id = uuid::Uuid::new_v4().to_string();

    // Flow-control window for this stream (L9): the receiving cartridge's
    // consumption grants arrive as CREDIT frames which the caller's collect
    // loop routes into `router`; registration under (rid, stream_id) is what
    // lets those grants find this gate. The caller releases the request's
    // gates on terminal via `router.close_request` (L13).
    let credit = credit.map(|(router, initial_credit)| {
        let gate = std::sync::Arc::new(crate::bifaci::credit::CreditGate::new(initial_credit));
        router.register(
            rid.clone(),
            Some(stream_id.clone()),
            std::sync::Arc::clone(&gate),
        );
        gate
    });
    let credit = credit.as_deref();

    // Acquire one flow-control credit (L9). Waits when the receiver's window
    // is exhausted; fails when the request terminates (L13) so a blocked
    // sender stops instead of hanging.
    async fn acquire(
        credit: Option<&crate::bifaci::credit::CreditGate>,
    ) -> Result<(), StreamIoError> {
        if let Some(gate) = credit {
            gate.acquire(1)
                .await
                .map_err(|e| StreamIoError::Transport(e.to_string()))?;
        }
        Ok(())
    }

    let mut ss = Frame::stream_start(
        rid.clone(),
        stream_id.clone(),
        media_urn.to_string(),
        Some(is_sequence),
    );
    ss.meta = meta;
    switch
        .send_to_master(ss, None)
        .await
        .map_err(|e| StreamIoError::Transport(format!("STREAM_START: {}", e)))?;

    let mut chunk_index = 0u64;

    if is_sequence {
        // Sequence mode: data is an RFC 8742 CBOR sequence.
        // Each self-delimiting CBOR value is sent as a separate chunk
        // payload. The chunk payload IS the raw CBOR bytes of the item
        // (not re-wrapped).
        if !data.is_empty() {
            let mut cursor = std::io::Cursor::new(data);
            while (cursor.position() as usize) < data.len() {
                let start_pos = cursor.position() as usize;
                let _value: ciborium::Value = ciborium::from_reader(&mut cursor).map_err(|e| {
                    StreamIoError::CborDecode(format!("sequence item {}: {}", chunk_index, e))
                })?;
                let end_pos = cursor.position() as usize;
                let item_cbor = &data[start_pos..end_pos];

                for fragment in item_fragments(item_cbor, max_chunk)? {
                    acquire(credit).await?;
                    let checksum = Frame::compute_checksum(fragment);
                    let chunk = Frame::chunk(
                        rid.clone(),
                        stream_id.clone(),
                        chunk_index,
                        fragment.to_vec(),
                        chunk_index,
                        checksum,
                    );
                    switch
                        .send_to_master(chunk, None)
                        .await
                        .map_err(|e| StreamIoError::Transport(format!("CHUNK: {}", e)))?;
                    chunk_index += 1;
                }
            }
        }
    } else {
        // Scalar mode: data is raw bytes, wrapped as CBOR::Bytes per chunk.
        if data.is_empty() {
            let cbor_value = ciborium::Value::Bytes(vec![]);
            let mut cbor_payload = Vec::new();
            ciborium::into_writer(&cbor_value, &mut cbor_payload)
                .map_err(|e| StreamIoError::CborEncode(format!("{}", e)))?;
            acquire(credit).await?;
            let checksum = Frame::compute_checksum(&cbor_payload);
            let chunk = Frame::chunk(rid.clone(), stream_id.clone(), 0, cbor_payload, 0, checksum);
            switch
                .send_to_master(chunk, None)
                .await
                .map_err(|e| StreamIoError::Transport(format!("CHUNK: {}", e)))?;
            chunk_index = 1;
        } else {
            let mut offset = 0;
            while offset < data.len() {
                let end = (offset + max_chunk).min(data.len());
                let chunk_data = &data[offset..end];
                let cbor_value = ciborium::Value::Bytes(chunk_data.to_vec());
                let mut cbor_payload = Vec::new();
                ciborium::into_writer(&cbor_value, &mut cbor_payload)
                    .map_err(|e| StreamIoError::CborEncode(format!("{}", e)))?;
                acquire(credit).await?;
                let checksum = Frame::compute_checksum(&cbor_payload);
                let chunk = Frame::chunk(
                    rid.clone(),
                    stream_id.clone(),
                    chunk_index,
                    cbor_payload,
                    chunk_index,
                    checksum,
                );
                switch
                    .send_to_master(chunk, None)
                    .await
                    .map_err(|e| StreamIoError::Transport(format!("CHUNK: {}", e)))?;
                offset = end;
                chunk_index += 1;
            }
        }
    }

    let se = Frame::stream_end(rid.clone(), stream_id, chunk_index);
    switch
        .send_to_master(se, None)
        .await
        .map_err(|e| StreamIoError::Transport(format!("STREAM_END: {}", e)))?;

    Ok(())
}

/// Decode terminal output bytes based on is_sequence flag.
///
/// Returns `Vec<Vec<u8>>` — a list of unwrapped items:
/// - `is_sequence=true` (emit_list_item): each CBOR value in the
///   sequence is unwrapped (Bytes→raw, Text→UTF-8) into a separate item;
///   a sequence nothing was written to is no items.
/// - `is_sequence=false/None` (write/emit_cbor): CBOR Bytes/Text
///   wrappers are unwrapped and concatenated into a single item.
pub fn decode_terminal_output(
    response_chunks: &[u8],
    is_sequence: Option<bool>,
) -> Result<Vec<Vec<u8>>, StreamIoError> {
    if response_chunks.is_empty() {
        // A sequence with nothing in it has no items; a single value with no
        // bytes is one empty value.
        return Ok(if is_sequence == Some(true) {
            Vec::new()
        } else {
            vec![vec![]]
        });
    }

    if is_sequence == Some(true) {
        let mut items: Vec<Vec<u8>> = Vec::new();
        let mut cursor = std::io::Cursor::new(response_chunks);
        while (cursor.position() as usize) < response_chunks.len() {
            let value: ciborium::Value = ciborium::from_reader(&mut cursor).map_err(|e| {
                StreamIoError::CborDecode(format!("sequence item {}: {}", items.len(), e))
            })?;
            let raw = unwrap_cbor_value(value, items.len())?;
            items.push(raw);
        }
        Ok(items)
    } else {
        let mut output_bytes = Vec::new();
        let mut cursor = std::io::Cursor::new(response_chunks);
        while (cursor.position() as usize) < response_chunks.len() {
            let value: ciborium::Value = ciborium::from_reader(&mut cursor)
                .map_err(|e| StreamIoError::CborDecode(format!("terminal response: {}", e)))?;
            let raw = unwrap_cbor_value(value, 0)?;
            output_bytes.extend(raw);
        }
        Ok(vec![output_bytes])
    }
}

/// Unwrap a CBOR transport value to raw bytes.
///
/// Bytes → inner bytes, Text → UTF-8 bytes. Anything else is a
/// protocol error.
pub fn unwrap_cbor_value(
    value: ciborium::Value,
    item_index: usize,
) -> Result<Vec<u8>, StreamIoError> {
    match value {
        ciborium::Value::Bytes(b) => Ok(b),
        ciborium::Value::Text(t) => Ok(t.into_bytes()),
        _ => Err(StreamIoError::UnexpectedCborType {
            index: item_index,
            description: format!("{:?}", value),
        }),
    }
}

// =============================================================================
// Incremental terminal consumption (unbounded streams, L16)
// =============================================================================

/// One item yielded incrementally from a cap's terminal output stream.
#[derive(Debug)]
pub struct TerminalItem {
    /// Raw chunk payload (CBOR transport bytes as sent by the producer).
    pub payload: Vec<u8>,
    /// Per-item metadata from the chunk frame (first chunk of an item).
    pub meta: Option<StreamMeta>,
    /// The stream this item belongs to.
    pub stream_id: Option<String>,
}

/// Incremental consumer for a cap's terminal output: yields items AS THEY
/// ARRIVE (before STREAM_END or END exist — required for unbounded streams,
/// L16), then `finish()` returns the terminal metadata after END.
///
/// This is the incremental counterpart of `collect_terminal_output`, sharing
/// its frame semantics: LOG frames drive the progress/log callbacks, CREDIT
/// frames route to the send gates, chunk consumption emits batched grants,
/// END delivers the terminal progress event (L5), ERR fails.
pub struct TerminalOutput {
    rx: mpsc::UnboundedReceiver<Frame>,
    cap_urn: String,
    step_token_id: StepToken,
    progress_fn: Option<CapProgressFn>,
    log_fn: Option<PipelineLogFn>,
    credit: Option<CreditPlumbing>,
    consumed: ConsumedStreams,
    is_sequence: Option<bool>,
    terminal_meta: TerminalMeta,
    /// Set once END was seen; `next_item` returns None afterwards.
    ended: bool,
    unbounded: bool,
    /// Audits every STREAM_START emission against the cap's declared
    /// effect contract before its items are yielded.
    effect_audit: ResponseAudit,
    /// The response's frames in order, by the proved model (12.4).
    flow: crate::bifaci::request_state::ReceivedFlow,
    /// The label of what the cap was fed on its main input.
    runtime_input: crate::MediaUrn,
    /// What the main output's value is, once its stream has started.
    label: Option<crate::MediaUrn>,
}

impl TerminalOutput {
    /// Fails when the cap URN (or its declared `in=`) does not parse — the
    /// effect audit is built here and every terminal emission is audited
    /// against it, so an unauditable cap must fail at construction, not be
    /// consumed unaudited. `runtime_input` is the label of what the cap was
    /// fed on its main input.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        rx: mpsc::UnboundedReceiver<Frame>,
        cap_urn: &str,
        contract: ResponseContract,
        step_token_id: &StepToken,
        progress_fn: Option<CapProgressFn>,
        log_fn: Option<PipelineLogFn>,
        credit: Option<CreditPlumbing>,
        runtime_input: crate::MediaUrn,
    ) -> Result<Self, StreamIoError> {
        let effect_audit = ResponseAudit::new(cap_urn, contract)?;
        Ok(Self {
            runtime_input,
            label: None,
            rx,
            cap_urn: cap_urn.to_string(),
            step_token_id: step_token_id.clone(),
            progress_fn,
            log_fn,
            credit,
            consumed: ConsumedStreams::default(),
            is_sequence: None,
            terminal_meta: TerminalMeta::default(),
            ended: false,
            unbounded: false,
            effect_audit,
            flow: crate::bifaci::request_state::ReceivedFlow::new(),
        })
    }

    /// Whether the response stream declared itself unbounded (known after the
    /// first STREAM_START has been observed).
    pub fn is_unbounded(&self) -> bool {
        self.unbounded
    }

    /// Whether the producer used sequence mode (known after STREAM_START).
    pub fn is_sequence(&self) -> Option<bool> {
        self.is_sequence
    }

    /// What the main output's value is ([`ResponseAudit::value_label`]),
    /// known once its STREAM_START has been seen.
    pub fn label(&self) -> Option<&crate::MediaUrn> {
        self.label.as_ref()
    }

    /// Yield the next data item, or None once the request's END arrived.
    /// LOG/CREDIT/STREAM_* frames are handled internally; ERR and
    /// unsuccessful END fail.
    pub async fn next_item(&mut self) -> Option<Result<TerminalItem, StreamIoError>> {
        if self.ended {
            return None;
        }
        loop {
            let next = match self.rx.try_recv() {
                Ok(f) => Some(f),
                Err(mpsc::error::TryRecvError::Disconnected) => None,
                Err(mpsc::error::TryRecvError::Empty) => {
                    // About to block: flush pending sub-batch grants (L10
                    // deadlock-freedom rule) so a producer with a smaller
                    // send window than our batch threshold can proceed.
                    if let Some(plumbing) = &self.credit {
                        for (stream_id, grant) in self.consumed.flush() {
                            (plumbing.grant)(stream_id, grant);
                        }
                    }
                    self.rx.recv().await
                }
            };
            let frame = match next {
                Some(f) => f,
                None => {
                    self.ended = true;
                    // Engine-detected protocol violation — no source declared
                    // an identity, so this is ours: Internal, no code.
                    return Some(Err(StreamIoError::Terminal {
                        cap_urn: self.cap_urn.clone(),
                        code: None,
                        class: crate::failure::AttributionClass::Internal,
                        details: "response channel closed without END".to_string(),
                        arg_urn: None,
                        hint: None,
                    }));
                }
            };
            if let Err(violation) = self.flow.receive(&frame) {
                self.ended = true;
                return Some(Err(StreamIoError::Protocol(format!(
                    "response of cap '{}': {}",
                    self.cap_urn, violation
                ))));
            }
            match frame.frame_type {
                FrameType::StreamStart => {
                    // Effect audit at receipt: the emission must satisfy the
                    // cap's declared effect contract before any of its items
                    // are yielded.
                    let index = match self.effect_audit.audit_stream_start(&frame) {
                        Ok(index) => index,
                        Err(e) => {
                            self.ended = true;
                            return Some(Err(e));
                        }
                    };
                    // The terminal output is the cap's main output; the
                    // stream of another output is consumed and not yielded.
                    if !self.effect_audit.contract().outputs()[index].main {
                        continue;
                    }
                    match self.effect_audit.value_label(index, &frame, &self.runtime_input) {
                        Ok(label) => self.label = Some(label),
                        Err(e) => {
                            self.ended = true;
                            return Some(Err(e));
                        }
                    }
                    if let Some(seq) = frame.is_sequence {
                        self.is_sequence = Some(seq);
                    }
                    if frame.is_unbounded() {
                        self.unbounded = true;
                    }
                    self.terminal_meta.stream_meta = frame.meta.clone();
                }
                FrameType::Chunk => {
                    if let Some(plumbing) = &self.credit {
                        if let Some(grant) = self.consumed.consumed(&frame.stream_id, plumbing.window)
                        {
                            (plumbing.grant)(frame.stream_id.clone(), grant);
                        }
                    }
                    if !self.effect_audit.is_main_stream(frame.stream_id.as_deref()) {
                        continue;
                    }
                    if let Some(payload) = frame.payload {
                        return Some(Ok(TerminalItem {
                            payload,
                            meta: frame.meta,
                            stream_id: frame.stream_id,
                        }));
                    }
                }
                FrameType::Credit => {
                    if let Some(plumbing) = &self.credit {
                        plumbing.router.grant(&frame);
                    }
                }
                FrameType::Log => match frame.log_record() {
                    Err(error) => {
                        return Some(Err(StreamIoError::Protocol(format!(
                            "cap '{}' sent {error}",
                            self.cap_urn
                        ))))
                    }
                    Ok(LogRecord::Progress { progress, message }) => {
                        if let Some(pfn) = &self.progress_fn {
                            pfn(progress, &self.cap_urn, message);
                        }
                    }
                    Ok(LogRecord::Diagnostic {
                        level,
                        message,
                        class,
                        arg_urn,
                    }) => {
                        if let Some(lfn) = &self.log_fn {
                            let mut record = PipelineLogRecord::attributed(
                                &self.step_token_id,
                                &self.cap_urn,
                                level,
                                class,
                                message,
                            );
                            record.meta = frame.meta.clone();
                            record.arg_urn = arg_urn.map(str::to_string);
                            lfn(record);
                        }
                    }
                },
                FrameType::StreamEnd => {
                    // Structural; chunk_count (when present) is the bounded
                    // producer's own count. Unbounded streams omit it (L16).
                }
                FrameType::End => {
                    self.ended = true;
                    if frame.exit_code() != Some(0) {
                        // Non-success END with no ERR frame — the source never
                        // declared an identity: Internal, no code.
                        return Some(Err(StreamIoError::Terminal {
                            cap_urn: self.cap_urn.clone(),
                            code: None,
                            class: crate::failure::AttributionClass::Internal,
                            details: format!(
                                "END without success: exit_code={:?}",
                                frame.exit_code()
                            ),
                            arg_urn: None,
                            hint: None,
                        }));
                    }
                    // A request that succeeded owes a stream for every
                    // required single value; a required sequence without one
                    // is empty. When that is the main output, what it holds
                    // is an empty sequence, labelled as its stream would
                    // have been.
                    let empty = match self.effect_audit.audit_end() {
                        Ok(empty) => empty,
                        Err(e) => return Some(Err(e)),
                    };
                    if let Some(&main) = empty
                        .iter()
                        .find(|&&index| self.effect_audit.contract().outputs()[index].main)
                    {
                        match self.effect_audit.empty_sequence_label(main, &self.runtime_input) {
                            Ok(label) => {
                                self.is_sequence = Some(true);
                                self.label = Some(label);
                            }
                            Err(e) => return Some(Err(e)),
                        }
                    }
                    // Terminal metadata IS the final progress event (L5).
                    let final_progress = frame.final_progress().unwrap_or(1.0) as f32;
                    let final_message = frame.final_message().unwrap_or("");
                    if let Some(pfn) = &self.progress_fn {
                        pfn(final_progress, &self.cap_urn, final_message);
                    }
                    return None;
                }
                FrameType::Err => {
                    self.ended = true;
                    let class = match frame.attribution_class() {
                        Ok(class) => class,
                        Err(message) => return Some(Err(StreamIoError::Protocol(message))),
                    };
                    // The ERR frame carries the failure identity DECLARED at
                    // its emit source — read it structurally, never re-derive.
                    let code = match frame.error_code() {
                        Some(code) => code.to_string(),
                        None => {
                            return Some(Err(StreamIoError::Protocol(
                                "ERR frame missing required text code".to_string(),
                            )))
                        }
                    };
                    let details = match frame.error_message() {
                        Some(message) => message.to_string(),
                        None => {
                            return Some(Err(StreamIoError::Protocol(
                                "ERR frame missing required text message".to_string(),
                            )))
                        }
                    };
                    return Some(Err(StreamIoError::Terminal {
                        cap_urn: self.cap_urn.clone(),
                        code: Some(code),
                        class,
                        details,
                        arg_urn: match frame.attribution_arg_urn() {
                            Ok(arg_urn) => arg_urn.map(str::to_string),
                            Err(error) => return Some(Err(StreamIoError::Protocol(error))),
                        },
                        hint: match frame.error_hint() {
                            Ok(hint) => hint.map(str::to_string),
                            Err(error) => return Some(Err(StreamIoError::Protocol(error))),
                        },
                    }));
                }
                _ => {}
            }
        }
    }

    /// Drain any remaining items (delivering callbacks) and return the
    /// stream-level terminal metadata. Call after `next_item` returned None,
    /// or directly to consume-and-discard the remainder of a bounded stream.
    pub async fn finish(mut self) -> Result<(TerminalMeta, Option<bool>), StreamIoError> {
        while let Some(item) = self.next_item().await {
            item?;
        }
        Ok((self.terminal_meta, self.is_sequence))
    }
}

// =============================================================================
// Terminal collect
// =============================================================================

/// Where one output of a response goes as it arrives.
pub struct OutputSink<'a> {
    /// Which declared output this takes: its index among the outputs of the
    /// contract the response is held to.
    pub output: usize,
    /// Streams the output to its destination instead of buffering it.
    pub writer: Option<&'a mut dyn IncrementalWriter>,
    /// A disk spool, engaged only when the stream declares itself UNBOUNDED
    /// and no writer was given. Without either, an unbounded stream is
    /// refused: it is never buffered (L16).
    pub spool: Option<&'a mut dyn IncrementalWriter>,
}

/// What was collected of one output.
#[derive(Debug, Default)]
pub struct CollectedOutput {
    /// The chunk payloads in order (CBOR transport bytes). Empty when a
    /// writer or the spool took the stream.
    pub bytes: Vec<u8>,
    /// The cardinality the stream stated, when it stated one.
    pub is_sequence: Option<bool>,
    pub meta: TerminalMeta,
    /// The cap opened a stream for this output. False only for an optional
    /// output that did not fire: it is absent, which is not empty.
    pub fired: bool,
    /// What the value is ([`ResponseAudit::value_label`]); `None` for an
    /// output that did not fire.
    pub label: Option<crate::MediaUrn>,
}

/// The label of what a step is fed on its main input: known when the step is
/// sent a held value, still to come when the hop before it is live and has
/// not yet seen its producer's stream start.
pub enum InputLabel {
    Known(crate::MediaUrn),
    Coming(tokio::sync::oneshot::Receiver<crate::MediaUrn>),
}

impl InputLabel {
    /// The label, waiting for it when it is still to come. Fails when the hop
    /// that was to say it ended without a stream for the step's main input.
    pub async fn resolve(&mut self) -> Result<crate::MediaUrn, StreamIoError> {
        let label = match self {
            InputLabel::Known(label) => return Ok(label.clone()),
            InputLabel::Coming(coming) => coming.await.map_err(|_| {
                StreamIoError::Protocol(
                    "the step's main input ended without a stream, so what it was fed has no label"
                        .to_string(),
                )
            })?,
        };
        *self = InputLabel::Known(label.clone());
        Ok(label)
    }
}

/// Collect the response of a cap, output by output, decoding frames as they
/// arrive.
///
/// Walks the response (one STREAM_START → CHUNK… → STREAM_END per output the
/// cap writes, then END), auditing every stream against the output it is
/// (13.2 §Outputs). An output with a sink in `sinks` is collected there —
/// buffered, or streamed through the sink's writer or spool; a stream of a
/// declared output nothing takes is audited, consumed (its producer is
/// credited for it) and dropped.
///
/// Returns one [`CollectedOutput`] per sink, in the order of `sinks`, each
/// with the label of what it holds: `runtime_input` is the label of what the
/// cap was fed on its main input, which an output whose type follows its input
/// takes its label from ([`ResponseAudit::value_label`]).
///
/// # Error semantics
/// - `END` with non-zero or absent `exit_code` → `StreamIoError::Terminal`.
/// - `ERR` frame → `StreamIoError::Terminal`.
/// - Response channel closed without `END` → `StreamIoError::Terminal`.
/// - A stream that breaks what the cap declares → the contract error it is.
/// - Writer failures bubble up as their `StreamIoError::Writer`.
///
/// Silence is not an error: it is surfaced once, as a warning, and the
/// collector keeps waiting (long caps are legitimate; a cancel is the user's).
#[allow(clippy::too_many_arguments)]
pub async fn collect_response(
    mut rx: mpsc::UnboundedReceiver<Frame>,
    progress_fn: Option<&CapProgressFn>,
    cap_urn: &str,
    contract: &ResponseContract,
    step_token_id: &StepToken,
    log_fn: Option<&PipelineLogFn>,
    note_fn: Option<&RunNoteFn>,
    body_index: Option<usize>,
    stall_tracker: Option<&Arc<PipelineProgressTracker>>,
    sinks: &mut [OutputSink<'_>],
    activity: &ActivityBound,
    credit: Option<&CreditPlumbing>,
    runtime_input: &mut InputLabel,
) -> Result<Vec<CollectedOutput>, StreamIoError> {
    // Every stream is audited against the output it is at receipt — before a
    // byte of it is collected or persisted.
    let mut effect_audit = ResponseAudit::new(cap_urn, contract.clone())?;
    // Which sink takes each declared output.
    let mut sink_of: Vec<Option<usize>> = vec![None; contract.outputs().len()];
    for (index, sink) in sinks.iter().enumerate() {
        let slot = sink_of.get_mut(sink.output).ok_or_else(|| {
            StreamIoError::Protocol(format!(
                "collect: a sink takes output #{} of cap '{}', which declares {}",
                sink.output,
                cap_urn,
                contract.outputs().len()
            ))
        })?;
        if slot.replace(index).is_some() {
            return Err(StreamIoError::Protocol(format!(
                "collect: two sinks take output #{} of cap '{}'",
                sink.output, cap_urn
            )));
        }
    }
    let main_sink: Option<usize> = contract
        .outputs()
        .iter()
        .position(|o| o.main)
        .and_then(|main| sink_of[main]);
    let mut collected: Vec<CollectedOutput> =
        sinks.iter().map(|_| CollectedOutput::default()).collect();
    // Consumed-chunk accounting for batched grants (L10): the producer's
    // output window is replenished as we consume, so it can stream past the
    // initial window without stalling.
    let mut consumed = ConsumedStreams::default();
    let mut timer = ActivityTimer::new(activity);
    // Whether we've already emitted the per-cap activity-silence warning
    // for the current quiet window. We do NOT abort on activity timeout:
    // long-running terminal caps (vision/LLM inference, large transcription)
    // legitimately sit silent for far longer than the threshold, and
    // aborting them produced false negatives on every honest workload.
    // The user cancels via the explicit cancel-task path; the timer's
    // job is now to surface the silence as a one-shot warning so the
    // operator knows the cap is alive-but-quiet, without log-spam every
    // 500 ms. The flag resets to false the next time any frame arrives.
    let mut activity_warning_logged = false;
    // The response's frames in order, by the proved model (12.4).
    let mut flow = crate::bifaci::request_state::ReceivedFlow::new();

    loop {
        let frame = tokio::time::timeout(Duration::from_millis(500), rx.recv()).await;

        match frame {
            Ok(Some(frame)) => {
                // Any frame from this cap means the pipeline is alive.
                if let Some(tracker) = stall_tracker {
                    tracker.touch();
                }
                // Re-arm the warn-once gate for any subsequent silence.
                activity_warning_logged = false;
                flow.receive(&frame).map_err(|violation| {
                    StreamIoError::Protocol(format!("response of cap '{}': {}", cap_urn, violation))
                })?;
                match frame.frame_type {
                    FrameType::Chunk => {
                        timer.touch();
                        // A chunk goes to the sink of the output its stream
                        // is. A chunk of an output nothing takes is consumed —
                        // its producer is credited for it below — and dropped.
                        let sink = effect_audit
                            .output_index_of(frame.stream_id.as_deref())
                            .and_then(|output| sink_of[output]);
                        if let (Some(index), Some(payload)) = (sink, frame.payload.as_ref()) {
                            if let Some(w) = sinks[index].writer.as_mut() {
                                w.on_chunk_payload(payload, frame.meta.clone()).await?;
                            } else {
                                collected[index].bytes.extend_from_slice(payload);
                                // Collect per-item meta for ForEach propagation.
                                // Each non-None chunk meta marks the first chunk
                                // of a new item.
                                if let Some(meta) = frame.meta.clone() {
                                    collected[index].meta.item_metas.push(meta);
                                }
                            }
                        }
                        // Replenish the producer's window (L10), batched.
                        if let Some(plumbing) = credit {
                            if let Some(grant) = consumed.consumed(&frame.stream_id, plumbing.window)
                            {
                                (plumbing.grant)(frame.stream_id.clone(), grant);
                            }
                        }
                    }
                    FrameType::Credit => {
                        // The cartridge crediting OUR input streams — route the
                        // grant to the engine-side send gates (L14). Unmatched
                        // grants are well-defined no-ops (grants only unblock).
                        if let Some(plumbing) = credit {
                            plumbing.router.grant(&frame);
                        }
                    }
                    FrameType::End => {
                        // exit_code in END meta: 0 = success, absent or non-zero
                        // = failure. Absence means the cartridge died (OOM,
                        // crash) and the relay synthesized a bare END — treat
                        // as failure.
                        let exit_code = frame.exit_code();
                        if exit_code != Some(0) {
                            let detail = match exit_code {
                                Some(code) => format!("exit_code={}", code),
                                None => "exit_code absent (cartridge likely crashed)".to_string(),
                            };
                            let details = format!("END without success: {}", detail);
                            // Non-success END with no ERR frame — no source
                            // declared an identity: Internal, no code.
                            return Err(StreamIoError::Terminal {
                                cap_urn: cap_urn.to_string(),
                                code: None,
                                class: crate::failure::AttributionClass::Internal,
                                details,
                                arg_urn: None,
                                hint: None,
                            });
                        }

                        // A request that succeeded owes a stream for every
                        // required single value; a required sequence without
                        // one is an empty sequence, which the step gives on
                        // that output.
                        for output in effect_audit.audit_end()? {
                            let Some(index) = sink_of[output] else { continue };
                            let label = effect_audit
                                .empty_sequence_label(output, &runtime_input.resolve().await?)?;
                            let slot = &mut collected[index];
                            slot.fired = true;
                            slot.is_sequence = Some(true);
                            if let Some(w) = sinks[index].writer.as_mut() {
                                w.on_stream_start(Some(true), &label.to_string(), None, None).await?;
                            }
                            slot.label = Some(label);
                        }

                        // A payload on END itself is the main output's.
                        if let (Some(index), Some(payload)) = (main_sink, &frame.payload) {
                            if let Some(w) = sinks[index].writer.as_mut() {
                                if !payload.is_empty() {
                                    w.on_chunk_payload(payload, frame.meta.clone()).await?;
                                }
                            } else {
                                collected[index].bytes.extend_from_slice(payload);
                            }
                        }
                        for sink in sinks.iter_mut() {
                            if let Some(w) = sink.writer.as_mut() {
                                w.on_stream_end().await?;
                            }
                        }

                        // Terminal metadata IS the final progress event (L5):
                        // END carries the authoritative final progress (1.0 by
                        // default on success, or the handler's declared value).
                        // Delivering it here — from the terminal frame itself —
                        // is what makes the final progress un-raceable.
                        let final_progress = frame.final_progress().unwrap_or(1.0) as f32;
                        let final_message = frame.final_message().unwrap_or("");
                        if let Some(pfn) = &progress_fn {
                            pfn(final_progress, cap_urn, final_message);
                        }

                        // Drain frames already queued locally before returning
                        // (L4/L5): LOG frames that arrived before END but sit
                        // behind it in this receiver are delivered, not lost.
                        // Anything else post-END is a counted drop, never
                        // silent. try_recv only — never wait after terminal.
                        while let Ok(late) = rx.try_recv() {
                            match late.frame_type {
                                FrameType::Log => match late.log_record() {
                                    Err(error) => {
                                        return Err(StreamIoError::Protocol(format!(
                                            "cap '{cap_urn}' sent {error}"
                                        )))
                                    }
                                    // Progress after the terminal is moot: the
                                    // terminal already said where the step ended.
                                    Ok(LogRecord::Progress { .. }) => {}
                                    Ok(LogRecord::Diagnostic {
                                        level,
                                        message,
                                        class,
                                        arg_urn,
                                    }) => emit_pipeline_log(
                                        log_fn,
                                        step_token_id,
                                        cap_urn,
                                        level,
                                        class,
                                        message,
                                        late.meta.clone(),
                                        body_index,
                                        arg_urn.map(str::to_string),
                                    ),
                                },
                                other => {
                                    // Benign post-terminal straggler: the
                                    // request already delivered its terminal;
                                    // a data/control frame queued behind END
                                    // is moot by protocol — expected teardown
                                    // race, nothing lost.
                                    tracing::debug!(
                                        cap_urn = %cap_urn,
                                        ftype = ?other,
                                        rid = ?late.id,
                                        "[cap] ignoring benign post-terminal straggler queued behind END"
                                    );
                                }
                            }
                        }

                        return Ok(collected);
                    }
                    FrameType::Err => {
                        let class = frame.attribution_class().map_err(StreamIoError::Protocol)?;
                        let code = frame.error_code().ok_or_else(|| {
                            StreamIoError::Protocol(
                                "ERR frame missing required text code".to_string(),
                            )
                        })?;
                        let msg = frame
                            .error_message()
                            .ok_or_else(|| {
                                StreamIoError::Protocol(
                                    "ERR frame missing required text message".to_string(),
                                )
                            })?
                            .to_string();
                        let arg_urn = frame
                            .attribution_arg_urn()
                            .map_err(StreamIoError::Protocol)?
                            .map(str::to_string);
                        let hint = frame
                            .error_hint()
                            .map_err(StreamIoError::Protocol)?
                            .map(str::to_string);
                        // The ERR frame carries the failure identity DECLARED
                        // at its emit source — read it structurally.
                        return Err(StreamIoError::Terminal {
                            cap_urn: cap_urn.to_string(),
                            code: Some(code.to_string()),
                            class,
                            details: msg,
                            arg_urn,
                            hint,
                        });
                    }
                    FrameType::Log => match frame.log_record().map_err(|error| {
                        StreamIoError::Protocol(format!("cap '{cap_urn}' sent {error}"))
                    })? {
                        LogRecord::Progress { progress, message } => {
                            timer.handle_log_level("progress");
                            if let Some(pfn) = &progress_fn {
                                pfn(progress, cap_urn, message);
                            }
                        }
                        LogRecord::Diagnostic {
                            level,
                            message,
                            class,
                            arg_urn,
                        } => {
                            timer.handle_log_level(level);
                            emit_pipeline_log(
                                log_fn,
                                step_token_id,
                                cap_urn,
                                level,
                                class,
                                message,
                                frame.meta.clone(),
                                body_index,
                                arg_urn.map(str::to_string),
                            );
                        }
                    },
                    FrameType::StreamStart => {
                        timer.touch();
                        // Effect + stream-contract audit at receipt: the
                        // emission must satisfy the declared type and shape of
                        // the output it is before a single byte of it is
                        // collected or persisted.
                        let output = effect_audit.audit_stream_start(&frame)?;
                        let Some(index) = sink_of[output] else {
                            // An output nothing takes: audited, consumed, and
                            // not collected.
                            continue;
                        };
                        let sink = &mut sinks[index];
                        // An UNBOUNDED stream must be consumed incrementally
                        // (L16): a writer streams it to disk; without one this
                        // buffering collector would be unbounded memory. An
                        // INTERMEDIATE at a materialisation boundary engages
                        // its disk spool here instead (the caller passed one);
                        // a TERMINAL without a persisted sink is refused
                        // loudly, never an OOM (15.2 §Live-Feed Machines).
                        if frame.is_unbounded() && sink.writer.is_none() {
                            match sink.spool.take() {
                                Some(spool) => sink.writer = Some(spool),
                                None => {
                                    return Err(StreamIoError::Protocol(format!(
                                        "cap '{}' declared an UNBOUNDED stream for output '{}' but \
                                         the sink is not persisted — unbounded outputs require \
                                         incremental consumption (a persisted sink / \
                                         IncrementalWriter, or TerminalOutput), never a \
                                         buffering collector (L16)",
                                        cap_urn,
                                        contract.outputs()[output].urn
                                    )));
                                }
                            }
                        }
                        let label = effect_audit.value_label(
                            output,
                            &frame,
                            &runtime_input.resolve().await?,
                        )?;
                        let slot = &mut collected[index];
                        slot.fired = true;
                        slot.label = Some(label);
                        if let Some(seq) = frame.is_sequence {
                            slot.is_sequence = Some(seq);
                        }
                        if let Some(w) = sink.writer.as_mut() {
                            let media = frame.media_urn.as_deref().unwrap_or("");
                            w.on_stream_start(
                                slot.is_sequence,
                                media,
                                frame.meta.clone(),
                                frame.stream_id.clone(),
                            )
                            .await?;
                        } else {
                            // Capture stream-level meta for ForEach propagation
                            slot.meta.stream_meta = frame.meta.clone();
                        }
                    }
                    _ => {
                        // STREAM_END and others — structural, skip
                    }
                }
            }
            Ok(None) => {
                let details = "response channel closed without END".to_string();
                // Engine-detected protocol violation — ours: Internal, no code.
                return Err(StreamIoError::Terminal {
                    cap_urn: cap_urn.to_string(),
                    code: None,
                    class: crate::failure::AttributionClass::Internal,
                    details,
                    arg_urn: None,
                    hint: None,
                });
            }
            Err(_timeout) => {
                // The producer is quiet. Flush any pending sub-batch grants
                // (L10 deadlock-freedom rule): the producer's send window may
                // be smaller than our grant batch, in which case it is stalled
                // waiting for exactly this credit.
                if let Some(plumbing) = credit {
                    for (stream_id, grant) in consumed.flush() {
                        (plumbing.grant)(stream_id, grant);
                    }
                }
                // Per-cap activity-silence observation, NOT an abort.
                // Long-running terminal caps legitimately sit silent
                // for far longer than the threshold; cancellation is
                // the user's call via the explicit cancel-task path.
                // The runtime keeps waiting and emits a one-shot
                // warning at the threshold so the log shows "no
                // activity for Ns from cap X" without log-spam every
                // 500 ms.
                // A download that moved since ends the quiet spell, as a
                // frame does.
                let stalled = timer.stalled();
                activity_warning_logged &= stalled.is_some();
                if let Some(downloads) = stalled.filter(|_| !activity_warning_logged) {
                    // Credit-state dump (L8): if the terminal cap is silent
                    // because it is credit-starved, the pending-grant
                    // counters (all flushed just above, so non-zero means
                    // the flush path itself is broken) and total consumed
                    // bytes locate the starved edge.
                    let pending: Vec<String> = consumed
                        .pending()
                        .iter()
                        .map(|(sid, n)| format!("{:?}: pending_grants={}", sid, n))
                        .collect();
                    let consumed_bytes: usize = collected.iter().map(|c| c.bytes.len()).sum();
                    // A stall is the run's own observation, said once in its
                    // own form, never as a diagnostic (13.4).
                    if let Some(note_fn) = note_fn {
                        note_fn(RunNote::Stalled {
                            step_token_id: step_token_id.clone(),
                            cap_urn: Some(cap_urn.to_string()),
                            body_index,
                            seconds: activity.timeout_secs,
                            downloads,
                        });
                    }
                    tracing::debug!(
                        cap_urn = %cap_urn,
                        consumed_bytes,
                        pending_grants = ?pending,
                        "[cap] No activity for {}s; continuing to wait for completion or cancel",
                        activity.timeout_secs
                    );
                    activity_warning_logged = true;
                }
            }
        }
    }
}

/// Collect a cap's MAIN output and drop every other: [`collect_response`]
/// with one sink, the cap having been fed `runtime_input` on its main input.
///
/// When a writer is provided — or the spool was engaged — the collected
/// `bytes` are empty: the data is where the writer put it. A cap that declares
/// no output yields nothing.
#[allow(clippy::too_many_arguments)]
pub async fn collect_terminal_output<'w>(
    rx: mpsc::UnboundedReceiver<Frame>,
    progress_fn: Option<&CapProgressFn>,
    cap_urn: &str,
    contract: &ResponseContract,
    step_token_id: &StepToken,
    log_fn: Option<&PipelineLogFn>,
    note_fn: Option<&RunNoteFn>,
    body_index: Option<usize>,
    stall_tracker: Option<&Arc<PipelineProgressTracker>>,
    writer: Option<&'w mut dyn IncrementalWriter>,
    spool: Option<&'w mut dyn IncrementalWriter>,
    activity: &ActivityBound,
    credit: Option<&CreditPlumbing>,
    runtime_input: &crate::MediaUrn,
) -> Result<CollectedOutput, StreamIoError> {
    let mut sinks: Vec<OutputSink<'w>> = contract
        .outputs()
        .iter()
        .position(|o| o.main)
        .map(|output| OutputSink {
            output,
            writer,
            spool,
        })
        .into_iter()
        .collect();
    let mut collected = collect_response(
        rx,
        progress_fn,
        cap_urn,
        contract,
        step_token_id,
        log_fn,
        note_fn,
        body_index,
        stall_tracker,
        &mut sinks,
        activity,
        credit,
        &mut InputLabel::Known(runtime_input.clone()),
    )
    .await?;
    Ok(collected.pop().unwrap_or_default())
}

#[cfg(test)]
mod tests {

    // TEST1948: a LOG whose level is "progress" but whose numeric value is
    // missing fails as a MISSING PROGRESS VALUE, not as an attribution error.
    //
    // The two questions "is this frame functional progress?" and "must it carry
    // attribution?" have one answer — the level — but the receiver used to ask
    // them differently: it branched on whether a number parsed, while
    // `attribution_class()` branched on the level. A frame that said
    // level="progress" and carried no number fell between them and surfaced as
    // "Log frames do not carry attribution", sending the reader after the wrong
    // defect entirely.
    #[test]
    fn test1948_progress_log_without_a_value_names_the_missing_value() {
        use crate::bifaci::frame::{Frame, FrameType, MessageId};

        let mut frame = Frame::new(FrameType::Log, MessageId::Uint(1));
        let mut meta = std::collections::BTreeMap::new();
        meta.insert("level".to_string(), ciborium::Value::Text("progress".into()));
        meta.insert("message".to_string(), ciborium::Value::Text("working".into()));
        // No `progress` key: exactly the malformed frame that produced the
        // misleading attribution error.
        frame.meta = Some(meta);

        // The level says progress, so attribution is NOT what is missing.
        assert!(
            frame.attribution_class().is_err(),
            "a progress-level LOG carries no attribution by contract"
        );
        // ...and the frame genuinely has no readable progress value.
        assert!(
            frame.log_progress().is_none(),
            "the fixture must reproduce the absent numeric value"
        );
        // Which is what a receiver must report: the missing value, named.
        assert_eq!(frame.log_level(), Some("progress"));
        assert_eq!(
            frame.log_progress_slot_description(),
            "absent",
            "an absent value must be reported as absent"
        );

        // A DIFFERENT emitter defect — the key present but the wrong type —
        // must not produce the same description, or the error cannot tell the
        // two apart and the reader has to reproduce the failure to find out.
        let mut wrong_type = Frame::new(FrameType::Log, MessageId::Uint(2));
        let mut meta2 = std::collections::BTreeMap::new();
        meta2.insert("level".to_string(), ciborium::Value::Text("progress".into()));
        meta2.insert("message".to_string(), ciborium::Value::Text("working".into()));
        meta2.insert("progress".to_string(), ciborium::Value::Text("0.5".into()));
        wrong_type.meta = Some(meta2);
        assert!(
            wrong_type.log_progress().is_none(),
            "a text progress value is not readable as a number"
        );
        assert_eq!(
            wrong_type.log_progress_slot_description(),
            "a text value",
            "a wrong-typed value must be named as such, distinctly from absent"
        );
        assert_ne!(
            wrong_type.log_progress_slot_description(),
            frame.log_progress_slot_description(),
            "the two emitter defects must be distinguishable from the error alone"
        );

        // And a well-formed progress frame must NOT trip any of this.
        let good = Frame::progress(MessageId::Uint(3), 0.5, "working");
        assert_eq!(good.log_progress(), Some(0.5));
    }

    use super::*;
    use std::sync::Mutex;

    /// Capture progress and log callback invocations for assertions.
    struct Captured {
        progress: Arc<Mutex<Vec<(f32, String)>>>,
        logs: Arc<Mutex<Vec<(String, String)>>>,
        progress_fn: CapProgressFn,
        log_fn: PipelineLogFn,
    }

    fn capture() -> Captured {
        let progress: Arc<Mutex<Vec<(f32, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let logs: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let p2 = Arc::clone(&progress);
        let l2 = Arc::clone(&logs);
        Captured {
            progress,
            logs,
            progress_fn: Arc::new(move |p, _cap, msg| {
                p2.lock().unwrap().push((p, msg.to_string()));
            }),
            log_fn: Arc::new(move |record| {
                l2.lock().unwrap().push((record.level, record.message));
            }),
        }
    }

    /// The contract every existing fixture emits under: a scalar, bounded
    /// output (`stream_start` sends is_sequence=false, no unbounded flag).
    const SCALAR_CONTRACT: OutputContract = OutputContract {
        is_sequence: false,
        streaming: false,
    };
    /// The contract of a cap that legitimately emits an UNBOUNDED sequence
    /// (a live feed consumer, a streaming transcriber): the fixtures that
    /// announce `stream_start_unbounded(.., Some(true))` declare it.
    const STREAMING_SEQUENCE_CONTRACT: OutputContract = OutputContract {
        is_sequence: true,
        streaming: true,
    };

    /// A cap that gives text, as the fixtures that open their output with
    /// `media:enc=utf8` emit: the effect audit reads a declared output
    /// complete, so a cap declaring `media:` would give a thing with no tags.
    const TEXT_CAP: &str = r#"cap:out="media:enc=utf8";test"#;
    /// A cap that gives a text record, for the fixture that emits one.
    const TEXT_RECORD_CAP: &str = r#"cap:out="media:enc=utf8;record";test"#;

    /// What the response of `cap_urn` is held to when only its URN is known:
    /// the one output the URN states, in `shape`.
    fn contract(cap_urn: &str, shape: OutputContract) -> ResponseContract {
        ResponseContract::main_only(cap_urn, shape).expect("the test cap URN parses")
    }

    fn stream_start(rid: &MessageId) -> Frame {
        Frame::stream_start(
            rid.clone(),
            "out".to_string(),
            "media:enc=utf8".to_string(),
            Some(false),
        )
    }

    fn chunk(rid: &MessageId, payload: &[u8]) -> Frame {
        let checksum = Frame::compute_checksum(payload);
        Frame::chunk(
            rid.clone(),
            "out".to_string(),
            0,
            payload.to_vec(),
            0,
            checksum,
        )
    }

    const SERIES: &str = "media:enc=utf8;series";
    const FIT: &str = "media:enc=utf8;fmt=json;record;regression";
    const RESIDUALS: &str = "media:enc=utf8;fmt=json;list;record;residual";
    const NOTE: &str = "media:enc=utf8;note";
    const REJECTED: &str = "media:enc=utf8;rejected";

    fn regress_urn() -> String {
        format!(r#"cap:in="{SERIES}";regress;out="{FIT}""#)
    }

    /// A cap with four outputs: the main one (declared second), a required
    /// sequence, an optional one, and an optional one that carries the input.
    fn regress_cap() -> crate::Cap {
        use crate::cap::definition::{ArgSource, CapArg, CapOutput};
        let urn = crate::CapUrn::from_string(&regress_urn()).unwrap();
        let mut cap = crate::Cap::new(urn, "Regress".to_string(), vec!["regress".to_string()]);
        cap.add_arg(CapArg::new(
            SERIES, "series",
            true,
            vec![ArgSource::Stdin { stdin: SERIES.to_string() }],
        ));
        let mut residuals = CapOutput::new(RESIDUALS, "residuals", "Residuals");
        residuals.is_sequence = true;
        cap.add_output(residuals);
        cap.add_output(CapOutput::new(FIT, "fit", "The fit"));
        cap.add_output(CapOutput::new(NOTE, "note", "A note").optional(true));
        cap.add_output(CapOutput::new(REJECTED, "rejected", "Rejected input").optional(true).carrying_input());
        crate::cap::validation::validate_cap_definition(&cap).expect("the fixture is a valid definition");
        cap
    }

    /// A response STREAM_START: stream `sid` of output `output`, carrying
    /// `media`. The main output's stream (`FIT`) names no output; every other
    /// stream names the output it is.
    fn response_start(rid: &MessageId, sid: &str, output: &str, media: &str, is_sequence: bool) -> Frame {
        let start = Frame::stream_start(rid.clone(), sid.to_string(), media.to_string(), Some(is_sequence));
        if output == FIT {
            start
        } else {
            start.for_output(output)
        }
    }

    /// The CHUNK numbered `index` on stream `sid`, carrying `payload`.
    fn chunk_of(rid: &MessageId, sid: &str, index: u64, payload: &[u8]) -> Frame {
        Frame::chunk(rid.clone(), sid.to_string(), index, payload.to_vec(), index, Frame::compute_checksum(payload))
    }

    fn breach_detail(result: Result<&DeclaredOutput, StreamIoError>) -> String {
        match result {
            Err(StreamIoError::OutputContract { cap_urn, detail }) => {
                assert_eq!(cap_urn, regress_urn());
                detail
            }
            other => panic!("expected an output-contract breach, got {:?}", other.map(|o| o.name.clone())),
        }
    }

    // TEST12723: what a cap's response is held to is every output its
    // definition declares: each with its identity, shape, whether it may not
    // fire and what it carries, and one of them the main output — found by its
    // URN, not by where it is declared. A cap known by its URN alone has the
    // one output the URN states; a cap whose `out=` is void has none.
    #[test]
    fn test12723_a_response_contract_is_every_declared_output() {
        let contract = ResponseContract::of(&regress_cap()).unwrap();
        let by_name = |name: &str| contract.outputs().iter().find(|o| o.name == name).unwrap().clone();
        assert_eq!(contract.outputs().len(), 4);
        assert_eq!(contract.main().map(|o| o.name.as_str()), Some("fit"));
        assert!(by_name("fit").main && !by_name("residuals").main);
        assert_eq!(by_name("residuals").shape, OutputContract { is_sequence: true, streaming: false });
        assert_eq!(by_name("fit").shape, SCALAR_CONTRACT);
        assert_eq!(contract.main_shape(), SCALAR_CONTRACT);
        assert!(!by_name("fit").optional && !by_name("residuals").optional);
        assert!(by_name("note").optional && by_name("rejected").optional);
        assert!(by_name("rejected").carries_input && !by_name("note").carries_input);
        assert!(by_name("residuals").urn.is_equivalent(&crate::MediaUrn::from_string(RESIDUALS).unwrap()));

        let one = ResponseContract::main_only(&regress_urn(), STREAMING_SEQUENCE_CONTRACT).unwrap();
        assert_eq!(one.outputs().len(), 1);
        assert!(one.outputs()[0].main && !one.outputs()[0].optional);
        assert_eq!(one.main_shape(), STREAMING_SEQUENCE_CONTRACT);
        assert!(one.outputs()[0].urn.is_equivalent(&crate::MediaUrn::from_string(FIT).unwrap()));

        let none = ResponseContract::main_only(r#"cap:in="media:enc=utf8";sink;out=media:void"#, SCALAR_CONTRACT).unwrap();
        assert!(none.outputs().is_empty() && none.main().is_none());
        assert_eq!(none.main_shape(), SCALAR_CONTRACT);
    }

    // TEST12724: every response stream is audited against the output it names.
    // It must name a declared output, once; what it carries must be what that
    // output carries; and its shape must be that output's. A request that
    // succeeds owes a stream for every required single value; a required
    // sequence without one is empty, and an optional output owes none.
    #[test]
    fn test12724_a_response_stream_is_audited_against_the_output_it_names() {
        let rid = MessageId::new_uuid();
        let audit = || ResponseAudit::new(&regress_urn(), ResponseContract::of(&regress_cap()).unwrap()).unwrap();

        // A whole, valid response: every stream is told apart by the output it names.
        let mut ok = audit();
        assert!(ok.audit_frame(&response_start(&rid, "a", FIT, FIT, false)).unwrap().main);
        assert_eq!(ok.audit_frame(&response_start(&rid, "b", "media:residual;record;list;fmt=json;enc=utf8", RESIDUALS, true)).unwrap().name, "residuals");
        // An output that carries the input is labelled with the input's type.
        assert_eq!(ok.audit_frame(&response_start(&rid, "c", REJECTED, SERIES, false)).unwrap().name, "rejected");
        // What an output carries is inside its URN, read complete.
        assert_eq!(ok.audit_frame(&response_start(&rid, "d", NOTE, NOTE, false)).unwrap().name, "note");
        assert!(ok.is_main_stream(Some("a")) && !ok.is_main_stream(Some("b")));
        assert_eq!(ok.output_of(Some("c")).map(|o| o.name.as_str()), Some("rejected"));
        assert!(ok.output_of(Some("never-started")).is_none() && !ok.is_main_stream(Some("never-started")));
        ok.audit_end().unwrap();

        // The stream that names no output is the main output's — whatever
        // else it resembles, it is held to the main output's contract.
        let unnamed_residuals = Frame::stream_start(rid.clone(), "a".to_string(), RESIDUALS.to_string(), Some(true));
        assert!(matches!(
            audit().audit_frame(&unnamed_residuals),
            Err(StreamIoError::EffectContract { .. })
        ));
        // The main output's stream is not named: naming it is a breach, in
        // whatever order its tags are written.
        for named_main in [FIT, "media:regression;record;fmt=json;enc=utf8"] {
            let named = Frame::stream_start(rid.clone(), "a".to_string(), FIT.to_string(), Some(false))
                .for_output(named_main);
            let detail = breach_detail(audit().audit_frame(&named));
            assert!(detail.contains("names the main output"), "{detail}");
        }
        // A cap with no output sends no main stream.
        let void_urn = r#"cap:in="media:enc=utf8";sink;out=media:void"#;
        let mut void = ResponseAudit::new(void_urn, ResponseContract::main_only(void_urn, SCALAR_CONTRACT).unwrap()).unwrap();
        match void.audit_frame(&Frame::stream_start(rid.clone(), "a".to_string(), "media:void".to_string(), Some(false))) {
            Err(StreamIoError::OutputContract { detail, .. }) => assert!(detail.contains("declares none"), "{detail}"),
            other => panic!("expected an output-contract breach, got {:?}", other.map(|o| o.name.clone())),
        }
        void.audit_end().expect("a cap with no output owes no stream");
        // It names something the cap does not declare — close is not declared.
        for undeclared in ["media:enc=utf8;fmt=json;record", "media:enc=utf8", "not a urn"] {
            let detail = breach_detail(audit().audit_frame(&response_start(&rid, "a", undeclared, FIT, false)));
            assert!(detail.contains(undeclared), "{detail}");
            // Refused for what it names — not taken for some declared output
            // and then refused for what it carries.
            assert!(detail.contains("does not declare") || detail.contains("not a media URN"), "{detail}");
        }
        // A second stream for one output, under another stream id — the main
        // output included.
        let mut two_mains = audit();
        two_mains.audit_frame(&response_start(&rid, "a", FIT, FIT, false)).unwrap();
        let detail = breach_detail(two_mains.audit_frame(&response_start(&rid, "b", FIT, FIT, false)));
        assert!(detail.contains("second"), "{detail}");
        let mut twice = audit();
        twice.audit_frame(&response_start(&rid, "a", RESIDUALS, RESIDUALS, true)).unwrap();
        let detail = breach_detail(twice.audit_frame(&response_start(&rid, "b", RESIDUALS, RESIDUALS, true)));
        assert!(detail.contains("second") && detail.contains(RESIDUALS), "{detail}");
        // The refused stream is not on record.
        assert!(twice.output_of(Some("b")).is_none());

        // Another output carrying a type that is not its own.
        let detail = breach_detail(audit().audit_frame(&response_start(&rid, "a", NOTE, "media:enc=utf8", false)));
        assert!(detail.contains(NOTE) && detail.contains("media:enc=utf8"), "{detail}");
        // An output that carries the input, carrying its own URN instead, or
        // something more specific than the input: the type is unchanged, exactly.
        for carried in [REJECTED, "media:enc=utf8;series;sorted"] {
            let detail = breach_detail(audit().audit_frame(&response_start(&rid, "a", REJECTED, carried, false)));
            assert!(detail.contains("input"), "{detail}");
        }
        // The main output is held to the cap's effect, as before.
        match audit().audit_frame(&response_start(&rid, "a", FIT, "media:enc=utf8;fmt=json;record", false)) {
            Err(StreamIoError::EffectContract { expected, actual, .. }) => {
                assert_eq!(actual, "media:enc=utf8;fmt=json;record");
                assert!(crate::MediaUrn::from_string(&expected).unwrap().is_equivalent(&crate::MediaUrn::from_string(FIT).unwrap()));
            }
            other => panic!("expected EffectContract, got {:?}", other.map(|o| o.name.clone())),
        }

        // Each output's shape is its own: the residuals are a sequence, the fit is not.
        match audit().audit_frame(&response_start(&rid, "a", RESIDUALS, RESIDUALS, false)) {
            Err(StreamIoError::StreamContract { declared_is_sequence, emitted_is_sequence, .. }) => {
                assert!(declared_is_sequence && !emitted_is_sequence);
            }
            other => panic!("expected StreamContract, got {:?}", other.map(|o| o.name.clone())),
        }
        match audit().audit_frame(&response_start(&rid, "a", FIT, FIT, true)) {
            Err(StreamIoError::StreamContract { declared_is_sequence, emitted_is_sequence, .. }) => {
                assert!(!declared_is_sequence && emitted_is_sequence);
            }
            other => panic!("expected StreamContract, got {:?}", other.map(|o| o.name.clone())),
        }
        // A stream refused for its shape did not open its output.
        let mut reshaped = audit();
        assert!(reshaped.audit_frame(&response_start(&rid, "a", FIT, FIT, true)).is_err());
        reshaped.audit_frame(&response_start(&rid, "b", FIT, FIT, false)).unwrap();

        // The end of a successful request: the fit, one value, must have a
        // stream, or it is a breach naming it; the residuals, a sequence, are
        // empty without one.
        let mut only_residuals = audit();
        only_residuals.audit_frame(&response_start(&rid, "b", RESIDUALS, RESIDUALS, true)).unwrap();
        match only_residuals.audit_end() {
            Err(StreamIoError::OutputContract { detail, .. }) => {
                assert!(detail.contains("required") && detail.contains("'fit'") && detail.contains(FIT), "{detail}");
                assert!(detail.contains("one value"), "{detail}");
                assert!(!detail.contains("residual"), "the output that did arrive is not named: {detail}");
            }
            other => panic!("expected an output-contract breach, got {other:?}"),
        }
        let mut only_fit = audit();
        only_fit.audit_frame(&response_start(&rid, "a", FIT, FIT, false)).unwrap();
        assert_eq!(only_fit.audit_end().unwrap(), vec![declared(RESIDUALS)], "the residuals are an empty sequence");
        let mut both = audit();
        both.audit_frame(&response_start(&rid, "a", FIT, FIT, false)).unwrap();
        both.audit_frame(&response_start(&rid, "b", RESIDUALS, RESIDUALS, true)).unwrap();
        assert!(
            both.audit_end().expect("the optional outputs did not fire, and that is no breach").is_empty(),
            "every required output had a stream"
        );
    }

    /// Collect the response `frames` of the regress cap, recording every credit grant.
    async fn collect_regress(
        frames: Vec<Frame>,
    ) -> (Result<(Vec<u8>, Option<bool>, TerminalMeta), StreamIoError>, Vec<(Option<String>, u64)>) {
        let (tx, rx) = mpsc::unbounded_channel();
        for frame in frames {
            tx.send(frame).unwrap();
        }
        drop(tx);
        let grants: Arc<std::sync::Mutex<Vec<(Option<String>, u64)>>> = Arc::default();
        let recorded = Arc::clone(&grants);
        let plumbing = CreditPlumbing {
            router: crate::bifaci::credit::CreditRouter::new(),
            grant: Arc::new(move |stream_id, n| recorded.lock().unwrap().push((stream_id, n))),
            window: 2,
        };
        let result = collect_terminal_output(
            rx,
            None,
            &regress_urn(),
            &ResponseContract::of(&regress_cap()).unwrap(),
            &"step_test".parse().unwrap(),
            None,
            None,
            None,
            None,
            None,
            None,
            &within(5),
            Some(&plumbing),
            &declared_in(&regress_urn()),
        )
        .await
        .map(|main| (main.bytes, main.is_sequence, main.meta));
        let grants = grants.lock().unwrap().clone();
        (result, grants)
    }

    /// The declared main input of `cap_urn`: what a cap fed its own `in=` was fed.
    fn declared_in(cap_urn: &str) -> crate::MediaUrn {
        crate::CapUrn::from_string(cap_urn).unwrap().in_media_urn().unwrap()
    }

    // TEST12725: what is collected of a response is the cap's main output. The
    // chunks of another output, interleaved with it, are not part of it — they
    // used to be appended to the same buffer — and their producer is still
    // credited for them, so it cannot stall on a stream nobody reads. A
    // required sequence never written is empty; a response that ends without
    // a required single value fails the collection.
    #[tokio::test]
    async fn test12725_the_collector_collects_the_main_output_only() {
        let rid = MessageId::new_uuid();
        let (result, grants) = collect_regress(vec![
            // The other output's stream opens after the main one: its mode
            // and metadata are its own, and do not become the collection's.
            response_start(&rid, "fit", FIT, FIT, false),
            response_start(&rid, "res", RESIDUALS, RESIDUALS, true),
            chunk_of(&rid, "res", 0, b"R1"),
            chunk_of(&rid, "fit", 0, b"FIT-"),
            chunk_of(&rid, "res", 1, b"R2"),
            chunk_of(&rid, "fit", 1, b"DONE"),
            chunk_of(&rid, "res", 2, b"R3"),
            chunk_of(&rid, "res", 3, b"R4"),
            Frame::stream_end(rid.clone(), "res".to_string(), 4),
            Frame::stream_end(rid.clone(), "fit".to_string(), 2),
            Frame::end_ok(rid.clone(), None),
        ])
        .await;
        let (bytes, is_sequence, _meta) = result.expect("a valid response");
        assert_eq!(bytes, b"FIT-DONE", "only the main output's chunks, in order");
        assert_eq!(is_sequence, Some(false), "the main output's mode, not the other stream's");
        let granted = |sid: &str| -> u64 {
            grants.iter().filter(|(s, _)| s.as_deref() == Some(sid)).map(|(_, n)| n).sum()
        };
        assert!(granted("res") >= 2, "the consumed output's producer is credited: {grants:?}");
        assert!(granted("fit") >= 1, "{grants:?}");

        // The request ends without the required residuals, a sequence: they
        // are an empty sequence, and the collection is the fit.
        let (result, _) = collect_regress(vec![
            response_start(&rid, "fit", FIT, FIT, false),
            chunk_of(&rid, "fit", 0, b"FIT"),
            Frame::stream_end(rid.clone(), "fit".to_string(), 1),
            Frame::end_ok(rid.clone(), None),
        ])
        .await;
        assert_eq!(result.expect("residuals never written are an empty sequence").0, b"FIT");

        // The request ends without the fit, one value: that is a breach naming it.
        let (result, _) = collect_regress(vec![
            response_start(&rid, "res", RESIDUALS, RESIDUALS, true),
            chunk_of(&rid, "res", 0, b"R1"),
            Frame::stream_end(rid.clone(), "res".to_string(), 1),
            Frame::end_ok(rid.clone(), None),
        ])
        .await;
        match result {
            Err(StreamIoError::OutputContract { detail, .. }) => {
                assert!(detail.contains("required output 'fit'"), "{detail}")
            }
            other => panic!("expected an output-contract breach, got {:?}", other.map(|r| r.0)),
        }

        // A stream that names an output the cap does not declare fails at its
        // STREAM_START, before anything is collected.
        let (result, _) = collect_regress(vec![
            response_start(&rid, "fit", FIT, FIT, false),
            response_start(&rid, "x", "media:enc=utf8;extra", "media:enc=utf8;extra", false),
            chunk_of(&rid, "fit", 0, b"FIT"),
            Frame::end_ok(rid.clone(), None),
        ])
        .await;
        match result {
            Err(StreamIoError::OutputContract { detail, .. }) => assert!(detail.contains("does not declare"), "{detail}"),
            other => panic!("expected an output-contract breach, got {:?}", other.map(|r| r.0)),
        }

        // A failed request is its failure, not a contract breach for the outputs it never sent.
        let (result, _) = collect_regress(vec![Frame::err(
            rid.clone(),
            "NO_FIT",
            crate::failure::AttributionClass::Input,
            "too few points",
            None,
        )])
        .await;
        match result {
            Err(StreamIoError::Terminal { code, .. }) => assert_eq!(code.as_deref(), Some("NO_FIT")),
            other => panic!("expected the cap's own failure, got {:?}", other.map(|r| r.0)),
        }
    }

    // TEST8087: a step's diagnostics are its cartridge's LOG frames and
    // nothing else: an ERR is the step's failure, returned once with its
    // code, class, message and argument, and never also made a log record.
    #[tokio::test]
    async fn test8087_an_err_is_the_failure_and_never_a_log_record() {
        let rid = MessageId::new_uuid();
        let (tx, rx) = mpsc::unbounded_channel();
        let mut log = Frame::log(
            rid.clone(),
            "warn",
            crate::failure::AttributionClass::Internal,
            "the points are sparse",
            None,
        );
        log.routing_id = None;
        tx.send(log).unwrap();
        tx.send(Frame::err(
            rid.clone(),
            "NO_FIT",
            crate::failure::AttributionClass::Input,
            "too few points",
            Some("media:enc=utf8"),
        ))
        .unwrap();
        drop(tx);
        let logged: Arc<std::sync::Mutex<Vec<PipelineLogRecord>>> = Arc::default();
        let into = Arc::clone(&logged);
        let log_fn: PipelineLogFn = Arc::new(move |record| into.lock().unwrap().push(record));
        let result = collect_terminal_output(
            rx,
            None,
            &regress_urn(),
            &ResponseContract::of(&regress_cap()).unwrap(),
            &"step_test".parse().unwrap(),
            Some(&log_fn),
            None,
            None,
            None,
            None,
            None,
            &within(5),
            None,
            &declared_in(&regress_urn()),
        )
        .await;
        match result {
            Err(StreamIoError::Terminal { code, class, details, arg_urn, .. }) => {
                assert_eq!(code.as_deref(), Some("NO_FIT"));
                assert_eq!(class, crate::failure::AttributionClass::Input);
                assert_eq!(details, "too few points");
                assert_eq!(arg_urn.as_deref(), Some("media:enc=utf8"));
            }
            other => panic!("expected the cap's own failure, got {:?}", other.map(|_| ())),
        }
        let logged = logged.lock().unwrap();
        let said: Vec<(&str, &str)> = logged.iter().map(|r| (r.level.as_str(), r.message.as_str())).collect();
        assert_eq!(said, vec![("warn", "the points are sparse")], "the LOG frame alone is a log record");
    }

    /// A writer that keeps what it is given in memory, for inspection.
    #[derive(Default)]
    struct Recording {
        started: Vec<(Option<bool>, String)>,
        payloads: Vec<Vec<u8>>,
        ended: usize,
    }

    #[async_trait]
    impl IncrementalWriter for std::sync::Arc<std::sync::Mutex<Recording>> {
        async fn on_stream_start(
            &mut self,
            is_sequence: Option<bool>,
            media_urn: &str,
            _meta: Option<StreamMeta>,
            _stream_id: Option<String>,
        ) -> Result<(), StreamIoError> {
            self.lock().unwrap().started.push((is_sequence, media_urn.to_string()));
            Ok(())
        }

        async fn on_chunk_payload(
            &mut self,
            payload: &[u8],
            _meta: Option<StreamMeta>,
        ) -> Result<(), StreamIoError> {
            self.lock().unwrap().payloads.push(payload.to_vec());
            Ok(())
        }

        async fn on_stream_end(&mut self) -> Result<(), StreamIoError> {
            self.lock().unwrap().ended += 1;
            Ok(())
        }

        fn finish(self: Box<Self>) -> crate::orchestrator::execute_plan::WriterResult {
            unreachable!("the collector does not finish a writer")
        }

        fn abort(self: Box<Self>) {}
    }

    /// The regress cap's response `frames`, collected into `sinks`.
    async fn collect_into(
        frames: Vec<Frame>,
        sinks: &mut [OutputSink<'_>],
    ) -> Result<Vec<CollectedOutput>, StreamIoError> {
        let (tx, rx) = mpsc::unbounded_channel();
        for frame in frames {
            tx.send(frame).unwrap();
        }
        drop(tx);
        collect_response(
            rx,
            None,
            &regress_urn(),
            &ResponseContract::of(&regress_cap()).unwrap(),
            &"step_test".parse().unwrap(),
            None,
            None,
            None,
            None,
            sinks,
            &within(5),
            None,
            &mut InputLabel::Known(declared_in(&regress_urn())),
        )
        .await
    }

    /// The index of the regress cap's output `urn` among those it declares.
    fn declared(urn: &str) -> usize {
        let urn = crate::MediaUrn::from_string(urn).unwrap();
        ResponseContract::of(&regress_cap())
            .unwrap()
            .outputs()
            .iter()
            .position(|output| output.urn.is_equivalent(&urn))
            .unwrap()
    }

    fn buffered<'a>(output: usize) -> OutputSink<'a> {
        OutputSink {
            output,
            writer: None,
            spool: None,
        }
    }

    // TEST8461: the engine holds the label of a stream for an output other
    // than the main one to that output read complete: an output does not give
    // what it does not mention. A label naming a tag the output does not say
    // is a breach naming both; one the output leaves open with `?` holds.
    #[test]
    fn test8461_another_outputs_label_is_held_to_the_output_read_complete() {
        use crate::cap::definition::{ArgSource, CapArg, CapOutput};
        let rid = MessageId::new_uuid();
        let audit_with = |data: &str| {
            let urn = r#"cap:in="media:enc=utf8";summarize;out="media:enc=utf8;summary""#;
            let mut cap = crate::Cap::new(crate::CapUrn::from_string(urn).unwrap(), "Summarize".to_string(), vec!["summarize".to_string()]);
            cap.add_arg(CapArg::new("media:enc=utf8", "input", true, vec![ArgSource::Stdin { stdin: "media:enc=utf8".to_string() }]));
            cap.add_output(CapOutput::new("media:enc=utf8;summary", "summary", "The summary"));
            cap.add_output(CapOutput::new(data, "data", "What it read"));
            crate::cap::validation::validate_cap_definition(&cap).expect("the fixture is a valid definition");
            ResponseAudit::new(urn, ResponseContract::of(&cap).unwrap()).unwrap()
        };
        let data_start = |output: &str, media: &str| {
            Frame::stream_start(rid.clone(), "d".to_string(), media.to_string(), Some(false)).for_output(output)
        };
        let json = "media:enc=utf8;fmt=json";
        let record = "media:enc=utf8;fmt=json;record";

        // Declared `media:enc=utf8;fmt=json`: a record is outside it.
        match audit_with(json).audit_frame(&data_start(json, record)) {
            Err(StreamIoError::OutputContract { detail, .. }) => {
                assert!(detail.contains(record) && detail.contains(json), "{detail}");
            }
            other => panic!("expected an output-contract breach, got {:?}", other.map(|o| o.name.clone())),
        }
        assert_eq!(audit_with(json).audit_frame(&data_start(json, json)).unwrap().name, "data");

        // Declared `media:enc=utf8;fmt=json;?record`: a record or not.
        let maybe = "media:enc=utf8;fmt=json;?record";
        assert_eq!(audit_with(maybe).audit_frame(&data_start(maybe, record)).unwrap().name, "data");
        assert_eq!(audit_with(maybe).audit_frame(&data_start(maybe, json)).unwrap().name, "data");
    }

    // TEST8460: a step whose cartridge ends without a stream for a required
    // sequence output gives an empty sequence there, labelled with the
    // output's own URN, buffered or streamed to a writer; one that ends
    // without a stream for a required single value fails with the output
    // contract's breach, naming the output.
    #[tokio::test]
    async fn test8460_a_required_output_with_no_stream_is_an_empty_sequence_or_a_breach() {
        let rid = MessageId::new_uuid();
        let fit_only = || {
            vec![
                response_start(&rid, "fit", FIT, FIT, false),
                chunk_of(&rid, "fit", 0, b"FIT"),
                Frame::stream_end(rid.clone(), "fit".to_string(), 1),
                Frame::end_ok(rid.clone(), None),
            ]
        };

        // Buffered: the residuals fired, as a sequence of no items.
        let mut sinks = [buffered(declared(RESIDUALS)), buffered(declared(FIT))];
        let collected = collect_into(fit_only(), &mut sinks).await.expect("the request succeeded");
        let residuals = &collected[0];
        assert!(residuals.fired, "a required sequence with no stream is empty, not absent");
        assert_eq!(residuals.is_sequence, Some(true));
        assert!(residuals.bytes.is_empty());
        assert!(decode_terminal_output(&residuals.bytes, residuals.is_sequence).unwrap().is_empty());
        let label = residuals.label.as_ref().expect("an empty sequence has a label");
        assert!(label.is_equivalent(&crate::MediaUrn::from_string(RESIDUALS).unwrap()), "{label}");
        assert!(collected[1].fired);

        // Streamed: the writer is told the stream started, as a sequence of
        // the output's URN, and ended, with nothing in between.
        let recording = std::sync::Arc::new(std::sync::Mutex::new(Recording::default()));
        let mut writer = recording.clone();
        let mut sinks = [OutputSink { output: declared(RESIDUALS), writer: Some(&mut writer), spool: None }];
        let collected = collect_into(fit_only(), &mut sinks).await.expect("the request succeeded");
        assert!(collected[0].fired);
        let recording = recording.lock().unwrap();
        assert_eq!(recording.started.len(), 1, "{:?}", recording.started);
        assert_eq!(recording.started[0].0, Some(true));
        assert!(crate::MediaUrn::from_string(&recording.started[0].1)
            .unwrap()
            .is_equivalent(&crate::MediaUrn::from_string(RESIDUALS).unwrap()));
        assert!(recording.payloads.is_empty());
        assert_eq!(recording.ended, 1);

        // The fit, one value, with no stream: the step fails, naming it.
        let residuals_only = vec![
            response_start(&rid, "res", RESIDUALS, RESIDUALS, true),
            Frame::stream_end(rid.clone(), "res".to_string(), 0),
            Frame::end_ok(rid.clone(), None),
        ];
        let mut sinks = [buffered(declared(RESIDUALS)), buffered(declared(FIT))];
        match collect_into(residuals_only, &mut sinks).await {
            Err(StreamIoError::OutputContract { detail, .. }) => {
                assert!(detail.contains("'fit'") && detail.contains(FIT) && detail.contains("one value"), "{detail}");
            }
            other => panic!("expected the output contract's breach, got {:?}", other.map(|_| ())),
        }
    }

    // TEST12789: a response is collected output by output. Each output with a
    // sink is collected there — its own chunks, in order, with its own mode —
    // however the streams interleave; a sink with a writer is streamed to it
    // and buffers nothing; an output with no sink is dropped; an optional
    // output that opened no stream did not fire, which is not the same as an
    // output that fired empty.
    #[tokio::test]
    async fn test12789_a_response_is_collected_output_by_output() {
        let rid = MessageId::new_uuid();
        let frames = || {
            vec![
                response_start(&rid, "res", RESIDUALS, RESIDUALS, true),
                response_start(&rid, "fit", FIT, FIT, false),
                chunk_of(&rid, "res", 0, b"R1"),
                response_start(&rid, "rej", REJECTED, SERIES, false),
                chunk_of(&rid, "fit", 0, b"FIT-"),
                chunk_of(&rid, "rej", 0, b"seen"),
                chunk_of(&rid, "res", 1, b"R2"),
                chunk_of(&rid, "fit", 1, b"DONE"),
                Frame::stream_end(rid.clone(), "res".to_string(), 2),
                Frame::stream_end(rid.clone(), "rej".to_string(), 1),
                Frame::stream_end(rid.clone(), "fit".to_string(), 2),
                Frame::end_ok(rid.clone(), None),
            ]
        };

        // Sinks for the residuals, the main output and the note — in that
        // order, which is the order the result comes back in. Nothing takes
        // `rejected`.
        let mut sinks = vec![buffered(declared(RESIDUALS)), buffered(declared(FIT)), buffered(declared(NOTE))];
        let collected = collect_into(frames(), &mut sinks).await.expect("a valid response");
        assert_eq!(collected.len(), 3);
        assert_eq!(collected[0].bytes, b"R1R2");
        assert_eq!(collected[0].is_sequence, Some(true));
        assert!(collected[0].fired);
        assert_eq!(collected[1].bytes, b"FIT-DONE");
        assert_eq!(collected[1].is_sequence, Some(false));
        assert!(collected[1].fired);
        // The note is optional and opened no stream: it did not fire.
        assert!(!collected[2].fired);
        assert!(collected[2].bytes.is_empty());
        assert_eq!(collected[2].is_sequence, None);

        // The main output through a writer: streamed, nothing buffered, and
        // the writer is told the stream's mode and media and that it ended.
        let recording: std::sync::Arc<std::sync::Mutex<Recording>> = Default::default();
        let mut writer = recording.clone();
        let mut sinks = vec![
            OutputSink {
                output: declared(FIT),
                writer: Some(&mut writer),
                spool: None,
            },
            buffered(declared(REJECTED)),
        ];
        let collected = collect_into(frames(), &mut sinks).await.unwrap();
        assert!(collected[0].bytes.is_empty(), "a written output is not also buffered");
        assert!(collected[0].fired);
        assert_eq!(collected[1].bytes, b"seen");
        let recorded = recording.lock().unwrap();
        assert_eq!(recorded.started, vec![(Some(false), FIT.to_string())]);
        assert_eq!(recorded.payloads, vec![b"FIT-".to_vec(), b"DONE".to_vec()]);
        assert_eq!(recorded.ended, 1);
        drop(recorded);

        // An output that fires with nothing in it has fired.
        let mut sinks = vec![buffered(declared(RESIDUALS)), buffered(declared(FIT))];
        let collected = collect_into(
            vec![
                response_start(&rid, "res", RESIDUALS, RESIDUALS, true),
                response_start(&rid, "fit", FIT, FIT, false),
                chunk_of(&rid, "fit", 0, b"FIT"),
                Frame::stream_end(rid.clone(), "res".to_string(), 0),
                Frame::stream_end(rid.clone(), "fit".to_string(), 1),
                Frame::end_ok(rid.clone(), None),
            ],
            &mut sinks,
        )
        .await
        .unwrap();
        assert!(collected[0].fired, "empty is not absent");
        assert!(collected[0].bytes.is_empty());
        assert_eq!(decode_terminal_output(&collected[0].bytes, collected[0].is_sequence).unwrap(), Vec::<Vec<u8>>::new());

        // No sinks at all: the response is still audited, and everything dropped.
        let collected = collect_into(frames(), &mut []).await.unwrap();
        assert!(collected.is_empty());
    }

    /// `timeout_secs` with nothing being downloaded.
    fn within(timeout_secs: u64) -> ActivityBound {
        ActivityBound { timeout_secs, downloads: Arc::default() }
    }

    // TEST25082: a step that waits for a cartridge being downloaded is not
    // said to have no activity while the download moves, however long; once
    // the download stands still past the timeout it is named, once each time.
    #[tokio::test]
    async fn test25082_a_wait_for_a_download_is_said_only_when_it_stands_still() {
        use crate::orchestrator::executor::{CartridgeDownload, DownloadNews, DownloadState};
        let rid = MessageId::new_uuid();
        let (tx, rx) = mpsc::unbounded_channel();
        let notes: Arc<Mutex<Vec<RunNote>>> = Arc::default();
        let noted = Arc::clone(&notes);
        let note_fn: RunNoteFn = Arc::new(move |note| noted.lock().unwrap().push(note));
        let bound = within(1);
        let downloads = Arc::clone(&bound.downloads);

        let while_it_moved = {
            let (rid, notes) = (rid.clone(), Arc::clone(&notes));
            tokio::spawn(async move {
                let more_came = |bytes| {
                    downloads.say(DownloadNews::Cartridge(CartridgeDownload {
                        cartridge: "ggufcartridge".to_string(),
                        version: "2.7.1".to_string(),
                        state: DownloadState::Coming,
                        bytes,
                        of: Some(962_000_000),
                        updates: None,
                        removed: Vec::new(),
                    }))
                };
                // Two and a half activity timeouts of a download that moves.
                for tenth in 1..=25 {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    more_came(tenth * 1_000_000);
                }
                let while_it_moved = notes.lock().unwrap().clone();
                // As many of one that stands still, then more of it, and it
                // stands still again.
                tokio::time::sleep(Duration::from_millis(2500)).await;
                more_came(30_000_000);
                tokio::time::sleep(Duration::from_millis(2500)).await;
                tx.send(stream_start(&rid)).unwrap();
                tx.send(chunk(&rid, b"served")).unwrap();
                tx.send(Frame::stream_end(rid.clone(), "out".to_string(), 1)).unwrap();
                tx.send(Frame::end_ok(rid.clone(), None)).unwrap();
                while_it_moved
            })
        };
        let mut sinks = vec![buffered(0)];
        collect_response(
            rx,
            None,
            TEXT_CAP,
            &contract(TEXT_CAP, SCALAR_CONTRACT),
            &"step_test".parse().unwrap(),
            None,
            Some(&note_fn),
            None,
            None,
            &mut sinks,
            &bound,
            None,
            &mut InputLabel::Known(declared_in(TEXT_CAP)),
        )
        .await
        .expect("the step is waited for");

        assert_eq!(while_it_moved.await.unwrap(), [], "nothing is said beside a download that moves");
        let stood_still = RunNote::Stalled {
            step_token_id: "step_test".parse().unwrap(),
            cap_urn: Some(TEXT_CAP.to_string()),
            body_index: None,
            seconds: 1,
            downloads: vec!["ggufcartridge".to_string()],
        };
        assert_eq!(
            *notes.lock().unwrap(),
            [stood_still.clone(), stood_still],
            "what stands still is named, once each time it does"
        );
    }

    // TEST25083: a map none of whose runs has progressed past its timeout has
    // stalled only when no download of the run moved either.
    #[test]
    fn test25083_a_map_has_not_stalled_while_a_download_moves() {
        let quiet = Duration::from_secs(PIPELINE_STALL_TIMEOUT_SECS + 1);
        let tracker = PipelineProgressTracker {
            epoch: Instant::now().checked_sub(quiet).expect("this machine has run for two minutes"),
            last_progress_ms: AtomicU64::new(0),
            unread: Vec::new(),
        };
        let downloads = Downloads::default();
        assert_eq!(tracker.stalled(&downloads), Some(Vec::new()), "nothing is being downloaded");
        downloads.moved("ggufcartridge");
        assert_eq!(tracker.stalled(&downloads), None);
    }

    // TEST8057: a cap that goes silent for longer than its activity timeout is
    // said once to have stalled, as the run's own note and never as a log
    // record, and waited out: the collection is not failed, and what the cap
    // sends once it speaks again is collected.
    #[tokio::test]
    async fn test8057_silence_is_warned_about_once_and_waited_out() {
        let rid = MessageId::new_uuid();
        let (tx, rx) = mpsc::unbounded_channel();
        let records: Arc<Mutex<Vec<PipelineLogRecord>>> = Arc::default();
        let recorded = Arc::clone(&records);
        let log_fn: PipelineLogFn = Arc::new(move |record| recorded.lock().unwrap().push(record));
        let notes: Arc<Mutex<Vec<RunNote>>> = Arc::default();
        let noted = Arc::clone(&notes);
        let note_fn: RunNoteFn = Arc::new(move |note| noted.lock().unwrap().push(note));

        let sender = {
            let rid = rid.clone();
            tokio::spawn(async move {
                tx.send(stream_start(&rid)).unwrap();
                tx.send(chunk(&rid, b"before")).unwrap();
                // Two and a half activity timeouts of silence.
                tokio::time::sleep(Duration::from_millis(2500)).await;
                tx.send(chunk_of(&rid, "out", 1, b"-after")).unwrap();
                tx.send(Frame::stream_end(rid.clone(), "out".to_string(), 2)).unwrap();
                tx.send(Frame::end_ok(rid.clone(), None)).unwrap();
            })
        };

        let mut sinks = vec![buffered(0)];
        let collected = collect_response(
            rx,
            None,
            TEXT_CAP,
            &contract(TEXT_CAP, SCALAR_CONTRACT),
            &"step_test".parse().unwrap(),
            Some(&log_fn),
            Some(&note_fn),
            None,
            None,
            &mut sinks,
            &within(1),
            None,
            &mut InputLabel::Known(declared_in(TEXT_CAP)),
        )
        .await
        .expect("a silent cap is waited out, not failed");
        sender.await.unwrap();

        assert_eq!(collected.len(), 1);
        assert_eq!(collected[0].bytes, b"before-after", "everything the cap sent is collected");
        let records = records.lock().unwrap();
        assert!(
            records.is_empty(),
            "a stall is no diagnostic: {:?}",
            records.iter().map(|record| &record.message).collect::<Vec<_>>()
        );
        assert_eq!(
            *notes.lock().unwrap(),
            vec![RunNote::Stalled {
                step_token_id: "step_test".parse().unwrap(),
                cap_urn: Some(TEXT_CAP.to_string()),
                body_index: None,
                seconds: 1,
                downloads: Vec::new(),
            }],
            "one quiet spell is said once, however long it lasts"
        );
    }

    // TEST12790: an unbounded stream is never buffered, whichever output it
    // is: with a spool it goes to the spool, and without one the collection
    // is refused, naming the output. Sinks that cannot be are refused before
    // anything is read: one for an output the cap does not declare, two for
    // one output.
    #[tokio::test]
    async fn test12790_an_unbounded_output_is_spooled_or_refused() {
        let rid = MessageId::new_uuid();
        let unbounded = |sid: &str, output: &str, media: &str| {
            let mut start = response_start(&rid, sid, output, media, true);
            start.unbounded = Some(true);
            start
        };
        // The residuals are declared `streaming` for this test.
        let frames = || {
            vec![
                unbounded("res", RESIDUALS, RESIDUALS),
                response_start(&rid, "fit", FIT, FIT, false),
                chunk_of(&rid, "res", 0, b"R1"),
                chunk_of(&rid, "fit", 0, b"FIT"),
                Frame::stream_end(rid.clone(), "res".to_string(), 1),
                Frame::stream_end(rid.clone(), "fit".to_string(), 1),
                Frame::end_ok(rid.clone(), None),
            ]
        };
        let collect = |frames: Vec<Frame>, sinks: Vec<(usize, bool)>| async move {
            let mut cap = regress_cap();
            cap.outputs[0].streaming = true;
            let contract = ResponseContract::of(&cap).unwrap();
            let recording: std::sync::Arc<std::sync::Mutex<Recording>> = Default::default();
            let mut spools: Vec<std::sync::Arc<std::sync::Mutex<Recording>>> =
                sinks.iter().map(|_| recording.clone()).collect();
            let mut out_sinks: Vec<OutputSink<'_>> = sinks
                .iter()
                .zip(spools.iter_mut())
                .map(|((output, spooled), spool)| OutputSink {
                    output: *output,
                    writer: None,
                    spool: if *spooled { Some(spool) } else { None },
                })
                .collect();
            let (tx, rx) = mpsc::unbounded_channel();
            for frame in frames {
                tx.send(frame).unwrap();
            }
            drop(tx);
            let result = collect_response(
                rx,
                None,
                &regress_urn(),
                &contract,
                &"step_test".parse().unwrap(),
                None,
                None,
                None,
                None,
                &mut out_sinks,
                &within(5),
                None,
                &mut InputLabel::Known(declared_in(&regress_urn())),
            )
            .await;
            let spooled = recording.lock().unwrap().payloads.clone();
            (result, spooled)
        };

        let (result, spooled) = collect(frames(), vec![(declared(RESIDUALS), true), (declared(FIT), true)]).await;
        let collected = result.expect("the unbounded output is spooled");
        assert!(collected[0].bytes.is_empty(), "nothing of an unbounded stream is buffered");
        assert!(collected[0].fired);
        assert_eq!(collected[1].bytes, b"FIT", "a bounded output beside it is buffered as usual");
        assert_eq!(spooled, vec![b"R1".to_vec()], "only the unbounded stream engaged its spool");

        let (result, _) = collect(frames(), vec![(declared(RESIDUALS), false), (declared(FIT), false)]).await;
        match result {
            Err(StreamIoError::Protocol(message)) => {
                assert!(message.contains("UNBOUNDED") && message.contains("residual"), "{message}");
            }
            other => panic!("expected the unbounded output to be refused, got {:?}", other.map(|c| c.len())),
        }

        // Nothing takes it: it is consumed and dropped, bounded or not.
        let (result, _) = collect(frames(), vec![(declared(FIT), false)]).await;
        assert_eq!(result.unwrap()[0].bytes, b"FIT");

        let (result, _) = collect(frames(), vec![(9, false)]).await;
        match result {
            Err(StreamIoError::Protocol(message)) => assert!(message.contains("output #9"), "{message}"),
            other => panic!("expected a refusal, got {:?}", other.map(|c| c.len())),
        }
        let (result, _) = collect(frames(), vec![(declared(FIT), false), (declared(FIT), false)]).await;
        match result {
            Err(StreamIoError::Protocol(message)) => assert!(message.contains("two sinks"), "{message}"),
            other => panic!("expected a refusal, got {:?}", other.map(|c| c.len())),
        }
    }

    // TEST12726: the incremental reader yields the items of the main output and
    // none of another output's, takes a required sequence never written as
    // empty, and reports a response that ends without a required single value.
    #[tokio::test]
    async fn test12726_the_incremental_reader_yields_the_main_output_only() {
        let rid = MessageId::new_uuid();
        let reader = |frames: Vec<Frame>| {
            let (tx, rx) = mpsc::unbounded_channel();
            for frame in frames {
                tx.send(frame).unwrap();
            }
            drop(tx);
            TerminalOutput::new(
                rx,
                &regress_urn(),
                ResponseContract::of(&regress_cap()).unwrap(),
                &"step_test".parse().unwrap(),
                None,
                None,
                None,
                declared_in(&regress_urn()),
            )
            .unwrap()
        };

        let mut whole = reader(vec![
            response_start(&rid, "fit", FIT, FIT, false),
            response_start(&rid, "res", RESIDUALS, RESIDUALS, true),
            chunk_of(&rid, "res", 0, b"R1"),
            chunk_of(&rid, "fit", 0, b"FIT"),
            chunk_of(&rid, "res", 1, b"R2"),
            Frame::stream_end(rid.clone(), "res".to_string(), 2),
            Frame::stream_end(rid.clone(), "fit".to_string(), 1),
            Frame::end_ok(rid.clone(), None),
        ]);
        let mut items = Vec::new();
        while let Some(item) = whole.next_item().await {
            items.push(item.expect("a valid response"));
        }
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].payload, b"FIT");
        assert_eq!(items[0].stream_id.as_deref(), Some("fit"));
        assert_eq!(whole.is_sequence(), Some(false), "the main output's mode");

        let mut short = reader(vec![
            response_start(&rid, "fit", FIT, FIT, false),
            chunk_of(&rid, "fit", 0, b"FIT"),
            Frame::stream_end(rid.clone(), "fit".to_string(), 1),
            Frame::end_ok(rid.clone(), None),
        ]);
        // Residuals never written are an empty sequence: the reader yields the
        // fit and ends.
        assert_eq!(short.next_item().await.unwrap().unwrap().payload, b"FIT");
        assert!(short.next_item().await.is_none(), "the reader has ended");

        // A response without the fit, one value, is a breach naming it.
        let mut no_fit = reader(vec![
            response_start(&rid, "res", RESIDUALS, RESIDUALS, true),
            chunk_of(&rid, "res", 0, b"R1"),
            Frame::stream_end(rid.clone(), "res".to_string(), 1),
            Frame::end_ok(rid.clone(), None),
        ]);
        match no_fit.next_item().await {
            Some(Err(StreamIoError::OutputContract { detail, .. })) => {
                assert!(detail.contains("required output 'fit'"), "{detail}")
            }
            other => panic!("expected an output-contract breach, got {:?}", other.map(|r| r.map(|i| i.payload))),
        }
        assert!(no_fit.next_item().await.is_none(), "the reader has ended");
    }

    // TEST8124: the effect audit fires at output STREAM_START receipt — an
    // effect=none cap whose emission is not tag-equivalent to its runtime
    // input fails hard with the violation's typed identity, before any data
    // is collected.
    #[tokio::test]
    async fn test8124_effect_audit_rejects_nonconformant_terminal_emission() {
        let rid = MessageId::new_uuid();
        let (tx, rx) = mpsc::unbounded_channel();
        // cap:echo;effect=none declares in=media: — its emission must be
        // tag-equivalent to media:, and media:enc=utf8 is not.
        tx.send(Frame::stream_start(
            rid.clone(),
            "out".to_string(),
            "media:enc=utf8".to_string(),
            Some(false),
        ))
        .unwrap();
        tx.send(chunk(&rid, b"payload")).unwrap();
        tx.send(Frame::end_ok(rid.clone(), None)).unwrap();
        drop(tx);

        let err = collect_terminal_output(
            rx,
            None,
            "cap:echo;effect=none",
            &contract("cap:echo;effect=none", SCALAR_CONTRACT),
            &"step_test".parse().unwrap(),
            None,
            None,
            None,
            None,
            None,
            None,
            &within(5),
            None,
            &declared_in("cap:echo;effect=none"),
        )
        .await
        .expect_err("a nonconformant emission must fail the collect");
        match err {
            StreamIoError::EffectContract {
                cap_urn,
                effect,
                runtime_input,
                expected,
                actual,
            } => {
                assert_eq!(cap_urn, "cap:echo;effect=none");
                assert_eq!(effect, "none");
                assert_eq!(runtime_input, "media:");
                assert_eq!(expected, "media:");
                assert_eq!(actual, "media:enc=utf8");
            }
            other => panic!("expected EffectContract, got: {other}"),
        }
    }

    // TEST8213: a response STREAM_START that does not state is_sequence is an
    // output-contract breach naming is_sequence, under a scalar contract and
    // under a sequence contract alike: it is not assumed to match.
    #[tokio::test]
    async fn test8213_stream_without_is_sequence_breaches_the_contract() {
        let rid = MessageId::new_uuid();
        for shape in [SCALAR_CONTRACT, OutputContract { is_sequence: true, streaming: false }] {
            let (tx, rx) = mpsc::unbounded_channel();
            tx.send(Frame::stream_start(rid.clone(), "out".to_string(), "media:".to_string(), None)).unwrap();
            tx.send(chunk(&rid, b"payload")).unwrap();
            tx.send(Frame::stream_end(rid.clone(), "out".to_string(), 1)).unwrap();
            tx.send(Frame::end_ok(rid.clone(), None)).unwrap();
            drop(tx);
            let result = collect_terminal_output(
                rx,
                None,
                "cap:echo;effect=none",
                &contract("cap:echo;effect=none", shape),
                &"step_test".parse().unwrap(),
                None,
                None,
                None,
                None,
                None,
                None,
                &within(5),
                None,
                &declared_in("cap:echo;effect=none"),
            )
            .await;
            match result {
                Err(StreamIoError::OutputContract { detail, .. }) => {
                    assert!(detail.contains("is_sequence"), "{detail}")
                }
                other => panic!("a stream without is_sequence must breach the contract, got {other:?}"),
            }
        }
    }

    // TEST1957: the stream-contract audit fires at receipt, on the same
    // STREAM_START as the effect audit: an UNBOUNDED emission from an output
    // declared `streaming: false`, and an emission whose cardinality mode
    // differs from the declared `is_sequence`, each fail the collect with a
    // typed violation naming both sides; an emission inside the contract
    // passes. `is_sequence` had never been audited before this.
    #[tokio::test]
    async fn test1957_stream_contract_audit_at_receipt() {
        use crate::bifaci::frame::FrameType;
        let rid = MessageId::new_uuid();
        let start_rid = rid.clone();
        let start = move |is_sequence: bool, unbounded: bool| {
            let mut frame = Frame::stream_start(
                start_rid.clone(),
                "out".to_string(),
                "media:".to_string(),
                Some(is_sequence),
            );
            if unbounded {
                frame.unbounded = Some(true);
            }
            assert_eq!(frame.frame_type, FrameType::StreamStart);
            frame
        };
        let run = |first: Frame, shape: OutputContract| {
            let rid = rid.clone();
            async move {
            let (tx, rx) = mpsc::unbounded_channel();
            tx.send(first).unwrap();
            tx.send(chunk(&rid, b"payload")).unwrap();
            tx.send(Frame::stream_end(rid.clone(), "out".to_string(), 1)).unwrap();
            tx.send(Frame::end_ok(rid.clone(), None)).unwrap();
            drop(tx);
            collect_terminal_output(
                rx,
                None,
                "cap:echo;effect=none",
                &contract("cap:echo;effect=none", shape),
                &"step_test".parse().unwrap(),
                None,
                None,
                None,
                None,
                None,
                None,
                &within(5),
                None,
                &declared_in("cap:echo;effect=none"),
            )
            .await
            }
        };

        // Unbounded from a non-streaming output.
        match run(start(false, true), SCALAR_CONTRACT).await {
            Err(StreamIoError::StreamContract {
                cap_urn,
                declared_is_sequence,
                declared_streaming,
                emitted_is_sequence,
                emitted_unbounded,
            }) => {
                assert_eq!(cap_urn, "cap:echo;effect=none");
                assert!(!declared_is_sequence && !declared_streaming);
                assert!(!emitted_is_sequence && emitted_unbounded);
            }
            other => panic!("expected StreamContract, got: {other:?}"),
        }

        // Sequence mode from an output declared scalar.
        match run(start(true, false), SCALAR_CONTRACT).await {
            Err(StreamIoError::StreamContract {
                emitted_is_sequence,
                emitted_unbounded,
                ..
            }) => {
                assert!(emitted_is_sequence && !emitted_unbounded);
            }
            other => panic!("expected StreamContract, got: {other:?}"),
        }

        // Inside the contract: a streaming sequence output emitting a bounded
        // sequence (a streaming output MAY be unbounded; this emission is
        // not, so the buffering collector may take it). An unbounded emission
        // under the same contract passes the audit too and is then refused by
        // the collector on L16 grounds — a different check, tested by
        // TEST8135.
        run(start(true, false), STREAMING_SEQUENCE_CONTRACT)
            .await
            .expect("an emission inside the declared contract passes");
    }

    // TEST8125: the incremental terminal consumer audits STREAM_START the
    // same way — a nonconformant emission surfaces as the first item error
    // and the stream yields nothing further.
    #[tokio::test]
    async fn test8125_effect_audit_rejects_nonconformant_incremental_emission() {
        let rid = MessageId::new_uuid();
        let (tx, rx) = mpsc::unbounded_channel();
        tx.send(Frame::stream_start(
            rid.clone(),
            "out".to_string(),
            "media:enc=utf8".to_string(),
            Some(false),
        ))
        .unwrap();
        tx.send(chunk(&rid, b"payload")).unwrap();
        tx.send(Frame::end_ok(rid.clone(), None)).unwrap();
        drop(tx);

        let mut terminal =
            TerminalOutput::new(rx, "cap:echo;effect=none", contract("cap:echo;effect=none", SCALAR_CONTRACT), &"step_test".parse().unwrap(), None, None, None, declared_in("cap:echo;effect=none"))
                .expect("cap:echo;effect=none builds a valid effect audit");
        let first = terminal
            .next_item()
            .await
            .expect("the audit failure is delivered as an item error");
        assert!(
            matches!(first, Err(StreamIoError::EffectContract { .. })),
            "expected EffectContract, got: {first:?}"
        );
        assert!(
            terminal.next_item().await.is_none(),
            "a failed audit terminates the stream"
        );
    }

    // TEST8135: an unbounded terminal without a persisted sink is refused by
    // the buffering collector (L16) — routed loudly to incremental
    // consumption, never buffered into unbounded memory and never an OOM.
    #[tokio::test]
    async fn test8135_unbounded_terminal_refused_without_writer() {
        let rid = MessageId::new_uuid();
        let (tx, rx) = mpsc::unbounded_channel();
        tx.send(Frame::stream_start_unbounded(
            rid.clone(),
            "out".to_string(),
            "media:enc=utf8".to_string(),
            Some(true),
        ))
        .unwrap();
        drop(tx);

        let err = collect_terminal_output(
            rx,
            None,
            TEXT_CAP,
            &contract(TEXT_CAP, STREAMING_SEQUENCE_CONTRACT),
            &"step_test".parse().unwrap(),
            None,
            None,
            None,
            None,
            None,
            None,
            &within(5),
            None,
            &declared_in(TEXT_CAP),
        )
        .await
        .expect_err("an unbounded terminal must not be buffered");
        assert!(
            err.to_string().contains("UNBOUNDED"),
            "the refusal names the cause: {err}"
        );
    }

    // TEST8145: SpoolWriter — the disk spool for an unbounded INTERMEDIATE at
    // a chain-split boundary. Sequence fragments append verbatim so the file
    // IS the RFC 8742 node_data form (items split across payloads included);
    // blob chunks are unwrapped to raw bytes; a second STREAM_START refuses.
    #[tokio::test]
    async fn test8145_spool_writer_spools_node_data_forms() {
        let dir = tempfile::tempdir().unwrap();

        // Sequence: two CBOR Bytes items, the second split across payloads.
        let mut item0 = Vec::new();
        ciborium::into_writer(&ciborium::Value::Bytes(b"win0".to_vec()), &mut item0).unwrap();
        let mut item1 = Vec::new();
        ciborium::into_writer(&ciborium::Value::Bytes(b"win1".to_vec()), &mut item1).unwrap();
        let mut sp = Box::new(super::SpoolWriter::new(dir.path().join("seq.spool")));
        assert!(!sp.engaged());
        sp.on_stream_start(Some(true), "media:record", None, None)
            .await
            .unwrap();
        assert!(sp.engaged());
        sp.on_chunk_payload(&item0, None).await.unwrap();
        let (a, b) = item1.split_at(2);
        sp.on_chunk_payload(a, None).await.unwrap();
        sp.on_chunk_payload(b, None).await.unwrap();
        sp.on_stream_end().await.unwrap();
        assert!(sp.is_sequence());
        let err = sp
            .on_stream_start(Some(true), "media:record", None, None)
            .await
            .expect_err("a chain sink is exactly one stream");
        assert!(err.to_string().contains("second STREAM_START"), "{err}");
        let path = sp.path().to_path_buf();
        let result = (sp as Box<dyn IncrementalWriter>).finish();
        assert!(result.is_sequence);
        let on_disk = std::fs::read(&path).unwrap();
        let expected: Vec<u8> = [item0.as_slice(), item1.as_slice()].concat();
        assert_eq!(on_disk, expected, "file is the concatenated CBOR sequence");
        let items = crate::orchestrator::cbor_util::split_cbor_sequence(&on_disk).unwrap();
        assert_eq!(items.len(), 2, "both items round-trip");

        // Blob: chunks are complete CBOR Bytes values; raw bytes append.
        let mut sp = Box::new(super::SpoolWriter::new(dir.path().join("blob.spool")));
        sp.on_stream_start(Some(false), "media:audio;ext=wav", None, None)
            .await
            .unwrap();
        let mut c0 = Vec::new();
        ciborium::into_writer(&ciborium::Value::Bytes(b"RIFF".to_vec()), &mut c0).unwrap();
        let mut c1 = Vec::new();
        ciborium::into_writer(&ciborium::Value::Bytes(b"data".to_vec()), &mut c1).unwrap();
        sp.on_chunk_payload(&c0, None).await.unwrap();
        sp.on_chunk_payload(&c1, None).await.unwrap();
        sp.on_stream_end().await.unwrap();
        let path = sp.path().to_path_buf();
        let result = (sp as Box<dyn IncrementalWriter>).finish();
        assert!(!result.is_sequence);
        assert_eq!(result.total_bytes, 8);
        assert_eq!(std::fs::read(&path).unwrap(), b"RIFFdata");
    }

    // TEST8147: the CBOR byte-string header used to stream a spooled BLOB
    // gather member as one split item — every length class encodes exactly
    // as a CBOR decoder expects, so the reassembled item decodes.
    #[test]
    fn test8147_cbor_bytes_header_encodes_every_length_class() {
        for len in [0u64, 1, 23, 24, 255, 256, 65_535, 65_536, 4_294_967_295, 4_294_967_296] {
            let header = super::cbor_bytes_header(len);
            // Decode the header + a truncated body via ciborium only for the
            // small classes (allocating 4GiB in a test is not a test).
            if len <= 65_536 {
                let mut value = header.clone();
                value.extend(std::iter::repeat(0xAB).take(len as usize));
                let decoded: ciborium::Value =
                    ciborium::de::from_reader(value.as_slice()).expect("header + body decodes");
                match decoded {
                    ciborium::Value::Bytes(b) => assert_eq!(b.len() as u64, len),
                    other => panic!("expected bytes, got {other:?}"),
                }
            } else {
                // Large classes: check the major type + length field shape.
                assert_eq!(header[0] & 0xE0, 0x40, "major type 2");
            }
        }
    }

    // TEST8146: an UNBOUNDED stream with no persist writer but a spool
    // available ENGAGES the spool instead of the L16 refusal — the mandatory
    // chain-split boundary streams to disk and the collect succeeds. This is
    // the mic → encode → transcribe → <same-cartridge cap> machine shape that
    // the refusal wrongly killed.
    #[tokio::test]
    async fn test8146_unbounded_intermediate_engages_spool() {
        let dir = tempfile::tempdir().unwrap();
        let rid = MessageId::new_uuid();
        let (tx, rx) = mpsc::unbounded_channel();
        tx.send(Frame::stream_start_unbounded(
            rid.clone(),
            "out".to_string(),
            "media:enc=utf8;record".to_string(),
            Some(true),
        ))
        .unwrap();
        let mut item = Vec::new();
        ciborium::into_writer(&ciborium::Value::Bytes(b"window-1".to_vec()), &mut item).unwrap();
        tx.send(chunk(&rid, &item)).unwrap();
        tx.send(Frame::stream_end(rid.clone(), "out".to_string(), 1))
            .unwrap();
        tx.send(Frame::end_ok(rid.clone(), None)).unwrap();
        drop(tx);

        let mut spool = super::SpoolWriter::new(dir.path().join("mid.spool"));
        let collected = collect_terminal_output(
            rx,
            None,
            TEXT_RECORD_CAP,
            &contract(TEXT_RECORD_CAP, STREAMING_SEQUENCE_CONTRACT),
            &"step_test".parse().unwrap(),
            None,
            None,
            None,
            None,
            None,
            Some(&mut spool as &mut dyn IncrementalWriter),
            &within(5),
            None,
            &declared_in(TEXT_RECORD_CAP),
        )
        .await
        .expect("the spool absorbs the unbounded intermediate");
        assert!(spool.engaged(), "STREAM_START-unbounded engages the spool");
        assert!(collected.bytes.is_empty(), "nothing buffers in memory");
        assert_eq!(collected.is_sequence, Some(true));
        let on_disk = std::fs::read(spool.path()).unwrap();
        assert_eq!(on_disk, item, "the item streamed to disk verbatim");
    }

    // TEST7022: The receiver delivers final progress exactly once, sourced from END terminal metadata, defaulting to 1.0 on a plain successful END.
    #[tokio::test]
    async fn test7022_final_progress_from_end_meta_default() {
        let rid = MessageId::new_uuid();
        let (tx, rx) = mpsc::unbounded_channel();
        tx.send(stream_start(&rid)).unwrap();
        tx.send(chunk(&rid, b"payload")).unwrap();
        tx.send(Frame::progress(rid.clone(), 0.5, "halfway"))
            .unwrap();
        tx.send(Frame::stream_end(rid.clone(), "out".to_string(), 1)).unwrap();
        tx.send(Frame::end_ok(rid.clone(), None)).unwrap();
        drop(tx);

        let cap = capture();
        let collected = collect_terminal_output(
            rx,
            Some(&cap.progress_fn),
            TEXT_CAP,
            &contract(TEXT_CAP, SCALAR_CONTRACT),
            &"step_test".parse().unwrap(),
            Some(&cap.log_fn),
            None,
            None,
            None,
            None,
            None,
            &within(5),
            None,
            &declared_in(TEXT_CAP),
        )
        .await
        .expect("clean END must succeed");
        assert_eq!(collected.bytes, b"payload");

        let events = cap.progress.lock().unwrap().clone();
        assert_eq!(events.len(), 2, "streamed 0.5 + terminal 1.0");
        assert_eq!(events[0].0, 0.5);
        assert_eq!(events[1].0, 1.0, "END without explicit progress reads 1.0");
        assert_eq!(
            events.iter().filter(|(p, _)| *p >= 1.0).count(),
            1,
            "final progress is delivered exactly once (L5)"
        );
    }

    // TEST7023: A handler-declared terminal status (progress + message) in END metadata reaches the progress callback as the final event.
    #[tokio::test]
    async fn test7023_final_progress_handler_override() {
        let rid = MessageId::new_uuid();
        let (tx, rx) = mpsc::unbounded_channel();
        tx.send(stream_start(&rid)).unwrap();
        tx.send(chunk(&rid, b"x")).unwrap();
        tx.send(Frame::stream_end(rid.clone(), "out".to_string(), 1)).unwrap();
        tx.send(Frame::end_ok_with(
            rid.clone(),
            None,
            Some(0.87),
            Some("partial corpus"),
        ))
        .unwrap();
        drop(tx);

        let cap = capture();
        collect_terminal_output(
            rx,
            Some(&cap.progress_fn),
            TEXT_CAP,
            &contract(TEXT_CAP, SCALAR_CONTRACT),
            &"step_test".parse().unwrap(),
            Some(&cap.log_fn),
            None,
            None,
            None,
            None,
            None,
            &within(5),
            None,
            &declared_in(TEXT_CAP),
        )
        .await
        .unwrap();

        let events = cap.progress.lock().unwrap().clone();
        let last = events.last().expect("terminal event must be delivered");
        assert!((last.0 - 0.87).abs() < 1e-6);
        assert_eq!(last.1, "partial corpus");
    }

    // TEST7024: Frames already queued behind END are drained before returning — LOG messages are delivered, and no post-terminal progress value can regress the final progress.
    #[tokio::test]
    async fn test7024_drain_after_end_delivers_logs_without_progress_regression() {
        let rid = MessageId::new_uuid();
        let (tx, rx) = mpsc::unbounded_channel();
        tx.send(stream_start(&rid)).unwrap();
        tx.send(chunk(&rid, b"data")).unwrap();
        tx.send(Frame::stream_end(rid.clone(), "out".to_string(), 1)).unwrap();
        tx.send(Frame::end_ok(rid.clone(), None)).unwrap();
        // Stragglers already queued when END is processed (the enqueue race):
        tx.send(Frame::log(
            rid.clone(),
            "info",
            crate::AttributionClass::Internal,
            "flushed-after-end",
            None,
        ))
        .unwrap();
        tx.send(Frame::progress(rid.clone(), 0.95, "stale keepalive"))
            .unwrap();
        drop(tx);

        let cap = capture();
        collect_terminal_output(
            rx,
            Some(&cap.progress_fn),
            TEXT_CAP,
            &contract(TEXT_CAP, SCALAR_CONTRACT),
            &"step_test".parse().unwrap(),
            Some(&cap.log_fn),
            None,
            None,
            None,
            None,
            None,
            &within(5),
            None,
            &declared_in(TEXT_CAP),
        )
        .await
        .expect("drain must not fail the request");

        // Drained LOG messages are delivered (not lost) ...
        let logs = cap.logs.lock().unwrap().clone();
        assert!(
            logs.iter().any(|(_, m)| m == "flushed-after-end"),
            "post-END queued LOG message must be delivered: {:?}",
            logs
        );
        assert!(
            !logs.iter().any(|(_, m)| m == "stale keepalive"),
            "progress frames are functional signals, never ordinary diagnostics: {:?}",
            logs
        );

        // ... but the progress CALLBACK sequence ends at the terminal 1.0 —
        // the stale 0.95 must not regress it.
        let events = cap.progress.lock().unwrap().clone();
        let last = events.last().unwrap();
        assert_eq!(
            last.0, 1.0,
            "final progress event is END's, not a straggler"
        );
        assert!(
            !events
                .iter()
                .any(|(p, m)| *p == 0.95 && m == "stale keepalive"),
            "post-terminal progress value must not reach the progress callback"
        );
    }

    // TEST7071: The incremental terminal consumer yields items BEFORE the stream has ended — required for unbounded output (L16) — and completes on an unbounded STREAM_END + END.
    #[tokio::test]
    async fn test7071_terminal_output_yields_before_stream_end() {
        let rid = MessageId::new_uuid();
        let (tx, rx) = mpsc::unbounded_channel();
        let mut terminal = TerminalOutput::new(rx, TEXT_CAP, contract(TEXT_CAP, STREAMING_SEQUENCE_CONTRACT), &"step_test".parse().unwrap(), None, None, None, declared_in(TEXT_CAP))
            .expect("the text cap builds a valid effect audit");

        // Announce an unbounded stream and one item — nothing has ended.
        let ss = Frame::stream_start_unbounded(
            rid.clone(),
            "out".to_string(),
            "media:enc=utf8".to_string(),
            Some(true),
        );
        tx.send(ss).unwrap();
        tx.send(chunk(&rid, b"first")).unwrap();

        let item = terminal
            .next_item()
            .await
            .expect("item must be yielded live")
            .expect("no error");
        assert_eq!(item.payload, b"first");
        assert!(terminal.is_unbounded());
        assert_eq!(terminal.is_sequence(), Some(true));

        // TEST7072 behavior folded in: STREAM_END without chunk_count + END
        // complete the unbounded stream cleanly.
        tx.send(Frame::stream_end_unbounded(rid.clone(), "out".to_string()))
            .unwrap();
        tx.send(Frame::end_ok(rid.clone(), None)).unwrap();
        drop(tx);
        assert!(
            terminal.next_item().await.is_none(),
            "END completes the request"
        );
        let (_meta, is_seq) = terminal.finish().await.expect("clean completion");
        assert_eq!(is_seq, Some(true));
    }

    // TEST7077: Per-item stream metadata arrives WITH its item through incremental delivery, not batched at the end.
    #[tokio::test]
    async fn test7077_per_item_meta_incremental() {
        let rid = MessageId::new_uuid();
        let (tx, rx) = mpsc::unbounded_channel();
        let mut terminal = TerminalOutput::new(rx, TEXT_CAP, contract(TEXT_CAP, SCALAR_CONTRACT), &"step_test".parse().unwrap(), None, None, None, declared_in(TEXT_CAP))
            .expect("the text cap builds a valid effect audit");

        tx.send(stream_start(&rid)).unwrap();

        let mut with_meta = chunk(&rid, b"item-0");
        let mut meta = StreamMeta::new();
        meta.insert(
            "title".to_string(),
            ciborium::Value::Text("page_0".to_string()),
        );
        with_meta.meta = Some(meta);
        tx.send(with_meta).unwrap();

        let item = terminal.next_item().await.unwrap().unwrap();
        assert_eq!(item.payload, b"item-0");
        let item_meta = item.meta.expect("meta must ride with its item");
        assert_eq!(
            item_meta.get("title"),
            Some(&ciborium::Value::Text("page_0".to_string()))
        );

        // A later item without meta yields None meta — no leakage between items.
        tx.send(chunk_of(&rid, "out", 1, b"item-1")).unwrap();
        let item = terminal.next_item().await.unwrap().unwrap();
        assert_eq!(item.payload, b"item-1");
        assert!(item.meta.is_none());

        tx.send(Frame::stream_end(rid.clone(), "out".to_string(), 2)).unwrap();
        tx.send(Frame::end_ok(rid, None)).unwrap();
        drop(tx);
        assert!(terminal.next_item().await.is_none());
    }

    /// A LOG frame of `rid` whose meta is exactly `entries`, for the fixtures
    /// that carry what no frame constructor writes (an absent or empty message).
    fn log_with_meta(rid: &MessageId, entries: &[(&str, ciborium::Value)]) -> Frame {
        let mut frame = Frame::new(FrameType::Log, rid.clone());
        frame.meta = Some(
            entries
                .iter()
                .map(|(key, value)| (key.to_string(), value.clone()))
                .collect(),
        );
        frame
    }

    /// A text CAP's response with `log` sent between its chunk and its end,
    /// read by both receivers: the collector, and the incremental reader with
    /// the same callbacks. Each receiver's result, and what reached the
    /// progress and log callbacks across both.
    async fn read_with_log(
        log: Frame,
    ) -> (
        Result<CollectedOutput, StreamIoError>,
        Result<Vec<TerminalItem>, StreamIoError>,
        Captured,
    ) {
        let rid = MessageId::new_uuid();
        let frames = |log: Frame| {
            let (tx, rx) = mpsc::unbounded_channel();
            for frame in [
                stream_start(&rid),
                chunk(&rid, b"payload"),
                log,
                Frame::stream_end(rid.clone(), "out".to_string(), 1),
                Frame::end_ok(rid.clone(), None),
            ] {
                tx.send(frame).unwrap();
            }
            rx
        };
        let cap = capture();
        let collected = collect_terminal_output(
            frames(log.clone()),
            Some(&cap.progress_fn),
            TEXT_CAP,
            &contract(TEXT_CAP, SCALAR_CONTRACT),
            &"step_test".parse().unwrap(),
            Some(&cap.log_fn),
            None,
            None,
            None,
            None,
            None,
            &within(5),
            None,
            &declared_in(TEXT_CAP),
        )
        .await;
        let mut reader = TerminalOutput::new(
            frames(log),
            TEXT_CAP,
            contract(TEXT_CAP, SCALAR_CONTRACT),
            &"step_test".parse().unwrap(),
            Some(Arc::clone(&cap.progress_fn)),
            Some(Arc::clone(&cap.log_fn)),
            None,
            declared_in(TEXT_CAP),
        )
        .unwrap();
        let mut items = Vec::new();
        let read = loop {
            match reader.next_item().await {
                Some(Ok(item)) => items.push(item),
                Some(Err(error)) => break Err(error),
                None => break Ok(items),
            }
        };
        (collected, read, cap)
    }

    fn protocol_detail<T>(result: Result<T, StreamIoError>) -> String {
        match result {
            Err(StreamIoError::Protocol(detail)) => detail,
            Err(other) => panic!("expected a protocol error, got {other}"),
            Ok(_) => panic!("expected a protocol error, the response was taken"),
        }
    }

    // TEST7390: a progress LOG may carry an empty message, or none: either is
    // taken as an empty message and moves the step's progress.
    #[tokio::test]
    async fn test7390_a_progress_log_may_carry_an_empty_message() {
        let rid = MessageId::new_uuid();
        let empty = Frame::progress(rid.clone(), 0.5, "");
        let absent = log_with_meta(
            &rid,
            &[
                ("level", ciborium::Value::Text("progress".into())),
                ("progress", ciborium::Value::Float(0.5)),
            ],
        );
        for (fixture, log) in [("empty", empty), ("absent", absent)] {
            let (collected, read, cap) = read_with_log(log).await;
            assert_eq!(
                collected.unwrap_or_else(|e| panic!("{fixture}: the collector refused: {e}")).bytes,
                b"payload"
            );
            let items = read.unwrap_or_else(|e| panic!("{fixture}: the reader refused: {e}"));
            assert_eq!(items.len(), 1, "{fixture}");
            assert_eq!(items[0].payload, b"payload", "{fixture}");
            let progress = cap.progress.lock().unwrap().clone();
            assert_eq!(
                progress.iter().filter(|event| **event == (0.5, String::new())).count(),
                2,
                "{fixture}: each receiver moves the step to 0.5 with an empty message: {progress:?}"
            );
            assert!(
                cap.logs.lock().unwrap().is_empty(),
                "{fixture}: progress is never a diagnostic"
            );
        }
    }

    // TEST7391: a progress LOG whose value is absent, NaN or outside [0, 1] is
    // refused, whatever its message, naming the value; nothing is clamped.
    #[tokio::test]
    async fn test7391_a_progress_log_needs_a_value_within_whole() {
        let rid = MessageId::new_uuid();
        for (value, named) in [
            (None, "`progress` value is absent"),
            (Some(f64::NAN), "`progress` value is NaN, outside [0, 1]"),
            (Some(1.7), "`progress` value is 1.7, outside [0, 1]"),
            (Some(-0.2), "`progress` value is -0.2, outside [0, 1]"),
        ] {
            for message in [Some("working"), Some(""), None] {
                let mut meta = vec![("level", ciborium::Value::Text("progress".into()))];
                if let Some(value) = value {
                    meta.push(("progress", ciborium::Value::Float(value)));
                }
                if let Some(message) = message {
                    meta.push(("message", ciborium::Value::Text(message.into())));
                }
                let (collected, read, cap) = read_with_log(log_with_meta(&rid, &meta)).await;
                for detail in [protocol_detail(collected), protocol_detail(read)] {
                    assert!(
                        detail.contains(TEXT_CAP) && detail.contains(named),
                        "{value:?} {message:?}: the refusal names the cap and the value: {detail}"
                    );
                }
                assert!(
                    cap.progress.lock().unwrap().is_empty(),
                    "{value:?} {message:?}: a refused progress LOG moves nothing"
                );
            }
        }
    }

    // TEST7392: a LOG other than progress must carry a non-empty message: one
    // with an empty message, or none, is refused.
    #[tokio::test]
    async fn test7392_a_diagnostic_log_needs_a_message() {
        let rid = MessageId::new_uuid();
        let class = (
            "attribution_class",
            ciborium::Value::Text(crate::AttributionClass::Internal.as_str().into()),
        );
        let level = ("level", ciborium::Value::Text("info".into()));
        let empty = log_with_meta(
            &rid,
            &[
                level.clone(),
                class.clone(),
                ("message", ciborium::Value::Text(String::new())),
            ],
        );
        let absent = log_with_meta(&rid, &[level, class]);
        for (fixture, log, named) in [
            ("empty", empty, "a LOG at level 'info' whose message is empty"),
            ("absent", absent, "a LOG at level 'info' with no text message"),
        ] {
            let (collected, read, cap) = read_with_log(log).await;
            for detail in [protocol_detail(collected), protocol_detail(read)] {
                assert!(detail.contains(named), "{fixture}: {detail}");
            }
            assert!(cap.logs.lock().unwrap().is_empty(), "{fixture}: nothing is logged");
        }
    }

    // TEST7393: a progress LOG carries no attribution, a LOG other than
    // progress carries no progress value, and every LOG has a non-empty
    // level: a LOG that breaks one is refused, naming the field.
    #[tokio::test]
    async fn test7393_a_log_is_refused_for_a_field_its_kind_does_not_carry() {
        let rid = MessageId::new_uuid();
        let text = |value: &str| ciborium::Value::Text(value.into());
        let progress = [
            ("level", text("progress")),
            ("progress", ciborium::Value::Float(0.5)),
            ("message", text("working")),
        ];
        let internal = crate::AttributionClass::Internal.as_str();
        let with = |base: &[(&'static str, ciborium::Value)], extra: (&'static str, ciborium::Value)| {
            let mut meta = base.to_vec();
            meta.push(extra);
            log_with_meta(&rid, &meta)
        };
        let diagnostic = [
            ("level", text("info")),
            ("message", text("careful")),
            ("attribution_class", text(internal)),
        ];
        for (fixture, log, named) in [
            (
                "progress with a class",
                with(&progress, ("attribution_class", text(internal))),
                "a progress LOG that carries `attribution_class`",
            ),
            (
                "progress with an argument",
                with(&progress, ("arg_urn", text("media:pdf"))),
                "a progress LOG that carries `arg_urn`",
            ),
            (
                "a diagnostic with a progress value",
                with(&diagnostic, ("progress", ciborium::Value::Float(0.5))),
                "a LOG at level 'info' that carries a `progress` value",
            ),
            (
                "a diagnostic with an empty argument",
                with(&diagnostic, ("arg_urn", text(""))),
                "a LOG at level 'info' with no valid attribution: diagnostic arg_urn must not be empty",
            ),
            (
                "a diagnostic with an unknown class",
                log_with_meta(
                    &rid,
                    &[
                        ("level", text("info")),
                        ("message", text("careful")),
                        ("attribution_class", text("nobody")),
                    ],
                ),
                "a LOG at level 'info' with no valid attribution: unknown attribution_class 'nobody'",
            ),
            (
                "an empty level",
                log_with_meta(
                    &rid,
                    &[
                        ("level", text("")),
                        ("message", text("careful")),
                        ("attribution_class", text(internal)),
                    ],
                ),
                "a LOG frame whose level is empty",
            ),
        ] {
            let (collected, read, cap) = read_with_log(log).await;
            for detail in [protocol_detail(collected), protocol_detail(read)] {
                assert!(detail.contains(named), "{fixture}: {detail}");
            }
            assert!(cap.logs.lock().unwrap().is_empty(), "{fixture}: nothing is logged");
            assert!(cap.progress.lock().unwrap().is_empty(), "{fixture}: nothing moves");
        }
        // And the same LOGs as they should be are taken.
        let (collected, read, cap) = read_with_log(log_with_meta(&rid, &diagnostic)).await;
        collected.expect("a well-formed diagnostic is taken");
        read.expect("a well-formed diagnostic is taken");
        assert_eq!(cap.logs.lock().unwrap().len(), 2, "each receiver logs it");
    }
}
