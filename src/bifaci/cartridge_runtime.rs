//! Cartridge Runtime - Unified I/O handling for cartridge binaries
//!
//! The CartridgeRuntime provides a unified interface for cartridge binaries to handle
//! cap invocations. Cartridges register handlers for caps they provide, and the
//! runtime handles all I/O mechanics:
//!
//! - **Automatic mode detection**: CLI mode vs Cartridge CBOR mode
//! - CBOR frame encoding/decoding (Cartridge mode)
//! - CLI argument parsing from cap definitions (CLI mode)
//! - Handler routing by cap URN
//! - Real-time streaming response support
//! - HELLO handshake for limit negotiation
//! - **Multiplexed concurrent request handling**
//!
//! # Invocation Modes
//!
//! - **No CLI arguments**: Cartridge CBOR mode - HELLO handshake, REQ/RES frames via stdin/stdout
//! - **Any CLI arguments**: CLI mode - parse args based on cap definitions
//!
//! # Example
//!
//! ```ignore
//! use capdag::CartridgeRuntime;
//!
//! fn main() {
//!     let manifest = build_manifest(); // Your manifest with caps
//!     let mut runtime = CartridgeRuntime::new(manifest);
//!
//!     runtime.register::<MyRequest, _>("cap:my-op;...", |request, output, peer| {
//!         output.log("info", capdag::AttributionClass::Internal, "Starting work...");
//!         output.emit_cbor(&ciborium::Value::Bytes(b"result".to_vec()))?;
//!         Ok(())
//!     });
//!
//!     // runtime.run() automatically detects CLI vs Cartridge CBOR mode
//!     runtime.run().unwrap();
//! }
//! ```

use crate::bifaci::frame::{
    CancelReason, FlowKey, Frame, FrameType, Limits, LogRecord, MessageId, SeqAssigner,
};
use crate::bifaci::io::{handshake_accept, CborError, FrameReader, FrameWriter};
use crate::bifaci::manifest::CapManifest;
use crate::cap::caller::CapArgumentValue;
use crate::cap::definition::{ArgSource, Cap, CapArg};
use crate::standard::caps::{CAP_ADAPTER_SELECTION, CAP_DISCARD, CAP_IDENTITY};
use crate::urn::cap_urn::{CapUrn, CapUrnError};
use crate::urn::media_urn::MediaUrn;
use async_trait::async_trait;
// crossbeam is used for demux_multi_stream (bridging sync stdin reads to async handlers)
use ops_rs::{DryContext, Op, OpError, OpMetadata, OpResult, WetContext};
use crate::bifaci::policy::{HostPolicy, LivePolicy, NetworkAccess, NetworkPolicy};
use std::collections::{BTreeMap, HashMap};
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::task::JoinHandle;

/// How long a cartridge whose host has gone (its stdin closed, or the host's
/// process ended) waits for its cancelled handlers to return before it exits
/// (docs 13.1, "When the host goes").
pub const HOST_GONE_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// Errors that can occur in the cartridge runtime
#[derive(Debug, thiserror::Error)]
pub enum RuntimeError {
    #[error("CBOR error: {0}")]
    Cbor(#[from] CborError),

    #[error("I/O error: {0}")]
    Io(#[from] io::Error),

    #[error("No handler registered for cap: {0}")]
    NoHandler(String),

    #[error("Handler error: {0}")]
    Handler(String),

    /// A handler asked for an output the cap it serves does not declare
    /// (`Request::output_for`). A defect in the cartridge: the definition and
    /// the handler disagree about what the cap produces.
    #[error("Cap '{cap_urn}' declares no output '{output}'")]
    UnknownOutput { cap_urn: String, output: String },

    /// A handler failure carrying its FULL identity: the machine-readable
    /// code the cartridge's typed error declares (`error_code()`), the
    /// failure class it declares (`attribution_class()` — whose problem it is),
    /// and the human message. This is what handler shims construct from
    /// typed errors instead of folding the code into message text; the ERR
    /// frame carries all three fields to the engine. Untyped failures stay
    /// `Handler(String)` and classify as Internal at the frame boundary.
    #[error("{code}: {message}")]
    Classified {
        code: String,
        class: crate::failure::AttributionClass,
        message: String,
        /// Media URN of the ARGUMENT the failure is attributed to, declared
        /// by the emit source when — and only when — the failure is about one
        /// argument (a malformed prompt, an oversized image). `None` means
        /// "not about one argument"; no layer ever infers it downstream
        /// (docs/failure-taxonomy.md).
        arg_urn: Option<String>,
        /// What a person does next, when the emit source can say: the
        /// command that brings what is missing. Carried to the ERR frame's
        /// `hint` and from there to whoever shows the failure.
        hint: Option<String>,
    },

    #[error("Cap URN parse error: {0}")]
    CapUrn(String),

    /// The cartridge's log could not be set up: the level its host named is
    /// no level, or the process already had a tracing subscriber. The
    /// cartridge stops before its handshake.
    #[error("{0}")]
    Logging(String),

    /// The host's process id ([`crate::bifaci::host_watch::HOST_PID_ENV`])
    /// names no process id, or the watch of it could not start. The
    /// cartridge stops before its handshake.
    #[error("{0}")]
    HostWatch(String),

    #[error("Deserialization error: {0}")]
    Deserialize(String),

    #[error("Serialization error: {0}")]
    Serialize(String),

    #[error("Peer request error: {0}")]
    PeerRequest(String),

    #[error("Peer response error: {0}")]
    PeerResponse(String),

    #[error("CLI error: {0}")]
    Cli(String),

    #[error("Missing required argument: {0}")]
    MissingArgument(String),

    #[error("Unknown subcommand: {0}")]
    UnknownSubcommand(String),

    #[error("Manifest error: {0}")]
    Manifest(String),

    #[error("Corrupted data: {0}")]
    CorruptedData(String),

    #[error("Protocol error: {0}")]
    Protocol(String),

    #[error("Stream error: {0}")]
    Stream(#[from] StreamError),
}

impl RuntimeError {
    /// The failure class this error DECLARES (docs/failure-taxonomy.md).
    /// `Classified` carries its origin's declaration; a remote peer error
    /// carries the class the PEER's frame declared; everything else is
    /// `Internal` — unclassified means "ours", never a guess.
    pub fn attribution_class(&self) -> crate::failure::AttributionClass {
        match self {
            RuntimeError::Classified { class, .. } => *class,
            RuntimeError::Stream(StreamError::RemoteError { class, .. }) => *class,
            _ => crate::failure::AttributionClass::Internal,
        }
    }

    /// The machine-readable code declared at the emit source, when carried.
    pub fn failure_code(&self) -> Option<&str> {
        match self {
            RuntimeError::Classified { code, .. } => Some(code),
            RuntimeError::Stream(StreamError::RemoteError { code, .. }) => Some(code),
            _ => None,
        }
    }

    /// Media URN of the argument the failure is attributed to, when the
    /// emit source declared one. A remote peer error carries the peer
    /// frame's own attribution. `None` everywhere else — never a guess.
    pub fn failure_arg_urn(&self) -> Option<&str> {
        match self {
            RuntimeError::Classified { arg_urn, .. } => arg_urn.as_deref(),
            RuntimeError::Stream(StreamError::RemoteError { arg_urn, .. }) => arg_urn.as_deref(),
            _ => None,
        }
    }

    /// What a person does next, when the emit source said — or, for a peer's
    /// error forwarded unchanged, when the peer's ERR said. `None` everywhere
    /// else — never a guess.
    pub fn failure_hint(&self) -> Option<&str> {
        match self {
            RuntimeError::Classified { hint, .. } => hint.as_deref(),
            RuntimeError::Stream(StreamError::RemoteError { hint, .. }) => hint.as_deref(),
            _ => None,
        }
    }

    /// The LEAF human reason — the origin's own message for classified
    /// failures, a handler's own message for its unclassified failure, the
    /// Display text otherwise.
    pub fn failure_reason(&self) -> String {
        match self {
            RuntimeError::Classified { message, .. } => message.clone(),
            RuntimeError::Stream(StreamError::RemoteError { message, .. }) => message.clone(),
            RuntimeError::Handler(message) => message.clone(),
            other => other.to_string(),
        }
    }

    /// This failure, as the failure of the handler it happened in, with
    /// `context` saying what the handler was doing. A classified failure — a
    /// peer's ERR among them — keeps its identity: the handler fails with its
    /// code, class, message and argument, and `context` with the failure's own
    /// text is the chain, which the runtime says under `-v` only. Any other is
    /// the handler's own failure, said with its context.
    pub fn wrapped(self, context: impl std::fmt::Display) -> ops_rs::OpError {
        match self.failure_code() {
            Some(code) => ops_rs::OpError::WrappedClassified {
                chain: format!("{context}: {self}"),
                code: code.to_string(),
                class: self.attribution_class(),
                reason: self.failure_reason(),
                arg_urn: self.failure_arg_urn().map(str::to_string),
                hint: self.failure_hint().map(str::to_string),
            },
            None => ops_rs::OpError::ExecutionFailed(format!("{context}: {}", self.failure_reason())),
        }
    }

    /// Construct a classified handler failure — the cartridge-author entry
    /// point for typed errors: `code` from `error_code()`, `class` from
    /// `attribution_class()`, `message` for humans. No argument attribution;
    /// chain [`RuntimeError::with_arg_urn`] when the failure IS about one
    /// argument.
    pub fn classified(
        code: impl Into<String>,
        class: crate::failure::AttributionClass,
        message: impl Into<String>,
    ) -> Self {
        RuntimeError::Classified {
            code: code.into(),
            class,
            message: message.into(),
            arg_urn: None,
            hint: None,
        }
    }

    /// Attribute a classified failure to the argument with the given media
    /// URN — the emit-source declaration that this failure is about ONE
    /// argument. Only classified variants carry the attribution channel;
    /// calling this on any other variant is a contract violation and panics
    /// (attribution without classification cannot reach the wire).
    pub fn with_arg_urn(mut self, urn: impl Into<String>) -> Self {
        match &mut self {
            RuntimeError::Classified { arg_urn, .. } => *arg_urn = Some(urn.into()),
            other => panic!(
                "with_arg_urn on unclassified RuntimeError::{:?} — attribute at a classified emit source only",
                other
            ),
        }
        self
    }

    /// Say what a person does next about a classified failure — the command
    /// that brings what is missing. Only classified variants carry a hint;
    /// calling this on any other variant is a contract violation and panics
    /// (a hint without a classification cannot reach the wire).
    pub fn with_hint(mut self, text: impl Into<String>) -> Self {
        match &mut self {
            RuntimeError::Classified { hint, .. } => *hint = Some(text.into()),
            other => panic!(
                "with_hint on unclassified RuntimeError::{:?} — give a hint at a classified emit source only",
                other
            ),
        }
        self
    }
}

/// The handler-side Runtime→Op boundary, used by every cartridge's op
/// wrappers: a classified runtime error crosses into the op layer with its
/// declared identity intact (docs/failure-taxonomy.md); an unclassified one
/// stays a plain execution failure.
impl From<RuntimeError> for ops_rs::OpError {
    fn from(e: RuntimeError) -> Self {
        match e.failure_code() {
            Some(code) => ops_rs::OpError::Classified {
                code: code.to_string(),
                class: e.attribution_class(),
                message: e.failure_reason(),
                arg_urn: e.failure_arg_urn().map(str::to_string),
                hint: e.failure_hint().map(str::to_string),
            },
            None => ops_rs::OpError::ExecutionFailed(e.failure_reason()),
        }
    }
}

#[cfg(unix)]
type HandshakeStdout = tokio::net::unix::pipe::Sender;

#[cfg(windows)]
type HandshakeStdout = tokio::fs::File;

struct CborStdout {
    handshake_stdout: HandshakeStdout,
    frame_stdout: FrameStdout,
}

#[cfg(unix)]
struct FrameStdout {
    safe_fd: std::os::fd::RawFd,
}

#[cfg(windows)]
struct FrameStdout {
    file: std::fs::File,
}

#[cfg(unix)]
fn prepare_cbor_stdout() -> io::Result<CborStdout> {
    use std::os::fd::{FromRawFd, OwnedFd};

    let safe_fd = unsafe { libc::dup(libc::STDOUT_FILENO) };
    if safe_fd < 0 {
        return Err(io::Error::last_os_error());
    }

    let redirect_rc = unsafe { libc::dup2(libc::STDERR_FILENO, libc::STDOUT_FILENO) };
    if redirect_rc < 0 {
        let err = io::Error::last_os_error();
        unsafe {
            libc::close(safe_fd);
        }
        return Err(err);
    }

    let handshake_fd = unsafe { libc::dup(safe_fd) };
    if handshake_fd < 0 {
        let err = io::Error::last_os_error();
        unsafe {
            libc::close(safe_fd);
        }
        return Err(err);
    }

    let handshake_stdout = tokio::net::unix::pipe::Sender::from_owned_fd(unsafe {
        OwnedFd::from_raw_fd(handshake_fd)
    })?;

    Ok(CborStdout {
        handshake_stdout,
        frame_stdout: FrameStdout { safe_fd },
    })
}

#[cfg(windows)]
fn prepare_cbor_stdout() -> io::Result<CborStdout> {
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::Foundation::{
        DuplicateHandle, DUPLICATE_SAME_ACCESS, HANDLE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::System::Console::{
        GetStdHandle, SetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    fn invalid_handle(handle: HANDLE) -> bool {
        handle.is_null() || handle == INVALID_HANDLE_VALUE
    }

    fn duplicate_handle(handle: HANDLE) -> io::Result<HANDLE> {
        let current_process = unsafe { GetCurrentProcess() };
        let mut duplicated: HANDLE = std::ptr::null_mut();
        let ok = unsafe {
            DuplicateHandle(
                current_process,
                handle,
                current_process,
                &mut duplicated,
                0,
                0,
                DUPLICATE_SAME_ACCESS,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(duplicated)
    }

    let stdout = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
    if invalid_handle(stdout) {
        return Err(io::Error::last_os_error());
    }
    let stderr = unsafe { GetStdHandle(STD_ERROR_HANDLE) };
    if invalid_handle(stderr) {
        return Err(io::Error::last_os_error());
    }

    let frame_handle = duplicate_handle(stdout)?;
    let handshake_handle = duplicate_handle(stdout)?;
    let redirected_stdout = duplicate_handle(stderr)?;
    if unsafe { SetStdHandle(STD_OUTPUT_HANDLE, redirected_stdout) } == 0 {
        return Err(io::Error::last_os_error());
    }

    let handshake_file = unsafe { std::fs::File::from_raw_handle(handshake_handle.cast()) };
    let frame_file = unsafe { std::fs::File::from_raw_handle(frame_handle.cast()) };

    Ok(CborStdout {
        handshake_stdout: tokio::fs::File::from_std(handshake_file),
        frame_stdout: FrameStdout { file: frame_file },
    })
}

#[cfg(unix)]
impl FrameStdout {
    fn into_file(self) -> io::Result<std::fs::File> {
        use std::os::fd::FromRawFd;

        let flags = unsafe { libc::fcntl(self.safe_fd, libc::F_GETFL) };
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        if flags & libc::O_NONBLOCK != 0 {
            let rc = unsafe { libc::fcntl(self.safe_fd, libc::F_SETFL, flags & !libc::O_NONBLOCK) };
            if rc < 0 {
                return Err(io::Error::last_os_error());
            }
        }

        Ok(unsafe { std::fs::File::from_raw_fd(self.safe_fd) })
    }
}

#[cfg(windows)]
impl FrameStdout {
    fn into_file(self) -> io::Result<std::fs::File> {
        Ok(self.file)
    }
}

// =============================================================================
// STREAM ABSTRACTIONS — hide the frame protocol from handlers
// =============================================================================

/// Per-stream or per-item metadata carried on frames.
///
/// In non-sequence mode, set once on STREAM_START — describes the whole stream.
/// In sequence mode, set per-item on CHUNK frames — describes each item.
pub type StreamMeta = BTreeMap<String, ciborium::Value>;

/// Errors that can occur during stream operations.
#[derive(Debug, Clone, thiserror::Error)]
pub enum StreamError {
    /// The peer's ERR frame, kept STRUCTURAL: its machine-readable code, the
    /// failure class the peer's frame declared (docs/failure-taxonomy.md),
    /// its message, and the peer's argument attribution when its frame
    /// carried one, and its hint when it gave one — never folded into prose.
    /// A handler that cannot go on without the peer's answer returns this
    /// error as it came (`?`), so its own ERR is the peer's.
    #[error("Remote error [{code}]: {message}")]
    RemoteError {
        code: String,
        class: crate::failure::AttributionClass,
        message: String,
        arg_urn: Option<String>,
        hint: Option<String>,
    },

    #[error("Stream closed")]
    Closed,

    /// Frames stopped before their END: a request's input, closed by the
    /// runtime because the request was cancelled or the connection ended, or
    /// a peer's response, cut short the same way. Every stream still open
    /// errors with this — a stream cut short never looks like one that
    /// finished, so a handler cannot answer with whatever part had arrived.
    #[error("the frames stopped before their END: the request was cancelled or its connection closed")]
    Abandoned,

    #[error("CBOR decode error: {0}")]
    Decode(String),

    #[error("I/O error: {0}")]
    Io(String),

    #[error("Protocol error: {0}")]
    Protocol(String),
}

impl StreamError {
    /// This failure of a peer call, as the failure of the handler that made
    /// the call, with `context` saying what the call was for. A peer's ERR
    /// keeps its identity, so the handler fails as the peer did
    /// ([`RuntimeError::wrapped`]); any other stream failure is the
    /// handler's own.
    pub fn wrapped(self, context: impl std::fmt::Display) -> ops_rs::OpError {
        match self {
            StreamError::RemoteError { code, class, message, arg_urn, hint } => ops_rs::OpError::WrappedClassified {
                chain: format!("{context}: Remote error [{code}]: {message}"),
                code,
                class,
                reason: message,
                arg_urn,
                hint,
            },
            other => ops_rs::OpError::ExecutionFailed(format!("{context}: {other}")),
        }
    }
}

/// A peer's ERR frame as the structural error it is, or what is wrong with
/// the frame.
fn remote_error(frame: &Frame) -> Result<StreamError, String> {
    let code = frame
        .error_code()
        .ok_or_else(|| "ERR frame missing required text code".to_string())?
        .to_string();
    let message = frame
        .error_message()
        .ok_or_else(|| "ERR frame missing required text message".to_string())?
        .to_string();
    let class = frame.attribution_class()?;
    let arg_urn = frame.attribution_arg_urn()?.map(str::to_string);
    let hint = frame.error_hint()?.map(str::to_string);
    Ok(StreamError::RemoteError { code, class, message, arg_urn, hint })
}

/// Allows sending frames directly through the output channel.
/// Internal to the runtime — handlers never see this.
pub trait FrameSender: Send + Sync {
    fn send(&self, frame: &Frame) -> Result<(), RuntimeError>;
}

/// A single input stream — yields decoded CBOR values from CHUNK frames.
/// Handler never sees Frame, STREAM_START, STREAM_END, checksum, seq, or index.
///
/// This is an async stream. Use `recv()` to get the next value with metadata,
/// or `recv_data()` / `collect_*` methods if you only need the data.
///
/// Metadata semantics depend on mode:
/// - Non-sequence: `stream_meta()` returns the STREAM_START metadata (whole-stream).
/// - Sequence: `recv()` delivers per-item metadata from CHUNK frames.
pub struct InputStream {
    media_urn: String,
    stream_meta: Option<StreamMeta>,
    rx: InputRx,
    /// Whether the sender declared this stream unbounded (no length promise).
    /// Buffering collectors refuse unbounded streams (L16).
    unbounded: bool,
    /// Grant emitter: consuming chunks replenishes the sender's window (L10).
    /// None = uncredited context (in-process host, tests).
    grants: Option<InputGrantEmitter>,
}

/// The delivery channel behind an `InputStream`. Wire-fed streams use an
/// unbounded channel (backpressure is the wire credit window, L10);
/// runtime-resolved LIVE FEEDS use a BOUNDED channel — the op-side stage of
/// the live backpressure chain (12.5 §Overrun): a lagging consumer fills
/// this channel, which blocks the feed's feeder, which fills the capture
/// ring, which applies the overrun policy at the capture edge.
pub(crate) enum InputRx {
    Unbounded(
        tokio::sync::mpsc::UnboundedReceiver<
            Result<(ciborium::Value, Option<StreamMeta>), StreamError>,
        >,
    ),
    Bounded(
        tokio::sync::mpsc::Receiver<
            Result<(ciborium::Value, Option<StreamMeta>), StreamError>,
        >,
    ),
}

impl InputRx {
    fn try_recv(
        &mut self,
    ) -> Result<
        Result<(ciborium::Value, Option<StreamMeta>), StreamError>,
        tokio::sync::mpsc::error::TryRecvError,
    > {
        match self {
            InputRx::Unbounded(rx) => rx.try_recv(),
            InputRx::Bounded(rx) => rx.try_recv(),
        }
    }

    async fn recv(
        &mut self,
    ) -> Option<Result<(ciborium::Value, Option<StreamMeta>), StreamError>> {
        match self {
            InputRx::Unbounded(rx) => rx.recv().await,
            InputRx::Bounded(rx) => rx.recv().await,
        }
    }
}

/// Emits CREDIT grants for one input stream as the handler consumes it (L10).
///
/// When a grant is due, and for how much, is the stream's [`CreditWindow`] —
/// the model's decision. This puts the grant on the wire.
pub(crate) struct InputGrantEmitter {
    sender: Arc<dyn FrameSender>,
    rid: MessageId,
    xid: Option<MessageId>,
    /// Some = grant a specific stream; None = grant the request's sole stream
    /// (single-stream peer responses).
    stream_id: Option<String>,
    /// Which side's stream these grants credit (routing discriminator, L11):
    /// Request for handler-input consumption, Response for peer-response
    /// consumption.
    direction: crate::bifaci::frame::CreditDirection,
    /// The stream's window, shared with whatever sees its chunks arrive: a
    /// grant extends the window arriving chunks are checked against.
    window: Arc<crate::bifaci::credit::CreditWindow>,
}

impl InputGrantEmitter {
    /// Record one consumed chunk; emit the batched CREDIT grant when one is due.
    fn consumed(&mut self) {
        if let Some(grant) = self.window.consumed() {
            self.send(grant);
        }
    }

    /// A second emitter over the SAME window, for the demux to credit the
    /// frames that only continue a sequence item (see [`Self::continued`]).
    fn fragment_sibling(&self) -> InputGrantEmitter {
        InputGrantEmitter {
            sender: Arc::clone(&self.sender),
            rid: self.rid.clone(),
            xid: self.xid.clone(),
            stream_id: self.stream_id.clone(),
            direction: self.direction,
            window: Arc::clone(&self.window),
        }
    }

    /// A frame that only continues an item already begun arrived: grant it
    /// back at once. Immediate granting is load-bearing: the demux only runs
    /// when frames arrive, so a held grant while the producer is stalled on
    /// exactly that credit would deadlock the stream mid-item (L10 has no
    /// other flush point inside the demux).
    fn continued(&mut self) {
        let grant = self.window.continued();
        self.send(grant);
    }

    /// Emit any pending (sub-batch) grant immediately.
    ///
    /// Deadlock-freedom rule (L10): a receiver MUST flush pending grants
    /// before blocking on an empty input. Batching is a latency optimization
    /// negotiated per link — the sender's window may come from a DIFFERENT
    /// link's negotiation, so a sender can legally stall below this
    /// receiver's batch threshold. Flushing at the block point guarantees
    /// progress under any window/batch mismatch.
    fn flush(&mut self) {
        if let Some(grant) = self.window.flush() {
            self.send(grant);
        }
    }

    fn send(&self, grant: u64) {
        let mut frame =
            Frame::credit(self.rid.clone(), self.stream_id.clone(), grant, self.direction);
        frame.routing_id = self.xid.clone();
        // A failed grant send means the runtime is shutting down; the
        // sender-side gate will be closed by the terminal path (counted
        // at the ChannelFrameSender).
        let _ = self.sender.send(&frame);
    }
}

/// Everything the demux needs to credit a request's input streams:
/// grant plumbing for the handler side and per-stream violation windows.
pub(crate) struct InputCreditContext {
    pub(crate) sender: Arc<dyn FrameSender>,
    pub(crate) rid: MessageId,
    pub(crate) xid: Option<MessageId>,
    pub(crate) initial_credit: u64,
}

impl InputStream {
    /// Media URN of this stream (from STREAM_START).
    pub fn media_urn(&self) -> &str {
        &self.media_urn
    }

    /// Stream-level metadata from STREAM_START (non-sequence mode).
    pub fn stream_meta(&self) -> Option<&StreamMeta> {
        self.stream_meta.as_ref()
    }

    /// Whether the sender declared this stream unbounded — no length promise;
    /// consume incrementally with `recv()`, never with the `collect_*`
    /// buffering helpers (L16).
    pub fn is_unbounded(&self) -> bool {
        self.unbounded
    }

    /// Receive the next CBOR value with per-item metadata from this stream.
    /// Returns None when the stream ends.
    ///
    /// Consumption replenishes the sender's flow-control window (L10) — a
    /// slow handler naturally throttles the producer.
    pub async fn recv(
        &mut self,
    ) -> Option<Result<(ciborium::Value, Option<StreamMeta>), StreamError>> {
        let item = match self.rx.try_recv() {
            Ok(item) => Some(item),
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => None,
            Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                // About to block: flush pending grants first (L10 deadlock-
                // freedom rule) — the producer may be stalled waiting for
                // exactly this credit.
                if let Some(grants) = self.grants.as_mut() {
                    grants.flush();
                }
                self.rx.recv().await
            }
        };
        if let (Some(Ok(_)), Some(grants)) = (&item, self.grants.as_mut()) {
            grants.consumed();
        }
        item
    }

    /// Refuse buffering on unbounded streams (L16) — buffering an unbounded
    /// stream is unbounded memory; the failure must be explicit, not an OOM.
    fn check_bounded(&self, method: &str) -> Result<(), StreamError> {
        if self.unbounded {
            return Err(StreamError::Protocol(format!(
                "{} refused: stream is unbounded (no length promise) — consume incrementally with recv() (L16)",
                method
            )));
        }
        Ok(())
    }

    /// Receive the next CBOR value, discarding any per-item metadata.
    /// Convenience for handlers that don't use metadata.
    pub async fn recv_data(&mut self) -> Option<Result<ciborium::Value, StreamError>> {
        match self.rx.recv().await {
            Some(Ok((value, _meta))) => Some(Ok(value)),
            Some(Err(e)) => Some(Err(e)),
            None => None,
        }
    }

    /// Collect each chunk as a separate item with its metadata.
    /// For sequence streams (is_sequence=true), each chunk is one item.
    /// Returns a Vec of (raw_bytes, optional_per_item_meta).
    pub async fn collect_items(
        mut self,
    ) -> Result<Vec<(Vec<u8>, Option<StreamMeta>)>, StreamError> {
        self.check_bounded("collect_items")?;
        let mut items = Vec::new();
        while let Some(item) = self.recv().await {
            let (value, meta) = item?;
            let bytes = match value {
                ciborium::Value::Bytes(b) => b,
                ciborium::Value::Text(s) => s.into_bytes(),
                other => {
                    let mut buf = Vec::new();
                    ciborium::into_writer(&other, &mut buf).map_err(|e| {
                        StreamError::Decode(format!("Failed to encode CBOR: {}", e))
                    })?;
                    buf
                }
            };
            items.push((bytes, meta));
        }
        Ok(items)
    }

    /// Collect all chunks into a single byte vector.
    /// Extracts inner bytes from Value::Bytes/Text and concatenates.
    /// Per-item metadata is discarded.
    ///
    /// Fails hard on streams declared unbounded (L16) — there is no finite
    /// buffer for a stream with no length promise.
    pub async fn collect_bytes(mut self) -> Result<Vec<u8>, StreamError> {
        self.check_bounded("collect_bytes")?;
        let mut result = Vec::new();
        while let Some(item) = self.recv().await {
            let (value, _meta) = item?;
            match value {
                ciborium::Value::Bytes(b) => result.extend(b),
                ciborium::Value::Text(s) => result.extend(s.into_bytes()),
                other => {
                    // For non-byte types, CBOR-encode them
                    let mut buf = Vec::new();
                    ciborium::into_writer(&other, &mut buf).map_err(|e| {
                        StreamError::Decode(format!("Failed to encode CBOR: {}", e))
                    })?;
                    result.extend(buf);
                }
            }
        }
        Ok(result)
    }

    /// Collect a single CBOR value (expects exactly one chunk).
    /// Per-item metadata is discarded.
    pub async fn collect_value(mut self) -> Result<ciborium::Value, StreamError> {
        self.check_bounded("collect_value")?;
        match self.recv().await {
            Some(Ok((value, _meta))) => Ok(value),
            Some(Err(e)) => Err(e),
            None => Err(StreamError::Closed),
        }
    }
}

/// A single item from a peer response — either decoded data or a LOG frame.
///
/// `PeerResponse::recv()` yields these interleaved in arrival order. Handlers
/// match on each variant to decide how to react (e.g., forward progress, accumulate data).
pub enum PeerResponseItem {
    /// A decoded CBOR data chunk of the peer's MAIN output, with optional per-chunk metadata.
    Data(Result<ciborium::Value, StreamError>, Option<StreamMeta>),
    /// A decoded CBOR data chunk of another output the peer's cap declares,
    /// tagged with that output's media URN as its stream named it. A caller
    /// that wants only the cap's answer ignores these.
    Output {
        output: String,
        item: Result<ciborium::Value, StreamError>,
        meta: Option<StreamMeta>,
    },
    /// A LOG frame from the peer (progress, status messages, etc.).
    Log(Frame),
}

/// One response stream's consumption grants, shared between the demux that
/// sees its chunks arrive and the caller that consumes its items.
type SharedGrants = Arc<Mutex<InputGrantEmitter>>;

/// Response from a peer call — yields both data items and LOG frames from a single receiver.
///
/// The handler drains this with `recv()` and reacts to each `PeerResponseItem` as it arrives.
/// LOG frames are delivered in real-time as they arrive (not buffered until data starts).
/// Collection helpers fail if a LOG frame is present because silently dropping
/// source diagnostics would violate the protocol's attribution contract. Callers
/// that accept peer diagnostics must drain `recv()` or use a forwarding helper.
pub struct PeerResponse {
    /// Each item with the grants of the stream it came on. `None` for a LOG
    /// item and in an uncredited context (in-process host, synthetic test
    /// responses).
    rx: tokio::sync::mpsc::UnboundedReceiver<(PeerResponseItem, Option<SharedGrants>)>,
    /// Consumption grants for the responding peer's output windows (L10/L14),
    /// one per response stream seen so far.
    grants: Vec<SharedGrants>,
}

impl PeerResponse {
    /// Receive the next item (data or LOG) from the peer response.
    /// Returns None when the stream ends.
    ///
    /// Data consumption replenishes the responding peer's output window —
    /// a slow consumer naturally throttles the producer (L10).
    pub async fn recv(&mut self) -> Option<PeerResponseItem> {
        let next = match self.rx.try_recv() {
            Ok(item) => Some(item),
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => None,
            Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                // Flush pending grants before blocking (L10) — the responding
                // peer may be stalled on exactly this credit, on any of its
                // streams.
                for grants in &self.grants {
                    grants.lock().unwrap_or_else(|e| e.into_inner()).flush();
                }
                self.rx.recv().await
            }
        };
        let (item, grants) = next?;
        if let Some(grants) = grants {
            if !self.grants.iter().any(|known| Arc::ptr_eq(known, &grants)) {
                self.grants.push(Arc::clone(&grants));
            }
            // An item of any output was consumed from its stream: that
            // stream's window is what is replenished.
            let consumed = matches!(
                item,
                PeerResponseItem::Data(Ok(_), _) | PeerResponseItem::Output { item: Ok(_), .. }
            );
            if consumed {
                grants.lock().unwrap_or_else(|e| e.into_inner()).consumed();
            }
        }
        Some(item)
    }

    /// Construct a `PeerResponse` from a fixed byte payload, for use by
    /// stubbed peer invokers in tests. Yields exactly one `Data(Text)`
    /// item carrying `bytes` interpreted as UTF-8, then closes.
    ///
    /// Production code MUST NOT call this — real peer responses are built
    /// internally by the runtime as frames arrive over the wire. The
    /// `#[doc(hidden)]` tag keeps this off rustdoc; the `pub` is needed
    /// because it's invoked from peer-cartridge test crates.
    #[doc(hidden)]
    pub fn synthetic_text(bytes: Vec<u8>) -> Self {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        // UTF-8 may fail for arbitrary bytes; tests that hand us non-UTF-8
        // would deserve a panic from the test harness, so unwrap is
        // appropriate — non-UTF-8 in a JSON payload is a malformed test.
        let text = String::from_utf8(bytes)
            .expect("PeerResponse::synthetic_text: payload must be valid UTF-8");
        let _ = tx.send((
            PeerResponseItem::Data(Ok(ciborium::Value::Text(text)), None),
            None,
        ));
        // Dropping `tx` here closes the channel so `recv()` returns None
        // after the single data item.
        drop(tx);
        Self {
            rx,
            grants: Vec::new(),
        }
    }

    /// Construct a `PeerResponse` that ends with `error` before any data,
    /// for use by stubbed peer invokers in tests: a peer that answered with
    /// an ERR yields exactly one `Data(Err(error))` item, then closes.
    ///
    /// Production code MUST NOT call this, for the reason
    /// [`PeerResponse::synthetic_text`] gives.
    #[doc(hidden)]
    pub fn synthetic_error(error: StreamError) -> Self {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let _ = tx.send((PeerResponseItem::Data(Err(error), None), None));
        drop(tx);
        Self {
            rx,
            grants: Vec::new(),
        }
    }

    /// Collect finite peer data while preserving every peer side-channel frame.
    /// Progress is mapped into the caller's declared range; non-progress LOG
    /// frames retain the source's class and optional argument attribution.
    pub async fn collect_bytes_forwarding(
        mut self,
        output: &OutputStream,
        progress_base: f32,
        progress_weight: f32,
    ) -> Result<Vec<u8>, StreamError> {
        let mut result = Vec::new();
        while let Some(item) = self.recv().await {
            match item {
                PeerResponseItem::Data(Ok(value), _) => match value {
                    ciborium::Value::Bytes(bytes) => result.extend(bytes),
                    ciborium::Value::Text(text) => result.extend(text.into_bytes()),
                    other => {
                        let mut encoded = Vec::new();
                        ciborium::into_writer(&other, &mut encoded).map_err(|error| {
                            StreamError::Decode(format!("Failed to encode CBOR: {error}"))
                        })?;
                        result.extend(encoded);
                    }
                },
                PeerResponseItem::Data(Err(error), _) => return Err(error),
                // Another output of the peer's cap: not what is collected.
                PeerResponseItem::Output { item: Ok(_), .. } => {}
                PeerResponseItem::Output { item: Err(error), .. } => return Err(error),
                PeerResponseItem::Log(frame) => match frame
                    .log_record()
                    .map_err(|error| StreamError::Protocol(format!("the peer sent {error}")))?
                {
                    LogRecord::Progress { progress, message } => {
                        output.progress(
                            crate::orchestrator::executor::map_progress(
                                progress,
                                progress_base,
                                progress_weight,
                            ),
                            message,
                        )
                        .map_err(|error| StreamError::Protocol(error.to_string()))?;
                    }
                    LogRecord::Diagnostic {
                        level,
                        message,
                        class,
                        arg_urn: Some(arg_urn),
                    } => output.log_for_argument(level, class, message, arg_urn),
                    LogRecord::Diagnostic {
                        level,
                        message,
                        class,
                        arg_urn: None,
                    } => output.log(level, class, message),
                },
            }
        }
        Ok(result)
    }

    /// Collect all data chunks into a single byte vector.
    ///
    /// Fails if a LOG frame is present; use `collect_bytes_forwarding` when the
    /// peer may emit progress or ordinary diagnostics.
    pub async fn collect_bytes(mut self) -> Result<Vec<u8>, StreamError> {
        let mut result = Vec::new();
        while let Some(item) = self.recv().await {
            match item {
                PeerResponseItem::Data(Ok(value), _meta) => match value {
                    ciborium::Value::Bytes(b) => result.extend(b),
                    ciborium::Value::Text(s) => result.extend(s.into_bytes()),
                    other => {
                        let mut buf = Vec::new();
                        ciborium::into_writer(&other, &mut buf).map_err(|e| {
                            StreamError::Decode(format!("Failed to encode CBOR: {}", e))
                        })?;
                        result.extend(buf);
                    }
                },
                PeerResponseItem::Data(Err(e), _) => return Err(e),
                // Another output of the peer's cap: not what is collected.
                PeerResponseItem::Output { item: Ok(_), .. } => {}
                PeerResponseItem::Output { item: Err(e), .. } => return Err(e),
                PeerResponseItem::Log(_) => {
                    return Err(StreamError::Protocol(
                        "peer response emitted a LOG frame; collect with explicit diagnostic forwarding"
                            .to_string(),
                    ));
                }
            }
        }
        Ok(result)
    }

    /// Collect a single CBOR data value, requiring exactly one data chunk and
    /// no LOG frames anywhere in the response.
    pub async fn collect_value(mut self) -> Result<ciborium::Value, StreamError> {
        let mut value = None;
        while let Some(item) = self.recv().await {
            match item {
                PeerResponseItem::Data(Ok(next), _meta) => {
                    if value.replace(next).is_some() {
                        return Err(StreamError::Protocol(
                            "peer response contained more than one value".to_string(),
                        ));
                    }
                }
                PeerResponseItem::Data(Err(e), _) => return Err(e),
                // Another output of the peer's cap: not the value asked for.
                PeerResponseItem::Output { item: Ok(_), .. } => {}
                PeerResponseItem::Output { item: Err(e), .. } => return Err(e),
                PeerResponseItem::Log(_) => {
                    return Err(StreamError::Protocol(
                        "peer response emitted a LOG frame; collect with explicit diagnostic forwarding"
                            .to_string(),
                    ));
                }
            }
        }
        value.ok_or(StreamError::Closed)
    }
}

/// The bundle of all input arg streams for one request.
/// Yields InputStream objects as STREAM_START frames arrive from the wire.
/// Returns None after END frame (all args delivered).
///
/// This is an async stream. Use `recv()` to get the next stream.
pub struct InputPackage {
    rx: tokio::sync::mpsc::UnboundedReceiver<Result<InputStream, StreamError>>,
    _demux_handle: Option<tokio::task::JoinHandle<()>>,
}

impl InputPackage {
    /// Get the next input stream. Async - waits until STREAM_START or END.
    pub async fn recv(&mut self) -> Option<Result<InputStream, StreamError>> {
        self.rx.recv().await
    }

    /// Collect all streams' bytes into a single Vec<u8>.
    ///
    /// WARNING: Only call this if you know all streams are finite.
    /// Infinite streams will block forever.
    pub async fn collect_all_bytes(mut self) -> Result<Vec<u8>, StreamError> {
        let mut all = Vec::new();
        while let Some(stream_result) = self.recv().await {
            let stream = stream_result?;
            all.extend(stream.collect_bytes().await?);
        }
        Ok(all)
    }

    /// Collect each stream individually into a Vec of (media_urn, bytes) pairs.
    /// Each stream's bytes are accumulated separately — NOT concatenated.
    /// Use `find_stream()` helpers to retrieve args by URN pattern matching.
    ///
    /// WARNING: Only call this if you know all streams are finite.
    pub async fn collect_streams(
        mut self,
    ) -> Result<Vec<(String, Vec<u8>, Option<StreamMeta>)>, StreamError> {
        let mut result = Vec::new();
        while let Some(stream_result) = self.recv().await {
            let stream = stream_result?;
            let urn = stream.media_urn().to_string();
            let meta = stream.stream_meta().cloned();
            let bytes = stream.collect_bytes().await?;
            result.push((urn, bytes, meta));
        }
        Ok(result)
    }
}

/// Find a stream's bytes by exact URN equivalence.
///
/// Uses `MediaUrn::is_equivalent()` — matches only if both URNs have the
/// exact same tag set (order-independent). Both the caller and the cartridge
/// know the arg media URNs from the cap definition, so this is always an
/// exact match — never a subsumption/pattern match.
///
/// The `media_urn` parameter must be the FULL media URN from the cap arg
/// definition (e.g., `"media:enc=utf8;model-spec"`).
pub fn find_stream<'a>(
    streams: &'a [(String, Vec<u8>, Option<StreamMeta>)],
    media_urn: &str,
) -> Option<&'a [u8]> {
    let target = match crate::MediaUrn::from_string(media_urn) {
        Ok(p) => p,
        Err(_) => return None,
    };
    streams.iter().find_map(|(urn_str, bytes, _meta)| {
        let urn = crate::MediaUrn::from_string(urn_str).ok()?;
        if target.is_equivalent(&urn) {
            Some(bytes.as_slice())
        } else {
            None
        }
    })
}

/// Like `find_stream` but returns a UTF-8 string.
pub fn find_stream_str(
    streams: &[(String, Vec<u8>, Option<StreamMeta>)],
    media_urn: &str,
) -> Option<String> {
    find_stream(streams, media_urn).and_then(|b| String::from_utf8(b.to_vec()).ok())
}

/// Find a stream whose URN *conforms to* `pattern`. Use this when the
/// cap-arg URN declared in the cap TOML is a richer refinement of the
/// bare functional pattern the handler thinks about (e.g. cap TOML
/// declares `media:inference;limit;max-tokens;numeric;task;user`,
/// the handler thinks `media:max-tokens;numeric`). Equality
/// matching via [`find_stream`] silently misses the rich form,
/// the unmatched stream falls through to the text catch-all
/// downstream and overwrites the prompt body — that's the
/// gibberish-output bug class.
pub fn find_stream_conforming<'a>(
    streams: &'a [(String, Vec<u8>, Option<StreamMeta>)],
    pattern: &str,
) -> Option<&'a [u8]> {
    let p = match crate::MediaUrn::from_string(pattern) {
        Ok(p) => p,
        Err(_) => return None,
    };
    streams.iter().find_map(|(urn_str, bytes, _meta)| {
        let urn = crate::MediaUrn::from_string(urn_str).ok()?;
        // A stream that arrived is a value: it satisfies the pattern, or not.
        if urn.satisfies(&p) {
            Some(bytes.as_slice())
        } else {
            None
        }
    })
}

/// Like `find_stream_conforming` but returns a UTF-8 string.
pub fn find_stream_str_conforming(
    streams: &[(String, Vec<u8>, Option<StreamMeta>)],
    pattern: &str,
) -> Option<String> {
    find_stream_conforming(streams, pattern).and_then(|b| String::from_utf8(b.to_vec()).ok())
}

/// Find the stream-level metadata (from STREAM_START) for a stream by media URN.
pub fn find_stream_meta<'a>(
    streams: &'a [(String, Vec<u8>, Option<StreamMeta>)],
    media_urn: &str,
) -> Option<&'a StreamMeta> {
    let target = match crate::MediaUrn::from_string(media_urn) {
        Ok(p) => p,
        Err(_) => return None,
    };
    streams.iter().find_map(|(urn_str, _bytes, meta)| {
        let urn = crate::MediaUrn::from_string(urn_str).ok()?;
        if target.is_equivalent(&urn) {
            meta.as_ref()
        } else {
            None
        }
    })
}

/// Like `find_stream` but fails hard if not found.
pub fn require_stream<'a>(
    streams: &'a [(String, Vec<u8>, Option<StreamMeta>)],
    media_urn: &str,
) -> Result<&'a [u8], StreamError> {
    find_stream(streams, media_urn)
        .ok_or_else(|| StreamError::Protocol(format!("Missing required arg: {}", media_urn)))
}

/// Like `require_stream` but returns a UTF-8 string.
pub fn require_stream_str(
    streams: &[(String, Vec<u8>, Option<StreamMeta>)],
    media_urn: &str,
) -> Result<String, StreamError> {
    let bytes = require_stream(streams, media_urn)?;
    String::from_utf8(bytes.to_vec())
        .map_err(|e| StreamError::Decode(format!("Arg '{}' is not valid UTF-8: {}", media_urn, e)))
}

/// Detached progress/log emitter that can be moved into `spawn_blocking`.
///
/// Holds an `Arc<dyn FrameSender>` and the request routing info needed to
/// construct LOG frames. `Send + Sync + 'static` by construction.
#[derive(Clone)]
pub struct ProgressSender {
    sender: Arc<dyn FrameSender>,
    request_id: MessageId,
    routing_id: Option<MessageId>,
}

/// The progress value a sender puts on a progress LOG: `progress` clamped to
/// `[0, 1]`, as a handler's own arithmetic can land a hair outside it. NaN is
/// refused: it is no amount of progress, and a receiver refuses it.
fn wire_progress(progress: f32) -> Result<f32, RuntimeError> {
    if progress.is_nan() {
        return Err(RuntimeError::Handler(
            "the handler reported a progress of NaN: progress is a number within [0, 1]"
                .to_string(),
        ));
    }
    Ok(progress.clamp(0.0, 1.0))
}

impl ProgressSender {
    /// The sender of LOG frames on the request `request_id` (routed by
    /// `routing_id`) through `sender`.
    #[cfg(test)]
    pub(crate) fn for_request(
        sender: Arc<dyn FrameSender>,
        request_id: MessageId,
        routing_id: Option<MessageId>,
    ) -> Self {
        Self { sender, request_id, routing_id }
    }

    /// Emit a progress update with a human-readable status message, which
    /// may be empty. The value is clamped to `[0, 1]`; NaN is refused.
    pub fn progress(&self, progress: f32, message: &str) -> Result<(), RuntimeError> {
        let mut frame = Frame::progress(self.request_id.clone(), wire_progress(progress)?, message);
        frame.routing_id = self.routing_id.clone();
        let _ = self.sender.send(&frame);
        Ok(())
    }

    /// Emit a log message.
    pub fn log(
        &self,
        level: &str,
        attribution_class: crate::failure::AttributionClass,
        message: &str,
    ) {
        let mut frame = Frame::log(
            self.request_id.clone(),
            level,
            attribution_class,
            message,
            None,
        );
        frame.routing_id = self.routing_id.clone();
        let _ = self.sender.send(&frame);
    }

    /// Emit a log message attributed by the source to one argument media URN.
    pub fn log_for_argument(
        &self,
        level: &str,
        attribution_class: crate::failure::AttributionClass,
        message: &str,
        arg_urn: &str,
    ) {
        let mut frame = Frame::log(
            self.request_id.clone(),
            level,
            attribution_class,
            message,
            Some(arg_urn),
        );
        frame.routing_id = self.routing_id.clone();
        let _ = self.sender.send(&frame);
    }
}

/// Detachable handle that can emit CBOR data chunks from any thread
/// (including `spawn_blocking`).  Obtained via [`OutputStream::stream_sender`].
///
/// Like [`ProgressSender`], this is `Send + Sync + 'static` and does not
/// borrow the parent `OutputStream`.
///
/// **Important:** call [`OutputStream::start()`] *before* moving the
/// `StreamSender` into `spawn_blocking` so that the STREAM_START frame is
/// sent while the async context is still available.
pub struct StreamSender {
    sender: Arc<dyn FrameSender>,
    request_id: MessageId,
    routing_id: Option<MessageId>,
    stream_id: String,
    max_chunk: usize,
    /// Shared chunk_index counter (same instance as OutputStream).
    chunk_index: Arc<Mutex<u64>>,
    /// Shared chunk_count counter (same instance as OutputStream).
    chunk_count: Arc<Mutex<u64>>,
    /// Shared flow-control gate (same instance as OutputStream). Blocking
    /// acquisition — StreamSender lives on blocking threads by design.
    credit_gate: Option<Arc<crate::bifaci::credit::CreditGate>>,
    /// Write-coalescing buffer, SHARED with the owning `OutputStream` (see
    /// [`CoalesceBuf`]) so the runtime's close path flushes bytes buffered
    /// through either handle.
    coalesce: Arc<Mutex<CoalesceBuf>>,
}

/// The CHUNK values a non-Bytes CBOR value is sent as, split exactly as both
/// emitters split it (13.2): a `Text` into pieces of at most `max_chunk`
/// bytes cut on character boundaries, an `Array` into its elements, a `Map`
/// into one `[key, value]` pair per entry, and any other value as itself.
/// `Bytes` never reaches it: both callers coalesce bytes.
fn cbor_chunk_values(
    value: &ciborium::Value,
    max_chunk: usize,
) -> Result<Vec<ciborium::Value>, RuntimeError> {
    Ok(match value {
        ciborium::Value::Text(text) => {
            let text_bytes = text.as_bytes();
            let mut pieces = Vec::new();
            let mut offset = 0;
            while offset < text_bytes.len() {
                let mut chunk_size = (text_bytes.len() - offset).min(max_chunk);
                while chunk_size > 0 && !text.is_char_boundary(offset + chunk_size) {
                    chunk_size -= 1;
                }
                if chunk_size == 0 {
                    return Err(RuntimeError::Handler(
                        "Cannot split text on character boundary".to_string(),
                    ));
                }
                pieces.push(ciborium::Value::Text(text[offset..offset + chunk_size].to_string()));
                offset += chunk_size;
            }
            pieces
        }
        ciborium::Value::Array(elements) => elements.clone(),
        ciborium::Value::Map(entries) => entries
            .iter()
            .map(|(key, val)| ciborium::Value::Array(vec![key.clone(), val.clone()]))
            .collect(),
        other => vec![other.clone()],
    })
}

impl StreamSender {
    /// Emit a single CBOR value as one or more CHUNK frames, split exactly as
    /// `OutputStream::emit_cbor` splits it (`cbor_chunk_values`).
    ///
    /// Bytes values COALESCE (see [`CoalesceBuf`]): per-token emissions from
    /// blocking inference threads accumulate and ship as one CHUNK per
    /// size/age threshold instead of one frame per token. Non-Bytes values
    /// flush the buffer first so nothing overtakes buffered bytes.
    pub fn emit_cbor(&self, value: &ciborium::Value) -> Result<(), RuntimeError> {
        match value {
            ciborium::Value::Bytes(bytes) => {
                if bytes.is_empty() {
                    return Ok(());
                }
                if let Some(batch) = coalesce_append(&self.coalesce, bytes) {
                    self.send_bytes_batch(&batch)?;
                }
            }
            _ => {
                if let Some(batch) = coalesce_take(&self.coalesce) {
                    self.send_bytes_batch(&batch)?;
                }
                for piece in cbor_chunk_values(value, self.max_chunk)? {
                    self.send_chunk(&piece)?;
                }
            }
        }
        Ok(())
    }

    /// Ship one coalesced batch: split at `max_chunk`, one blocking credit
    /// per CHUNK (inside `send_chunk`).
    fn send_bytes_batch(&self, bytes: &[u8]) -> Result<(), RuntimeError> {
        let mut offset = 0;
        while offset < bytes.len() {
            let chunk_size = (bytes.len() - offset).min(self.max_chunk);
            let chunk_bytes = bytes[offset..offset + chunk_size].to_vec();
            self.send_chunk(&ciborium::Value::Bytes(chunk_bytes))?;
            offset += chunk_size;
        }
        Ok(())
    }

    fn send_chunk(&self, value: &ciborium::Value) -> Result<(), RuntimeError> {
        // Blocking credit acquisition (L9) — StreamSender is a
        // blocking-thread emitter by design.
        if let Some(gate) = &self.credit_gate {
            gate.blocking_acquire(1)
                .map_err(|e| RuntimeError::Handler(e.to_string()))?;
        }
        let mut cbor_payload = Vec::new();
        ciborium::into_writer(value, &mut cbor_payload)
            .map_err(|e| RuntimeError::Handler(format!("Failed to encode CBOR: {}", e)))?;

        let chunk_index = {
            let mut guard = self.chunk_index.lock().unwrap();
            let current = *guard;
            *guard += 1;
            current
        };
        {
            let mut guard = self.chunk_count.lock().unwrap();
            *guard += 1;
        }

        let checksum = Frame::compute_checksum(&cbor_payload);
        let mut frame = Frame::chunk(
            self.request_id.clone(),
            self.stream_id.clone(),
            0,
            cbor_payload,
            chunk_index,
            checksum,
        );
        frame.routing_id = self.routing_id.clone();
        self.sender.send(&frame)
    }
}

/// Writable stream handle for handler output or peer call arguments.
/// Manages STREAM_START/CHUNK/STREAM_END framing automatically.
/// Scalar-stream write coalescing: cap on BYTES buffered before a write
/// forces a flush. Small enough that a coalesced batch is far below any
/// negotiated `max_chunk`; large enough to fold a burst of per-token writes
/// (a few bytes each) into one CHUNK frame instead of hundreds.
pub(crate) const COALESCE_MAX_BYTES: usize = 4096;

/// Scalar-stream write coalescing: oldest buffered byte AGE that forces a
/// flush on the next write. Bounds live-preview latency to one write-gap:
/// during steady token generation every write older than this flushes the
/// batch, so the consumer's view lags by at most one token.
pub(crate) const COALESCE_MAX_AGE: std::time::Duration = std::time::Duration::from_millis(20);

/// Shared write-coalescing buffer for one SCALAR stream.
///
/// Chunk boundaries on a scalar stream are non-semantic — every receiver
/// decodes each CHUNK payload as one CBOR Bytes value and concatenates the
/// inner bytes — so folding many small writes into one chunk is invisible to
/// consumers while dividing frame count, credit traffic, and the relay's
/// per-frame work by the batch factor. Sequence streams are NEVER coalesced:
/// their chunk runs delimit items (per-item meta rides the first chunk), and
/// the mode exclusivity enforced by `check_mode` keeps this buffer empty in
/// sequence mode by construction.
///
/// The buffer is shared (`Arc`) between an `OutputStream` and every
/// `StreamSender` detached from it — same discipline as `chunk_index` — so
/// the runtime's close path flushes bytes buffered by EITHER handle. Nothing
/// is ever dropped: `close()` flushes before STREAM_END, and every non-Bytes
/// emission flushes first so ordering within the stream is preserved.
#[derive(Debug, Default)]
pub(crate) struct CoalesceBuf {
    buf: Vec<u8>,
    oldest: Option<std::time::Instant>,
}

/// Append `data`; returns a batch that is DUE (size or age threshold crossed)
/// and must be sent now, or None while the batch is still accumulating.
fn coalesce_append(coalesce: &Mutex<CoalesceBuf>, data: &[u8]) -> Option<Vec<u8>> {
    let mut g = coalesce.lock().unwrap_or_else(|e| e.into_inner());
    if g.buf.is_empty() {
        g.oldest = Some(std::time::Instant::now());
    }
    g.buf.extend_from_slice(data);
    let due = g.buf.len() >= COALESCE_MAX_BYTES
        || g
            .oldest
            .map(|t| t.elapsed() >= COALESCE_MAX_AGE)
            .unwrap_or(false);
    if due {
        g.oldest = None;
        Some(std::mem::take(&mut g.buf))
    } else {
        None
    }
}

/// Take whatever is buffered, unconditionally. The flush/close/ordering
/// barrier primitive.
fn coalesce_take(coalesce: &Mutex<CoalesceBuf>) -> Option<Vec<u8>> {
    let mut g = coalesce.lock().unwrap_or_else(|e| e.into_inner());
    if g.buf.is_empty() {
        return None;
    }
    g.oldest = None;
    Some(std::mem::take(&mut g.buf))
}

pub struct OutputStream {
    sender: Arc<dyn FrameSender>,
    stream_id: String,
    media_urn: String,
    request_id: MessageId,
    routing_id: Option<MessageId>,
    max_chunk: usize,
    /// None = not started, Some(false) = write mode, Some(true) = sequence mode
    stream_mode: Mutex<Option<bool>>,
    chunk_index: Arc<Mutex<u64>>,
    chunk_count: Arc<Mutex<u64>>,
    closed: AtomicBool,
    /// Handler-declared terminal status (progress + message), delivered in the
    /// END frame's terminal metadata (L3/L5). Unset means the runtime stamps
    /// the default: progress 1.0 on success. Shared with the runtime via
    /// `final_status_handle()`.
    final_status: Arc<Mutex<Option<FinalStatus>>>,
    /// Whether this stream was started unbounded (no length promise, L16).
    unbounded: AtomicBool,
    /// Per-stream flow-control window (L9). One credit is acquired per CHUNK
    /// before it is enqueued; the receiver replenishes via CREDIT frames.
    /// None = uncredited context (CLI mode, tests, in-process host) — writes
    /// never wait.
    credit_gate: Option<Arc<crate::bifaci::credit::CreditGate>>,
    /// Router the gate registers with on `start()` so inbound CREDIT frames
    /// find it. Present iff `credit_gate` is.
    credit_router: Option<crate::bifaci::credit::CreditRouter>,
    /// Write-coalescing buffer, shared with detached [`StreamSender`]s (see
    /// [`CoalesceBuf`]).
    coalesce: Arc<Mutex<CoalesceBuf>>,
    /// The output this stream is, when it is a response stream other than the
    /// cap's main output: that output's media URN, which its STREAM_START
    /// names (frame key 21). `None` for the main output's stream and for an
    /// argument of a peer call.
    output: Option<String>,
    /// What the handler may state of what this stream gave ([`label`](Self::label)).
    label_rule: LabelRule,
    /// The label the handler stated, which the STREAM_START carries in place
    /// of the default `media_urn`.
    stated: Mutex<Option<String>>,
}

/// What a handler may state of what an output stream gave (13.2): the rule
/// [`OutputStream::label`] holds a stated label to. The runtime opens every
/// response stream with a default label; a handler may narrow it, inside what
/// the output declares, before the stream starts.
#[derive(Debug, Clone)]
pub(crate) enum LabelRule {
    /// The stream's type is fixed by its input: the main output of an
    /// `effect=none` or `effect=patch` cap, an output that carries the input,
    /// and a stream that is no response (a peer call's argument). It takes no
    /// stated label.
    Fixed,
    /// The main output of a declared cap: a stated label is inside the
    /// declared `out=` read complete, as the proved model's audit decides
    /// ([`CapUrn::declared_output_holds`]).
    Declared(CapUrn),
    /// An output other than the main one: a stated label, read complete, is
    /// inside its media URN read complete ([`MediaUrn::within_complete`]). An
    /// output does not give what it does not mention.
    Within(MediaUrn),
}

impl LabelRule {
    /// The rule for the main output of `cap`.
    pub(crate) fn for_main_output(cap: &CapUrn) -> Self {
        match cap.effect() {
            crate::urn::cap_urn::CapEffect::Declared => Self::Declared(cap.clone()),
            crate::urn::cap_urn::CapEffect::None | crate::urn::cap_urn::CapEffect::Patch => Self::Fixed,
            // `?effect` says nothing of what the cap gives, so there is
            // nothing a statement could be inside: no response is labelled
            // for it at all ([`derive_response_media`] refuses it).
            crate::urn::cap_urn::CapEffect::Any => Self::Fixed,
        }
    }

    /// Whether `stated` may label a stream whose default label is `default`;
    /// when it may not, the reason, naming both.
    pub(crate) fn check(&self, default: &str, stated: &MediaUrn) -> Result<(), String> {
        let refused = |why: String| {
            Err(format!("the stream labelled '{default}' cannot be labelled '{stated}': {why}"))
        };
        match self {
            Self::Fixed => refused("this output's type is fixed by its input".to_string()),
            Self::Declared(cap) => match cap.declared_output_holds(stated) {
                Ok(true) => Ok(()),
                Ok(false) => refused(format!("it is not inside the declared output '{}'", cap.out_spec())),
                Err(e) => refused(e.to_string()),
            },
            Self::Within(output) => {
                if stated.within_complete(output) {
                    Ok(())
                } else {
                    refused(format!("it is not inside the output '{output}'"))
                }
            }
        }
    }
}

/// A handler's terminal status override, carried in END terminal metadata.
#[derive(Debug, Clone)]
pub struct FinalStatus {
    pub progress: f64,
    pub message: Option<String>,
}

/// `FrameSender` that drops every frame. Used by `OutputStream::discarding`
/// to construct an output that swallows logs and emit calls — handy for
/// unit tests of cap-handler logic that don't care about the wire output.
struct DiscardingFrameSender;

impl FrameSender for DiscardingFrameSender {
    fn send(&self, _frame: &Frame) -> Result<(), RuntimeError> {
        Ok(())
    }
}

/// How often `run_with_keepalive` emits its progress frame: short enough to
/// survive OS thread suspension under memory pressure (e.g. Metal loading
/// large models) while still resetting the engine's 120 s activity timer with
/// plenty of margin.
pub const KEEPALIVE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

impl OutputStream {
    /// Build an `OutputStream` whose every frame is silently dropped.
    /// Intended for tests that exercise handler logic without
    /// inspecting emitted frames; never use in production code where
    /// the operator actually wants to see logs and outputs.
    pub fn discarding() -> Self {
        Self::new(
            Arc::new(DiscardingFrameSender),
            "test".to_string(),
            "*".to_string(),
            MessageId::new_uuid(),
            None,
            Limits::default().max_chunk,
        )
    }

    pub(crate) fn new(
        sender: Arc<dyn FrameSender>,
        stream_id: String,
        media_urn: String,
        request_id: MessageId,
        routing_id: Option<MessageId>,
        max_chunk: usize,
    ) -> Self {
        Self {
            sender,
            stream_id,
            media_urn,
            request_id,
            routing_id,
            max_chunk,
            stream_mode: Mutex::new(None),
            chunk_index: Arc::new(Mutex::new(0)),
            chunk_count: Arc::new(Mutex::new(0)),
            closed: AtomicBool::new(false),
            final_status: Arc::new(Mutex::new(None)),
            unbounded: AtomicBool::new(false),
            credit_gate: None,
            credit_router: None,
            coalesce: Arc::new(Mutex::new(CoalesceBuf::default())),
            output: None,
            label_rule: LabelRule::Fixed,
            stated: Mutex::new(None),
        }
    }

    /// Make this the stream of an output other than the cap's main one: the
    /// declared output `output` identifies. Its STREAM_START names it.
    pub(crate) fn naming_output(mut self, output: impl Into<String>) -> Self {
        self.output = Some(output.into());
        self
    }

    /// Hold what the handler states of this stream to `rule`.
    pub(crate) fn with_label_rule(mut self, rule: LabelRule) -> Self {
        self.label_rule = rule;
        self
    }

    /// State what this stream gives, more exactly than its default label: for
    /// example what detection reads back from the file a save wrote. The
    /// STREAM_START carries it in place of the default, and the engine audits
    /// it and carries it on as the value's type (13.2).
    ///
    /// Refused (`RuntimeError::Handler`, naming the default label and `media`)
    /// once the stream has started; for an output whose type is fixed by its
    /// input (the main output of an `effect=none` or `effect=patch` cap, an
    /// output that carries the input); for the main output of a declared cap,
    /// unless `media` is inside the declared `out=` read complete; and for
    /// another output, unless `media` is inside its media URN. A sequence
    /// output carries one label for the whole stream: the least type holding
    /// every item ([`MediaUrn::least_upper_bound`]).
    pub fn label(&self, media: &MediaUrn) -> Result<(), RuntimeError> {
        // Held while the label is checked and kept, so a concurrent start
        // either sees it or this call sees the stream started.
        let mode = self.stream_mode.lock().unwrap();
        if mode.is_some() {
            return Err(RuntimeError::Handler(format!(
                "the stream labelled '{}' cannot be labelled '{}': the label is stated before the stream starts",
                self.media_urn, media
            )));
        }
        self.label_rule
            .check(&self.media_urn, media)
            .map_err(RuntimeError::Handler)?;
        *self.stated.lock().unwrap() = Some(media.to_string());
        Ok(())
    }

    /// The output this stream names: `None` for the main output's stream.
    pub fn output_urn(&self) -> Option<&str> {
        self.output.as_deref()
    }

    /// Whether the handler has written to this stream (its STREAM_START is sent).
    pub fn is_started(&self) -> bool {
        self.stream_mode.lock().unwrap().is_some()
    }

    /// The STREAM_START this stream opens with: its data's type (the label the
    /// handler stated, else the default), the output it is when it is not the
    /// main one, and no length promise when `unbounded`.
    fn start_frame(&self, is_sequence: bool, unbounded: bool, meta: Option<StreamMeta>) -> Frame {
        let media_urn = self
            .stated
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| self.media_urn.clone());
        let mut frame = if unbounded {
            Frame::stream_start_unbounded(
                self.request_id.clone(),
                self.stream_id.clone(),
                media_urn,
                Some(is_sequence),
            )
        } else {
            Frame::stream_start(
                self.request_id.clone(),
                self.stream_id.clone(),
                media_urn,
                Some(is_sequence),
            )
        };
        if let Some(output) = &self.output {
            frame = frame.for_output(output.clone());
        }
        frame.routing_id = self.routing_id.clone();
        frame.meta = meta;
        frame
    }

    /// Attach a flow-control window to this stream (L9). The gate registers
    /// with `router` on `start()` so inbound CREDIT frames replenish it; the
    /// runtime closes it via the router on terminal/cancel (L13).
    pub(crate) fn with_credit(
        mut self,
        initial_credit: u64,
        router: crate::bifaci::credit::CreditRouter,
    ) -> Self {
        self.credit_gate = Some(Arc::new(crate::bifaci::credit::CreditGate::new(
            initial_credit,
        )));
        self.credit_router = Some(router);
        self
    }

    /// Acquire one chunk of credit, waiting if the window is exhausted.
    /// Uncredited streams return immediately. A closed gate (request
    /// terminated/cancelled) fails the write — the producer must stop (L13).
    async fn acquire_credit(&self) -> Result<(), RuntimeError> {
        if let Some(gate) = &self.credit_gate {
            gate.acquire(1)
                .await
                .map_err(|e| RuntimeError::Handler(e.to_string()))?;
        }
        Ok(())
    }

    /// Blocking-context counterpart of `acquire_credit` (FFI threads,
    /// spawn_blocking closures).
    fn blocking_acquire_credit(&self) -> Result<(), RuntimeError> {
        if let Some(gate) = &self.credit_gate {
            gate.blocking_acquire(1)
                .map_err(|e| RuntimeError::Handler(e.to_string()))?;
        }
        Ok(())
    }

    /// Declare the request's terminal status (final progress + message),
    /// delivered in the END frame's terminal metadata when the handler
    /// completes successfully (L3/L5). Optional — without a call, a
    /// successful END carries progress 1.0. The last call before the handler
    /// returns wins. Do NOT emit a trailing 100% progress LOG frame; the END
    /// terminal metadata IS the final progress event and cannot race END.
    pub fn finish(&self, progress: f32, message: &str) {
        let mut fs = self.final_status.lock().unwrap_or_else(|e| e.into_inner());
        *fs = Some(FinalStatus {
            progress: progress as f64,
            message: if message.is_empty() {
                None
            } else {
                Some(message.to_string())
            },
        });
    }

    /// Shared handle to the handler-declared terminal status. The runtime
    /// reads it after the handler returns to stamp the END frame.
    pub(crate) fn final_status_handle(&self) -> Arc<Mutex<Option<FinalStatus>>> {
        Arc::clone(&self.final_status)
    }

    fn check_mode(&self, is_sequence: bool) -> Result<(), RuntimeError> {
        let mode = self.stream_mode.lock().unwrap();
        match *mode {
            None => Err(RuntimeError::Handler(
                "stream not started: call start() before write/emit_list_item".to_string(),
            )),
            Some(existing) if existing == is_sequence => Ok(()),
            Some(existing) => Err(RuntimeError::Handler(format!(
                "stream mode conflict: started as {} but called with {}",
                if existing { "sequence" } else { "write" },
                if is_sequence { "sequence" } else { "write" },
            ))),
        }
    }

    fn send_chunk(&self, value: &ciborium::Value) -> Result<(), RuntimeError> {
        let mut cbor_payload = Vec::new();
        ciborium::into_writer(value, &mut cbor_payload)
            .map_err(|e| RuntimeError::Handler(format!("Failed to encode CBOR: {}", e)))?;

        let chunk_index = {
            let mut chunk_index_guard = self.chunk_index.lock().unwrap();
            let current = *chunk_index_guard;
            *chunk_index_guard += 1;
            current
        };
        {
            let mut count_guard = self.chunk_count.lock().unwrap();
            *count_guard += 1;
        }

        let checksum = Frame::compute_checksum(&cbor_payload);
        let mut frame = Frame::chunk(
            self.request_id.clone(),
            self.stream_id.clone(),
            0,
            cbor_payload,
            chunk_index,
            checksum,
        );
        frame.routing_id = self.routing_id.clone();
        self.sender.send(&frame)
    }

    /// Write raw bytes. Splits into max_chunk pieces, each wrapped as CBOR Bytes.
    /// Requires `start(false)` to have been called first.
    ///
    /// Awaits per chunk when the flow-control window is exhausted (L9); the
    /// receiver's consumption replenishes it. Use `blocking_write` from
    /// non-async contexts.
    pub async fn write(&self, data: &[u8]) -> Result<(), RuntimeError> {
        self.check_mode(false)?;
        if data.is_empty() {
            return Ok(());
        }
        // Coalesce: small writes accumulate and ship as one CHUNK once the
        // size or age threshold is crossed (see [`CoalesceBuf`]); `close()`
        // flushes the tail. Chunk boundaries on a scalar stream are
        // non-semantic, so this is invisible to every consumer.
        match coalesce_append(&self.coalesce, data) {
            Some(batch) => self.write_batch(&batch).await,
            None => Ok(()),
        }
    }

    /// Ship one coalesced batch: split at `max_chunk`, one credit per CHUNK.
    async fn write_batch(&self, data: &[u8]) -> Result<(), RuntimeError> {
        let mut offset = 0;
        while offset < data.len() {
            let chunk_size = (data.len() - offset).min(self.max_chunk);
            let chunk_bytes = data[offset..offset + chunk_size].to_vec();
            self.acquire_credit().await?;
            self.send_chunk(&ciborium::Value::Bytes(chunk_bytes))?;
            offset += chunk_size;
        }
        Ok(())
    }

    /// Flush any coalesced-but-unsent bytes to the wire now. `close()` calls
    /// this; handlers only need it for explicit mid-stream latency barriers.
    pub async fn flush(&self) -> Result<(), RuntimeError> {
        match coalesce_take(&self.coalesce) {
            Some(batch) => self.write_batch(&batch).await,
            None => Ok(()),
        }
    }

    /// Blocking-context counterpart of [`flush`](Self::flush).
    pub fn blocking_flush(&self) -> Result<(), RuntimeError> {
        match coalesce_take(&self.coalesce) {
            Some(batch) => self.blocking_write_batch(&batch),
            None => Ok(()),
        }
    }

    /// Blocking-context counterpart of [`write`](Self::write) — for FFI
    /// threads and `spawn_blocking` closures. Identical framing; the credit
    /// wait blocks the calling thread instead of yielding.
    pub fn blocking_write(&self, data: &[u8]) -> Result<(), RuntimeError> {
        self.check_mode(false)?;
        if data.is_empty() {
            return Ok(());
        }
        match coalesce_append(&self.coalesce, data) {
            Some(batch) => self.blocking_write_batch(&batch),
            None => Ok(()),
        }
    }

    /// Blocking-context counterpart of [`write_batch`](Self::write_batch).
    fn blocking_write_batch(&self, data: &[u8]) -> Result<(), RuntimeError> {
        let mut offset = 0;
        while offset < data.len() {
            let chunk_size = (data.len() - offset).min(self.max_chunk);
            let chunk_bytes = data[offset..offset + chunk_size].to_vec();
            self.blocking_acquire_credit()?;
            self.send_chunk(&ciborium::Value::Bytes(chunk_bytes))?;
            offset += chunk_size;
        }
        Ok(())
    }

    /// Emit a single CBOR value as one item in an RFC 8742 CBOR sequence.
    ///
    /// For list outputs: the receiver concatenates raw frame payloads and stores
    /// the result as a CBOR sequence. This method CBOR-encodes the value, then
    /// splits the encoded bytes across chunk frames at `max_chunk` boundaries.
    /// The receiver's concatenation reconstructs the original CBOR encoding,
    /// producing exactly one self-delimiting CBOR value in the sequence per call.
    ///
    /// Unlike `emit_cbor` (which re-wraps each piece as a separate CBOR value),
    /// this sends raw CBOR bytes as frame payloads directly.
    ///
    /// `meta` is per-item metadata, placed on the first chunk frame of this item only.
    ///
    /// Awaits per chunk when the flow-control window is exhausted (L9). Use
    /// `blocking_emit_list_item` from non-async contexts.
    pub async fn emit_list_item(
        &self,
        value: &ciborium::Value,
        meta: Option<StreamMeta>,
    ) -> Result<(), RuntimeError> {
        self.check_mode(true)?;
        let cbor_bytes = Self::encode_item(value)?;
        let mut offset = 0;
        let mut first_chunk = true;
        while offset < cbor_bytes.len() {
            let chunk_size = (cbor_bytes.len() - offset).min(self.max_chunk);
            self.acquire_credit().await?;
            self.send_item_chunk(
                &cbor_bytes[offset..offset + chunk_size],
                if first_chunk { meta.clone() } else { None },
            )?;
            first_chunk = false;
            offset += chunk_size;
        }
        Ok(())
    }

    /// Blocking-context counterpart of [`emit_list_item`](Self::emit_list_item).
    pub fn blocking_emit_list_item(
        &self,
        value: &ciborium::Value,
        meta: Option<StreamMeta>,
    ) -> Result<(), RuntimeError> {
        self.check_mode(true)?;
        let cbor_bytes = Self::encode_item(value)?;
        let mut offset = 0;
        let mut first_chunk = true;
        while offset < cbor_bytes.len() {
            let chunk_size = (cbor_bytes.len() - offset).min(self.max_chunk);
            self.blocking_acquire_credit()?;
            self.send_item_chunk(
                &cbor_bytes[offset..offset + chunk_size],
                if first_chunk { meta.clone() } else { None },
            )?;
            first_chunk = false;
            offset += chunk_size;
        }
        Ok(())
    }

    /// CBOR-encode one sequence item.
    fn encode_item(value: &ciborium::Value) -> Result<Vec<u8>, RuntimeError> {
        let mut cbor_bytes = Vec::new();
        ciborium::into_writer(value, &mut cbor_bytes)
            .map_err(|e| RuntimeError::Handler(format!("Failed to encode CBOR: {}", e)))?;
        Ok(cbor_bytes)
    }

    /// Send one raw sequence-item chunk (payload = raw CBOR fragment bytes).
    fn send_item_chunk(
        &self,
        chunk_payload: &[u8],
        meta: Option<StreamMeta>,
    ) -> Result<(), RuntimeError> {
        let chunk_index = {
            let mut guard = self.chunk_index.lock().unwrap();
            let current = *guard;
            *guard += 1;
            current
        };
        {
            let mut guard = self.chunk_count.lock().unwrap();
            *guard += 1;
        }

        let checksum = Frame::compute_checksum(chunk_payload);
        let mut frame = Frame::chunk(
            self.request_id.clone(),
            self.stream_id.clone(),
            0,
            chunk_payload.to_vec(),
            chunk_index,
            checksum,
        );
        frame.routing_id = self.routing_id.clone();
        // Per-item meta goes on the first chunk frame only
        frame.meta = meta;
        self.sender.send(&frame)
    }

    /// Emit a CBOR value. Handles Bytes/Text/Array/Map chunking.
    /// Uses write mode (is_sequence=false) — each chunk is a complete CBOR value.
    /// Requires `start(false)` to have been called first.
    ///
    /// Awaits per chunk when the flow-control window is exhausted (L9).
    pub async fn emit_cbor(&self, value: &ciborium::Value) -> Result<(), RuntimeError> {
        self.check_mode(false)?;
        match value {
            ciborium::Value::Bytes(bytes) => {
                // Byte emissions coalesce exactly like `write` — on a scalar
                // stream a Bytes chunk is pure byte-stream continuation.
                if bytes.is_empty() {
                    return Ok(());
                }
                if let Some(batch) = coalesce_append(&self.coalesce, bytes) {
                    self.write_batch(&batch).await?;
                }
            }
            _ => {
                // ORDERING BARRIER: a non-Bytes value must not overtake bytes
                // still sitting in the coalescing buffer.
                self.flush().await?;
                for piece in cbor_chunk_values(value, self.max_chunk)? {
                    self.acquire_credit().await?;
                    self.send_chunk(&piece)?;
                }
            }
        }
        Ok(())
    }

    /// Emit a log message.
    pub fn log(
        &self,
        level: &str,
        attribution_class: crate::failure::AttributionClass,
        message: &str,
    ) {
        let mut frame = Frame::log(
            self.request_id.clone(),
            level,
            attribution_class,
            message,
            None,
        );
        frame.routing_id = self.routing_id.clone();
        let _ = self.sender.send(&frame);
    }

    /// Emit a log message attributed by the source to one argument media URN.
    pub fn log_for_argument(
        &self,
        level: &str,
        attribution_class: crate::failure::AttributionClass,
        message: &str,
        arg_urn: &str,
    ) {
        let mut frame = Frame::log(
            self.request_id.clone(),
            level,
            attribution_class,
            message,
            Some(arg_urn),
        );
        frame.routing_id = self.routing_id.clone();
        let _ = self.sender.send(&frame);
    }

    /// Emit a progress update with a human-readable status message, which
    /// may be empty. The value is clamped to `[0, 1]`; NaN is refused.
    pub fn progress(&self, progress: f32, message: &str) -> Result<(), RuntimeError> {
        let mut frame = Frame::progress(self.request_id.clone(), wire_progress(progress)?, message);
        frame.routing_id = self.routing_id.clone();
        let _ = self.sender.send(&frame);
        Ok(())
    }

    /// Create a detached progress sender that can be moved into `spawn_blocking`.
    ///
    /// The returned `ProgressSender` is `Send + Sync + 'static` and can emit
    /// progress and log frames from any thread without holding a reference to
    /// this `OutputStream`. Use this when blocking work (FFI model loads, inference)
    /// needs to emit per-token or keepalive progress from a dedicated thread.
    pub fn progress_sender(&self) -> ProgressSender {
        ProgressSender {
            sender: Arc::clone(&self.sender),
            request_id: self.request_id.clone(),
            routing_id: self.routing_id.clone(),
        }
    }

    /// Create a detached stream sender that can emit CBOR data chunks from any
    /// thread (including `spawn_blocking`).
    ///
    /// Shares chunk counters with this `OutputStream` so that `close()` reports
    /// the correct total chunk count.
    ///
    /// **Call `start()` before creating the `StreamSender`** so that
    /// STREAM_START is sent while the async context is still active.
    pub fn stream_sender(&self) -> StreamSender {
        StreamSender {
            sender: Arc::clone(&self.sender),
            request_id: self.request_id.clone(),
            routing_id: self.routing_id.clone(),
            stream_id: self.stream_id.clone(),
            max_chunk: self.max_chunk,
            chunk_index: Arc::clone(&self.chunk_index),
            chunk_count: Arc::clone(&self.chunk_count),
            credit_gate: self.credit_gate.clone(),
            coalesce: Arc::clone(&self.coalesce),
        }
    }

    /// Send STREAM_START with the given mode. Must be called exactly once
    /// before any write/emit_list_item/emit_cbor calls.
    ///
    /// * `is_sequence = false` — write mode: each chunk is a complete CBOR value.
    ///   `meta` is placed on the STREAM_START frame (whole-stream metadata).
    /// * `is_sequence = true`  — sequence mode: chunks are CBOR fragments (RFC 8742).
    ///   `meta` is placed on the STREAM_START frame. Per-item metadata goes via `emit_list_item`.
    /// Send STREAM_START for an UNBOUNDED stream — one that makes no length
    /// promise (L16). The receiver must consume it incrementally; buffering
    /// collectors refuse it. `close()` on an unbounded stream sends
    /// STREAM_END without a chunk_count. Otherwise identical to `start()`.
    pub fn start_unbounded(
        &self,
        is_sequence: bool,
        meta: Option<StreamMeta>,
    ) -> Result<(), RuntimeError> {
        {
            let mut mode = self.stream_mode.lock().unwrap();
            if mode.is_some() {
                return Err(RuntimeError::Handler("stream already started".to_string()));
            }
            *mode = Some(is_sequence);
        }
        self.unbounded.store(true, Ordering::SeqCst);
        if let (Some(gate), Some(router)) = (&self.credit_gate, &self.credit_router) {
            router.register(
                self.request_id.clone(),
                Some(self.stream_id.clone()),
                Arc::clone(gate),
            );
        }
        self.sender.send(&self.start_frame(is_sequence, true, meta))
    }

    pub fn start(&self, is_sequence: bool, meta: Option<StreamMeta>) -> Result<(), RuntimeError> {
        let mut mode = self.stream_mode.lock().unwrap();
        if mode.is_some() {
            return Err(RuntimeError::Handler("stream already started".to_string()));
        }
        *mode = Some(is_sequence);
        drop(mode);
        // Register this stream's credit gate so inbound CREDIT frames find it.
        if let (Some(gate), Some(router)) = (&self.credit_gate, &self.credit_router) {
            router.register(
                self.request_id.clone(),
                Some(self.stream_id.clone()),
                Arc::clone(gate),
            );
        }
        self.sender.send(&self.start_frame(is_sequence, false, meta))
    }

    /// Run a blocking closure on a dedicated OS thread while emitting keepalive
    /// progress frames every `KEEPALIVE_INTERVAL` (5 s) from a separate ticker
    /// thread.
    ///
    /// Model loading (GGUF, Candle, Metal, etc.) is synchronous FFI that can take
    /// minutes for large models. The engine's 120s activity timeout kills the task
    /// if no frames arrive.
    ///
    /// Uses `std::thread::spawn` (not `tokio::task::spawn_blocking`) so that heavy
    /// FFI — particularly Metal/GCD on macOS which can consume all threads in
    /// tokio's blocking pool — cannot starve the async runtime or the keepalive
    /// ticker. The ticker also runs on a plain OS thread so it is immune to tokio
    /// scheduler pressure.
    ///
    /// Each keepalive reports `progress`, clamped to `[0, 1]`; a `progress` of
    /// NaN is refused before `f` runs.
    ///
    /// `f` runs in the request's handling: what it logs with `tracing` is a LOG
    /// frame on the request, as it is when the handler logs it.
    pub async fn run_with_keepalive<T: Send + 'static>(
        &self,
        progress: f32,
        message: &str,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, RuntimeError> {
        let progress = wire_progress(progress)?;
        let sender = Arc::clone(&self.sender);
        let request_id = self.request_id.clone();
        let routing_id = self.routing_id.clone();
        let msg = message.to_string();

        // Channel: work thread signals completion to the ticker thread so it stops.
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();

        // Spawn keepalive ticker on a plain OS thread — immune to tokio pool pressure.
        let ticker_sender = Arc::clone(&sender);
        let ticker_rid = request_id.clone();
        let ticker_xid = routing_id.clone();
        let ticker_msg = msg.clone();
        // Diagnostic hooks — keepalive ticker observability emitted
        // as Log frames (not tracing). Tracing inside the cartridge
        // process either goes to stderr (drained, not surfaced) or
        // to a subscriber the cartridge installs at startup; neither
        // reaches the engine reliably. Log frames travel the same
        // wire path as the keepalive itself, so they're guaranteed
        // visible end-to-end. When a long-running blocking handler
        // (e.g. GGUF model load) hits the engine's 120s activity
        // timeout despite this mechanism being in place, the cause
        // is one of:
        //   1. The work thread panicked / crashed before the ticker
        //      could fire (we'll see a [keepalive] panic Log frame).
        //   2. The ticker is firing but the frame writer wedged
        //      (we see ticker-start, then no further ticks).
        //   3. The OS thread is starved (no [keepalive] frames at
        //      all — diagnose by absence).
        let tick_counter = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let tick_counter_for_ticker = tick_counter.clone();

        // Helper: build an attributed diagnostic Log frame stamped with the
        // request's rid + routing_id. Keepalive lifecycle diagnostics describe
        // runtime internals; progress ticks remain the separate, unattributed
        // functional progress channel below.
        fn keepalive_log_frame(
            rid: &MessageId,
            xid: &Option<MessageId>,
            level: &str,
            message: &str,
        ) -> Frame {
            let mut frame = Frame::log(
                rid.clone(),
                level,
                crate::AttributionClass::Internal,
                message,
                None,
            );
            frame.routing_id = xid.clone();
            frame
        }

        // Emit a one-shot "ticker started" Log frame so absence of
        // this line in the log means the ticker thread itself never
        // ran (OS thread exhaustion, panic on spawn).
        {
            let started = keepalive_log_frame(
                &ticker_rid,
                &ticker_xid,
                "debug",
                &format!(
                    "[keepalive] ticker started (interval={}s, msg={:?})",
                    KEEPALIVE_INTERVAL.as_secs(),
                    msg
                ),
            );
            let _ = sender.send(&started);
        }

        std::thread::spawn(move || {
            loop {
                match done_rx.recv_timeout(KEEPALIVE_INTERVAL) {
                    Ok(_) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                        let n = tick_counter_for_ticker.load(std::sync::atomic::Ordering::Relaxed);
                        let stopped = keepalive_log_frame(
                            &ticker_rid,
                            &ticker_xid,
                            "debug",
                            &format!("[keepalive] ticker stopped after {} ticks", n),
                        );
                        let _ = ticker_sender.send(&stopped);
                        break;
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        tick_counter_for_ticker.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let mut frame = Frame::progress(ticker_rid.clone(), progress, &ticker_msg);
                        frame.routing_id = ticker_xid.clone();
                        if ticker_sender.send(&frame).is_err() {
                            // Sender closed — frame writer is gone.
                            // Can't even emit a Log frame to report
                            // it; the channel is dead. Just bail.
                            break;
                        }
                    }
                }
            }
        });

        // Run the blocking work on a dedicated OS thread. Catch
        // panics so the ticker gets a clean shutdown signal even on
        // FFI explosion (Metal/CUDA/etc. can panic from native code)
        // and the panic payload reaches the engine as a Log frame.
        let panic_sender = Arc::clone(&sender);
        let panic_rid = request_id.clone();
        let panic_xid = routing_id.clone();
        let (result_tx, result_rx) = std::sync::mpsc::channel::<T>();
        // The work thread logs where the handler does: under the handler's
        // subscriber and inside its request span, so its events are the
        // request's LOG frames (an event under no request goes nowhere).
        let dispatch = tracing::dispatcher::get_default(Clone::clone);
        let span = tracing::Span::current();
        std::thread::spawn(move || {
            let result = tracing::dispatcher::with_default(&dispatch, || {
                span.in_scope(|| std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)))
            });
            match result {
                Ok(v) => {
                    let _ = result_tx.send(v);
                }
                Err(payload) => {
                    let payload_str = if let Some(s) = payload.downcast_ref::<&'static str>() {
                        (*s).to_string()
                    } else if let Some(s) = payload.downcast_ref::<String>() {
                        s.clone()
                    } else {
                        "<non-string panic payload>".to_string()
                    };
                    let panic_frame = keepalive_log_frame(
                        &panic_rid,
                        &panic_xid,
                        "error",
                        &format!("[keepalive] work thread panicked: {}", payload_str),
                    );
                    let _ = panic_sender.send(&panic_frame);
                    // Drop result_tx → result_rx.recv() returns Err → spawn_blocking awaits an Err
                }
            }
            // Dropping done_tx signals the ticker to stop.
            drop(done_tx);
        });

        // Await result without blocking the async runtime.
        // `result_rx.recv()` returns Err when the work thread
        // panicked (sender dropped without sending) — re-panic with
        // a clear message so callers see it as a handler error
        // rather than a silent hang. The panic-catch wrapper above
        // already logged the original payload.
        Ok(tokio::task::spawn_blocking(move || {
            result_rx
                .recv()
                .unwrap_or_else(|_| panic!("run_with_keepalive: work thread panicked (see [keepalive] log line above for payload)"))
        })
        .await
        .expect("spawn_blocking join failed"))
    }

    /// Close the output stream (sends STREAM_END). Idempotent.
    /// If `start()` was never called, this is a no-op (no STREAM_START was sent,
    /// so no STREAM_END is needed — the handler produced no output).
    pub async fn close(&self) -> Result<(), RuntimeError> {
        if self.closed.swap(true, Ordering::SeqCst) {
            return Ok(()); // Already closed
        }
        {
            let mode = self.stream_mode.lock().unwrap();
            if mode.is_none() {
                return Ok(()); // Never started — no output produced, nothing to close
            }
        }
        // Coalesced tail bytes ship BEFORE the STREAM_END that promises the
        // chunk count — flushing here is what makes coalescing lossless.
        self.flush().await?;
        self.send_stream_end()
    }

    /// Blocking-context counterpart of [`close`](Self::close) — FFI threads
    /// and `spawn_blocking` closures. The credit wait for the flushed tail
    /// blocks the calling thread instead of yielding.
    pub fn blocking_close(&self) -> Result<(), RuntimeError> {
        if self.closed.swap(true, Ordering::SeqCst) {
            return Ok(()); // Already closed
        }
        {
            let mode = self.stream_mode.lock().unwrap();
            if mode.is_none() {
                return Ok(());
            }
        }
        self.blocking_flush()?;
        self.send_stream_end()
    }

    /// Build and send this stream's STREAM_END (chunk_count only for bounded
    /// streams, L16). Shared tail of both close variants.
    fn send_stream_end(&self) -> Result<(), RuntimeError> {
        let mut frame = if self.unbounded.load(Ordering::SeqCst) {
            // Unbounded streams made no length promise — their STREAM_END
            // carries no chunk_count (L16).
            Frame::stream_end_unbounded(self.request_id.clone(), self.stream_id.clone())
        } else {
            let chunk_count = {
                let count_guard = self.chunk_count.lock().unwrap();
                *count_guard
            };
            Frame::stream_end(self.request_id.clone(), self.stream_id.clone(), chunk_count)
        };
        frame.routing_id = self.routing_id.clone();
        self.sender.send(&frame)
    }
}

/// Handle for an in-progress peer invocation.
/// Handler creates arg streams with `arg()`, writes data, then calls `finish()`
/// to get a `PeerResponse` that yields both data and LOG frames.
pub struct PeerCall {
    pub(crate) sender: Arc<dyn FrameSender>,
    pub(crate) request_id: MessageId,
    pub(crate) max_chunk: usize,
    pub(crate) response_rx: Option<tokio::sync::mpsc::UnboundedReceiver<Frame>>,
    pub(crate) credit_router: Option<crate::bifaci::credit::CreditRouter>,
    pub(crate) initial_credit: u64,
}

impl PeerCall {
    /// Create a new arg OutputStream for this peer call.
    /// Each arg is an independent stream (own stream_id, no routing_id),
    /// flow-controlled by the callee's consumption (L14).
    pub fn arg(&self, media_urn: &str) -> OutputStream {
        let stream_id = uuid::Uuid::new_v4().to_string();
        let output = OutputStream::new(
            Arc::clone(&self.sender),
            stream_id,
            media_urn.to_string(),
            self.request_id.clone(),
            None, // No routing_id for peer requests
            self.max_chunk,
        );
        match &self.credit_router {
            Some(router) => output.with_credit(self.initial_credit, router.clone()),
            None => output,
        }
    }

    /// Finish sending args and get the peer response.
    /// Sends END for the peer request, spawns Demux on response channel.
    ///
    /// Returns a `PeerResponse` that yields `PeerResponseItem::Data` and
    /// `PeerResponseItem::Log` interleaved in arrival order. The handler
    /// decides how to react to each (e.g., forward progress, accumulate data).
    pub async fn finish(mut self) -> Result<PeerResponse, RuntimeError> {
        // Send END frame for the peer request
        let end_frame = Frame::end(self.request_id.clone(), None);
        self.sender.send(&end_frame)?;

        // Take the response receiver
        let response_rx = self
            .response_rx
            .take()
            .ok_or_else(|| RuntimeError::PeerRequest("PeerCall already finished".to_string()))?;

        // Start demux — returns immediately so LOG frames can be consumed
        // before data arrives (critical for keeping activity timer alive).
        // Consumption grants keep the responding peer's output windows
        // replenished (L10/L14), one window per response stream: a grant
        // names the stream it credits, since the callee may answer on several.
        let grants = self.credit_router.as_ref().map(|_| PeerGrantSource {
            sender: Arc::clone(&self.sender),
            rid: self.request_id.clone(),
            initial_credit: self.initial_credit,
        });
        let peer_response = demux_peer_response(response_rx, grants);

        Ok(peer_response)
    }
}

/// Allows handlers to invoke caps on the peer (host).
///
/// This trait enables bidirectional communication where a cartridge handler can
/// invoke caps on the host while processing a request.
///
/// The `call` method starts a peer invocation and returns a `PeerCall`.
/// The handler creates arg streams with `call.arg()`, writes data, then
/// calls `call.finish()` to get a `PeerResponse` with data + LOG frames.
#[async_trait]
pub trait PeerInvoker: Send + Sync {
    /// Start a peer call. Sends REQ, registers response channel.
    fn call(&self, cap_urn: &str) -> Result<PeerCall, RuntimeError>;

    /// Convenience: open call, write each arg's bytes, finish, return response.
    ///
    /// Returns a `PeerResponse`. Use `recv()` or a forwarding collector when
    /// the peer may emit diagnostics; plain collectors fail on LOG frames.
    async fn call_with_bytes(
        &self,
        cap_urn: &str,
        args: &[(&str, &[u8])],
    ) -> Result<PeerResponse, RuntimeError> {
        self.call_with_bytes_and_meta(cap_urn, args, None).await
    }

    /// Like `call_with_bytes`, but sets stream metadata on each arg's STREAM_START.
    ///
    /// The meta carries provenance context (e.g. {"title": "page_3"}) through
    /// peer calls so the receiving cap can propagate it to its output.
    async fn call_with_bytes_and_meta(
        &self,
        cap_urn: &str,
        args: &[(&str, &[u8])],
        meta: Option<&crate::StreamMeta>,
    ) -> Result<PeerResponse, RuntimeError> {
        let call = self.call(cap_urn)?;
        for &(media_urn, data) in args {
            let arg = call.arg(media_urn);
            arg.start(false, meta.cloned())?;
            arg.write(data).await?;
            arg.close().await?;
        }
        call.finish().await
    }
}

/// A no-op PeerInvoker that always returns an error.
/// Used when peer invocation is not supported (e.g., CLI mode).
pub struct NoPeerInvoker;

#[async_trait]
impl PeerInvoker for NoPeerInvoker {
    fn call(&self, _cap_urn: &str) -> Result<PeerCall, RuntimeError> {
        Err(RuntimeError::PeerRequest(
            "Peer invocation not supported in this context".to_string(),
        ))
    }
}

/// Channel-based frame sender for cartridge output.
/// ALL frames (peer requests AND responses) go through a single output channel.
/// CartridgeRuntime has a writer task that drains this channel and writes to stdout.
pub(crate) struct ChannelFrameSender {
    pub(crate) tx: tokio::sync::mpsc::UnboundedSender<Frame>,
    /// Dropped-frame accounting: a send on a closed channel is a counted
    /// channel_closed drop (L8), never a silent loss — even when the caller
    /// treats the send as infallible (log/progress emitters).
    pub(crate) drops: Arc<crate::bifaci::stats::DropCounters>,
}

impl FrameSender for ChannelFrameSender {
    fn send(&self, frame: &Frame) -> Result<(), RuntimeError> {
        // UnboundedSender::send is sync-compatible (no .await needed). A
        // closed channel is counted and the error returned to the caller,
        // never logged: inside a request a log is a LOG frame sent through
        // this sender, and a failure to send a frame never makes one.
        self.tx.send(frame.clone()).map_err(|_| {
            self.drops
                .record(crate::bifaci::frame::DropReason::ChannelClosed, frame.frame_type);
            RuntimeError::Handler("Output channel closed".to_string())
        })
    }
}

/// CLI-mode emitter that writes directly to stdout.
/// Used when the cartridge is invoked via CLI (with arguments).
pub struct CliStreamEmitter {
    /// Whether to add newlines after each emit (NDJSON style)
    ndjson: bool,
}

impl CliStreamEmitter {
    /// Create a new CLI emitter with NDJSON formatting (newline after each emit)
    pub fn new() -> Self {
        Self { ndjson: true }
    }

    /// Create a CLI emitter without NDJSON formatting
    pub fn without_ndjson() -> Self {
        Self { ndjson: false }
    }
}

impl Default for CliStreamEmitter {
    fn default() -> Self {
        Self::new()
    }
}

impl CliStreamEmitter {
    /// Emit a CBOR value to stdout (CLI mode)
    pub fn emit_cbor(&self, value: &ciborium::Value) -> Result<(), RuntimeError> {
        let stdout = io::stdout();
        let mut handle = stdout.lock();

        // In CLI mode: extract raw bytes/text from CBOR and emit to stdout
        // Supported types: Bytes, Text, Array (of Bytes/Text), Map (extract "value" field)
        // NO FALLBACK - fail hard if unsupported type

        match value {
            ciborium::Value::Array(arr) => {
                // Array - emit each element's raw content
                for item in arr {
                    match item {
                        ciborium::Value::Bytes(bytes) => {
                            let _ = handle.write_all(bytes);
                        }
                        ciborium::Value::Text(text) => {
                            let _ = handle.write_all(text.as_bytes());
                        }
                        ciborium::Value::Map(map) => {
                            // Map - extract "value" field (for argument structures)
                            if let Some(val) = map
                                .iter()
                                .find(
                                    |(k, _)| matches!(k, ciborium::Value::Text(s) if s == "value"),
                                )
                                .map(|(_, v)| v)
                            {
                                match val {
                                    ciborium::Value::Bytes(bytes) => {
                                        let _ = handle.write_all(bytes);
                                    }
                                    ciborium::Value::Text(text) => {
                                        let _ = handle.write_all(text.as_bytes());
                                    }
                                    _ => {
                                        return Err(RuntimeError::Handler(
                                            "Map 'value' field is not bytes/text".to_string(),
                                        ))
                                    }
                                }
                            } else {
                                return Err(RuntimeError::Handler(
                                    "Map in array has no 'value' field".to_string(),
                                ));
                            }
                        }
                        _ => {
                            return Err(RuntimeError::Handler(
                                "Array contains unsupported element type".to_string(),
                            ));
                        }
                    }
                }
            }
            ciborium::Value::Bytes(bytes) => {
                // Simple bytes - emit raw
                let _ = handle.write_all(bytes);
            }
            ciborium::Value::Text(text) => {
                // Simple text - emit as UTF-8
                let _ = handle.write_all(text.as_bytes());
            }
            ciborium::Value::Map(map) => {
                // Single map - extract "value" field
                if let Some(val) = map
                    .iter()
                    .find(|(k, _)| matches!(k, ciborium::Value::Text(s) if s == "value"))
                    .map(|(_, v)| v)
                {
                    match val {
                        ciborium::Value::Bytes(bytes) => {
                            let _ = handle.write_all(bytes);
                        }
                        ciborium::Value::Text(text) => {
                            let _ = handle.write_all(text.as_bytes());
                        }
                        _ => {
                            return Err(RuntimeError::Handler(
                                "Map 'value' field is not bytes/text".to_string(),
                            ))
                        }
                    }
                } else {
                    return Err(RuntimeError::Handler(
                        "Map has no 'value' field".to_string(),
                    ));
                }
            }
            _ => {
                return Err(RuntimeError::Handler(
                    "Handler emitted unsupported CBOR type".to_string(),
                ));
            }
        }

        if self.ndjson {
            let _ = handle.write_all(b"\n");
        }
        let _ = handle.flush();
        Ok(())
    }

    fn emit_log(&self, level: &str, message: &str) {
        // In CLI mode, logs go to stderr
        let stderr = io::stderr();
        let mut handle = stderr.lock();
        let _ = writeln!(handle, "[{}] {}", level, message);
    }
}

/// CLI-mode frame sender that extracts payloads from frames and outputs to stdout.
/// Adapts FrameSender trait for CLI mode using CliStreamEmitter.
pub struct CliFrameSender {
    emitter: CliStreamEmitter,
    /// Streams of outputs other than the main one: announced on stderr once,
    /// their data not printed.
    unprinted: Mutex<std::collections::HashSet<String>>,
}

impl CliFrameSender {
    pub fn new() -> Self {
        Self::with_emitter(CliStreamEmitter::new())
    }

    pub fn with_emitter(emitter: CliStreamEmitter) -> Self {
        Self {
            emitter,
            unprinted: Mutex::new(std::collections::HashSet::new()),
        }
    }

    /// Whether `frame` (a STREAM_START) opens a stream standard output does
    /// not carry. A command line has one standard output, so it carries the
    /// cap's main output: the stream that names no output. A stream that
    /// names one is another output — announced on stderr and not printed; a
    /// machine is what routes a cap's other outputs.
    fn is_unprinted_start(&self, frame: &Frame) -> bool {
        frame.output_urn().is_some()
    }
}

impl FrameSender for CliFrameSender {
    fn send(&self, frame: &Frame) -> Result<(), RuntimeError> {
        match frame.frame_type {
            FrameType::Chunk => {
                if let Some(stream_id) = &frame.stream_id {
                    if self.unprinted.lock().unwrap().contains(stream_id) {
                        return Ok(());
                    }
                }
                // Extract CBOR payload from CHUNK frame and emit to stdout
                if let Some(ref payload) = frame.payload {
                    // Verify checksum (protocol v2 integrity check)
                    let expected_checksum = Frame::compute_checksum(payload);
                    let actual_checksum = frame.checksum.ok_or_else(|| {
                        RuntimeError::Protocol("CHUNK frame missing checksum field".to_string())
                    })?;
                    if expected_checksum != actual_checksum {
                        return Err(RuntimeError::CorruptedData(format!(
                            "CHUNK checksum mismatch: expected {}, got {} (payload {} bytes)",
                            expected_checksum,
                            actual_checksum,
                            payload.len()
                        )));
                    }

                    // Decode CBOR payload
                    let value: ciborium::Value =
                        ciborium::from_reader(&payload[..]).map_err(|e| {
                            RuntimeError::Handler(format!("Failed to decode CBOR payload: {}", e))
                        })?;

                    // Emit to stdout via CliStreamEmitter
                    self.emitter.emit_cbor(&value)?;
                }
                Ok(())
            }
            FrameType::Log => {
                // A LOG is shown on stderr as its level and message.
                let (level, message) = match frame
                    .log_record()
                    .map_err(|error| RuntimeError::Protocol(format!("the handler sent {error}")))?
                {
                    LogRecord::Progress { message, .. } => ("progress", message),
                    LogRecord::Diagnostic { level, message, .. } => (level, message),
                };
                self.emitter.emit_log(level, message);
                Ok(())
            }
            FrameType::StreamStart => {
                if self.is_unprinted_start(frame) {
                    if let Some(stream_id) = &frame.stream_id {
                        self.unprinted.lock().unwrap().insert(stream_id.clone());
                    }
                    self.emitter.emit_log(
                        "info",
                        &format!(
                            "output '{}' was produced and is not printed: standard output carries the main output",
                            frame.output_urn().unwrap_or_default()
                        ),
                    );
                }
                Ok(())
            }
            FrameType::StreamEnd | FrameType::End => {
                // Ignore framing messages in CLI mode
                Ok(())
            }
            FrameType::Err => {
                let StreamError::RemoteError { code, class, message, arg_urn, hint } =
                    remote_error(&frame).map_err(RuntimeError::Protocol)?
                else {
                    unreachable!("remote_error builds a RemoteError")
                };
                // Keep the frame's declared code/class/message/hint structural —
                // CLI mode still owes the caller the real failure identity.
                Err(RuntimeError::Classified {
                    code,
                    class,
                    message,
                    arg_urn,
                    hint,
                })
            }
            _ => {
                // Fail hard on unexpected frame types
                Err(RuntimeError::Handler(format!(
                    "Unexpected frame type in CLI mode: {:?}",
                    frame.frame_type
                )))
            }
        }
    }
}

// =============================================================================
// OP-BASED HANDLER SYSTEM — handlers implement ops_rs::Op<()>
// =============================================================================

/// Bundles capdag I/O for WetContext. Op handlers extract this from WetContext
/// to access streaming input, output, and peer invocation.
pub struct Request {
    input: Mutex<Option<InputPackage>>,
    outputs: ResponseOutputs,
    peer: Arc<dyn PeerInvoker>,
    network: NetworkAccess,
}

/// One output a request answers on (13.2 §Outputs), and its stream.
struct ResponseOutput {
    /// The output's media URN: its identity, and — for an output other than
    /// the main one — what its STREAM_START names.
    urn: MediaUrn,
    /// What a failure names the output by: its declared `name`, or its media
    /// URN for the void `out=` of a cap that declares no output.
    name: String,
    /// Whether the cap requires this output. When the handler returns without
    /// writing to it, a required sequence is sent empty (a sequence of no
    /// items); a required single value fails the request, since an empty value
    /// is not known to be of the output's type; an optional output is not
    /// sent: it did not fire.
    required: bool,
    /// The declared cardinality: whether a required output never written is
    /// an empty sequence or a missing value.
    is_sequence: bool,
    stream: OutputStream,
}

/// The outputs of the cap a request is for: its main output and every other
/// output its definition declares, each with a stream of its own.
pub struct ResponseOutputs {
    cap_urn: String,
    /// What a failure names the cartridge serving the cap by: its manifest's
    /// name.
    implementation: String,
    main: ResponseOutput,
    others: Vec<ResponseOutput>,
}

impl ResponseOutputs {
    /// The outputs of `cap_urn` as `definition` declares them: the
    /// definition the runtime serves the request's cap with
    /// ([`definition_for`]), the runtime's own for its built-in caps and the
    /// manifest's for every other. `implementation` is what a failure names
    /// the cartridge by.
    ///
    /// `open` builds one stream from the default label its STREAM_START
    /// carries. The main output's default is the label the cap URN's effect
    /// derives ([`derive_response_media`]) and its stream names no output;
    /// another output's is its own media URN, or the cap's declared input when
    /// it `carries = "input"`, and its stream names itself. Each stream holds
    /// what its handler states of it to its [`LabelRule`]: the main output of
    /// a declared cap, inside the declared `out=`; another output, inside its
    /// URN read complete; an output whose type its input fixes, nothing. A cap
    /// whose `out=` is void has no output: its main stream exists for progress
    /// and logs, and is never opened on the handler's behalf.
    pub(crate) fn for_cap(
        cap_urn: &str,
        definition: &Cap,
        implementation: &str,
        open: impl Fn(String) -> OutputStream,
    ) -> Result<Self, RuntimeError> {
        let cap = CapUrn::from_string(cap_urn)
            .map_err(|e| RuntimeError::CapUrn(format!("'{}': {}", cap_urn, e)))?;
        let parse = |urn: &str| {
            MediaUrn::from_string(urn).map_err(|e| {
                RuntimeError::Handler(format!(
                    "cap '{}' declares an output that is not a media URN ('{}'): {}",
                    cap_urn, urn, e
                ))
            })
        };
        let declared_main = definition.main_output();
        let out_spec = cap.out_spec().to_string();
        let out_is_void = parse(&out_spec)?
            .is_equivalent(&parse(crate::urn::media_urn::MEDIA_VOID)?);
        let stream = open(derive_response_media(cap_urn)?)
            .with_label_rule(LabelRule::for_main_output(&cap));

        let main = match declared_main {
            Some(output) => ResponseOutput {
                urn: parse(&output.media_urn)?,
                name: output.name.clone(),
                required: !output.optional,
                is_sequence: output.is_sequence,
                stream,
            },
            None if out_is_void => ResponseOutput {
                urn: parse(&out_spec)?,
                name: out_spec.clone(),
                required: false,
                is_sequence: false,
                stream,
            },
            None => {
                return Err(RuntimeError::Handler(format!(
                    "the definition of cap '{}' declares no output for its out= '{}'",
                    definition.urn_string(),
                    out_spec
                )))
            }
        };

        let mut others = Vec::new();
        for output in definition.get_outputs() {
            if declared_main.map_or(false, |main| std::ptr::eq(main, output)) {
                continue;
            }
            let urn = parse(&output.media_urn)?;
            let (label, rule) = match output.carries {
                Some(crate::cap::definition::OutputCarries::Input) => {
                    (cap.in_spec().to_string(), LabelRule::Fixed)
                }
                None => (output.media_urn.clone(), LabelRule::Within(urn.clone())),
            };
            others.push(ResponseOutput {
                urn,
                name: output.name.clone(),
                required: !output.optional,
                is_sequence: output.is_sequence,
                stream: open(label)
                    .naming_output(output.media_urn.clone())
                    .with_label_rule(rule),
            });
        }
        Ok(Self {
            cap_urn: cap_urn.to_string(),
            implementation: implementation.to_string(),
            main,
            others,
        })
    }

    /// One undeclared output on a stream built elsewhere: what a request has
    /// when it is made from a bare stream ([`Request::new`]). Nothing is known
    /// of the output, so nothing is sent for it unless the handler writes.
    fn undeclared(stream: OutputStream) -> Self {
        let urn = MediaUrn::from_string(crate::urn::media_urn::MEDIA_IDENTITY)
            .expect("MEDIA_IDENTITY is a valid MediaUrn");
        Self {
            cap_urn: String::new(),
            implementation: String::new(),
            main: ResponseOutput {
                name: urn.to_string(),
                urn,
                required: false,
                is_sequence: false,
                stream,
            },
            others: Vec::new(),
        }
    }

    /// The main output's stream.
    fn main(&self) -> &OutputStream {
        &self.main.stream
    }

    /// The stream of the output `media_urn` identifies, by tagged-URN
    /// equivalence — the way an input stream is found.
    fn stream_for(&self, media_urn: &str) -> Result<&OutputStream, RuntimeError> {
        let unknown = || RuntimeError::UnknownOutput {
            cap_urn: self.cap_urn.clone(),
            output: media_urn.to_string(),
        };
        let wanted = MediaUrn::from_string(media_urn).map_err(|_| unknown())?;
        std::iter::once(&self.main)
            .chain(self.others.iter())
            .find(|output| output.urn.is_equivalent(&wanted))
            .map(|output| &output.stream)
            .ok_or_else(unknown)
    }

    /// End every output once the handler has returned successfully: a stream
    /// the handler wrote to is closed; a required sequence it never wrote to
    /// is opened and closed empty; an optional output it never wrote to sends
    /// nothing. A required single value it never wrote to fails the request,
    /// before any output is closed: an empty value is not known to be of the
    /// output's type.
    async fn finish(&self) -> Result<(), RuntimeError> {
        let outputs = || std::iter::once(&self.main).chain(self.others.iter());
        if let Some(missing) = outputs()
            .find(|o| o.required && !o.is_sequence && !o.stream.is_started())
        {
            return Err(RuntimeError::Handler(format!(
                "{} did not give its output '{}', which {} requires as one value",
                self.implementation, missing.name, self.cap_urn
            )));
        }
        for output in outputs() {
            if !output.stream.is_started() {
                if !output.required {
                    continue;
                }
                output.stream.start(true, None)?;
            }
            output.stream.close().await?;
        }
        Ok(())
    }
}

impl Request {
    /// Create a new Request bundling input, output, peer invoker and the
    /// live network policy. The request has the one output `output` is.
    pub fn new(
        input: InputPackage,
        output: OutputStream,
        peer: Arc<dyn PeerInvoker>,
        network: NetworkAccess,
    ) -> Self {
        Self::with_outputs(input, ResponseOutputs::undeclared(output), peer, network)
    }

    /// Create a Request that answers on the declared outputs of its cap.
    pub(crate) fn with_outputs(
        input: InputPackage,
        outputs: ResponseOutputs,
        peer: Arc<dyn PeerInvoker>,
        network: NetworkAccess,
    ) -> Self {
        Self {
            input: Mutex::new(Some(input)),
            outputs,
            peer,
            network,
        }
    }

    /// Take the input package. Can only be called once — second call returns error.
    pub fn take_input(&self) -> Result<InputPackage, RuntimeError> {
        self.input
            .lock()
            .unwrap()
            .take()
            .ok_or_else(|| RuntimeError::Handler("Input already consumed".to_string()))
    }

    /// The main output's stream: the output whose media URN is the cap URN's `out=`.
    pub fn output(&self) -> &OutputStream {
        self.outputs.main()
    }

    /// The stream of the declared output `media_urn` identifies (tagged-URN
    /// equivalence). The main output's URN gives the same stream as
    /// [`output`](Self::output). A URN the cap does not declare is
    /// [`RuntimeError::UnknownOutput`].
    pub fn output_for(&self, media_urn: &str) -> Result<&OutputStream, RuntimeError> {
        self.outputs.stream_for(media_urn)
    }

    /// Access the peer invoker.
    pub fn peer(&self) -> &dyn PeerInvoker {
        &*self.peer
    }

    /// The host's live network policy (12.2 §Policy). Code that reaches the
    /// network asks it before every call; it reads the runtime's current
    /// policy, never one taken when this request was dispatched.
    pub fn network(&self) -> &NetworkAccess {
        &self.network
    }
}

/// WetContext key for the Request object.
pub const WET_KEY_REQUEST: &str = "request";

/// Factory function that creates a fresh Op<()> instance per invocation.
pub type OpFactory = Arc<dyn Fn() -> Box<dyn Op<()>> + Send + Sync>;

/// Standard identity handler — pure passthrough. Forwards all input chunks to output.
#[derive(Default)]
pub struct IdentityOp;

#[async_trait]
impl Op<()> for IdentityOp {
    async fn perform(&self, _dry: &mut DryContext, wet: &mut WetContext) -> OpResult<()> {
        let req: Arc<Request> = wet
            .get_required(WET_KEY_REQUEST)
            .map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
        let mut input = req
            .take_input()
            .map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
        let mut started = false;
        while let Some(stream_result) = input.recv().await {
            let mut stream = stream_result
                .map_err(|e| OpError::ExecutionFailed(format!("Identity input error: {}", e)))?;
            // Start output with the first input stream's meta (propagates provenance context)
            if !started {
                req.output()
                    .start(false, stream.stream_meta().cloned())
                    .map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
                started = true;
            }
            while let Some(chunk_result) = stream.recv_data().await {
                let chunk = chunk_result.map_err(|e| {
                    OpError::ExecutionFailed(format!("Identity chunk error: {}", e))
                })?;
                req.output()
                    .emit_cbor(&chunk)
                    .await
                    .map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
            }
        }
        // If no input streams arrived, still need to start and close the output
        if !started {
            req.output()
                .start(false, None)
                .map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
        }
        Ok(())
    }

    fn metadata(&self) -> OpMetadata {
        OpMetadata::builder("IdentityOp")
            .description("Pure passthrough — forwards all input to output")
            .build()
    }
}

/// The handler of a live output's `opened_by` cap (13.2 §Live outputs): its
/// call is given the output's selector record under the output's reference
/// and the content to write on its main input. The output is opened with the
/// selector, given each item of the main input as it comes, and the call
/// gives nothing (`media:void`); an output that fails fails the call, naming
/// it.
struct LiveOutputOp {
    reference: MediaUrn,
    opener: crate::bifaci::live_feed::LiveOutputOpener,
}

/// How many items wait for a live output to take them.
const LIVE_OUTPUT_ITEMS_CAP: usize = 8;

#[async_trait]
impl Op<()> for LiveOutputOp {
    async fn perform(&self, _dry: &mut DryContext, wet: &mut WetContext) -> OpResult<()> {
        let failed = |what: String| OpError::ExecutionFailed(format!("live output '{}': {what}", self.reference));
        let req: Arc<Request> = wet
            .get_required(WET_KEY_REQUEST)
            .map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
        let mut input = req.take_input().map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
        // The selector and the content come as two streams, in either order;
        // the content is held, unread, until the selector has come. The
        // selector is the stream labelled with a live reference: what a live
        // output takes is never one.
        let mut content: Option<InputStream> = None;
        let mut selector: Option<crate::bifaci::live_feed::LiveFeedSelector> = None;
        while content.is_none() || selector.is_none() {
            let stream = input
                .recv()
                .await
                .ok_or_else(|| failed("its call ended before both its selector and its content came".to_string()))?
                .map_err(|e| failed(e.to_string()))?;
            let urn = MediaUrn::from_string(stream.media_urn()).map_err(|e| failed(e.to_string()))?;
            if urn.is_live_feed() {
                if selector.is_some() {
                    return Err(failed(format!("its call gives a second selector, under '{urn}'")));
                }
                let record = match stream.collect_value().await.map_err(|e| failed(e.to_string()))? {
                    ciborium::Value::Text(text) => text.into_bytes(),
                    ciborium::Value::Bytes(bytes) => bytes,
                    other => return Err(failed(format!("its selector is {other:?}, not a selector record"))),
                };
                selector = Some(
                    crate::bifaci::live_feed::LiveFeedSelector::parse(&record).map_err(|e| failed(e.to_string()))?,
                );
            } else if content.is_some() {
                return Err(failed(format!("its call gives a second content stream, '{urn}'")));
            } else {
                content = Some(stream);
            }
        }
        let (mut content, selector) = (content.expect("held above"), selector.expect("held above"));
        let (tx, rx) = tokio::sync::mpsc::channel(LIVE_OUTPUT_ITEMS_CAP);
        let opener = Arc::clone(&self.opener);
        let writing = tokio::task::spawn_blocking(move || {
            opener(&selector, crate::bifaci::live_feed::LiveOutputItems::new(rx))
        });
        while let Some(item) = content.recv_data().await {
            let bytes = match item.map_err(|e| failed(e.to_string()))? {
                ciborium::Value::Bytes(bytes) => bytes,
                ciborium::Value::Text(text) => text.into_bytes(),
                other => {
                    let mut encoded = Vec::new();
                    ciborium::into_writer(&other, &mut encoded).map_err(|e| failed(e.to_string()))?;
                    encoded
                }
            };
            // An output that stopped taking items has ended: what it came to
            // is its account.
            if tx.send(bytes).await.is_err() {
                break;
            }
        }
        drop(tx);
        writing
            .await
            .map_err(|e| failed(format!("it panicked: {e}")))?
            .map_err(|e| failed(e.to_string()))
    }

    fn metadata(&self) -> OpMetadata {
        OpMetadata::builder("LiveOutputOp")
            .description("Writes the items a run gives to a live output the cartridge opens")
            .build()
    }
}

/// Standard discard handler — terminal morphism. Drains all input, produces nothing.
#[derive(Default)]
pub struct DiscardOp;

#[async_trait]
impl Op<()> for DiscardOp {
    async fn perform(&self, _dry: &mut DryContext, wet: &mut WetContext) -> OpResult<()> {
        let req: Arc<Request> = wet
            .get_required(WET_KEY_REQUEST)
            .map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
        let mut input = req
            .take_input()
            .map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
        while let Some(stream_result) = input.recv().await {
            let mut stream = stream_result
                .map_err(|e| OpError::ExecutionFailed(format!("Discard input error: {}", e)))?;
            while let Some(chunk_result) = stream.recv_data().await {
                let _ = chunk_result
                    .map_err(|e| OpError::ExecutionFailed(format!("Discard chunk error: {}", e)))?;
            }
        }
        Ok(())
    }

    fn metadata(&self) -> OpMetadata {
        OpMetadata::builder("DiscardOp")
            .description("Terminal morphism — drains all input, produces nothing")
            .build()
    }
}

/// Default adapter selection handler — claims nothing, and ends with an empty
/// END.
///
/// This is the standard default for cartridges that do not inspect file content.
/// Cartridges that provide content inspection override this by registering their
/// own handler for `CAP_ADAPTER_SELECTION`.
///
/// The cap's output is optional, and an empty END (the output not fired) is the
/// one way to say "no claim". An answer that fires names at least one claim:
/// a stream with no body, `{"media_urns": []}`, or anything that is not
/// `{"media_urns": [...]}` holding strings is an error to the host.
#[derive(Default)]
pub struct AdapterSelectionOp;

#[async_trait]
impl Op<()> for AdapterSelectionOp {
    async fn perform(&self, _dry: &mut DryContext, wet: &mut WetContext) -> OpResult<()> {
        let req: Arc<Request> = wet
            .get_required(WET_KEY_REQUEST)
            .map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
        let mut input = req
            .take_input()
            .map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
        // Drain all input — we don't inspect it in the default handler
        while let Some(stream_result) = input.recv().await {
            let mut stream = stream_result.map_err(|e| {
                OpError::ExecutionFailed(format!("AdapterSelection input error: {}", e))
            })?;
            while let Some(chunk_result) = stream.recv_data().await {
                let _ = chunk_result.map_err(|e| {
                    OpError::ExecutionFailed(format!("AdapterSelection chunk error: {}", e))
                })?;
            }
        }
        // No claim: the optional output does not fire, and the request ends
        // with an empty END.
        Ok(())
    }

    fn metadata(&self) -> OpMetadata {
        OpMetadata::builder("AdapterSelectionOp")
            .description("Default adapter selection — claims nothing, ending with an empty END")
            .build()
    }
}

/// Tracks a pending peer request (cartridge invoking host cap).
/// The reader loop forwards response frames to the channel.
/// LOG frames are re-stamped with the origin request ID and forwarded
/// back to the host automatically (no handler involvement).
struct PendingPeerRequest {
    sender: tokio::sync::mpsc::UnboundedSender<Frame>,
    origin_request_id: MessageId,
    origin_routing_id: Option<MessageId>,
}

/// Implementation of PeerInvoker that sends REQ frames to the host.
struct PeerInvokerImpl {
    output_tx: tokio::sync::mpsc::UnboundedSender<Frame>,
    pending_requests: Arc<Mutex<HashMap<MessageId, PendingPeerRequest>>>,
    max_chunk: usize,
    origin_request_id: MessageId,
    origin_routing_id: Option<MessageId>,
    drops: Arc<crate::bifaci::stats::DropCounters>,
    /// Router that delivers inbound CREDIT grants to this cartridge's
    /// outgoing peer-argument streams (L14 — peer args are credited too).
    credit_router: crate::bifaci::credit::CreditRouter,
    initial_credit: u64,
}

/// Extract the effective payload from a CBOR arguments payload.
///
/// Handles file-path auto-conversion for BOTH CLI and CBOR modes:
/// 1. Detects media:file-path arguments
/// 2. Reads file(s) from filesystem
/// 3. Replaces with file bytes and correct media_urn (from arg's stdin source)
/// 4. Validates at least one arg matches in_spec (unless void)
///
/// For non-CBOR content types, returns raw payload as-is.
///
/// `is_cli_mode`: true if CLI mode (args from command line), false if CBOR mode (cartridge protocol)
fn extract_effective_payload(
    payload: &[u8],
    content_type: Option<&str>,
    cap: &Cap,
    is_cli_mode: bool,
) -> Result<Vec<u8>, RuntimeError> {
    // Check if this is CBOR arguments
    if content_type != Some("application/cbor") {
        // Not CBOR arguments - return raw payload
        return Ok(payload.to_vec());
    }

    // Parse cap URN to get expected input media URN
    let cap_urn = CapUrn::from_string(&cap.urn_string())
        .map_err(|e| RuntimeError::CapUrn(format!("Invalid cap URN: {}", e)))?;
    let expected_input = cap_urn.in_spec().to_string();
    let expected_media_urn = MediaUrn::from_string(&expected_input).ok();

    // Build an arg-definition lookup: parsed MediaUrn → (stdin target URN,
    // is_sequence flag). File-path conversion consults this to decide whether
    // to emit a single file's bytes or a sequence of files, and what URN to
    // relabel the stream with so downstream handlers see the target media
    // type rather than the raw `media:file-path` input.
    struct ArgDefInfo {
        stdin_target: Option<String>,
        is_sequence: bool,
    }
    let arg_defs: Vec<(MediaUrn, ArgDefInfo)> = cap
        .get_args()
        .iter()
        .filter_map(|a| {
            let parsed = MediaUrn::from_string(&a.media_urn).ok()?;
            let stdin_target = a.sources.iter().find_map(|s| match s {
                ArgSource::Stdin { stdin } => Some(stdin.clone()),
                _ => None,
            });
            Some((
                parsed,
                ArgDefInfo {
                    stdin_target,
                    is_sequence: a.is_sequence,
                },
            ))
        })
        .collect();

    // Parse the CBOR payload as an array of argument maps
    let cbor_value: ciborium::Value = ciborium::from_reader(payload)
        .map_err(|e| RuntimeError::Deserialize(format!("Failed to parse CBOR arguments: {}", e)))?;

    let mut arguments = match cbor_value {
        ciborium::Value::Array(arr) => arr,
        _ => {
            return Err(RuntimeError::Deserialize(
                "CBOR arguments must be an array".to_string(),
            ));
        }
    };

    // File-path auto-conversion.
    //
    // When an arg's media URN is a specialization of `media:file-path`, the
    // incoming value is treated as one or more filesystem paths (literal or
    // glob) that the runtime reads and turns into file-bytes.
    //
    // Cardinality is driven exclusively by the arg definition's `is_sequence`
    // flag — URN tags carry semantic shape only.
    //
    // - `is_sequence = true`  → emit a CBOR `Array` of file bytes, regardless
    //   of whether the incoming value was a single path or a list.
    // - `is_sequence = false` → expand to exactly one file and emit a single
    //   CBOR `Bytes`. More than one resolved file is a configuration error
    //   at this layer — CLI-mode dispatch is responsible for iterating the
    //   handler when it detects a glob-to-many against a scalar arg.
    let file_path_base = MediaUrn::from_string("media:file-path")
        .map_err(|e| RuntimeError::Handler(format!("Invalid file-path base pattern: {}", e)))?;

    for arg in arguments.iter_mut() {
        let ciborium::Value::Map(ref mut arg_map) = arg else {
            continue;
        };

        let mut urn_str: Option<String> = None;
        let mut value_snapshot: Option<ciborium::Value> = None;
        for (k, v) in arg_map.iter() {
            if let ciborium::Value::Text(key) = k {
                match key.as_str() {
                    "media_urn" => {
                        if let ciborium::Value::Text(s) = v {
                            urn_str = Some(s.clone());
                        }
                    }
                    "value" => value_snapshot = Some(v.clone()),
                    _ => {}
                }
            }
        }

        let (Some(urn_str), Some(value)) = (urn_str, value_snapshot) else {
            continue;
        };

        let arg_urn = MediaUrn::from_string(&urn_str).map_err(|e| {
            RuntimeError::Handler(format!("Invalid argument media URN '{}': {}", urn_str, e))
        })?;

        if !file_path_base.accepts(&arg_urn) {
            continue;
        }

        // Look up the cap's arg definition by URN equivalence (NOT string
        // compare) — the arg we received may carry the same tags in a
        // different textual order.
        let arg_def = arg_defs.iter().find_map(|(parsed, info)| {
            if parsed.is_equivalent(&arg_urn) {
                Some(info)
            } else {
                None
            }
        });

        let Some(arg_def) = arg_def else {
            // File-path arg with no matching definition: leave it alone.
            continue;
        };

        // Args without a stdin source pass the path bytes through verbatim
        // — the handler reads them itself (rare but legal).
        let Some(ref stdin_target) = arg_def.stdin_target else {
            continue;
        };

        let paths = expand_file_path_value(&value, &urn_str, is_cli_mode)?;

        if !arg_def.is_sequence {
            if paths.len() != 1 {
                return Err(RuntimeError::Handler(format!(
                    "File-path arg '{}' declared is_sequence=false resolved to {} files; \
                     expected exactly 1. CLI-mode dispatch should have iterated the \
                     handler across the expanded files before calling the runtime.",
                    urn_str,
                    paths.len()
                )));
            }
            let bytes = std::fs::read(&paths[0]).map_err(|e| {
                RuntimeError::Handler(format!(
                    "Failed to read file '{}': {}",
                    paths[0].display(),
                    e
                ))
            })?;
            replace_arg_value(arg_map, ciborium::Value::Bytes(bytes), stdin_target.clone());
        } else {
            let mut items: Vec<ciborium::Value> = Vec::with_capacity(paths.len());
            for p in &paths {
                let bytes = std::fs::read(p).map_err(|e| {
                    RuntimeError::Handler(format!("Failed to read file '{}': {}", p.display(), e))
                })?;
                items.push(ciborium::Value::Bytes(bytes));
            }
            replace_arg_value(arg_map, ciborium::Value::Array(items), stdin_target.clone());
        }
    }

    // Validate: at least ONE argument must match the cap's declared in=spec,
    // unless the cap takes no input (in=media:void). After file-path
    // auto-conversion, an arg's media_urn may have been relabeled to the
    // arg-def's stdin-source target rather than the original
    // `media:file-path;...`, so we also accept any stdin-source target URN
    // as a valid match.
    let void_urn = MediaUrn::from_string("media:void")
        .map_err(|e| RuntimeError::Handler(format!("Invalid void URN literal: {}", e)))?;
    let is_void_input = expected_media_urn
        .as_ref()
        .is_some_and(|expected| expected.is_equivalent(&void_urn));

    if !is_void_input {
        // Collect all valid target URNs: in_spec + every arg-def's stdin
        // source target.
        let mut valid_targets: Vec<MediaUrn> = Vec::new();
        if let Some(ref expected) = expected_media_urn {
            valid_targets.push(expected.clone());
        }
        for (parsed, info) in &arg_defs {
            if let Some(ref stdin_urn_str) = info.stdin_target {
                if let Ok(stdin_urn) = MediaUrn::from_string(stdin_urn_str) {
                    valid_targets.push(stdin_urn);
                }
                // A live-feed reference stands for the input it names: its
                // slot carries the REFERENCE urn and the runtime resolves it
                // into the stdin target's content after this check (13.2
                // §Reference Media). Asked only for the content urn, a CLI
                // run handed a feed selector was refused as having no input.
                if parsed.is_live_feed() {
                    valid_targets.push(parsed.clone());
                }
            }
        }

        let mut found_matching_arg = false;
        for arg in &arguments {
            if let ciborium::Value::Map(map) = arg {
                for (k, v) in map {
                    if let (ciborium::Value::Text(key), ciborium::Value::Text(urn_str)) = (k, v) {
                        if key == "media_urn" {
                            if let Ok(arg_urn) = MediaUrn::from_string(urn_str) {
                                for target in &valid_targets {
                                    // Use is_comparable for discovery: are they on the same chain?
                                    if arg_urn.is_comparable(target) {
                                        found_matching_arg = true;
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    if found_matching_arg {
                        break;
                    }
                }
                if found_matching_arg {
                    break;
                }
            }
        }

        if !found_matching_arg {
            return Err(RuntimeError::Deserialize(format!(
                "No argument found matching expected input media type '{}' in CBOR arguments",
                expected_input
            )));
        }
    }

    // After file-path conversion and validation, return the full CBOR array
    // Handler will parse it and extract arguments by matching against in_spec
    let modified_cbor = ciborium::Value::Array(arguments);
    let mut serialized = Vec::new();
    ciborium::into_writer(&modified_cbor, &mut serialized).map_err(|e| {
        RuntimeError::Serialize(format!("Failed to serialize modified CBOR: {}", e))
    })?;

    Ok(serialized)
}

/// Compute the per-iteration CBOR argument payloads for a CLI invocation.
///
/// The input is the raw payload produced by `build_payload_from_cli` — a
/// CBOR array of `{media_urn, value}` maps where file-path values are still
/// raw path or glob strings.
///
/// Rules:
/// - An arg whose media URN specializes `media:file-path` is **iterable**
///   iff its arg-definition declares `is_sequence = false` **and** its raw
///   value expands to more than one concrete file.
/// - Zero iterable args → return the payload unchanged (single iteration).
/// - One iterable arg → return one payload per expanded file, each with the
///   iterable arg's value replaced by that single path as a `Text` value.
///   `extract_effective_payload` then reads the single file and emits bytes.
/// - Two or more iterable args → hard error: the ForEach axis is ambiguous
///   and there is no user-specified policy for a cartesian product.
fn build_cli_foreach_iterations(
    raw_payload: &[u8],
    cap: &Cap,
) -> Result<Vec<Vec<u8>>, RuntimeError> {
    let file_path_base = MediaUrn::from_string("media:file-path")
        .map_err(|e| RuntimeError::Handler(format!("Invalid file-path base pattern: {}", e)))?;

    let cbor_value: ciborium::Value = ciborium::from_reader(raw_payload)
        .map_err(|e| RuntimeError::Deserialize(format!("Failed to parse CBOR arguments: {}", e)))?;
    let arguments = match cbor_value {
        ciborium::Value::Array(ref arr) => arr.clone(),
        _ => {
            return Err(RuntimeError::Deserialize(
                "CBOR arguments must be an array".to_string(),
            ))
        }
    };

    // Build arg-def map for is_sequence lookup via URN equivalence.
    let arg_defs: Vec<(MediaUrn, bool)> = cap
        .get_args()
        .iter()
        .filter_map(|a| {
            MediaUrn::from_string(&a.media_urn)
                .ok()
                .map(|u| (u, a.is_sequence))
        })
        .collect();

    let mut iterable: Option<(usize, Vec<std::path::PathBuf>)> = None;
    for (idx, arg) in arguments.iter().enumerate() {
        let ciborium::Value::Map(arg_map) = arg else {
            continue;
        };
        let mut urn_str: Option<String> = None;
        let mut value: Option<ciborium::Value> = None;
        for (k, v) in arg_map {
            if let ciborium::Value::Text(key) = k {
                match key.as_str() {
                    "media_urn" => {
                        if let ciborium::Value::Text(s) = v {
                            urn_str = Some(s.clone());
                        }
                    }
                    "value" => value = Some(v.clone()),
                    _ => {}
                }
            }
        }
        let (Some(urn_str), Some(value)) = (urn_str, value) else {
            continue;
        };
        let arg_urn = MediaUrn::from_string(&urn_str).map_err(|e| {
            RuntimeError::Handler(format!("Invalid argument media URN '{}': {}", urn_str, e))
        })?;
        if !file_path_base.accepts(&arg_urn) {
            continue;
        }

        let is_sequence_arg = arg_defs
            .iter()
            .find(|(p, _)| p.is_equivalent(&arg_urn))
            .map(|(_, s)| *s)
            .unwrap_or(false);

        if is_sequence_arg {
            // Sequence args take multiple files as-is; no ForEach iteration.
            continue;
        }

        let paths = expand_file_path_value(&value, &urn_str, true)?;
        if paths.len() <= 1 {
            continue;
        }

        if iterable.is_some() {
            return Err(RuntimeError::Handler(
                "Multiple file-path arguments with is_sequence=false each resolved \
                 to more than one file; the ForEach axis is ambiguous. Declare at \
                 most one such arg as scalar, or mark additional args as \
                 is_sequence=true."
                    .to_string(),
            ));
        }
        iterable = Some((idx, paths));
    }

    let Some((idx, paths)) = iterable else {
        return Ok(vec![raw_payload.to_vec()]);
    };

    // Build N per-iteration payloads: clone the CBOR array, replace the
    // iterable arg's value at index `idx` with a single-path Text value.
    let mut out = Vec::with_capacity(paths.len());
    for path in paths {
        let mut args_for_iter = arguments.clone();
        if let ciborium::Value::Map(ref mut arg_map) = args_for_iter[idx] {
            for (k, v) in arg_map.iter_mut() {
                if let ciborium::Value::Text(key) = k {
                    if key == "value" {
                        *v = ciborium::Value::Text(path.to_string_lossy().into_owned());
                    }
                }
            }
        }
        let wrapped = ciborium::Value::Array(args_for_iter);
        let mut buf = Vec::new();
        ciborium::into_writer(&wrapped, &mut buf).map_err(|e| {
            RuntimeError::Serialize(format!("Failed to re-encode iter payload: {}", e))
        })?;
        out.push(buf);
    }

    Ok(out)
}

/// Expand a file-path arg value into a concrete list of filesystem paths.
///
/// The incoming value may be:
/// - `Bytes` or `Text` containing a single path or a single glob pattern
/// - `Array` of `Bytes`/`Text` items, each a path or a glob (CBOR mode only)
///
/// Globs (detected via `*`, `?`, or `[`) are expanded and the results filtered
/// to regular files. Literal paths must exist and point at a regular file.
/// Returns at least one path on success; empty matches fail hard so the
/// caller never has to guard against a silently-empty list.
fn expand_file_path_value(
    value: &ciborium::Value,
    urn_str: &str,
    is_cli_mode: bool,
) -> Result<Vec<std::path::PathBuf>, RuntimeError> {
    let raw_paths: Vec<String> = match value {
        ciborium::Value::Bytes(b) => vec![String::from_utf8_lossy(b).into_owned()],
        ciborium::Value::Text(t) => vec![t.clone()],
        ciborium::Value::Array(arr) => {
            if is_cli_mode {
                return Err(RuntimeError::Handler(format!(
                    "File-path arg '{}' received a CBOR Array value in CLI mode; CLI \
                     dispatch must expand globs before calling into the runtime",
                    urn_str
                )));
            }
            let mut paths = Vec::with_capacity(arr.len());
            for item in arr {
                match item {
                    ciborium::Value::Text(s) => paths.push(s.clone()),
                    ciborium::Value::Bytes(b) => {
                        paths.push(String::from_utf8_lossy(b).into_owned())
                    }
                    other => {
                        return Err(RuntimeError::Handler(format!(
                            "File-path arg '{}' array contained an unsupported CBOR item: {:?}",
                            urn_str, other
                        )));
                    }
                }
            }
            paths
        }
        other => {
            return Err(RuntimeError::Handler(format!(
                "File-path arg '{}' value must be Bytes, Text, or (CBOR mode) Array — got {:?}",
                urn_str, other
            )));
        }
    };

    let mut resolved: Vec<std::path::PathBuf> = Vec::new();
    for raw in &raw_paths {
        let is_glob = raw.contains('*') || raw.contains('?') || raw.contains('[');
        if is_glob {
            let paths = glob::glob(raw).map_err(|e| {
                RuntimeError::Handler(format!("Invalid glob pattern '{}': {}", raw, e))
            })?;
            let before = resolved.len();
            for p in paths {
                let p = p.map_err(|e| RuntimeError::Handler(format!("Glob error: {}", e)))?;
                if p.is_file() {
                    resolved.push(p);
                }
            }
            if resolved.len() == before {
                return Err(RuntimeError::Handler(format!(
                    "No files matched glob pattern '{}'",
                    raw
                )));
            }
        } else {
            let path = std::path::PathBuf::from(raw);
            if !path.exists() {
                return Err(RuntimeError::Handler(format!("File not found: '{}'", raw)));
            }
            if !path.is_file() {
                return Err(RuntimeError::Handler(format!(
                    "Path is not a regular file: '{}'",
                    raw
                )));
            }
            resolved.push(path);
        }
    }

    Ok(resolved)
}

/// Replace an argument map's `value` and `media_urn` entries in place. Used by
/// `extract_effective_payload` after reading file bytes so the downstream
/// handler sees the post-conversion URN, not the original `media:file-path`.
fn replace_arg_value(
    arg_map: &mut Vec<(ciborium::Value, ciborium::Value)>,
    new_value: ciborium::Value,
    new_media_urn: String,
) {
    for (k, v) in arg_map.iter_mut() {
        if let ciborium::Value::Text(key) = k {
            match key.as_str() {
                "value" => *v = new_value.clone(),
                "media_urn" => *v = ciborium::Value::Text(new_media_urn.clone()),
                _ => {}
            }
        }
    }
}

#[async_trait]
impl PeerInvoker for PeerInvokerImpl {
    fn call(&self, cap_urn: &str) -> Result<PeerCall, RuntimeError> {
        let request_id = MessageId::new_uuid();
        // Create tokio channel for response frames (unbounded to avoid backpressure issues)
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();

        // Register pending request before sending REQ
        {
            let mut pending = self.pending_requests.lock().unwrap();
            pending.insert(
                request_id.clone(),
                PendingPeerRequest {
                    sender,
                    origin_request_id: self.origin_request_id.clone(),
                    origin_routing_id: self.origin_routing_id.clone(),
                },
            );
        }

        // Send REQ with empty payload, stamped with parent_rid for cancel cascade
        let mut req_frame = Frame::req(request_id.clone(), cap_urn, vec![], "application/cbor");
        let mut meta = req_frame.meta.take().unwrap_or_default();
        meta.insert(
            "parent_rid".to_string(),
            match &self.origin_request_id {
                MessageId::Uuid(bytes) => ciborium::Value::Bytes(bytes.to_vec()),
                MessageId::Uint(n) => ciborium::Value::Integer((*n as i64).into()),
            },
        );
        req_frame.meta = Some(meta);
        self.output_tx.send(req_frame).map_err(|_| {
            self.pending_requests.lock().unwrap().remove(&request_id);
            RuntimeError::PeerRequest("Output channel closed".to_string())
        })?;

        // Create FrameSender for the PeerCall's arg OutputStreams
        let sender_arc: Arc<dyn FrameSender> = Arc::new(ChannelFrameSender {
            tx: self.output_tx.clone(),
            drops: Arc::clone(&self.drops),
        });

        Ok(PeerCall {
            sender: sender_arc,
            request_id,
            max_chunk: self.max_chunk,
            response_rx: Some(receiver),
            credit_router: Some(self.credit_router.clone()),
            initial_credit: self.initial_credit,
        })
    }
}

// =============================================================================
// DEMUX — splits a raw Frame channel into per-stream InputStream channels
// =============================================================================

/// Context for file-path auto-conversion in the Demux.
struct FilePathContext {
    file_path_pattern: MediaUrn,
    cap_urn: String,
    manifest: CapManifest,
}

impl FilePathContext {
    fn new(cap_urn: &str, manifest: CapManifest) -> Result<Self, RuntimeError> {
        Ok(Self {
            file_path_pattern: MediaUrn::from_string("media:file-path").map_err(|e| {
                RuntimeError::Handler(format!("Failed to create file-path pattern: {}", e))
            })?,
            cap_urn: cap_urn.to_string(),
            manifest,
        })
    }

    fn is_file_path(&self, media_urn_str: &str) -> bool {
        let arg_urn = match MediaUrn::from_string(media_urn_str) {
            Ok(u) => u,
            Err(_) => return false,
        };
        arg_urn.satisfies(&self.file_path_pattern)
    }

    /// Find a cap arg whose media URN is equivalent to the incoming URN.
    /// Uses `MediaUrn::is_equivalent` (tag-set equality) rather than string
    /// comparison so order-normalization and whitespace don't matter.
    fn find_arg<'a>(&'a self, incoming: &MediaUrn) -> Option<&'a CapArg> {
        let cap_def = self
            .manifest
            .all_caps()
            .into_iter()
            .find(|c| c.urn.to_string() == self.cap_urn)?;
        cap_def.args.iter().find(|a| {
            MediaUrn::from_string(&a.media_urn)
                .map(|arg_urn| arg_urn.is_equivalent(incoming))
                .unwrap_or(false)
        })
    }

    /// Given the media URN of an incoming file-path stream, return the
    /// matching arg's stdin-source target URN.
    fn resolve_stdin_urn(&self, file_path_media_urn: &str) -> Option<String> {
        let incoming = MediaUrn::from_string(file_path_media_urn).ok()?;
        let arg_def = self.find_arg(&incoming)?;
        arg_def.sources.iter().find_map(|s| {
            if let ArgSource::Stdin { stdin } = s {
                Some(stdin.clone())
            } else {
                None
            }
        })
    }

    /// Return the matching arg's `is_sequence` declaration. Defaults to
    /// `false` when no matching arg is found (the conservative scalar path).
    fn arg_is_sequence(&self, file_path_media_urn: &str) -> bool {
        let Ok(incoming) = MediaUrn::from_string(file_path_media_urn) else {
            return false;
        };
        self.find_arg(&incoming)
            .map(|a| a.is_sequence)
            .unwrap_or(false)
    }
}

/// Runtime-side context for LIVE-FEED reference resolution (13.2 §Reference
/// Media, live family) — the live sibling of [`FilePathContext`]. An
/// incoming stream whose media URN carries the `live` marker is a
/// reference: the demux accumulates its selector value, opens the feed
/// through the cartridge's own live families, and delivers an UNBOUNDED
/// SEQUENCE `InputStream` labeled with the arg's stdin content URN. A device
/// reference is refused: the host that runs the plan opens every device feed
/// and streams its items to the cap as an ordinary input stream (13.2 §Live
/// feeds). Opened feeds register their handles so a stop (a CloseStream to
/// the feed-bearing request) can close the tap and let the run drain (15.2
/// §Runs Stop).
pub(crate) struct LiveFeedContext {
    cap_urn: String,
    manifest: CapManifest,
    /// The families this runtime resolves: the cartridge's own.
    families: Arc<crate::bifaci::live_feed::LiveFamilies>,
    /// The runtime-wide overrun aggregate the opened feeds count into
    /// (rides heartbeat meta as `overruns_total`).
    overruns_total: Arc<std::sync::atomic::AtomicU64>,
    /// This request's open feed handles, shared with the runtime's per-rid
    /// registry (the stop path closes through the same Arc).
    handles: Arc<Mutex<Vec<crate::bifaci::live_feed::LiveFeedHandle>>>,
}

impl LiveFeedContext {
    fn new(
        cap_urn: &str,
        manifest: CapManifest,
        families: Arc<crate::bifaci::live_feed::LiveFamilies>,
        overruns_total: Arc<std::sync::atomic::AtomicU64>,
        handles: Arc<Mutex<Vec<crate::bifaci::live_feed::LiveFeedHandle>>>,
    ) -> Result<Self, RuntimeError> {
        // Store the CANONICAL rendering so the manifest lookup compares
        // canonical-to-canonical, independent of the caller's surface
        // spelling (tag order, quoting).
        let canonical = crate::CapUrn::from_string(cap_urn)
            .map_err(|e| {
                RuntimeError::Handler(format!(
                    "live-feed context: cap URN '{}' does not parse: {}",
                    cap_urn, e
                ))
            })?
            .to_string();
        Ok(Self {
            cap_urn: canonical,
            manifest,
            families,
            overruns_total,
            handles,
        })
    }

    /// Whether a stream labelled `media_urn_str` is a live reference this
    /// runtime opens as a source: a live reference no registered live output
    /// covers. A live output's reference is its selector record, which the
    /// output's opener cap is given as an argument (13.2 §Live outputs).
    fn is_live_feed(&self, media_urn_str: &str) -> bool {
        MediaUrn::from_string(media_urn_str)
            .map(|u| u.is_live_feed() && !self.families.is_output(&u))
            .unwrap_or(false)
    }

    fn find_arg<'a>(&'a self, incoming: &MediaUrn) -> Option<&'a CapArg> {
        let cap_def = self
            .manifest
            .all_caps()
            .into_iter()
            .find(|c| c.urn.to_string() == self.cap_urn)?;
        cap_def.args.iter().find(|a| {
            MediaUrn::from_string(&a.media_urn)
                .map(|arg_urn| arg_urn.is_equivalent(incoming))
                .unwrap_or(false)
        })
    }

    /// The cap's MAIN INPUT arg (the stdin-sourced arg carrying `in=`,
    /// via the encapsulated `CapArg::is_main_input` predicate) — the arg a
    /// transport-blind cap consumes a live feed's CONTENT through.
    fn find_main_input_arg(&self) -> Option<&CapArg> {
        let cap_def = self
            .manifest
            .all_caps()
            .into_iter()
            .find(|c| c.urn.to_string() == self.cap_urn)?;
        let cap_urn = crate::CapUrn::from_string(&self.cap_urn).ok()?;
        let in_spec = cap_urn.in_media_urn().ok()?;
        cap_def.args.iter().find(|a| a.is_main_input(&in_spec))
    }

    /// Resolve the live reference into an open feed and the InputStream
    /// delivering it, by one of two arg matches (13.2 §Reference Media):
    ///
    /// 1. **Explicit reference arg** — the cap declares an arg whose urn is
    ///    equivalent to the incoming reference (a cap that WANTS the feed,
    ///    e.g. `drain_feed`). The delivered stream is labeled with that
    ///    arg's declared stdin content urn.
    /// 2. **Main-input fallback** — the cap is transport-blind (a generic
    ///    consumer planned over the feed's CONTENT type): the reference
    ///    resolves against the cap's main input, and the registered
    ///    provider's `content_urn()` must CONFORM TO the main input's
    ///    declared urn. The delivered stream is labeled with the provider's
    ///    content urn (the more specific side of that conformance).
    ///
    /// Hard errors on: a device reference (the host that runs the plan opens
    /// every device feed, never a cartridge), no matching arg, an arg without
    /// a stdin source (a live reference MUST resolve to piped content), an
    /// arg not declared `is_sequence` (a feed is a sequence of items), a
    /// family whose content does not conform to the main input, an
    /// unparseable selector, or an opener failure.
    fn resolve(
        &self,
        stream_id: &str,
        reference_urn: &str,
        selector_bytes: &[u8],
    ) -> Result<InputStream, StreamError> {
        use crate::bifaci::live_feed::LiveFeedSelector;

        let incoming = MediaUrn::from_string(reference_urn)
            .map_err(|e| StreamError::Protocol(format!("invalid live-feed reference URN: {e}")))?;
        if crate::capture::content_urn_for(&incoming).is_some() {
            return Err(StreamError::Protocol(crate::bifaci::live_feed::device_feed_refused(reference_urn)));
        }

        // Which arg consumes this reference, and what content label the
        // delivered stream carries.
        let (arg, content_urn) = match self.find_arg(&incoming) {
            Some(explicit) => {
                let stdin_urn = explicit
                    .sources
                    .iter()
                    .find_map(|s| match s {
                        ArgSource::Stdin { stdin } => Some(stdin.clone()),
                        _ => None,
                    })
                    .ok_or_else(|| {
                        StreamError::Protocol(format!(
                            "live-feed arg '{}' on cap '{}' declares no stdin source — a live \
                             reference must resolve to piped content (13.2 §Reference Media)",
                            explicit.media_urn, self.cap_urn
                        ))
                    })?;
                (explicit, stdin_urn)
            }
            None => {
                let main = self.find_main_input_arg().ok_or_else(|| {
                    StreamError::Protocol(format!(
                        "cap '{}' declares no arg matching live-feed reference '{}' and no \
                         stdin-sourced main input to resolve it against",
                        self.cap_urn, reference_urn
                    ))
                })?;
                let provider_content =
                    self.families.content_urn_for(&incoming).ok_or_else(|| {
                        StreamError::Protocol(format!(
                            "live reference '{}' is in no live family this cartridge \
                             registered (13.2 §Reference Media)",
                            reference_urn
                        ))
                    })?;
                let content = MediaUrn::from_string(&provider_content).map_err(|e| {
                    StreamError::Protocol(format!(
                        "provider for '{}' declares an invalid content urn '{}': {e}",
                        reference_urn, provider_content
                    ))
                })?;
                let main_urn = MediaUrn::from_string(&main.media_urn).map_err(|e| {
                    StreamError::Protocol(format!(
                        "main input urn '{}' on cap '{}' is not a valid media URN: {e}",
                        main.media_urn, self.cap_urn
                    ))
                })?;
                // What a provider delivers is what its items are: a complete
                // thing, read with `satisfies`.
                if !content.satisfies(&main_urn) {
                    return Err(StreamError::Protocol(format!(
                        "live-feed reference '{}' delivers '{}' which does not fit \
                         cap '{}' main input '{}' — this machine cannot consume that feed",
                        reference_urn, provider_content, self.cap_urn, main.media_urn
                    )));
                }
                (main, provider_content)
            }
        };

        if !arg.is_sequence {
            return Err(StreamError::Protocol(format!(
                "live-feed arg '{}' on cap '{}' must declare is_sequence=true — a live \
                 feed is an unbounded SEQUENCE of items",
                arg.media_urn, self.cap_urn
            )));
        }
        let selector = LiveFeedSelector::parse(selector_bytes)
            .map_err(|e| StreamError::Protocol(e.to_string()))?;
        let opened = self
            .families
            .open(reference_urn, selector, Arc::clone(&self.overruns_total))
            .map_err(|e| StreamError::Protocol(e.to_string()))?;
        self.handles.lock().unwrap().push(
            opened
                .handle
                .for_stream(stream_id)
                .of_source(reference_urn, opened.stream_meta.as_ref()),
        );
        // A sequence input that streams is fed the feed live. One that does
        // not reads the feed whole (decision 23): its items are spooled as
        // they arrive, and given as one bounded sequence once the feed ends —
        // by its stop condition, its source's end, or a close.
        let (rx, unbounded) = if arg.streaming {
            (opened.rx, true)
        } else {
            (spool_feed_whole(opened.rx, reference_urn), false)
        };
        Ok(InputStream {
            media_urn: content_urn,
            stream_meta: opened.stream_meta,
            rx: InputRx::Bounded(rx),
            unbounded,
            grants: None,
        })
    }
}

/// How many spooled items wait for the op at a time when a feed read whole
/// is given to it.
const LIVE_SPOOL_DELIVERY_CAP: usize = 8;

/// The items of live feed `feed`, given whole once it has ended: each item
/// is written to a spool file as it arrives, never held in memory (L16), and
/// when the feed ends they are delivered in order, as one bounded sequence,
/// and the file removed. A feed that fails delivers its failure, and none of
/// its items.
fn spool_feed_whole(
    mut feed: tokio::sync::mpsc::Receiver<Result<(ciborium::Value, Option<StreamMeta>), StreamError>>,
    reference_urn: &str,
) -> tokio::sync::mpsc::Receiver<Result<(ciborium::Value, Option<StreamMeta>), StreamError>> {
    use std::io::{BufReader, BufWriter, Write};
    let (tx, rx) = tokio::sync::mpsc::channel(LIVE_SPOOL_DELIVERY_CAP);
    let reference = reference_urn.to_string();
    let path = std::env::temp_dir().join(format!("capdag-live-spool-{}", uuid::Uuid::new_v4()));
    std::thread::spawn(move || {
        let spool_failed = |what: String| StreamError::Protocol(format!(
            "the live feed '{reference}', read whole, could not be spooled to '{}': {what}",
            path.display()
        ));
        let spooled: Result<(), StreamError> = (|| {
            let file = std::fs::File::create(&path).map_err(|e| spool_failed(e.to_string()))?;
            let mut writer = BufWriter::new(file);
            while let Some(item) = feed.blocking_recv() {
                let (value, meta) = item?;
                let meta = match meta {
                    None => ciborium::Value::Null,
                    Some(meta) => ciborium::Value::Map(
                        meta.into_iter().map(|(key, value)| (ciborium::Value::Text(key), value)).collect(),
                    ),
                };
                ciborium::into_writer(&ciborium::Value::Array(vec![value, meta]), &mut writer)
                    .map_err(|e| spool_failed(e.to_string()))?;
            }
            writer.flush().map_err(|e| spool_failed(e.to_string()))
        })();
        if let Err(failure) = spooled {
            let _ = std::fs::remove_file(&path);
            let _ = tx.blocking_send(Err(failure));
            return;
        }
        let delivered: Result<(), StreamError> = (|| {
            let file = std::fs::File::open(&path).map_err(|e| spool_failed(e.to_string()))?;
            let mut reader = BufReader::new(file);
            loop {
                let entry: ciborium::Value = match ciborium::from_reader(&mut reader) {
                    Ok(entry) => entry,
                    Err(ciborium::de::Error::Io(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(()),
                    Err(e) => return Err(spool_failed(e.to_string())),
                };
                let ciborium::Value::Array(mut parts) = entry else {
                    return Err(spool_failed("a spooled item is no [value, meta] pair".to_string()));
                };
                let (Some(meta), Some(value), true) = (parts.pop(), parts.pop(), parts.is_empty()) else {
                    return Err(spool_failed("a spooled item is no [value, meta] pair".to_string()));
                };
                let meta = match meta {
                    ciborium::Value::Null => None,
                    ciborium::Value::Map(entries) => Some(
                        entries
                            .into_iter()
                            .map(|(key, value)| match key {
                                ciborium::Value::Text(key) => Ok((key, value)),
                                other => Err(spool_failed(format!("a spooled meta key is {other:?}, not text"))),
                            })
                            .collect::<Result<StreamMeta, StreamError>>()?,
                    ),
                    other => return Err(spool_failed(format!("a spooled meta is {other:?}, not a map"))),
                };
                if tx.blocking_send(Ok((value, meta))).is_err() {
                    // The op released the stream: nothing is left to give it.
                    return Ok(());
                }
            }
        })();
        let _ = std::fs::remove_file(&path);
        if let Err(failure) = delivered {
            let _ = tx.blocking_send(Err(failure));
        }
    });
    rx
}

/// Reassembly state for one sequence-mode input stream (`is_sequence = true`
/// on STREAM_START). Sequence producers (`emit_list_item`) CBOR-encode each
/// item once and split the encoded bytes across CHUNK frames at `max_chunk`
/// boundaries — a frame payload is a raw RFC 8742 fragment, NOT a
/// self-contained CBOR value. The demux must therefore buffer fragments and
/// decode at item granularity; decoding per frame fails with a CBOR
/// UnexpectedEof on any item larger than `max_chunk` (the bug class that
/// broke cap→cap forwarding of rendered page images).
struct SeqReassembly {
    /// Raw fragment bytes of the item currently being received.
    buf: Vec<u8>,
    /// Per-item metadata — carried on the item's FIRST fragment frame only
    /// (the `emit_list_item` contract), held until the item completes.
    item_meta: Option<StreamMeta>,
    /// Immediate-flush grant emitter for fragment continuation frames.
    /// Credit is frame-granular on the wire but the handler consumes (and
    /// grants) per ITEM; every fragment after an item's first frame is
    /// credited back here on arrival, so an item spanning more frames than
    /// the credit window can still finish arriving. `None` in uncredited
    /// contexts.
    fragment_grants: Option<InputGrantEmitter>,
}

/// Try to decode one self-delimiting CBOR item from the front of `buf`.
///
/// - `Ok(Some((value, consumed)))` — one complete item; `consumed` bytes used.
/// - `Ok(None)` — `buf` holds only a prefix of an item; wait for more frames.
///   (CBOR definite-length encoding is prefix-free, so a truncated item can
///   never mis-decode as a complete one.)
/// - `Err` — the bytes are not valid CBOR at all.
pub(crate) fn try_decode_sequence_item(buf: &[u8]) -> Result<Option<(ciborium::Value, usize)>, StreamError> {
    let mut cursor = std::io::Cursor::new(buf);
    match ciborium::from_reader::<ciborium::Value, _>(&mut cursor) {
        Ok(value) => Ok(Some((value, cursor.position() as usize))),
        Err(ciborium::de::Error::Io(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
            Ok(None)
        }
        Err(e) => Err(StreamError::Decode(e.to_string())),
    }
}

/// Demux for multi-stream mode (handler input).
/// Spawns a background tokio task that reads raw Frame channel and splits into
/// per-stream InputStream channels. Handles file-path interception.
///
/// Input: crossbeam channel of raw frames (fed by main loop's active_requests)
/// Output: tokio channels for async stream consumption
fn demux_multi_stream(
    raw_rx: crossbeam_channel::Receiver<Frame>,
    file_path_ctx: Option<FilePathContext>,
    live_feed_ctx: Option<LiveFeedContext>,
    credit: Option<InputCreditContext>,
) -> InputPackage {
    let (streams_tx, streams_rx) = tokio::sync::mpsc::unbounded_channel();

    let handle = tokio::task::spawn_blocking(move || {
        // Per-stream channels: stream_id → chunk sender (tokio unbounded for async recv)
        let mut stream_channels: HashMap<
            String,
            tokio::sync::mpsc::UnboundedSender<
                Result<(ciborium::Value, Option<StreamMeta>), StreamError>,
            >,
        > = HashMap::new();
        // File-path accumulators: stream_id → (media_urn, accumulated_chunk_payloads)
        let mut fp_accumulators: HashMap<String, (String, Vec<Vec<u8>>)> = HashMap::new();
        // Live-feed reference accumulators: stream_id → (reference_urn,
        // accumulated selector-value payloads). Resolved on STREAM_END
        // (mirrors the file-path pattern: the value is a small reference,
        // never the data).
        let mut lf_accumulators: HashMap<String, (String, Vec<Vec<u8>>)> = HashMap::new();
        // Per-stream credit windows (L10/L12). The window starts at the
        // negotiated initial_credit; handler consumption (grants) extends it; a
        // chunk arriving with nothing left of its window is a CREDIT_VIOLATION:
        // that stream is broken and delivers the error to whoever reads it; the
        // request goes on.
        // The demux itself never blocks — accounting keeps control frames
        // flowing regardless of data pressure.
        let mut stream_windows: HashMap<String, Arc<crate::bifaci::credit::CreditWindow>> =
            HashMap::new();
        // Sequence-mode streams: stream_id → item reassembly state (see
        // `SeqReassembly` — frame payloads are RFC 8742 fragments, decoded
        // at item granularity).
        let mut seq_reassembly: HashMap<String, SeqReassembly> = HashMap::new();
        // Whether the request's input channel closed before END: the runtime
        // closed it, because the request was cancelled or the connection
        // ended. Every other way out of the loop is END, an ERR, or an error
        // already delivered.
        let mut cut_short = false;
        // The call's frames in order, by the proved model (12.4): a frame out
        // of order breaks the whole input, delivered to the handler and to
        // every stream it is reading.
        let mut flow = crate::bifaci::request_state::ReceivedFlow::new();

        loop {
            let frame = match raw_rx.recv() {
                Ok(frame) => frame,
                Err(_) => {
                    cut_short = true;
                    break;
                }
            };
            if let Err(violation) = flow.receive(&frame) {
                for tx in stream_channels.values() {
                    let _ = tx.send(Err(StreamError::Protocol(violation.clone())));
                }
                let _ = streams_tx.send(Err(StreamError::Protocol(violation)));
                break;
            }
            match frame.frame_type {
                FrameType::StreamStart => {
                    let stream_id = match frame.stream_id.as_ref() {
                        Some(id) => id.clone(),
                        None => {
                            let _ = streams_tx.send(Err(StreamError::Protocol(
                                "STREAM_START missing stream_id".into(),
                            )));
                            break;
                        }
                    };
                    let media_urn = frame.media_urn.as_ref().cloned().unwrap_or_default();
                    // A request stream is an argument. Only a response stream
                    // says which output it is: one that does so here was
                    // routed or built wrong, and is not read as an argument.
                    if let Some(named) = frame.output_urn() {
                        let _ = streams_tx.send(Err(StreamError::Protocol(format!(
                            "request stream '{}' names an output ('{}'): a request stream is an argument",
                            stream_id, named
                        ))));
                        break;
                    }

                    // Check if file-path (only when FilePathContext provided)
                    let is_fp = file_path_ctx
                        .as_ref()
                        .map_or(false, |ctx| ctx.is_file_path(&media_urn));
                    // Check if live-feed reference (only when LiveFeedContext provided)
                    let is_lf = live_feed_ctx
                        .as_ref()
                        .map_or(false, |ctx| ctx.is_live_feed(&media_urn));

                    if is_fp {
                        fp_accumulators.insert(stream_id, (media_urn, Vec::new()));
                    } else if is_lf {
                        lf_accumulators.insert(stream_id, (media_urn, Vec::new()));
                    } else {
                        let (chunk_tx, chunk_rx) = tokio::sync::mpsc::unbounded_channel();
                        stream_channels.insert(stream_id.clone(), chunk_tx);
                        let grants = credit.as_ref().map(|ctx| {
                            let window = Arc::new(crate::bifaci::credit::CreditWindow::new(
                                ctx.initial_credit,
                            ));
                            stream_windows.insert(stream_id.clone(), Arc::clone(&window));
                            InputGrantEmitter {
                                sender: Arc::clone(&ctx.sender),
                                rid: ctx.rid.clone(),
                                xid: ctx.xid.clone(),
                                stream_id: Some(stream_id.clone()),
                                direction: crate::bifaci::frame::CreditDirection::Request,
                                window,
                            }
                        });
                        if frame.is_sequence.unwrap_or(false) {
                            seq_reassembly.insert(
                                stream_id.clone(),
                                SeqReassembly {
                                    buf: Vec::new(),
                                    item_meta: None,
                                    fragment_grants: grants.as_ref().map(|g| g.fragment_sibling()),
                                },
                            );
                        }
                        let input_stream = InputStream {
                            media_urn,
                            stream_meta: frame.meta,
                            rx: InputRx::Unbounded(chunk_rx),
                            unbounded: frame.unbounded.unwrap_or(false),
                            grants,
                        };
                        if streams_tx.send(Ok(input_stream)).is_err() {
                            break; // Handler dropped InputPackage
                        }
                    }
                }

                FrameType::Chunk => {
                    let stream_id = frame.stream_id.as_ref().cloned().unwrap_or_default();

                    // File-path accumulation? The demux itself consumes these
                    // chunks (they never reach the handler), so the sender's
                    // window is replenished implicitly by the accumulator
                    // being unbounded-in-practice: fp streams carry short
                    // path strings, never bulk data, and are consumed on
                    // arrival — no violation accounting needed.
                    if let Some((_, ref mut chunks)) = fp_accumulators.get_mut(&stream_id) {
                        if let Some(payload) = frame.payload {
                            chunks.push(payload);
                        }
                        continue;
                    }
                    // Live-feed reference accumulation — same contract as
                    // file paths: the demux consumes the small selector
                    // value; it never reaches the handler.
                    if let Some((_, ref mut chunks)) = lf_accumulators.get_mut(&stream_id) {
                        if let Some(payload) = frame.payload {
                            chunks.push(payload);
                        }
                        continue;
                    }

                    // Credit-violation check (L12): a chunk arriving with nothing
                    // left of its window is a CREDIT_VIOLATION: that stream is
                    // broken and delivers the error to whoever reads it; the
                    // request goes on.
                    if let Some(window) = stream_windows.get(&stream_id) {
                        if window.arrive().is_err() {
                            if let Some(tx) = stream_channels.get(&stream_id) {
                                let _ = tx.send(Err(StreamError::Protocol(format!(
                                    "CREDIT_VIOLATION: chunk received beyond the granted window on stream {} (L12)",
                                    stream_id
                                ))));
                            }
                            continue;
                        }
                    }

                    // Regular stream — decode CBOR and forward with per-chunk meta
                    if let Some(tx) = stream_channels.get(&stream_id) {
                        if let Some(payload) = frame.payload {
                            // Checksum validation (MANDATORY in protocol v2)
                            let expected_checksum = match frame.checksum {
                                Some(c) => c,
                                None => {
                                    let _ = tx.send(Err(StreamError::Protocol(
                                        "CHUNK frame missing required checksum field".to_string(),
                                    )));
                                    continue;
                                }
                            };
                            let actual = Frame::compute_checksum(&payload);
                            if actual != expected_checksum {
                                let _ = tx.send(Err(StreamError::Protocol(format!(
                                    "Checksum mismatch: expected={}, actual={}",
                                    expected_checksum, actual
                                ))));
                                continue;
                            }
                            let chunk_meta = frame.meta;
                            if let Some(seq) = seq_reassembly.get_mut(&stream_id) {
                                // Sequence stream: the payload is a raw RFC 8742
                                // fragment. Buffer it and deliver at ITEM
                                // granularity (see `SeqReassembly`).
                                if seq.buf.is_empty() {
                                    // First fragment of a new item carries the
                                    // per-item metadata (emit_list_item contract).
                                    seq.item_meta = chunk_meta;
                                } else if let Some(g) = seq.fragment_grants.as_mut() {
                                    // Continuation fragment: credit it back
                                    // immediately — the handler grants one frame
                                    // per consumed ITEM, so without this an item
                                    // spanning more frames than the credit window
                                    // could never finish arriving.
                                    g.continued();
                                }
                                seq.buf.extend_from_slice(&payload);
                                loop {
                                    match try_decode_sequence_item(&seq.buf) {
                                        Ok(Some((value, consumed))) => {
                                            seq.buf.drain(..consumed);
                                            let meta = seq.item_meta.take();
                                            let _ = tx.send(Ok((value, meta)));
                                            if seq.buf.is_empty() {
                                                break;
                                            }
                                        }
                                        Ok(None) => break, // prefix — need more frames
                                        Err(e) => {
                                            let _ = tx.send(Err(e));
                                            seq.buf.clear();
                                            break;
                                        }
                                    }
                                }
                            } else {
                                // Scalar stream: every frame payload is a
                                // self-contained CBOR value (`write` wraps each
                                // piece as its own Value::Bytes).
                                match ciborium::from_reader::<ciborium::Value, _>(&payload[..]) {
                                    Ok(value) => {
                                        let _ = tx.send(Ok((value, chunk_meta)));
                                    }
                                    Err(e) => {
                                        let _ = tx.send(Err(StreamError::Decode(e.to_string())));
                                    }
                                }
                            }
                        }
                    }
                }

                FrameType::StreamEnd => {
                    let stream_id = frame.stream_id.as_ref().cloned().unwrap_or_default();

                    // Live-feed reference ended — resolve: open the feed
                    // through the registered family and deliver the
                    // unbounded sequence stream (13.2 §Reference Media).
                    if let Some((reference_urn, chunks)) = lf_accumulators.remove(&stream_id) {
                        let ctx = match live_feed_ctx.as_ref() {
                            Some(ctx) => ctx,
                            None => continue,
                        };
                        // Decode accumulated payloads → selector bytes (the
                        // same value-decode contract as file paths).
                        let mut selector_bytes = Vec::new();
                        for chunk_payload in &chunks {
                            match ciborium::from_reader::<ciborium::Value, _>(&chunk_payload[..]) {
                                Ok(ciborium::Value::Bytes(b)) => selector_bytes.extend(b),
                                Ok(ciborium::Value::Text(t)) => selector_bytes.extend(t.into_bytes()),
                                Ok(other) => {
                                    let mut buf = Vec::new();
                                    let _ = ciborium::into_writer(&other, &mut buf);
                                    selector_bytes.extend(buf);
                                }
                                Err(_) => selector_bytes.extend(chunk_payload),
                            }
                        }
                        match ctx.resolve(&stream_id, &reference_urn, &selector_bytes) {
                            Ok(input_stream) => {
                                if streams_tx.send(Ok(input_stream)).is_err() {
                                    break;
                                }
                            }
                            Err(e) => {
                                let _ = streams_tx.send(Err(e));
                                break;
                            }
                        }
                        continue;
                    }

                    // File-path stream ended — read file and deliver
                    if let Some((media_urn, chunks)) = fp_accumulators.remove(&stream_id) {
                        let ctx = match file_path_ctx.as_ref() {
                            Some(ctx) => ctx,
                            None => continue,
                        };

                        // Concatenate accumulated CBOR payloads → decode each as Value::Bytes → get path bytes
                        let mut path_bytes = Vec::new();
                        for chunk_payload in &chunks {
                            match ciborium::from_reader::<ciborium::Value, _>(&chunk_payload[..]) {
                                Ok(ciborium::Value::Bytes(b)) => path_bytes.extend(b),
                                Ok(ciborium::Value::Text(s)) => path_bytes.extend(s.into_bytes()),
                                Ok(other) => {
                                    let mut buf = Vec::new();
                                    let _ = ciborium::into_writer(&other, &mut buf);
                                    path_bytes.extend(buf);
                                }
                                Err(_) => {
                                    // Raw bytes (not CBOR-encoded)
                                    path_bytes.extend(chunk_payload);
                                }
                            }
                        }

                        // If the arg has a stdin source, read the file(s)
                        // and relabel. If not, pass through the file path as
                        // a plain value.
                        //
                        // Cardinality is driven by the arg's `is_sequence`
                        // declaration. Scalar args read one file; sequence
                        // args read N files and emit each as its own CHUNK
                        // (sequence mode on the output stream).
                        if let Some(resolved_urn) = ctx.resolve_stdin_urn(&media_urn) {
                            let is_sequence_arg = ctx.arg_is_sequence(&media_urn);
                            let paths_raw = String::from_utf8_lossy(&path_bytes).into_owned();
                            let candidates: Vec<String> = if is_sequence_arg {
                                // Sequence arg: allow a newline-separated list
                                // of paths or globs (plain text, no CBOR wrapping).
                                paths_raw
                                    .lines()
                                    .map(|s| s.trim().to_string())
                                    .filter(|s| !s.is_empty())
                                    .collect()
                            } else {
                                vec![paths_raw]
                            };

                            let mut resolved: Vec<std::path::PathBuf> = Vec::new();
                            let mut expansion_error: Option<String> = None;
                            for raw in &candidates {
                                let is_glob =
                                    raw.contains('*') || raw.contains('?') || raw.contains('[');
                                if is_glob {
                                    match glob::glob(raw) {
                                        Ok(paths) => {
                                            let before = resolved.len();
                                            for p in paths {
                                                match p {
                                                    Ok(p) if p.is_file() => resolved.push(p),
                                                    Ok(_) => {}
                                                    Err(e) => {
                                                        expansion_error =
                                                            Some(format!("Glob error: {}", e));
                                                        break;
                                                    }
                                                }
                                            }
                                            if expansion_error.is_none() && resolved.len() == before
                                            {
                                                expansion_error = Some(format!(
                                                    "No files matched glob pattern '{}'",
                                                    raw
                                                ));
                                            }
                                        }
                                        Err(e) => {
                                            expansion_error = Some(format!(
                                                "Invalid glob pattern '{}': {}",
                                                raw, e
                                            ));
                                        }
                                    }
                                } else {
                                    let p = std::path::PathBuf::from(raw);
                                    if !p.exists() {
                                        expansion_error =
                                            Some(format!("File not found: '{}'", raw));
                                    } else if !p.is_file() {
                                        expansion_error =
                                            Some(format!("Path is not a regular file: '{}'", raw));
                                    } else {
                                        resolved.push(p);
                                    }
                                }
                                if expansion_error.is_some() {
                                    break;
                                }
                            }

                            if let Some(err) = expansion_error {
                                let _ = streams_tx.send(Err(StreamError::Io(err)));
                                break;
                            }

                            if !is_sequence_arg && resolved.len() != 1 {
                                let _ = streams_tx.send(Err(StreamError::Protocol(format!(
                                    "File-path arg with is_sequence=false resolved to {} files; \
                                     expected exactly 1. Sender must declare is_sequence=true to send multiple files.",
                                    resolved.len()
                                ))));
                                break;
                            }

                            let (chunk_tx, chunk_rx) = tokio::sync::mpsc::unbounded_channel();
                            let mut send_failed = false;
                            for path in &resolved {
                                match std::fs::read(path) {
                                    Ok(bytes) => {
                                        if chunk_tx
                                            .send(Ok((ciborium::Value::Bytes(bytes), None)))
                                            .is_err()
                                        {
                                            send_failed = true;
                                            break;
                                        }
                                    }
                                    Err(e) => {
                                        let _ = chunk_tx.send(Err(StreamError::Io(format!(
                                            "Failed to read file '{}': {}",
                                            path.display(),
                                            e
                                        ))));
                                        send_failed = true;
                                        break;
                                    }
                                }
                            }
                            drop(chunk_tx);

                            if send_failed {
                                break;
                            }

                            let input_stream = InputStream {
                                media_urn: resolved_urn,
                                stream_meta: None,
                                rx: InputRx::Unbounded(chunk_rx),
                                // Materialized from local files before delivery —
                                // bounded and already fully buffered; no grants.
                                unbounded: false,
                                grants: None,
                            };
                            if streams_tx.send(Ok(input_stream)).is_err() {
                                break;
                            }
                        } else {
                            // No stdin source — pass through the path bytes as-is
                            let (chunk_tx, chunk_rx) = tokio::sync::mpsc::unbounded_channel();
                            let _ = chunk_tx.send(Ok((ciborium::Value::Bytes(path_bytes), None)));
                            drop(chunk_tx);
                            let input_stream = InputStream {
                                media_urn: media_urn.clone(),
                                stream_meta: None,
                                rx: InputRx::Unbounded(chunk_rx),
                                unbounded: false,
                                grants: None,
                            };
                            if streams_tx.send(Ok(input_stream)).is_err() {
                                break;
                            }
                        }
                    } else {
                        // Sequence stream ending mid-item is a truncation —
                        // surface it, never silently drop the partial item.
                        if let Some(seq) = seq_reassembly.remove(&stream_id) {
                            if !seq.buf.is_empty() {
                                if let Some(tx) = stream_channels.get(&stream_id) {
                                    let _ = tx.send(Err(StreamError::Decode(format!(
                                        "sequence stream ended mid-item: {} trailing bytes \
                                         do not form a complete CBOR item",
                                        seq.buf.len()
                                    ))));
                                }
                            }
                        }
                        // Regular stream ended — close per-stream channel
                        stream_channels.remove(&stream_id);
                    }
                }

                FrameType::End => {
                    // All streams done
                    break;
                }

                FrameType::Err => {
                    let error = match remote_error(&frame) {
                        Ok(error) => error,
                        Err(message) => {
                            for (_, tx) in &stream_channels {
                                let _ = tx.send(Err(StreamError::Protocol(message.clone())));
                            }
                            let _ = streams_tx.send(Err(StreamError::Protocol(message)));
                            break;
                        }
                    };
                    // Error all open streams
                    for (_, tx) in &stream_channels {
                        let _ = tx.send(Err(error.clone()));
                    }
                    stream_channels.clear();
                    let _ = streams_tx.send(Err(error));
                    break;
                }

                _ => {
                    // Ignore LOG, HEARTBEAT, etc.
                }
            }
        }
        if cut_short {
            // The input stopped before END: cancelled, or the connection
            // ended. Every open stream errors rather than ending, and so does
            // the package — dropping the channels alone reads as completion.
            for tx in stream_channels.values() {
                let _ = tx.send(Err(StreamError::Abandoned));
            }
            let _ = streams_tx.send(Err(StreamError::Abandoned));
        }
        // Dropping stream_channels closes all per-stream channels
        drop(stream_channels);
    });

    InputPackage {
        rx: streams_rx,
        _demux_handle: Some(handle),
    }
}

/// What a peer response's streams are credited with: one grant emitter per
/// stream, each naming the stream it credits.
struct PeerGrantSource {
    sender: Arc<dyn FrameSender>,
    rid: MessageId,
    initial_credit: u64,
}

impl PeerGrantSource {
    fn for_stream(&self, stream_id: &str) -> InputGrantEmitter {
        InputGrantEmitter {
            sender: Arc::clone(&self.sender),
            rid: self.rid.clone(),
            xid: None,
            stream_id: Some(stream_id.to_string()),
            // Peer-response consumption credits the CALLEE's output streams —
            // response direction, routed toward the handler (L11).
            direction: crate::bifaci::frame::CreditDirection::Response,
            // The callee's send window was negotiated on ITS link, which this
            // side cannot see: arriving chunks are not checked against this
            // window, which only paces the grants for what is consumed.
            window: Arc::new(crate::bifaci::credit::CreditWindow::new(self.initial_credit)),
        }
    }
}

/// One stream of a peer response.
struct PeerStream {
    /// The output the stream named. `None`: the main output's stream.
    output: Option<String>,
    /// Sequence reassembly, for a stream started with is_sequence=true.
    /// Sequence frame payloads are RFC 8742 fragments — decoded at item
    /// granularity.
    seq: Option<SeqReassembly>,
    grants: Option<SharedGrants>,
}

impl PeerStream {
    fn item(
        &self,
        item: Result<ciborium::Value, StreamError>,
        meta: Option<StreamMeta>,
    ) -> (PeerResponseItem, Option<SharedGrants>) {
        let item = match &self.output {
            None => PeerResponseItem::Data(item, meta),
            Some(output) => PeerResponseItem::Output {
                output: output.clone(),
                item,
                meta,
            },
        };
        (item, self.grants.clone())
    }
}

/// Demux for a peer call's response.
///
/// A response has one stream per output the callee's cap answers on. The
/// stream that names no output is its MAIN output: its items are the
/// response's `PeerResponseItem::Data`. A stream that names an output yields
/// `PeerResponseItem::Output` items tagged with it, so a caller that never
/// heard of the callee's other outputs still reads the cap's answer and
/// nothing else. The response ends at the request's END or ERR — not at a
/// stream's end, which only ends that stream.
///
/// Returns immediately — LOG frames are delivered in real-time as they arrive,
/// not blocked until the first data frame. This is critical for keeping the
/// engine's activity timer alive during long peer calls (e.g., model downloads).
fn demux_peer_response(
    mut raw_rx: tokio::sync::mpsc::UnboundedReceiver<Frame>,
    grants: Option<PeerGrantSource>,
) -> PeerResponse {
    let (item_tx, item_rx) = tokio::sync::mpsc::unbounded_channel();

    tokio::spawn(async move {
        let mut streams: HashMap<String, PeerStream> = HashMap::new();
        let protocol = |message: String| (PeerResponseItem::Data(Err(StreamError::Protocol(message)), None), None);
        // The response's frames in order, by the proved model (12.4).
        let mut flow = crate::bifaci::request_state::ReceivedFlow::new();
        loop {
            // A response channel that closes before the response's END was
            // cut short — the peer call was cancelled, or the connection
            // ended. It errors: a cut-short response never reads as complete.
            let Some(frame) = raw_rx.recv().await else {
                let _ = item_tx.send((PeerResponseItem::Data(Err(StreamError::Abandoned), None), None));
                break;
            };
            if let Err(violation) = flow.receive(&frame) {
                let _ = item_tx.send(protocol(violation));
                break;
            }
            match frame.frame_type {
                FrameType::StreamStart => {
                    let Some(stream_id) = frame.stream_id.clone() else {
                        let _ = item_tx.send(protocol("STREAM_START missing stream_id".to_string()));
                        break;
                    };
                    // Fragment crediting for sequence-mode streams (same
                    // scheme as `demux_multi_stream`): the caller grants one
                    // frame per consumed ITEM, so continuation fragments are
                    // credited back on arrival here.
                    let emitter = grants.as_ref().map(|source| source.for_stream(&stream_id));
                    let seq = frame.is_sequence.unwrap_or(false).then(|| SeqReassembly {
                        buf: Vec::new(),
                        item_meta: None,
                        fragment_grants: emitter.as_ref().map(|g| g.fragment_sibling()),
                    });
                    let stream = PeerStream {
                        output: frame.output.clone(),
                        seq,
                        grants: emitter.map(|g| Arc::new(Mutex::new(g))),
                    };
                    if streams.insert(stream_id.clone(), stream).is_some() {
                        let _ = item_tx.send(protocol(format!(
                            "a second STREAM_START for stream '{}'",
                            stream_id
                        )));
                        break;
                    }
                }
                FrameType::Chunk => {
                    let Some(stream) = frame.stream_id.as_ref().and_then(|id| streams.get_mut(id)) else {
                        let _ = item_tx.send(protocol(format!(
                            "CHUNK for a stream that was not started ('{}')",
                            frame.stream_id.clone().unwrap_or_default()
                        )));
                        break;
                    };
                    if let Some(payload) = frame.payload {
                        // Checksum validation (mandatory)
                        let expected_checksum = match frame.checksum {
                            Some(c) => c,
                            None => {
                                let _ = item_tx.send(stream.item(
                                    Err(StreamError::Protocol(
                                        "CHUNK frame missing required checksum field".to_string(),
                                    )),
                                    None,
                                ));
                                continue;
                            }
                        };
                        let actual = Frame::compute_checksum(&payload);
                        if actual != expected_checksum {
                            let _ = item_tx.send(stream.item(
                                Err(StreamError::Protocol(format!(
                                    "Checksum mismatch: expected={}, actual={}",
                                    expected_checksum, actual
                                ))),
                                None,
                            ));
                            continue;
                        }
                        let chunk_meta = frame.meta;
                        if stream.seq.is_some() {
                            let mut decoded = Vec::new();
                            let seq = stream.seq.as_mut().expect("checked above");
                            if seq.buf.is_empty() {
                                seq.item_meta = chunk_meta;
                            } else if let Some(g) = seq.fragment_grants.as_mut() {
                                g.continued();
                            }
                            seq.buf.extend_from_slice(&payload);
                            loop {
                                match try_decode_sequence_item(&seq.buf) {
                                    Ok(Some((value, consumed))) => {
                                        seq.buf.drain(..consumed);
                                        decoded.push((Ok(value), seq.item_meta.take()));
                                        if seq.buf.is_empty() {
                                            break;
                                        }
                                    }
                                    Ok(None) => break, // prefix — need more frames
                                    Err(e) => {
                                        decoded.push((Err(e), None));
                                        seq.buf.clear();
                                        break;
                                    }
                                }
                            }
                            for (item, meta) in decoded {
                                let _ = item_tx.send(stream.item(item, meta));
                            }
                        } else {
                            let item = ciborium::from_reader::<ciborium::Value, _>(&payload[..])
                                .map_err(|e| StreamError::Decode(e.to_string()));
                            let meta = if item.is_ok() { chunk_meta } else { None };
                            let _ = item_tx.send(stream.item(item, meta));
                        }
                    }
                }
                FrameType::Log => {
                    let _ = item_tx.send((PeerResponseItem::Log(frame), None));
                }
                FrameType::StreamEnd => {
                    // The end of one stream. The response goes on until END.
                    if let Some(stream) = frame.stream_id.as_ref().and_then(|id| streams.get_mut(id)) {
                        if let Some(seq) = stream.seq.take() {
                            if !seq.buf.is_empty() {
                                let _ = item_tx.send(stream.item(
                                    Err(StreamError::Decode(format!(
                                        "sequence stream ended mid-item: {} trailing bytes \
                                         do not form a complete CBOR item",
                                        seq.buf.len()
                                    ))),
                                    None,
                                ));
                            }
                        }
                    }
                }
                // Every stream has ended by now: END with one open is refused
                // by the order check above.
                FrameType::End => break,
                FrameType::Err => {
                    let error = match remote_error(&frame) {
                        Ok(error) => error,
                        Err(message) => {
                            let _ = item_tx.send(protocol(message));
                            break;
                        }
                    };
                    let _ = item_tx.send((PeerResponseItem::Data(Err(error), None), None));
                    break;
                }
                _ => {}
            }
        }
    });

    PeerResponse {
        rx: item_rx,
        grants: Vec::new(),
    }
}

// =============================================================================
// ACTIVE REQUEST TRACKING
// =============================================================================

/// Tracks an active incoming request. Reader loop routes frames here.
struct ActiveRequest {
    raw_tx: crossbeam_channel::Sender<Frame>,
}

/// A queued incoming request waiting for a handler slot.
/// The crossbeam sender is in `active_requests` for frame routing.
/// The receiver is held here until the handler is spawned.
struct QueuedRequest {
    factory: OpFactory,
    cap_urn: String,
    /// The registered handler pattern (canonical) serving this request —
    /// the singleton pool it queues on and the key of its pool chain.
    pattern: String,
    /// Global arrival ticket: cross-cap admission is FIFO by this.
    ticket: u64,
    routing_id: Option<MessageId>,
    request_id: MessageId,
    raw_rx: crossbeam_channel::Receiver<Frame>,
}

/// The runtime's materialized concurrency pools (see `bifaci::pools`): one
/// singleton pool per registered handler pattern, every declared shared
/// pool from the manifest, and `all`.
///
/// Who is admitted, and when, is the proved model's decision
/// (`formal/CapDAG/Bifaci/Pools.lean`): `state` is its picture of this
/// cartridge — each pool's limit and how many requests hold a slot in it, and
/// the line of waiters in order of arrival. A request is admitted through EVERY
/// pool in its chain or it waits, never half-admitted; and whenever anything
/// changes, the first waiter whose whole chain has room goes next. This struct
/// keeps what the model has no use for: the three numbers each pool carries on
/// the wire, and the queued requests themselves.
pub(crate) struct RuntimePools {
    state: crate::formal::bifaci::pools::State,
    /// Each pool's wire numbers and members, by pool name.
    meta: std::collections::BTreeMap<String, PoolMeta>,
    /// Registered handler pattern (canonical) → its pool chain in admission
    /// order: singleton, declared pools containing it, `all`.
    chains: HashMap<String, Vec<String>>,
    /// The requests in line, by the ticket the model gave each.
    waiting: HashMap<u64, QueuedRequest>,
}

#[derive(Debug)]
struct PoolMeta {
    declared: u64,
    configured: u64,
    /// Cartridge self-report; `None` = static (the normal case). Written
    /// only through [`PoolHandle::set`].
    available: Option<u64>,
    /// Member patterns (shared pools and `all`); singletons empty.
    members: Vec<String>,
}

impl PoolMeta {
    fn effective(&self) -> u64 {
        crate::bifaci::pools::effective_capacity(self.configured, self.available)
    }
}

/// What became of a request that arrived.
enum Arrived {
    /// Its chain had room: it holds its slots, and is handed back to be run.
    Admitted(QueuedRequest),
    /// It is in line, at this position (from 1) among the requests waiting on
    /// its own cap.
    Queued { position: usize },
}

impl std::fmt::Debug for RuntimePools {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // QueuedRequest carries an opaque factory; the line is the model's.
        f.debug_struct("RuntimePools")
            .field("state", &self.state)
            .field("meta", &self.meta)
            .field("chains", &self.chains)
            .finish()
    }
}

/// A count out of the model that was put in as a `u64`, or counts something
/// this process holds in memory.
fn pool_count(n: &lungo::Nat) -> u64 {
    n.to_u64()
        .unwrap_or_else(|| panic!("pool count {n} exceeds u64"))
}

impl RuntimePools {
    /// Materialize the pools from the registered handler patterns and the
    /// manifest's declarations. Hard errors, never coercion: an invalid
    /// registered pattern, or a declaration cap that matches no registered
    /// pattern, is a cartridge-author bug named precisely.
    fn init(
        handler_patterns: &[String],
        declarations: &crate::bifaci::pools::PoolDeclarations,
    ) -> Result<Self, String> {
        use crate::formal::bifaci::pools::state;
        let mut patterns = Vec::with_capacity(handler_patterns.len());
        for raw in handler_patterns {
            let urn = CapUrn::from_string(raw)
                .map_err(|e| format!("registered handler pattern '{raw}' is not a valid cap URN: {e}"))?;
            let canon = urn.to_string();
            if patterns.contains(&canon) {
                return Err(format!("handler pattern '{canon}' is registered twice"));
            }
            patterns.push(canon);
        }
        let resolve = |declared_cap: &str| -> Result<String, String> {
            let urn = CapUrn::from_string(declared_cap)
                .map_err(|e| format!("pool declaration cap '{declared_cap}' is not a valid cap URN: {e}"))?;
            let canon = urn.to_string();
            if !patterns.iter().any(|p| p == &canon) {
                return Err(format!(
                    "pool declaration references cap '{canon}' but no handler is registered \
                     under it — pool declarations bind to the caps the runtime actually serves"
                ));
            }
            Ok(canon)
        };

        // Singletons in registration order, declared pools in name order, then
        // `all`: the order the pools are listed in everywhere after.
        let mut order: Vec<String> = Vec::new();
        let mut meta = std::collections::BTreeMap::new();
        for pattern in &patterns {
            let declared = declarations
                .capacities
                .get(pattern)
                .copied()
                .unwrap_or(crate::bifaci::pools::CAPACITY_UNLIMITED);
            meta.insert(
                pattern.clone(),
                PoolMeta { declared, configured: declared, available: None, members: Vec::new() },
            );
            order.push(pattern.clone());
        }
        let mut resolved_shared: Vec<(String, Vec<String>)> = Vec::new();
        for (name, members) in &declarations.pools {
            let mut resolved = Vec::with_capacity(members.len());
            for member in members {
                resolved.push(resolve(member)?);
            }
            let declared = declarations
                .capacities
                .get(name)
                .copied()
                .unwrap_or(crate::bifaci::pools::CAPACITY_UNLIMITED);
            meta.insert(
                name.clone(),
                PoolMeta { declared, configured: declared, available: None, members: resolved.clone() },
            );
            order.push(name.clone());
            resolved_shared.push((name.clone(), resolved));
        }
        for key in declarations.capacities.keys() {
            if key != crate::bifaci::pools::POOL_ALL
                && !meta.contains_key(key)
                && !CapUrn::from_string(key).map(|u| patterns.contains(&u.to_string())).unwrap_or(false)
            {
                return Err(format!(
                    "declared capacity for '{key}' names neither a registered cap, a declared \
                     pool, nor '{}'",
                    crate::bifaci::pools::POOL_ALL
                ));
            }
        }
        let all_declared = declarations
            .capacities
            .get(crate::bifaci::pools::POOL_ALL)
            .copied()
            .unwrap_or(crate::bifaci::pools::CAPACITY_UNLIMITED);
        meta.insert(
            crate::bifaci::pools::POOL_ALL.to_string(),
            PoolMeta {
                declared: all_declared,
                configured: all_declared,
                available: None,
                members: patterns.clone(),
            },
        );
        order.push(crate::bifaci::pools::POOL_ALL.to_string());

        let mut pools = state::empty();
        for name in &order {
            pools = state::set_capacity(pools, name.clone(), lungo::Nat::from(meta[name].effective()));
        }

        let shared: lungo::List<(String, lungo::List<String>)> = resolved_shared
            .into_iter()
            .map(|(name, members)| (name, members.into_iter().collect()))
            .collect();
        let mut chains = HashMap::new();
        for pattern in &patterns {
            let chain: Vec<String> =
                crate::formal::bifaci::pools::chain(pattern.clone(), shared.clone())
                    .into_iter()
                    .collect();
            chains.insert(pattern.clone(), chain);
        }

        Ok(Self { state: pools, meta, chains, waiting: HashMap::new() })
    }

    fn chain(&self, pattern: &str) -> &[String] {
        self.chains
            .get(pattern)
            .unwrap_or_else(|| panic!("no pool chain for registered pattern '{pattern}'"))
    }

    fn model_chain(&self, pattern: &str) -> lungo::List<String> {
        self.chain(pattern).iter().cloned().collect()
    }

    /// A request arrives: admitted at once through its cap's whole chain when
    /// every pool of it has room, and otherwise in line on its cap's own queue.
    fn arrive(&mut self, mut request: QueuedRequest) -> Arrived {
        use crate::formal::bifaci::pools::{state, Arrival};
        match state::arrive(self.state.clone(), self.model_chain(&request.pattern)) {
            Arrival::Admitted { state } => {
                self.state = state;
                Arrived::Admitted(request)
            }
            Arrival::Queued { state, ticket, position } => {
                self.state = state;
                request.ticket = pool_count(&ticket);
                self.waiting.insert(request.ticket, request);
                Arrived::Queued { position: pool_count(&position) as usize }
            }
            Arrival::UnknownPool { name } => {
                unreachable!("a registered pattern's chain names only this runtime's pools, not '{name}'")
            }
        }
    }

    /// Release one dispatch of `pattern` across its chain.
    fn release(&mut self, pattern: &str) {
        let chain = self.chain(pattern).to_vec();
        for pool in &chain {
            let active = (&self.state.pools)
                .into_iter()
                .find(|p| &p.name == pool)
                .map(|p| pool_count(&p.active))
                .unwrap_or_else(|| panic!("chain pool '{pool}' is not one of this runtime's pools"));
            assert!(active > 0, "pool '{pool}' released below zero active");
        }
        self.state = crate::formal::bifaci::pools::state::release(
            self.state.clone(),
            chain.into_iter().collect(),
        );
    }

    /// Remove a queued (not-yet-admitted) request by its request id — the
    /// Cancel path. A queued request holds no chain slots, so nothing is
    /// released. Returns the removed request, or `None` when the id is not
    /// queued (it is running, or unknown).
    fn remove_queued(&mut self, request_id: &MessageId) -> Option<QueuedRequest> {
        let ticket = self
            .waiting
            .iter()
            .find(|(_, queued)| &queued.request_id == request_id)
            .map(|(ticket, _)| *ticket)?;
        self.state = crate::formal::bifaci::pools::state::leave(
            self.state.clone(),
            lungo::Nat::from(ticket),
        );
        self.waiting.remove(&ticket)
    }

    /// Admit whoever is next: the request that has waited longest among those
    /// whose whole chain has room — in order of arrival across all caps, never
    /// cap-biased. `None` when nobody in line can be admitted.
    fn admit_next(&mut self) -> Option<QueuedRequest> {
        let (waiter, state) = crate::formal::bifaci::pools::state::admit_next(self.state.clone())?;
        self.state = state;
        let ticket = pool_count(&waiter.ticket);
        Some(
            self.waiting
                .remove(&ticket)
                .unwrap_or_else(|| panic!("ticket {ticket} is in line but its request is not held")),
        )
    }

    /// Apply an operator's desired `configured` values (heartbeat probe).
    /// The whole batch is validated first — an unknown pool refuses it all.
    fn apply_desired(
        &mut self,
        desired: &crate::bifaci::pools::DesiredCapacities,
    ) -> Result<(), String> {
        for name in desired.keys() {
            if !self.meta.contains_key(name) {
                return Err(format!("unknown pool '{name}'"));
            }
        }
        for (name, configured) in desired {
            self.meta.get_mut(name).expect("validated above").configured = *configured;
            self.limit_changed(name);
        }
        Ok(())
    }

    /// Cartridge self-report for one pool (see [`PoolHandle`]).
    fn set_available(&mut self, pool: &str, available: u64) -> Result<(), String> {
        self.meta
            .get_mut(pool)
            .ok_or_else(|| format!("unknown pool '{pool}'"))?
            .available = Some(available);
        self.limit_changed(pool);
        Ok(())
    }

    /// One of a pool's numbers changed: tell the model its new limit.
    fn limit_changed(&mut self, pool: &str) {
        self.state = crate::formal::bifaci::pools::state::set_capacity(
            self.state.clone(),
            pool.to_string(),
            lungo::Nat::from(self.meta[pool].effective()),
        );
    }

    /// The full wire-shaped state map. `queued` counts each waiting request
    /// on its own singleton pool and on every chain pool that currently
    /// lacks room (its blockers) — so a shared pool's queued figure is the
    /// number of waiters it is actually holding back.
    fn snapshot(&self) -> crate::bifaci::pools::PoolStates {
        let mut states = crate::bifaci::pools::PoolStates::new();
        for pool in &self.state.pools {
            let meta = &self.meta[&pool.name];
            states.insert(
                pool.name.clone(),
                crate::bifaci::pools::PoolState {
                    declared: meta.declared,
                    configured: meta.configured,
                    available: meta.available,
                    active: pool_count(&pool.active),
                    queued: pool_count(&crate::formal::bifaci::pools::state::held_back(
                        self.state.clone(),
                        pool.name.clone(),
                    )),
                    caps: meta.members.clone(),
                },
            );
        }
        states
    }
}

/// Shared handle for a pool's cartridge SELF-REPORT (`available` — see
/// `bifaci::pools`). Obtained from [`CartridgeRuntime::pool_handle`] with a
/// pool name (a registered cap URN for a single cap, a declared pool name,
/// or `all`). `set(n)` reports what the cartridge can serve right now from
/// its OWN state (0 = unlimited); it never touches the operator's
/// `configured` or the manifest's `declared`. A cartridge that never calls
/// it is fully static — the normal case.
#[derive(Clone)]
pub struct PoolHandle {
    pools: Arc<Mutex<Option<RuntimePools>>>,
    /// Wakes the runtime's main loop: a limit that rises may let a request in
    /// line go, and the loop is what admits it.
    changed: Arc<tokio::sync::Notify>,
    name: String,
}

impl PoolHandle {
    /// Report the pool's current self-limit. Errors name the defect: an
    /// unknown pool name, or a call before the runtime materialized its
    /// pools (`run()` not started).
    pub fn set(&self, available: u64) -> Result<(), String> {
        {
            let mut pools = self.pools.lock().expect("runtime pools mutex poisoned");
            pools
                .as_mut()
                .ok_or_else(|| "runtime pools are not materialized yet (before run())".to_string())?
                .set_available(&self.name, available)?;
        }
        // Without this a request queued behind the old limit waited for the
        // next frame from the host to be noticed, however long that took.
        self.changed.notify_one();
        Ok(())
    }
}

/// The cartridge runtime that handles all I/O for cartridge binaries.
///
/// Cartridges create a runtime with their manifest, register handlers for their caps,
/// then call `run()` to process requests.
///
/// The manifest is REQUIRED - cartridges MUST provide their manifest which is sent
/// in the HELLO response during handshake. This is the ONLY way for cartridges to
/// communicate their capabilities to the host.
///
/// **Invocation Modes**:
/// - No CLI args: Cartridge CBOR mode (stdin/stdout binary frames)
/// - Any CLI args: CLI mode (parse args from cap definitions)
///
/// **Multiplexed execution** (CBOR mode): Multiple requests can be processed concurrently.
/// Each request handler runs in its own thread, allowing the runtime to:
/// - Respond to heartbeats while handlers are running
/// - Accept new requests while previous ones are still processing
/// - Handle multiple concurrent cap invocations
///
/// **Concurrency pools**: capacity is per POOL (see `bifaci::pools`) — one
/// queue per registered cap, shared pools declared in the manifest, `all`
/// over everything. A request beyond a pool's effective capacity queues on
/// its cap's own queue; the runtime sends LOG frames with `level="queued"`
/// so the pipeline knows the request is alive but waiting, and admits the
/// oldest eligible waiter (global FIFO across caps) when any chain pool
/// frees. Nothing declared = every pool unlimited.
pub struct CartridgeRuntime {
    /// Registered Op factories, in registration order: of handlers that rank
    /// alike for a request, the first registered serves
    handlers: Vec<(CapUrn, OpFactory)>,

    /// Cartridge manifest JSON data - sent in HELLO response.
    /// This is REQUIRED - cartridges must provide their manifest.
    manifest_data: Vec<u8>,

    /// The parsed manifest: never absent. A runtime is refused at
    /// construction when its manifest does not parse or is invalid.
    manifest: CapManifest,

    /// Negotiated protocol limits
    limits: Limits,

    /// The materialized concurrency pools (singleton per registered cap,
    /// declared shared pools, `all`). `None` until `run()` materializes
    /// them from the handler set + the manifest's declarations; shared via
    /// [`PoolHandle`] so handlers can self-report `available` dynamically.
    pools: Arc<Mutex<Option<RuntimePools>>>,

    /// Signalled when a handler changes a pool's `available` through a
    /// [`PoolHandle`], so the main loop looks at the line again.
    pools_changed: Arc<tokio::sync::Notify>,

    /// Process-wide dropped-frame accounting (L8). Shared with every
    /// ChannelFrameSender and the stats surface. Drops mean something went
    /// wrong.
    drop_counters: Arc<crate::bifaci::stats::DropCounters>,

    /// Benign post-terminal stragglers suppressed by the writer's terminal
    /// gate (L4): late keepalive/emitter frames that crossed their flow's
    /// END/ERR. Counted per frame type, indicated as benign — never drops.
    straggler_counters: Arc<crate::bifaci::stats::StragglerCounters>,

    /// Runtime-wide live-feed overrun aggregate (12.5 §Overrun): real-time
    /// items discarded at capture edges because consumers lagged. Rides
    /// heartbeat meta as `overruns_total` — never counted as drops.
    live_feed_overruns: Arc<std::sync::atomic::AtomicU64>,

    /// The live families this cartridge resolves itself
    /// ([`register_live_family`](Self::register_live_family)). A device
    /// reference is never one: the host opens it.
    live_families: Arc<crate::bifaci::live_feed::LiveFamilies>,

    /// The host's latest policy (12.2 §Policy): empty until the first Policy
    /// frame, replaced by every later one, read live by every handler through
    /// [`Request::network`]. A cartridge run from a command line is under
    /// `full` — the person running it decides for themselves.
    policy: Arc<LivePolicy>,
}

/// Whether a request is the host's identity check (`CAP_IDENTITY`), the one
/// request a cartridge serves before it has a policy (12.3).
fn is_identity_request(cap_urn: &str) -> bool {
    let identity = CapUrn::from_string(CAP_IDENTITY).expect("CAP_IDENTITY is a valid cap URN");
    CapUrn::from_string(cap_urn).map_or(false, |urn| urn.is_equivalent(&identity))
}

/// Dispatch an Op with a Request via WetContext.
/// Ends every output on success (see [`ResponseOutputs::finish`]).
/// The ERR frame a failed handler ends its request with: the failure's
/// DECLARED identity (docs/failure-taxonomy.md) — code, class and argument
/// attribution from the emit source when classified, HANDLER_ERROR/Internal/
/// unattributed when the handler never declared one — and its hint when the
/// emit source, or the peer whose error the handler forwarded, gave one.
fn handler_err_frame(request_id: &MessageId, e: &RuntimeError) -> Frame {
    let frame = Frame::err(
        request_id.clone(),
        e.failure_code().unwrap_or(crate::EngineCode::HandlerError.as_str()),
        e.attribution_class(),
        &e.failure_reason(),
        e.failure_arg_urn(),
    );
    match e.failure_hint() {
        Some(hint) => frame.with_hint(hint),
        None => frame,
    }
}

async fn dispatch_op(
    op: Box<dyn Op<()>>,
    input: InputPackage,
    outputs: ResponseOutputs,
    peer: Arc<dyn PeerInvoker>,
    network: NetworkAccess,
) -> Result<(), RuntimeError> {
    let req = Arc::new(Request::with_outputs(input, outputs, peer, network));
    let mut dry = DryContext::new();
    let mut wet = WetContext::new();
    wet.insert_arc(WET_KEY_REQUEST, req.clone());

    // What the handler logs, and the tasks it starts carrying its span, is
    // this request's LOG frames (`bifaci::cartridge_log`).
    let logs = req.output().progress_sender();
    let performed = crate::bifaci::cartridge_log::in_request(logs, op.perform(&mut dry, &mut wet)).await;
    let result = performed.map_err(|e| {
        // A failure wrapped in what the handler was doing says that chain
        // as a diagnostic of the request, at info: a person sees it under
        // `-v`, and the ERR carries the innermost message alone.
        if let OpError::WrappedClassified { chain, class, reason, .. } = &e {
            if chain != reason {
                req.output().log("info", *class, chain);
            }
        }
        handler_failure(e)
    });

    result?;
    req.outputs.finish().await
}

/// A handler's failure as the runtime sends it. Classified failures keep
/// their declared identity across the Op→Runtime boundary
/// (docs/failure-taxonomy.md), with the innermost message; everything else is
/// the handler's own problem — Internal via Handler — said in the handler's
/// own words, without the op layer's wording around them.
fn handler_failure(e: OpError) -> RuntimeError {
    match e.failure_code() {
        Some(code) => RuntimeError::Classified {
            code: code.to_string(),
            class: e.attribution_class(),
            message: e.failure_reason(),
            arg_urn: e.failure_arg_urn().map(str::to_string),
            hint: e.failure_hint().map(str::to_string),
        },
        None => RuntimeError::Handler(match e {
            OpError::ExecutionFailed(message) => message,
            other => other.to_string(),
        }),
    }
}

/// Outcome of pushing one frame through the terminal gate + writer.
pub(crate) enum GatedWrite {
    Written,
    /// A flow frame arrived at the writer after its flow's END/ERR was
    /// written — the benign detached-sender race (a keepalive tick or late
    /// emitter crossing the terminal). Suppressed and counted as a
    /// straggler, indicated as benign: nothing went wrong.
    SuppressedStraggler,
    WriterDead,
}

/// Write one frame through the terminal gate (L4). Once a flow's END/ERR has
/// been written, any later flow frame for the same FlowKey is a benign
/// post-terminal straggler: it is suppressed and counted as such (never a
/// drop — nothing went wrong), never written. The writer thread is the
/// single point where wire order is decided, so gating here
/// deterministically closes every detached-sender race (ProgressSender,
/// keepalive tickers).
pub(crate) fn write_gated<W: std::io::Write>(
    mut frame: Frame,
    writer: &mut W,
    limits: &Limits,
    seq_assigner: &mut SeqAssigner,
    terminated: &mut crate::bifaci::stats::TerminatedFlows,
    stragglers: &crate::bifaci::stats::StragglerCounters,
) -> GatedWrite {
    use crate::formal::bifaci::request::{write, Write};
    let key = FlowKey::from_frame(&frame);
    // Whether the frame is written, and whether writing it ends the flow, is
    // the proved model's decision (`formal/CapDAG/Bifaci/Request.lean`).
    let ends = match write(terminated.contains(&key), frame.frame_type.model()) {
        Write::Send { ends } => ends,
        Write::Suppress => {
            let total = stragglers.record(frame.frame_type);
        tracing::debug!(
            target: "cartridge_runtime",
            rid = ?frame.id,
            ftype = frame.frame_type.as_str(),
            straggler_total = total,
                "[CartridgeRuntime] writer: suppressed benign post-terminal straggler — \
                 END/ERR already written for this flow, the frame is moot (L4)"
            );
            return GatedWrite::SuppressedStraggler;
        }
    };
    seq_assigner.assign(&mut frame);
    let ftype = frame.frame_type;
    if let Err(e) = crate::bifaci::io::write_frame_sync(writer, &frame, limits) {
        tracing::error!(
            target: "cartridge_runtime",
            error = %e,
            ftype = ?ftype,
            "[CartridgeRuntime] writer thread: write_frame_sync failed — exiting writer loop. Cartridge → host frames after this point will be lost."
        );
        return GatedWrite::WriterDead;
    }
    if ends {
        seq_assigner.remove(&key);
        terminated.insert(key);
    }
    GatedWrite::Written
}

/// Spawn a handler task for an incoming request.
///
/// The default label of a cap's main response STREAM_START, derived from the
/// cap's declared effect over its declared main input — the label every
/// engine-fed input stream carries (spec 13.2):
///
/// - `effect=declared` → the declared `out=`
/// - `effect=none`     → the declared `in=` (the type passes through)
/// - `effect=patch`    → the declared `in=` with the declared delta applied
///
/// This is `CapUrn::apply_to_runtime_input_media` over the declared input —
/// the SAME inference the engine's effect audit checks emissions against
/// (`CapUrn::is_conformant_runtime_output`), so a response the handler does
/// not label is conformant by construction. A handler narrows it only by its
/// own statement, inside the declared output ([`OutputStream::label`]), and
/// the engine audits what it states.
pub fn derive_response_media(cap_urn: &str) -> Result<String, RuntimeError> {
    let cap = crate::CapUrn::from_string(cap_urn).map_err(|e| {
        RuntimeError::Handler(format!(
            "response media derivation: cap URN '{}' does not parse: {}",
            cap_urn, e
        ))
    })?;
    let declared_in = cap.in_media_urn().map_err(|e| {
        RuntimeError::Handler(format!(
            "response media derivation: cap '{}' declared input is not a valid media URN: {}",
            cap_urn, e
        ))
    })?;
    cap.apply_to_runtime_input_media(&declared_in)
        .map(|m| m.to_string())
        .map_err(|e| {
            RuntimeError::Handler(format!(
                "response media derivation: cap '{}' effect could not be applied to its declared input: {}",
                cap_urn, e
            ))
        })
}

/// Who ends a request: its handler or a cancel — exactly one of them.
///
/// A request has one terminal frame. Its handler's completion sends END (or its
/// ERR); a cancel's ERR is sent once the handler has exited. Without a decision
/// both were sent: a handler that finished just as a cancel arrived had its END
/// followed by the cancel's ERR, and a handler that noticed the cancel and
/// failed had its own ERR followed by the cancel's. Whichever claims first
/// ends the request; the other sends nothing.
#[derive(Clone)]
pub(crate) struct TerminalClaim(Arc<std::sync::atomic::AtomicU8>);

impl TerminalClaim {
    const OPEN: u8 = 0;
    const BY_HANDLER: u8 = 1;
    const BY_CANCEL: u8 = 2;

    fn open() -> Self {
        Self(Arc::new(std::sync::atomic::AtomicU8::new(Self::OPEN)))
    }

    /// The handler finished: may it send its terminal?
    fn for_handler(&self) -> bool {
        self.claim(Self::BY_HANDLER)
    }

    /// A cancel arrived: will its ERR be the terminal?
    fn for_cancel(&self) -> bool {
        self.claim(Self::BY_CANCEL)
    }

    fn claim(&self, by: u8) -> bool {
        self.0
            .compare_exchange(Self::OPEN, by, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
}

/// The crossbeam receiver carries frames routed by the main loop's active_requests
/// map. The handler's demux drains them (even if they arrived before this spawn).
fn spawn_handler(
    raw_rx: crossbeam_channel::Receiver<Frame>,
    factory: OpFactory,
    cap_urn: String,
    pattern: &str,
    request_id: MessageId,
    routing_id: Option<MessageId>,
    output_tx: &tokio::sync::mpsc::UnboundedSender<Frame>,
    pending_peer_requests: &Arc<Mutex<HashMap<MessageId, PendingPeerRequest>>>,
    manifest: &CapManifest,
    live_families: &Arc<crate::bifaci::live_feed::LiveFamilies>,
    max_chunk: usize,
    handler_done_tx: &tokio::sync::mpsc::UnboundedSender<MessageId>,
    drops: &Arc<crate::bifaci::stats::DropCounters>,
    credit_router: &crate::bifaci::credit::CreditRouter,
    initial_credit: u64,
    live_feed_overruns: &Arc<std::sync::atomic::AtomicU64>,
    live_feed_handles: &Arc<Mutex<Vec<crate::bifaci::live_feed::LiveFeedHandle>>>,
    terminal: TerminalClaim,
    policy: &Arc<LivePolicy>,
) -> JoinHandle<()> {
    let network = NetworkAccess::new(Arc::clone(policy));
    // The handler was chosen for a cap with a definition
    // (`find_handler_with_pattern`): the one its outputs are made from.
    let definition = CapUrn::from_string(pattern)
        .ok()
        .and_then(|chosen| definition_for(manifest, &chosen))
        .expect("a handler is chosen only for a cap with a definition");
    let implementation = implementation_name(manifest);
    let output_tx_clone = output_tx.clone();
    let pending_clone = Arc::clone(pending_peer_requests);
    let manifest_clone = manifest.clone();
    let done_tx = handler_done_tx.clone();
    let drops = Arc::clone(drops);
    let credit_router = credit_router.clone();
    let live_feed_overruns = Arc::clone(live_feed_overruns);
    let live_feed_handles = Arc::clone(live_feed_handles);
    let opened_feeds = Arc::clone(&live_feed_handles);
    let live_families = Arc::clone(live_families);

    tokio::spawn(async move {
        let fp_ctx = FilePathContext::new(&cap_urn, manifest_clone.clone()).ok();
        let lf_ctx = LiveFeedContext::new(
            &cap_urn,
            manifest_clone,
            live_families,
            live_feed_overruns,
            live_feed_handles,
        )
        .ok();
        let sender: Arc<dyn FrameSender> = Arc::new(ChannelFrameSender {
            tx: output_tx_clone.clone(),
            drops: Arc::clone(&drops),
        });
        // Input streams are credited (L14): the handler's consumption grants
        // the engine's sender window; over-window chunks are CREDIT_VIOLATION.
        let input_package = demux_multi_stream(
            raw_rx,
            fp_ctx,
            lf_ctx,
            Some(InputCreditContext {
                sender: Arc::clone(&sender),
                rid: request_id.clone(),
                xid: routing_id.clone(),
                initial_credit,
            }),
        );
        // One stream per output the cap declares, each naming its output.
        // The main output's default label is DERIVED from the cap's declared
        // effect, and the op narrows it only by stating a label inside the
        // declared output, so a lib-runtime cartridge's response keeps the
        // engine's effect audit. An underivable label is a broken cap
        // declaration: fail the request, never fall back.
        let outputs = ResponseOutputs::for_cap(&cap_urn, &definition, &implementation, |label| {
            OutputStream::new(
                Arc::clone(&sender),
                uuid::Uuid::new_v4().to_string(),
                label,
                request_id.clone(),
                routing_id.clone(),
                max_chunk,
            )
            .with_credit(initial_credit, credit_router.clone())
        });
        let outputs = match outputs {
            Ok(m) => m,
            Err(e) => {
                tracing::error!(
                    "[CartridgeRuntime] response media derivation FAILED: cap='{}' rid={:?} error={}",
                    cap_urn,
                    request_id,
                    e
                );
                let mut err_frame = handler_err_frame(&request_id, &e);
                err_frame.routing_id = routing_id;
                if terminal.for_handler() {
                    let _ = sender.send(&err_frame);
                }
                let _ = done_tx.send(request_id);
                return;
            }
        };
        let final_status = outputs.main().final_status_handle();

        let peer_invoker = PeerInvokerImpl {
            output_tx: output_tx_clone.clone(),
            pending_requests: Arc::clone(&pending_clone),
            max_chunk,
            origin_request_id: request_id.clone(),
            origin_routing_id: routing_id.clone(),
            drops: Arc::clone(&drops),
            credit_router: credit_router.clone(),
            initial_credit,
        };

        let op = factory();
        let peer_arc: Arc<dyn PeerInvoker> = Arc::new(peer_invoker);
        let result = dispatch_op(op, input_package, outputs, peer_arc, network).await;

        // A cancel that claimed the request first ends it with its own ERR,
        // sent by the main loop once this task reports done.
        if !terminal.for_handler() {
            tracing::debug!(
                target: "cartridge_runtime",
                rid = ?request_id,
                "the request was cancelled first — the handler's terminal is not sent"
            );
            let _ = done_tx.send(request_id);
            return;
        }

        // What each live feed the request opened delivered, said before the
        // terminal, which ends what the host reads of the request: the run
        // records it as the source the feed was (13.2 §Reference Media).
        let tallies: Vec<crate::bifaci::live_feed::LiveFeedTally> = opened_feeds
            .lock()
            .unwrap()
            .iter()
            .filter_map(|handle| handle.tally())
            .collect();
        for tally in tallies {
            let mut log = tally.log_frame(request_id.clone());
            log.routing_id = routing_id.clone();
            let _ = sender.send(&log);
        }

        match result {
            Ok(()) => {
                // The END frame carries the terminal metadata (L3/L5): the
                // handler's declared final status, or the 1.0 default. Final
                // progress rides IN the terminal frame — it cannot race it.
                let declared = final_status
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take();
                let (progress, message) = match &declared {
                    Some(fs) => (fs.progress, fs.message.as_deref()),
                    None => (1.0, None),
                };
                let mut end_frame =
                    Frame::end_ok_with(request_id.clone(), None, Some(progress), message);
                end_frame.routing_id = routing_id;
                let _ = sender.send(&end_frame);
            }
            Err(e) => {
                tracing::error!(
                    "[CartridgeRuntime] handler FAILED: cap='{}' rid={:?} error={}",
                    cap_urn,
                    request_id,
                    e
                );
                let mut err_frame = handler_err_frame(&request_id, &e);
                err_frame.routing_id = routing_id;
                let _ = sender.send(&err_frame);
            }
        }
        // Notify the main loop which handler finished so it can
        // check cancelled state and send deferred ERR if needed.
        let _ = done_tx.send(request_id);
    })
}

/// The definitions of the caps the runtime serves itself — identity, discard
/// and adapter selection — which it holds whether or not a manifest declares
/// them.
fn runtime_definitions() -> &'static [Cap] {
    static DEFINITIONS: std::sync::OnceLock<Vec<Cap>> = std::sync::OnceLock::new();
    DEFINITIONS.get_or_init(|| {
        vec![
            crate::standard::caps::identity_cap(),
            crate::standard::caps::discard_cap(),
            crate::standard::caps::adapter_selection_cap(),
        ]
    })
}

/// The definition `cap` is served with: the runtime's own for one of its
/// built-in caps, else the manifest's. `None` for a cap with neither, which no
/// handler serves.
fn definition_for(manifest: &CapManifest, cap: &CapUrn) -> Option<Cap> {
    runtime_definitions()
        .iter()
        .find(|definition| definition.urn.is_equivalent(cap))
        .cloned()
        .or_else(|| {
            manifest
                .all_caps()
                .into_iter()
                .find(|definition| definition.urn.is_equivalent(cap))
                .cloned()
        })
}

/// What a failure names the cartridge by: its manifest's name.
fn implementation_name(manifest: &CapManifest) -> String {
    manifest.name.clone()
}

/// Refuse a manifest the runtime cannot be built with, naming the fault.
fn refuse_invalid_manifest(reason: impl std::fmt::Display) -> ! {
    panic!("the cartridge's manifest is invalid: {reason}")
}

/// Validate a parsed manifest and serialize it for HELLO, refusing one that
/// is invalid or cannot be serialized.
fn checked_manifest(manifest: CapManifest) -> (Vec<u8>, CapManifest) {
    manifest
        .validate()
        .unwrap_or_else(|reason| refuse_invalid_manifest(reason));
    refuse_another_built_in_contract(&manifest);
    let data = serde_json::to_vec(&manifest)
        .unwrap_or_else(|e| refuse_invalid_manifest(format!("it cannot be serialized: {e}")));
    (data, manifest)
}

/// An output's contract, as a person reads it.
fn output_contract(output: &crate::cap::definition::CapOutput) -> String {
    format!(
        "'{}' ({}), {} {}{}",
        output.name,
        output.media_urn,
        if output.optional { "optional" } else { "required" },
        if output.is_sequence { "as a sequence" } else { "as one value" },
        match output.carries {
            Some(crate::cap::definition::OutputCarries::Input) => ", carrying the input",
            None => "",
        }
    )
}

/// Why `declared`, a manifest's definition of one of the runtime's built-in
/// caps, does not have the output contract of `own`, the runtime's: `None`
/// when it does.
fn another_output_contract(own: &Cap, declared: &Cap) -> Option<String> {
    let same_urn = |a: &str, b: &str| match (MediaUrn::from_string(a), MediaUrn::from_string(b)) {
        (Ok(a), Ok(b)) => a.is_equivalent(&b),
        _ => false,
    };
    for output in own.get_outputs() {
        match declared.get_outputs().iter().find(|d| same_urn(&d.media_urn, &output.media_urn)) {
            None => {
                return Some(format!("without the output {}", output_contract(output)));
            }
            Some(d) if d.optional != output.optional
                || d.is_sequence != output.is_sequence
                || d.carries != output.carries =>
            {
                return Some(format!(
                    "with the output {}, where the runtime serves it as {}",
                    output_contract(d),
                    output_contract(output)
                ));
            }
            Some(_) => {}
        }
    }
    declared
        .get_outputs()
        .iter()
        .find(|d| !own.get_outputs().iter().any(|o| same_urn(&o.media_urn, &d.media_urn)))
        .map(|extra| format!("with the output {}, which the runtime's definition does not have", output_contract(extra)))
}

/// Refuse a manifest that declares one of the runtime's built-in caps with
/// another output contract than the runtime serves it with, naming the cap
/// and the output.
fn refuse_another_built_in_contract(manifest: &CapManifest) {
    for own in runtime_definitions() {
        for declared in manifest.all_caps().into_iter().filter(|c| c.urn.is_equivalent(&own.urn)) {
            if let Some(why) = another_output_contract(own, declared) {
                panic!(
                    "the manifest of '{}' declares the runtime's cap '{}' {}; the runtime serves it with its own definition",
                    manifest.name,
                    own.urn_string(),
                    why
                );
            }
        }
    }
}

impl CartridgeRuntime {
    /// Create a new cartridge runtime with the required manifest.
    ///
    /// The manifest is JSON-encoded cartridge metadata including:
    /// - name: Cartridge name
    /// - version: Cartridge version
    /// - caps: Array of capability definitions with args and sources
    ///
    /// This manifest is sent in the HELLO response to the host (CBOR mode)
    /// and used for CLI argument parsing (CLI mode).
    /// **Cartridges MUST provide a manifest - there is no fallback.**
    ///
    /// Auto-registers standard handlers (identity, discard).
    /// **PANICS**, before anything is sent, with "the cartridge's manifest is
    /// invalid: <reason>" when the manifest does not parse, lacks a required
    /// field, or is invalid (CAP_IDENTITY missing among them).
    pub fn new(manifest: &[u8]) -> Self {
        let parsed = serde_json::from_slice::<CapManifest>(manifest)
            .unwrap_or_else(|e| refuse_invalid_manifest(e));
        let (manifest_data, manifest) = checked_manifest(parsed);

        let mut rt = Self {
            handlers: Vec::new(),
            manifest_data,
            manifest,
            limits: Limits::default(),
            pools: Arc::new(Mutex::new(None)),
            pools_changed: Arc::new(tokio::sync::Notify::new()),
            drop_counters: Arc::new(crate::bifaci::stats::DropCounters::new()),
            straggler_counters: Arc::new(crate::bifaci::stats::StragglerCounters::new()),
            live_feed_overruns: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            live_families: Arc::new(crate::bifaci::live_feed::LiveFamilies::default()),
            policy: LivePolicy::unset(),
        };
        rt.register_standard_caps();
        rt
    }

    /// Create a new cartridge runtime with a pre-built CapManifest.
    /// This is the preferred method as it ensures the manifest is valid.
    ///
    /// Auto-registers standard handlers (identity, discard).
    /// **PANICS** with "the cartridge's manifest is invalid: <reason>" when the
    /// manifest is invalid (CAP_IDENTITY missing among them) or cannot be
    /// serialized.
    pub fn with_manifest(manifest: CapManifest) -> Self {
        let (manifest_data, manifest) = checked_manifest(manifest);
        let mut rt = Self {
            handlers: Vec::new(),
            manifest_data,
            manifest,
            limits: Limits::default(),
            pools: Arc::new(Mutex::new(None)),
            pools_changed: Arc::new(tokio::sync::Notify::new()),
            drop_counters: Arc::new(crate::bifaci::stats::DropCounters::new()),
            straggler_counters: Arc::new(crate::bifaci::stats::StragglerCounters::new()),
            live_feed_overruns: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            live_families: Arc::new(crate::bifaci::live_feed::LiveFamilies::default()),
            policy: LivePolicy::unset(),
        };
        rt.register_standard_caps();
        rt
    }

    /// Create a new cartridge runtime with manifest JSON string.
    ///
    /// Auto-registers standard handlers (identity, discard). **PANICS** as
    /// [`CartridgeRuntime::new`] does on a manifest that does not parse or is
    /// invalid.
    pub fn with_manifest_json(manifest_json: &str) -> Self {
        Self::new(manifest_json.as_bytes())
    }

    /// Protocol observability snapshot (L8): this runtime's dropped-frame
    /// counters (closed-channel sends and other genuine losses).
    pub fn protocol_drops(&self) -> crate::bifaci::stats::DropSnapshot {
        self.drop_counters.snapshot()
    }

    /// Benign post-terminal straggler snapshot (L4): late frames the writer's
    /// terminal gate suppressed, per frame type. Separate from drops —
    /// nothing went wrong.
    pub fn protocol_stragglers(&self) -> crate::bifaci::stats::StragglerSnapshot {
        self.straggler_counters.snapshot()
    }

    /// Runtime-wide overrun total (12.5 §Overrun): real-time items
    /// discarded at capture edges because consumers lagged. Rides
    /// heartbeat meta as `overruns_total` — never counted as drops.
    pub fn protocol_overruns_total(&self) -> u64 {
        self.live_feed_overruns
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Register the runtime's handlers for its built-in caps: identity,
    /// discard and adapter selection, each served with the library's own
    /// definition ([`runtime_definitions`]) whether or not the manifest
    /// declares it. Cartridge authors can override any of them by calling
    /// register_op() after construction.
    fn register_standard_caps(&mut self) {
        if !self.has_standard_handler(CAP_IDENTITY) {
            self.register_op_type::<IdentityOp>(CAP_IDENTITY);
        }
        if !self.has_standard_handler(CAP_DISCARD) {
            self.register_op_type::<DiscardOp>(CAP_DISCARD);
        }
        if !self.has_standard_handler(CAP_ADAPTER_SELECTION) {
            self.register_op_type::<AdapterSelectionOp>(CAP_ADAPTER_SELECTION);
        }
    }

    fn has_standard_handler(&self, cap_urn: &str) -> bool {
        self.find_handler(cap_urn)
            .unwrap_or_else(|e| panic!("standard cap URN '{}' does not parse: {}", cap_urn, e))
            .is_some()
    }

    /// Set the maximum number of concurrent handler invocations.
    ///
    /// When set to N > 0, the runtime queues incoming requests beyond N active
    /// handlers. Queued requests receive a LOG frame with `level="queued"` so the
    /// pipeline's activity timeout pauses for that body.
    ///

    /// A handle for one pool's cartridge SELF-REPORT (`available`). The
    /// name is a pool name: a registered cap URN, a declared pool name, or
    /// `all`. Validated at `set` time — an unknown name errors there,
    /// naming it.
    pub fn pool_handle(&self, pool: &str) -> PoolHandle {
        PoolHandle {
            pools: Arc::clone(&self.pools),
            changed: Arc::clone(&self.pools_changed),
            name: pool.to_string(),
        }
    }

    /// Register an Op factory for a cap URN.
    /// The factory creates a fresh Op<()> instance per invocation.
    ///
    /// **PANICS** if `cap_urn` does not parse. Registering a cap equivalent to
    /// one already registered replaces its handler.
    pub fn register_op<F>(&mut self, cap_urn: &str, factory: F)
    where
        F: Fn() -> Box<dyn Op<()>> + Send + Sync + 'static,
    {
        self.register_factory(cap_urn, Arc::new(factory));
    }

    /// Add `factory` under `cap_urn`, or replace the factory of a registered
    /// cap equivalent to it, keeping that cap's place in registration order.
    fn register_factory(&mut self, cap_urn: &str, factory: OpFactory) {
        let cap = CapUrn::from_string(cap_urn).unwrap_or_else(|e| {
            panic!("cannot register a handler for '{}': {}", cap_urn, e)
        });
        match self
            .handlers
            .iter_mut()
            .find(|(registered, _)| registered.is_equivalent(&cap))
        {
            Some(entry) => entry.1 = factory,
            None => self.handlers.push((cap, factory)),
        }
    }

    /// Register a live family this cartridge resolves itself (13.2 §Reference
    /// Media): a reference `pattern` accepts — a live reference, carrying the
    /// `live` marker — is opened by `opener`, and its feed delivers
    /// `content_urn`. The feed is bridged exactly as a host bridges a
    /// device's: the
    /// selector's ring, overrun policy and stop conditions apply, its handle
    /// is registered under the request, and a CloseStream to that request
    /// closes it. `opener` produces into the sink until a push returns false
    /// (the feed was closed or a stop condition fired), or ends the feed with
    /// [`LiveFeedSink::finish`](crate::bifaci::live_feed::LiveFeedSink::finish)
    /// or fails it with [`LiveFeedSink::fail`](crate::bifaci::live_feed::LiveFeedSink::fail).
    ///
    /// Refused, naming it, when `pattern` is not a live reference, when
    /// `content_urn` is one, or when `pattern` covers a reference a built-in
    /// device family or an already registered family covers.
    pub fn register_live_family<F>(
        &mut self,
        pattern: &str,
        content_urn: &str,
        opener: F,
    ) -> Result<(), RuntimeError>
    where
        F: Fn(
                &crate::bifaci::live_feed::LiveFeedSelector,
                crate::bifaci::live_feed::LiveFeedSink,
            ) -> Result<Option<StreamMeta>, RuntimeError>
            + Send
            + Sync
            + 'static,
    {
        Arc::make_mut(&mut self.live_families).register(pattern, content_urn, Arc::new(opener))
    }

    /// Register a live output this cartridge opens (13.2 §Live outputs):
    /// every reference `pattern` accepts is a feed that takes `content_urn`,
    /// written by `opener`, and `opener_cap_urn` — the output's `opened_by`
    /// cap — is served by handing the opener the selector record its call is
    /// given as its reference argument and the items of its main input as
    /// they come. Refused, naming why, for every reason a live family is
    /// (`register_live_family`), and when a live family or another output
    /// covers a reference the pattern covers.
    pub fn register_live_output<F>(
        &mut self,
        pattern: &str,
        content_urn: &str,
        opener_cap_urn: &str,
        opener: F,
    ) -> Result<(), RuntimeError>
    where
        F: Fn(
                &crate::bifaci::live_feed::LiveFeedSelector,
                crate::bifaci::live_feed::LiveOutputItems,
            ) -> Result<(), RuntimeError>
            + Send
            + Sync
            + 'static,
    {
        let opener: crate::bifaci::live_feed::LiveOutputOpener = Arc::new(opener);
        Arc::make_mut(&mut self.live_families).register_output(pattern, content_urn, Arc::clone(&opener))?;
        let reference = MediaUrn::from_string(pattern).map_err(|e| {
            RuntimeError::Handler(format!("live output '{pattern}' is not a valid media URN: {e}"))
        })?;
        self.register_op(opener_cap_urn, move || {
            Box::new(LiveOutputOp { reference: reference.clone(), opener: Arc::clone(&opener) }) as Box<dyn Op<()>>
        });
        Ok(())
    }

    /// Register an Op type for a cap URN. The type must implement Op<()> + Default.
    /// Creates instances via Default::default() on each invocation.
    ///
    /// **PANICS** if `cap_urn` does not parse. Registering a cap equivalent to
    /// one already registered replaces its handler.
    pub fn register_op_type<T: Op<()> + Default + 'static>(&mut self, cap_urn: &str) {
        self.register_factory(
            cap_urn,
            Arc::new(|| Box::new(T::default()) as Box<dyn Op<()>>),
        );
    }

    /// Find a handler for a cap URN: `Ok(None)` when no registered cap serves
    /// it, an error when `cap_urn` does not parse. See
    /// [`find_handler_with_pattern`](Self::find_handler_with_pattern).
    pub fn find_handler(&self, cap_urn: &str) -> Result<Option<OpFactory>, CapUrnError> {
        Ok(self
            .find_handler_with_pattern(cap_urn)?
            .map(|(_, handler)| handler))
    }

    /// Find a handler AND the canonical registered pattern that won the
    /// dispatch — the pattern is the request's pool identity (its singleton
    /// queue and the key of its pool chain).
    ///
    /// The proved ranking chooses ([`CapUrn::select`]) among the registered
    /// caps that serve the request; of handlers that rank alike, the first
    /// registered serves. Only a cap with a definition is served — the
    /// runtime's own for its built-in caps, the manifest's for every other
    /// ([`definition_for`]): a handler registered for a cap with neither is
    /// never chosen, and a request only it would serve has no handler.
    pub fn find_handler_with_pattern(
        &self,
        cap_urn: &str,
    ) -> Result<Option<(String, OpFactory)>, CapUrnError> {
        let request = CapUrn::from_string(cap_urn)?;
        let served: Vec<&(CapUrn, OpFactory)> = self
            .handlers
            .iter()
            .filter(|(cap, _)| definition_for(&self.manifest, cap).is_some())
            .collect();
        let caps: Vec<CapUrn> = served.iter().map(|(cap, _)| cap.clone()).collect();
        Ok(CapUrn::select(&caps, &request).map(|i| {
            let (cap, handler) = served[i];
            (cap.to_string(), Arc::clone(handler))
        }))
    }

    /// Run the cartridge runtime.
    ///
    /// **Mode Detection**:
    /// - No CLI arguments: Cartridge CBOR mode (stdin/stdout binary frames)
    /// - Any CLI arguments: CLI mode (parse args from cap definitions)
    ///
    /// **CLI Mode**:
    /// - `manifest` subcommand: output manifest JSON
    /// - `<op>` subcommand: find cap by op tag, parse args, invoke handler
    /// - `--help`: show available subcommands
    ///
    /// **Cartridge CBOR Mode** (no CLI args):
    /// 1. Receive HELLO from host
    /// 2. Send HELLO back with manifest (handshake)
    /// 3. Main loop reads frames:
    ///    - REQ frames: spawn handler thread, continue reading
    ///    - HEARTBEAT frames: respond immediately
    ///    - RES/CHUNK/END frames: route to pending peer requests
    ///    - Other frames: ignore
    /// 4. When stdin closes, or the host's process ends: discard every live
    ///    feed, cancel every running handler, wait at most
    ///    [`HOST_GONE_GRACE`] for them, and exit the process with status 0
    ///
    /// **Multiplexing** (CBOR mode): The main loop never blocks on handler execution.
    /// Handlers run in separate threads, allowing concurrent processing
    /// of multiple requests and immediate heartbeat responses.
    ///
    /// **Bidirectional communication** (CBOR mode): Handlers can invoke caps on the host
    /// using the `PeerInvoker` parameter. Response frames from the host are
    /// routed to the appropriate pending request by MessageId.
    pub async fn run(&self) -> Result<(), RuntimeError> {
        let args: Vec<String> = std::env::args().collect();
        // What the cartridge and every crate it uses log while it handles a
        // request becomes that request's LOG frames, at the level the host
        // named (`bifaci::cartridge_log`). A level that names nothing, or a
        // subscriber the cartridge installed itself, stops it here, before
        // its handshake; nothing is written on stderr.
        crate::bifaci::cartridge_log::LogLevel::from_env()
            .and_then(crate::bifaci::cartridge_log::install_cartridge_logging)
            .map_err(RuntimeError::Logging)?;

        // No CLI arguments at all → Cartridge CBOR mode
        if args.len() == 1 {
            return self.run_cbor_mode().await;
        }

        // Any CLI arguments → CLI mode
        self.run_cli_mode(&args).await
    }

    /// Run in CLI mode - parse arguments and invoke handler.
    ///
    /// If stdin is piped (binary data), this streams it in chunks and accumulates.
    /// All modes converge: CLI args and stdin data are sent as CBOR frame streams
    /// through InputPackage, so handlers see the same API regardless of mode.
    async fn run_cli_mode(&self, args: &[String]) -> Result<(), RuntimeError> {
        let manifest = &self.manifest;

        // Handle --help at top level
        if args.len() == 2 && (args[1] == "--help" || args[1] == "-h") {
            self.print_help(manifest);
            return Ok(());
        }

        let subcommand = &args[1];

        // Handle manifest subcommand (always provided by runtime)
        if subcommand == "manifest" {
            let json = serde_json::to_string_pretty(manifest)
                .map_err(|e| RuntimeError::Serialize(e.to_string()))?;
            println!("{}", json);
            return Ok(());
        }

        // Handle subcommand --help
        if args.len() == 3 && (args[2] == "--help" || args[2] == "-h") {
            if let Some(cap) = self.find_cap_by_alias(manifest, subcommand) {
                self.print_cap_help(&cap);
                return Ok(());
            }
        }

        // Find cap by command name
        let cap = self
            .find_cap_by_alias(manifest, subcommand)
            .ok_or_else(|| {
                RuntimeError::UnknownSubcommand(format!(
                    "Unknown subcommand '{}'. Run with --help to see available commands.",
                    subcommand
                ))
            })?;

        // Find handler factory
        let factory = self
            .find_handler(&cap.urn_string())
            .map_err(|e| RuntimeError::CapUrn(format!("'{}': {}", cap.urn_string(), e)))?
            .ok_or_else(|| {
                RuntimeError::NoHandler(format!(
                    "No handler registered for cap '{}'",
                    cap.urn_string()
                ))
            })?;

        // Extract CLI arguments (everything after subcommand)
        let cli_args = &args[2..];

        // Check if stdin is piped (binary streaming mode)
        let stdin_is_piped = !std::io::IsTerminal::is_terminal(&std::io::stdin());
        let cap_accepts_stdin = cap.accepts_stdin();

        // Priority: CLI args > stdin (args take precedence)
        if !cli_args.is_empty() {
            // ARGUMENT PATH: Build from CLI arguments (may include file paths
            // or globs). If any file-path arg is declared `is_sequence=false`
            // but its value expands to multiple files, the runtime iterates
            // the handler once per file — a single process, N invocations,
            // outputs concatenated to stdout in glob-expansion order.
            let raw_payload =
                self.build_payload_from_cli(&cap, cli_args, &mut Self::read_piped_stdin)?;
            let iterations = build_cli_foreach_iterations(&raw_payload, &cap)?;
            for per_iter_payload in iterations {
                let payload = extract_effective_payload(
                    &per_iter_payload,
                    Some("application/cbor"),
                    &cap,
                    true, // CLI mode
                )?;
                self.dispatch_cli_payload(&cap, factory.clone(), payload)
                    .await?;
            }
            Ok(())
        } else if stdin_is_piped && cap_accepts_stdin {
            // STREAMING PATH: No args, read stdin in chunks and accumulate
            let payload = self.build_payload_from_streaming_stdin(&cap)?;
            self.dispatch_cli_payload(&cap, factory, payload).await
        } else {
            Err(RuntimeError::MissingArgument(
                "No input provided (expected CLI arguments or piped stdin)".to_string(),
            ))
        }
    }

    /// Dispatch one CLI-mode invocation: take the (already file-path-resolved)
    /// CBOR arguments payload, build input streams, set up a CLI-backed
    /// `OutputStream`, and run the handler to completion.
    async fn dispatch_cli_payload(
        &self,
        cap: &Cap,
        factory: OpFactory,
        payload: Vec<u8>,
    ) -> Result<(), RuntimeError> {
        let cli_emitter = CliStreamEmitter::without_ndjson();
        let frame_sender = CliFrameSender::with_emitter(cli_emitter);
        let peer = NoPeerInvoker;

        let cbor_value: ciborium::Value = ciborium::from_reader(&payload[..]).map_err(|e| {
            RuntimeError::Deserialize(format!("Failed to parse CBOR arguments: {}", e))
        })?;
        let arguments = match cbor_value {
            ciborium::Value::Array(arr) => arr,
            _ => {
                return Err(RuntimeError::Deserialize(
                    "CBOR arguments must be an array".to_string(),
                ))
            }
        };

        let (tx, rx) = crossbeam_channel::unbounded();
        let max_chunk = Limits::default().max_chunk;
        let request_id = MessageId::new_uuid();

        for arg in arguments {
            let ciborium::Value::Map(arg_map) = arg else {
                continue;
            };
            let mut media_urn: Option<String> = None;
            let mut value_bytes: Option<Vec<u8>> = None;
            for (k, v) in arg_map {
                if let ciborium::Value::Text(key) = k {
                    match key.as_str() {
                        "media_urn" => {
                            if let ciborium::Value::Text(s) = v {
                                media_urn = Some(s);
                            }
                        }
                        "value" => {
                            let mut cbor_bytes = Vec::new();
                            ciborium::into_writer(&v, &mut cbor_bytes).map_err(|e| {
                                RuntimeError::Serialize(format!("Failed to encode value: {}", e))
                            })?;
                            value_bytes = Some(cbor_bytes);
                        }
                        _ => {}
                    }
                }
            }

            let (Some(urn), Some(bytes)) = (media_urn, value_bytes) else {
                continue;
            };
            let stream_id = uuid::Uuid::new_v4().to_string();
            let start_frame =
                Frame::stream_start(request_id.clone(), stream_id.clone(), urn.clone(), None);
            tx.send(start_frame)
                .map_err(|_| RuntimeError::Handler("Failed to send STREAM_START".to_string()))?;

            let chunk_count = if bytes.is_empty() {
                let checksum = Frame::compute_checksum(&[]);
                let chunk_frame = Frame::chunk(
                    request_id.clone(),
                    stream_id.clone(),
                    0,
                    vec![],
                    0,
                    checksum,
                );
                tx.send(chunk_frame)
                    .map_err(|_| RuntimeError::Handler("Failed to send CHUNK".to_string()))?;
                1
            } else {
                let mut offset = 0;
                let mut chunk_index = 0u64;
                while offset < bytes.len() {
                    let chunk_size = (bytes.len() - offset).min(max_chunk);
                    let chunk_data = bytes[offset..offset + chunk_size].to_vec();
                    let checksum = Frame::compute_checksum(&chunk_data);
                    let chunk_frame = Frame::chunk(
                        request_id.clone(),
                        stream_id.clone(),
                        0,
                        chunk_data,
                        chunk_index,
                        checksum,
                    );
                    tx.send(chunk_frame)
                        .map_err(|_| RuntimeError::Handler("Failed to send CHUNK".to_string()))?;
                    offset += chunk_size;
                    chunk_index += 1;
                }
                chunk_index
            };

            let end_frame = Frame::stream_end(request_id.clone(), stream_id.clone(), chunk_count);
            tx.send(end_frame)
                .map_err(|_| RuntimeError::Handler("Failed to send STREAM_END".to_string()))?;
        }

        let end_frame = Frame::end(request_id.clone(), None);
        tx.send(end_frame)
            .map_err(|_| RuntimeError::Handler("Failed to send END".to_string()))?;
        drop(tx);

        // Live-feed references resolve in CLI mode exactly as on the wire
        // (13.2 §Reference Media): `mic-selector | cartridge cap` is the
        // standalone form of the same contract. Handles are per-invocation;
        // a direct CLI run stops via its own process lifecycle.
        let cli_feed_handles: Arc<Mutex<Vec<crate::bifaci::live_feed::LiveFeedHandle>>> =
            Arc::new(Mutex::new(Vec::new()));
        let cli_lf_ctx = LiveFeedContext::new(
            &cap.urn_string(),
            self.manifest.clone(),
            Arc::clone(&self.live_families),
            Arc::clone(&self.live_feed_overruns),
            cli_feed_handles,
        )
        .ok();
        let input_package = demux_multi_stream(rx, None, cli_lf_ctx, None);

        let cli_sender: Arc<dyn FrameSender> = Arc::new(frame_sender);
        // Same derived response label as the wire path (spawn_handler): the
        // CLI mode is a debugging surface for the same contract, not a
        // wildcard-labeled side channel.
        let outputs = ResponseOutputs::for_cap(&cap.urn_string(), cap, &implementation_name(&self.manifest), |label| {
            OutputStream::new(
                cli_sender.clone(),
                uuid::Uuid::new_v4().to_string(),
                label,
                request_id.clone(),
                None,
                Limits::default().max_chunk,
            )
        })?;

        let op = factory();
        let peer_arc: Arc<dyn PeerInvoker> = Arc::new(peer);
        // No host: the person running the command decides for themselves
        // (12.2 §Policy), so a cartridge run from a command line is under `full`.
        self.policy.set(HostPolicy::new(NetworkPolicy::Full));
        dispatch_op(op, input_package, outputs, peer_arc, NetworkAccess::new(Arc::clone(&self.policy))).await
    }

    /// Find a cap by one of its aliases (the CLI subcommand). Aliases are
    /// globally unique, so at most one cap matches — the direct cartridge CLI
    /// selects the exact cap named, with no family narrowing.
    fn find_cap_by_alias<'a>(&self, manifest: &'a CapManifest, alias: &str) -> Option<&'a Cap> {
        manifest
            .all_caps()
            .into_iter()
            .find(|cap| cap.has_alias(alias))
    }

    /// Build payload from streaming stdin (CLI mode with piped binary).
    ///
    /// Public wrapper that reads from actual stdin.
    fn build_payload_from_streaming_stdin(&self, cap: &Cap) -> Result<Vec<u8>, RuntimeError> {
        let stdin = io::stdin();
        let locked = stdin.lock();
        self.build_payload_from_streaming_reader(cap, locked, Limits::default().max_chunk)
    }

    /// Build payload from streaming reader (testable version).
    ///
    /// This simulates the CBOR chunked request flow for CLI piped stdin:
    /// - Pure binary chunks from reader
    /// - Converted to virtual CHUNK frames on-the-fly
    /// - Accumulated via accumulation (same as CBOR mode)
    /// - Handler invoked when reader EOF (simulates END frame)
    ///
    /// This makes all 4 modes use the SAME accumulation code path:
    /// - CLI file path → read file → payload
    /// - CLI piped binary → chunk reader → accumulation → payload
    /// - CBOR chunked → accumulation → payload
    /// - CBOR file path → auto-convert → payload
    fn build_payload_from_streaming_reader<R: io::Read>(
        &self,
        cap: &Cap,
        mut reader: R,
        max_chunk: usize,
    ) -> Result<Vec<u8>, RuntimeError> {
        // Simulate accumulation structure (same as CBOR mode)
        struct PendingRequest {
            cap_urn: String,
            chunks: Vec<Vec<u8>>,
        }

        let mut pending = PendingRequest {
            cap_urn: cap.urn_string(),
            chunks: Vec::new(),
        };
        loop {
            let mut buffer = vec![0u8; max_chunk];
            match reader.read(&mut buffer) {
                Ok(0) => {
                    // EOF - simulate END frame
                    break;
                }
                Ok(n) => {
                    buffer.truncate(n);

                    // Simulate receiving CHUNK frame - add to accumulator immediately
                    pending.chunks.push(buffer);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                    continue;
                }
                Err(e) => {
                    return Err(RuntimeError::Io(e));
                }
            }
        }

        // Concatenate chunks (same as accumulation does on END frame)
        let complete_payload = pending.chunks.concat();

        // Build CBOR arguments array (same format as CBOR mode)
        let cap_urn = CapUrn::from_string(&pending.cap_urn)
            .map_err(|e| RuntimeError::Cli(format!("Invalid cap URN: {}", e)))?;
        let expected_media_urn = cap_urn.in_spec();

        let arg = CapArgumentValue::new(expected_media_urn, complete_payload);
        let mut cbor_payload = Vec::new();
        let cbor_args: Vec<ciborium::Value> = vec![ciborium::Value::Map(vec![
            (
                ciborium::Value::Text("media_urn".to_string()),
                ciborium::Value::Text(arg.media_urn.clone()),
            ),
            (
                ciborium::Value::Text("value".to_string()),
                ciborium::Value::Bytes(arg.value.clone()),
            ),
        ])];
        ciborium::into_writer(&ciborium::Value::Array(cbor_args), &mut cbor_payload)
            .map_err(|e| RuntimeError::Serialize(format!("Failed to serialize CBOR: {}", e)))?;

        Ok(cbor_payload)
    }

    /// Build payload from CLI arguments based on cap's arg definitions.
    ///
    /// This method builds a CBOR arguments array (same format as CBOR mode) to ensure
    /// consistency between CLI mode and CBOR mode. The payload format is:
    /// ```text
    /// [ { media_urn: "...", value: bytes }, ... ]
    /// ```
    ///
    /// `read_stdin` is the command's piped input: the cartridge's own
    /// process passes [`Self::read_piped_stdin`]. It is a parameter so that
    /// nothing but the cartridge's command line reads the process's stdin —
    /// a test that read it waited forever whenever its runner handed it a
    /// stdin that never closes.
    fn build_payload_from_cli(
        &self,
        cap: &Cap,
        cli_args: &[String],
        read_stdin: &mut dyn FnMut() -> Result<Option<Vec<u8>>, RuntimeError>,
    ) -> Result<Vec<u8>, RuntimeError> {
        let mut arguments: Vec<CapArgumentValue> = Vec::new();

        // Piped stdin is read lazily, at most once, and only when an arg
        // whose earlier sources (cli_flag, position) yielded nothing reaches
        // its Stdin source. Args fully satisfied from the command line never
        // touch stdin, so a cap invoked with explicit args can't hang on an
        // inherited never-closing stdin. See `read_piped_stdin` for why the
        // read itself blocks to EOF.
        let mut stdin_cache: Option<Option<Vec<u8>>> = None;
        let mut stdin_source = || -> Result<Option<Vec<u8>>, RuntimeError> {
            if stdin_cache.is_none() {
                stdin_cache = Some(read_stdin()?);
            }
            Ok(stdin_cache.as_ref().unwrap().clone())
        };

        // Process each cap argument
        for arg_def in cap.get_args() {
            let (value, came_from_stdin) =
                self.extract_arg_value(&arg_def, cli_args, &mut stdin_source)?;

            if let Some(val) = value {
                // Determine media_urn: if value came from stdin source, use stdin's media_urn
                // Otherwise use arg's media_urn as-is (file-path conversion happens later)
                let media_urn = if came_from_stdin {
                    // Find stdin source's media_urn
                    arg_def
                        .sources
                        .iter()
                        .find_map(|s| match s {
                            ArgSource::Stdin { stdin } => Some(stdin.clone()),
                            _ => None,
                        })
                        .unwrap_or_else(|| arg_def.media_urn.clone())
                } else {
                    arg_def.media_urn.clone()
                };

                arguments.push(CapArgumentValue {
                    media_urn,
                    value: val,
                });
            } else if arg_def.required {
                return Err(RuntimeError::MissingArgument(format!(
                    "Required argument '{}' not provided",
                    arg_def.media_urn
                )));
            }
        }

        // If no arguments are defined but stdin data exists, use it as raw payload
        if cap.get_args().is_empty() {
            if let Some(data) = stdin_source()? {
                return Ok(data);
            }
            // No args and no stdin - return empty payload
            return Ok(vec![]);
        }

        // Build CBOR arguments array (same format as CBOR mode)
        if !arguments.is_empty() {
            let cbor_args: Vec<ciborium::Value> = arguments
                .iter()
                .map(|arg| {
                    ciborium::Value::Map(vec![
                        (
                            ciborium::Value::Text("media_urn".to_string()),
                            ciborium::Value::Text(arg.media_urn.clone()),
                        ),
                        (
                            ciborium::Value::Text("value".to_string()),
                            ciborium::Value::Bytes(arg.value.clone()),
                        ),
                    ])
                })
                .collect();

            let cbor_array = ciborium::Value::Array(cbor_args);
            let mut payload = Vec::new();
            ciborium::into_writer(&cbor_array, &mut payload).map_err(|e| {
                RuntimeError::Serialize(format!("Failed to encode CBOR payload: {}", e))
            })?;

            return Ok(payload);
        }

        // No arguments and no stdin
        Ok(vec![])
    }

    /// Extract a single argument value from CLI args or stdin.
    /// Returns (value, came_from_stdin) to track the source.
    fn extract_arg_value(
        &self,
        arg_def: &CapArg,
        cli_args: &[String],
        stdin: &mut dyn FnMut() -> Result<Option<Vec<u8>>, RuntimeError>,
    ) -> Result<(Option<Vec<u8>>, bool), RuntimeError> {
        // Try each source in order, returning RAW values (file paths, flags, etc.)
        // File-path auto-conversion happens later in extract_effective_payload()
        //
        // `stdin` is a lazy source so stdin is only consumed when an arg
        // actually reaches its Stdin source — and sources still take
        // precedence over the arg's default value (piped data must beat a
        // declared default).
        for source in &arg_def.sources {
            match source {
                ArgSource::CliFlag { cli_flag } => {
                    if let Some(value) = self.get_cli_flag_value(cli_args, cli_flag) {
                        return Ok((Some(value.into_bytes()), false));
                    }
                }
                ArgSource::Position { position } => {
                    // Positional args: filter out flags and their values
                    let positional = self.get_positional_args(cli_args);
                    if let Some(value) = positional.get(*position) {
                        return Ok((Some(value.clone().into_bytes()), false));
                    }
                }
                ArgSource::Stdin { .. } => {
                    if let Some(data) = stdin()? {
                        return Ok((Some(data), true)); // true = came from stdin
                    }
                }
            }
        }

        // Try default value.
        //
        // The wire contract for an arg stream is "bytes of the typed
        // media URN". For a `media:enc=utf8`-shaped arg that's plain
        // UTF-8 text — NOT a JSON-encoded form. A naive
        // `serde_json::to_vec(default)` would corrupt every string
        // default by wrapping it in `"…"`: a `default_value =
        // serde_json::json!("hf:foo")` would arrive at the handler
        // as the eight bytes `"hf:foo"` (with quotes), which the
        // handler's `String::from_utf8` would surface as a literal
        // quoted string — and downstream parsers (model-spec,
        // system-prompt, etc.) would silently choke on the
        // quotation.
        //
        // The right behaviour is to encode each scalar JSON value
        // as its lexical wire form, matching exactly what the same
        // value typed at the CLI flag would produce:
        //
        // - `Value::String(s)` ⇒ `s.as_bytes()` — the raw text, no
        //   quoting. The CLI equivalent `--flag value` produces
        //   `b"value"`, so this default must too.
        // - `Value::Number(n)` ⇒ the lexical decimal (`"512"`,
        //   `"0.7"`). `serde_json::to_vec` happens to produce the
        //   same bytes for numbers because JSON-numbers and
        //   decimal-text coincide; we route through `to_string()`
        //   anyway so the contract is explicit.
        // - `Value::Bool(b)` ⇒ `"true"` / `"false"`.
        // - `Value::Null` ⇒ `""` (empty bytes). A null default is
        //   identical in semantics to "no default supplied".
        // - `Value::Array(_)` / `Value::Object(_)` ⇒ JSON-encoded
        //   bytes via `serde_json::to_vec`. Composite defaults are
        //   the case where the wire form genuinely IS JSON — a cap
        //   that declares an array default expects to receive that
        //   array as JSON on its arg stream.
        if let Some(default) = &arg_def.default_value {
            let bytes: Vec<u8> = match default {
                serde_json::Value::String(s) => s.as_bytes().to_vec(),
                serde_json::Value::Number(n) => n.to_string().into_bytes(),
                serde_json::Value::Bool(b) => {
                    if *b {
                        b"true".to_vec()
                    } else {
                        b"false".to_vec()
                    }
                }
                serde_json::Value::Null => Vec::new(),
                serde_json::Value::Array(_) | serde_json::Value::Object(_) => {
                    serde_json::to_vec(default)
                        .map_err(|e| RuntimeError::Serialize(e.to_string()))?
                }
            };
            return Ok((Some(bytes), false));
        }

        Ok((None, false))
    }

    /// Get value for a CLI flag (e.g., --model "value")
    fn get_cli_flag_value(&self, args: &[String], flag: &str) -> Option<String> {
        let mut iter = args.iter();
        while let Some(arg) = iter.next() {
            if arg == flag {
                return iter.next().cloned();
            }
            // Handle --flag=value format
            if let Some(stripped) = arg.strip_prefix(&format!("{}=", flag)) {
                return Some(stripped.to_string());
            }
        }
        None
    }

    /// Get positional arguments (non-flag arguments)
    fn get_positional_args(&self, args: &[String]) -> Vec<String> {
        let mut positional = Vec::new();
        let mut skip_next = false;

        for arg in args {
            if skip_next {
                skip_next = false;
                continue;
            }
            if arg.starts_with('-') {
                // This is a flag - skip its value too
                if !arg.contains('=') {
                    skip_next = true;
                }
            } else {
                positional.push(arg.clone());
            }
        }
        positional
    }

    /// Read piped stdin to EOF, blocking until the writer closes its end.
    /// Returns None when stdin is a terminal (interactive — nothing piped)
    /// or delivers zero bytes.
    ///
    /// This deliberately BLOCKS: stdin being non-terminal means the invoker
    /// piped or redirected input, and the only correct interpretation is to
    /// wait for the sender to finish — standard POSIX tool semantics (the
    /// Windows arm always behaved this way). The previous Unix-only
    /// 0-timeout `poll()` peek raced the writer: a spawner that had not yet
    /// written looked identical to "no input at all", so stdin-sourced
    /// required args intermittently went missing under load. Callers keep
    /// stdin consumption LAZY instead — it is only consulted when an arg's
    /// earlier sources yielded nothing — so caps fully satisfied from the
    /// command line never touch stdin and cannot block on it.
    fn read_piped_stdin() -> Result<Option<Vec<u8>>, RuntimeError> {
        use std::io::IsTerminal;

        let stdin = io::stdin();

        // Don't read from stdin if it's a terminal (interactive)
        if stdin.is_terminal() {
            return Ok(None);
        }

        let mut data = Vec::new();
        stdin.lock().read_to_end(&mut data)?;
        if data.is_empty() {
            Ok(None)
        } else {
            Ok(Some(data))
        }
    }

    /// Print help message showing all available subcommands.
    fn print_help(&self, manifest: &CapManifest) {
        let stderr = std::io::stderr();
        let mut handle = stderr.lock();
        use std::io::Write;

        let _ = writeln!(handle, "Usage: {} <command> [options]", manifest.name);
        let _ = writeln!(handle);
        let _ = writeln!(handle, "Commands:");
        let _ = writeln!(
            handle,
            "    {:16} Output cartridge manifest as JSON",
            "manifest"
        );

        for cap in manifest.all_caps() {
            let desc = cap.cap_description.as_deref().unwrap_or(&cap.title);
            let padded_command = format!("{:16}", cap.primary_alias());
            let _ = writeln!(handle, "    {}{}", padded_command, desc);
        }
        let _ = writeln!(handle);
        let _ = writeln!(
            handle,
            "Run '<command> --help' for more information on a command."
        );
    }

    /// Print help for a specific cap.
    fn print_cap_help(&self, cap: &Cap) {
        let stderr = std::io::stderr();
        let mut handle = stderr.lock();
        use std::io::Write;

        let _ = writeln!(handle, "Usage: {} [options]", cap.primary_alias());
        let _ = writeln!(handle);
        let desc = cap.cap_description.as_deref().unwrap_or(&cap.title);
        let _ = writeln!(handle, "{}", desc);
        let _ = writeln!(handle);
        let _ = writeln!(handle, "Arguments:");

        for arg in &cap.args {
            let desc = arg.arg_description.as_deref().unwrap_or("");
            let required_str = if arg.required { " (required)" } else { "" };

            for source in &arg.sources {
                match source {
                    ArgSource::CliFlag { cli_flag } => {
                        let padded_flag = format!("{:16}", cli_flag);
                        let _ = writeln!(handle, "    {}{}{}", padded_flag, desc, required_str);
                    }
                    ArgSource::Position { position } => {
                        let arg_name = format!("<arg{}>", position);
                        let padded_arg = format!("{:16}", arg_name);
                        let _ = writeln!(handle, "    {}{}{}", padded_arg, desc, required_str);
                    }
                    ArgSource::Stdin { .. } => {
                        let _ = writeln!(handle, "    {:16}{}{}", "<stdin>", desc, required_str);
                    }
                }
            }
        }
    }

    /// Run in Cartridge CBOR mode - binary frame protocol via stdin/stdout.
    ///
    /// Requests beyond a pool chain's effective capacity queue on their
    /// cap's own queue. A LOG frame with `level="queued"` is sent back
    /// immediately so the pipeline's per-body activity timeout pauses; when
    /// any chain pool frees, the oldest eligible waiter (global FIFO across
    /// caps) is dequeued and its handler spawned. Frames for queued requests
    /// are buffered in the crossbeam channel (created on REQ) until the
    /// handler's demux drains them.
    async fn run_cbor_mode(&self) -> Result<(), RuntimeError> {
        // The host this cartridge was started by, when one says so: its end
        // is this cartridge's end, as its closing stdin is (docs 13.1). Until
        // the main loop serves (during the handshake) no handler runs, and
        // the process exits at once.
        let host_gone = Arc::new(tokio::sync::Notify::new());
        let serving = Arc::new(AtomicBool::new(false));
        if let Some(host) =
            crate::bifaci::host_watch::host_pid_from_env().map_err(RuntimeError::HostWatch)?
        {
            let told = Arc::clone(&host_gone);
            let serving = Arc::clone(&serving);
            crate::bifaci::host_watch::watch(host, move || {
                if serving.load(Ordering::SeqCst) {
                    told.notify_one();
                } else {
                    std::process::exit(0);
                }
            })
            .map_err(|e| {
                RuntimeError::HostWatch(format!("the watch of the host (pid {host}) could not start: {e}"))
            })?;
        }
        let stdin = tokio::io::stdin();
        let CborStdout {
            handshake_stdout,
            frame_stdout,
        } = prepare_cbor_stdout().map_err(RuntimeError::Io)?;

        let reader = BufReader::new(stdin);

        let mut frame_reader = FrameReader::new(reader);
        // Handshake uses a temporary async writer on the dup'd fd.
        let mut hs_async_writer = tokio::io::BufWriter::new(handshake_stdout);
        let mut hs_frame_writer = FrameWriter::new(&mut hs_async_writer);

        // Materialize the concurrency pools BEFORE the handshake: the HELLO
        // must carry the full pool-state map, and the map is built from the
        // registered handler patterns + the manifest's declarations. Errors
        // here are cartridge-author bugs (an unresolved pool declaration, a
        // duplicate registration) and fail the process at startup, precisely
        // named, rather than surfacing as capacity misbehavior later.
        let initial_pool_states = {
            let handler_patterns: Vec<String> =
                self.handlers.iter().map(|(cap, _)| cap.to_string()).collect();
            let declarations = self.manifest.pool_declarations.clone();
            let pools = RuntimePools::init(&handler_patterns, &declarations)
                .map_err(RuntimeError::Serialize)?;
            let snapshot = pools.snapshot();
            *self.pools.lock().expect("runtime pools mutex poisoned") = Some(pools);
            snapshot
        };

        let negotiated_limits = handshake_accept(
            &mut frame_reader,
            &mut hs_frame_writer,
            &self.manifest_data,
            &initial_pool_states,
        )
        .await?;
        frame_reader.set_limits(negotiated_limits.clone());
        // Flush and drop the async handshake writer; safe_fd stays open for sync writes.
        drop(hs_frame_writer);
        hs_async_writer.flush().await.map_err(RuntimeError::Io)?;
        drop(hs_async_writer);
        let frame_stdout = frame_stdout.into_file().map_err(RuntimeError::Io)?;

        // Create output channel using std::sync::mpsc so the writer thread is
        // completely decoupled from tokio. Metal/GCD on macOS can steal all
        // tokio worker threads during large model loading, freezing tokio tasks
        // (including tokio::spawn writer tasks and interval timers). A plain
        // std::thread with blocking I/O is immune to this.
        let (output_tx_sync, output_rx_sync) = std::sync::mpsc::channel::<Frame>();

        // Wrap in a newtype so existing code that calls output_tx.send() still works.
        // We bridge tokio::sync::mpsc → std::sync::mpsc via a forwarding task below.
        let (output_tx, mut output_rx) = tokio::sync::mpsc::unbounded_channel::<Frame>();

        // Forward tokio channel → std channel so async handlers can still use output_tx.
        let fwd_tx = output_tx_sync.clone();
        tokio::spawn(async move {
            while let Some(frame) = output_rx.recv().await {
                if fwd_tx.send(frame).is_err() {
                    break;
                }
            }
        });

        // Spawn writer thread on a plain OS thread — immune to tokio/Metal/GCD.
        let writer_limits = negotiated_limits.clone();
        let writer_stragglers = Arc::clone(&self.straggler_counters);
        let writer_handle = std::thread::spawn(move || {
            let mut writer = std::io::BufWriter::new(frame_stdout);
            let mut seq_assigner = SeqAssigner::new();
            let mut terminated = crate::bifaci::stats::TerminatedFlows::new(1024);
            'outer: while let Ok(frame) = output_rx_sync.recv() {
                match write_gated(
                    frame,
                    &mut writer,
                    &writer_limits,
                    &mut seq_assigner,
                    &mut terminated,
                    &writer_stragglers,
                ) {
                    GatedWrite::WriterDead => break,
                    GatedWrite::Written | GatedWrite::SuppressedStraggler => {}
                }
                // Flush when no more frames are immediately available so the
                // host sees progress/log frames without waiting for the
                // BufWriter to fill. We must NOT consume the next queued
                // frame here: peek with a zero-cost emptiness check via a
                // separate try_recv that, when it does pull a frame, must
                // be processed in the next iteration. To avoid losing the
                // frame, we only flush when try_recv reports Empty; if it
                // returns a frame, we re-inject it by handling it inline.
                match output_rx_sync.try_recv() {
                    Err(std::sync::mpsc::TryRecvError::Empty) => {
                        if let Err(e) = writer.flush() {
                            tracing::error!(
                                target: "cartridge_runtime",
                                error = %e,
                                "[CartridgeRuntime] writer thread: flush failed"
                            );
                            break;
                        }
                    }
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => break,
                    Ok(next_frame) => match write_gated(
                        next_frame,
                        &mut writer,
                        &writer_limits,
                        &mut seq_assigner,
                        &mut terminated,
                        &writer_stragglers,
                    ) {
                        GatedWrite::WriterDead => break 'outer,
                        GatedWrite::Written | GatedWrite::SuppressedStraggler => {}
                    },
                }
            }
            let _ = writer.flush();
        });

        // Track pending peer requests (cartridge invoking host caps)
        let pending_peer_requests: Arc<Mutex<HashMap<MessageId, PendingPeerRequest>>> =
            Arc::new(Mutex::new(HashMap::new()));

        // Track active requests (incoming, frames routed here regardless of queue state).
        // The crossbeam sender lives here so the frame reader loop can route
        // STREAM_START/CHUNK/STREAM_END/END frames to it. This happens even for
        // queued requests — frames accumulate in the crossbeam channel until the
        // handler is spawned.
        let mut active_requests: HashMap<MessageId, ActiveRequest> = HashMap::new();

        // Track active handler tasks by request ID for per-request abort
        let mut active_handlers: HashMap<MessageId, JoinHandle<()>> = HashMap::new();
        // Track routing IDs per handler for stamping ERR frames on cancel
        let mut handler_routing_ids: HashMap<MessageId, Option<MessageId>> = HashMap::new();
        // Per-request open live-feed handles (13.2 §Live Feeds). A non-force
        // Cancel on a request with open feeds is a STOP: close the tap and
        // let the run drain (15.2 §Runs Stop) — the handler ends naturally.
        let mut live_feed_handles_by_rid: HashMap<
            MessageId,
            Arc<Mutex<Vec<crate::bifaci::live_feed::LiveFeedHandle>>>,
        > = HashMap::new();
        // Track cancelled requests to prevent duplicate ERR frames
        let mut cancelled_requests: std::collections::HashMap<MessageId, CancelReason> =
            std::collections::HashMap::new();
        // Each running handler's terminal claim (see `TerminalClaim`), until
        // it reports done.
        let mut terminal_claims: HashMap<MessageId, TerminalClaim> = HashMap::new();

        // Routes inbound CREDIT frames to the gates of streams local senders are
        // writing. Gates register when an OutputStream starts a credited stream;
        // close_request releases waiters on terminal/cancel.
        let credit_router = crate::bifaci::credit::CreditRouter::new();

        // The registered pattern serving each running handler — the pool
        // chain to release when it finishes. (The waiting queues themselves
        // live inside RuntimePools: queues lead to pools.)
        let mut handler_patterns: HashMap<MessageId, String> = HashMap::new();

        // Notification channel: handlers send their RID when they finish so the main
        // loop can check cancelled state and send deferred ERR CANCELLED if needed.
        let (handler_done_tx, mut handler_done_rx) =
            tokio::sync::mpsc::unbounded_channel::<MessageId>();

        // Spawn a reader task that feeds frames into a channel.
        // This decouples stdin reading from the main select loop so that
        // handler-done signals can wake the loop even when no frames arrive.
        let (frame_tx, mut frame_rx) =
            tokio::sync::mpsc::unbounded_channel::<Result<Frame, CborError>>();
        // On a thread of its own, which also answers heartbeats: see
        // `spawn_frame_reader` for why neither may depend on this runtime.
        spawn_frame_reader(
            frame_reader,
            HeartbeatResponder {
                pools: Arc::clone(&self.pools),
                drop_counters: Arc::clone(&self.drop_counters),
                straggler_counters: Arc::clone(&self.straggler_counters),
                live_feed_overruns: Arc::clone(&self.live_feed_overruns),
            },
            output_tx_sync,
            frame_tx,
        )
        .map_err(RuntimeError::Io)?;

        serving.store(true, Ordering::SeqCst);

        // Main loop: select between incoming frames and handler completion signals.
        // When a handler finishes it sends its RID on handler_done_tx, waking the
        // loop so it can check cancelled state, send deferred ERR if needed, and
        // drain the queue immediately — without waiting for the next frame from stdin.
        loop {
            // Drain queues: admit the oldest waiting request (global FIFO
            // across caps) whose whole pool chain has room, until none is
            // eligible. Admission and the active-count increments are one
            // atomic step inside the pools mutex.
            loop {
                let queued = {
                    let mut pools = self.pools.lock().expect("runtime pools mutex poisoned");
                    match pools.as_mut().expect("pools materialized at startup").admit_next() {
                        Some(q) => q,
                        None => break,
                    }
                };

                // Notify the caller that this request has been dequeued and is
                // starting. The "dequeued" level is the counterpart to "queued":
                // on the pipeline side, ActivityTimer unpauses and resets the
                // timeout clock, and the stall tracker is touched.
                let mut dequeued_log = Frame::log(
                    queued.request_id.clone(),
                    "dequeued",
                    crate::failure::AttributionClass::Internal,
                    "Request dequeued, handler starting",
                    None,
                );
                dequeued_log.routing_id = queued.routing_id.clone();
                let _ = output_tx.send(dequeued_log);

                let handler_rid = queued.request_id.clone();
                let handler_xid = queued.routing_id.clone();
                let feed_handles: Arc<Mutex<Vec<crate::bifaci::live_feed::LiveFeedHandle>>> =
                    Arc::new(Mutex::new(Vec::new()));
                live_feed_handles_by_rid.insert(handler_rid.clone(), Arc::clone(&feed_handles));
                handler_patterns.insert(handler_rid.clone(), queued.pattern.clone());
                let handle = spawn_handler(
                    queued.raw_rx,
                    queued.factory,
                    queued.cap_urn,
                    &queued.pattern,
                    queued.request_id,
                    queued.routing_id,
                    &output_tx,
                    &pending_peer_requests,
                    &self.manifest,
                    &self.live_families,
                    negotiated_limits.max_chunk,
                    &handler_done_tx,
                    &self.drop_counters,
                    &credit_router,
                    negotiated_limits.initial_credit,
                    &self.live_feed_overruns,
                    &feed_handles,
                    {
                        let claim = TerminalClaim::open();
                        terminal_claims.insert(handler_rid.clone(), claim.clone());
                        claim
                    },
                    &self.policy,
                );
                active_handlers.insert(handler_rid.clone(), handle);
                handler_routing_ids.insert(handler_rid, handler_xid);
            }

            // Select: either a frame arrives from stdin or a handler finishes.
            let frame = tokio::select! {
                biased;
                // Handler done — reap by RID, release credit waiters (L13),
                // send deferred ERR if cancelled.
                Some(rid) = handler_done_rx.recv() => {
                    active_handlers.remove(&rid);
                    // Release the finished handler's whole pool chain — the
                    // atomic counterpart of its admission.
                    let pattern = handler_patterns.remove(&rid).unwrap_or_else(|| {
                        panic!("finished handler {rid:?} has no recorded pool pattern")
                    });
                    self.pools
                        .lock()
                        .expect("runtime pools mutex poisoned")
                        .as_mut()
                        .expect("pools materialized at startup")
                        .release(&pattern);
                    credit_router.close_request(&rid, "END");
                    // A finished handler's feeds are over — close any the
                    // provider hasn't observed as ended yet, and forget them.
                    if let Some(handles) = live_feed_handles_by_rid.remove(&rid) {
                        for handle in handles.lock().unwrap().iter() {
                            handle.discard();
                        }
                    }
                    terminal_claims.remove(&rid);
                    if let Some(reason) = cancelled_requests.remove(&rid) {
                        let routing_id = handler_routing_ids.remove(&rid).flatten();
                        let mut err = Frame::err(
                            rid,
                            reason.terminal_code(),
                            reason.terminal_class(),
                            &reason.terminal_message(),
                            None,
                        );
                        err.routing_id = routing_id;
                        let _ = output_tx.send(err);
                    } else {
                        handler_routing_ids.remove(&rid);
                    }
                    continue
                },
                // A handler changed what one of its pools can serve: look at
                // the line again (the top of the loop admits whoever can go).
                _ = self.pools_changed.notified() => continue,
                // The host's process has ended: as stdin's end.
                _ = host_gone.notified() => break,
                // Frame from reader task.
                result = frame_rx.recv() => {
                    match result {
                        Some(Ok(f)) => f,
                        Some(Err(e)) => return Err(e.into()),
                        None => break, // Reader task ended (EOF)
                    }
                }
            };

            match frame.frame_type {
                FrameType::Req => {
                    // Extract routing_id (XID) FIRST — all error paths must include it
                    let routing_id = frame.routing_id.clone();

                    let cap_urn = match frame.cap.as_ref() {
                        Some(urn) => urn.clone(),
                        None => {
                            let mut err_frame = Frame::err(
                                frame.id,
                                crate::EngineCode::InvalidRequest.as_str(),
                                crate::failure::AttributionClass::Internal,
                                "Request missing cap URN",
                                None,
                            );
                            err_frame.routing_id = routing_id;
                            let _ = output_tx.send(err_frame);
                            continue;
                        }
                    };

                    let (pattern, factory) = match self.find_handler_with_pattern(&cap_urn) {
                        Ok(Some(found)) => found,
                        Err(e) => {
                            let mut err_frame = Frame::err(
                                frame.id.clone(),
                                crate::EngineCode::InvalidRequest.as_str(),
                                crate::failure::AttributionClass::Internal,
                                &format!("Request cap URN '{}' does not parse: {}", cap_urn, e),
                                None,
                            );
                            err_frame.routing_id = routing_id;
                            let _ = output_tx.send(err_frame);
                            continue;
                        }
                        Ok(None) => {
                            // A dispatched cap this binary doesn't handle is a
                            // deployment/manifest mismatch — Environment.
                            let mut err_frame = Frame::err(
                                frame.id.clone(),
                                crate::EngineCode::NoHandler.as_str(),
                                crate::failure::AttributionClass::Environment,
                                &format!("No handler registered for cap: {}", cap_urn),
                                None,
                            );
                            err_frame.routing_id = routing_id;
                            let _ = output_tx.send(err_frame);
                            continue;
                        }
                    };

                    // No routed request before the host's first policy: a
                    // cartridge never serves work without knowing what it may
                    // do. The host's identity check belongs to the handshake
                    // and comes before any policy (12.3).
                    if self.policy.current().is_none() && !is_identity_request(&cap_urn) {
                        let mut err_frame = Frame::err(
                            frame.id,
                            crate::EngineCode::ProtocolViolation.as_str(),
                            crate::failure::AttributionClass::Internal,
                            &format!(
                                "request for '{}' arrived before the host sent its policy; \
                                 a host sends Policy before it routes anything to a cartridge",
                                cap_urn
                            ),
                            None,
                        );
                        err_frame.routing_id = routing_id;
                        let _ = output_tx.send(err_frame);
                        continue;
                    }

                    if frame.payload.as_ref().map_or(false, |p| !p.is_empty()) {
                        let mut err_frame = Frame::err(
                            frame.id,
                            crate::EngineCode::ProtocolError.as_str(),
                            crate::failure::AttributionClass::Internal,
                            "REQ frame must have empty payload - use STREAM_START for arguments",
                            None,
                        );
                        err_frame.routing_id = routing_id;
                        let _ = output_tx.send(err_frame);
                        continue;
                    }

                    let request_id = frame.id.clone();

                    // Create channel for streaming frames to handler.
                    // Always created immediately so subsequent frames (STREAM_START,
                    // CHUNK, END) are routed here even if the handler isn't spawned
                    // yet. Frames accumulate in the crossbeam channel until the handler
                    // is spawned and the demux drains them.
                    let (raw_tx, raw_rx) = crossbeam_channel::unbounded();
                    active_requests.insert(request_id.clone(), ActiveRequest { raw_tx });

                    // Admit through the cap's whole pool chain, or queue on
                    // the cap's OWN queue — a saturated sibling cap never
                    // holds this request back except through a pool they
                    // genuinely share.
                    let arrived = self
                        .pools
                        .lock()
                        .expect("runtime pools mutex poisoned")
                        .as_mut()
                        .expect("pools materialized at startup")
                        .arrive(QueuedRequest {
                            factory,
                            cap_urn,
                            pattern: pattern.clone(),
                            ticket: 0, // the model's, once in line
                            routing_id: routing_id.clone(),
                            request_id: request_id.clone(),
                            raw_rx,
                        });
                    match arrived {
                        Arrived::Queued { position } => {
                            // Chain full — the request is in line; say so.
                            let mut log_frame = Frame::log(
                                request_id,
                                "queued",
                                crate::failure::AttributionClass::Internal,
                                &format!(
                                    "Request queued (position {} on pool '{}')",
                                    position, pattern
                                ),
                                None,
                            );
                            log_frame.routing_id = routing_id;
                            let _ = output_tx.send(log_frame);
                        }
                        Arrived::Admitted(admitted) => {
                            // Chain has room — spawn handler immediately.
                            let handler_rid = request_id.clone();
                            let handler_xid = routing_id.clone();
                            let feed_handles: Arc<
                                Mutex<Vec<crate::bifaci::live_feed::LiveFeedHandle>>,
                            > = Arc::new(Mutex::new(Vec::new()));
                            live_feed_handles_by_rid
                                .insert(handler_rid.clone(), Arc::clone(&feed_handles));
                            handler_patterns.insert(handler_rid.clone(), pattern.clone());
                            let handle = spawn_handler(
                                admitted.raw_rx,
                                admitted.factory,
                                admitted.cap_urn,
                                &pattern,
                                request_id,
                                routing_id,
                                &output_tx,
                                &pending_peer_requests,
                                &self.manifest,
                                &self.live_families,
                                negotiated_limits.max_chunk,
                                &handler_done_tx,
                                &self.drop_counters,
                                &credit_router,
                                negotiated_limits.initial_credit,
                                &self.live_feed_overruns,
                                &feed_handles,
                                {
                                    let claim = TerminalClaim::open();
                                    terminal_claims.insert(handler_rid.clone(), claim.clone());
                                    claim
                                },
                                &self.policy,
                            );
                            active_handlers.insert(handler_rid.clone(), handle);
                            handler_routing_ids.insert(handler_rid, handler_xid);
                        }
                    }
                }

                // Route STREAM_START / CHUNK / STREAM_END / LOG to active request or peer response
                FrameType::StreamStart
                | FrameType::Chunk
                | FrameType::StreamEnd
                | FrameType::Log => {
                    // Try active request first
                    if let Some(ar) = active_requests.get(&frame.id) {
                        if ar.raw_tx.send(frame.clone()).is_err() {
                            active_requests.remove(&frame.id);
                        }
                        continue;
                    }

                    // Try peer response
                    let peer = pending_peer_requests.lock().unwrap();
                    if let Some(pr) = peer.get(&frame.id) {
                        let _ = pr.sender.send(frame.clone());
                    } else {
                        tracing::warn!("[CartridgeRuntime] {:?} rid={:?} not found in active_requests or pending_peer_requests", frame.frame_type, frame.id);
                    }
                    drop(peer);
                }

                FrameType::End => {
                    // Try active request first -- send END then remove
                    if let Some(ar) = active_requests.remove(&frame.id) {
                        let _ = ar.raw_tx.send(frame.clone());
                        // raw_tx dropped here → Demux sees channel close after END
                        continue;
                    }

                    // Try peer response — send END then remove
                    let mut peer = pending_peer_requests.lock().unwrap();
                    if let Some(pr) = peer.remove(&frame.id) {
                        let _ = pr.sender.send(frame.clone());
                    } else {
                        tracing::warn!("[CartridgeRuntime] END for unknown rid={:?} (not in active_requests or pending_peer_requests)", frame.id);
                    }
                    drop(peer);
                }

                FrameType::Err => {
                    tracing::error!(
                        "[CartridgeRuntime] ERR received: rid={:?} code={:?} msg={:?}",
                        frame.id,
                        frame.error_code(),
                        frame.error_message()
                    );
                    // Try active request first
                    if let Some(ar) = active_requests.remove(&frame.id) {
                        let _ = ar.raw_tx.send(frame.clone());
                        continue;
                    }

                    // Try peer response
                    let mut peer = pending_peer_requests.lock().unwrap();
                    if let Some(pr) = peer.remove(&frame.id) {
                        let _ = pr.sender.send(frame.clone());
                    }
                    drop(peer);
                }

                FrameType::CloseStream => {
                    // The tap-off (15.2 §Runs Stop): close the request's live
                    // feed taps — the feeds end, the handler drains its input,
                    // and the request ends NATURALLY with END and complete
                    // outputs. Nothing is cancelled; host-side request state
                    // is untouched. A CloseStream for a request holding no
                    // open feed is a caller's mistake, logged and ignored —
                    // it never turns into an abort. `stream_id` names one
                    // feed; absent closes them all.
                    let target_rid = frame.id.clone();
                    let closed = live_feed_handles_by_rid
                        .get(&target_rid)
                        .map(|handles| {
                            let handles = handles.lock().unwrap();
                            let mut n = 0usize;
                            for handle in handles.iter() {
                                if frame
                                    .stream_id
                                    .as_deref()
                                    .map_or(true, |id| handle.stream_id() == Some(id))
                                {
                                    handle.close();
                                    n += 1;
                                }
                            }
                            n
                        })
                        .unwrap_or(0);
                    if closed == 0 {
                        tracing::warn!(
                            target: "cartridge_runtime",
                            rid = ?target_rid,
                            stream_id = ?frame.stream_id,
                            "[CartridgeRuntime] CloseStream for a request with no matching open live feed — nothing to close, request continues"
                        );
                    } else {
                        tracing::info!(
                            target: "cartridge_runtime",
                            rid = ?target_rid,
                            feeds = closed,
                            "[CartridgeRuntime] CloseStream: closed live feed(s) — the run drains and ends naturally"
                        );
                    }
                    continue;
                }

                FrameType::Cancel => {
                    let target_rid = frame.id.clone();
                    // The attribution rides in meta like an ERR's; a Cancel
                    // with none is still a cancel (unattributed).
                    let reason = frame
                        .cancel_reason()
                        .expect("a Cancel frame always yields a reason");

                    // Skip if already cancelled (prevent duplicate ERR)
                    if cancelled_requests.contains_key(&target_rid) {
                        continue;
                    }

                    // Close any live feeds the request holds so a capture
                    // source does not keep producing for a request that is
                    // ending with ERR.
                    if let Some(handles) = live_feed_handles_by_rid.remove(&target_rid) {
                        for handle in handles.lock().unwrap().iter() {
                            handle.discard();
                        }
                    }

                    // Case 1: Request is queued on its singleton pool —
                    // remove it (it holds no chain slots), send ERR.
                    let removed = self
                        .pools
                        .lock()
                        .expect("runtime pools mutex poisoned")
                        .as_mut()
                        .expect("pools materialized at startup")
                        .remove_queued(&target_rid);
                    if let Some(queued) = removed {
                        active_requests.remove(&target_rid);
                        let mut err = Frame::err(
                            target_rid.clone(),
                            reason.terminal_code(),
                            reason.terminal_class(),
                            &format!("{} (while queued)", reason.terminal_message()),
                            None,
                        );
                        err.routing_id = queued.routing_id;
                        let _ = output_tx.send(err);
                        continue;
                    }

                    // Case 2: Request has an active handler — cooperative cancel.
                    // force_kill is handled at the host level (kills the process);
                    // the cartridge runtime only ever sees cooperative cancels.
                    // Close the input channel so the handler's demux sees disconnect
                    // and the handler exits naturally. ERR CANCELLED is deferred
                    // until handlerDone(RID) arrives — this guarantees the handler's
                    // stream lifecycle completes (no orphaned streams) and produces
                    // identical wire behavior regardless of implementation language.
                    if active_handlers.contains_key(&target_rid) {
                        // The handler may already have sent its terminal and
                        // not yet reported done: then the request is over, and
                        // a cancel's ERR would be its second terminal.
                        let claimed = terminal_claims
                            .get(&target_rid)
                            .expect("a running handler has a terminal claim")
                            .for_cancel();
                        if !claimed {
                            tracing::debug!(
                                target: "cartridge_runtime",
                                rid = ?target_rid,
                                "cancel for a request whose handler already ended it — nothing to send"
                            );
                            continue;
                        }
                        cancelled_requests.insert(target_rid.clone(), reason.clone());
                        active_requests.remove(&target_rid);
                        // Release any credit-blocked writers immediately (L13,
                        // L17) — a cancelled producer must not hang on credit.
                        credit_router.close_request(&target_rid, reason.terminal_code());

                        // Cancel peer calls originating from this request
                        let peer_rids_to_cancel: Vec<(MessageId, Option<MessageId>)> = {
                            let peer = pending_peer_requests.lock().unwrap();
                            peer.iter()
                                .filter(|(_, pr)| pr.origin_request_id == target_rid)
                                .map(|(rid, pr)| (rid.clone(), pr.origin_routing_id.clone()))
                                .collect()
                        };
                        // Peer calls end under the SAME reason — a peer of an
                        // aborted request is collateral of the same failure.
                        for (peer_rid, _) in &peer_rids_to_cancel {
                            let cancel = Frame::cancel(peer_rid.clone(), &reason);
                            let _ = output_tx.send(cancel);
                        }
                        {
                            let mut peer = pending_peer_requests.lock().unwrap();
                            for (peer_rid, _) in &peer_rids_to_cancel {
                                peer.remove(peer_rid);
                            }
                        }
                        continue;
                    }

                    // Case 3: Unknown RID — silently ignore
                }

                FrameType::Credit => {
                    // Flow-control grant for one of this request's output streams.
                    // Grants only ever unblock a credit-waiting sender; a grant for
                    // a request with no registered gate (request finished, or its
                    // output is not credit-blocked) is a correct no-op.
                    if !credit_router.grant(&frame) {
                        tracing::trace!(
                            target: "cartridge_runtime",
                            rid = ?frame.id,
                            stream_id = ?frame.stream_id,
                            credits = ?frame.credit_count(),
                            "CREDIT for request with no registered gate — no-op"
                        );
                    }
                }

                FrameType::Heartbeat => {
                    // ALREADY ANSWERED, by the reader's own thread (see
                    // `spawn_frame_reader`). It is passed on only so this
                    // loop turns: a probe may have raised a pool's capacity,
                    // and the admission at the top of the loop is what lets
                    // a waiting request in.
                }

                FrameType::Hello => {
                    let err_frame = Frame::err(
                        frame.id,
                        crate::EngineCode::ProtocolError.as_str(),
                        crate::failure::AttributionClass::Internal,
                        "Unexpected HELLO after handshake",
                        None,
                    );
                    let _ = output_tx.send(err_frame);
                }

                FrameType::RelayNotify | FrameType::RelayState => {
                    return Err(CborError::Protocol(format!(
                        "Relay frame {:?} must not reach cartridge runtime",
                        frame.frame_type
                    ))
                    .into());
                }

                // The host's new policy (12.2 §Policy): every handler's
                // `network()` reads it at its next check, running ones too.
                FrameType::Policy => match frame.host_policy() {
                    Some(Ok(policy)) => {
                        tracing::info!(
                            target: "cartridge_runtime",
                            network = policy.network.as_str(),
                            "host policy"
                        );
                        self.policy.set(policy);
                    }
                    Some(Err(why)) => return Err(CborError::Protocol(why).into()),
                    None => unreachable!("a Policy frame always answers host_policy"),
                },
            }
        }

        // The host has closed stdin, or its process has ended (docs 13.1,
        // "When the host goes"): nothing more will ask this cartridge for
        // anything, and nothing it writes will be read. Every live feed is
        // closed and what it still holds is dropped, as an abort's is, and every
        // running handler is cancelled as a Cancel does, writing no frame:
        // its input ends, a writer waiting for credit is released, and its
        // peer calls go unanswered. A handler that reads a feed whole ends
        // with the feed; one that does not end within the grace is not waited
        // for, and the process exits.
        let grace = tokio::time::Instant::now() + HOST_GONE_GRACE;
        for handles in live_feed_handles_by_rid.values() {
            for handle in handles.lock().unwrap().iter() {
                handle.discard();
            }
        }
        credit_router.close_all(crate::EngineCode::Cancelled.as_str());
        active_requests.clear();
        pending_peer_requests.lock().unwrap().clear();
        // The reader's thread ends by itself: at EOF, or on its next frame
        // once this loop's receiver is gone. It may be blocked in a read of
        // stdin and is not waited for.
        drop(frame_rx);
        drop(output_tx);

        let _ = tokio::time::timeout_at(grace, async {
            for (_, handle) in active_handlers {
                let _ = handle.await;
            }
        })
        .await;
        // What the handlers wrote before they ended goes out, when the host
        // still reads it.
        let _ = tokio::time::timeout_at(
            grace,
            tokio::task::spawn_blocking(move || {
                let _ = writer_handle.join();
            }),
        )
        .await;

        // Exits here rather than returning: a handler still running past the
        // grace would keep the process alive in the runtime's shutdown.
        std::process::exit(0)
    }

    /// The host's live network policy (12.2 §Policy), for what a cartridge
    /// builds once and keeps — an HTTP client, a connection pool — and asks
    /// before every call. It is the same policy every request's
    /// [`Request::network`] reads.
    pub fn network(&self) -> NetworkAccess {
        NetworkAccess::new(Arc::clone(&self.policy))
    }

    /// Get the current protocol limits
    pub fn limits(&self) -> &Limits {
        &self.limits
    }
}

/// Get this process's own physical memory footprint and RSS in MB.
/// Uses `proc_pid_rusage(getpid(), RUSAGE_INFO_V4)` which is always permitted,
/// even inside a macOS sandbox (the sandbox only blocks querying OTHER processes).
/// Returns `(footprint_mb, rss_mb)` or `None` on failure.
#[cfg(target_os = "macos")]
fn get_own_memory_mb() -> Option<(u64, u64)> {
    let mut info: libc::rusage_info_v4 = unsafe { std::mem::zeroed() };
    let result = unsafe {
        libc::proc_pid_rusage(
            std::process::id() as libc::pid_t,
            4, // RUSAGE_INFO_V4
            &mut info as *mut _ as *mut libc::rusage_info_t,
        )
    };
    if result == 0 {
        Some((
            info.ri_phys_footprint / (1024 * 1024),
            info.ri_resident_size / (1024 * 1024),
        ))
    } else {
        None
    }
}

#[cfg(not(target_os = "macos"))]
fn get_own_memory_mb() -> Option<(u64, u64)> {
    None
}


/// What a heartbeat reply is made from. All of it is shared state behind
/// locks and atomics, so a reply can be built from any thread.
struct HeartbeatResponder {
    pools: Arc<Mutex<Option<RuntimePools>>>,
    drop_counters: Arc<crate::bifaci::stats::DropCounters>,
    straggler_counters: Arc<crate::bifaci::stats::StragglerCounters>,
    live_feed_overruns: Arc<std::sync::atomic::AtomicU64>,
}

impl HeartbeatResponder {
    /// The reply to one heartbeat probe — or the ERR that refuses it.
    fn answer(&self, frame: &Frame) -> Frame {
        // The heartbeat is the capacity CONFIG channel: a probe may carry the
        // operator's desired `configured` values. The whole batch is validated
        // first — an unknown pool refuses it all with an ERR naming it, and
        // the probe gets that ERR instead of a reply, so the host's awaited
        // apply fails precisely rather than silently.
        if let Some(bytes) = frame.desired_capacity_bytes() {
            let applied = crate::bifaci::pools::decode_desired(bytes).and_then(|desired| {
                self.pools
                    .lock()
                    .expect("runtime pools mutex poisoned")
                    .as_mut()
                    .expect("pools materialized at startup")
                    .apply_desired(&desired)
            });
            if let Err(reason) = applied {
                return Frame::err(
                    frame.id.clone(),
                    crate::EngineCode::UnknownPool.as_str(),
                    crate::failure::AttributionClass::Internal,
                    &format!("desired capacities refused: {reason}"),
                    None,
                );
            }
        }
        let mut response = Frame::heartbeat(frame.id.clone());
        let mut meta = std::collections::BTreeMap::new();
        if let Some((footprint_mb, rss_mb)) = get_own_memory_mb() {
            meta.insert(
                "footprint_mb".into(),
                ciborium::Value::Integer(footprint_mb.into()),
            );
            meta.insert("rss_mb".into(), ciborium::Value::Integer(rss_mb.into()));
        }
        // Protocol observability (L8): the cartridge's dropped-frame total
        // rides every heartbeat so the host can surface it without a
        // dedicated stats round-trip. The benign straggler total rides
        // alongside, under its own name — stragglers are not drops.
        meta.insert(
            "drops_total".into(),
            ciborium::Value::Integer(
                u64::try_from(self.drop_counters.total())
                    .expect("drop total must fit the protocol's uint64 domain")
                    .into(),
            ),
        );
        meta.insert(
            "stragglers_total".into(),
            ciborium::Value::Integer(
                u64::try_from(self.straggler_counters.total())
                    .expect("straggler total must fit the protocol's uint64 domain")
                    .into(),
            ),
        );
        meta.insert(
            "overruns_total".into(),
            ciborium::Value::Integer(
                self.live_feed_overruns
                    .load(std::sync::atomic::Ordering::Relaxed)
                    .into(),
            ),
        );
        // The full concurrency-pool state — capacities, active and queued per
        // pool — rides every heartbeat reply. Mandatory: the host hard-errors
        // on a reply without it.
        let pool_snapshot = self
            .pools
            .lock()
            .expect("runtime pools mutex poisoned")
            .as_ref()
            .expect("pools materialized at startup")
            .snapshot();
        meta.insert(
            crate::bifaci::pools::META_POOLS.into(),
            ciborium::Value::Bytes(crate::bifaci::pools::encode_pool_states(&pool_snapshot)),
        );
        response.meta = Some(meta);
        response
    }
}

/// Read the host's frames on a thread of their own, and answer its heartbeats
/// from there.
///
/// A HEARTBEAT ASKS WHETHER THE CARTRIDGE IS THERE, and the host gives it ten
/// seconds to say so. The frames were read by a task on the cartridge's
/// runtime, answered by the main loop on the same runtime, and handed to the
/// writer by a third task on it — so the answer waited on whatever the
/// handlers were doing. A handler that kept the runtime's threads busy (a
/// download's worth of hashing, a long document rendered page after page) got
/// its cartridge declared dead in the middle of work it was doing correctly,
/// and the work was thrown away.
///
/// The writer was already a plain thread for this reason. The reader is now
/// one too, with a small runtime of its own to drive the async read, and it
/// answers a heartbeat itself, straight into the writer's queue: nothing
/// between the probe arriving and the reply leaving touches the runtime the
/// handlers run on. Every frame, heartbeats included, is still passed to the
/// main loop, in the order it arrived.
///
/// What this does NOT claim: that the handlers are making progress. That is
/// what a request's own activity and stall tracking say. A heartbeat says the
/// process is alive and reading its input.
fn spawn_frame_reader<R>(
    mut frame_reader: FrameReader<R>,
    responder: HeartbeatResponder,
    output: std::sync::mpsc::Sender<Frame>,
    frames: tokio::sync::mpsc::UnboundedSender<Result<Frame, CborError>>,
) -> io::Result<thread::JoinHandle<()>>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    thread::Builder::new()
        .name("capdag-frame-reader".into())
        .spawn(move || {
            runtime.block_on(async move {
                loop {
                    match frame_reader.read().await {
                        Ok(Some(frame)) => {
                            if frame.frame_type == FrameType::Heartbeat
                                && output.send(responder.answer(&frame)).is_err()
                            {
                                break; // The writer is gone — shutting down
                            }
                            if frames.send(Ok(frame)).is_err() {
                                break; // Main loop dropped — shutting down
                            }
                        }
                        Ok(None) => break, // EOF — stdin closed
                        Err(e) => {
                            let _ = frames.send(Err(e));
                            break;
                        }
                    }
                }
            });
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::urn::media_urn::MEDIA_FILE_PATH;
    use crate::bifaci::frame::DEFAULT_MAX_CHUNK;

    /// A responder over real pools (none declared), as a started cartridge has.
    fn responder_with_no_pools() -> HeartbeatResponder {
        let pools = RuntimePools::init(&[], &crate::bifaci::pools::PoolDeclarations::default())
            .expect("no patterns and no declarations is a valid cartridge");
        HeartbeatResponder {
            pools: Arc::new(Mutex::new(Some(pools))),
            drop_counters: Arc::new(crate::bifaci::stats::DropCounters::new()),
            straggler_counters: Arc::new(crate::bifaci::stats::StragglerCounters::new()),
            live_feed_overruns: Arc::new(std::sync::atomic::AtomicU64::new(7)),
        }
    }

    /// Write frames as the host would, from a runtime that then goes away.
    fn host_writes(mut host_side: tokio::io::DuplexStream, frames: Vec<Frame>) -> tokio::io::DuplexStream {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async {
            let mut writer = FrameWriter::new(&mut host_side);
            for frame in &frames {
                writer.write(frame).await.expect("the host's write");
            }
            host_side.flush().await.expect("the host's flush");
        });
        host_side
    }

    // TEST12647: A heartbeat is answered when NO runtime of the cartridge's is turning — the reader's thread answers it by itself. A cartridge whose handlers kept its runtime busy was declared dead in the middle of correct work, because the reply waited on that runtime three times over.
    #[test]
    fn test12647_heartbeat_is_answered_without_the_handlers_runtime() {
        let (host_side, cartridge_side) = tokio::io::duplex(64 * 1024);
        let (output_tx, output_rx) = std::sync::mpsc::channel::<Frame>();
        let (frames_tx, mut frames_rx) = tokio::sync::mpsc::unbounded_channel();
        spawn_frame_reader(FrameReader::new(cartridge_side), responder_with_no_pools(), output_tx, frames_tx)
            .expect("the reader's thread starts");

        let probe = MessageId::new_uuid();
        // This test's own thread runs no runtime from here on: whatever
        // answers, it is not something this thread drives.
        let _host_side = host_writes(host_side, vec![Frame::heartbeat(probe.clone())]);

        let reply = output_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the heartbeat is answered with no handler runtime running");
        assert_eq!(reply.frame_type, FrameType::Heartbeat);
        assert_eq!(reply.id, probe, "the reply is to the probe that was sent");
        let meta = reply.meta.expect("a heartbeat reply carries its meta");
        assert!(
            meta.contains_key(crate::bifaci::pools::META_POOLS),
            "the pool state rides every reply; the host refuses one without it"
        );
        assert_eq!(meta.get("overruns_total"), Some(&ciborium::Value::Integer(7u64.into())));

        // And the main loop is still told, so that it turns and admits.
        let passed_on = frames_rx.blocking_recv().expect("the frame is passed on").expect("as a frame");
        assert_eq!(passed_on.frame_type, FrameType::Heartbeat);
        assert_eq!(passed_on.id, probe);
    }

    // TEST12648: Every other frame goes to the main loop untouched and in order, and nothing is written for it; the end of input ends the reader and closes the loop's channel.
    #[test]
    fn test12648_other_frames_reach_the_loop_in_order_and_eof_closes_it() {
        let (host_side, cartridge_side) = tokio::io::duplex(64 * 1024);
        let (output_tx, output_rx) = std::sync::mpsc::channel::<Frame>();
        let (frames_tx, mut frames_rx) = tokio::sync::mpsc::unbounded_channel();
        let reader = spawn_frame_reader(FrameReader::new(cartridge_side), responder_with_no_pools(), output_tx, frames_tx)
            .expect("the reader's thread starts");

        let first = MessageId::new_uuid();
        let second = MessageId::new_uuid();
        let host_side = host_writes(
            host_side,
            vec![
                Frame::end(first.clone(), None),
                Frame::heartbeat(MessageId::new_uuid()),
                Frame::end(second.clone(), None),
            ],
        );
        drop(host_side); // the host closes its end

        let seen: Vec<Frame> = std::iter::from_fn(|| frames_rx.blocking_recv())
            .map(|frame| frame.expect("a frame"))
            .collect();
        assert_eq!(
            seen.iter().map(|f| f.frame_type).collect::<Vec<_>>(),
            vec![FrameType::End, FrameType::Heartbeat, FrameType::End],
            "in the order the host sent them"
        );
        assert_eq!(seen[0].id, first);
        assert_eq!(seen[2].id, second);
        reader.join().expect("the reader's thread ends at the end of input");
        let written: Vec<Frame> = output_rx.try_iter().collect();
        assert_eq!(written.len(), 1, "one reply, to the one heartbeat, and nothing for the others");
        assert_eq!(written[0].frame_type, FrameType::Heartbeat);
    }

    /// Decode every length-prefixed frame from a captured wire buffer.
    fn decode_wire(buf: &[u8]) -> Vec<Frame> {
        let mut frames = Vec::new();
        let mut pos = 0;
        while pos + 4 <= buf.len() {
            let len = u32::from_be_bytes(buf[pos..pos + 4].try_into().unwrap()) as usize;
            pos += 4;
            frames.push(
                crate::bifaci::io::decode_frame(&buf[pos..pos + len])
                    .expect("wire buffer must hold valid frames"),
            );
            pos += len;
        }
        assert_eq!(pos, buf.len(), "trailing bytes on the wire");
        frames
    }

    fn pool_test_request(pattern: &str) -> QueuedRequest {
        let (_tx, raw_rx) = crossbeam_channel::unbounded();
        QueuedRequest {
            factory: Arc::new(|| Box::new(IdentityOp)),
            cap_urn: pattern.to_string(),
            pattern: pattern.to_string(),
            ticket: 0,
            routing_id: None,
            request_id: MessageId::new_uuid(),
            raw_rx,
        }
    }

    fn pool_declarations(
        pools: &[(&str, &[&str])],
        capacities: &[(&str, u64)],
    ) -> crate::bifaci::pools::PoolDeclarations {
        let mut declarations = crate::bifaci::pools::PoolDeclarations::default();
        for (name, members) in pools {
            declarations.pools.insert(
                name.to_string(),
                members.iter().map(|m| m.to_string()).collect(),
            );
        }
        for (name, capacity) in capacities {
            declarations.capacities.insert(name.to_string(), *capacity);
        }
        declarations
    }

    const POOL_CAP_A: &str = "cap:pool-a";
    const POOL_CAP_B: &str = "cap:pool-b";

    /// A request for `pattern` arrives: whether it was admitted at once.
    fn admitted_on_arrival(pools: &mut RuntimePools, pattern: &str) -> bool {
        matches!(pools.arrive(pool_test_request(pattern)), Arrived::Admitted(_))
    }

    /// A request for `pattern` arrives and must wait: its position in line.
    fn queued_on_arrival(pools: &mut RuntimePools, pattern: &str) -> usize {
        match pools.arrive(pool_test_request(pattern)) {
            Arrived::Queued { position } => position,
            Arrived::Admitted(_) => panic!("a request for '{pattern}' was admitted, not queued"),
        }
    }

    // TEST1527: RuntimePools materializes one singleton per registered
    // pattern, every declared shared pool, and `all` — and a declaration
    // referencing a cap no handler serves is a hard cartridge-author error,
    // never a silently ignored name.
    #[test]
    fn test1527_runtime_pools_materialization_and_declaration_resolution() {
        let patterns = vec![POOL_CAP_A.to_string(), POOL_CAP_B.to_string()];
        let pools = RuntimePools::init(
            &patterns,
            &pool_declarations(&[("gpu", &[POOL_CAP_A, POOL_CAP_B])], &[("gpu", 1)]),
        )
        .expect("valid declarations must materialize");
        let snapshot = pools.snapshot();
        assert_eq!(snapshot.len(), 4, "two singletons + gpu + all");
        assert_eq!(snapshot["gpu"].declared, 1);
        assert_eq!(snapshot["gpu"].caps.len(), 2);
        assert_eq!(
            snapshot[crate::bifaci::pools::POOL_ALL].caps,
            vec![POOL_CAP_A.to_string(), POOL_CAP_B.to_string()]
        );
        assert_eq!(
            pools.chain(POOL_CAP_A),
            &[
                POOL_CAP_A.to_string(),
                "gpu".to_string(),
                crate::bifaci::pools::POOL_ALL.to_string()
            ]
        );

        let error = RuntimePools::init(
            &patterns,
            &pool_declarations(&[("gpu", &["cap:ghost"])], &[]),
        )
        .expect_err("a declaration cap with no registered handler must refuse");
        assert!(
            error.contains("cap:ghost"),
            "the refusal must name the unresolved cap: {error}"
        );
    }

    // TEST1528: singleton queues are ISOLATED — saturating one cap queues
    // its requests without touching a sibling cap's admission, and a release
    // admits the queued request.
    #[test]
    fn test1528_singleton_queue_isolation() {
        let patterns = vec![POOL_CAP_A.to_string(), POOL_CAP_B.to_string()];
        let mut pools = RuntimePools::init(
            &patterns,
            &pool_declarations(&[], &[(POOL_CAP_A, 1)]),
        )
        .expect("valid declarations must materialize");

        assert!(admitted_on_arrival(&mut pools, POOL_CAP_A), "first dispatch admits");
        assert_eq!(
            queued_on_arrival(&mut pools, POOL_CAP_A),
            1,
            "singleton capacity 1 is full; queue position is 1-based for the LOG"
        );
        assert!(
            admitted_on_arrival(&mut pools, POOL_CAP_B),
            "a saturated sibling must not block this cap"
        );
        assert!(
            pools.admit_next().is_none(),
            "nothing is admissible while the singleton is full"
        );
        pools.release(POOL_CAP_A);
        let admitted = pools
            .admit_next()
            .expect("the release must admit the queued request");
        assert_eq!(admitted.pattern, POOL_CAP_A);
    }

    // TEST1529: admission across a shared pool's members on release is
    // arrival-ordered by the GLOBAL ticket — never cap-biased (e.g. by
    // alphabetical queue iteration).
    #[test]
    fn test1529_shared_pool_release_admits_in_global_arrival_order() {
        let patterns = vec![POOL_CAP_A.to_string(), POOL_CAP_B.to_string()];
        let mut pools = RuntimePools::init(
            &patterns,
            &pool_declarations(&[("gpu", &[POOL_CAP_A, POOL_CAP_B])], &[("gpu", 1)]),
        )
        .expect("valid declarations must materialize");

        assert!(admitted_on_arrival(&mut pools, POOL_CAP_A), "gpu slot taken");
        // B arrives before A — the order of arrival must be remembered even
        // though "cap:pool-a" sorts first.
        assert_eq!(queued_on_arrival(&mut pools, POOL_CAP_B), 1);
        assert_eq!(
            queued_on_arrival(&mut pools, POOL_CAP_A),
            1,
            "a position is among the requests waiting on the same cap"
        );
        pools.release(POOL_CAP_A);
        let first = pools
            .admit_next()
            .expect("released gpu slot must admit the oldest waiter");
        assert_eq!(first.pattern, POOL_CAP_B, "arrival order, not cap order");
        assert!(
            pools.admit_next().is_none(),
            "gpu capacity 1 admits exactly one"
        );
    }

    // TEST1530: the operator's desired batch applies atomically — one
    // unknown pool refuses the WHOLE batch (nothing half-applied), a valid
    // batch rewrites `configured` and admission follows immediately.
    #[test]
    fn test1530_apply_desired_is_atomic_and_immediate() {
        let patterns = vec![POOL_CAP_A.to_string()];
        let mut pools = RuntimePools::init(
            &patterns,
            &pool_declarations(&[], &[(POOL_CAP_A, 1)]),
        )
        .expect("valid declarations must materialize");

        let mut bad = crate::bifaci::pools::DesiredCapacities::new();
        bad.insert(POOL_CAP_A.to_string(), 3);
        bad.insert("ghost".to_string(), 1);
        let error = pools
            .apply_desired(&bad)
            .expect_err("an unknown pool must refuse the batch");
        assert!(error.contains("ghost"));
        assert_eq!(
            pools.snapshot()[POOL_CAP_A].configured,
            1,
            "a refused batch must apply NOTHING"
        );

        let mut good = crate::bifaci::pools::DesiredCapacities::new();
        good.insert(POOL_CAP_A.to_string(), 2);
        pools.apply_desired(&good).expect("valid batch applies");
        assert!(admitted_on_arrival(&mut pools, POOL_CAP_A));
        assert!(admitted_on_arrival(&mut pools, POOL_CAP_A), "raise admits immediately");
        assert!(!admitted_on_arrival(&mut pools, POOL_CAP_A), "raised bound still bounds");
    }

    // TEST1531: `available` is the cartridge's self-report — effective =
    // min(configured, available) — and the snapshot counts a waiter on its
    // own singleton AND on every chain pool actually blocking it.
    #[test]
    fn test1531_available_self_report_and_snapshot_queued_attribution() {
        let patterns = vec![POOL_CAP_A.to_string(), POOL_CAP_B.to_string()];
        let mut pools = RuntimePools::init(
            &patterns,
            &pool_declarations(&[("gpu", &[POOL_CAP_A, POOL_CAP_B])], &[("gpu", 2)]),
        )
        .expect("valid declarations must materialize");

        // Self-limit gpu to 1 (model loading): effective = min(2, 1) = 1.
        pools
            .set_available("gpu", 1)
            .expect("gpu is a declared pool");
        assert!(admitted_on_arrival(&mut pools, POOL_CAP_A));
        assert_eq!(
            queued_on_arrival(&mut pools, POOL_CAP_B),
            1,
            "the self-report must bound admission below `configured`"
        );

        let snapshot = pools.snapshot();
        assert_eq!(snapshot["gpu"].available, Some(1));
        assert_eq!(
            snapshot[POOL_CAP_B].queued, 1,
            "a waiter always counts on its own singleton"
        );
        assert_eq!(
            snapshot["gpu"].queued, 1,
            "the full shared pool is the blocker and must own the queued count"
        );
        assert_eq!(
            snapshot[crate::bifaci::pools::POOL_ALL].queued,
            0,
            "an unlimited chain pool blocks nobody"
        );

        pools
            .set_available("gpu", 0)
            .expect("gpu is a declared pool");
        assert_eq!(
            pools
                .admit_next()
                .expect("clearing the self-limit (0 = unlimited) restores min(configured, ∞) = 2")
                .pattern,
            POOL_CAP_B,
            "the request held back by the self-limit goes as soon as it is lifted"
        );
        let error = pools
            .set_available("cap:ghost", 1)
            .expect_err("self-report on an unknown pool must refuse");
        assert!(error.contains("cap:ghost"));
    }

    // TEST12384: the runtime's pools admit, queue and release exactly as the
    // model's scripts say — who holds a slot in which pool, who is in line, who
    // goes next, and how many waiters each pool is holding back — including
    // where a pool's limit rose and a request arrives while somebody in line
    // could go: it waits behind them rather than taking the slot.
    #[test]
    fn test12384_runtime_pools_follow_the_model() {
        use crate::bifaci::conformance_tests::{conclude, rows, uint};
        let canon = |name: &str| match CapUrn::from_string(name) {
            Ok(urn) if name.starts_with("cap:") => urn.to_string(),
            _ => name.to_string(),
        };
        let scripts = rows("pools");
        let mut wrong = Vec::new();
        for script in scripts {
            let caps: Vec<String> =
                script["caps"].as_array().unwrap().iter().map(|c| canon(c.as_str().unwrap())).collect();
            let mut declarations = crate::bifaci::pools::PoolDeclarations::default();
            for pool in script["shared"].as_array().unwrap() {
                declarations.pools.insert(
                    pool["name"].as_str().unwrap().to_string(),
                    pool["caps"].as_array().unwrap().iter().map(|c| canon(c.as_str().unwrap())).collect(),
                );
            }
            for capacity in script["capacities"].as_array().unwrap() {
                declarations
                    .capacities
                    .insert(canon(capacity["pool"].as_str().unwrap()), uint(&capacity["capacity"]));
            }
            let mut pools = RuntimePools::init(&caps, &declarations).expect("the script's pools");
            let names: Vec<String> =
                script["pools"].as_array().unwrap().iter().map(|n| canon(n.as_str().unwrap())).collect();
            let mut in_line: HashMap<u64, MessageId> = HashMap::new();

            let ops = script["ops"].as_array().unwrap();
            let steps = script["steps"].as_array().unwrap();
            for (index, (op, step)) in ops.iter().zip(steps).enumerate() {
                let agreed = match op["op"].as_str().unwrap() {
                    "arrive" => {
                        let request = pool_test_request(&canon(op["cap"].as_str().unwrap()));
                        let rid = request.request_id.clone();
                        match pools.arrive(request) {
                            Arrived::Admitted(admitted) => {
                                admitted.request_id == rid && step["admitted"].as_bool().unwrap()
                            }
                            Arrived::Queued { position } => {
                                let ticket = pools
                                    .waiting
                                    .iter()
                                    .find(|(_, queued)| queued.request_id == rid)
                                    .map(|(ticket, _)| *ticket)
                                    .expect("a queued request is held");
                                in_line.insert(ticket, rid);
                                !step["admitted"].as_bool().unwrap()
                                    && ticket == uint(&step["ticket"])
                                    && position as u64 == uint(&step["position"])
                            }
                        }
                    }
                    "release" => {
                        pools.release(&canon(op["cap"].as_str().unwrap()));
                        true
                    }
                    "admit_next" => {
                        let went = pools.admit_next();
                        match (&went, step["ticket"].as_u64()) {
                            (Some(queued), Some(ticket)) => {
                                queued.ticket == ticket && in_line.remove(&ticket) == Some(queued.request_id.clone())
                            }
                            (None, None) => true,
                            _ => false,
                        }
                    }
                    "leave_oldest" => {
                        let ticket = uint(&step["ticket"]);
                        let rid = in_line.remove(&ticket).expect("the script's waiter is in line here");
                        matches!(pools.remove_queued(&rid), Some(left) if left.ticket == ticket)
                            && pools.remove_queued(&rid).is_none()
                    }
                    "capacity" => {
                        let mut desired = crate::bifaci::pools::DesiredCapacities::new();
                        desired.insert(canon(op["pool"].as_str().unwrap()), uint(&op["capacity"]));
                        pools.apply_desired(&desired).is_ok()
                    }
                    other => panic!("unknown pools operation '{other}'"),
                };
                let snapshot = pools.snapshot();
                let active: Vec<u64> = names.iter().map(|n| snapshot[n].active).collect();
                let held_back: Vec<u64> = names.iter().map(|n| snapshot[n].queued).collect();
                let mut waiting: Vec<u64> = pools.waiting.keys().copied().collect();
                waiting.sort_unstable();
                let numbers = |field: &str| -> Vec<u64> {
                    step[field].as_array().unwrap().iter().map(uint).collect()
                };
                if !agreed
                    || active != numbers("active")
                    || held_back != numbers("held_back")
                    || waiting != numbers("waiting")
                {
                    wrong.push(format!(
                        "step {index} of {script}: agreed {agreed}, active {active:?}, held back \
                         {held_back:?}, waiting {waiting:?}"
                    ));
                    break;
                }
            }
        }
        conclude("pools", scripts.len(), wrong);
    }

    /// A frame as the model's recognizer of a flow's order sees it; `None` for
    /// a frame that is not of the flow.
    fn emitted(frame: &Frame) -> Option<crate::formal::bifaci::request::Emitted> {
        use crate::formal::bifaci::request::Emitted;
        if !frame.is_flow_frame() {
            return None;
        }
        let stream = || frame.stream_id.clone().expect("a stream frame names its stream");
        Some(match frame.frame_type {
            FrameType::StreamStart => Emitted::StreamStart { stream: stream() },
            FrameType::Chunk => Emitted::Chunk {
                stream: stream(),
                index: lungo::Nat::from(frame.chunk_index.expect("a chunk carries its index")),
            },
            FrameType::StreamEnd => Emitted::StreamEnd {
                stream: stream(),
                count: frame.chunk_count.map(lungo::Nat::from),
            },
            FrameType::End => Emitted::Fin,
            FrameType::Err => Emitted::Err,
            _ => Emitted::Other,
        })
    }

    // TEST12385: what an output stream and the writer put on the wire for one
    // request is a flow in order, by the model's own recognizer: the stream is
    // started once, its chunks are numbered 0, 1, 2, …, its end says how many
    // there were, and nothing of the flow follows END — although a late
    // progress frame and a late chunk were handed to the writer after it.
    #[tokio::test]
    async fn test12385_what_reaches_the_wire_is_a_flow_in_order() {
        use crate::formal::bifaci::request::{check, Violation};
        let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel::<Frame>();
        let sender: Arc<dyn FrameSender> = Arc::new(ChannelFrameSender {
            tx: out_tx,
            drops: Arc::new(crate::bifaci::stats::DropCounters::new()),
        });
        let rid = MessageId::new_uuid();
        let output = OutputStream::new(
            Arc::clone(&sender),
            "s1".to_string(),
            "media:enc=utf8".to_string(),
            rid.clone(),
            None,
            4,
        );
        output.start(false, None).unwrap();
        output.write(&[7u8; 10]).await.unwrap();
        output.progress(0.5, "halfway").unwrap();
        output.close().await.unwrap();

        let mut handed_over = Vec::new();
        while let Ok(frame) = out_rx.try_recv() {
            handed_over.push(frame);
        }
        handed_over.push(Frame::end_ok_with(rid.clone(), None, Some(1.0), None));
        // What a detached sender does: frames that lost the race with END.
        handed_over.push(Frame::progress(rid.clone(), 1.0, "late keepalive"));
        let late = vec![9u8];
        let checksum = Frame::compute_checksum(&late);
        handed_over.push(Frame::chunk(rid.clone(), "s1".to_string(), 0, late, 3, checksum));

        let limits = Limits::default();
        let mut wire: Vec<u8> = Vec::new();
        let mut seq = SeqAssigner::new();
        let mut terminated = crate::bifaci::stats::TerminatedFlows::new(16);
        let stragglers = crate::bifaci::stats::StragglerCounters::new();
        for frame in handed_over.iter().cloned() {
            write_gated(frame, &mut wire, &limits, &mut seq, &mut terminated, &stragglers);
        }
        let on_wire = decode_wire(&wire);
        let flow: Vec<_> = on_wire.iter().filter_map(emitted).collect();
        assert_eq!(check(flow.iter().cloned().collect()), None, "the wire carries {flow:?}");

        let chunks = on_wire.iter().filter(|f| f.frame_type == FrameType::Chunk).count();
        assert_eq!(chunks, 3, "ten bytes at four a chunk");
        assert_eq!(
            on_wire.iter().find(|f| f.frame_type == FrameType::StreamEnd).unwrap().chunk_count,
            Some(3),
            "the stream's end says how many chunks it carried"
        );
        assert_eq!(on_wire.last().unwrap().frame_type, FrameType::End);

        // The recognizer is what found nothing wrong, not a rubber stamp: what
        // was handed to the writer, ungated, is refused for its late frames.
        let handed: Vec<_> = handed_over.iter().filter_map(emitted).collect();
        assert_eq!(check(handed.into_iter().collect()), Some(Violation::AfterEnd));
    }

    // TEST12386: a handler changing what one of its pools can serve leaves a
    // wake for the runtime's main loop. The loop is what admits whoever can now
    // go; without the wake a request in line waited for the host's next frame.
    #[tokio::test]
    async fn test12386_a_self_report_wakes_the_runtime() {
        let runtime = CartridgeRuntime::new(TEST_MANIFEST.as_bytes());
        *runtime.pools.lock().unwrap() = Some(
            RuntimePools::init(
                &[POOL_CAP_A.to_string()],
                &pool_declarations(&[("gpu", &[POOL_CAP_A])], &[("gpu", 2)]),
            )
            .expect("valid declarations must materialize"),
        );
        let soon = std::time::Duration::from_millis(50);
        assert!(
            tokio::time::timeout(soon, runtime.pools_changed.notified()).await.is_err(),
            "nothing has changed yet"
        );

        runtime.pool_handle("gpu").set(1).expect("gpu is a declared pool");
        assert!(
            tokio::time::timeout(soon, runtime.pools_changed.notified()).await.is_ok(),
            "the main loop must be woken by a self-report"
        );
        assert_eq!(
            runtime.pools.lock().unwrap().as_ref().unwrap().snapshot()["gpu"].available,
            Some(1)
        );

        // A refused self-report changed nothing, and wakes nobody.
        runtime.pool_handle("cap:ghost").set(1).expect_err("an unknown pool must refuse");
        assert!(tokio::time::timeout(soon, runtime.pools_changed.notified()).await.is_err());
    }

    // TEST7020: A flow frame reaching the writer after the flow's END has been written is suppressed as a benign counted straggler (never a drop) — END is the last flow frame on the wire.
    #[test]
    fn test7020_writer_gate_suppresses_post_terminal_stragglers() {
        let rid = MessageId::new_uuid();
        let limits = Limits::default();
        let mut wire: Vec<u8> = Vec::new();
        let mut seq = SeqAssigner::new();
        let mut terminated = crate::bifaci::stats::TerminatedFlows::new(16);
        let stragglers = crate::bifaci::stats::StragglerCounters::new();

        // In-order: chunk, END — both written.
        let payload = vec![1u8, 2, 3];
        let checksum = Frame::compute_checksum(&payload);
        let chunk = Frame::chunk(rid.clone(), "s1".to_string(), 0, payload, 0, checksum);
        assert!(matches!(
            write_gated(chunk, &mut wire, &limits, &mut seq, &mut terminated, &stragglers),
            GatedWrite::Written
        ));
        let end = Frame::end_ok_with(rid.clone(), None, Some(1.0), None);
        assert!(matches!(
            write_gated(end, &mut wire, &limits, &mut seq, &mut terminated, &stragglers),
            GatedWrite::Written
        ));

        // The detached-sender race: a straggler progress LOG enqueued after
        // the handler returned reaches the writer after END. Dropped+counted.
        let straggler = Frame::progress(rid.clone(), 1.0, "late keepalive");
        assert!(matches!(
            write_gated(
                straggler,
                &mut wire,
                &limits,
                &mut seq,
                &mut terminated,
                &stragglers
            ),
            GatedWrite::SuppressedStraggler
        ));
        assert_eq!(
            stragglers.get(FrameType::Log),
            1,
            "the suppressed straggler is counted as benign, named by frame type"
        );

        let frames = decode_wire(&wire);
        assert_eq!(frames.len(), 2, "straggler must not reach the wire");
        assert_eq!(frames[0].frame_type, FrameType::Chunk);
        assert_eq!(frames[1].frame_type, FrameType::End);
        assert_eq!(
            frames.last().unwrap().frame_type,
            FrameType::End,
            "END is the last flow frame on the wire (L4)"
        );
        // Seq is contiguous and terminal-final
        assert_eq!(frames[0].seq, 0);
        assert_eq!(frames[1].seq, 1);
    }

    // TEST7021: The writer gate is precise — flow frames before END are written, non-flow frames (heartbeat, credit) still pass after a flow's terminal, and only that flow is gated.
    #[test]
    fn test7021_writer_gate_precision() {
        let rid_a = MessageId::Uint(1);
        let rid_b = MessageId::Uint(2);
        let limits = Limits::default();
        let mut wire: Vec<u8> = Vec::new();
        let mut seq = SeqAssigner::new();
        let mut terminated = crate::bifaci::stats::TerminatedFlows::new(16);
        let stragglers = crate::bifaci::stats::StragglerCounters::new();

        // Progress before END is written (the gate never over-suppresses).
        let progress = Frame::progress(rid_a.clone(), 0.5, "halfway");
        assert!(matches!(
            write_gated(
                progress,
                &mut wire,
                &limits,
                &mut seq,
                &mut terminated,
                &stragglers
            ),
            GatedWrite::Written
        ));
        let end_a = Frame::end_ok(rid_a.clone(), None);
        assert!(matches!(
            write_gated(end_a, &mut wire, &limits, &mut seq, &mut terminated, &stragglers),
            GatedWrite::Written
        ));

        // Non-flow frames for the terminated flow still pass (heartbeats and
        // credit must never be blocked by data-flow termination).
        let hb = Frame::heartbeat(rid_a.clone());
        assert!(matches!(
            write_gated(hb, &mut wire, &limits, &mut seq, &mut terminated, &stragglers),
            GatedWrite::Written
        ));
        let credit = Frame::credit(
            rid_a.clone(),
            None,
            4,
            crate::bifaci::frame::CreditDirection::Response,
        );
        assert!(matches!(
            write_gated(
                credit,
                &mut wire,
                &limits,
                &mut seq,
                &mut terminated,
                &stragglers
            ),
            GatedWrite::Written
        ));

        // A different flow is untouched by A's terminal.
        let progress_b = Frame::progress(rid_b.clone(), 0.1, "other request");
        assert!(matches!(
            write_gated(
                progress_b,
                &mut wire,
                &limits,
                &mut seq,
                &mut terminated,
                &stragglers
            ),
            GatedWrite::Written
        ));

        // But a flow frame for A is gated.
        let late_a = Frame::log(
            rid_a,
            "info",
            crate::AttributionClass::Internal,
            "late",
            None,
        );
        assert!(matches!(
            write_gated(
                late_a,
                &mut wire,
                &limits,
                &mut seq,
                &mut terminated,
                &stragglers
            ),
            GatedWrite::SuppressedStraggler
        ));

        let frames = decode_wire(&wire);
        let types: Vec<FrameType> = frames.iter().map(|f| f.frame_type).collect();
        assert_eq!(
            types,
            vec![
                FrameType::Log,
                FrameType::End,
                FrameType::Heartbeat,
                FrameType::Credit,
                FrameType::Log
            ]
        );
        assert_eq!(
            stragglers.get(FrameType::Log),
            1,
            "only A's late flow frame was suppressed, as a benign straggler"
        );
    }

    // TEST7027: A frame sent through a ChannelFrameSender whose receiver is gone is a counted channel_closed drop, never a silent loss.
    #[tokio::test]
    async fn test7027_channel_closed_sends_are_counted() {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Frame>();
        let drops = Arc::new(crate::bifaci::stats::DropCounters::new());
        let sender = ChannelFrameSender {
            tx,
            drops: Arc::clone(&drops),
        };

        // Receiver alive: send succeeds, nothing counted.
        let frame = Frame::progress(MessageId::new_uuid(), 0.4, "working");
        sender.send(&frame).expect("open channel accepts frames");
        assert_eq!(
            drops.get(crate::bifaci::frame::DropReason::ChannelClosed),
            0
        );

        // Receiver dropped: send fails AND the drop is counted.
        drop(rx);
        let err = sender.send(&frame).expect_err("closed channel rejects");
        assert!(err.to_string().contains("Output channel closed"));
        assert_eq!(
            drops.get(crate::bifaci::frame::DropReason::ChannelClosed),
            1
        );
        let _ = sender.send(&frame);
        assert_eq!(
            drops.get(crate::bifaci::frame::DropReason::ChannelClosed),
            2,
            "every dropped frame increments exactly once (L8)"
        );
    }

    // TEST7050: A credited sender emits exactly its window of chunks then stalls until a CREDIT grant arrives — observed on the frame channel.
    #[tokio::test]
    async fn test7050_sender_stalls_at_window_and_resumes_on_grant() {
        let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel::<Frame>();
        let sender: Arc<dyn FrameSender> = Arc::new(ChannelFrameSender {
            tx: out_tx,
            drops: Arc::new(crate::bifaci::stats::DropCounters::new()),
        });
        let router = crate::bifaci::credit::CreditRouter::new();
        let rid = MessageId::new_uuid();
        // Window of 4 chunks; payload needs 6 chunks at max_chunk=4 bytes.
        let output = OutputStream::new(
            Arc::clone(&sender),
            "s1".to_string(),
            "media:enc=utf8".to_string(),
            rid.clone(),
            None,
            4, // max_chunk: 4 bytes per chunk
        )
        .with_credit(4, router.clone());
        output.start(false, None).unwrap();

        let data: Vec<u8> = (0u8..24).collect(); // 6 chunks of 4 bytes
        let writer = tokio::spawn(async move {
            output.write(&data).await.unwrap();
            // write() coalesces (24 bytes is far under the batch threshold);
            // close() flushes the batch, so the window stall now happens
            // inside close's flush — same wire behavior, same law.
            output.close().await.unwrap();
        });

        // Exactly STREAM_START + 4 chunks appear, then the sender stalls.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let mut got = Vec::new();
        while let Ok(f) = out_rx.try_recv() {
            got.push(f);
        }
        assert_eq!(got[0].frame_type, FrameType::StreamStart);
        let chunks_before = got
            .iter()
            .filter(|f| f.frame_type == FrameType::Chunk)
            .count();
        assert_eq!(chunks_before, 4, "sender must stall at exactly the window");
        assert!(!writer.is_finished(), "writer must be blocked on credit");

        // Grant 2 → the remaining 2 chunks + STREAM_END flow; data is intact
        // and chunk indexes are contiguous (nothing lost or reordered).
        router.grant(&Frame::credit(
            rid,
            Some("s1".to_string()),
            2,
            crate::bifaci::frame::CreditDirection::Response,
        ));
        tokio::time::timeout(std::time::Duration::from_secs(2), writer)
            .await
            .expect("grant must unblock the writer")
            .unwrap();
        let mut rest = Vec::new();
        while let Ok(f) = out_rx.try_recv() {
            rest.push(f);
        }
        let chunks_after = rest
            .iter()
            .filter(|f| f.frame_type == FrameType::Chunk)
            .count();
        assert_eq!(chunks_after, 2, "grant releases exactly the granted chunks");
        assert_eq!(rest.last().unwrap().frame_type, FrameType::StreamEnd);
        let indexes: Vec<u64> = got
            .iter()
            .chain(rest.iter())
            .filter(|f| f.frame_type == FrameType::Chunk)
            .map(|f| f.chunk_index.unwrap())
            .collect();
        assert_eq!(indexes, vec![0, 1, 2, 3, 4, 5], "in order, none lost");
    }

    // TEST7062: LOG/progress frames flow while the data window is exhausted — control frames are never credited.
    #[tokio::test]
    async fn test7062_log_flows_while_window_exhausted() {
        let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel::<Frame>();
        let sender: Arc<dyn FrameSender> = Arc::new(ChannelFrameSender {
            tx: out_tx,
            drops: Arc::new(crate::bifaci::stats::DropCounters::new()),
        });
        let router = crate::bifaci::credit::CreditRouter::new();
        let output = Arc::new(
            OutputStream::new(
                Arc::clone(&sender),
                "s1".to_string(),
                "media:enc=utf8".to_string(),
                MessageId::new_uuid(),
                None,
                4,
            )
            .with_credit(1, router.clone()),
        );
        output.start(false, None).unwrap();

        // Exhaust the window (1 chunk), then block trying to send another.
        // write() coalesces (8 bytes is far under the batch threshold), so
        // the explicit flush is what ships the batch: 2 chunks at max_chunk
        // 4, blocking after the first consumes the whole window.
        let out2 = Arc::clone(&output);
        let writer = tokio::spawn(async move {
            let _ = out2.write(&[0u8; 8]).await;
            let _ = out2.flush().await; // blocks after chunk 1 (window = 1)
        });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!writer.is_finished(), "data sender must be stalled");

        // Progress still flows — uncredited (L14).
        output.progress(0.5, "still alive").unwrap();
        let mut saw_progress = false;
        while let Ok(f) = out_rx.try_recv() {
            if f.frame_type == FrameType::Log && f.log_progress() == Some(0.5) {
                saw_progress = true;
            }
        }
        assert!(
            saw_progress,
            "progress must bypass the exhausted data window"
        );
        writer.abort();
    }

    // TEST7086: The runtime's counters keep the two categories apart — benign
    // writer-gate stragglers land in the straggler counters (named by frame
    // type), a closed-channel send is a genuine drop — each counted exactly
    // once, and neither pollutes the other (L8/L4).
    #[tokio::test]
    async fn test7086_drop_snapshot_matches_induced_drops() {
        let drops = Arc::new(crate::bifaci::stats::DropCounters::new());
        let stragglers = crate::bifaci::stats::StragglerCounters::new();
        let rid = MessageId::new_uuid();

        // Source 1: benign post-terminal stragglers at the writer gate (two).
        let limits = Limits::default();
        let mut wire: Vec<u8> = Vec::new();
        let mut seq = SeqAssigner::new();
        let mut terminated = crate::bifaci::stats::TerminatedFlows::new(4);
        write_gated(
            Frame::end_ok(rid.clone(), None),
            &mut wire,
            &limits,
            &mut seq,
            &mut terminated,
            &stragglers,
        );
        for _ in 0..2 {
            write_gated(
                Frame::progress(rid.clone(), 1.0, "straggler"),
                &mut wire,
                &limits,
                &mut seq,
                &mut terminated,
                &stragglers,
            );
        }

        // Source 2: closed-channel send (one genuine drop).
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Frame>();
        drop(rx);
        let sender = ChannelFrameSender {
            tx,
            drops: Arc::clone(&drops),
        };
        let _ = sender.send(&Frame::log(
            rid,
            "info",
            crate::AttributionClass::Internal,
            "dead channel",
            None,
        ));

        let straggler_snap = stragglers.snapshot();
        assert_eq!(
            straggler_snap.total, 2,
            "each benign straggler counted exactly once (L4)"
        );
        assert_eq!(straggler_snap.by_frame_type.get("log"), Some(&2));

        let snap = drops.snapshot();
        assert_eq!(snap.total, 1, "each genuine drop counted exactly once (L8)");
        assert_eq!(snap.by_reason.get("channel_closed"), Some(&1));
        assert_eq!(
            snap.by_reason_frame_type
                .get("channel_closed")
                .and_then(|m| m.get("log")),
            Some(&1),
            "the drop is named by frame type"
        );
        assert!(
            !snap.by_reason.contains_key("post_terminal"),
            "benign stragglers never appear among drops"
        );
    }

    // TEST7070: An unbounded input stream is consumed live — the handler observes early items while the producer is still emitting, and the stream reports itself unbounded.
    #[tokio::test]
    async fn test7070_unbounded_input_consumed_live() {
        let rid = MessageId::new_uuid();
        let (raw_tx, raw_rx) = crossbeam_channel::unbounded();

        let mk_chunk = |i: u64| {
            let mut payload = Vec::new();
            ciborium::into_writer(&ciborium::Value::Bytes(vec![i as u8]), &mut payload).unwrap();
            let checksum = Frame::compute_checksum(&payload);
            Frame::chunk(rid.clone(), "live".to_string(), i, payload, i, checksum)
        };

        // Announce an UNBOUNDED stream and send only the first item.
        raw_tx
            .send(Frame::stream_start_unbounded(
                rid.clone(),
                "live".to_string(),
                "media:enc=utf8".to_string(),
                Some(true),
            ))
            .unwrap();
        raw_tx.send(mk_chunk(0)).unwrap();

        let mut package = demux_multi_stream(raw_rx.clone(), None, None, None);
        let mut stream = package.recv().await.unwrap().unwrap();
        assert!(stream.is_unbounded(), "STREAM_START flag must surface");

        // The handler receives item 0 while the producer has not produced
        // item 1 — no buffering-to-completion (L16).
        let (v0, _) = stream.recv().await.unwrap().unwrap();
        assert_eq!(v0, ciborium::Value::Bytes(vec![0]));

        // Producer continues; consumer keeps up item by item.
        raw_tx.send(mk_chunk(1)).unwrap();
        let (v1, _) = stream.recv().await.unwrap().unwrap();
        assert_eq!(v1, ciborium::Value::Bytes(vec![1]));

        // The unbounded stream still ENDS cleanly — no chunk_count promise.
        raw_tx
            .send(Frame::stream_end_unbounded(rid.clone(), "live".to_string()))
            .unwrap();
        raw_tx.send(Frame::end(rid.clone(), None)).unwrap();
        drop(raw_tx);
        assert!(
            stream.recv().await.is_none(),
            "stream closes after STREAM_END"
        );
    }

    // TEST1300: A sequence item CBOR-encoded once and split across multiple CHUNK frames (the emit_list_item framing) reassembles into exactly one delivered item carrying the first fragment's per-item metadata.
    #[tokio::test]
    async fn test1300_sequence_item_fragments_reassemble_into_one_item() {
        let rid = MessageId::new_uuid();
        let (raw_tx, raw_rx) = crossbeam_channel::unbounded();

        // One large item, encoded once, then fragmented — exactly what
        // emit_list_item does for an item bigger than max_chunk. Per-frame
        // decoding of any fragment fails with a CBOR UnexpectedEof, which is
        // how cap→cap forwarding of rendered page images broke.
        let item_bytes: Vec<u8> = (0..600_000u32).map(|i| (i % 251) as u8).collect();
        let mut encoded = Vec::new();
        ciborium::into_writer(&ciborium::Value::Bytes(item_bytes.clone()), &mut encoded).unwrap();
        assert!(
            encoded.len() > DEFAULT_MAX_CHUNK,
            "item must span multiple fragments"
        );

        raw_tx
            .send(Frame::stream_start(
                rid.clone(),
                "s1".to_string(),
                "media:ext=png;image".to_string(),
                Some(true),
            ))
            .unwrap();

        let mut item_meta = StreamMeta::new();
        item_meta.insert("title".to_string(), ciborium::Value::Text("page 1".into()));
        let fragment_size = DEFAULT_MAX_CHUNK;
        let mut n_frames = 0u64;
        for (i, fragment) in encoded.chunks(fragment_size).enumerate() {
            let payload = fragment.to_vec();
            let checksum = Frame::compute_checksum(&payload);
            let mut frame = Frame::chunk(
                rid.clone(),
                "s1".to_string(),
                i as u64,
                payload,
                i as u64,
                checksum,
            );
            // emit_list_item puts per-item meta on the FIRST fragment only.
            if i == 0 {
                frame.meta = Some(item_meta.clone());
            }
            raw_tx.send(frame).unwrap();
            n_frames += 1;
        }
        // A second, single-fragment item follows — reassembly must realign
        // on the item boundary, not swallow it into the first.
        let mut second = Vec::new();
        ciborium::into_writer(&ciborium::Value::Bytes(vec![7, 7, 7]), &mut second).unwrap();
        let checksum = Frame::compute_checksum(&second);
        raw_tx
            .send(Frame::chunk(
                rid.clone(),
                "s1".to_string(),
                n_frames,
                second,
                n_frames,
                checksum,
            ))
            .unwrap();
        n_frames += 1;
        raw_tx
            .send(Frame::stream_end(rid.clone(), "s1".to_string(), n_frames))
            .unwrap();
        raw_tx.send(Frame::end(rid.clone(), None)).unwrap();
        drop(raw_tx);

        let mut package = demux_multi_stream(raw_rx, None, None, None);
        let mut stream = package.recv().await.unwrap().unwrap();

        let (v0, m0) = stream.recv().await.unwrap().unwrap();
        assert_eq!(
            v0,
            ciborium::Value::Bytes(item_bytes),
            "fragments must reassemble into the original item"
        );
        assert_eq!(m0, Some(item_meta), "first fragment's meta rides the item");

        let (v1, m1) = stream.recv().await.unwrap().unwrap();
        assert_eq!(v1, ciborium::Value::Bytes(vec![7, 7, 7]));
        assert_eq!(m1, None);

        assert!(stream.recv().await.is_none(), "exactly two items");
    }

    // TEST1301: A sequence stream that ENDs mid-item (trailing fragment bytes that never complete a CBOR item) surfaces a hard decode error instead of silently dropping the partial item.
    #[tokio::test]
    async fn test1301_sequence_stream_truncated_mid_item_fails_hard() {
        let rid = MessageId::new_uuid();
        let (raw_tx, raw_rx) = crossbeam_channel::unbounded();

        let mut encoded = Vec::new();
        ciborium::into_writer(&ciborium::Value::Bytes(vec![42u8; 4096]), &mut encoded).unwrap();
        // Send only a strict prefix of the item, then STREAM_END.
        let payload = encoded[..encoded.len() / 2].to_vec();
        let checksum = Frame::compute_checksum(&payload);

        raw_tx
            .send(Frame::stream_start(
                rid.clone(),
                "s1".to_string(),
                "media:ext=png;image".to_string(),
                Some(true),
            ))
            .unwrap();
        raw_tx
            .send(Frame::chunk(
                rid.clone(),
                "s1".to_string(),
                0,
                payload,
                0,
                checksum,
            ))
            .unwrap();
        raw_tx
            .send(Frame::stream_end(rid.clone(), "s1".to_string(), 1))
            .unwrap();
        raw_tx.send(Frame::end(rid.clone(), None)).unwrap();
        drop(raw_tx);

        let mut package = demux_multi_stream(raw_rx, None, None, None);
        let mut stream = package.recv().await.unwrap().unwrap();
        let err = stream
            .recv()
            .await
            .expect("truncation must surface, not close silently")
            .expect_err("a partial item is an error");
        assert!(
            err.to_string().contains("mid-item"),
            "expected truncation error, got: {}",
            err
        );
    }

    // TEST1302: Continuation fragments of a multi-frame sequence item are credited back by the demux on arrival — the handler grants one frame per consumed item, so without fragment grants an item spanning more frames than the credit window could never finish arriving.
    #[tokio::test]
    async fn test1302_sequence_fragment_frames_are_credited_on_arrival() {
        let (grant_tx, mut grant_rx) = tokio::sync::mpsc::unbounded_channel::<Frame>();
        let sender: Arc<dyn FrameSender> = Arc::new(ChannelFrameSender {
            tx: grant_tx,
            drops: Arc::new(crate::bifaci::stats::DropCounters::new()),
        });
        let rid = MessageId::new_uuid();
        let (raw_tx, raw_rx) = crossbeam_channel::unbounded();

        // One item spanning 4 fragments against a credit window of 2: only
        // demux-side fragment grants keep the producer's window open.
        let item_bytes = vec![9u8; 4 * 1024];
        let mut encoded = Vec::new();
        ciborium::into_writer(&ciborium::Value::Bytes(item_bytes.clone()), &mut encoded).unwrap();
        let fragment_size = encoded.len().div_ceil(4);

        raw_tx
            .send(Frame::stream_start(
                rid.clone(),
                "s1".to_string(),
                "media:ext=png;image".to_string(),
                Some(true),
            ))
            .unwrap();
        let mut n_fragments = 0u64;
        for (i, fragment) in encoded.chunks(fragment_size).enumerate() {
            let payload = fragment.to_vec();
            let checksum = Frame::compute_checksum(&payload);
            raw_tx
                .send(Frame::chunk(
                    rid.clone(),
                    "s1".to_string(),
                    i as u64,
                    payload,
                    i as u64,
                    checksum,
                ))
                .unwrap();
            n_fragments += 1;
        }
        assert_eq!(n_fragments, 4);
        raw_tx
            .send(Frame::stream_end(
                rid.clone(),
                "s1".to_string(),
                n_fragments,
            ))
            .unwrap();
        raw_tx.send(Frame::end(rid.clone(), None)).unwrap();
        drop(raw_tx);

        let mut package = demux_multi_stream(
            raw_rx,
            None,
            None,
            Some(InputCreditContext {
                sender,
                rid: rid.clone(),
                xid: None,
                initial_credit: 2,
            }),
        );
        let mut stream = package.recv().await.unwrap().unwrap();
        let (v0, _) = stream.recv().await.unwrap().unwrap();
        assert_eq!(v0, ciborium::Value::Bytes(item_bytes));
        assert!(stream.recv().await.is_none());
        drop(stream);

        // Continuation fragments (all but the item's first frame) must have
        // been credited by the demux as they arrived: 3 immediate one-frame
        // grants. The item's own frame is granted by handler consumption.
        let mut demux_granted = 0u64;
        while let Ok(frame) = grant_rx.try_recv() {
            if frame.frame_type == FrameType::Credit {
                demux_granted += frame.credit_count().unwrap_or(0);
            }
        }
        assert!(
            demux_granted >= n_fragments - 1,
            "expected at least {} fragment credits, saw {}",
            n_fragments - 1,
            demux_granted
        );
    }

    // TEST7073: Buffering collectors refuse unbounded streams with a hard error instead of buffering without bound.
    #[tokio::test]
    async fn test7073_collect_refuses_unbounded_streams() {
        let make_unbounded = || {
            let (tx, rx) = unbounded_channel();
            tx.send(Ok((ciborium::Value::Bytes(vec![1]), None)))
                .unwrap();
            // Producer stays open — an unbounded collect would hang forever;
            // the guard must reject BEFORE consuming.
            let stream = InputStream {
                media_urn: "media:enc=utf8".to_string(),
                stream_meta: None,
                rx: InputRx::Unbounded(rx),
                unbounded: true,
                grants: None,
            };
            (stream, tx)
        };

        let (stream, _tx1) = make_unbounded();
        let err = stream.collect_bytes().await.expect_err("must refuse");
        assert!(err.to_string().contains("unbounded"), "{}", err);

        let (stream, _tx2) = make_unbounded();
        let err = stream.collect_items().await.expect_err("must refuse");
        assert!(err.to_string().contains("unbounded"), "{}", err);

        let (stream, _tx3) = make_unbounded();
        let err = stream.collect_value().await.expect_err("must refuse");
        assert!(err.to_string().contains("unbounded"), "{}", err);
    }

    // ── Live-feed transport resolution (13.2 §Reference Media, live family) ──

    /// The live family the test cartridge registers: the synthetic clock's
    /// frames, opened by the cartridge as its own family. A device family is
    /// never a cartridge's: the host opens it (13.2 §Live feeds).
    const TEST_FRAMES: &str = "media:live;test-frames";

    fn test_frames_family() -> Arc<crate::bifaci::live_feed::LiveFamilies> {
        let mut families = crate::bifaci::live_feed::LiveFamilies::default();
        families
            .register(TEST_FRAMES, crate::capture::MEDIA_FEED_FRAMES, Arc::new(crate::capture::synthetic::open))
            .expect("the test frames family registers");
        Arc::new(families)
    }

    /// A manifest whose test cap consumes a live feed: the arg is declared
    /// with the test family's reference URN, is_sequence (a feed is a
    /// sequence of items), and a stdin source carrying the CONTENT urn — the
    /// exact file-path reference shape, unbounded.
    const LIVE_FEED_MANIFEST: &str = r#"{"name":"FeedCartridge","version":"1.0.0","channel":"release","registry_url":null,"description":"Live feed test cartridge","cap_groups":[{"name":"default","caps":[{"urn":"cap:effect=none","title":"Identity","aliases":["identity"],"args":[{"media_urn":"media:","name":"input","required":true,"sources":[{"stdin":"media:"}]}],"outputs":[{"media_urn":"media:","name":"output","output_description":"The output"}]},{"urn":"cap:drain;in=\"media:feed-frames\";out=\"media:enc=utf8;fmt=json;record\"","title":"Drain","aliases":["drain"],"args":[{"media_urn":"media:live;test-frames","name":"input","required":true,"is_sequence":true,"streaming":true,"sources":[{"stdin":"media:feed-frames"}]}],"outputs":[{"media_urn":"media:enc=utf8;fmt=json;record","name":"output","output_description":"The output"}]}]}]}"#;

    fn live_feed_ctx(
        selector_arg_is_sequence: bool,
    ) -> (
        LiveFeedContext,
        Arc<std::sync::atomic::AtomicU64>,
        Arc<Mutex<Vec<crate::bifaci::live_feed::LiveFeedHandle>>>,
    ) {
        live_feed_ctx_of(if selector_arg_is_sequence {
            LIVE_FEED_MANIFEST.to_string()
        } else {
            LIVE_FEED_MANIFEST.replace("\"is_sequence\":true", "\"is_sequence\":false")
        })
    }

    /// [`live_feed_ctx`] for the drain cap of `manifest_json`.
    fn live_feed_ctx_of(
        manifest_json: String,
    ) -> (
        LiveFeedContext,
        Arc<std::sync::atomic::AtomicU64>,
        Arc<Mutex<Vec<crate::bifaci::live_feed::LiveFeedHandle>>>,
    ) {
        let manifest: CapManifest =
            serde_json::from_str(&manifest_json).expect("live-feed manifest must parse");
        let overruns = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let handles: Arc<Mutex<Vec<crate::bifaci::live_feed::LiveFeedHandle>>> =
            Arc::new(Mutex::new(Vec::new()));
        let ctx = LiveFeedContext::new(
            "cap:drain;in=\"media:feed-frames\";out=\"media:enc=utf8;fmt=json;record\"",
            manifest,
            test_frames_family(),
            Arc::clone(&overruns),
            Arc::clone(&handles),
        )
        .expect("live-feed context must build");
        (ctx, overruns, handles)
    }

    /// Feed a live-feed reference of the test family through the demux:
    /// STREAM_START with the reference URN, one CHUNK carrying the selector
    /// JSON, STREAM_END, END.
    fn send_live_reference(raw_tx: &crossbeam_channel::Sender<Frame>, rid: &MessageId, selector: &str) {
        let mut payload = Vec::new();
        ciborium::into_writer(
            &ciborium::Value::Text(selector.to_string()),
            &mut payload,
        )
        .unwrap();
        let checksum = Frame::compute_checksum(&payload);
        raw_tx
            .send(Frame::stream_start(
                rid.clone(),
                "ref".to_string(),
                TEST_FRAMES.to_string(),
                None,
            ))
            .unwrap();
        raw_tx
            .send(Frame::chunk(rid.clone(), "ref".to_string(), 0, payload, 0, checksum))
            .unwrap();
        raw_tx
            .send(Frame::stream_end(rid.clone(), "ref".to_string(), 1))
            .unwrap();
        raw_tx.send(Frame::end(rid.clone(), None)).unwrap();
    }

    // TEST8128: a live-feed reference resolves through the demux exactly like
    // a file path — the handler receives an UNBOUNDED SEQUENCE InputStream
    // labeled with the arg's stdin CONTENT urn, delivering the captured items
    // with seq/pts_us/capture_ts_us metadata, and the op is none the wiser.
    #[tokio::test]
    async fn test8128_live_feed_reference_resolves_to_unbounded_content_stream() {
        let (ctx, _overruns, handles) = live_feed_ctx(true);
        let (raw_tx, raw_rx) = crossbeam_channel::unbounded();
        let rid = MessageId::new_uuid();
        send_live_reference(&raw_tx, &rid, r#"{"params":{"items":5,"interval_ms":1,"item_bytes":4}}"#);
        drop(raw_tx);

        let mut package = demux_multi_stream(raw_rx, None, Some(ctx), None);
        let mut stream = package
            .recv()
            .await
            .expect("the resolved feed stream must be delivered")
            .expect("resolution must succeed");
        assert_eq!(stream.media_urn(), "media:feed-frames", "labeled with the CONTENT urn");
        assert!(stream.is_unbounded(), "a live feed makes no length promise (L16)");
        assert_eq!(
            stream
                .stream_meta()
                .and_then(|m| m.get("feed"))
                .and_then(|v| v.as_text()),
            Some("synthetic"),
            "STREAM_START meta carries the provider's format actuals"
        );

        let mut seqs = Vec::new();
        while let Some(item) = stream.recv().await {
            let (value, meta) = item.expect("items must deliver cleanly");
            assert!(matches!(value, ciborium::Value::Bytes(ref b) if b.len() == 4));
            let meta = meta.expect("every live item carries metadata");
            let seq = match meta.get("seq") {
                Some(ciborium::Value::Integer(i)) => u64::try_from(*i).unwrap(),
                other => panic!("item must carry integer seq, got {other:?}"),
            };
            assert!(meta.contains_key("pts_us"), "item carries pts_us");
            assert!(meta.contains_key("capture_ts_us"), "item carries capture_ts_us");
            seqs.push(seq);
        }
        assert_eq!(seqs, vec![0, 1, 2, 3, 4], "all items, in capture order");
        assert_eq!(handles.lock().unwrap().len(), 1, "the open feed registered its handle");
    }

    /// A TRANSPORT-BLIND cap (no explicit live arg): its main input consumes
    /// `main_in` via stdin. Used by the main-input fallback tests.
    fn blind_live_feed_ctx(
        main_in: &str,
    ) -> (
        LiveFeedContext,
        Arc<std::sync::atomic::AtomicU64>,
        Arc<Mutex<Vec<crate::bifaci::live_feed::LiveFeedHandle>>>,
    ) {
        let cap_urn = format!("cap:consume;in=\"{main_in}\";out=\"media:enc=utf8;fmt=json;record\"");
        let manifest_json = format!(
            r#"{{"name":"BlindCartridge","version":"1.0.0","channel":"release","registry_url":null,"description":"Transport-blind live consumer","cap_groups":[{{"name":"default","caps":[{{"urn":"{}","title":"Consume","aliases":["consume"],"args":[{{"media_urn":"{main_in}","name":"input","required":true,"is_sequence":true,"streaming":true,"sources":[{{"stdin":"{main_in}"}}]}}]}}]}}]}}"#,
            cap_urn.replace('"', "\\\"")
        );
        let manifest: CapManifest =
            serde_json::from_str(&manifest_json).expect("blind manifest must parse");
        let overruns = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let handles: Arc<Mutex<Vec<crate::bifaci::live_feed::LiveFeedHandle>>> =
            Arc::new(Mutex::new(Vec::new()));
        let ctx = LiveFeedContext::new(
            &cap_urn,
            manifest,
            test_frames_family(),
            Arc::clone(&overruns),
            Arc::clone(&handles),
        )
        .expect("blind live-feed context must build");
        (ctx, overruns, handles)
    }

    // TEST8137: main-input fallback — a cap with NO explicit reference arg
    // consumes a live source of the cartridge's own family through its MAIN
    // INPUT when the family's content urn conforms to it. This is what makes
    // generic machines (planned over the CONTENT type) valid live-source
    // machines: the engine forwards the reference, the cartridge that
    // registered the family resolves it, and the op stays transport-blind.
    #[tokio::test]
    async fn test8137_main_input_fallback_resolves_live_reference() {
        let (ctx, _overruns, handles) = blind_live_feed_ctx("media:feed-frames");
        let (raw_tx, raw_rx) = crossbeam_channel::unbounded();
        let rid = MessageId::new_uuid();
        send_live_reference(&raw_tx, &rid, r#"{"params":{"items":3,"interval_ms":1,"item_bytes":4}}"#);
        drop(raw_tx);

        let mut package = demux_multi_stream(raw_rx, None, Some(ctx), None);
        let mut stream = package
            .recv()
            .await
            .expect("the resolved feed stream must be delivered")
            .expect("main-input resolution must succeed");
        assert_eq!(
            stream.media_urn(),
            "media:feed-frames",
            "labeled with the PROVIDER's content urn"
        );
        assert!(stream.is_unbounded());
        let mut count = 0;
        while let Some(item) = stream.recv().await {
            item.expect("items must deliver cleanly");
            count += 1;
        }
        assert_eq!(count, 3, "all captured items delivered through the main input");
        assert_eq!(handles.lock().unwrap().len(), 1, "the open feed registered its handle");
    }

    // TEST8138: main-input fallback content mismatch — a provider whose
    // content does not fit the cap's main input is a hard error at
    // resolution ("this machine cannot consume that device"), never a
    // mislabeled stream.
    #[tokio::test]
    async fn test8138_main_input_fallback_content_mismatch_rejected() {
        let (ctx, _overruns, _handles) = blind_live_feed_ctx("media:audio;audio-frames;pcm");
        let (raw_tx, raw_rx) = crossbeam_channel::unbounded();
        let rid = MessageId::new_uuid();
        send_live_reference(&raw_tx, &rid, "{}");
        drop(raw_tx);

        let mut package = demux_multi_stream(raw_rx, None, Some(ctx), None);
        let err = match package.recv().await.expect("the failure must be delivered") {
            Err(e) => e,
            Ok(_) => panic!("a non-conforming provider content must be rejected"),
        };
        assert!(
            err.to_string().contains("does not fit"),
            "the error names the conformance failure: {err}"
        );
    }

    // ── Live families a cartridge resolves itself ──

    /// A family the test cartridge registers: an endless ticker whose items are
    /// their own index, produced until a push says the feed is closed.
    const TICKS: &str = "media:live;ticks";
    const TICK: &str = "media:tick";

    fn ticks_family() -> Arc<crate::bifaci::live_feed::LiveFamilies> {
        let mut families = crate::bifaci::live_feed::LiveFamilies::default();
        families
            .register(
                TICKS,
                TICK,
                Arc::new(|_selector, sink| {
                    std::thread::spawn(move || {
                        let mut index: u64 = 0;
                        while sink.push(crate::bifaci::live_feed::LiveFeedItem {
                            payload: index.to_be_bytes().to_vec(),
                            pts_us: index * 1000,
                            capture_ts_us: 0,
                        }) {
                            index += 1;
                            std::thread::sleep(std::time::Duration::from_millis(1));
                        }
                    });
                    let mut meta = StreamMeta::new();
                    meta.insert("feed".to_string(), ciborium::Value::Text("ticks".to_string()));
                    Ok(Some(meta))
                }),
            )
            .expect("the ticks family registers");
        Arc::new(families)
    }

    /// A context for `cap_urn`, whose one arg is `arg_urn` piped as `stdin_urn`,
    /// resolving through the ticks family.
    fn ticks_ctx(
        cap_urn: &str,
        arg_urn: &str,
        stdin_urn: &str,
    ) -> (LiveFeedContext, Arc<Mutex<Vec<crate::bifaci::live_feed::LiveFeedHandle>>>) {
        let manifest_json = format!(
            r#"{{"name":"TickCartridge","version":"1.0.0","channel":"release","registry_url":null,"description":"Its own live family","cap_groups":[{{"name":"default","caps":[{{"urn":"{}","title":"Ticks","aliases":["ticks"],"args":[{{"media_urn":"{arg_urn}","name":"input","required":true,"is_sequence":true,"streaming":true,"sources":[{{"stdin":"{stdin_urn}"}}]}}]}}]}}]}}"#,
            cap_urn.replace('"', "\\\"")
        );
        let manifest: CapManifest = serde_json::from_str(&manifest_json).expect("tick manifest must parse");
        let handles: Arc<Mutex<Vec<crate::bifaci::live_feed::LiveFeedHandle>>> =
            Arc::new(Mutex::new(Vec::new()));
        let ctx = LiveFeedContext::new(
            cap_urn,
            manifest,
            ticks_family(),
            Arc::new(std::sync::atomic::AtomicU64::new(0)),
            Arc::clone(&handles),
        )
        .expect("tick context must build");
        (ctx, handles)
    }

    fn send_reference(raw_tx: &crossbeam_channel::Sender<Frame>, rid: &MessageId, reference: &str, selector: &str) {
        let mut payload = Vec::new();
        ciborium::into_writer(&ciborium::Value::Text(selector.to_string()), &mut payload).unwrap();
        let checksum = Frame::compute_checksum(&payload);
        raw_tx.send(Frame::stream_start(rid.clone(), "ref".to_string(), reference.to_string(), None)).unwrap();
        raw_tx.send(Frame::chunk(rid.clone(), "ref".to_string(), 0, payload, 0, checksum)).unwrap();
        raw_tx.send(Frame::stream_end(rid.clone(), "ref".to_string(), 1)).unwrap();
        raw_tx.send(Frame::end(rid.clone(), None)).unwrap();
    }

    fn tick_index(value: ciborium::Value) -> u64 {
        match value {
            ciborium::Value::Bytes(bytes) => u64::from_be_bytes(bytes.try_into().expect("a tick is 8 bytes")),
            other => panic!("a tick is bytes, got {other:?}"),
        }
    }

    // TEST8163: a live family the cartridge registered resolves like a device:
    // the arg declaring the family's reference is handed an unbounded sequence
    // labeled with its stdin content, carrying the opener's stream meta, its
    // handle is registered for stop, and the selector's stop condition ends the
    // feed — the opener produces without end, and exactly `max_items` arrive.
    #[tokio::test]
    async fn test8163_a_registered_live_family_resolves_and_its_stop_condition_applies() {
        let cap = format!("cap:drain-ticks;in=\"{TICK}\";out=\"media:enc=utf8;fmt=json;record\"");
        let (ctx, handles) = ticks_ctx(&cap, TICKS, TICK);
        let (raw_tx, raw_rx) = crossbeam_channel::unbounded();
        let rid = MessageId::new_uuid();
        send_reference(&raw_tx, &rid, TICKS, r#"{"stop":{"max_items":4}}"#);
        drop(raw_tx);

        let mut package = demux_multi_stream(raw_rx, None, Some(ctx), None);
        let mut stream = package.recv().await.expect("the feed is delivered").expect("it resolves");
        assert_eq!(stream.media_urn(), TICK, "labeled with the arg's content");
        assert!(stream.is_unbounded(), "a feed makes no length promise");
        assert_eq!(
            stream.stream_meta().and_then(|m| m.get("feed")).and_then(|v| v.as_text()),
            Some("ticks"),
            "the opener's stream meta rides STREAM_START"
        );
        let mut ticks = Vec::new();
        while let Some(item) = stream.recv().await {
            ticks.push(tick_index(item.expect("items deliver cleanly").0));
        }
        assert_eq!(ticks, vec![0, 1, 2, 3], "the selector's max_items ends the family's feed");
        assert_eq!(handles.lock().unwrap().len(), 1, "the open feed registered its handle");
    }

    // TEST8164: a transport-blind cap consumes a registered family through its
    // main input when the family's content conforms to it, and is refused,
    // naming the conformance, when it does not.
    #[tokio::test]
    async fn test8164_a_registered_family_feeds_a_transport_blind_main_input() {
        let cap = format!("cap:consume;in=\"{TICK}\";out=\"media:enc=utf8;fmt=json;record\"");
        let (ctx, _handles) = ticks_ctx(&cap, TICK, TICK);
        let (raw_tx, raw_rx) = crossbeam_channel::unbounded();
        let rid = MessageId::new_uuid();
        send_reference(&raw_tx, &rid, TICKS, r#"{"stop":{"max_items":2}}"#);
        drop(raw_tx);
        let mut package = demux_multi_stream(raw_rx, None, Some(ctx), None);
        let mut stream = package.recv().await.expect("the feed is delivered").expect("it resolves");
        assert_eq!(stream.media_urn(), TICK);
        let mut count = 0;
        while let Some(item) = stream.recv().await {
            item.expect("items deliver cleanly");
            count += 1;
        }
        assert_eq!(count, 2);

        let other = "media:image;video-frame";
        let cap = format!("cap:consume;in=\"{other}\";out=\"media:enc=utf8;fmt=json;record\"");
        let (ctx, _handles) = ticks_ctx(&cap, other, other);
        let (raw_tx, raw_rx) = crossbeam_channel::unbounded();
        send_reference(&raw_tx, &MessageId::new_uuid(), TICKS, "{}");
        drop(raw_tx);
        let mut package = demux_multi_stream(raw_rx, None, Some(ctx), None);
        match package.recv().await.expect("the refusal is delivered") {
            Err(e) => assert!(e.to_string().contains("does not fit"), "{e}"),
            Ok(_) => panic!("a family whose content the main input does not take is refused"),
        }
    }

    // TEST8165: a stop reaches a registered family's feed as it reaches a
    // device's: closing the registered handle (what a CloseStream to the
    // request does) ends the opener's production, the items the feeder took
    // before the close are delivered, and the stream ends cleanly — no error,
    // no further items.
    #[tokio::test]
    async fn test8165_closing_a_registered_familys_feed_ends_it() {
        let cap = format!("cap:drain-ticks;in=\"{TICK}\";out=\"media:enc=utf8;fmt=json;record\"");
        let (ctx, handles) = ticks_ctx(&cap, TICKS, TICK);
        let (raw_tx, raw_rx) = crossbeam_channel::unbounded();
        send_reference(&raw_tx, &MessageId::new_uuid(), TICKS, "{}");
        drop(raw_tx);
        let mut package = demux_multi_stream(raw_rx, None, Some(ctx), None);
        let mut stream = package.recv().await.expect("the feed is delivered").expect("it resolves");
        let mut ticks = Vec::new();
        for _ in 0..3 {
            let item = stream.recv().await.expect("the feed is running");
            ticks.push(tick_index(item.expect("items deliver cleanly").0));
        }
        for handle in handles.lock().unwrap().iter() {
            handle.close();
        }
        while let Some(item) = stream.recv().await {
            ticks.push(tick_index(item.expect("a stopped feed ends cleanly, not with an error").0));
        }
        assert_eq!(ticks[..3], [0, 1, 2], "in order from the first");
        assert!(ticks.windows(2).all(|w| w[1] == w[0] + 1), "nothing skipped: {ticks:?}");
        assert!(handles.lock().unwrap().iter().all(|h| h.is_closed()));
    }

    const SLOW_TICKS_CAP: &str = "cap:in=\"media:tick\";slow-ticks;out=\"media:void\"";
    /// Set in the process TEST7494 starts as its cartridge.
    const SLOW_TICKS_CARTRIDGE: &str = "CAPDAG_TEST_SLOW_TICKS_CARTRIDGE";
    /// What that process writes last before its frames: libtest, which runs
    /// it, has written to the same stdout by then.
    const FRAMES_FOLLOW: &[u8] = b"capdag test cartridge frames follow\n";

    /// Starts late, so the feed keeps what it captures meanwhile, and then
    /// reads far slower than the feed goes: it never catches up. It says
    /// "reading" once it has begun.
    #[derive(Default)]
    struct SlowTicksOp;

    #[async_trait]
    impl Op<()> for SlowTicksOp {
        async fn perform(&self, _dry: &mut DryContext, wet: &mut WetContext) -> OpResult<()> {
            let failed = |e: String| OpError::ExecutionFailed(e);
            let req: Arc<Request> = wet.get_required(WET_KEY_REQUEST).map_err(|e| failed(e.to_string()))?;
            let mut input = req.take_input().map_err(|e| failed(e.to_string()))?;
            let mut ticks = input
                .recv()
                .await
                .ok_or_else(|| failed("the ticks are required".to_string()))?
                .map_err(|e| failed(e.to_string()))?;
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            let mut begun = false;
            while let Some(tick) = ticks.recv().await {
                tick.map_err(|e| failed(e.to_string()))?;
                if !begun {
                    req.output().progress(0.0, "reading").map_err(|e| failed(e.to_string()))?;
                    begun = true;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            Ok(())
        }

        fn metadata(&self) -> OpMetadata {
            OpMetadata::builder("SlowTicksOp").build()
        }
    }

    /// Serve [`SLOW_TICKS_CAP`] over an endless feed of this cartridge's own,
    /// on this process's stdin and stdout, until its host goes.
    async fn serve_slow_ticks() {
        let manifest = format!(
            r#"{{"name":"SlowTicks","version":"1.0.0","channel":"release","registry_url":null,"description":"Reads its own feed slowly","cap_groups":[{{"name":"default","caps":[{{"urn":"cap:effect=none","title":"Identity","aliases":["identity"],"args":[{{"media_urn":"media:","name":"input","required":true,"sources":[{{"stdin":"media:"}}]}}],"outputs":[{{"media_urn":"media:","name":"output","output_description":"The output"}}]}},{{"urn":"{}","title":"Slow ticks","aliases":["slow-ticks"],"args":[{{"media_urn":"{TICK}","name":"input","required":true,"is_sequence":true,"streaming":true,"sources":[{{"stdin":"{TICK}"}}]}}]}}]}}]}}"#,
            SLOW_TICKS_CAP.replace('"', "\\\"")
        );
        let mut runtime = CartridgeRuntime::with_manifest_json(&manifest);
        runtime.register_op_type::<SlowTicksOp>(SLOW_TICKS_CAP);
        runtime.live_families = ticks_family();
        {
            let mut stdout = std::io::stdout().lock();
            stdout.write_all(b"\n").unwrap();
            stdout.write_all(FRAMES_FOLLOW).unwrap();
            stdout.flush().unwrap();
        }
        // Not `run`: this process has libtest's arguments, which are no
        // cartridge's.
        let ended = runtime.run_cbor_mode().await;
        panic!("a cartridge whose host has gone exits, and this one returned: {ended:?}");
    }

    // TEST7494: what a feed kept for a handler that started late is dropped
    // when the host goes, not delivered: a handler with many seconds of it
    // still to read sees its input end at once, and the cartridge exits with
    // status 0 because the handler returned, before the grace for one that
    // does not is over.
    #[tokio::test(flavor = "multi_thread")]
    async fn test7494_what_a_feed_kept_is_dropped_when_the_host_goes() {
        use tokio::io::AsyncReadExt as _;
        if std::env::var_os(SLOW_TICKS_CARTRIDGE).is_some() {
            return serve_slow_ticks().await;
        }
        let this_binary = std::env::current_exe().expect("this test's own executable");
        let mut child = crate::bifaci::launch::tokio_command(&this_binary, None)
            .args([
                "bifaci::cartridge_runtime::tests::test7494_what_a_feed_kept_is_dropped_when_the_host_goes",
                "--exact",
                "--nocapture",
                "--test-threads",
                "1",
            ])
            .env(SLOW_TICKS_CARTRIDGE, "1")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .expect("the cartridge starts");
        let mut stdout = child.stdout.take().unwrap();
        let mut said = Vec::new();
        while !said.ends_with(FRAMES_FOLLOW) {
            said.push(stdout.read_u8().await.expect("the cartridge says its frames follow before it ends"));
        }
        let mut reader = FrameReader::new(stdout);
        let mut writer = FrameWriter::new(child.stdin.take().unwrap());
        crate::bifaci::io::handshake(&mut reader, &mut writer).await.expect("the cartridge shakes hands");
        writer.write(&Frame::policy(&HostPolicy::new(NetworkPolicy::Offline))).await.expect("the policy is sent");

        let rid = MessageId::new_uuid();
        let mut selector = Vec::new();
        ciborium::into_writer(&ciborium::Value::Text("{}".into()), &mut selector).unwrap();
        let checksum = Frame::compute_checksum(&selector);
        let mut seq = SeqAssigner::new();
        for mut frame in [
            Frame::req(rid.clone(), SLOW_TICKS_CAP, vec![], "application/cbor"),
            Frame::stream_start(rid.clone(), "ref".into(), TICKS.into(), None),
            Frame::chunk(rid.clone(), "ref".into(), 0, selector, 0, checksum),
            Frame::stream_end(rid.clone(), "ref".into(), 1),
            Frame::end(rid.clone(), None),
        ] {
            seq.assign(&mut frame);
            writer.write(&frame).await.expect("the request is sent");
        }
        // A second of ticks is kept by the time the handler reads its first.
        tokio::time::timeout(std::time::Duration::from_secs(20), async {
            loop {
                let frame = reader.read().await.expect("its frames read").expect("it runs until its handler reads");
                assert!(frame.frame_type != FrameType::Err, "the handler reads: {:?}", frame.error_message());
                if frame.id == rid && frame.log_message() == Some("reading") {
                    return;
                }
            }
        })
        .await
        .expect("the handler reads within 20 s");
        // Whatever it still writes is read, as a host that closed its side
        // reads to the end.
        tokio::spawn(async move { while let Ok(Some(_)) = reader.read().await {} });
        drop(writer);
        let closed = std::time::Instant::now();
        let status = tokio::time::timeout(std::time::Duration::from_secs(5), child.wait())
            .await
            .expect("the cartridge outlived its closed stdin by 5 s")
            .expect("the cartridge is collected");
        let took = closed.elapsed();
        assert!(status.success(), "it exits with status 0 after {took:?}: {status}");
        assert!(
            took < HOST_GONE_GRACE * 3 / 4,
            "it exited after {took:?}, the grace of {HOST_GONE_GRACE:?} for a handler that does not return: what the \
             feed kept was still being delivered"
        );
    }

    // TEST8166: a live family is refused, naming why, when its pattern is no
    // live reference, when its content is one, when it is a built-in device
    // family, or when it covers references a registered family covers.
    #[test]
    fn test8166_a_live_family_that_cannot_be_one_is_refused() {
        let opener: crate::bifaci::live_feed::LiveFeedOpener = Arc::new(|_, _| Ok(None));
        let refused = |families: &mut crate::bifaci::live_feed::LiveFamilies, pattern: &str, content: &str| {
            match families.register(pattern, content, Arc::clone(&opener)) {
                Err(e) => e.to_string(),
                Ok(()) => panic!("{pattern} → {content} should be refused"),
            }
        };
        let mut families = crate::bifaci::live_feed::LiveFamilies::default();
        assert!(refused(&mut families, "media:ticks", TICK).contains("does not carry the `live` marker"));
        assert!(refused(&mut families, TICKS, "media:live;other").contains("is itself a live reference"));
        assert!(refused(&mut families, "media:live;synthetic", TICK).contains("built-in device family"));
        assert!(refused(&mut families, "media:live", TICK).contains("built-in device family"));
        families.register(TICKS, TICK, Arc::clone(&opener)).expect("a family of its own registers");
        assert!(refused(&mut families, "media:live;ticks;fast", TICK).contains("one reference has one opener"));
        assert!(refused(&mut families, "media:live;ticks", "media:other").contains("one reference has one opener"));
    }

    // TEST8129: overrun under drop-oldest — a flooding feed with a lagging
    // consumer loses items ONLY at the capture edge, counts every loss, and
    // stamps the next delivered item with a gap marker so the discontinuity
    // is visible in-band. delivered + dropped always equals captured.
    #[tokio::test]
    async fn test8129_overrun_drop_oldest_counts_and_marks_gaps() {
        let (ctx, overruns, _handles) = live_feed_ctx(true);
        let (raw_tx, raw_rx) = crossbeam_channel::unbounded();
        let rid = MessageId::new_uuid();
        send_live_reference(
            &raw_tx,
            &rid,
            r#"{"params":{"items":50,"interval_ms":2,"item_bytes":4,"ring":2}}"#,
        );
        drop(raw_tx);

        let mut package = demux_multi_stream(raw_rx, None, Some(ctx), None);
        let mut stream = package.recv().await.unwrap().unwrap();
        // Start, then lag: the producer captures the rest before anything more
        // is consumed — the bounded delivery channel + tiny ring force
        // capture-edge drops.
        let first = stream.recv().await.expect("the first item").expect("it is clean");
        assert!(!first.1.expect("it carries its meta").contains_key("gap"), "nothing was lost before it");
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;

        let mut delivered = 1u64;
        let mut dropped_via_gaps = 0u64;
        let mut last_seq: Option<u64> = None;
        while let Some(item) = stream.recv().await {
            let (_value, meta) = item.expect("drop-oldest never fails the stream");
            let meta = meta.unwrap();
            let seq = match meta.get("seq") {
                Some(ciborium::Value::Integer(i)) => u64::try_from(*i).unwrap(),
                _ => panic!("missing seq"),
            };
            if let Some(prev) = last_seq {
                assert!(seq > prev, "seq strictly increases across gaps");
            }
            if let Some(ciborium::Value::Map(gap)) = meta.get("gap") {
                let dropped = gap
                    .iter()
                    .find(|(k, _)| matches!(k, ciborium::Value::Text(t) if t == "dropped"))
                    .map(|(_, v)| match v {
                        ciborium::Value::Integer(i) => u64::try_from(*i).unwrap(),
                        _ => panic!("gap.dropped must be an integer"),
                    })
                    .expect("gap carries dropped count");
                assert!(dropped > 0, "a gap marker means real loss");
                dropped_via_gaps += dropped;
            }
            delivered += 1;
            last_seq = Some(seq);
        }
        assert!(delivered < 50, "a lagging consumer cannot receive everything");
        assert!(dropped_via_gaps > 0, "the loss is visible in-band");
        assert_eq!(
            delivered + dropped_via_gaps,
            50,
            "every captured item is either delivered or counted as dropped — nothing silent"
        );
        assert_eq!(
            overruns.load(std::sync::atomic::Ordering::Relaxed),
            dropped_via_gaps,
            "the runtime-wide overrun counter matches the in-band accounting"
        );
    }

    // TEST8130: on_overrun=fail — a pipeline that declares it needs every
    // frame gets a classified FEED_OVERRUN stream error instead of loss.
    #[tokio::test]
    async fn test8130_overrun_fail_ends_feed_with_classified_error() {
        let (ctx, _overruns, _handles) = live_feed_ctx(true);
        let (raw_tx, raw_rx) = crossbeam_channel::unbounded();
        let rid = MessageId::new_uuid();
        send_live_reference(
            &raw_tx,
            &rid,
            r#"{"on_overrun":"fail","params":{"items":50,"interval_ms":2,"item_bytes":4,"ring":2}}"#,
        );
        drop(raw_tx);

        let mut package = demux_multi_stream(raw_rx, None, Some(ctx), None);
        let mut stream = package.recv().await.unwrap().unwrap();
        // Start, then lag.
        stream.recv().await.expect("the first item").expect("it is clean");
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;

        let mut saw_overrun_error = false;
        while let Some(item) = stream.recv().await {
            match item {
                Ok(_) => {}
                Err(e) => {
                    assert!(
                        e.to_string().contains("FEED_OVERRUN"),
                        "the failure names the overrun: {e}"
                    );
                    saw_overrun_error = true;
                }
            }
        }
        assert!(saw_overrun_error, "on_overrun=fail must surface the overrun as an error");
    }

    // TEST8131: max_items stop condition — the feed ends itself after
    // exactly N captured items; the stream ends cleanly (a run stops on its
    // own when its input ends, 15.2 §Runs Stop).
    #[tokio::test]
    async fn test8131_max_items_stop_condition_ends_feed() {
        let (ctx, _overruns, _handles) = live_feed_ctx(true);
        let (raw_tx, raw_rx) = crossbeam_channel::unbounded();
        let rid = MessageId::new_uuid();
        send_live_reference(
            &raw_tx,
            &rid,
            r#"{"stop":{"max_items":3},"params":{"items":1000,"interval_ms":1,"item_bytes":4}}"#,
        );
        drop(raw_tx);

        let mut package = demux_multi_stream(raw_rx, None, Some(ctx), None);
        let mut stream = package.recv().await.unwrap().unwrap();
        let mut delivered = 0;
        while let Some(item) = stream.recv().await {
            item.expect("items deliver cleanly");
            delivered += 1;
        }
        assert_eq!(delivered, 3, "the stop condition bounds the feed exactly");
    }

    // TEST8132: stop = close the tap — closing the feed's handle ends the
    // stream cleanly mid-capture: what the feeder took before the close is
    // delivered, nothing more is taken from its ring, and the stream ends
    // without error.
    #[tokio::test]
    async fn test8132_handle_close_stops_feed() {
        let (ctx, _overruns, handles) = live_feed_ctx(true);
        let (raw_tx, raw_rx) = crossbeam_channel::unbounded();
        let rid = MessageId::new_uuid();
        send_live_reference(
            &raw_tx,
            &rid,
            r#"{"params":{"items":100000,"interval_ms":2,"item_bytes":4}}"#,
        );
        drop(raw_tx);

        let mut package = demux_multi_stream(raw_rx, None, Some(ctx), None);
        let mut stream = package.recv().await.unwrap().unwrap();
        // Consume a couple of live items, then stop.
        let first = stream.recv().await.expect("live item").expect("clean");
        assert!(matches!(first.0, ciborium::Value::Bytes(_)));
        handles.lock().unwrap()[0].close();

        // The stream must END (not hang, not error).
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            match stream.recv().await {
                Some(item) => {
                    item.expect("delivered items are clean");
                    assert!(
                        std::time::Instant::now() < deadline,
                        "a closed feed must end promptly"
                    );
                }
                None => break,
            }
        }
    }

    /// Every frame a handler of the drain cap sends for one request: given the
    /// test family's feed under `selector`, or no input at all.
    async fn drain_request_frames(selector: Option<&str>) -> Vec<Frame> {
        const DRAIN: &str = "cap:drain;in=\"media:feed-frames\";out=\"media:enc=utf8;fmt=json;record\"";
        let manifest: CapManifest = serde_json::from_str(LIVE_FEED_MANIFEST).expect("live-feed manifest must parse");
        let (raw_tx, raw_rx) = crossbeam_channel::unbounded();
        let rid = MessageId::new_uuid();
        match selector {
            Some(selector) => send_live_reference(&raw_tx, &rid, selector),
            None => raw_tx.send(Frame::end(rid.clone(), None)).unwrap(),
        }
        drop(raw_tx);
        let (output_tx, mut output_rx) = tokio::sync::mpsc::unbounded_channel();
        let (done_tx, mut done_rx) = tokio::sync::mpsc::unbounded_channel();
        let factory: OpFactory = Arc::new(|| Box::new(EchoOp::default()) as Box<dyn Op<()>>);
        spawn_handler(
            raw_rx,
            factory,
            DRAIN.to_string(),
            DRAIN,
            rid.clone(),
            None,
            &output_tx,
            &Arc::new(Mutex::new(HashMap::new())),
            &manifest,
            &test_frames_family(),
            Limits::default().max_chunk,
            &done_tx,
            &Arc::new(crate::bifaci::stats::DropCounters::new()),
            &crate::bifaci::credit::CreditRouter::new(),
            1_000_000,
            &Arc::new(std::sync::atomic::AtomicU64::new(0)),
            &Arc::new(Mutex::new(Vec::new())),
            TerminalClaim::open(),
            &LivePolicy::with(HostPolicy::new(NetworkPolicy::Full)),
        );
        assert_eq!(done_rx.recv().await, Some(rid), "the handler finishes");
        drop(output_tx);
        let mut frames = Vec::new();
        while let Some(frame) = output_rx.recv().await {
            frames.push(frame);
        }
        frames
    }

    // TEST7447: a request that opened a live feed says what the feed
    // delivered before its terminal: one `info` LOG whose meta carries the
    // tally under `live_feed` — the reference, the items and bytes its
    // consumer was given, the items lost to overrun — sent ahead of END, so
    // the host reads it as part of the request and records it as the run's
    // source. A request that opened no feed says none; a `live_feed` entry
    // that is not a whole tally is refused, naming what is wrong.
    #[tokio::test]
    async fn test7447_a_request_reports_its_live_feeds_tally_before_its_terminal() {
        use crate::bifaci::live_feed::LiveFeedTally;
        let tallies = |frames: &[Frame]| -> Vec<(usize, LiveFeedTally)> {
            frames
                .iter()
                .enumerate()
                .filter(|(_, frame)| frame.frame_type == FrameType::Log)
                .filter_map(|(at, frame)| {
                    LiveFeedTally::from_meta(frame.meta.as_ref()?)
                        .expect("a live_feed entry is a whole tally")
                        .map(|tally| (at, tally))
                })
                .collect()
        };

        let frames = drain_request_frames(Some(r#"{"params":{"items":5,"interval_ms":1,"item_bytes":4}}"#)).await;
        let reported = tallies(&frames);
        assert_eq!(
            reported.iter().map(|(_, tally)| tally.clone()).collect::<Vec<_>>(),
            vec![LiveFeedTally {
                reference_urn: TEST_FRAMES.to_string(),
                device: None,
                items: 5,
                bytes: 20,
                overruns: 0,
            }],
            "one tally: the five 4-byte items the consumer was given"
        );
        let (log_at, _) = reported[0];
        assert_eq!(frames[log_at].log_level(), Some("info"));
        let end_at = frames
            .iter()
            .position(|frame| frame.frame_type == FrameType::End)
            .expect("the request ends");
        assert!(log_at < end_at, "the tally comes before END: {log_at} vs {end_at}");

        let frames = drain_request_frames(None).await;
        assert!(tallies(&frames).is_empty(), "a request with no feed reports none");

        let mut meta = StreamMeta::new();
        meta.insert(
            LiveFeedTally::META_KEY.to_string(),
            ciborium::Value::Map(vec![
                (ciborium::Value::Text("reference".into()), ciborium::Value::Text("media:live;synthetic".into())),
                (ciborium::Value::Text("items".into()), ciborium::Value::Text("five".into())),
                (ciborium::Value::Text("bytes".into()), ciborium::Value::Integer(20.into())),
                (ciborium::Value::Text("overruns".into()), ciborium::Value::Integer(0.into())),
            ]),
        );
        let refused = LiveFeedTally::from_meta(&meta).expect_err("a count that is text is refused");
        assert!(refused.contains("live_feed.items"), "{refused}");
        assert_eq!(LiveFeedTally::from_meta(&StreamMeta::new()), Ok(None), "no entry, no tally");
    }

    // TEST7433: a cap that takes a sequence without streaming reads a live
    // feed whole: given the test family's feed with max_items = 3, it receives the
    // three items as one bounded sequence once the feed has ended; given a
    // feed a stop ends, it receives the items taken before the stop, in order.
    #[tokio::test]
    async fn test7433_a_sequence_input_that_does_not_stream_reads_a_feed_whole() {
        let whole = || live_feed_ctx_of(LIVE_FEED_MANIFEST.replace(",\"streaming\":true", ""));
        let seqs = |items: &[(Vec<u8>, Option<StreamMeta>)]| -> Vec<u64> {
            items
                .iter()
                .map(|(_, meta)| {
                    let seq = meta.as_ref().and_then(|m| m.get("seq")).expect("each item carries its seq");
                    match seq {
                        ciborium::Value::Integer(seq) => u64::try_from(*seq).expect("a seq is a count"),
                        other => panic!("a seq is an integer, got {other:?}"),
                    }
                })
                .collect()
        };

        let (ctx, _, _) = whole();
        let (raw_tx, raw_rx) = crossbeam_channel::unbounded();
        send_live_reference(
            &raw_tx,
            &MessageId::new_uuid(),
            r#"{"stop":{"max_items":3},"params":{"items":100,"interval_ms":1,"item_bytes":4}}"#,
        );
        drop(raw_tx);
        let mut package = demux_multi_stream(raw_rx, None, Some(ctx), None);
        let stream = package.recv().await.expect("the feed is delivered").expect("it resolves");
        assert!(!stream.is_unbounded(), "read whole, the feed is a bounded sequence");
        let items = stream.collect_items().await.expect("a feed read whole is collected");
        assert_eq!(seqs(&items), vec![0, 1, 2], "the three items the stop condition admits");

        let (ctx, _, handles) = whole();
        let (raw_tx, raw_rx) = crossbeam_channel::unbounded();
        send_live_reference(
            &raw_tx,
            &MessageId::new_uuid(),
            r#"{"params":{"items":100000,"interval_ms":2,"item_bytes":4}}"#,
        );
        drop(raw_tx);
        let mut package = demux_multi_stream(raw_rx, None, Some(ctx), None);
        let stream = package.recv().await.expect("the feed is delivered").expect("it resolves");
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            for handle in handles.lock().unwrap().iter() {
                handle.close();
            }
        });
        let items = tokio::time::timeout(std::time::Duration::from_secs(5), stream.collect_items())
            .await
            .expect("a stopped feed read whole ends")
            .expect("it is collected");
        let taken = seqs(&items);
        assert!(!taken.is_empty() && taken.len() < 100000, "the items taken before the stop: {}", taken.len());
        assert_eq!(taken, (0..taken.len() as u64).collect::<Vec<_>>(), "in order, nothing skipped");
    }

    // TEST7469: a cartridge runtime given a DEVICE reference refuses it,
    // naming the rule: the host that runs the plan opens every device feed
    // and streams its items to the cap (13.2 §Live feeds). A cap that declares
    // the device's reference and one that takes its content at its main
    // input are refused alike, and nothing is opened.
    #[tokio::test]
    async fn test7469_a_device_reference_is_refused_by_a_cartridge() {
        for reference in ["media:live;synthetic", crate::capture::MICROPHONE_REFERENCE, crate::capture::WEBCAM_REFERENCE] {
            for (ctx, _, handles) in [
                live_feed_ctx_of(LIVE_FEED_MANIFEST.replace(TEST_FRAMES, reference)),
                blind_live_feed_ctx(crate::capture::MEDIA_FEED_FRAMES),
            ] {
                let (raw_tx, raw_rx) = crossbeam_channel::unbounded();
                send_reference(&raw_tx, &MessageId::new_uuid(), reference, "{}");
                drop(raw_tx);
                let mut package = demux_multi_stream(raw_rx, None, Some(ctx), None);
                let refused = match package.recv().await.expect("the refusal is delivered") {
                    Err(e) => e.to_string(),
                    Ok(_) => panic!("a cartridge never opens device '{reference}'"),
                };
                assert!(
                    refused.contains(&format!(
                        "a device feed ('{reference}') is opened by the host that runs the plan, never by a cartridge (13.2 §Live feeds)"
                    )),
                    "{refused}"
                );
                assert!(handles.lock().unwrap().is_empty(), "nothing was opened");
            }
        }
    }

    // TEST8133: a live-feed arg declared is_sequence=false is a contract
    // violation — a feed is an unbounded SEQUENCE — and fails hard at
    // resolution, never delivering a mislabeled stream.
    #[tokio::test]
    async fn test8133_scalar_live_feed_arg_rejected() {
        let (ctx, _overruns, _handles) = live_feed_ctx(false);
        let (raw_tx, raw_rx) = crossbeam_channel::unbounded();
        let rid = MessageId::new_uuid();
        send_live_reference(&raw_tx, &rid, "{}");
        drop(raw_tx);

        let mut package = demux_multi_stream(raw_rx, None, Some(ctx), None);
        let err = match package.recv().await.expect("the failure must be delivered") {
            Err(e) => e,
            Ok(_) => panic!("a scalar live-feed arg must be rejected"),
        };
        assert!(err.to_string().contains("is_sequence"), "{err}");
    }

    // TEST8134: an unparseable selector is a hard error — never a silent
    // all-defaults feed.
    #[tokio::test]
    async fn test8134_invalid_selector_rejected() {
        let (ctx, _overruns, _handles) = live_feed_ctx(true);
        let (raw_tx, raw_rx) = crossbeam_channel::unbounded();
        let rid = MessageId::new_uuid();
        send_live_reference(&raw_tx, &rid, "{not json");
        drop(raw_tx);

        let mut package = demux_multi_stream(raw_rx, None, Some(ctx), None);
        let err = match package.recv().await.expect("the failure must be delivered") {
            Err(e) => e,
            Ok(_) => panic!("garbage selectors must be rejected"),
        };
        assert!(err.to_string().contains("selector"), "{err}");
    }

    // TEST8136: unknown selector fields are rejected at every nesting level
    // — a misspelled stop condition (`duration` for `duration_ms`) silently
    // ignored would run an unbounded feed the caller meant to bound.
    #[tokio::test]
    async fn test8136_unknown_selector_fields_rejected() {
        for bad in [
            r#"{"devise": "mic0"}"#,
            r#"{"stop": {"duration": 1000}}"#,
            r#"{"stop": {"max_item": 3}}"#,
        ] {
            let (ctx, _overruns, _handles) = live_feed_ctx(true);
            let (raw_tx, raw_rx) = crossbeam_channel::unbounded();
            let rid = MessageId::new_uuid();
            send_live_reference(&raw_tx, &rid, bad);
            drop(raw_tx);

            let mut package = demux_multi_stream(raw_rx, None, Some(ctx), None);
            let err = match package.recv().await.expect("the failure must be delivered") {
                Err(e) => e,
                Ok(_) => panic!("unknown selector field must be rejected: {bad}"),
            };
            assert!(err.to_string().contains("selector"), "{bad}: {err}");
        }
    }

    // TEST7052: Input consumption emits batched CREDIT grants — roughly one grant per half-window consumed, not one per chunk.
    #[tokio::test]
    async fn test7052_input_grants_are_batched() {
        let (grant_tx, mut grant_rx) = tokio::sync::mpsc::unbounded_channel::<Frame>();
        let sender: Arc<dyn FrameSender> = Arc::new(ChannelFrameSender {
            tx: grant_tx,
            drops: Arc::new(crate::bifaci::stats::DropCounters::new()),
        });
        let rid = MessageId::new_uuid();
        let (raw_tx, raw_rx) = crossbeam_channel::unbounded();

        // Stream 16 chunks through a credited demux with window 8.
        let mk_chunk = |i: u64| {
            let mut payload = Vec::new();
            ciborium::into_writer(&ciborium::Value::Bytes(vec![i as u8]), &mut payload).unwrap();
            let checksum = Frame::compute_checksum(&payload);
            Frame::chunk(rid.clone(), "s1".to_string(), i, payload, i, checksum)
        };
        let ss = Frame::stream_start(
            rid.clone(),
            "s1".to_string(),
            "media:enc=utf8".to_string(),
            Some(false),
        );
        raw_tx.send(ss).unwrap();
        // A CONFORMING producer: first burst = the initial window (8)...
        for i in 0..8u64 {
            raw_tx.send(mk_chunk(i)).unwrap();
        }

        let mut package = demux_multi_stream(
            raw_rx,
            None,
            None,
            Some(InputCreditContext {
                sender,
                rid: rid.clone(),
                xid: None,
                initial_credit: 8,
            }),
        );
        let mut stream = package.recv().await.unwrap().unwrap();
        // Let the demux thread forward ALL pre-queued chunks into the
        // handler's channel before consuming — recv() then never hits an
        // empty channel, so no flush-before-block fires and batching is
        // deterministic. (Without the drain pause, the consumer can outpace
        // the demux thread and legally trigger sub-batch flushes.)
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let mut consumed = 0;
        for _ in 0..8 {
            stream.recv().await.unwrap().unwrap();
            consumed += 1;
        }
        // ...then the rest only after consumption granted more window.
        for i in 8..16u64 {
            raw_tx.send(mk_chunk(i)).unwrap();
        }
        raw_tx
            .send(Frame::stream_end(rid.clone(), "s1".to_string(), 16))
            .unwrap();
        raw_tx.send(Frame::end(rid.clone(), None)).unwrap();
        drop(raw_tx);
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        while let Some(item) = stream.recv().await {
            item.unwrap();
            consumed += 1;
        }
        assert_eq!(consumed, 16);

        let mut grants = Vec::new();
        while let Ok(f) = grant_rx.try_recv() {
            assert_eq!(f.frame_type, FrameType::Credit);
            grants.push(f.credit_count().unwrap());
        }
        // With both phases fully drained into the handler's channel before
        // consumption, recv() never blocks mid-phase: no flushes fire and
        // batching is fully deterministic — four grants of exactly the batch
        // size (window/2 = 4), one per 4 consumed chunks.
        assert_eq!(
            grants,
            vec![4, 4, 4, 4],
            "drained consumption must batch deterministically at window/2"
        );
        // Note: 16 chunks arrive against an 8-window with grants extending it
        // as the handler consumes — the shared window accounting is what lets
        // the producer legally exceed the initial window (L10).
    }

    // TEST7063: A receiver flushes pending sub-batch grants before blocking on an empty input — progress is guaranteed even when the sender's window is smaller than the receiver's grant batch threshold.
    #[tokio::test]
    async fn test7063_pending_grants_flush_before_blocking() {
        let (grant_tx, mut grant_rx) = tokio::sync::mpsc::unbounded_channel::<Frame>();
        let sender: Arc<dyn FrameSender> = Arc::new(ChannelFrameSender {
            tx: grant_tx,
            drops: Arc::new(crate::bifaci::stats::DropCounters::new()),
        });
        let rid = MessageId::new_uuid();
        let (raw_tx, raw_rx) = crossbeam_channel::unbounded();

        // Receiver negotiated a 32 window → batch threshold 16. The sender
        // (a different link) has a window of only 8: it emits 8 chunks and
        // stalls, BELOW the receiver's batch threshold.
        raw_tx
            .send(Frame::stream_start(
                rid.clone(),
                "s1".to_string(),
                "media:enc=utf8".to_string(),
                Some(false),
            ))
            .unwrap();
        for i in 0..8u64 {
            let mut payload = Vec::new();
            ciborium::into_writer(&ciborium::Value::Bytes(vec![i as u8]), &mut payload).unwrap();
            let checksum = Frame::compute_checksum(&payload);
            raw_tx
                .send(Frame::chunk(
                    rid.clone(),
                    "s1".to_string(),
                    i,
                    payload,
                    i,
                    checksum,
                ))
                .unwrap();
        }
        // Channel stays open — the sender is stalled, not finished.

        let mut package = demux_multi_stream(
            raw_rx,
            None,
            None,
            Some(InputCreditContext {
                sender,
                rid: rid.clone(),
                xid: None,
                initial_credit: 32,
            }),
        );
        let mut stream = package.recv().await.unwrap().unwrap();

        // Consume all 8 available items, then attempt the 9th — which blocks
        // on the empty channel and MUST flush the pending 8-chunk grant first.
        let consumer = tokio::spawn(async move {
            for _ in 0..8 {
                stream.recv().await.unwrap().unwrap();
            }
            // Blocks (sender stalled) — but only AFTER flushing grants.
            let _ = stream.recv().await;
        });

        // Grants must arrive even though 8 < batch(16), and must add up to
        // everything consumed — the sender is stalled on exactly that credit.
        //
        // Summed, not asserted on the first frame. `recv` flushes whenever
        // `try_recv` finds the channel EMPTY, and the demux fills it
        // asynchronously: a consumer that drains faster than the demux refills
        // hits that point part way through, flushes what it has, and carries
        // on. Reading the first grant as the whole answer therefore failed
        // with `left: Some(6), right: Some(8)` whenever the two tasks
        // interleaved that way — a real scheduling order, not a defect.
        //
        // What L10 promises is that the credit is not WITHHELD: every item
        // consumed is granted before the receiver blocks. That is the sum.
        let mut granted = 0u64;
        while granted < 8 {
            let grant = tokio::time::timeout(std::time::Duration::from_secs(2), grant_rx.recv())
                .await
                .expect("pending grants must flush before blocking (L10 corollary)")
                .expect("grant frame");
            assert_eq!(grant.frame_type, FrameType::Credit);
            granted += grant.credit_count().expect("a credit frame counts credit");
        }
        assert_eq!(
            granted, 8,
            "the full pending consumption is granted before blocking"
        );

        consumer.abort();
    }

    // TEST7053: A chunk received beyond the granted window is a CREDIT_VIOLATION
    // error on that stream; the request goes on: another stream of the same
    // request is still delivered whole (L12).
    #[tokio::test]
    async fn test7053_over_window_chunk_is_credit_violation() {
        let (grant_tx, _grant_rx) = tokio::sync::mpsc::unbounded_channel::<Frame>();
        let sender: Arc<dyn FrameSender> = Arc::new(ChannelFrameSender {
            tx: grant_tx,
            drops: Arc::new(crate::bifaci::stats::DropCounters::new()),
        });
        let rid = MessageId::new_uuid();
        let (raw_tx, raw_rx) = crossbeam_channel::unbounded();
        let chunk = |stream: &str, i: u64| {
            let mut payload = Vec::new();
            ciborium::into_writer(&ciborium::Value::Bytes(vec![i as u8]), &mut payload).unwrap();
            let checksum = Frame::compute_checksum(&payload);
            Frame::chunk(rid.clone(), stream.to_string(), i, payload, i, checksum)
        };

        for stream in ["s1", "s2"] {
            raw_tx
                .send(Frame::stream_start(
                    rid.clone(),
                    stream.to_string(),
                    "media:enc=utf8".to_string(),
                    Some(false),
                ))
                .unwrap();
        }
        // Window is 2; a misbehaving sender pushes 3 chunks on s1 with no
        // grants possible (nothing consumed yet), and keeps to the window on s2.
        for i in 0..3u64 {
            raw_tx.send(chunk("s1", i)).unwrap();
        }
        for i in 0..2u64 {
            raw_tx.send(chunk("s2", i)).unwrap();
        }
        raw_tx.send(Frame::stream_end(rid.clone(), "s1".to_string(), 3)).unwrap();
        raw_tx.send(Frame::stream_end(rid.clone(), "s2".to_string(), 2)).unwrap();
        raw_tx.send(Frame::end(rid.clone(), None)).unwrap();
        drop(raw_tx);

        let mut package = demux_multi_stream(
            raw_rx,
            None,
            None,
            Some(InputCreditContext {
                sender,
                rid,
                xid: None,
                initial_credit: 2,
            }),
        );
        let mut s1 = package.recv().await.unwrap().unwrap();
        let mut s2 = package.recv().await.unwrap().unwrap();
        // The demux has seen every chunk once the request has ended, and only
        // then is anything consumed — so no grant can extend the window and
        // the third chunk is a violation by construction, not by a sleep that
        // a loaded machine outlasts.
        assert!(
            package.recv().await.is_none(),
            "the request has two streams and then ends: the violation breaks only s1"
        );
        // First two chunks are within the window.
        assert!(s1.recv().await.unwrap().is_ok());
        assert!(s1.recv().await.unwrap().is_ok());
        // The third is the violation.
        let err = s1
            .recv()
            .await
            .expect("violation must be surfaced, not silently dropped")
            .expect_err("over-window chunk is a protocol error");
        assert!(
            err.to_string().contains("CREDIT_VIOLATION"),
            "error must carry the CREDIT_VIOLATION code: {}",
            err
        );
        // The request goes on: s2 is delivered whole.
        assert!(s2.recv().await.unwrap().is_ok());
        assert!(s2.recv().await.unwrap().is_ok());
        assert!(s2.recv().await.is_none(), "s2 ends after its two chunks");
    }

    /// A request whose stream `s` carries one chunk per index given, then a
    /// STREAM_END saying `chunk_count`, then END, read by the demux as a
    /// handler reads it.
    fn demux_of(indices: &[u64], chunk_count: u64) -> InputPackage {
        let rid = MessageId::new_uuid();
        let (raw_tx, raw_rx) = crossbeam_channel::unbounded();
        raw_tx
            .send(Frame::stream_start(rid.clone(), "s".to_string(), "media:enc=utf8".to_string(), Some(false)))
            .unwrap();
        for &i in indices {
            let mut payload = Vec::new();
            ciborium::into_writer(&ciborium::Value::Bytes(vec![i as u8]), &mut payload).unwrap();
            let checksum = Frame::compute_checksum(&payload);
            raw_tx.send(Frame::chunk(rid.clone(), "s".to_string(), i, payload, i, checksum)).unwrap();
        }
        raw_tx.send(Frame::stream_end(rid.clone(), "s".to_string(), chunk_count)).unwrap();
        raw_tx.send(Frame::end(rid, None)).unwrap();
        drop(raw_tx);
        demux_multi_stream(raw_rx, None, None, None)
    }

    /// Everything the handler is given, in order: each stream's items, and
    /// any error, as text.
    async fn handler_sees(mut package: InputPackage) -> Vec<String> {
        let mut seen = Vec::new();
        while let Some(stream) = package.recv().await {
            match stream {
                Ok(mut stream) => {
                    while let Some(item) = stream.recv().await {
                        seen.push(match item {
                            Ok(_) => "item".to_string(),
                            Err(e) => format!("stream error: {e}"),
                        });
                    }
                }
                Err(e) => seen.push(format!("package error: {e}")),
            }
        }
        seen
    }

    // TEST7191: A request stream whose CHUNKs carry chunk_index 0 then 2 gives
    // its handler a protocol error naming the chunk out of place, the stream,
    // and the index expected and the one received.
    #[tokio::test]
    async fn test7191_chunk_out_of_place_is_a_protocol_error() {
        let seen = handler_sees(demux_of(&[0, 2], 2)).await;
        assert!(
            seen.iter().any(|s| s.contains("chunk out of place on stream s: expected 1, got 2")),
            "the out-of-place chunk must be an error, saw {seen:?}"
        );
        assert_eq!(
            seen.iter().filter(|s| *s == "item").count(),
            1,
            "only the chunk in place is delivered: {seen:?}"
        );
    }

    // TEST7192: A stream of two CHUNKs ended by a STREAM_END whose chunk_count
    // is 3 gives a protocol error naming the count wrong: sent 2, said 3.
    #[tokio::test]
    async fn test7192_chunk_count_wrong_is_a_protocol_error() {
        let seen = handler_sees(demux_of(&[0, 1], 3)).await;
        assert!(
            seen.iter().any(|s| s.contains("chunk count wrong on stream s: sent 2, said 3")),
            "the wrong count must be an error, saw {seen:?}"
        );
    }

    // =========================================================================
    // Reusable test Op structs
    // =========================================================================

    /// Test Op: emits a fixed byte value
    struct EmitBytesOp {
        data: Vec<u8>,
    }
    #[async_trait]
    impl Op<()> for EmitBytesOp {
        async fn perform(&self, _dry: &mut DryContext, wet: &mut WetContext) -> OpResult<()> {
            let req: Arc<Request> = wet
                .get_required(WET_KEY_REQUEST)
                .map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
            let _input = req
                .take_input()
                .map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
            req.output()
                .start(false, None)
                .map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
            req.output()
                .emit_cbor(&ciborium::Value::Bytes(self.data.clone()))
                .await
                .map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
            Ok(())
        }
        fn metadata(&self) -> OpMetadata {
            OpMetadata::builder("EmitBytesOp").build()
        }
    }

    /// Test Op: echoes all input chunks to output, optionally records received bytes
    struct EchoOp {
        received: Option<Arc<Mutex<Vec<u8>>>>,
    }
    impl Default for EchoOp {
        fn default() -> Self {
            Self { received: None }
        }
    }
    #[async_trait]
    impl Op<()> for EchoOp {
        async fn perform(&self, _dry: &mut DryContext, wet: &mut WetContext) -> OpResult<()> {
            let req: Arc<Request> = wet
                .get_required(WET_KEY_REQUEST)
                .map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
            let mut input = req
                .take_input()
                .map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
            req.output()
                .start(false, None)
                .map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
            let mut total = Vec::new();
            while let Some(stream) = input.recv().await {
                let mut stream = stream.map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
                while let Some(chunk) = stream.recv_data().await {
                    let chunk = chunk.map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
                    if let ciborium::Value::Bytes(ref b) = chunk {
                        total.extend(b);
                    }
                    req.output()
                        .emit_cbor(&chunk)
                        .await
                        .map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
                }
            }
            if let Some(ref received) = self.received {
                *received.lock().unwrap() = total;
            }
            Ok(())
        }
        fn metadata(&self) -> OpMetadata {
            OpMetadata::builder("EchoOp").build()
        }
    }

    /// Test Op: echoes input then appends a tag byte
    struct EchoTagOp {
        tag: Vec<u8>,
    }
    #[async_trait]
    impl Op<()> for EchoTagOp {
        async fn perform(&self, _dry: &mut DryContext, wet: &mut WetContext) -> OpResult<()> {
            let req: Arc<Request> = wet
                .get_required(WET_KEY_REQUEST)
                .map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
            let mut input = req
                .take_input()
                .map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
            req.output()
                .start(false, None)
                .map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
            while let Some(stream) = input.recv().await {
                let mut stream = stream.map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
                while let Some(chunk) = stream.recv_data().await {
                    let chunk = chunk.map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
                    req.output()
                        .emit_cbor(&chunk)
                        .await
                        .map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
                }
            }
            req.output()
                .emit_cbor(&ciborium::Value::Bytes(self.tag.clone()))
                .await
                .map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
            Ok(())
        }
        fn metadata(&self) -> OpMetadata {
            OpMetadata::builder("EchoTagOp").build()
        }
    }

    /// Test Op: extracts CBOR "value" key from args, stores in shared state
    struct ExtractValueOp {
        received: Arc<Mutex<Vec<u8>>>,
    }
    #[async_trait]
    impl Op<()> for ExtractValueOp {
        async fn perform(&self, _dry: &mut DryContext, wet: &mut WetContext) -> OpResult<()> {
            let req: Arc<Request> = wet
                .get_required(WET_KEY_REQUEST)
                .map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
            let input = req
                .take_input()
                .map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
            req.output()
                .start(false, None)
                .map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
            let bytes = input
                .collect_all_bytes()
                .await
                .map_err(|e| OpError::ExecutionFailed(format!("Stream error: {}", e)))?;
            let cbor_val: ciborium::Value = ciborium::from_reader(&bytes[..])
                .map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
            if let ciborium::Value::Array(args) = cbor_val {
                for arg in args {
                    if let ciborium::Value::Map(map) = arg {
                        for (k, v) in map {
                            if let (ciborium::Value::Text(key), ciborium::Value::Bytes(b)) = (k, v)
                            {
                                if key == "value" {
                                    *self.received.lock().unwrap() = b.clone();
                                    req.output()
                                        .emit_cbor(&ciborium::Value::Bytes(b))
                                        .await
                                        .map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
                                    return Ok(());
                                }
                            }
                        }
                    }
                }
            }
            Ok(())
        }
        fn metadata(&self) -> OpMetadata {
            OpMetadata::builder("ExtractValueOp").build()
        }
    }

    /// Test Op: no-op (does nothing)
    #[derive(Default)]
    struct NoOpOp;
    #[async_trait]
    impl Op<()> for NoOpOp {
        async fn perform(&self, _dry: &mut DryContext, wet: &mut WetContext) -> OpResult<()> {
            let req: Arc<Request> = wet
                .get_required(WET_KEY_REQUEST)
                .map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
            let _input = req
                .take_input()
                .map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
            Ok(())
        }
        fn metadata(&self) -> OpMetadata {
            OpMetadata::builder("NoOpOp").build()
        }
    }

    /// A network handle under `full`, for handlers run directly by tests.
    fn full_network() -> NetworkAccess {
        NetworkAccess::new(LivePolicy::with(HostPolicy::new(NetworkPolicy::Full)))
    }

    /// Helper: invoke a factory-produced Op with test input/output
    async fn invoke_op(
        factory: &OpFactory,
        input: InputPackage,
        output: OutputStream,
    ) -> Result<(), RuntimeError> {
        let op = factory();
        let peer: Arc<dyn PeerInvoker> = Arc::new(NoPeerInvoker);
        dispatch_op(op, input, ResponseOutputs::undeclared(output), peer, full_network()).await
    }

    /// Create an InputPackage from a list of streams for testing.
    /// Each stream is a (media_urn, data_bytes) pair.
    /// The data is CBOR-encoded as Value::Bytes in a CHUNK frame.
    fn test_input_package(streams: &[(&str, &[u8])]) -> InputPackage {
        let (raw_tx, raw_rx) = crossbeam_channel::unbounded();
        let request_id = MessageId::new_uuid();

        for (media_urn, data) in streams {
            let stream_id = uuid::Uuid::new_v4().to_string();
            raw_tx
                .send(Frame::stream_start(
                    request_id.clone(),
                    stream_id.clone(),
                    media_urn.to_string(),
                    None,
                ))
                .ok();

            // Encode data as CBOR Bytes and wrap in CHUNK
            let value = ciborium::Value::Bytes(data.to_vec());
            let mut cbor = Vec::new();
            ciborium::into_writer(&value, &mut cbor).unwrap();
            let checksum = Frame::compute_checksum(&cbor);
            raw_tx
                .send(Frame::chunk(
                    request_id.clone(),
                    stream_id.clone(),
                    0,
                    cbor,
                    0,
                    checksum,
                ))
                .ok();
            raw_tx
                .send(Frame::stream_end(request_id.clone(), stream_id, 1))
                .ok();
        }
        raw_tx.send(Frame::end(request_id, None)).ok();
        drop(raw_tx);

        demux_multi_stream(raw_rx, None, None, None)
    }

    // TEST7438: a live output's opener cap writes what its call is given to
    // the output: its selector, given as the output's reference argument
    // after the content began, opens the output, and each item of its main
    // input reaches the output, in order, as it comes; an output that fails
    // fails the call, naming the output.
    #[tokio::test]
    async fn test7438_a_live_outputs_call_writes_each_item_to_it_in_order() {
        const CONTENT: &str = "media:enc=utf8;fmt=json;record";
        const SOCKET: &str = "media:live;socket";
        let call = |items: &[&[u8]]| {
            let (raw_tx, raw_rx) = crossbeam_channel::unbounded();
            let rid = MessageId::new_uuid();
            let chunk = |value: ciborium::Value| {
                let mut cbor = Vec::new();
                ciborium::into_writer(&value, &mut cbor).unwrap();
                cbor
            };
            raw_tx.send(Frame::stream_start(rid.clone(), "content".to_string(), CONTENT.to_string(), None)).unwrap();
            for (index, item) in items.iter().enumerate() {
                let payload = chunk(ciborium::Value::Bytes(item.to_vec()));
                let checksum = Frame::compute_checksum(&payload);
                raw_tx
                    .send(Frame::chunk(rid.clone(), "content".to_string(), index as u64, payload, index as u64, checksum))
                    .unwrap();
            }
            raw_tx.send(Frame::stream_end(rid.clone(), "content".to_string(), items.len() as u64)).unwrap();
            let selector = chunk(ciborium::Value::Text(r#"{"device":"port-9"}"#.to_string()));
            let checksum = Frame::compute_checksum(&selector);
            raw_tx.send(Frame::stream_start(rid.clone(), "socket".to_string(), SOCKET.to_string(), None)).unwrap();
            raw_tx.send(Frame::chunk(rid.clone(), "socket".to_string(), 0, selector, 0, checksum)).unwrap();
            raw_tx.send(Frame::stream_end(rid.clone(), "socket".to_string(), 1)).unwrap();
            raw_tx.send(Frame::end(rid, None)).unwrap();
            demux_multi_stream(raw_rx, None, None, None)
        };
        let reference = MediaUrn::from_string(SOCKET).unwrap();
        let factory_of = |opener: crate::bifaci::live_feed::LiveOutputOpener| -> OpFactory {
            let reference = reference.clone();
            Arc::new(move || {
                Box::new(LiveOutputOp { reference: reference.clone(), opener: Arc::clone(&opener) }) as Box<dyn Op<()>>
            })
        };

        let written: Arc<Mutex<Vec<Vec<u8>>>> = Arc::default();
        let devices: Arc<Mutex<Vec<Option<String>>>> = Arc::default();
        let opener: crate::bifaci::live_feed::LiveOutputOpener = {
            let (written, devices) = (Arc::clone(&written), Arc::clone(&devices));
            Arc::new(move |selector, items| {
                devices.lock().unwrap().push(selector.device.clone());
                for item in items {
                    written.lock().unwrap().push(item);
                }
                Ok(())
            })
        };
        let (output, _frames) = test_output_stream();
        invoke_op(&factory_of(opener), call(&[b"one", b"two", b"three"]), output)
            .await
            .expect("the output takes every item");
        assert_eq!(*devices.lock().unwrap(), vec![Some("port-9".to_string())], "opened with the call's selector");
        assert_eq!(
            *written.lock().unwrap(),
            vec![b"one".to_vec(), b"two".to_vec(), b"three".to_vec()],
            "each item, in order"
        );

        let failing: crate::bifaci::live_feed::LiveOutputOpener =
            Arc::new(|_, _| Err(RuntimeError::Handler("the socket refused the connection".to_string())));
        let (output, _frames) = test_output_stream();
        let refused = invoke_op(&factory_of(failing), call(&[b"one"]), output)
            .await
            .expect_err("a failed output fails the call");
        assert!(
            refused.to_string().contains("live output 'media:live;socket'")
                && refused.to_string().contains("the socket refused the connection"),
            "{refused}"
        );
    }

    /// Create an OutputStream backed by a channel for testing.
    /// Returns (OutputStream, frame_receiver) so tests can inspect output.
    fn test_output_stream() -> (OutputStream, tokio::sync::mpsc::UnboundedReceiver<Frame>) {
        let (out_tx, out_rx) = tokio::sync::mpsc::unbounded_channel();
        let sender: Arc<dyn FrameSender> = Arc::new(ChannelFrameSender {
            tx: out_tx,
            drops: Arc::new(crate::bifaci::stats::DropCounters::new()),
        });
        let output = OutputStream::new(
            sender,
            uuid::Uuid::new_v4().to_string(),
            "*".to_string(),
            MessageId::new_uuid(),
            None,
            Limits::default().max_chunk,
        );
        (output, out_rx)
    }

    /// Helper function to create a Cap for tests
    /// A test cap with the given args, and the main output its URN states
    /// (RULE21): a cap whose `out=` is not void declares that output.
    fn create_test_cap(urn_str: &str, title: &str, command: &str, args: Vec<CapArg>) -> Cap {
        let urn = CapUrn::from_string(urn_str).expect("Invalid cap URN");
        let out_spec = urn.out_spec().to_string();
        let mut cap = Cap::with_args(urn, title.to_string(), vec![command.to_string()], args);
        if out_spec != crate::urn::media_urn::MEDIA_VOID {
            cap.add_output(crate::cap::definition::CapOutput::new(out_spec, "output", "The output"));
        }
        cap
    }

    /// Mock registry for tests - stores caps and returns them by URN lookup
    struct MockRegistry {
        caps: HashMap<String, Cap>,
    }

    impl MockRegistry {
        fn new() -> Self {
            Self {
                caps: HashMap::new(),
            }
        }

        fn add_cap(&mut self, cap: Cap) {
            self.caps.insert(cap.urn_string(), cap);
        }

        fn get(&self, urn_str: &str) -> Option<&Cap> {
            // Normalize the URN for lookup
            let normalized = CapUrn::from_string(urn_str).ok()?.to_string();
            self.caps
                .iter()
                .find(|(k, _)| {
                    if let Ok(k_norm) = CapUrn::from_string(k) {
                        k_norm.to_string() == normalized
                    } else {
                        false
                    }
                })
                .map(|(_, v)| v)
        }

        /// Create a registry with common test caps
        fn with_test_caps() -> Self {
            let mut registry = Self::new();

            // Add common test caps used across tests
            registry.add_cap(create_test_cap(
                r#"cap:in=media:void;test;out=media:void"#,
                "Test",
                "test",
                vec![],
            ));

            registry.add_cap(create_test_cap(
                r#"cap:in=media:;process;out=media:void"#,
                "Process",
                "process",
                vec![],
            ));

            registry.add_cap(create_test_cap(
                r#"cap:in="media:enc=utf8;string";test;out=media:"#,
                "Test String",
                "test",
                vec![],
            ));

            registry.add_cap(create_test_cap(
                r#"cap:in=media:;test;out=media:"#,
                "Test Wildcard",
                "test",
                vec![],
            ));

            registry.add_cap(create_test_cap(
                r#"cap:in="media:enc=utf8;model-spec";infer;out=media:"#,
                "Infer",
                "infer",
                vec![],
            ));

            registry.add_cap(create_test_cap(
                r#"cap:in="media:document;ext=pdf";process;out=media:"#,
                "Process PDF",
                "process",
                vec![],
            ));

            registry
        }
    }

    /// Helper to test file-path array conversion: returns array of file bytes
    fn test_filepath_array_conversion(
        cap: &Cap,
        cli_args: &[String],
        runtime: &CartridgeRuntime,
    ) -> Vec<Vec<u8>> {
        // Extract raw argument value
        let (raw_value, _) = runtime
            .extract_arg_value(&cap.args[0], cli_args, &mut || Ok(None))
            .unwrap();

        // Build CBOR payload
        let arg = ciborium::Value::Map(vec![
            (
                ciborium::Value::Text("media_urn".to_string()),
                ciborium::Value::Text(cap.args[0].media_urn.clone()),
            ),
            (
                ciborium::Value::Text("value".to_string()),
                ciborium::Value::Bytes(raw_value.unwrap()),
            ),
        ]);
        let args = ciborium::Value::Array(vec![arg]);
        let mut payload = Vec::new();
        ciborium::into_writer(&args, &mut payload).unwrap();

        // Do file-path conversion
        let result =
            extract_effective_payload(&payload, Some("application/cbor"), cap, true).unwrap();

        // Decode and extract array of bytes
        let result_cbor: ciborium::Value = ciborium::from_reader(&result[..]).unwrap();
        let result_array = match result_cbor {
            ciborium::Value::Array(arr) => arr,
            _ => panic!("Expected CBOR array"),
        };
        let result_map = match &result_array[0] {
            ciborium::Value::Map(m) => m,
            _ => panic!("Expected map"),
        };
        let value_array = result_map
            .iter()
            .find(|(k, _)| matches!(k, ciborium::Value::Text(s) if s == "value"))
            .map(|(_, v)| match v {
                ciborium::Value::Array(arr) => arr.clone(),
                _ => panic!("Expected array"),
            })
            .unwrap();

        // Extract bytes from each element
        value_array
            .iter()
            .map(|v| match v {
                ciborium::Value::Bytes(b) => b.clone(),
                _ => panic!("Expected bytes in array"),
            })
            .collect()
    }

    /// Helper to test file-path conversion: takes Cap, CLI args, and returns converted bytes
    fn test_filepath_conversion(
        cap: &Cap,
        cli_args: &[String],
        runtime: &CartridgeRuntime,
    ) -> Vec<u8> {
        // Extract raw argument value
        let (raw_value, _) = runtime
            .extract_arg_value(&cap.args[0], cli_args, &mut || Ok(None))
            .unwrap();

        // Build CBOR payload
        let arg = ciborium::Value::Map(vec![
            (
                ciborium::Value::Text("media_urn".to_string()),
                ciborium::Value::Text(cap.args[0].media_urn.clone()),
            ),
            (
                ciborium::Value::Text("value".to_string()),
                ciborium::Value::Bytes(raw_value.unwrap()),
            ),
        ]);
        let args = ciborium::Value::Array(vec![arg]);
        let mut payload = Vec::new();
        ciborium::into_writer(&args, &mut payload).unwrap();

        // Do file-path conversion
        let result =
            extract_effective_payload(&payload, Some("application/cbor"), cap, true).unwrap();

        // Decode and extract bytes
        let result_cbor: ciborium::Value = ciborium::from_reader(&result[..]).unwrap();
        let result_array = match result_cbor {
            ciborium::Value::Array(arr) => arr,
            _ => panic!("Expected CBOR array"),
        };
        let result_map = match &result_array[0] {
            ciborium::Value::Map(m) => m,
            _ => panic!("Expected map"),
        };
        result_map
            .iter()
            .find(|(k, _)| matches!(k, ciborium::Value::Text(s) if s == "value"))
            .map(|(_, v)| match v {
                ciborium::Value::Bytes(b) => b.clone(),
                _ => panic!("Expected bytes"),
            })
            .unwrap()
    }

    /// Helper function to create a CapManifest for tests
    fn create_test_manifest(
        name: &str,
        version: &str,
        description: &str,
        mut caps: Vec<Cap>,
    ) -> CapManifest {
        // Always append CAP_IDENTITY at the end - cartridges must declare it
        // (Appending instead of prepending to avoid breaking tests that reference caps[0])
        caps.push(crate::standard::caps::identity_cap());

        CapManifest::new(
            name.to_string(),
            version.to_string(),
            crate::bifaci::cartridge_repo::CartridgeChannel::Release,
            None,
            description.to_string(),
            vec![crate::CapGroup {
                name: "default".to_string(),
                caps,
                adapter_urns: Vec::new(),
            }],
        )
    }

    /// Test manifest JSON with identity and a test cap.
    /// Uses cap_groups format. `cap:test` is a legal fully-generic declared transform.
    const TEST_MANIFEST: &str = r#"{"name":"TestCartridge","version":"1.0.0","channel":"release","registry_url":null,"description":"Test cartridge","cap_groups":[{"name":"default","caps":[{"urn":"cap:effect=none","title":"Identity","aliases": ["identity"],"args":[{"media_urn":"media:","name":"input","required":true,"sources":[{"stdin":"media:"}]}],"outputs":[{"media_urn":"media:","name":"output","output_description":"The output"}]},{"urn":"cap:test","title":"Test","aliases": ["test"],"args":[{"media_urn":"media:","name":"input","required":true,"sources":[{"stdin":"media:"}]}],"outputs":[{"media_urn":"media:","name":"output","output_description":"The output"}]}]}]}"#;

    /// Valid manifest with proper in/out specs for tests that need parsed CapManifest
    const VALID_MANIFEST: &str = r#"{"name":"TestCartridge","version":"1.0.0","channel":"release","registry_url":null,"description":"Test cartridge","cap_groups":[{"name":"default","caps":[{"urn":"cap:effect=none","title":"Identity","aliases": ["identity"],"args":[{"media_urn":"media:","name":"input","required":true,"sources":[{"stdin":"media:"}]}],"outputs":[{"media_urn":"media:","name":"output","output_description":"The output"}]},{"urn":"cap:in=media:void;test;out=media:void","title":"Test","aliases": ["test"]}],"adapter_urns":[]}]}"#;

    // TEST248: Test register_op and find_handler by exact cap URN
    #[test]
    fn test248_register_and_find_handler() {
        let mut runtime = CartridgeRuntime::new(TEST_MANIFEST.as_bytes());
        runtime.register_op("cap:in=media:;test;out=media:", || {
            Box::new(EmitBytesOp {
                data: b"result".to_vec(),
            })
        });
        assert!(runtime
            .find_handler("cap:in=media:;test;out=media:")
            .unwrap()
            .is_some());
    }

    // TEST249: Test register_op handler echoes bytes directly
    #[tokio::test]
    async fn test249_raw_handler() {
        let mut runtime = CartridgeRuntime::with_manifest(defined_caps(&["cap:raw"]));
        let received: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let received_clone = Arc::clone(&received);

        runtime.register_op("cap:raw", move || {
            Box::new(EchoOp {
                received: Some(Arc::clone(&received_clone)),
            }) as Box<dyn Op<()>>
        });

        let factory = runtime.find_handler("cap:raw").unwrap().unwrap();
        let input = test_input_package(&[("media:", b"echo this")]);
        let (output, _out_rx) = test_output_stream();
        invoke_op(&factory, input, output).await.unwrap();
        assert_eq!(
            &*received.lock().unwrap(),
            b"echo this",
            "raw handler must echo payload"
        );
    }

    // TEST250: Test Op handler collects input and processes it
    #[tokio::test]
    async fn test250_typed_handler_deserialization() {
        /// Test Op: parses JSON, extracts "key" field, emits as bytes
        struct JsonKeyOp {
            received: Arc<Mutex<Vec<u8>>>,
        }
        #[async_trait]
        impl Op<()> for JsonKeyOp {
            async fn perform(&self, _dry: &mut DryContext, wet: &mut WetContext) -> OpResult<()> {
                let req: Arc<Request> = wet
                    .get_required(WET_KEY_REQUEST)
                    .map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
                let input = req
                    .take_input()
                    .map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
                let all_bytes = input
                    .collect_all_bytes()
                    .await
                    .map_err(|e| OpError::ExecutionFailed(format!("Failed to collect: {}", e)))?;
                let json: serde_json::Value = serde_json::from_slice(&all_bytes)
                    .map_err(|e| OpError::ExecutionFailed(format!("Bad JSON: {}", e)))?;
                let value = json
                    .get("key")
                    .and_then(|v| v.as_str())
                    .unwrap_or("missing");
                let bytes = value.as_bytes();
                req.output()
                    .start(false, None)
                    .map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
                req.output()
                    .emit_cbor(&ciborium::Value::Bytes(bytes.to_vec()))
                    .await
                    .map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
                *self.received.lock().unwrap() = bytes.to_vec();
                Ok(())
            }
            fn metadata(&self) -> OpMetadata {
                OpMetadata::builder("JsonKeyOp").build()
            }
        }

        let mut runtime = CartridgeRuntime::new(TEST_MANIFEST.as_bytes());
        let received = Arc::new(Mutex::new(Vec::new()));
        let received_clone = Arc::clone(&received);

        runtime.register_op("cap:test", move || {
            Box::new(JsonKeyOp {
                received: Arc::clone(&received_clone),
            }) as Box<dyn Op<()>>
        });

        let factory = runtime.find_handler("cap:test").unwrap().unwrap();
        let input = test_input_package(&[("media:", b"{\"key\":\"hello\"}")]);
        let (output, _out_rx) = test_output_stream();
        invoke_op(&factory, input, output).await.unwrap();
        assert_eq!(&*received.lock().unwrap(), b"hello");
    }

    // TEST251: Test Op handler propagates errors through RuntimeError::Handler
    #[tokio::test]
    async fn test251_typed_handler_rejects_invalid_json() {
        /// Op that parses JSON — fails on invalid input
        struct JsonParseOp;
        #[async_trait]
        impl Op<()> for JsonParseOp {
            async fn perform(&self, _dry: &mut DryContext, wet: &mut WetContext) -> OpResult<()> {
                let req: Arc<Request> = wet
                    .get_required(WET_KEY_REQUEST)
                    .map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
                let input = req
                    .take_input()
                    .map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
                let all_bytes = input
                    .collect_all_bytes()
                    .await
                    .map_err(|e| OpError::ExecutionFailed(format!("Failed to collect: {}", e)))?;
                let _: serde_json::Value = serde_json::from_slice(&all_bytes)
                    .map_err(|e| OpError::ExecutionFailed(format!("Bad JSON: {}", e)))?;
                Ok(())
            }
            fn metadata(&self) -> OpMetadata {
                OpMetadata::builder("JsonParseOp").build()
            }
        }

        let mut runtime = CartridgeRuntime::new(TEST_MANIFEST.as_bytes());
        runtime.register_op("cap:test", || Box::new(JsonParseOp));

        let factory = runtime.find_handler("cap:test").unwrap().unwrap();
        let input = test_input_package(&[("media:", b"not json {{{{")]);
        let (output, _out_rx) = test_output_stream();
        let result = invoke_op(&factory, input, output).await;
        assert!(result.is_err(), "Invalid JSON must produce error");
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("JSON"),
            "Error should mention JSON: {}",
            err_msg
        );
    }

    // TEST252: Test find_handler returns None for unregistered cap URNs
    #[test]
    fn test252_find_handler_unknown_cap() {
        let runtime = CartridgeRuntime::new(TEST_MANIFEST.as_bytes());
        assert!(runtime.find_handler("cap:nonexistent").unwrap().is_none());
    }

    // TEST253: Test OpFactory can be cloned via Arc and sent across tasks (Send + Sync)
    #[tokio::test]
    async fn test253_handler_is_send_sync() {
        let mut runtime = CartridgeRuntime::with_manifest(defined_caps(&["cap:threaded"]));
        let received = Arc::new(Mutex::new(Vec::new()));
        let received_clone = Arc::clone(&received);

        runtime.register_op("cap:threaded", move || {
            let r = Arc::clone(&received_clone);
            Box::new(EmitAndRecordOp {
                data: b"done".to_vec(),
                received: r,
            }) as Box<dyn Op<()>>
        });

        /// Test Op: emits fixed bytes and records in shared state
        struct EmitAndRecordOp {
            data: Vec<u8>,
            received: Arc<Mutex<Vec<u8>>>,
        }
        #[async_trait]
        impl Op<()> for EmitAndRecordOp {
            async fn perform(&self, _dry: &mut DryContext, wet: &mut WetContext) -> OpResult<()> {
                let req: Arc<Request> = wet
                    .get_required(WET_KEY_REQUEST)
                    .map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
                let _input = req
                    .take_input()
                    .map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
                req.output()
                    .start(false, None)
                    .map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
                req.output()
                    .emit_cbor(&ciborium::Value::Bytes(self.data.clone()))
                    .await
                    .map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
                *self.received.lock().unwrap() = self.data.clone();
                Ok(())
            }
            fn metadata(&self) -> OpMetadata {
                OpMetadata::builder("EmitAndRecordOp").build()
            }
        }

        let factory = runtime.find_handler("cap:threaded").unwrap().unwrap();
        let factory_clone = Arc::clone(&factory);

        let handle = tokio::spawn(async move {
            let input = test_input_package(&[("media:", b"{}")]);
            let (output, _out_rx) = test_output_stream();
            invoke_op(&factory_clone, input, output).await.unwrap();
        });

        handle.await.unwrap();
        assert_eq!(&*received.lock().unwrap(), b"done");
    }

    // TEST254: Test NoPeerInvoker always returns PeerRequest error
    #[test]
    fn test254_no_peer_invoker() {
        let no_peer = NoPeerInvoker;
        let result = no_peer.call("cap:test");
        assert!(result.is_err());
        match result {
            Err(RuntimeError::PeerRequest(msg)) => {
                assert!(
                    msg.contains("not supported"),
                    "error must indicate peer not supported"
                );
            }
            _ => panic!("Expected PeerRequest error"),
        }
    }

    // TEST255: Test NoPeerInvoker call_with_bytes also returns error
    #[tokio::test]
    async fn test255_no_peer_invoker_with_arguments() {
        let no_peer = NoPeerInvoker;
        let result = no_peer
            .call_with_bytes("cap:test", &[("media:test", b"value".as_slice())])
            .await;
        assert!(result.is_err());
    }

    // TEST256: Test CartridgeRuntime::with_manifest_json stores manifest data and parses when valid
    #[test]
    fn test256_with_manifest_json() {
        // TEST_MANIFEST uses cap_groups format with identity + test cap.
        // "cap:test" has no in/out tags; CapUrn defaults both to media: (wildcard).
        let runtime_basic = CartridgeRuntime::with_manifest_json(TEST_MANIFEST);
        assert!(!runtime_basic.manifest_data.is_empty());
        assert_eq!(
            runtime_basic.manifest.all_caps().len(),
            2,
            "Two caps declared: identity + test"
        );

        // VALID_MANIFEST has proper in/out specs
        let runtime_valid = CartridgeRuntime::with_manifest_json(VALID_MANIFEST);
        assert!(!runtime_valid.manifest_data.is_empty());
        assert_eq!(runtime_valid.manifest.name, "TestCartridge");
    }

    /// The message a refused construction panicked with.
    fn construction_refusal(build: impl FnOnce() -> CartridgeRuntime + std::panic::UnwindSafe) -> String {
        let payload = std::panic::catch_unwind(build)
            .err()
            .expect("the runtime must refuse the manifest at construction");
        payload
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
            .expect("the refusal is a message")
    }

    // TEST257: A runtime built from a manifest that is not JSON is refused at
    // construction, naming the parse fault; no runtime exists to send HELLO
    #[test]
    fn test257_new_with_invalid_json() {
        let message = construction_refusal(|| CartridgeRuntime::new(b"not json"));
        assert!(
            message.starts_with("the cartridge's manifest is invalid: "),
            "the refusal names the manifest: {message}"
        );
        assert!(
            message.contains("expected"),
            "the refusal carries the parser's reason: {message}"
        );
    }

    // TEST7426: A runtime built from a manifest lacking a required field is
    // refused at construction, naming the field
    #[test]
    fn test7426_manifest_missing_required_field_refused() {
        let without_registry_url = VALID_MANIFEST.replace("\"registry_url\":null,", "");
        assert_ne!(without_registry_url, VALID_MANIFEST, "the field was taken out");
        let message =
            construction_refusal(move || CartridgeRuntime::with_manifest_json(&without_registry_url));
        assert!(
            message.starts_with("the cartridge's manifest is invalid: "),
            "the refusal names the manifest: {message}"
        );
        assert!(
            message.contains("registry_url"),
            "the refusal names the missing field: {message}"
        );

        let without_identity = r#"{"name":"TestCartridge","version":"1.0.0","channel":"release","registry_url":null,"description":"Test cartridge","cap_groups":[{"name":"default","caps":[{"urn":"cap:in=media:void;test;out=media:void","title":"Test","aliases": ["test"]}],"adapter_urns":[]}]}"#;
        let message = construction_refusal(|| CartridgeRuntime::with_manifest_json(without_identity));
        assert!(
            message.starts_with("the cartridge's manifest is invalid: ")
                && message.contains("CAP_IDENTITY"),
            "a manifest without the identity cap is refused the same way: {message}"
        );
    }

    // TEST258: Test CartridgeRuntime::with_manifest creates runtime with valid manifest data
    #[test]
    fn test258_with_manifest_struct() {
        let manifest: crate::bifaci::manifest::CapManifest =
            serde_json::from_str(VALID_MANIFEST).unwrap();
        let runtime = CartridgeRuntime::with_manifest(manifest);
        assert!(!runtime.manifest_data.is_empty());
        assert_eq!(runtime.manifest.name, "TestCartridge");
    }

    // TEST259: Test extract_effective_payload with non-CBOR content_type returns raw payload unchanged
    #[test]
    fn test259_extract_effective_payload_non_cbor() {
        let registry = MockRegistry::with_test_caps();
        let cap = registry
            .get(r#"cap:in=media:void;test;out=media:void"#)
            .unwrap();
        let payload = b"raw data";
        let result =
            extract_effective_payload(payload, Some("application/json"), cap, true).unwrap();
        assert_eq!(result, payload, "non-CBOR must return raw payload");
    }

    // TEST260: Test extract_effective_payload with None content_type returns raw payload unchanged
    #[test]
    fn test260_extract_effective_payload_no_content_type() {
        let registry = MockRegistry::with_test_caps();
        let cap = registry
            .get(r#"cap:in=media:void;test;out=media:void"#)
            .unwrap();
        let payload = b"raw data";
        let result = extract_effective_payload(payload, None, cap, true).unwrap();
        assert_eq!(result, payload);
    }

    // TEST261: Test extract_effective_payload with CBOR content extracts matching argument value
    #[test]
    fn test261_extract_effective_payload_cbor_match() {
        // Build CBOR arguments: [{media_urn: "media:enc=utf8;string", value: bytes("hello")}]
        let args = ciborium::Value::Array(vec![ciborium::Value::Map(vec![
            (
                ciborium::Value::Text("media_urn".to_string()),
                ciborium::Value::Text("media:enc=utf8;string".to_string()),
            ),
            (
                ciborium::Value::Text("value".to_string()),
                ciborium::Value::Bytes(b"hello".to_vec()),
            ),
        ])]);
        let mut payload = Vec::new();
        ciborium::into_writer(&args, &mut payload).unwrap();

        // The cap URN has in=media:enc=utf8;string
        let registry = MockRegistry::with_test_caps();
        let cap = registry
            .get(r#"cap:in="media:enc=utf8;string";test;out=media:"#)
            .unwrap();
        let result = extract_effective_payload(
            &payload,
            Some("application/cbor"),
            cap,
            false, // CBOR mode - tests pass CBOR payloads directly
        )
        .unwrap();

        // NEW REGIME: Result is full CBOR array, handler must parse and extract
        let result_cbor: ciborium::Value = ciborium::from_reader(&result[..]).unwrap();
        let result_array = match result_cbor {
            ciborium::Value::Array(arr) => arr,
            _ => panic!("Expected CBOR array"),
        };

        // Extract value from matching argument
        let mut found_value = None;
        for arg in result_array {
            if let ciborium::Value::Map(map) = arg {
                for (k, v) in map {
                    if let ciborium::Value::Text(key) = k {
                        if key == "value" {
                            if let ciborium::Value::Bytes(b) = v {
                                found_value = Some(b);
                            }
                        }
                    }
                }
            }
        }
        assert_eq!(
            found_value,
            Some(b"hello".to_vec()),
            "Handler extracts value from CBOR array"
        );
    }

    // TEST262: Test extract_effective_payload with CBOR content fails when no argument matches expected input
    #[test]
    fn test262_extract_effective_payload_cbor_no_match() {
        let args = ciborium::Value::Array(vec![ciborium::Value::Map(vec![
            (
                ciborium::Value::Text("media_urn".to_string()),
                ciborium::Value::Text("media:other-type".to_string()),
            ),
            (
                ciborium::Value::Text("value".to_string()),
                ciborium::Value::Bytes(b"data".to_vec()),
            ),
        ])]);
        let mut payload = Vec::new();
        ciborium::into_writer(&args, &mut payload).unwrap();

        let registry = MockRegistry::with_test_caps();
        let cap = registry
            .get(r#"cap:in="media:enc=utf8;string";test;out=media:"#)
            .unwrap();
        let result = extract_effective_payload(
            &payload,
            Some("application/cbor"),
            cap,
            false, // CBOR mode
        );
        assert!(result.is_err(), "must fail when no argument matches");
        match result.unwrap_err() {
            RuntimeError::Deserialize(msg) => {
                assert!(msg.contains("No argument found matching"), "{}", msg);
            }
            other => panic!("expected Deserialize, got {:?}", other),
        }
    }

    // TEST263: Test extract_effective_payload with invalid CBOR bytes returns deserialization error
    #[test]
    fn test263_extract_effective_payload_invalid_cbor() {
        let registry = MockRegistry::with_test_caps();
        let cap = registry.get(r#"cap:in=media:;test;out=media:"#).unwrap();
        let result = extract_effective_payload(
            b"not cbor",
            Some("application/cbor"),
            cap,
            false, // CBOR mode
        );
        assert!(result.is_err());
    }

    // TEST264: Test extract_effective_payload with CBOR non-array (e.g. map) returns error
    #[test]
    fn test264_extract_effective_payload_cbor_not_array() {
        let value = ciborium::Value::Map(vec![]);
        let mut payload = Vec::new();
        ciborium::into_writer(&value, &mut payload).unwrap();

        let registry = MockRegistry::with_test_caps();
        let cap = registry.get(r#"cap:in=media:;test;out=media:"#).unwrap();
        let result = extract_effective_payload(
            &payload,
            Some("application/cbor"),
            cap,
            false, // CBOR mode
        );
        assert!(result.is_err());
        match result.unwrap_err() {
            RuntimeError::Deserialize(msg) => {
                assert!(msg.contains("must be an array"), "{}", msg);
            }
            other => panic!("expected Deserialize, got {:?}", other),
        }
    }

    // TEST266: Test CliFrameSender wraps CliStreamEmitter correctly (basic construction)
    #[test]
    fn test266_cli_frame_sender_construction() {
        let sender = CliFrameSender::new();
        assert!(sender.emitter.ndjson, "default CLI sender must use NDJSON");

        let emitter2 = CliStreamEmitter::without_ndjson();
        let sender2 = CliFrameSender::with_emitter(emitter2);
        assert!(!sender2.emitter.ndjson);
    }

    // TEST268: Test RuntimeError variants display correct messages
    #[test]
    fn test268_runtime_error_display() {
        let err = RuntimeError::NoHandler("cap:missing".to_string());
        assert!(format!("{}", err).contains("cap:missing"));

        let err2 = RuntimeError::MissingArgument("model".to_string());
        assert!(format!("{}", err2).contains("model"));

        let err3 = RuntimeError::UnknownSubcommand("badcmd".to_string());
        assert!(format!("{}", err3).contains("badcmd"));

        let err4 = RuntimeError::Manifest("parse failed".to_string());
        assert!(format!("{}", err4).contains("parse failed"));

        let err5 = RuntimeError::PeerRequest("denied".to_string());
        assert!(format!("{}", err5).contains("denied"));

        let err6 = RuntimeError::PeerResponse("timeout".to_string());
        assert!(format!("{}", err6).contains("timeout"));
    }

    // TEST270: Test registering multiple Op handlers for different caps and finding each independently
    #[tokio::test]
    async fn test270_multiple_handlers() {
        let mut runtime = CartridgeRuntime::with_manifest(defined_caps(&["cap:alpha", "cap:beta", "cap:gamma"]));

        runtime.register_op("cap:alpha", || Box::new(EchoTagOp { tag: b"a".to_vec() }));
        runtime.register_op("cap:beta", || Box::new(EchoTagOp { tag: b"b".to_vec() }));
        runtime.register_op("cap:gamma", || Box::new(EchoTagOp { tag: b"g".to_vec() }));

        let f_alpha = runtime.find_handler("cap:alpha").unwrap().unwrap();
        let input = test_input_package(&[("media:", b"")]);
        let (output, _out_rx) = test_output_stream();
        invoke_op(&f_alpha, input, output).await.unwrap();

        let f_beta = runtime.find_handler("cap:beta").unwrap().unwrap();
        let input = test_input_package(&[("media:", b"")]);
        let (output, _out_rx) = test_output_stream();
        invoke_op(&f_beta, input, output).await.unwrap();

        let f_gamma = runtime.find_handler("cap:gamma").unwrap().unwrap();
        let input = test_input_package(&[("media:", b"")]);
        let (output, _out_rx) = test_output_stream();
        invoke_op(&f_gamma, input, output).await.unwrap();
    }

    // TEST271: Test Op handler replacing an existing registration for the same cap URN
    #[tokio::test]
    async fn test271_handler_replacement() {
        let mut runtime = CartridgeRuntime::new(TEST_MANIFEST.as_bytes());

        let result1: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let result2: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let result2_clone = Arc::clone(&result2);

        runtime.register_op("cap:test", move || {
            Box::new(EchoTagOp {
                tag: b"first".to_vec(),
            }) as Box<dyn Op<()>>
        });
        runtime.register_op("cap:test", move || {
            let r = Arc::clone(&result2_clone);
            Box::new(EmitAndRecordOp2 {
                data: b"second".to_vec(),
                received: r,
            }) as Box<dyn Op<()>>
        });

        /// Op that emits fixed data and records it
        struct EmitAndRecordOp2 {
            data: Vec<u8>,
            received: Arc<Mutex<Vec<u8>>>,
        }
        #[async_trait]
        impl Op<()> for EmitAndRecordOp2 {
            async fn perform(&self, _dry: &mut DryContext, wet: &mut WetContext) -> OpResult<()> {
                let req: Arc<Request> = wet
                    .get_required(WET_KEY_REQUEST)
                    .map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
                let mut input = req
                    .take_input()
                    .map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
                while let Some(stream_result) = input.recv().await {
                    let mut stream =
                        stream_result.map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
                    while let Some(chunk) = stream.recv_data().await {
                        let _ = chunk.map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
                    }
                }
                req.output()
                    .start(false, None)
                    .map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
                req.output()
                    .emit_cbor(&ciborium::Value::Bytes(self.data.clone()))
                    .await
                    .map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
                *self.received.lock().unwrap() = self.data.clone();
                Ok(())
            }
            fn metadata(&self) -> OpMetadata {
                OpMetadata::builder("EmitAndRecordOp2").build()
            }
        }

        let factory = runtime.find_handler("cap:test").unwrap().unwrap();
        let input = test_input_package(&[("media:", b"")]);
        let (output, _out_rx) = test_output_stream();
        invoke_op(&factory, input, output).await.unwrap();
        assert_eq!(
            &*result2.lock().unwrap(),
            b"second",
            "later registration must replace earlier"
        );
        // result1 should NOT have been called
        assert!(
            result1.lock().unwrap().is_empty(),
            "first handler must not be called after replacement"
        );
    }

    // TEST272: Test extract_effective_payload CBOR with multiple arguments selects the correct one
    #[test]
    fn test272_extract_effective_payload_multiple_args() {
        let args = ciborium::Value::Array(vec![
            ciborium::Value::Map(vec![
                (
                    ciborium::Value::Text("media_urn".to_string()),
                    ciborium::Value::Text("media:enc=utf8;other-type".to_string()),
                ),
                (
                    ciborium::Value::Text("value".to_string()),
                    ciborium::Value::Bytes(b"wrong".to_vec()),
                ),
            ]),
            ciborium::Value::Map(vec![
                (
                    ciborium::Value::Text("media_urn".to_string()),
                    ciborium::Value::Text("media:enc=utf8;model-spec".to_string()),
                ),
                (
                    ciborium::Value::Text("value".to_string()),
                    ciborium::Value::Bytes(b"correct".to_vec()),
                ),
            ]),
        ]);
        let mut payload = Vec::new();
        ciborium::into_writer(&args, &mut payload).unwrap();

        let registry = MockRegistry::with_test_caps();
        let cap = registry
            .get(r#"cap:in="media:enc=utf8;model-spec";infer;out=media:"#)
            .unwrap();
        let result = extract_effective_payload(
            &payload,
            Some("application/cbor"),
            cap,
            false, // CBOR mode - tests pass CBOR payloads directly
        )
        .unwrap();

        // NEW REGIME: Handler receives full CBOR array with BOTH arguments
        // Handler must match against in_spec to find main input
        let result_cbor: ciborium::Value = ciborium::from_reader(&result[..]).unwrap();
        let result_array = match result_cbor {
            ciborium::Value::Array(arr) => arr,
            _ => panic!("Expected CBOR array"),
        };

        assert_eq!(
            result_array.len(),
            2,
            "Both arguments present in CBOR array"
        );

        // Find the argument matching in_spec (media:model-spec)
        let in_spec = MediaUrn::from_string("media:enc=utf8;model-spec").unwrap();
        let mut found_value = None;
        for arg in result_array {
            if let ciborium::Value::Map(map) = arg {
                let mut arg_urn_str = None;
                let mut arg_value = None;
                for (k, v) in map {
                    if let ciborium::Value::Text(key) = k {
                        if key == "media_urn" {
                            if let ciborium::Value::Text(s) = v {
                                arg_urn_str = Some(s);
                            }
                        } else if key == "value" {
                            if let ciborium::Value::Bytes(b) = v {
                                arg_value = Some(b);
                            }
                        }
                    }
                }

                // Match against in_spec using is_comparable for discovery
                if let (Some(urn_str), Some(val)) = (arg_urn_str, arg_value) {
                    if let Ok(arg_urn) = MediaUrn::from_string(&urn_str) {
                        if in_spec.is_comparable(&arg_urn) {
                            found_value = Some(val);
                            break;
                        }
                    }
                }
            }
        }

        assert_eq!(
            found_value,
            Some(b"correct".to_vec()),
            "Handler finds correct argument by matching in_spec"
        );
    }

    // TEST273: Test extract_effective_payload with binary data in CBOR value (not just text)
    #[test]
    fn test273_extract_effective_payload_binary_value() {
        let binary_data: Vec<u8> = (0u8..=255).collect();
        let args = ciborium::Value::Array(vec![ciborium::Value::Map(vec![
            (
                ciborium::Value::Text("media_urn".to_string()),
                ciborium::Value::Text("media:document;ext=pdf".to_string()),
            ),
            (
                ciborium::Value::Text("value".to_string()),
                ciborium::Value::Bytes(binary_data.clone()),
            ),
        ])]);
        let mut payload = Vec::new();
        ciborium::into_writer(&args, &mut payload).unwrap();

        let registry = MockRegistry::with_test_caps();
        let cap = registry
            .get(r#"cap:in="media:document;ext=pdf";process;out=media:"#)
            .unwrap();
        let result = extract_effective_payload(
            &payload,
            Some("application/cbor"),
            cap,
            false, // CBOR mode - tests pass CBOR payloads directly
        )
        .unwrap();

        // NEW REGIME: Parse CBOR array and extract value
        let result_cbor: ciborium::Value = ciborium::from_reader(&result[..]).unwrap();
        let result_array = match result_cbor {
            ciborium::Value::Array(arr) => arr,
            _ => panic!("Expected CBOR array"),
        };

        let mut found_value = None;
        for arg in result_array {
            if let ciborium::Value::Map(map) = arg {
                for (k, v) in map {
                    if let ciborium::Value::Text(key) = k {
                        if key == "value" {
                            if let ciborium::Value::Bytes(b) = v {
                                found_value = Some(b);
                            }
                        }
                    }
                }
            }
        }
        assert_eq!(
            found_value,
            Some(binary_data),
            "binary values must roundtrip through CBOR array"
        );
    }

    // TEST336: Single file-path arg with stdin source reads file and passes bytes to handler
    #[tokio::test]
    async fn test336_file_path_reads_file_passes_bytes() {
        use std::sync::{Arc, Mutex};

        // A directory of this test's own: fixed names under the shared temp
        // directory were shared by every copy of this binary running at once.
        let scratch = tempfile::tempdir().unwrap();
        let temp_dir = scratch.path().to_path_buf();
        let test_file = temp_dir.join("test336_input.pdf");
        std::fs::write(&test_file, b"PDF binary content 336").unwrap();

        let cap = create_test_cap(
            "cap:in=\"media:document;ext=pdf\";process;out=media:void",
            "Process PDF",
            "process",
            vec![CapArg::new(
                "media:enc=utf8;file-path", "input",
                true,
                vec![
                    ArgSource::Stdin {
                        stdin: "media:document;ext=pdf".to_string(),
                    },
                    ArgSource::Position { position: 0 },
                ],
            )],
        );

        let manifest = create_test_manifest("TestCartridge", "1.0.0", "Test", vec![cap]);
        let mut runtime = CartridgeRuntime::with_manifest(manifest);

        // Track what handler receives
        let received_payload = Arc::new(Mutex::new(Vec::new()));
        let received_clone = Arc::clone(&received_payload);

        runtime.register_op(
            "cap:in=\"media:document;ext=pdf\";process;out=media:void",
            move || {
                Box::new(ExtractValueOp {
                    received: Arc::clone(&received_clone),
                }) as Box<dyn Op<()>>
            },
        );

        // Simulate CLI invocation: cartridge process /path/to/file.pdf
        let cli_args = vec![test_file.to_string_lossy().to_string()];
        let cap = runtime.manifest.all_caps()[0].clone();
        let raw_payload = runtime.build_payload_from_cli(&cap, &cli_args, &mut || Ok(None)).unwrap();

        // Extract effective payload (simulates what run_cli_mode does)
        // This does file-path auto-conversion: path → bytes
        let payload = extract_effective_payload(
            &raw_payload,
            Some("application/cbor"),
            &cap,
            true, // CLI mode
        )
        .unwrap();

        let factory = runtime.find_handler(&cap.urn_string()).unwrap().unwrap();

        // Simulate CLI mode: parse CBOR args → send as streams → InputPackage
        let input = test_input_package(&[("media:", &payload)]);
        let (output, _out_rx) = test_output_stream();
        invoke_op(&factory, input, output).await.unwrap();

        // Verify handler received file bytes (not file path string)
        let received = received_payload.lock().unwrap();
        assert_eq!(
            &*received, b"PDF binary content 336",
            "Handler receives file bytes after auto-conversion"
        );

        std::fs::remove_file(test_file).ok();
    }

    // TEST337: file-path arg without stdin source passes path as string (no conversion)
    #[test]
    fn test337_file_path_without_stdin_passes_string() {
        // A directory of this test's own: fixed names under the shared temp
        // directory were shared by every copy of this binary running at once.
        let scratch = tempfile::tempdir().unwrap();
        let temp_dir = scratch.path().to_path_buf();
        let test_file = temp_dir.join("test337_input.txt");
        std::fs::write(&test_file, b"content").unwrap();

        let cap = create_test_cap(
            "cap:in=media:void;test;out=media:void",
            "Test",
            "test",
            vec![CapArg::new(
                "media:enc=utf8;file-path", "arg0",
                true,
                vec![ArgSource::Position { position: 0 }], // NO stdin source!
            )],
        );

        let manifest = create_test_manifest("TestCartridge", "1.0.0", "Test", vec![cap]);
        let runtime = CartridgeRuntime::with_manifest(manifest);

        let cli_args = vec![test_file.to_string_lossy().to_string()];
        let cap = runtime.manifest.all_caps()[0].clone();
        let result = runtime
            .extract_arg_value(&cap.args[0], &cli_args, &mut || Ok(None))
            .unwrap();

        // Should get file PATH as string, not file CONTENTS
        let value_str = String::from_utf8(result.0.unwrap()).unwrap();
        assert!(
            value_str.contains("test337_input.txt"),
            "Should receive file path string when no stdin source"
        );

        std::fs::remove_file(test_file).ok();
    }

    // TEST338: file-path arg reads file via --file CLI flag
    #[test]
    fn test338_file_path_via_cli_flag() {
        // A directory of this test's own: fixed names under the shared temp
        // directory were shared by every copy of this binary running at once.
        let scratch = tempfile::tempdir().unwrap();
        let temp_dir = scratch.path().to_path_buf();
        let test_file = temp_dir.join("test338.pdf");
        std::fs::write(&test_file, b"PDF via flag 338").unwrap();

        let cap = create_test_cap(
            "cap:in=\"media:document;ext=pdf\";process;out=media:void",
            "Process",
            "process",
            vec![CapArg::new(
                "media:enc=utf8;file-path", "input",
                true,
                vec![
                    ArgSource::Stdin {
                        stdin: "media:document;ext=pdf".to_string(),
                    },
                    ArgSource::CliFlag {
                        cli_flag: "--file".to_string(),
                    },
                ],
            )],
        );

        let manifest = create_test_manifest("TestCartridge", "1.0.0", "Test", vec![cap.clone()]);
        let runtime = CartridgeRuntime::with_manifest(manifest);

        let cli_args = vec![
            "--file".to_string(),
            test_file.to_string_lossy().to_string(),
        ];
        let file_contents = test_filepath_conversion(&cap, &cli_args, &runtime);

        assert_eq!(
            file_contents, b"PDF via flag 338",
            "Should read file from --file flag"
        );

        std::fs::remove_file(test_file).ok();
    }

    // TEST339: file-path-array reads multiple files with glob pattern
    #[test]
    fn test339_file_path_array_glob_expansion() {
        // A sequence-declared file-path arg (`is_sequence = true`) expands a
        // glob to N files and the runtime delivers them as a CBOR Array of
        // Bytes — one array item per matched file. List-ness comes from the
        // arg declaration, not from any `;list` URN tag.
        let scratch = tempfile::tempdir().unwrap();
        let temp_dir = scratch.path().join("test339");
        std::fs::create_dir_all(&temp_dir).unwrap();

        let file1 = temp_dir.join("doc1.txt");
        let file2 = temp_dir.join("doc2.txt");
        std::fs::write(&file1, b"content1").unwrap();
        std::fs::write(&file2, b"content2").unwrap();

        let mut batch_arg = CapArg::new(
            "media:enc=utf8;file-path", "input",
            true,
            vec![
                ArgSource::Stdin {
                    stdin: "media:".to_string(),
                },
                ArgSource::Position { position: 0 },
            ],
        );
        batch_arg.is_sequence = true;

        let cap = create_test_cap(
            "cap:in=media:;batch;out=media:void",
            "Batch",
            "batch",
            vec![batch_arg],
        );

        let manifest = create_test_manifest("TestCartridge", "1.0.0", "Test", vec![cap.clone()]);
        let runtime = CartridgeRuntime::with_manifest(manifest);

        let pattern = format!("{}/*.txt", temp_dir.display());
        let cli_args = vec![pattern];
        let files_bytes = test_filepath_array_conversion(&cap, &cli_args, &runtime);

        assert_eq!(files_bytes.len(), 2, "Should find 2 files");

        let mut sorted = files_bytes.clone();
        sorted.sort();
        assert_eq!(sorted, vec![b"content1".to_vec(), b"content2".to_vec()]);

        std::fs::remove_dir_all(temp_dir).ok();
    }

    // TEST340: File not found error provides clear message
    #[test]
    fn test340_file_not_found_clear_error() {
        let cap = create_test_cap(
            "cap:in=\"media:document;ext=pdf\";test;out=\"media:void\"",
            "Test",
            "test",
            vec![CapArg::new(
                "media:enc=utf8;file-path", "input",
                true,
                vec![
                    ArgSource::Stdin {
                        stdin: "media:document;ext=pdf".to_string(),
                    },
                    ArgSource::Position { position: 0 },
                ],
            )],
        );

        let manifest = create_test_manifest("TestCartridge", "1.0.0", "Test", vec![cap.clone()]);
        let runtime = CartridgeRuntime::with_manifest(manifest);

        let cli_args = vec!["/nonexistent/file.pdf".to_string()];

        // Build CBOR payload and try conversion - should fail on file read
        let (raw_value, _) = runtime
            .extract_arg_value(&cap.args[0], &cli_args, &mut || Ok(None))
            .unwrap();
        let arg = ciborium::Value::Map(vec![
            (
                ciborium::Value::Text("media_urn".to_string()),
                ciborium::Value::Text("media:enc=utf8;file-path".to_string()),
            ),
            (
                ciborium::Value::Text("value".to_string()),
                ciborium::Value::Bytes(raw_value.unwrap()),
            ),
        ]);
        let args = ciborium::Value::Array(vec![arg]);
        let mut payload = Vec::new();
        ciborium::into_writer(&args, &mut payload).unwrap();

        // extract_effective_payload should fail when trying to read nonexistent file
        let result = extract_effective_payload(&payload, Some("application/cbor"), &cap, true);

        assert!(result.is_err(), "Should fail when file doesn't exist");
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("/nonexistent/file.pdf"),
            "Error should mention file path; got: {}",
            err_msg,
        );
        assert!(
            err_msg.contains("File not found") || err_msg.contains("Failed to read file"),
            "Error should be clear; got: {}",
            err_msg,
        );
    }

    // TEST341: stdin takes precedence over file-path in source order
    #[test]
    fn test341_stdin_precedence_over_file_path() {
        // A directory of this test's own: fixed names under the shared temp
        // directory were shared by every copy of this binary running at once.
        let scratch = tempfile::tempdir().unwrap();
        let temp_dir = scratch.path().to_path_buf();
        let test_file = temp_dir.join("test341_input.txt");
        std::fs::write(&test_file, b"file content").unwrap();

        // Stdin source comes BEFORE position source
        let cap = create_test_cap(
            "cap:in=media:;test;out=media:void",
            "Test",
            "test",
            vec![CapArg::new(
                "media:enc=utf8;file-path", "input",
                true,
                vec![
                    ArgSource::Stdin {
                        stdin: "media:".to_string(),
                    }, // First
                    ArgSource::Position { position: 0 }, // Second
                ],
            )],
        );

        let manifest = create_test_manifest("TestCartridge", "1.0.0", "Test", vec![cap]);
        let runtime = CartridgeRuntime::with_manifest(manifest);

        let cli_args = vec![test_file.to_string_lossy().to_string()];
        let stdin_data = b"stdin content 341";
        let cap = runtime.manifest.all_caps()[0].clone();

        let (result, _) = runtime
            .extract_arg_value(&cap.args[0], &cli_args, &mut || {
                Ok(Some(stdin_data.to_vec()))
            })
            .unwrap();
        let result = result.unwrap();

        // Should get stdin data, not file content (stdin source tried first)
        assert_eq!(
            result, b"stdin content 341",
            "stdin source should take precedence"
        );

        std::fs::remove_file(test_file).ok();
    }

    // TEST342: file-path with position 0 reads first positional arg as file
    #[test]
    fn test342_file_path_position_zero_reads_first_arg() {
        // A directory of this test's own: fixed names under the shared temp
        // directory were shared by every copy of this binary running at once.
        let scratch = tempfile::tempdir().unwrap();
        let temp_dir = scratch.path().to_path_buf();
        let test_file = temp_dir.join("test342.dat");
        std::fs::write(&test_file, b"binary data 342").unwrap();

        let cap = create_test_cap(
            "cap:in=media:;test;out=media:void",
            "Test",
            "test",
            vec![CapArg::new(
                "media:enc=utf8;file-path", "input",
                true,
                vec![
                    ArgSource::Stdin {
                        stdin: "media:".to_string(),
                    },
                    ArgSource::Position { position: 0 },
                ],
            )],
        );

        let manifest = create_test_manifest("TestCartridge", "1.0.0", "Test", vec![cap.clone()]);
        let runtime = CartridgeRuntime::with_manifest(manifest);

        // CLI: cartridge test /path/to/file (position 0 after subcommand)
        let cli_args = vec![test_file.to_string_lossy().to_string()];
        let result = test_filepath_conversion(&cap, &cli_args, &runtime);

        assert_eq!(result, b"binary data 342", "Should read file at position 0");

        std::fs::remove_file(test_file).ok();
    }

    // TEST343: Non-file-path args are not affected by file reading
    #[test]
    fn test343_non_file_path_args_unaffected() {
        // Arg with different media type should NOT trigger file reading
        let cap = create_test_cap(
            "cap:in=\"media:enc=utf8;model-spec\";test;out=media:void",
            "Test",
            "test",
            vec![CapArg::new(
                "media:enc=utf8;model-spec", "input", // NOT file-path
                true,
                vec![
                    ArgSource::Stdin {
                        stdin: "media:enc=utf8;model-spec".to_string(),
                    },
                    ArgSource::Position { position: 0 },
                ],
            )],
        );

        let manifest = create_test_manifest("TestCartridge", "1.0.0", "Test", vec![cap]);
        let runtime = CartridgeRuntime::with_manifest(manifest);

        let cli_args = vec!["mlx-community/Llama-3.2-3B-Instruct-4bit".to_string()];
        let cap = runtime.manifest.all_caps()[0].clone();
        let (result, _) = runtime
            .extract_arg_value(&cap.args[0], &cli_args, &mut || Ok(None))
            .unwrap();
        let result = result.unwrap();

        // Should get the string value, not attempt file read
        let value_str = String::from_utf8(result).unwrap();
        assert_eq!(value_str, "mlx-community/Llama-3.2-3B-Instruct-4bit");
    }

    // TEST6586: file-path-array with nonexistent path fails clearly
    #[test]
    fn test6586_file_path_array_invalid_json_fails() {
        let cap = create_test_cap(
            "cap:in=media:;batch;out=media:void",
            "Test",
            "batch",
            vec![CapArg::new(
                "media:enc=utf8;file-path", "input",
                true,
                vec![
                    ArgSource::Stdin {
                        stdin: "media:".to_string(),
                    },
                    ArgSource::Position { position: 0 },
                ],
            )],
        );

        let manifest = create_test_manifest("TestCartridge", "1.0.0", "Test", vec![cap.clone()]);
        let runtime = CartridgeRuntime::with_manifest(manifest);

        // Pass nonexistent path (without `;json` tag, this is NOT JSON - it's a path/pattern)
        let cli_args = vec!["/nonexistent/path/to/nothing".to_string()];

        // Build CBOR payload and try conversion - should fail on file read
        let (raw_value, _) = runtime
            .extract_arg_value(&cap.args[0], &cli_args, &mut || Ok(None))
            .unwrap();
        let arg = ciborium::Value::Map(vec![
            (
                ciborium::Value::Text("media_urn".to_string()),
                ciborium::Value::Text("media:enc=utf8;file-path".to_string()),
            ),
            (
                ciborium::Value::Text("value".to_string()),
                ciborium::Value::Bytes(raw_value.unwrap()),
            ),
        ]);
        let args = ciborium::Value::Array(vec![arg]);
        let mut payload = Vec::new();
        ciborium::into_writer(&args, &mut payload).unwrap();

        let result = extract_effective_payload(&payload, Some("application/cbor"), &cap, true);

        assert!(result.is_err(), "Should fail when path doesn't exist");
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("/nonexistent/path/to/nothing"),
            "Error should mention the path"
        );
        assert!(
            err.contains("File not found") || err.contains("Failed to read"),
            "Error should be clear about file access failure"
        );
    }

    // TEST6587: file-path-array with literal nonexistent path fails hard
    #[test]
    fn test6587_file_path_array_one_file_missing_fails_hard() {
        // A directory of this test's own: fixed names under the shared temp
        // directory were shared by every copy of this binary running at once.
        let scratch = tempfile::tempdir().unwrap();
        let temp_dir = scratch.path().to_path_buf();
        let missing_path = temp_dir.join("test345_missing.txt");

        let cap = create_test_cap(
            "cap:in=media:;batch;out=media:void",
            "Test",
            "batch",
            vec![CapArg::new(
                "media:enc=utf8;file-path", "input",
                true,
                vec![
                    ArgSource::Stdin {
                        stdin: "media:".to_string(),
                    },
                    ArgSource::Position { position: 0 },
                ],
            )],
        );

        let manifest = create_test_manifest("TestCartridge", "1.0.0", "Test", vec![cap.clone()]);
        let runtime = CartridgeRuntime::with_manifest(manifest);

        // Pass literal path (non-glob) that doesn't exist - should fail
        let cli_args = vec![missing_path.to_string_lossy().to_string()];

        // Build CBOR payload and try conversion - should fail on file read
        let (raw_value, _) = runtime
            .extract_arg_value(&cap.args[0], &cli_args, &mut || Ok(None))
            .unwrap();
        let arg = ciborium::Value::Map(vec![
            (
                ciborium::Value::Text("media_urn".to_string()),
                ciborium::Value::Text("media:enc=utf8;file-path".to_string()),
            ),
            (
                ciborium::Value::Text("value".to_string()),
                ciborium::Value::Bytes(raw_value.unwrap()),
            ),
        ]);
        let args = ciborium::Value::Array(vec![arg]);
        let mut payload = Vec::new();
        ciborium::into_writer(&args, &mut payload).unwrap();

        let result = extract_effective_payload(&payload, Some("application/cbor"), &cap, true);

        assert!(
            result.is_err(),
            "Should fail hard when literal path doesn't exist"
        );
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("test345_missing.txt"),
            "Error should mention the missing file"
        );
        assert!(
            err.contains("File not found") || err.contains("doesn't exist"),
            "Error should be clear about missing file"
        );
    }

    // TEST346: Large file (1MB) reads successfully
    #[test]
    fn test346_large_file_reads_successfully() {
        // A directory of this test's own: fixed names under the shared temp
        // directory were shared by every copy of this binary running at once.
        let scratch = tempfile::tempdir().unwrap();
        let temp_dir = scratch.path().to_path_buf();
        let test_file = temp_dir.join("test346_large.bin");

        // Create 1MB file
        let large_data = vec![42u8; 1_000_000];
        std::fs::write(&test_file, &large_data).unwrap();

        let cap = create_test_cap(
            "cap:in=media:;test;out=media:void",
            "Test",
            "test",
            vec![CapArg::new(
                "media:enc=utf8;file-path", "input",
                true,
                vec![
                    ArgSource::Stdin {
                        stdin: "media:".to_string(),
                    },
                    ArgSource::Position { position: 0 },
                ],
            )],
        );

        let manifest = create_test_manifest("TestCartridge", "1.0.0", "Test", vec![cap.clone()]);
        let runtime = CartridgeRuntime::with_manifest(manifest);

        let cli_args = vec![test_file.to_string_lossy().to_string()];
        let result = test_filepath_conversion(&cap, &cli_args, &runtime);

        assert_eq!(result.len(), 1_000_000, "Should read entire 1MB file");
        assert_eq!(result, large_data, "Content should match exactly");

        std::fs::remove_file(test_file).ok();
    }

    // TEST347: Empty file reads as empty bytes
    #[test]
    fn test347_empty_file_reads_as_empty_bytes() {
        // A directory of this test's own: fixed names under the shared temp
        // directory were shared by every copy of this binary running at once.
        let scratch = tempfile::tempdir().unwrap();
        let temp_dir = scratch.path().to_path_buf();
        let test_file = temp_dir.join("test347_empty.txt");
        std::fs::write(&test_file, b"").unwrap();

        let cap = create_test_cap(
            "cap:in=media:;test;out=media:void",
            "Test",
            "test",
            vec![CapArg::new(
                "media:enc=utf8;file-path", "input",
                true,
                vec![
                    ArgSource::Stdin {
                        stdin: "media:".to_string(),
                    },
                    ArgSource::Position { position: 0 },
                ],
            )],
        );

        let manifest = create_test_manifest("TestCartridge", "1.0.0", "Test", vec![cap.clone()]);
        let runtime = CartridgeRuntime::with_manifest(manifest);

        let cli_args = vec![test_file.to_string_lossy().to_string()];
        let result = test_filepath_conversion(&cap, &cli_args, &runtime);

        assert_eq!(result, b"", "Empty file should produce empty bytes");

        std::fs::remove_file(test_file).ok();
    }

    // TEST348: file-path conversion respects source order
    #[test]
    fn test348_file_path_conversion_respects_source_order() {
        // A directory of this test's own: fixed names under the shared temp
        // directory were shared by every copy of this binary running at once.
        let scratch = tempfile::tempdir().unwrap();
        let temp_dir = scratch.path().to_path_buf();
        let test_file = temp_dir.join("test348.txt");
        std::fs::write(&test_file, b"file content 348").unwrap();

        // Position source BEFORE stdin source
        let cap = create_test_cap(
            "cap:in=media:;test;out=media:void",
            "Test",
            "test",
            vec![CapArg::new(
                "media:enc=utf8;file-path", "input",
                true,
                vec![
                    ArgSource::Position { position: 0 }, // First
                    ArgSource::Stdin {
                        stdin: "media:".to_string(),
                    }, // Second
                ],
            )],
        );

        let manifest = create_test_manifest("TestCartridge", "1.0.0", "Test", vec![cap]);
        let runtime = CartridgeRuntime::with_manifest(manifest);

        let cli_args = vec![test_file.to_string_lossy().to_string()];
        let cap = runtime.manifest.all_caps()[0].clone();

        // Use helper to properly test file-path conversion
        let result = test_filepath_conversion(&cap, &cli_args, &runtime);

        // Position source tried first, so file is read
        assert_eq!(
            result, b"file content 348",
            "Position source tried first, file read"
        );

        std::fs::remove_file(test_file).ok();
    }

    // TEST349: file-path arg with multiple sources tries all in order
    #[test]
    fn test349_file_path_multiple_sources_fallback() {
        // A directory of this test's own: fixed names under the shared temp
        // directory were shared by every copy of this binary running at once.
        let scratch = tempfile::tempdir().unwrap();
        let temp_dir = scratch.path().to_path_buf();
        let test_file = temp_dir.join("test349.txt");
        std::fs::write(&test_file, b"content 349").unwrap();

        // A flag and a position on one argument is refused by RULE7, so the
        // order is shown over the two an argument may hold together.
        let cap = create_test_cap(
            "cap:in=media:;test;out=media:void",
            "Test",
            "test",
            vec![CapArg::new(
                "media:enc=utf8;file-path", "input",
                true,
                vec![
                    ArgSource::CliFlag {
                        cli_flag: "--file".to_string(),
                    }, // First (not provided)
                    ArgSource::Stdin {
                        stdin: "media:".to_string(),
                    }, // Second (provided)
                ],
            )],
        );

        let manifest = create_test_manifest("TestCartridge", "1.0.0", "Test", vec![cap]);
        let runtime = CartridgeRuntime::with_manifest(manifest);
        let cap = runtime.manifest.all_caps()[0].clone();

        // No --file flag: the first source yields nothing and the second is
        // consulted, exactly once.
        let mut asked = 0;
        let (value, from_stdin) = runtime
            .extract_arg_value(&cap.args[0], &[], &mut || {
                asked += 1;
                Ok(Some(b"piped 349".to_vec()))
            })
            .unwrap();
        assert_eq!(value.as_deref(), Some(&b"piped 349"[..]));
        assert!(from_stdin, "the value is reported as coming from stdin");
        assert_eq!(asked, 1);

        // The flag given: the first source wins, stdin is never read, and the
        // path it names is read as the file's bytes.
        let cli_args = vec!["--file".to_string(), test_file.to_string_lossy().to_string()];
        let (value, from_stdin) = runtime
            .extract_arg_value(&cap.args[0], &cli_args, &mut || {
                panic!("stdin must not be read when an earlier source yields a value")
            })
            .unwrap();
        assert_eq!(value, Some(test_file.to_string_lossy().as_bytes().to_vec()));
        assert!(!from_stdin);
        let result = test_filepath_conversion(&cap, &cli_args, &runtime);
        assert_eq!(result, b"content 349", "the flag's path is read as the file");
    }

    // TEST350: Integration test - full CLI mode invocation with file-path
    #[tokio::test]
    async fn test350_full_cli_mode_with_file_path_integration() {
        use std::sync::{Arc, Mutex};

        // A directory of this test's own: fixed names under the shared temp
        // directory were shared by every copy of this binary running at once.
        let scratch = tempfile::tempdir().unwrap();
        let temp_dir = scratch.path().to_path_buf();
        let test_file = temp_dir.join("test350_input.pdf");
        let test_content = b"PDF file content for integration test";
        std::fs::write(&test_file, test_content).unwrap();

        let cap = create_test_cap(
            "cap:in=\"media:document;ext=pdf\";process;out=\"media:enc=utf8;result\"",
            "Process PDF",
            "process",
            vec![CapArg::new(
                "media:enc=utf8;file-path", "input",
                true,
                vec![
                    ArgSource::Stdin {
                        stdin: "media:document;ext=pdf".to_string(),
                    },
                    ArgSource::Position { position: 0 },
                ],
            )],
        );

        let manifest = create_test_manifest("TestCartridge", "1.0.0", "Test", vec![cap]);
        let mut runtime = CartridgeRuntime::with_manifest(manifest);

        // Track what the handler receives
        let received_payload = Arc::new(Mutex::new(Vec::new()));
        let received_clone = Arc::clone(&received_payload);

        runtime.register_op(
            "cap:in=\"media:document;ext=pdf\";process;out=\"media:enc=utf8;result\"",
            move || {
                Box::new(ExtractValueOp {
                    received: Arc::clone(&received_clone),
                }) as Box<dyn Op<()>>
            },
        );

        // Simulate full CLI invocation
        let cli_args = vec![test_file.to_string_lossy().to_string()];
        let cap = runtime.manifest.all_caps()[0].clone();
        let raw_payload = runtime.build_payload_from_cli(&cap, &cli_args, &mut || Ok(None)).unwrap();

        // Extract effective payload (what run_cli_mode does)
        let payload = extract_effective_payload(
            &raw_payload,
            Some("application/cbor"),
            &cap,
            true, // CLI mode
        )
        .unwrap();

        let factory = runtime.find_handler(&cap.urn_string()).unwrap().unwrap();

        let input = test_input_package(&[("media:", &payload)]);
        let (output, _out_rx) = test_output_stream();
        invoke_op(&factory, input, output).await.unwrap();

        // Verify handler received file bytes
        let received = received_payload.lock().unwrap();
        assert_eq!(
            &*received, test_content,
            "Handler receives file bytes after auto-conversion"
        );

        std::fs::remove_file(test_file).ok();
    }

    // TEST6588: sequence-declared file-path arg with empty input array (CBOR
    // mode) passes through as an empty CBOR Array — no implicit expansion,
    // no spurious error. Declaring `is_sequence = true` is what makes the
    // runtime emit an Array shape; URN tags are semantic only.
    #[test]
    fn test6588_file_path_array_empty_array() {
        let mut batch_arg = CapArg::new(
            "media:enc=utf8;file-path", "input",
            false, // Not required
            vec![ArgSource::Stdin {
                stdin: "media:".to_string(),
            }],
        );
        batch_arg.is_sequence = true;

        let cap = create_test_cap(
            "cap:in=media:;batch;out=media:void",
            "Test",
            "batch",
            vec![batch_arg],
        );

        let arg = ciborium::Value::Map(vec![
            (
                ciborium::Value::Text("media_urn".to_string()),
                ciborium::Value::Text("media:enc=utf8;file-path".to_string()),
            ),
            (
                ciborium::Value::Text("value".to_string()),
                ciborium::Value::Array(vec![]),
            ),
        ]);
        let args = ciborium::Value::Array(vec![arg]);
        let mut payload = Vec::new();
        ciborium::into_writer(&args, &mut payload).unwrap();

        let result =
            extract_effective_payload(&payload, Some("application/cbor"), &cap, false).unwrap();

        let result_cbor: ciborium::Value = ciborium::from_reader(&result[..]).unwrap();
        let result_array = match result_cbor {
            ciborium::Value::Array(arr) => arr,
            _ => panic!("Expected CBOR array"),
        };
        let result_map = match &result_array[0] {
            ciborium::Value::Map(m) => m,
            _ => panic!("Expected map"),
        };
        let value_array = result_map
            .iter()
            .find(|(k, _)| matches!(k, ciborium::Value::Text(s) if s == "value"))
            .map(|(_, v)| match v {
                ciborium::Value::Array(arr) => arr,
                _ => panic!("Expected array"),
            })
            .unwrap();

        assert_eq!(
            value_array.len(),
            0,
            "Empty array should produce empty result"
        );
    }

    /// Runs `f` on an OS thread of its own whose effective capabilities lack
    /// CAP_DAC_OVERRIDE and CAP_DAC_READ_SEARCH, so the kernel holds that
    /// thread to every file's mode whoever the process runs as. Root reads and
    /// searches past a file's mode only through those two capabilities;
    /// without them a mode that denies a read denies it to root as it does to
    /// any other user. An ordinary user holds neither, so for it the drop
    /// changes nothing and the denial is the same.
    ///
    /// capset(2) with pid 0 changes only the calling thread, and the thread
    /// ends when `f` returns, so nothing else ever runs on it without the
    /// capabilities.
    #[cfg(target_os = "linux")]
    fn with_file_modes_enforced<T: Send>(f: impl FnOnce() -> T + Send) -> T {
        // The capability ABI of capget(2)/capset(2), version 3: a header
        // naming the thread, then two 32-bit words of each set.
        const LINUX_CAPABILITY_VERSION_3: u32 = 0x2008_0522;
        const CAP_DAC_OVERRIDE: u32 = 1;
        const CAP_DAC_READ_SEARCH: u32 = 2;
        #[repr(C)]
        struct CapUserHeader {
            version: u32,
            pid: i32,
        }
        #[repr(C)]
        #[derive(Clone, Copy, Default)]
        struct CapUserData {
            effective: u32,
            permitted: u32,
            inheritable: u32,
        }

        std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    let mut header = CapUserHeader {
                        version: LINUX_CAPABILITY_VERSION_3,
                        pid: 0,
                    };
                    let mut data = [CapUserData::default(); 2];
                    // SAFETY: header and data are the version-3 layouts the
                    // kernel reads and writes, and outlive both calls.
                    if unsafe { libc::syscall(libc::SYS_capget, &mut header, data.as_mut_ptr()) } != 0 {
                        panic!(
                            "file modes could not be enforced on a thread of this test: capget on this thread: {}",
                            std::io::Error::last_os_error()
                        );
                    }
                    data[0].effective &= !(1 << CAP_DAC_OVERRIDE | 1 << CAP_DAC_READ_SEARCH);
                    // SAFETY: as above.
                    if unsafe { libc::syscall(libc::SYS_capset, &mut header, data.as_ptr()) } != 0 {
                        panic!(
                            "file modes could not be enforced on a thread of this test: capset dropping CAP_DAC_OVERRIDE and CAP_DAC_READ_SEARCH: {}",
                            std::io::Error::last_os_error()
                        );
                    }
                    f()
                })
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
        })
    }

    /// Runs `f` where the kernel holds it to every file's mode. An ordinary
    /// user is always held to them. Root reads a file whatever its mode, and
    /// only Linux lets one thread of a process give that up (see the Linux
    /// `with_file_modes_enforced`), so here a test that needs a mode to deny a
    /// read cannot mean anything as root and is refused rather than passed.
    #[cfg(all(unix, not(target_os = "linux")))]
    fn with_file_modes_enforced<T>(f: impl FnOnce() -> T) -> T {
        // SAFETY: geteuid has no preconditions and cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            panic!(
                "this test cannot mean anything as root on {}: root reads a file whatever its mode; run the suite as an ordinary user",
                std::env::consts::OS
            );
        }
        f()
    }

    // TEST352: file permission denied error is clear (Unix-specific)
    #[test]
    #[cfg(unix)]
    fn test352_file_permission_denied_clear_error() {
        use std::os::unix::fs::PermissionsExt;

        // A directory of this test's own: fixed names under the shared temp
        // directory were shared by every copy of this binary running at once.
        let scratch = tempfile::tempdir().unwrap();
        let temp_dir = scratch.path().to_path_buf();
        let test_file = temp_dir.join("test352_noperm.txt");

        // Clean up any existing file from previous test runs (might have restricted permissions)
        if test_file.exists() {
            if let Ok(metadata) = std::fs::metadata(&test_file) {
                let mut perms = metadata.permissions();
                perms.set_mode(0o644);
                let _ = std::fs::set_permissions(&test_file, perms);
            }
            std::fs::remove_file(&test_file).ok();
        }

        std::fs::write(&test_file, b"content").unwrap();

        // Remove read permissions
        let mut perms = std::fs::metadata(&test_file).unwrap().permissions();
        perms.set_mode(0o000);
        std::fs::set_permissions(&test_file, perms).unwrap();

        let cap = create_test_cap(
            "cap:in=media:;test;out=media:void",
            "Test",
            "test",
            vec![CapArg::new(
                "media:enc=utf8;file-path", "input",
                true,
                vec![
                    ArgSource::Stdin {
                        stdin: "media:".to_string(),
                    },
                    ArgSource::Position { position: 0 },
                ],
            )],
        );

        let manifest = create_test_manifest("TestCartridge", "1.0.0", "Test", vec![cap]);
        let runtime = CartridgeRuntime::with_manifest(manifest);

        let cli_args = vec![test_file.to_string_lossy().to_string()];
        let cap = runtime.manifest.all_caps()[0].clone();

        // Build full CBOR payload and attempt file-path conversion
        let (raw_value, _) = runtime
            .extract_arg_value(&cap.args[0], &cli_args, &mut || Ok(None))
            .unwrap();
        let arg = ciborium::Value::Map(vec![
            (
                ciborium::Value::Text("media_urn".to_string()),
                ciborium::Value::Text("media:enc=utf8;file-path".to_string()),
            ),
            (
                ciborium::Value::Text("value".to_string()),
                ciborium::Value::Bytes(raw_value.unwrap()),
            ),
        ]);
        let args = ciborium::Value::Array(vec![arg]);
        let mut payload = Vec::new();
        ciborium::into_writer(&args, &mut payload).unwrap();

        // Root reads past a file's mode, so the read runs where the mode binds
        // whoever the suite runs as.
        let result = with_file_modes_enforced(|| {
            extract_effective_payload(&payload, Some("application/cbor"), &cap, true)
        });

        assert!(result.is_err(), "Should fail on permission denied");
        let err = result.unwrap_err().to_string();
        let denial = std::io::Error::from_raw_os_error(libc::EACCES).to_string();
        assert!(
            err.contains(&denial),
            "Error should be the read's permission denial ({denial}): {err}"
        );
        assert!(
            err.contains("test352_noperm.txt"),
            "Error should mention the file"
        );

        // Cleanup: restore permissions then delete
        let mut perms = std::fs::metadata(&test_file).unwrap().permissions();
        perms.set_mode(0o644);
        std::fs::set_permissions(&test_file, perms).unwrap();
        std::fs::remove_file(test_file).ok();
    }

    // TEST353: CBOR payload format matches between CLI and CBOR mode
    #[test]
    fn test353_cbor_payload_format_consistency() {
        let cap = create_test_cap(
            "cap:in=\"media:enc=utf8;text\";test;out=\"media:void\"",
            "Test",
            "test",
            vec![CapArg::new(
                "media:enc=utf8;text", "input",
                true,
                vec![
                    ArgSource::Stdin {
                        stdin: "media:enc=utf8;text".to_string(),
                    },
                    ArgSource::Position { position: 0 },
                ],
            )],
        );

        let manifest = create_test_manifest("TestCartridge", "1.0.0", "Test", vec![cap]);
        let runtime = CartridgeRuntime::with_manifest(manifest);

        let cli_args = vec!["test value".to_string()];
        let cap = runtime.manifest.all_caps()[0].clone();
        let payload = runtime.build_payload_from_cli(&cap, &cli_args, &mut || Ok(None)).unwrap();

        // Decode CBOR payload
        let cbor_value: ciborium::Value = ciborium::from_reader(&payload[..]).unwrap();
        let args_array = match cbor_value {
            ciborium::Value::Array(arr) => arr,
            _ => panic!("Expected CBOR array"),
        };

        assert_eq!(args_array.len(), 1, "Should have 1 argument");

        // Verify structure: { media_urn: "...", value: bytes }
        let arg_map = match &args_array[0] {
            ciborium::Value::Map(m) => m,
            _ => panic!("Expected CBOR map"),
        };

        assert_eq!(arg_map.len(), 2, "Argument should have media_urn and value");

        // Check media_urn key
        let media_urn_val = arg_map
            .iter()
            .find(|(k, _)| matches!(k, ciborium::Value::Text(s) if s == "media_urn"))
            .map(|(_, v)| v)
            .expect("Should have media_urn key");

        match media_urn_val {
            ciborium::Value::Text(s) => assert_eq!(s, "media:enc=utf8;text"),
            _ => panic!("media_urn should be text"),
        }

        // Check value key
        let value_val = arg_map
            .iter()
            .find(|(k, _)| matches!(k, ciborium::Value::Text(s) if s == "value"))
            .map(|(_, v)| v)
            .expect("Should have value key");

        match value_val {
            ciborium::Value::Bytes(b) => assert_eq!(b, b"test value"),
            _ => panic!("value should be bytes"),
        }
    }

    // TEST354: Glob pattern with no matches fails hard (NO FALLBACK)
    #[test]
    fn test354_glob_pattern_no_matches_empty_array() {
        // A directory of this test's own: fixed names under the shared temp
        // directory were shared by every copy of this binary running at once.
        let scratch = tempfile::tempdir().unwrap();
        let temp_dir = scratch.path().to_path_buf();

        let cap = create_test_cap(
            "cap:in=media:;batch;out=media:void",
            "Test",
            "batch",
            vec![CapArg::new(
                "media:enc=utf8;file-path", "input",
                true,
                vec![
                    ArgSource::Stdin {
                        stdin: "media:".to_string(),
                    },
                    ArgSource::Position { position: 0 },
                ],
            )],
        );

        let manifest = create_test_manifest("TestCartridge", "1.0.0", "Test", vec![cap.clone()]);
        let runtime = CartridgeRuntime::with_manifest(manifest);

        // Glob pattern that matches nothing - should FAIL HARD (no fallback to empty array)
        let pattern = format!("{}/nonexistent_*.xyz", temp_dir.display());
        let cli_args = vec![pattern]; // NOT JSON - just the pattern

        // Build CBOR payload and try conversion - should fail when glob matches nothing
        let (raw_value, _) = runtime
            .extract_arg_value(&cap.args[0], &cli_args, &mut || Ok(None))
            .unwrap();
        let arg = ciborium::Value::Map(vec![
            (
                ciborium::Value::Text("media_urn".to_string()),
                ciborium::Value::Text("media:enc=utf8;file-path".to_string()),
            ),
            (
                ciborium::Value::Text("value".to_string()),
                ciborium::Value::Bytes(raw_value.unwrap()),
            ),
        ]);
        let args = ciborium::Value::Array(vec![arg]);
        let mut payload = Vec::new();
        ciborium::into_writer(&args, &mut payload).unwrap();

        let result = extract_effective_payload(&payload, Some("application/cbor"), &cap, true);

        assert!(
            result.is_err(),
            "Should fail hard when glob matches nothing - NO FALLBACK"
        );
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("No files matched") || err.contains("nonexistent"),
            "Error should explain glob matched nothing"
        );
    }

    // TEST355: Glob pattern skips directories
    #[test]
    fn test355_glob_pattern_skips_directories() {
        let scratch = tempfile::tempdir().unwrap();
        let temp_dir = scratch.path().join("test355");
        std::fs::create_dir_all(&temp_dir).unwrap();

        let subdir = temp_dir.join("subdir");
        std::fs::create_dir_all(&subdir).unwrap();

        let file1 = temp_dir.join("file1.txt");
        std::fs::write(&file1, b"content1").unwrap();

        let mut batch_arg = CapArg::new(
            "media:enc=utf8;file-path", "input",
            true,
            vec![
                ArgSource::Stdin {
                    stdin: "media:".to_string(),
                },
                ArgSource::Position { position: 0 },
            ],
        );
        batch_arg.is_sequence = true;

        let cap = create_test_cap(
            "cap:in=media:;batch;out=media:void",
            "Test",
            "batch",
            vec![batch_arg],
        );

        let manifest = create_test_manifest("TestCartridge", "1.0.0", "Test", vec![cap]);
        let runtime = CartridgeRuntime::with_manifest(manifest);

        // Glob that matches both file and directory
        let pattern = format!("{}/*", temp_dir.display());
        let cli_args = vec![pattern]; // NOT JSON - just the glob pattern
        let cap = runtime.manifest.all_caps()[0].clone();

        // Use helper to test file-path array conversion
        let files_array = test_filepath_array_conversion(&cap, &cli_args, &runtime);

        // Should only include the file, not the directory
        assert_eq!(
            files_array.len(),
            1,
            "Should only include files, not directories"
        );
        assert_eq!(files_array[0], b"content1");

        std::fs::remove_dir_all(temp_dir).ok();
    }

    // TEST356: Multiple glob patterns combined
    #[test]
    fn test356_multiple_glob_patterns_combined() {
        let scratch = tempfile::tempdir().unwrap();
        let temp_dir = scratch.path().join("test356");
        std::fs::create_dir_all(&temp_dir).unwrap();

        let file1 = temp_dir.join("doc.txt");
        let file2 = temp_dir.join("data.json");
        std::fs::write(&file1, b"text").unwrap();
        std::fs::write(&file2, b"json").unwrap();

        let mut batch_arg = CapArg::new(
            "media:enc=utf8;file-path", "input",
            true,
            vec![
                ArgSource::Stdin {
                    stdin: "media:".to_string(),
                },
                ArgSource::Position { position: 0 },
            ],
        );
        batch_arg.is_sequence = true;

        let cap = create_test_cap(
            "cap:in=media:;batch;out=media:void",
            "Test",
            "batch",
            vec![batch_arg],
        );

        let manifest = create_test_manifest("TestCartridge", "1.0.0", "Test", vec![cap]);
        let runtime = CartridgeRuntime::with_manifest(manifest);

        // Multiple patterns as CBOR Array (CBOR mode)
        let pattern1 = format!("{}/*.txt", temp_dir.display());
        let pattern2 = format!("{}/*.json", temp_dir.display());

        // Build CBOR payload with Array of patterns
        let arg = ciborium::Value::Map(vec![
            (
                ciborium::Value::Text("media_urn".to_string()),
                ciborium::Value::Text("media:enc=utf8;file-path".to_string()),
            ),
            (
                ciborium::Value::Text("value".to_string()),
                ciborium::Value::Array(vec![
                    ciborium::Value::Text(pattern1),
                    ciborium::Value::Text(pattern2),
                ]),
            ),
        ]);
        let args = ciborium::Value::Array(vec![arg]);
        let mut payload = Vec::new();
        ciborium::into_writer(&args, &mut payload).unwrap();

        let cap = runtime.manifest.all_caps()[0].clone();

        // Do file-path conversion with is_cli_mode=false (CBOR mode allows Arrays)
        let result =
            extract_effective_payload(&payload, Some("application/cbor"), &cap, false).unwrap();

        // Decode and verify both files found
        let result_cbor: ciborium::Value = ciborium::from_reader(&result[..]).unwrap();
        let result_array = match result_cbor {
            ciborium::Value::Array(arr) => arr,
            _ => panic!("Expected CBOR array"),
        };
        let result_map = match &result_array[0] {
            ciborium::Value::Map(m) => m,
            _ => panic!("Expected map"),
        };
        let files_array = result_map
            .iter()
            .find(|(k, _)| matches!(k, ciborium::Value::Text(s) if s == "value"))
            .map(|(_, v)| match v {
                ciborium::Value::Array(arr) => arr,
                _ => panic!("Expected array"),
            })
            .unwrap();

        assert_eq!(
            files_array.len(),
            2,
            "Should find both files from different patterns"
        );

        // Collect contents (order may vary)
        let mut contents = Vec::new();
        for val in files_array {
            match val {
                ciborium::Value::Bytes(b) => contents.push(b.as_slice()),
                _ => panic!("Expected bytes"),
            }
        }
        contents.sort();
        assert_eq!(contents, vec![b"json" as &[u8], b"text" as &[u8]]);

        std::fs::remove_dir_all(temp_dir).ok();
    }

    // TEST357: Symlinks are followed when reading files
    #[test]
    #[cfg(unix)]
    fn test357_symlinks_followed() {
        use std::os::unix::fs as unix_fs;

        let scratch = tempfile::tempdir().unwrap();
        let temp_dir = scratch.path().join("test357");
        // Clean up from previous test runs
        std::fs::remove_dir_all(&temp_dir).ok();
        std::fs::create_dir_all(&temp_dir).unwrap();

        let real_file = temp_dir.join("real.txt");
        let link_file = temp_dir.join("link.txt");
        std::fs::write(&real_file, b"real content").unwrap();
        unix_fs::symlink(&real_file, &link_file).unwrap();

        let cap = create_test_cap(
            "cap:in=media:;test;out=media:void",
            "Test",
            "test",
            vec![CapArg::new(
                "media:enc=utf8;file-path", "input",
                true,
                vec![
                    ArgSource::Stdin {
                        stdin: "media:".to_string(),
                    },
                    ArgSource::Position { position: 0 },
                ],
            )],
        );

        let manifest = create_test_manifest("TestCartridge", "1.0.0", "Test", vec![cap]);
        let runtime = CartridgeRuntime::with_manifest(manifest);

        let cli_args = vec![link_file.to_string_lossy().to_string()];
        let cap = runtime.manifest.all_caps()[0].clone();

        // Use helper to test file-path conversion
        let result = test_filepath_conversion(&cap, &cli_args, &runtime);

        assert_eq!(
            result, b"real content",
            "Should follow symlink and read real file"
        );

        std::fs::remove_dir_all(temp_dir).ok();
    }

    // TEST358: Binary file with non-UTF8 data reads correctly
    #[test]
    fn test358_binary_file_non_utf8() {
        // A directory of this test's own: fixed names under the shared temp
        // directory were shared by every copy of this binary running at once.
        let scratch = tempfile::tempdir().unwrap();
        let temp_dir = scratch.path().to_path_buf();
        let test_file = temp_dir.join("test358.bin");

        // Binary data that's not valid UTF-8
        let binary_data = vec![0xFF, 0xFE, 0x00, 0x01, 0x80, 0x7F, 0xAB, 0xCD];
        std::fs::write(&test_file, &binary_data).unwrap();

        let cap = create_test_cap(
            "cap:in=media:;test;out=media:void",
            "Test",
            "test",
            vec![CapArg::new(
                "media:enc=utf8;file-path", "input",
                true,
                vec![
                    ArgSource::Stdin {
                        stdin: "media:".to_string(),
                    },
                    ArgSource::Position { position: 0 },
                ],
            )],
        );

        let manifest = create_test_manifest("TestCartridge", "1.0.0", "Test", vec![cap.clone()]);
        let runtime = CartridgeRuntime::with_manifest(manifest);

        let cli_args = vec![test_file.to_string_lossy().to_string()];
        let result = test_filepath_conversion(&cap, &cli_args, &runtime);

        assert_eq!(result, binary_data, "Binary data should read correctly");

        std::fs::remove_file(test_file).ok();
    }

    // TEST359: Invalid glob pattern fails with clear error
    #[test]
    fn test359_invalid_glob_pattern_fails() {
        let cap = create_test_cap(
            "cap:in=media:;batch;out=media:void",
            "Test",
            "batch",
            vec![CapArg::new(
                "media:enc=utf8;file-path", "input",
                true,
                vec![
                    ArgSource::Stdin {
                        stdin: "media:".to_string(),
                    },
                    ArgSource::Position { position: 0 },
                ],
            )],
        );

        let manifest = create_test_manifest("TestCartridge", "1.0.0", "Test", vec![cap]);
        let runtime = CartridgeRuntime::with_manifest(manifest);

        // Invalid glob pattern (unclosed bracket)
        let pattern = "[invalid";

        // Build CBOR payload with invalid pattern
        let arg = ciborium::Value::Map(vec![
            (
                ciborium::Value::Text("media_urn".to_string()),
                ciborium::Value::Text("media:enc=utf8;file-path".to_string()),
            ),
            (
                ciborium::Value::Text("value".to_string()),
                ciborium::Value::Text(pattern.to_string()),
            ),
        ]);
        let args = ciborium::Value::Array(vec![arg]);
        let mut payload = Vec::new();
        ciborium::into_writer(&args, &mut payload).unwrap();

        let cap = runtime.manifest.all_caps()[0].clone();

        // Try file-path conversion with invalid glob - should fail
        let result = extract_effective_payload(&payload, Some("application/cbor"), &cap, true);

        assert!(result.is_err(), "Should fail on invalid glob pattern");
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("Invalid glob pattern") || err.contains("Pattern"),
            "Error should mention invalid glob"
        );
    }

    // TEST360: Extract effective payload handles file-path data correctly
    #[test]
    fn test360_extract_effective_payload_with_file_data() {
        // A directory of this test's own: fixed names under the shared temp
        // directory were shared by every copy of this binary running at once.
        let scratch = tempfile::tempdir().unwrap();
        let temp_dir = scratch.path().to_path_buf();
        let test_file = temp_dir.join("test360.pdf");
        let pdf_content = b"PDF content for extraction test";
        std::fs::write(&test_file, pdf_content).unwrap();

        let cap = create_test_cap(
            "cap:in=\"media:document;ext=pdf\";process;out=media:void",
            "Process",
            "process",
            vec![CapArg::new(
                "media:enc=utf8;file-path", "input",
                true,
                vec![
                    ArgSource::Stdin {
                        stdin: "media:document;ext=pdf".to_string(),
                    },
                    ArgSource::Position { position: 0 },
                ],
            )],
        );

        let manifest = create_test_manifest("TestCartridge", "1.0.0", "Test", vec![cap]);
        let runtime = CartridgeRuntime::with_manifest(manifest);

        let cli_args = vec![test_file.to_string_lossy().to_string()];
        let cap = runtime.manifest.all_caps()[0].clone();

        // Build CBOR payload (what build_payload_from_cli does)
        let raw_payload = runtime.build_payload_from_cli(&cap, &cli_args, &mut || Ok(None)).unwrap();

        // Extract effective payload (what run_cli_mode does)
        // This does file-path auto-conversion and returns full CBOR array
        let effective = extract_effective_payload(
            &raw_payload,
            Some("application/cbor"),
            &cap,
            true, // CLI mode
        )
        .unwrap();

        // NEW REGIME: Parse CBOR array and extract file bytes
        let result_cbor: ciborium::Value = ciborium::from_reader(&effective[..]).unwrap();
        let result_array = match result_cbor {
            ciborium::Value::Array(arr) => arr,
            _ => panic!("Expected CBOR array"),
        };

        // Extract value from argument matching in_spec
        let in_spec = MediaUrn::from_string("media:document;ext=pdf").unwrap();
        let mut found_value = None;
        for arg in result_array {
            if let ciborium::Value::Map(map) = arg {
                let mut arg_urn_str = None;
                let mut arg_value = None;
                for (k, v) in map {
                    if let ciborium::Value::Text(key) = k {
                        if key == "media_urn" {
                            if let ciborium::Value::Text(s) = v {
                                arg_urn_str = Some(s);
                            }
                        } else if key == "value" {
                            if let ciborium::Value::Bytes(b) = v {
                                arg_value = Some(b);
                            }
                        }
                    }
                }

                if let (Some(urn_str), Some(val)) = (arg_urn_str, arg_value) {
                    if let Ok(arg_urn) = MediaUrn::from_string(&urn_str) {
                        let matches = arg_urn.satisfies(&in_spec);
                        if matches {
                            found_value = Some(val);
                            break;
                        }
                    }
                }
            }
        }

        assert_eq!(
            found_value,
            Some(pdf_content.to_vec()),
            "File-path auto-converted to bytes"
        );

        std::fs::remove_file(test_file).ok();
    }

    // TEST361: CLI mode with file path - pass file path as command-line argument
    #[test]
    fn test361_cli_mode_file_path() {
        // A directory of this test's own: fixed names under the shared temp
        // directory were shared by every copy of this binary running at once.
        let scratch = tempfile::tempdir().unwrap();
        let temp_dir = scratch.path().to_path_buf();
        let test_file = temp_dir.join("test361.pdf");
        let pdf_content = b"PDF content for CLI file path test";
        std::fs::write(&test_file, pdf_content).unwrap();

        let cap = create_test_cap(
            "cap:in=\"media:document;ext=pdf\";process;out=media:void",
            "Process",
            "process",
            vec![CapArg::new(
                MEDIA_FILE_PATH, "input",
                true,
                vec![
                    ArgSource::Stdin {
                        stdin: "media:document;ext=pdf".to_string(),
                    },
                    ArgSource::Position { position: 0 },
                ],
            )],
        );

        let manifest = create_test_manifest("TestCartridge", "1.0.0", "Test", vec![cap]);
        let runtime = CartridgeRuntime::with_manifest(manifest);

        // CLI mode: pass file path as positional argument
        let cli_args = vec![test_file.to_string_lossy().to_string()];
        let cap = runtime.manifest.all_caps()[0].clone();
        let payload = runtime.build_payload_from_cli(&cap, &cli_args, &mut || Ok(None)).unwrap();

        // Verify payload is CBOR array with file-path argument
        let cbor_val: ciborium::Value = ciborium::from_reader(&payload[..]).unwrap();
        assert!(
            matches!(cbor_val, ciborium::Value::Array(_)),
            "CLI mode produces CBOR array"
        );

        std::fs::remove_file(test_file).ok();
    }

    // TEST362: CLI mode with binary piped in - pipe binary data via stdin
    //
    // This test simulates real-world conditions:
    // - Pure binary data piped to stdin (NOT CBOR)
    // - CLI mode detected (command arg present)
    // - Cap accepts stdin source
    // - Binary is chunked on-the-fly and accumulated
    // - Handler receives complete CBOR payload
    #[test]
    fn test362_cli_mode_piped_binary() {
        use std::io::Cursor;

        // Simulate large binary being piped (1MB PDF)
        let pdf_content = vec![0xAB; 1_000_000];

        // Create cap that accepts stdin
        let cap = create_test_cap(
            "cap:in=\"media:document;ext=pdf\";process;out=media:void",
            "Process",
            "process",
            vec![CapArg::new(
                "media:document;ext=pdf", "input",
                true,
                vec![ArgSource::Stdin {
                    stdin: "media:document;ext=pdf".to_string(),
                }],
            )],
        );

        let manifest = create_test_manifest("TestCartridge", "1.0.0", "Test", vec![cap.clone()]);
        let runtime = CartridgeRuntime::with_manifest(manifest);

        // Mock stdin with Cursor (simulates piped binary)
        let mock_stdin = Cursor::new(pdf_content.clone());

        // Build payload from streaming reader (what CLI piped mode does)
        let payload = runtime
            .build_payload_from_streaming_reader(&cap, mock_stdin, Limits::default().max_chunk)
            .unwrap();

        // Verify payload is CBOR array with correct structure
        let cbor_val: ciborium::Value = ciborium::from_reader(&payload[..]).unwrap();
        match cbor_val {
            ciborium::Value::Array(arr) => {
                assert_eq!(arr.len(), 1, "CBOR array has one argument");

                if let ciborium::Value::Map(map) = &arr[0] {
                    let mut media_urn = None;
                    let mut value = None;

                    for (k, v) in map {
                        if let ciborium::Value::Text(key) = k {
                            match key.as_str() {
                                "media_urn" => {
                                    if let ciborium::Value::Text(s) = v {
                                        media_urn = Some(s.clone());
                                    }
                                }
                                "value" => {
                                    if let ciborium::Value::Bytes(b) = v {
                                        value = Some(b.clone());
                                    }
                                }
                                _ => {}
                            }
                        }
                    }

                    assert_eq!(
                        media_urn,
                        Some("media:document;ext=pdf".to_string()),
                        "Media URN matches cap in_spec"
                    );
                    assert_eq!(value, Some(pdf_content), "Binary content preserved exactly");
                } else {
                    panic!("Expected Map in CBOR array");
                }
            }
            _ => panic!("Expected CBOR Array"),
        }
    }

    // TEST363: CBOR mode with chunked content - send file content streaming as chunks
    #[tokio::test]
    async fn test363_cbor_mode_chunked_content() {
        use std::sync::{Arc, Mutex};

        let pdf_content = vec![0xAA; 10000]; // 10KB of data
        let received = Arc::new(Mutex::new(Vec::new()));
        let received_clone = Arc::clone(&received);

        let cap = create_test_cap(
            "cap:in=\"media:document;ext=pdf\";process;out=media:void",
            "Process",
            "process",
            vec![CapArg::new(
                "media:document;ext=pdf", "input",
                true,
                vec![ArgSource::Stdin {
                    stdin: "media:document;ext=pdf".to_string(),
                }],
            )],
        );

        let manifest = create_test_manifest("TestCartridge", "1.0.0", "Test", vec![cap.clone()]);
        let mut runtime = CartridgeRuntime::with_manifest(manifest);
        runtime.register_op(&cap.urn_string(), move || {
            Box::new(ExtractValueOp {
                received: Arc::clone(&received_clone),
            }) as Box<dyn Op<()>>
        });

        // Build CBOR payload with pdf_content
        let mut payload_bytes = Vec::new();
        let cbor_args = ciborium::Value::Array(vec![ciborium::Value::Map(vec![
            (
                ciborium::Value::Text("media_urn".to_string()),
                ciborium::Value::Text("media:document;ext=pdf".to_string()),
            ),
            (
                ciborium::Value::Text("value".to_string()),
                ciborium::Value::Bytes(pdf_content.clone()),
            ),
        ])]);
        ciborium::into_writer(&cbor_args, &mut payload_bytes).unwrap();

        let factory = runtime.find_handler(&cap.urn_string()).unwrap().unwrap();

        // Send payload as InputPackage
        let input = test_input_package(&[("media:", &payload_bytes)]);
        let (output, _out_rx) = test_output_stream();
        invoke_op(&factory, input, output).await.unwrap();

        assert_eq!(
            *received.lock().unwrap(),
            pdf_content,
            "Handler receives chunked content"
        );
    }

    // TEST364: CBOR mode with file path - send file path in CBOR arguments (auto-conversion)
    #[test]
    fn test364_cbor_mode_file_path() {
        // A directory of this test's own: fixed names under the shared temp
        // directory were shared by every copy of this binary running at once.
        let scratch = tempfile::tempdir().unwrap();
        let temp_dir = scratch.path().to_path_buf();
        let test_file = temp_dir.join("test364.pdf");
        let pdf_content = b"PDF content for CBOR file path test";
        std::fs::write(&test_file, pdf_content).unwrap();

        let cap = create_test_cap(
            "cap:in=\"media:document;ext=pdf\";process;out=media:void",
            "Process",
            "process",
            vec![CapArg::new(
                MEDIA_FILE_PATH, "input",
                true,
                vec![ArgSource::Stdin {
                    stdin: "media:document;ext=pdf".to_string(),
                }],
            )],
        );

        // Build CBOR arguments with file-path URN
        let args = vec![CapArgumentValue::new(
            MEDIA_FILE_PATH.to_string(),
            test_file.to_string_lossy().as_bytes().to_vec(),
        )];
        let mut payload = Vec::new();
        let cbor_args: Vec<ciborium::Value> = args
            .iter()
            .map(|arg| {
                ciborium::Value::Map(vec![
                    (
                        ciborium::Value::Text("media_urn".to_string()),
                        ciborium::Value::Text(arg.media_urn.clone()),
                    ),
                    (
                        ciborium::Value::Text("value".to_string()),
                        ciborium::Value::Bytes(arg.value.clone()),
                    ),
                ])
            })
            .collect();
        ciborium::into_writer(&ciborium::Value::Array(cbor_args), &mut payload).unwrap();

        // Extract effective payload (triggers file-path auto-conversion)
        let effective = extract_effective_payload(
            &payload,
            Some("application/cbor"),
            &cap,
            false, // CBOR mode
        )
        .unwrap();

        // Verify the result is modified CBOR with PDF bytes (not file path)
        let result: ciborium::Value = ciborium::from_reader(&effective[..]).unwrap();
        if let ciborium::Value::Array(arr) = result {
            if let ciborium::Value::Map(map) = &arr[0] {
                let mut media_urn = None;
                let mut value = None;
                for (k, v) in map {
                    if let ciborium::Value::Text(key) = k {
                        match key.as_str() {
                            "media_urn" => {
                                if let ciborium::Value::Text(s) = v {
                                    media_urn = Some(s);
                                }
                            }
                            "value" => {
                                if let ciborium::Value::Bytes(b) = v {
                                    value = Some(b);
                                }
                            }
                            _ => {}
                        }
                    }
                }
                assert_eq!(
                    media_urn,
                    Some(&"media:document;ext=pdf".to_string()),
                    "URN converted to expected input"
                );
                assert_eq!(
                    value,
                    Some(&pdf_content.to_vec()),
                    "File auto-converted to bytes"
                );
            }
        }

        std::fs::remove_file(test_file).ok();
    }

    // TEST1121: CBOR Array of file-paths in CBOR mode (validates new Array support)
    #[test]
    fn test1121_cbor_array_file_paths_in_cbor_mode() {
        let scratch = tempfile::tempdir().unwrap();
        let temp_dir = scratch.path().join("test361");
        std::fs::create_dir_all(&temp_dir).unwrap();

        // Create three test files
        let file1 = temp_dir.join("file1.txt");
        let file2 = temp_dir.join("file2.txt");
        let file3 = temp_dir.join("file3.txt");
        std::fs::write(&file1, b"content1").unwrap();
        std::fs::write(&file2, b"content2").unwrap();
        std::fs::write(&file3, b"content3").unwrap();

        let mut batch_arg = CapArg::new(
            "media:enc=utf8;file-path", "input",
            true,
            vec![ArgSource::Stdin {
                stdin: "media:".to_string(),
            }],
        );
        batch_arg.is_sequence = true;

        let cap = create_test_cap(
            "cap:in=media:;batch;out=media:void",
            "Test",
            "batch",
            vec![batch_arg],
        );

        // Build CBOR payload with Array of file paths (CBOR mode only)
        let arg = ciborium::Value::Map(vec![
            (
                ciborium::Value::Text("media_urn".to_string()),
                ciborium::Value::Text("media:enc=utf8;file-path".to_string()),
            ),
            (
                ciborium::Value::Text("value".to_string()),
                ciborium::Value::Array(vec![
                    ciborium::Value::Text(file1.to_string_lossy().to_string()),
                    ciborium::Value::Text(file2.to_string_lossy().to_string()),
                    ciborium::Value::Text(file3.to_string_lossy().to_string()),
                ]),
            ),
        ]);
        let args = ciborium::Value::Array(vec![arg]);
        let mut payload = Vec::new();
        ciborium::into_writer(&args, &mut payload).unwrap();

        // Do file-path conversion with is_cli_mode=false (CBOR mode allows Arrays)
        let result =
            extract_effective_payload(&payload, Some("application/cbor"), &cap, false).unwrap();

        // Decode and verify all three files read
        let result_cbor: ciborium::Value = ciborium::from_reader(&result[..]).unwrap();
        let result_array = match result_cbor {
            ciborium::Value::Array(arr) => arr,
            _ => panic!("Expected CBOR array"),
        };
        let result_map = match &result_array[0] {
            ciborium::Value::Map(m) => m,
            _ => panic!("Expected map"),
        };
        let files_array = result_map
            .iter()
            .find(|(k, _)| matches!(k, ciborium::Value::Text(s) if s == "value"))
            .map(|(_, v)| match v {
                ciborium::Value::Array(arr) => arr,
                _ => panic!("Expected array"),
            })
            .unwrap();

        // Verify all three files were read
        assert_eq!(
            files_array.len(),
            3,
            "Should read all three files from CBOR Array"
        );

        // Verify contents
        let mut contents = Vec::new();
        for val in files_array {
            match val {
                ciborium::Value::Bytes(b) => contents.push(b.clone()),
                _ => panic!("Expected bytes"),
            }
        }
        contents.sort();
        assert_eq!(
            contents,
            vec![
                b"content1".to_vec(),
                b"content2".to_vec(),
                b"content3".to_vec()
            ]
        );

        // Verify media_urn was converted
        let media_urn = result_map
            .iter()
            .find(|(k, _)| matches!(k, ciborium::Value::Text(s) if s == "media_urn"))
            .map(|(_, v)| match v {
                ciborium::Value::Text(s) => s,
                _ => panic!("Expected text"),
            })
            .unwrap();
        assert_eq!(
            media_urn, "media:",
            "media_urn should be converted to stdin source"
        );

        std::fs::remove_dir_all(temp_dir).ok();
    }

    // TEST395: Small payload (< max_chunk) produces correct CBOR arguments
    #[test]
    fn test395_build_payload_small() {
        use std::io::Cursor;

        let cap = create_test_cap(
            "cap:in=media:;process;out=media:void",
            "Process",
            "process",
            vec![],
        );

        let runtime = CartridgeRuntime::new(VALID_MANIFEST.as_bytes());
        let data = b"small payload";
        let reader = Cursor::new(data.to_vec());

        let payload = runtime
            .build_payload_from_streaming_reader(&cap, reader, Limits::default().max_chunk)
            .unwrap();

        // Verify CBOR structure
        let cbor_val: ciborium::Value = ciborium::from_reader(&payload[..]).unwrap();
        match cbor_val {
            ciborium::Value::Array(arr) => {
                assert_eq!(arr.len(), 1, "Should have one argument");
                match &arr[0] {
                    ciborium::Value::Map(map) => {
                        let value = map
                            .iter()
                            .find(|(k, _)| matches!(k, ciborium::Value::Text(s) if s == "value"))
                            .map(|(_, v)| v)
                            .unwrap();
                        match value {
                            ciborium::Value::Bytes(b) => {
                                assert_eq!(b, &data.to_vec(), "Payload bytes should match");
                            }
                            _ => panic!("Expected Bytes"),
                        }
                    }
                    _ => panic!("Expected Map"),
                }
            }
            _ => panic!("Expected Array"),
        }
    }

    // TEST396: Large payload (> max_chunk) accumulates across chunks correctly
    #[test]
    fn test396_build_payload_large() {
        use std::io::Cursor;

        let cap = create_test_cap(
            "cap:in=media:;process;out=media:void",
            "Process",
            "process",
            vec![],
        );

        let runtime = CartridgeRuntime::new(VALID_MANIFEST.as_bytes());
        // Use small max_chunk to force multi-chunk
        let data: Vec<u8> = (0..1000).map(|i| (i % 256) as u8).collect();
        let reader = Cursor::new(data.clone());

        let payload = runtime
            .build_payload_from_streaming_reader(&cap, reader, 100)
            .unwrap();

        let cbor_val: ciborium::Value = ciborium::from_reader(&payload[..]).unwrap();
        let arr = match cbor_val {
            ciborium::Value::Array(a) => a,
            _ => panic!("Expected Array"),
        };
        let map = match &arr[0] {
            ciborium::Value::Map(m) => m,
            _ => panic!("Expected Map"),
        };
        let value = map
            .iter()
            .find(|(k, _)| matches!(k, ciborium::Value::Text(s) if s == "value"))
            .map(|(_, v)| v)
            .unwrap();
        match value {
            ciborium::Value::Bytes(b) => {
                assert_eq!(b.len(), 1000, "All bytes should be accumulated");
                assert_eq!(b, &data, "Data should match exactly");
            }
            _ => panic!("Expected Bytes"),
        }
    }

    // TEST397: Empty reader produces valid empty CBOR arguments
    #[test]
    fn test397_build_payload_empty() {
        use std::io::Cursor;

        let cap = create_test_cap(
            "cap:in=media:;process;out=media:void",
            "Process",
            "process",
            vec![],
        );

        let runtime = CartridgeRuntime::new(VALID_MANIFEST.as_bytes());
        let reader = Cursor::new(Vec::<u8>::new());

        let payload = runtime
            .build_payload_from_streaming_reader(&cap, reader, Limits::default().max_chunk)
            .unwrap();

        let cbor_val: ciborium::Value = ciborium::from_reader(&payload[..]).unwrap();
        let arr = match cbor_val {
            ciborium::Value::Array(a) => a,
            _ => panic!("Expected Array"),
        };
        let map = match &arr[0] {
            ciborium::Value::Map(m) => m,
            _ => panic!("Expected Map"),
        };
        let value = map
            .iter()
            .find(|(k, _)| matches!(k, ciborium::Value::Text(s) if s == "value"))
            .map(|(_, v)| v)
            .unwrap();
        match value {
            ciborium::Value::Bytes(b) => {
                assert!(b.is_empty(), "Empty reader should produce empty bytes");
            }
            _ => panic!("Expected Bytes"),
        }
    }

    // TEST398: IO error from reader propagates as RuntimeError::Io
    #[test]
    fn test398_build_payload_io_error() {
        struct ErrorReader;
        impl std::io::Read for ErrorReader {
            fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "simulated read error",
                ))
            }
        }

        let cap = create_test_cap(
            "cap:in=media:;process;out=media:void",
            "Process",
            "process",
            vec![],
        );

        let runtime = CartridgeRuntime::new(VALID_MANIFEST.as_bytes());
        let result = runtime.build_payload_from_streaming_reader(
            &cap,
            ErrorReader,
            Limits::default().max_chunk,
        );

        assert!(result.is_err(), "IO error should propagate");
        match result {
            Err(RuntimeError::Io(e)) => {
                assert_eq!(e.kind(), std::io::ErrorKind::BrokenPipe);
            }
            Err(e) => panic!("Expected RuntimeError::Io, got: {:?}", e),
            Ok(_) => panic!("Expected error"),
        }
    }

    // TEST478: CartridgeRuntime auto-registers identity and discard handlers on construction
    #[test]
    fn test478_auto_registers_identity_handler() {
        let runtime = CartridgeRuntime::new(VALID_MANIFEST.as_bytes());

        // Identity handler must be registered at exact CAP_IDENTITY URN
        assert!(
            runtime.find_handler(CAP_IDENTITY).unwrap().is_some(),
            "CartridgeRuntime must auto-register identity handler"
        );

        // Discard handler must be registered at exact CAP_DISCARD URN
        assert!(
            runtime.find_handler(CAP_DISCARD).unwrap().is_some(),
            "CartridgeRuntime must auto-register discard handler"
        );

        // Standard handlers must NOT match arbitrary specific requests
        // (request is pattern, registered cap is instance — broad caps don't satisfy specific patterns)
        assert!(
            runtime
                .find_handler("cap:in=\"media:void\";nonexistent;out=\"media:void\"")
                .unwrap()
                .is_none(),
            "Standard handlers must not catch arbitrary specific requests"
        );
    }

    // TEST1282: AdapterSelectionOp is auto-registered by CartridgeRuntime
    #[test]
    fn test1282_adapter_selection_auto_registered() {
        let runtime = CartridgeRuntime::new(VALID_MANIFEST.as_bytes());

        assert!(
            runtime.find_handler(CAP_ADAPTER_SELECTION).unwrap().is_some(),
            "CartridgeRuntime must auto-register adapter selection handler"
        );
    }

    // TEST1283: Custom adapter selection Op overrides the default
    #[test]
    fn test1283_adapter_selection_custom_override() {
        let mut runtime = CartridgeRuntime::new(VALID_MANIFEST.as_bytes());

        // Verify default is registered
        assert!(runtime.find_handler(CAP_ADAPTER_SELECTION).unwrap().is_some());

        // Override with custom handler
        #[derive(Default)]
        struct CustomAdapterOp;
        #[async_trait]
        impl Op<()> for CustomAdapterOp {
            async fn perform(&self, _dry: &mut DryContext, _wet: &mut WetContext) -> OpResult<()> {
                Ok(())
            }
            fn metadata(&self) -> OpMetadata {
                OpMetadata::builder("CustomAdapterOp").build()
            }
        }

        runtime.register_op_type::<CustomAdapterOp>(CAP_ADAPTER_SELECTION);

        // Must still find a handler (the custom one)
        assert!(
            runtime.find_handler(CAP_ADAPTER_SELECTION).unwrap().is_some(),
            "Custom adapter selection handler must be findable after override"
        );
    }

    // TEST479: Custom identity Op overrides auto-registered default
    #[test]
    fn test479_custom_identity_overrides_default() {
        /// Op that always fails (to verify it's the custom handler that gets called)
        #[derive(Default)]
        struct FailOp;
        #[async_trait]
        impl Op<()> for FailOp {
            async fn perform(&self, _dry: &mut DryContext, _wet: &mut WetContext) -> OpResult<()> {
                Err(OpError::ExecutionFailed("custom identity".to_string()))
            }
            fn metadata(&self) -> OpMetadata {
                OpMetadata::builder("FailOp").build()
            }
        }

        let mut runtime = CartridgeRuntime::new(VALID_MANIFEST.as_bytes());

        // Auto-registered identity handler must exist
        assert!(
            runtime.find_handler(CAP_IDENTITY).unwrap().is_some(),
            "Auto-registered identity must exist before override"
        );

        // Count handlers before override
        let handlers_before = runtime.handlers.len();

        // Override identity with a custom Op
        runtime.register_op_type::<FailOp>(CAP_IDENTITY);

        // Handler count must not change (an equivalent registration replaces, doesn't add)
        assert_eq!(
            runtime.handlers.len(),
            handlers_before,
            "Overriding identity must replace, not add a new entry"
        );

        // The handler at CAP_IDENTITY must still be findable
        assert!(
            runtime.find_handler(CAP_IDENTITY).unwrap().is_some(),
            "Identity handler must be findable after override"
        );

        // Also verify discard was NOT affected by the override
        assert!(
            runtime.find_handler(CAP_DISCARD).unwrap().is_some(),
            "Discard handler must still be present after overriding identity"
        );
    }

    // TEST6757: Of handlers that rank alike for a request, the first registered serves, in
    // every runtime; an equivalent registration replaces, and an unparsable one is refused
    #[test]
    fn test6757_handler_ties_go_to_first_registered() {
        let noop = || -> Box<dyn Op<()>> { Box::new(EmitBytesOp { data: Vec::new() }) };
        let x = CapUrn::from_string("cap:op;x=a").unwrap().to_string();
        let y = CapUrn::from_string("cap:op;y=b").unwrap().to_string();

        for (first, second) in [(&x, &y), (&y, &x)] {
            for _ in 0..64 {
                let mut runtime = CartridgeRuntime::with_manifest(defined_caps(&[first, second]));
                runtime.register_op(first, noop);
                runtime.register_op(second, noop);
                let (pattern, _) = runtime
                    .find_handler_with_pattern("cap:op")
                    .unwrap()
                    .expect("both handlers serve cap:op");
                assert_eq!(
                    &pattern, first,
                    "the first registered of two alike handlers must serve"
                );
            }
        }

        let mut runtime = CartridgeRuntime::new(TEST_MANIFEST.as_bytes());
        let before = runtime.handlers.len();
        runtime.register_op("cap:op;x=a", noop);
        runtime.register_op("cap:x=a;op", noop);
        assert_eq!(
            runtime.handlers.len(),
            before + 1,
            "two spellings of one cap must be one entry"
        );

        let refused = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            runtime.register_op("cap:op;x=", noop)
        }));
        assert!(refused.is_err(), "an unparsable cap must be refused when registered");

        assert!(
            runtime.find_handler_with_pattern("op;x=a").is_err(),
            "an unparsable request must be reported, not read as no handler"
        );
    }

    // =========================================================================
    // Stream Abstractions Tests (InputStream, InputPackage, OutputStream, PeerCall)
    // =========================================================================

    use ciborium::Value;
    use std::sync::Arc;
    use tokio::sync::mpsc::unbounded_channel;

    // Helper: Create test InputStream from chunks (using tokio channels)
    fn create_test_input_stream(
        media_urn: &str,
        chunks: Vec<Result<Value, StreamError>>,
    ) -> InputStream {
        let (tx, rx) = unbounded_channel();
        for chunk in chunks {
            match chunk {
                Ok(value) => tx.send(Ok((value, None))).unwrap(),
                Err(e) => tx.send(Err(e)).unwrap(),
            }
        }
        drop(tx); // Close channel
        InputStream {
            media_urn: media_urn.to_string(),
            stream_meta: None,
            rx: InputRx::Unbounded(rx),
            unbounded: false,
            grants: None,
        }
    }

    // TEST529: InputStream recv yields chunks in order
    #[tokio::test]
    async fn test529_input_stream_recv_order() {
        let chunks = vec![
            Ok(Value::Bytes(b"chunk1".to_vec())),
            Ok(Value::Bytes(b"chunk2".to_vec())),
            Ok(Value::Bytes(b"chunk3".to_vec())),
        ];
        let mut stream = create_test_input_stream("media:test", chunks);

        let mut collected = Vec::new();
        while let Some(item) = stream.recv_data().await {
            collected.push(item);
        }
        assert_eq!(collected.len(), 3);
        assert_eq!(
            collected[0].as_ref().unwrap(),
            &Value::Bytes(b"chunk1".to_vec())
        );
        assert_eq!(
            collected[1].as_ref().unwrap(),
            &Value::Bytes(b"chunk2".to_vec())
        );
        assert_eq!(
            collected[2].as_ref().unwrap(),
            &Value::Bytes(b"chunk3".to_vec())
        );
    }

    // TEST530: InputStream::collect_bytes concatenates byte chunks
    #[tokio::test]
    async fn test530_input_stream_collect_bytes() {
        let chunks = vec![
            Ok(Value::Bytes(b"hello".to_vec())),
            Ok(Value::Bytes(b" ".to_vec())),
            Ok(Value::Bytes(b"world".to_vec())),
        ];
        let stream = create_test_input_stream("media:", chunks);

        let result = stream.collect_bytes().await.expect("collect must succeed");
        assert_eq!(result, b"hello world");
    }

    // TEST531: InputStream::collect_bytes handles text chunks
    #[tokio::test]
    async fn test531_input_stream_collect_bytes_text() {
        let chunks = vec![
            Ok(Value::Text("hello".to_string())),
            Ok(Value::Text(" world".to_string())),
        ];
        let stream = create_test_input_stream("media:text", chunks);

        let result = stream.collect_bytes().await.expect("collect must succeed");
        assert_eq!(result, b"hello world");
    }

    // TEST532: InputStream empty stream produces empty bytes
    #[tokio::test]
    async fn test532_input_stream_empty() {
        let chunks = vec![];
        let stream = create_test_input_stream("media:void", chunks);

        let result = stream
            .collect_bytes()
            .await
            .expect("empty stream must succeed");
        assert_eq!(result, b"");
    }

    // TEST533: InputStream propagates errors
    #[tokio::test]
    async fn test533_input_stream_error_propagation() {
        let chunks = vec![
            Ok(Value::Bytes(b"data".to_vec())),
            Err(StreamError::Protocol("test error".to_string())),
        ];
        let stream = create_test_input_stream("media:test", chunks);

        let result = stream.collect_bytes().await;
        assert!(result.is_err(), "error must propagate");

        if let Err(StreamError::Protocol(msg)) = result {
            assert_eq!(msg, "test error");
        } else {
            panic!("expected Protocol error");
        }
    }

    // TEST534: InputStream::media_urn returns correct URN
    #[test]
    fn test534_input_stream_media_urn() {
        let chunks = vec![Ok(Value::Bytes(b"data".to_vec()))];
        let stream = create_test_input_stream("media:image;format=png", chunks);

        assert_eq!(stream.media_urn(), "media:image;format=png");
    }

    // TEST535: InputPackage recv yields streams
    #[tokio::test]
    async fn test535_input_package_iteration() {
        let (tx, rx) = unbounded_channel();

        // Send 3 streams
        for i in 0..3 {
            let (stream_tx, stream_rx) = unbounded_channel();
            stream_tx
                .send(Ok((
                    Value::Bytes(format!("stream{}", i).into_bytes()),
                    None,
                )))
                .unwrap();
            drop(stream_tx);

            tx.send(Ok(InputStream {
                media_urn: format!("media:stream{}", i),
                stream_meta: None,
                rx: InputRx::Unbounded(stream_rx),
                unbounded: false,
                grants: None,
            }))
            .unwrap();
        }
        drop(tx);

        let mut package = InputPackage {
            rx,
            _demux_handle: None,
        };

        let mut streams = Vec::new();
        while let Some(result) = package.recv().await {
            streams.push(result);
        }
        assert_eq!(streams.len(), 3, "must yield 3 streams");

        for (i, result) in streams.iter().enumerate() {
            assert!(result.is_ok(), "stream {} must be Ok", i);
            let stream = result.as_ref().unwrap();
            assert_eq!(stream.media_urn(), format!("media:stream{}", i));
        }
    }

    // TEST536: InputPackage::collect_all_bytes aggregates all streams
    #[tokio::test]
    async fn test536_input_package_collect_all_bytes() {
        let (tx, rx) = unbounded_channel();

        // Stream 1: "hello"
        let (s1_tx, s1_rx) = unbounded_channel();
        s1_tx
            .send(Ok((Value::Bytes(b"hello".to_vec()), None)))
            .unwrap();
        drop(s1_tx);
        tx.send(Ok(InputStream {
            media_urn: "media:s1".to_string(),
            stream_meta: None,
            rx: InputRx::Unbounded(s1_rx),
            unbounded: false,
            grants: None,
        }))
        .unwrap();

        // Stream 2: " world"
        let (s2_tx, s2_rx) = unbounded_channel();
        s2_tx
            .send(Ok((Value::Bytes(b" world".to_vec()), None)))
            .unwrap();
        drop(s2_tx);
        tx.send(Ok(InputStream {
            media_urn: "media:s2".to_string(),
            stream_meta: None,
            rx: InputRx::Unbounded(s2_rx),
            unbounded: false,
            grants: None,
        }))
        .unwrap();

        drop(tx);

        let package = InputPackage {
            rx,
            _demux_handle: None,
        };

        let all_bytes = package.collect_all_bytes().await.expect("must succeed");
        assert_eq!(all_bytes, b"hello world");
    }

    // TEST537: InputPackage empty package produces empty bytes
    #[tokio::test]
    async fn test537_input_package_empty() {
        let (tx, rx) = unbounded_channel();
        drop(tx); // No streams

        let package = InputPackage {
            rx,
            _demux_handle: None,
        };

        let all_bytes = package
            .collect_all_bytes()
            .await
            .expect("empty package must succeed");
        assert_eq!(all_bytes, b"");
    }

    // TEST538: InputPackage propagates stream errors
    #[tokio::test]
    async fn test538_input_package_error_propagation() {
        let (tx, rx) = unbounded_channel();

        // Good stream
        let (s1_tx, s1_rx) = unbounded_channel();
        s1_tx
            .send(Ok((Value::Bytes(b"data".to_vec()), None)))
            .unwrap();
        drop(s1_tx);
        tx.send(Ok(InputStream {
            media_urn: "media:good".to_string(),
            stream_meta: None,
            rx: InputRx::Unbounded(s1_rx),
            unbounded: false,
            grants: None,
        }))
        .unwrap();

        // Error stream
        let (s2_tx, s2_rx) = unbounded_channel();
        s2_tx
            .send(Err(StreamError::Protocol("stream error".to_string())))
            .unwrap();
        drop(s2_tx);
        tx.send(Ok(InputStream {
            media_urn: "media:bad".to_string(),
            stream_meta: None,
            rx: InputRx::Unbounded(s2_rx),
            unbounded: false,
            grants: None,
        }))
        .unwrap();

        drop(tx);

        let package = InputPackage {
            rx,
            _demux_handle: None,
        };

        let result = package.collect_all_bytes().await;
        assert!(result.is_err(), "error must propagate from bad stream");
    }

    // Mock FrameSender for testing OutputStream
    struct MockFrameSender {
        frames: Arc<Mutex<Vec<Frame>>>,
    }

    impl MockFrameSender {
        fn new() -> (Self, Arc<Mutex<Vec<Frame>>>) {
            let frames = Arc::new(Mutex::new(Vec::new()));
            let sender = Self {
                frames: Arc::clone(&frames),
            };
            (sender, frames)
        }
    }

    impl FrameSender for MockFrameSender {
        fn send(&self, frame: &Frame) -> Result<(), RuntimeError> {
            self.frames.lock().unwrap().push(frame.clone());
            Ok(())
        }
    }

    const SERIES: &str = "media:enc=utf8;series";
    const FIT: &str = "media:enc=utf8;fmt=json;record;regression";
    const RESIDUALS: &str = "media:enc=utf8;fmt=json;list;record;residual";
    const NOTE: &str = "media:enc=utf8;note";
    const REJECTED: &str = "media:enc=utf8;rejected";

    /// A cap with four outputs: the main one, a required sequence, an optional
    /// one, and an optional one that carries the input's type unchanged.
    fn regress_cap() -> Cap {
        use crate::cap::definition::CapOutput;
        let urn = CapUrn::from_string(&format!(r#"cap:in="{SERIES}";regress;out="{FIT}""#)).unwrap();
        let mut cap = Cap::new(urn, "Regress".to_string(), vec!["regress".to_string()]);
        cap.add_arg(CapArg::new(
            SERIES, "series",
            true,
            vec![ArgSource::Stdin { stdin: SERIES.to_string() }],
        ));
        // The main output is not the first declared: it is found by its URN.
        let mut residuals = CapOutput::new(RESIDUALS, "residuals", "Residuals");
        residuals.is_sequence = true;
        cap.add_output(residuals);
        cap.add_output(CapOutput::new(FIT, "fit", "The fit"));
        cap.add_output(CapOutput::new(NOTE, "note", "A note").optional(true));
        cap.add_output(CapOutput::new(REJECTED, "rejected", "Rejected input").optional(true).carrying_input());
        crate::cap::validation::validate_cap_definition(&cap).expect("the fixture is a valid definition");
        cap
    }

    /// The outputs of `cap_urn`, served with the definition the runtime
    /// serves it with for `manifest`, on streams that record every frame they
    /// send.
    fn recorded_outputs(
        cap_urn: &str,
        manifest: &CapManifest,
    ) -> (ResponseOutputs, Arc<Mutex<Vec<Frame>>>) {
        let (sender, frames) = MockFrameSender::new();
        let sender: Arc<dyn FrameSender> = Arc::new(sender);
        let rid = MessageId::new_uuid();
        let definition = definition_for(manifest, &CapUrn::from_string(cap_urn).unwrap())
            .unwrap_or_else(|| panic!("'{cap_urn}' has a definition to be served with"));
        let outputs = ResponseOutputs::for_cap(cap_urn, &definition, &implementation_name(manifest), |label| {
            OutputStream::new(
                Arc::clone(&sender),
                uuid::Uuid::new_v4().to_string(),
                label,
                rid.clone(),
                None,
                Limits::default().max_chunk,
            )
        })
        .expect("the cap's outputs");
        (outputs, frames)
    }

    /// A manifest whose one cap besides identity is `cap_urn`: see
    /// [`defined_caps`].
    fn defined(cap_urn: &str) -> CapManifest {
        defined_caps(&[cap_urn])
    }

    /// A manifest whose caps besides identity are `cap_urns`, each taking its
    /// `in=` and declaring its `out=` as one required value (no output when
    /// `out=` is void).
    fn defined_caps(cap_urns: &[&str]) -> CapManifest {
        let void = MediaUrn::from_string(crate::urn::media_urn::MEDIA_VOID).unwrap();
        let caps = cap_urns
            .iter()
            .enumerate()
            .map(|(i, cap_urn)| {
                let urn = CapUrn::from_string(cap_urn).unwrap();
                let (input, out) = (urn.in_spec().to_string(), urn.out_spec().to_string());
                let mut cap = Cap::new(urn, format!("Defined {i}"), vec![format!("defined-{i}")]);
                if !MediaUrn::from_string(&input).unwrap().is_equivalent(&void) {
                    cap.add_arg(CapArg::new(&input, "input", true, vec![ArgSource::Stdin { stdin: input.clone() }]));
                }
                if !MediaUrn::from_string(&out).unwrap().is_equivalent(&void) {
                    cap.add_output(crate::cap::definition::CapOutput::new(&out, "output", "What it makes"));
                }
                cap
            })
            .collect();
        create_test_manifest("Defined", "1.0.0", "Test", caps)
    }

    /// (output named, media label, is_sequence, stream id) of every STREAM_START sent.
    fn starts(frames: &Arc<Mutex<Vec<Frame>>>) -> Vec<(Option<String>, String, Option<bool>, String)> {
        frames
            .lock()
            .unwrap()
            .iter()
            .filter(|f| f.frame_type == FrameType::StreamStart)
            .map(|f| {
                (
                    f.output.clone(),
                    f.media_urn.clone().unwrap_or_default(),
                    f.is_sequence,
                    f.stream_id.clone().unwrap_or_default(),
                )
            })
            .collect()
    }

    // TEST12719: a request answers on every output its cap declares. Each has a
    // stream of its own, carrying the label of what it holds: the main output
    // the label the cap's effect derives, another output its own URN, and one
    // that carries the input the cap's declared input. The main output's
    // stream names no output — it is the cap's answer — and every other stream
    // names the output it is. An output is found by its media URN as a tagged
    // URN; one the cap does not declare is UnknownOutput.
    #[tokio::test]
    async fn test12719_a_request_answers_on_every_declared_output() {
        let cap = regress_cap();
        let manifest = create_test_manifest("Regress", "1.0.0", "Test", vec![cap.clone()]);
        let (outputs, frames) = recorded_outputs(&cap.urn_string(), &manifest);
        let (input_tx, input_rx) = crossbeam_channel::unbounded();
        drop(input_tx);
        let req = Request::with_outputs(
            demux_multi_stream(input_rx, None, None, None),
            outputs,
            Arc::new(NoPeerInvoker),
            full_network(),
        );

        // The main output is the one whose URN is `out=`, wherever it is declared.
        assert!(std::ptr::eq(req.output(), req.output_for(FIT).unwrap()));
        assert!(std::ptr::eq(req.output(), req.output_for("media:regression;record;fmt=json;enc=utf8").unwrap()));
        // Another output, with its tags in another order, is the same stream.
        let residuals = req.output_for(RESIDUALS).unwrap();
        assert!(std::ptr::eq(residuals, req.output_for("media:residual;record;list;fmt=json;enc=utf8").unwrap()));
        assert!(!std::ptr::eq(residuals, req.output()));

        for (urn, sequence) in [(FIT, false), (RESIDUALS, true), (NOTE, false), (REJECTED, false)] {
            let stream = req.output_for(urn).unwrap();
            assert!(!stream.is_started());
            stream.start(sequence, None).unwrap();
            assert!(stream.is_started());
            stream.close().await.unwrap();
        }
        let sent = starts(&frames);
        let named = |urn: &str| {
            sent.iter()
                .find(|(output, ..)| output.as_deref() == Some(urn))
                .unwrap_or_else(|| panic!("no STREAM_START names {urn}: {sent:?}"))
                .clone()
        };
        assert_eq!(sent.len(), 4);
        // Exactly one stream names no output: the main one.
        let unnamed: Vec<_> = sent.iter().filter(|(output, ..)| output.is_none()).collect();
        assert_eq!(unnamed.len(), 1, "{sent:?}");
        assert_eq!(unnamed[0].1, FIT, "the main output carries the label the effect derives");
        assert!(sent.iter().all(|(output, ..)| output.as_deref() != Some(FIT)), "the main output is not named: {sent:?}");
        assert_eq!(named(RESIDUALS).1, RESIDUALS, "another output carries its own URN");
        assert_eq!(named(NOTE).1, NOTE);
        assert_eq!(named(REJECTED).1, SERIES, "an output that carries the input is labelled with it");
        let mut ids: Vec<String> = sent.iter().map(|(.., id)| id.clone()).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), 4, "each output has a stream of its own");

        // What the cap does not declare is not an output of it — a tag short
        // or a tag more is another URN.
        for unknown in ["media:enc=utf8", "media:enc=utf8;fmt=json;record", "media:enc=utf8;note;extra", "not a urn"] {
            match req.output_for(unknown) {
                Err(RuntimeError::UnknownOutput { cap_urn, output }) => {
                    assert_eq!(cap_urn, cap.urn_string());
                    assert_eq!(output, unknown);
                }
                other => panic!("{unknown}: expected UnknownOutput, got {:?}", other.map(|_| ())),
            }
        }

        // A request made from a bare stream has the one output that stream
        // is, and nothing is known of the cap it is for.
        let (sender, _frames) = MockFrameSender::new();
        let bare = OutputStream::new(
            Arc::new(sender),
            "bare".to_string(),
            "media:".to_string(),
            MessageId::new_uuid(),
            None,
            Limits::default().max_chunk,
        );
        let (input_tx, input_rx) = crossbeam_channel::unbounded();
        drop(input_tx);
        let lone = Request::new(demux_multi_stream(input_rx, None, None, None), bare, Arc::new(NoPeerInvoker), full_network());
        assert!(std::ptr::eq(lone.output(), lone.output_for("media:").unwrap()));
        match lone.output_for("media:integer") {
            Err(RuntimeError::UnknownOutput { cap_urn, output }) => {
                assert_eq!((cap_urn.as_str(), output.as_str()), ("", "media:integer"));
            }
            other => panic!("expected UnknownOutput, got {:?}", other.map(|_| ())),
        }
    }

    /// The message a refused label carries.
    fn refused_label(result: Result<(), RuntimeError>) -> String {
        match result {
            Err(RuntimeError::Handler(message)) => message,
            other => panic!("expected the label to be refused, got {other:?}"),
        }
    }

    // TEST7273: a handler may state what an output gave, inside what the
    // output declares, before its stream starts. A declared cap's main output
    // takes a label inside its declared out=, read complete, and its
    // STREAM_START carries it; another output takes one inside its own URN,
    // read complete.
    // A label outside the output, one stated after the stream started, one on
    // the main output of an effect=none cap and one on an output that carries
    // the input are each refused, naming the stream's default label and the
    // label stated.
    #[tokio::test]
    async fn test7273_a_handler_states_what_an_output_gave_inside_what_it_declares() {
        let declared_out = MediaUrn::from_string("media:enc=utf8;fmt=json;?list;?record").unwrap();
        let save = format!(r#"cap:in="media:enc=utf8;fmt=json;!ext";save;out="{declared_out}""#);
        let list_of_records = MediaUrn::from_string("media:enc=utf8;fmt=json;list;record").unwrap();
        let yaml = MediaUrn::from_string("media:enc=utf8;fmt=yaml").unwrap();

        // Inside the declared output: the stream opens with the stated label.
        let (outputs, frames) = recorded_outputs(&save, &defined(&save));
        outputs.main().label(&list_of_records).unwrap();
        outputs.main().start(false, None).unwrap();
        assert_eq!(starts(&frames)[0].1, list_of_records.to_string());
        // Once the stream has started, its label is said.
        let after = refused_label(outputs.main().label(&list_of_records));
        assert!(after.contains("before the stream starts"), "{after}");
        assert!(after.contains(&list_of_records.to_string()), "{after}");

        // Unstated, the stream opens with its default: the declared output.
        let (outputs, frames) = recorded_outputs(&save, &defined(&save));
        outputs.main().start(false, None).unwrap();
        assert_eq!(starts(&frames)[0].1, declared_out.to_string());

        // Outside the declared output: refused, naming both, and nothing sent.
        let (outputs, frames) = recorded_outputs(&save, &defined(&save));
        let outside = refused_label(outputs.main().label(&yaml));
        assert!(outside.contains(&yaml.to_string()) && outside.contains(&declared_out.to_string()), "{outside}");
        // A tag the declared output does not say, read complete, is outside it.
        let more = MediaUrn::from_string("media:enc=utf8;fmt=json;record;table").unwrap();
        refused_label(outputs.main().label(&more));
        outputs.main().start(false, None).unwrap();
        assert_eq!(starts(&frames)[0].1, declared_out.to_string(), "a refused label is not kept");

        // The main output of an effect=none cap is what it was sent.
        let tidy = r#"cap:effect=none;in="media:enc=utf8;fmt=json";tidy;out="media:enc=utf8;fmt=json""#;
        let (outputs, _) = recorded_outputs(tidy, &defined(tidy));
        let fixed = refused_label(outputs.main().label(&list_of_records));
        assert!(fixed.contains("fixed by its input"), "{fixed}");
        assert!(fixed.contains(&list_of_records.to_string()) && fixed.contains("media:enc=utf8;fmt=json"), "{fixed}");

        // Another output: inside its own URN read complete it is stated, a
        // tag the URN does not say is outside it, and an output that carries
        // the input takes none.
        let cap = regress_cap();
        let manifest = create_test_manifest("Regress", "1.0.0", "Test", vec![cap.clone()]);
        let (outputs, frames) = recorded_outputs(&cap.urn_string(), &manifest);
        let note_urn = MediaUrn::from_string("media:note;enc=utf8").unwrap();
        let short_note = MediaUrn::from_string("media:enc=utf8;note;short").unwrap();
        let note = outputs.stream_for(NOTE).unwrap();
        let more = refused_label(note.label(&short_note));
        assert!(more.contains(NOTE) && more.contains(&short_note.to_string()), "{more}");
        note.label(&note_urn).unwrap();
        note.start(false, None).unwrap();
        let sent = starts(&frames);
        assert_eq!(sent[0].0.as_deref(), Some(NOTE));
        assert_eq!(sent[0].1, note_urn.to_string());
        let outside_note = refused_label(outputs.stream_for(RESIDUALS).unwrap().label(&short_note));
        assert!(outside_note.contains(RESIDUALS) && outside_note.contains(&short_note.to_string()), "{outside_note}");
        let series = MediaUrn::from_string(SERIES).unwrap();
        let carried = refused_label(outputs.stream_for(REJECTED).unwrap().label(&series));
        assert!(carried.contains("fixed by its input"), "{carried}");
    }

    // TEST7371: a label a handler states for an output other than the main
    // one is held to that output read complete: an output does not give what
    // it does not mention. An output declared `media:enc=utf8;fmt=json`
    // refuses `media:enc=utf8;fmt=json;record`, naming both, and takes
    // `media:enc=utf8;fmt=json`; one declared `media:enc=utf8;fmt=json;?record`
    // takes both.
    #[tokio::test]
    async fn test7371_another_outputs_stated_label_is_inside_it_read_complete() {
        use crate::cap::definition::CapOutput;
        let json = MediaUrn::from_string("media:enc=utf8;fmt=json").unwrap();
        let record = MediaUrn::from_string("media:enc=utf8;fmt=json;record").unwrap();
        let summarize = |data: &str| {
            let urn = CapUrn::from_string(r#"cap:in="media:enc=utf8";summarize;out="media:enc=utf8;summary""#).unwrap();
            let mut cap = Cap::new(urn, "Summarize".to_string(), vec!["summarize".to_string()]);
            cap.add_arg(CapArg::new(
                "media:enc=utf8", "input",
                true,
                vec![ArgSource::Stdin { stdin: "media:enc=utf8".to_string() }],
            ));
            cap.add_output(CapOutput::new("media:enc=utf8;summary", "summary", "The summary"));
            cap.add_output(CapOutput::new(data, "data", "What it read"));
            crate::cap::validation::validate_cap_definition(&cap).expect("the fixture is a valid definition");
            let manifest = create_test_manifest("Summarize", "1.0.0", "Test", vec![cap.clone()]);
            recorded_outputs(&cap.urn_string(), &manifest)
        };

        let (outputs, frames) = summarize("media:enc=utf8;fmt=json");
        let data = outputs.stream_for("media:enc=utf8;fmt=json").unwrap();
        let refused = refused_label(data.label(&record));
        assert!(refused.contains(&record.to_string()) && refused.contains("media:enc=utf8;fmt=json'"), "{refused}");
        data.label(&json).unwrap();
        data.start(false, None).unwrap();
        assert_eq!(starts(&frames)[0].1, json.to_string());

        for stated in [&record, &json] {
            let (outputs, frames) = summarize("media:enc=utf8;fmt=json;?record");
            let data = outputs.stream_for("media:enc=utf8;fmt=json;?record").unwrap();
            data.label(stated).unwrap();
            data.start(false, None).unwrap();
            assert_eq!(starts(&frames)[0].1, stated.to_string());
        }
    }

    /// A handler whose peer call ended with `refusal`, which it cannot go
    /// on without: it returns the peer's error as it came.
    struct ForwardingOp {
        refusal: StreamError,
    }

    #[async_trait]
    impl Op<()> for ForwardingOp {
        async fn perform(&self, _dry: &mut DryContext, _wet: &mut WetContext) -> OpResult<()> {
            Err(RuntimeError::Stream(self.refusal.clone()).into())
        }
        fn metadata(&self) -> OpMetadata {
            OpMetadata::builder("ForwardingOp").build()
        }
    }

    // TEST7204: a handler that cannot go on without its peer's answer, and
    // returns the peer's error as it came, ends its request with the peer's
    // ERR — its code, class, message and hint — across the op boundary, not
    // a HANDLER_ERROR of its own. A peer refused for a cartridge that is not
    // installed thus names the command that installs it.
    #[tokio::test]
    async fn test7204_a_forwarded_peer_error_ends_the_request_as_the_peers_err() {
        let refusal = StreamError::RemoteError {
            code: "CARTRIDGE_INSTALL_FAILED".to_string(),
            class: crate::failure::AttributionClass::Environment,
            message: "ggufcartridge provides the inference cap and is not installed, and installing it failed"
                .to_string(),
            arg_urn: None,
            hint: Some("capdag cartridge install ggufcartridge".to_string()),
        };
        let (tx, rx) = crossbeam_channel::unbounded();
        drop(tx);
        let error = dispatch_op(
            Box::new(ForwardingOp { refusal }),
            demux_multi_stream(rx, None, None, None),
            ResponseOutputs::undeclared(OutputStream::discarding()),
            Arc::new(NoPeerInvoker),
            full_network(),
        )
        .await
        .expect_err("the handler failed");

        let frame = handler_err_frame(&MessageId::new_uuid(), &error);
        assert_eq!(frame.error_code(), Some("CARTRIDGE_INSTALL_FAILED"));
        assert_eq!(frame.attribution_class(), Ok(crate::failure::AttributionClass::Environment));
        assert_eq!(
            frame.error_message(),
            Some("ggufcartridge provides the inference cap and is not installed, and installing it failed")
        );
        assert_eq!(frame.error_hint(), Ok(Some("capdag cartridge install ggufcartridge")));
        assert_eq!(frame.attribution_arg_urn(), Ok(None));
    }

    /// An op that writes two residual rows and nothing else, or fails.
    struct ResidualsOnlyOp {
        fail: bool,
    }

    #[async_trait]
    impl Op<()> for ResidualsOnlyOp {
        async fn perform(&self, _dry: &mut DryContext, wet: &mut WetContext) -> OpResult<()> {
            let req: Arc<Request> = wet
                .get_required(WET_KEY_REQUEST)
                .map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
            let residuals = req
                .output_for(RESIDUALS)
                .map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
            residuals
                .start(true, None)
                .map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
            for row in [1, 2] {
                residuals
                    .emit_list_item(&ciborium::Value::Integer(row.into()), None)
                    .await
                    .map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
            }
            if self.fail {
                return Err(OpError::ExecutionFailed("no fit".to_string()));
            }
            Ok(())
        }
        fn metadata(&self) -> OpMetadata {
            OpMetadata::builder("ResidualsOnlyOp").build()
        }
    }

    /// An op that writes one value on its main output and nothing else.
    struct MainOnlyOp;

    #[async_trait]
    impl Op<()> for MainOnlyOp {
        async fn perform(&self, _dry: &mut DryContext, wet: &mut WetContext) -> OpResult<()> {
            let req: Arc<Request> = wet
                .get_required(WET_KEY_REQUEST)
                .map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
            let main = req.output();
            main.start(false, None).map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
            main.emit_cbor(&ciborium::Value::Text("{}".to_string()))
                .await
                .map_err(|e| OpError::ExecutionFailed(e.to_string()))?;
            Ok(())
        }
        fn metadata(&self) -> OpMetadata {
            OpMetadata::builder("MainOnlyOp").build()
        }
    }

    /// An op that writes nothing.
    #[derive(Default)]
    struct Silent;

    #[async_trait]
    impl Op<()> for Silent {
        async fn perform(&self, _dry: &mut DryContext, _wet: &mut WetContext) -> OpResult<()> {
            Ok(())
        }
        fn metadata(&self) -> OpMetadata {
            OpMetadata::builder("Silent").build()
        }
    }

    /// An input package with no streams.
    fn empty_input() -> InputPackage {
        let (tx, rx) = crossbeam_channel::unbounded();
        drop(tx);
        demux_multi_stream(rx, None, None, None)
    }

    fn no_peer() -> Arc<dyn PeerInvoker> {
        Arc::new(NoPeerInvoker)
    }

    // TEST7370: what the runtime does for an output the handler did not write
    // to, once it has returned OK. A required single value fails the request,
    // HANDLER_ERROR, class internal, naming the cartridge, the output and the
    // cap; nothing is closed or made up for it. A required sequence is sent as
    // an empty sequence: STREAM_START stating a sequence, then STREAM_END
    // promising no chunks. An optional output is not sent: it did not fire.
    #[tokio::test]
    async fn test7370_an_unwritten_required_value_fails_and_a_required_sequence_is_empty() {
        let cap = regress_cap();
        let manifest = create_test_manifest("Regress", "1.0.0", "Test", vec![cap.clone()]);

        // The fit written, nothing else: the residuals are an empty sequence,
        // the optional outputs are not sent.
        let (outputs, frames) = recorded_outputs(&cap.urn_string(), &manifest);
        dispatch_op(Box::new(MainOnlyOp), empty_input(), outputs, no_peer(), full_network())
            .await
            .expect("every required single value was written");
        let sent = starts(&frames);
        assert_eq!(sent.len(), 2, "the fit and the empty residuals, nothing optional: {sent:?}");
        let residuals = sent
            .iter()
            .find(|(o, ..)| o.as_deref() == Some(RESIDUALS))
            .expect("the residuals are sent");
        assert_eq!(residuals.2, Some(true), "the residuals are declared a sequence");
        let all = frames.lock().unwrap().clone();
        let residual_frames: Vec<&Frame> =
            all.iter().filter(|f| f.stream_id.as_deref() == Some(residuals.3.as_str())).collect();
        assert_eq!(residual_frames.len(), 2, "STREAM_START and STREAM_END only");
        assert_eq!(residual_frames[1].frame_type, FrameType::StreamEnd);
        assert_eq!(residual_frames[1].chunk_count, Some(0));
        assert_eq!(all.iter().filter(|f| f.frame_type == FrameType::StreamEnd).count(), 2);

        // Nothing written: the fit is missing, and the request fails.
        let (outputs, frames) = recorded_outputs(&cap.urn_string(), &manifest);
        let failure = dispatch_op(Box::new(Silent), empty_input(), outputs, no_peer(), full_network())
            .await
            .expect_err("the fit is required as one value");
        assert_eq!(failure.failure_code(), None, "sent as HANDLER_ERROR");
        assert_eq!(failure.attribution_class(), crate::failure::AttributionClass::Internal);
        match &failure {
            RuntimeError::Handler(message) => assert_eq!(
                message,
                &format!("Regress did not give its output 'fit', which {} requires as one value", cap.urn_string()),
            ),
            other => panic!("expected the handler's failure, got {other:?}"),
        }
        assert!(frames.lock().unwrap().is_empty(), "nothing is sent for a request that failed");
    }

    /// A handler that fails as it is told, for the failure-path tests.
    struct FailsWith(std::sync::Mutex<Option<OpError>>);

    #[async_trait]
    impl Op<()> for FailsWith {
        async fn perform(&self, _dry: &mut DryContext, _wet: &mut WetContext) -> OpResult<()> {
            Err(self.0.lock().unwrap().take().expect("the failure is given once"))
        }
        fn metadata(&self) -> OpMetadata {
            OpMetadata::builder("FailsWith").build()
        }
    }

    /// Run a handler that fails with `failure`: what the request fails with,
    /// and the diagnostics it logged, as (level, class, message).
    async fn failed_with(failure: OpError) -> (RuntimeError, Vec<(String, crate::failure::AttributionClass, String)>) {
        let (sender, frames) = MockFrameSender::new();
        let output = OutputStream::new(
            Arc::new(sender),
            "stream-1".to_string(),
            "media:test".to_string(),
            MessageId::new_uuid(),
            None,
            DEFAULT_MAX_CHUNK,
        );
        let op = Box::new(FailsWith(std::sync::Mutex::new(Some(failure))));
        let error = dispatch_op(op, empty_input(), ResponseOutputs::undeclared(output), no_peer(), full_network())
            .await
            .expect_err("the handler fails");
        let logged = frames
            .lock()
            .unwrap()
            .iter()
            .filter(|frame| frame.frame_type == FrameType::Log)
            .filter_map(|frame| match frame.log_record() {
                Ok(crate::LogRecord::Diagnostic { level, message, class, .. }) => {
                    Some((level.to_string(), class, message.to_string()))
                }
                _ => None,
            })
            .collect();
        (error, logged)
    }

    // TEST24002: a handler that fails because a cap it asked failed fails as
    // that cap did: the peer's code, class, argument, hint and its message
    // alone in the ERR. What the handler was doing, with the peer's failure,
    // is the chain, logged at info so a person sees it under -v only.
    #[tokio::test]
    async fn test24002_a_peers_failure_is_the_handlers_with_the_chain_at_info() {
        let peer = StreamError::RemoteError {
            code: "MODEL_DOWNLOAD_FAILED".to_string(),
            class: crate::failure::AttributionClass::Environment,
            message: "the connection was reset".to_string(),
            arg_urn: Some("media:model-spec;enc=utf8".to_string()),
            hint: None,
        };
        let (error, logged) = failed_with(peer.wrapped("asking download-model for hf:org/model")).await;
        assert_eq!(error.failure_code(), Some("MODEL_DOWNLOAD_FAILED"));
        assert_eq!(error.attribution_class(), crate::failure::AttributionClass::Environment);
        assert_eq!(error.failure_reason(), "the connection was reset", "the ERR says the innermost message alone");
        assert_eq!(error.failure_arg_urn(), Some("media:model-spec;enc=utf8"));
        assert_eq!(error.failure_hint(), None, "a peer that gave no hint lends none");
        assert_eq!(
            logged,
            vec![(
                "info".to_string(),
                crate::failure::AttributionClass::Environment,
                "asking download-model for hf:org/model: Remote error [MODEL_DOWNLOAD_FAILED]: the connection was reset"
                    .to_string()
            )],
            "the chain is said once, at info"
        );

        // A runtime failure of the call that carries a code — a peer's ERR
        // reached through the runtime's own error — keeps it the same way,
        // the peer's hint included.
        let through_runtime = RuntimeError::Stream(StreamError::RemoteError {
            code: "NO_HANDLER".to_string(),
            class: crate::failure::AttributionClass::Environment,
            message: "no cartridge provides cap:x".to_string(),
            arg_urn: None,
            hint: Some("capdag cartridge install xcartridge".to_string()),
        });
        let (error, logged) = failed_with(through_runtime.wrapped("asking cap:x")).await;
        assert_eq!(error.failure_code(), Some("NO_HANDLER"));
        assert_eq!(error.failure_reason(), "no cartridge provides cap:x");
        assert_eq!(error.failure_hint(), Some("capdag cartridge install xcartridge"));
        assert_eq!(logged.len(), 1, "the chain is logged: {logged:?}");
        assert!(logged[0].2.starts_with("asking cap:x: "), "{logged:?}");
    }

    // TEST24003: a failure nobody classified is the handler's own,
    // HANDLER_ERROR and internal, said in the handler's words: no op-layer or
    // runtime wording wraps it, and nothing is logged for it. Wrapped in
    // context, it says the context and its own reason once.
    #[tokio::test]
    async fn test24003_an_unclassified_failure_is_said_in_the_handlers_words() {
        let (error, logged) = failed_with(OpError::ExecutionFailed("the page is empty".to_string())).await;
        assert_eq!(error.failure_code(), None, "sent as HANDLER_ERROR");
        assert_eq!(error.attribution_class(), crate::failure::AttributionClass::Internal);
        assert_eq!(error.failure_reason(), "the page is empty");
        assert!(logged.is_empty(), "nothing is logged for it: {logged:?}");

        let runtime = RuntimeError::Handler("the page is empty".to_string());
        match OpError::from(runtime) {
            OpError::ExecutionFailed(message) => assert_eq!(
                message, "the page is empty",
                "a handler's own failure crosses to the op layer without the runtime's wording"
            ),
            other => panic!("expected the handler's own failure, got {other:?}"),
        }
        let (error, _) =
            failed_with(RuntimeError::Handler("the page is empty".to_string()).wrapped("reading page 3")).await;
        assert_eq!(error.failure_reason(), "reading page 3: the page is empty");

        let (error, _) = failed_with(StreamError::Closed.wrapped("asking cap:x")).await;
        assert_eq!(error.failure_code(), None);
        assert_eq!(error.failure_reason(), "asking cap:x: Stream closed");
    }

    // TEST7358: a cartridge that inspects no file answers adapter selection
    // with no claim: the runtime serves the cap with its own definition, whose
    // output is optional, whether or not the manifest declares it, and its
    // default handler drains the content it is given and ends the request
    // with END and no stream, never ERR. A manifest that declares the cap as
    // the library defines it is served the same way.
    #[tokio::test]
    async fn test7358_the_default_adapter_selection_ends_with_no_stream() {
        let undeclared = create_test_manifest("Plain", "1.0.0", "Test", Vec::new());
        let declared = create_test_manifest(
            "Plain",
            "1.0.0",
            "Test",
            vec![crate::standard::caps::adapter_selection_cap()],
        );
        for (how, manifest) in [("left out of", &undeclared), ("declared by", &declared)] {
            let runtime = CartridgeRuntime::with_manifest(manifest.clone());
            assert!(
                runtime.find_handler(CAP_ADAPTER_SELECTION).unwrap().is_some(),
                "with the cap {how} the manifest, the runtime serves adapter selection"
            );
            let (outputs, frames) = recorded_outputs(CAP_ADAPTER_SELECTION, manifest);
            let content = test_input_package(&[("media:", b"this is not a png at all")]);
            if let Err(failure) =
                dispatch_op(Box::new(AdapterSelectionOp), content, outputs, no_peer(), full_network()).await
            {
                panic!("with the cap {how} the manifest, no claim failed the request: {failure}");
            }
            let sent = frames.lock().unwrap().clone();
            assert!(sent.is_empty(), "with the cap {how} the manifest, no claim opens no stream: {sent:?}");
        }
    }

    // TEST7359: a manifest that declares one of the runtime's built-in caps
    // with another output contract than the runtime serves it with is refused
    // when the runtime is made, naming the cartridge, the cap and the output:
    // adapter selection declared with its output required.
    #[test]
    fn test7359_a_built_in_cap_declared_with_another_output_contract_is_refused() {
        let mut required = crate::standard::caps::adapter_selection_cap();
        for output in required.outputs.iter_mut() {
            output.optional = false;
        }
        let manifest = create_test_manifest("Inspector", "1.0.0", "Test", vec![required]);
        let refusal = match std::panic::catch_unwind(|| CartridgeRuntime::with_manifest(manifest)) {
            Ok(_) => panic!("the manifest is refused"),
            Err(refusal) => refusal,
        };
        let said = refusal
            .downcast_ref::<String>()
            .cloned()
            .unwrap_or_else(|| panic!("the refusal says why"));
        assert_eq!(
            said,
            format!(
                "the manifest of 'Inspector' declares the runtime's cap '{}' with the output 'output' \
                 (media:adapter-selection;enc=utf8;fmt=json;record), required as one value, where the runtime \
                 serves it as 'output' (media:adapter-selection;enc=utf8;fmt=json;record), optional as one value; \
                 the runtime serves it with its own definition",
                crate::standard::caps::adapter_selection_cap().urn_string()
            )
        );
    }

    // TEST7360: every cap the runtime serves has a definition, the manifest's
    // or the runtime's own: a handler registered for a cap with neither is
    // never chosen, so a request for that cap has no handler (a REQ for it is
    // answered NO_HANDLER). Declared in the manifest, the same cap is served.
    #[test]
    fn test7360_a_handler_for_a_cap_with_no_definition_is_never_chosen() {
        let cap = r#"cap:in="media:enc=utf8";shout;out="media:enc=utf8;shouted""#;
        let mut undeclared = CartridgeRuntime::with_manifest(create_test_manifest("Plain", "1.0.0", "Test", Vec::new()));
        undeclared.register_op_type::<Silent>(cap);
        assert!(
            undeclared.find_handler(cap).unwrap().is_none(),
            "a handler for a cap the manifest does not define is never chosen"
        );
        let mut declared = CartridgeRuntime::with_manifest(defined(cap));
        declared.register_op_type::<Silent>(cap);
        assert!(declared.find_handler(cap).unwrap().is_some(), "the cap the manifest defines is served");
    }

    // TEST12720: what the runtime sends for outputs the handler did not write
    // to, once it has returned, beyond TEST7370. A handler that wrote a
    // required sequence and not the required single value fails, and what it
    // wrote is left open — the request ends with ERR. A handler that failed
    // gets nothing sent on its behalf. A cap whose `out=` is void has no
    // output; a main output declared a sequence is sent empty; one declared
    // optional is not sent.
    #[tokio::test]
    async fn test12720_unwritten_outputs_when_the_handler_returns() {
        let cap = regress_cap();
        let manifest = create_test_manifest("Regress", "1.0.0", "Test", vec![cap.clone()]);

        // The residuals written, the fit not: the request fails naming the
        // fit, and the residuals' stream is not closed for it.
        let (outputs, frames) = recorded_outputs(&cap.urn_string(), &manifest);
        let failure = dispatch_op(Box::new(ResidualsOnlyOp { fail: false }), empty_input(), outputs, no_peer(), full_network())
            .await
            .expect_err("the fit is required as one value");
        assert!(failure.failure_reason().contains("'fit'"), "{}", failure.failure_reason());
        let sent = starts(&frames);
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert_eq!(sent[0].0.as_deref(), Some(RESIDUALS));
        assert!(frames.lock().unwrap().iter().all(|f| f.frame_type != FrameType::StreamEnd));

        // A failed handler: only what it wrote itself, and that left open —
        // the request ends with ERR, not with outputs made up for it.
        let (outputs, frames) = recorded_outputs(&cap.urn_string(), &manifest);
        let failure = dispatch_op(Box::new(ResidualsOnlyOp { fail: true }), empty_input(), outputs, no_peer(), full_network())
            .await
            .expect_err("the handler failed");
        assert!(failure.failure_reason().contains("no fit"), "its own failure: {}", failure.failure_reason());
        let sent = starts(&frames);
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert_eq!(sent[0].0.as_deref(), Some(RESIDUALS));
        assert!(frames.lock().unwrap().iter().all(|f| f.frame_type != FrameType::StreamEnd));

        // A cap whose `out=` is void has no output: nothing is opened for it.
        let sink = r#"cap:in="media:enc=utf8";sink;out=media:void"#;
        let (outputs, frames) = recorded_outputs(sink, &defined(sink));
        dispatch_op(Box::new(Silent), empty_input(), outputs, no_peer(), full_network()).await.unwrap();
        assert!(frames.lock().unwrap().is_empty());

        // The main output's label follows the cap's effect, and is not its
        // name: a cap that passes its input through labels the stream with the
        // input's type and names the output its `out=`.
        let pass = r#"cap:effect=none;in="media:enc=utf8;line";out="media:enc=utf8";pass"#;
        let (outputs, frames) = recorded_outputs(pass, &defined(pass));
        dispatch_op(Box::new(MainOnlyOp), empty_input(), outputs, no_peer(), full_network()).await.unwrap();
        let sent = starts(&frames);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, None, "the main output's stream names no output");
        assert_eq!(sent[0].1, derive_response_media(pass).unwrap());
        assert_ne!(sent[0].1, "media:enc=utf8", "the label is the input's type: {}", sent[0].1);

        // A cap of one text input and the one output `declare` makes.
        let one_output = |urn: &str, name: &str, declare: &dyn Fn(crate::cap::definition::CapOutput) -> crate::cap::definition::CapOutput| {
            let urn = CapUrn::from_string(urn).unwrap();
            let out = urn.out_spec().to_string();
            let mut cap = Cap::new(urn, name.to_string(), vec![name.to_string()]);
            cap.add_arg(CapArg::new(
                "media:enc=utf8", "input",
                true,
                vec![ArgSource::Stdin { stdin: "media:enc=utf8".to_string() }],
            ));
            cap.add_output(declare(crate::cap::definition::CapOutput::new(&out, "made", "What it makes")));
            crate::cap::validation::validate_cap_definition(&cap).expect("the fixture is a valid definition");
            let manifest = create_test_manifest(name, "1.0.0", "Test", vec![cap.clone()]);
            (cap, manifest)
        };
        // A main output declared a sequence, that nobody wrote to, is an
        // empty sequence.
        let (listing, manifest) = one_output(r#"cap:in="media:enc=utf8";list;out="media:enc=utf8;line""#, "list", &|mut output| {
            output.is_sequence = true;
            output
        });
        let (outputs, frames) = recorded_outputs(&listing.urn_string(), &manifest);
        dispatch_op(Box::new(Silent), empty_input(), outputs, no_peer(), full_network()).await.unwrap();
        let sent = starts(&frames);
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert_eq!((sent[0].0.as_deref(), sent[0].2), (None, Some(true)));
        // A main output its definition declares optional is not sent when
        // nobody wrote to it.
        let (maybe, manifest) = one_output(r#"cap:in="media:enc=utf8";maybe;out="media:integer""#, "maybe", &|output| output.optional(true));
        let (outputs, frames) = recorded_outputs(&maybe.urn_string(), &manifest);
        dispatch_op(Box::new(Silent), empty_input(), outputs, no_peer(), full_network()).await.unwrap();
        assert!(frames.lock().unwrap().is_empty());

        // A request made from a bare stream has an output nothing is known
        // of: nothing is sent for it unless the handler writes.
        let (sender, frames) = MockFrameSender::new();
        let bare = OutputStream::new(
            Arc::new(sender),
            "bare".to_string(),
            "media:".to_string(),
            MessageId::new_uuid(),
            None,
            Limits::default().max_chunk,
        );
        dispatch_op(Box::new(Silent), empty_input(), ResponseOutputs::undeclared(bare), no_peer(), full_network()).await.unwrap();
        assert!(frames.lock().unwrap().is_empty());
    }

    // TEST12721: a request stream names no output: the argument of a peer call
    // is identified by its media URN alone. (That one which does name an output
    // is refused where it is read is TEST12731.)
    #[test]
    fn test12721_a_request_stream_names_no_output() {
        let (sender, frames) = MockFrameSender::new();
        let call = PeerCall {
            sender: Arc::new(sender),
            request_id: MessageId::new_uuid(),
            max_chunk: Limits::default().max_chunk,
            response_rx: None,
            credit_router: None,
            initial_credit: 0,
        };
        let arg = call.arg("media:enc=utf8;prompt");
        assert_eq!(arg.output_urn(), None);
        arg.start(false, None).unwrap();
        let sent = starts(&frames);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, None, "an argument stream does not carry key 21");
        assert_eq!(sent[0].1, "media:enc=utf8;prompt");
    }

    // TEST12731: a request stream names no output: an argument is identified
    // by its media URN alone. A request stream that does name one is refused
    // where it is read — the request ends with a protocol error, and nothing
    // of the stream is read as an argument.
    #[tokio::test]
    async fn test12731_a_request_stream_that_names_an_output_is_refused() {
        let rid = MessageId::new_uuid();
        let payload = {
            let mut cbor = Vec::new();
            ciborium::into_writer(&ciborium::Value::Bytes(b"x".to_vec()), &mut cbor).unwrap();
            cbor
        };
        let feed = |named: Option<&str>| {
            let (tx, rx) = crossbeam_channel::unbounded();
            let mut start = Frame::stream_start(rid.clone(), "arg0".into(), "media:enc=utf8".into(), None);
            if let Some(output) = named {
                start = start.for_output(output);
            }
            tx.send(start).unwrap();
            tx.send(Frame::chunk(rid.clone(), "arg0".into(), 0, payload.clone(), 0, Frame::compute_checksum(&payload)))
                .unwrap();
            tx.send(Frame::stream_end(rid.clone(), "arg0".into(), 1)).unwrap();
            tx.send(Frame::end(rid.clone(), None)).unwrap();
            drop(tx);
            demux_multi_stream(rx, None, None, None)
        };

        // An argument, as every request stream is.
        let mut plain = feed(None);
        let mut stream = plain.recv().await.unwrap().expect("an argument stream");
        assert!(stream.recv().await.unwrap().is_ok());

        // The same stream naming an output: a response stream where an
        // argument belongs.
        let mut named = feed(Some("media:enc=utf8;kept"));
        match named.recv().await {
            Some(Err(StreamError::Protocol(message))) => {
                assert!(message.contains("names an output") && message.contains("media:enc=utf8;kept"), "{message}");
            }
            other => panic!("expected a protocol error, got {:?}", other.map(|r| r.map(|_| ()))),
        }
        assert!(named.recv().await.is_none(), "nothing of the request is read as an argument");
    }

    // TEST12722: a command line has one standard output, and it carries the
    // cap's main output: the stream that names no output. A stream that names
    // one is another output — recognised by naming it, not by what it carries,
    // which may be the same type — and its data is not printed.
    #[test]
    fn test12722_standard_output_carries_the_main_output() {
        let rid = MessageId::new_uuid();
        let main = Frame::stream_start(rid.clone(), "s1".to_string(), "media:enc=utf8".to_string(), Some(false));
        let other = Frame::stream_start(rid.clone(), "s2".to_string(), "media:enc=utf8".to_string(), Some(false))
            .for_output("media:enc=utf8;dropped");
        let sender = CliFrameSender::with_emitter(CliStreamEmitter::without_ndjson());
        assert!(!sender.is_unprinted_start(&main));
        assert!(sender.is_unprinted_start(&other));

        sender.send(&main).unwrap();
        sender.send(&other).unwrap();
        let unprinted = sender.unprinted.lock().unwrap().clone();
        assert!(unprinted.contains("s2") && !unprinted.contains("s1"), "{unprinted:?}");
        // A chunk of an unprinted stream is consumed without being decoded or
        // printed: this one is not even CBOR, and is accepted.
        let mut junk = Frame::chunk(rid.clone(), "s2".to_string(), 0, vec![0xff], 0, 0);
        junk.checksum = Some(Frame::compute_checksum(&[0xff]));
        sender.send(&junk).expect("an unprinted stream's chunk is skipped");
        // The same bytes on the printed stream are read, and refused.
        let mut junk_main = junk.clone();
        junk_main.stream_id = Some("s1".to_string());
        assert!(sender.send(&junk_main).is_err());
    }

    /// One CHUNK of `stream` carrying `value`.
    fn value_chunk(rid: &MessageId, stream: &str, index: u64, value: ciborium::Value) -> Frame {
        let mut cbor = Vec::new();
        ciborium::into_writer(&value, &mut cbor).unwrap();
        let checksum = Frame::compute_checksum(&cbor);
        Frame::chunk(rid.clone(), stream.to_string(), 0, cbor, index, checksum)
    }

    // TEST7202: a caller that does not read a peer's response grants nothing
    // beyond the initial window; the chunks it then reads are granted back.
    #[tokio::test]
    async fn test7202_unread_peer_response_is_not_granted() {
        let rid = MessageId::new_uuid();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tx.send(Frame::stream_start(rid.clone(), "r".into(), "media:enc=utf8".into(), Some(false)))
            .unwrap();
        for i in 0..4u64 {
            tx.send(value_chunk(&rid, "r", i, ciborium::Value::Bytes(vec![i as u8]))).unwrap();
        }
        tx.send(Frame::stream_end(rid.clone(), "r".into(), 4)).unwrap();
        tx.send(Frame::end_ok(rid.clone(), None)).unwrap();
        drop(tx);
        let (sender, sent) = MockFrameSender::new();
        let mut response = demux_peer_response(
            rx,
            Some(PeerGrantSource { sender: Arc::new(sender), rid: rid.clone(), initial_credit: 4 }),
        );
        let granted = || -> u64 {
            sent.lock()
                .unwrap()
                .iter()
                .filter(|f| f.frame_type == FrameType::Credit)
                .filter_map(|f| f.credit)
                .sum()
        };

        // The demux has every frame and nothing has been read.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert_eq!(granted(), 0, "a response nobody has read is granted nothing beyond the initial window");

        let mut items = 0;
        while let Some(item) = response.recv().await {
            if matches!(item, PeerResponseItem::Data(Ok(_), _)) {
                items += 1;
            }
        }
        assert_eq!(items, 4, "the caller reads the whole response");
        assert_eq!(granted(), 4, "the chunks the caller reads are granted back");
    }

    // TEST12730: a peer call's response has one stream per output the callee
    // answers on. The stream that names no output is the callee's main output:
    // its items are the response's data. A stream that names an output yields
    // items tagged with it, and they are not part of the data a caller
    // collects. The response ends at the request's END, not at the first
    // stream's end — it used to stop there, and lose whatever came after — and
    // each stream is credited by name, since a grant that names no stream
    // reaches a callee with several only by guessing.
    #[tokio::test]
    async fn test12730_a_peer_response_has_a_stream_per_output() {
        let rid = MessageId::new_uuid();
        let text = |t: &str| ciborium::Value::Bytes(t.as_bytes().to_vec());
        let frames = || {
            vec![
                // The other output starts first, ends first, and carries the
                // same type as the main one.
                Frame::stream_start(rid.clone(), "rest".into(), "media:enc=utf8".into(), Some(false))
                    .for_output("media:enc=utf8;split-rest"),
                value_chunk(&rid, "rest", 0, text("R1")),
                Frame::stream_start(rid.clone(), "head".into(), "media:enc=utf8".into(), Some(false)),
                value_chunk(&rid, "head", 0, text("H1")),
                value_chunk(&rid, "rest", 1, text("R2")),
                Frame::stream_end(rid.clone(), "rest".into(), 2),
                value_chunk(&rid, "head", 1, text("H2")),
                Frame::stream_end(rid.clone(), "head".into(), 2),
                Frame::end_ok(rid.clone(), None),
            ]
        };
        let feed = |grants: Option<PeerGrantSource>| {
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            for frame in frames() {
                tx.send(frame).unwrap();
            }
            drop(tx);
            demux_peer_response(rx, grants)
        };

        // Item by item: which output each belongs to, in arrival order.
        let mut response = feed(None);
        let mut seen = Vec::new();
        while let Some(item) = response.recv().await {
            match item {
                PeerResponseItem::Data(Ok(ciborium::Value::Bytes(b)), _) => {
                    seen.push(("main".to_string(), String::from_utf8(b).unwrap()))
                }
                PeerResponseItem::Output { output, item: Ok(ciborium::Value::Bytes(b)), .. } => {
                    seen.push((output, String::from_utf8(b).unwrap()))
                }
                other => panic!("unexpected item: {:?}", std::mem::discriminant(&other)),
            }
        }
        let rest = "media:enc=utf8;split-rest".to_string();
        assert_eq!(
            seen,
            vec![
                (rest.clone(), "R1".to_string()),
                ("main".to_string(), "H1".to_string()),
                (rest.clone(), "R2".to_string()),
                ("main".to_string(), "H2".to_string()),
            ],
            "everything up to END, each item under its own output"
        );

        // A caller that collects the cap's answer gets the main output only.
        assert_eq!(feed(None).collect_bytes().await.unwrap(), b"H1H2");

        // Each stream is credited by name as its items are consumed.
        let (sender, sent) = MockFrameSender::new();
        let mut credited = feed(Some(PeerGrantSource {
            sender: Arc::new(sender),
            rid: rid.clone(),
            initial_credit: 2,
        }));
        while credited.recv().await.is_some() {}
        let grants: Vec<(Option<String>, Option<u64>)> = sent
            .lock()
            .unwrap()
            .iter()
            .filter(|f| f.frame_type == FrameType::Credit)
            .map(|f| (f.stream_id.clone(), f.credit))
            .collect();
        let granted = |stream: &str| -> u64 {
            grants.iter().filter(|(s, _)| s.as_deref() == Some(stream)).filter_map(|(_, n)| *n).sum()
        };
        assert!(grants.iter().all(|(s, _)| s.is_some()), "every grant names its stream: {grants:?}");
        assert!(granted("rest") >= 1 && granted("head") >= 1, "{grants:?}");

        let feed_frames = |frames: Vec<Frame>| {
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            for frame in frames {
                tx.send(frame).unwrap();
            }
            drop(tx);
            demux_peer_response(rx, None)
        };
        let start = |stream: &str, sequence: bool| {
            Frame::stream_start(rid.clone(), stream.into(), "media:enc=utf8".into(), Some(sequence))
        };

        // A chunk for a stream that was never started is not data of any
        // output, and the response ends there: what follows it is not read.
        let mut stray = feed_frames(vec![
            value_chunk(&rid, "ghost", 0, text("?")),
            start("head", false),
            value_chunk(&rid, "head", 0, text("H1")),
            Frame::end_ok(rid.clone(), None),
        ]);
        match stray.recv().await {
            Some(PeerResponseItem::Data(Err(StreamError::Protocol(message)), _)) => {
                assert!(message.contains("ghost"), "{message}")
            }
            _ => panic!("expected a protocol error"),
        }
        assert!(stray.recv().await.is_none());
        // So does a second STREAM_START for a stream: which of the two the
        // chunks after it belong to is not something to guess.
        let mut twice = feed_frames(vec![
            start("head", false),
            value_chunk(&rid, "head", 0, text("H1")),
            start("head", false).for_output(rest.as_str()),
            value_chunk(&rid, "head", 1, text("H2")),
            Frame::end_ok(rid.clone(), None),
        ]);
        assert!(matches!(twice.recv().await, Some(PeerResponseItem::Data(Ok(_), _))));
        match twice.recv().await {
            Some(PeerResponseItem::Data(Err(StreamError::Protocol(message)), _)) => {
                assert!(message.contains("stream head started twice"), "{message}")
            }
            _ => panic!("expected a protocol error"),
        }
        assert!(twice.recv().await.is_none());

        // What goes wrong on another output's stream is an error of the
        // response: it is tagged with its output, and a collector does not
        // pass over it.
        let broken = || {
            let mut damaged = value_chunk(&rid, "rest", 0, text("R1"));
            damaged.checksum = damaged.checksum.map(|checksum| checksum.wrapping_add(1));
            vec![
                start("rest", false).for_output(rest.as_str()),
                start("head", false),
                value_chunk(&rid, "head", 0, text("H1")),
                damaged,
                Frame::stream_end(rid.clone(), "rest".into(), 1),
                Frame::stream_end(rid.clone(), "head".into(), 1),
                Frame::end_ok(rid.clone(), None),
            ]
        };
        let mut failing = feed_frames(broken());
        let mut tagged = Vec::new();
        while let Some(item) = failing.recv().await {
            match item {
                PeerResponseItem::Output { output, item: Err(_), .. } => tagged.push(output),
                PeerResponseItem::Data(Err(error), _) => panic!("an error of the main output: {error}"),
                _ => {}
            }
        }
        assert_eq!(tagged, vec![rest.clone()]);
        let mismatch = |result: Result<(), StreamError>| match result {
            Err(StreamError::Protocol(message)) => assert!(message.contains("Checksum mismatch"), "{message}"),
            other => panic!("expected the checksum mismatch, got {other:?}"),
        };
        mismatch(feed_frames(broken()).collect_bytes().await.map(|_| ()));
        mismatch(feed_frames(broken()).collect_value().await.map(|_| ()));
        let count = r#"cap:in="media:enc=utf8";count;out="media:integer""#;
        let (forward_to, _) = recorded_outputs(count, &defined(count));
        mismatch(
            feed_frames(broken())
                .collect_bytes_forwarding(forward_to.main(), 0.0, 1.0)
                .await
                .map(|_| ()),
        );

        // A sequence stream of another output that its STREAM_END cuts inside
        // an item ends with that error, under its output.
        let mut whole = Vec::new();
        ciborium::into_writer(&ciborium::Value::Text("a long enough item".into()), &mut whole).unwrap();
        let half = whole[..whole.len() / 2].to_vec();
        let mut cut = feed_frames(vec![
            start("rows", true).for_output(rest.as_str()),
            Frame::chunk(rid.clone(), "rows".into(), 0, half.clone(), 0, Frame::compute_checksum(&half)),
            Frame::stream_end(rid.clone(), "rows".into(), 1),
            Frame::end_ok(rid.clone(), None),
        ]);
        match cut.recv().await {
            Some(PeerResponseItem::Output { output, item: Err(StreamError::Decode(message)), .. }) => {
                assert_eq!(output, rest);
                assert!(message.contains("ended mid-item"), "{message}");
            }
            _ => panic!("expected the unfinished item's error, under its output"),
        }
        assert!(cut.recv().await.is_none());
        // The request's END with that stream still open is a protocol error
        // naming it.
        let mut open = feed_frames(vec![
            start("rows", true).for_output(rest.as_str()),
            Frame::chunk(rid.clone(), "rows".into(), 0, half.clone(), 0, Frame::compute_checksum(&half)),
            Frame::end_ok(rid.clone(), None),
        ]);
        match open.recv().await {
            Some(PeerResponseItem::Data(Err(StreamError::Protocol(message)), _)) => {
                assert!(message.contains("END with stream rows still open"), "{message}")
            }
            _ => panic!("expected END with an open stream to be a protocol error"),
        }
        assert!(open.recv().await.is_none());
    }

    // TEST8126: derive_response_media — the response label is the effect
    // inference over the declared input, per effect value; an unparseable
    // cap URN fails hard instead of falling back.
    #[test]
    fn test8126_derive_response_media_per_effect() {
        // effect=declared (default): the declared out=.
        assert_eq!(
            derive_response_media("cap:extract;in=\"media:document;ext=pdf\";out=\"media:record\"")
                .unwrap(),
            "media:record"
        );
        // effect=none: the declared in= passes through.
        assert_eq!(
            derive_response_media(
                "cap:decimate-sequence;effect=none;in=\"media:ext=png;image\";out=\"media:image\""
            )
            .unwrap(),
            "media:ext=png;image"
        );
        // effect=patch: the declared in= with the declared delta applied
        // (which reconstructs the declared out= at the declared-input base).
        assert_eq!(
            derive_response_media(
                "cap:convert;effect=patch;in=\"media:ext=jpeg;image\";out=\"media:ext=png;image\""
            )
            .unwrap(),
            "media:ext=png;image"
        );
        // An unparseable cap URN is a broken declaration: hard error.
        assert!(derive_response_media("not-a-cap-urn").is_err());
    }

    // TEST539: OutputStream sends STREAM_START on first write
    #[tokio::test]
    async fn test539_output_stream_sends_stream_start() {
        let (sender, frames) = MockFrameSender::new();
        let mut stream = OutputStream::new(
            Arc::new(sender),
            "stream-1".to_string(),
            "media:test".to_string(),
            MessageId::new_uuid(),
            None,
            256_000,
        );

        stream.start(false, None).expect("start must succeed");
        stream
            .emit_cbor(&Value::Bytes(b"test".to_vec()))
            .await
            .expect("write must succeed");

        let captured = frames.lock().unwrap();
        assert!(captured.len() >= 1, "must send at least STREAM_START");
        assert_eq!(
            captured[0].frame_type,
            FrameType::StreamStart,
            "first frame must be STREAM_START"
        );
        assert_eq!(captured[0].stream_id, Some("stream-1".to_string()));
    }

    // TEST540: OutputStream::close sends STREAM_END with correct chunk_count
    #[tokio::test]
    async fn test540_output_stream_close_sends_stream_end() {
        let (sender, frames) = MockFrameSender::new();
        let mut stream = OutputStream::new(
            Arc::new(sender),
            "stream-1".to_string(),
            "media:test".to_string(),
            MessageId::new_uuid(),
            None,
            256_000,
        );

        // Three small byte emissions in quick succession COALESCE into one
        // CHUNK (scalar-stream chunk boundaries are non-semantic), flushed by
        // close() BEFORE the STREAM_END that promises the count — coalescing
        // must be lossless and the count must match what was written.
        stream.start(false, None).unwrap();
        stream
            .emit_cbor(&Value::Bytes(b"chunk1".to_vec()))
            .await
            .unwrap();
        stream
            .emit_cbor(&Value::Bytes(b"chunk2".to_vec()))
            .await
            .unwrap();
        stream
            .emit_cbor(&Value::Bytes(b"chunk3".to_vec()))
            .await
            .unwrap();

        stream.close().await.expect("close must succeed");

        let captured = frames.lock().unwrap();
        let chunks: Vec<_> = captured
            .iter()
            .filter(|f| f.frame_type == FrameType::Chunk)
            .collect();
        assert_eq!(
            chunks.len(),
            1,
            "small rapid emissions coalesce into one chunk"
        );
        let payload: Vec<u8> = {
            let decoded: ciborium::Value =
                ciborium::from_reader(chunks[0].payload.as_ref().unwrap().as_slice())
                    .expect("chunk payload is one CBOR value");
            match decoded {
                ciborium::Value::Bytes(b) => b,
                other => panic!("coalesced chunk must be CBOR Bytes, got {other:?}"),
            }
        };
        assert_eq!(
            payload, b"chunk1chunk2chunk3",
            "coalescing is lossless and order-preserving"
        );
        let stream_end = captured
            .iter()
            .find(|f| f.frame_type == FrameType::StreamEnd)
            .expect("must have STREAM_END");
        assert_eq!(
            stream_end.chunk_count,
            Some(1),
            "STREAM_END promises the COALESCED chunk count"
        );
        let end_pos = captured
            .iter()
            .position(|f| f.frame_type == FrameType::StreamEnd)
            .unwrap();
        let chunk_pos = captured
            .iter()
            .position(|f| f.frame_type == FrameType::Chunk)
            .unwrap();
        assert!(
            chunk_pos < end_pos,
            "the flushed tail ships BEFORE STREAM_END"
        );
    }

    // TEST541: OutputStream chunks large data correctly
    #[tokio::test]
    async fn test541_output_stream_chunks_large_data() {
        let (sender, frames) = MockFrameSender::new();
        let max_chunk = 100; // Small chunk size for testing
        let mut stream = OutputStream::new(
            Arc::new(sender),
            "stream-1".to_string(),
            "media:".to_string(),
            MessageId::new_uuid(),
            None,
            max_chunk,
        );

        // Write 250 bytes (should create 3 chunks: 100, 100, 50)
        stream.start(false, None).unwrap();
        let large_data = vec![0xAA; 250];
        stream.emit_cbor(&Value::Bytes(large_data)).await.unwrap();
        stream.close().await.unwrap();

        let captured = frames.lock().unwrap();
        let chunks: Vec<_> = captured
            .iter()
            .filter(|f| f.frame_type == FrameType::Chunk)
            .collect();

        assert!(
            chunks.len() >= 3,
            "large data must be chunked (got {} chunks)",
            chunks.len()
        );
    }

    // TEST542: OutputStream empty stream sends STREAM_START and STREAM_END only
    #[test]
    fn test542_output_stream_empty() {
        let (sender, frames) = MockFrameSender::new();
        let mut stream = OutputStream::new(
            Arc::new(sender),
            "stream-1".to_string(),
            "media:void".to_string(),
            MessageId::new_uuid(),
            None,
            256_000,
        );

        stream.start(false, None).expect("start must succeed");
        stream.blocking_close().expect("close must succeed");

        let captured = frames.lock().unwrap();
        assert!(captured
            .iter()
            .any(|f| f.frame_type == FrameType::StreamStart));
        assert!(captured
            .iter()
            .any(|f| f.frame_type == FrameType::StreamEnd));

        let chunk_count = captured
            .iter()
            .filter(|f| f.frame_type == FrameType::Chunk)
            .count();
        assert_eq!(chunk_count, 0, "empty stream must have zero chunks");
    }

    // TEST543: PeerCall::arg creates OutputStream with correct stream_id
    #[test]
    fn test543_peer_call_arg_creates_stream() {
        let (sender, _frames) = MockFrameSender::new();
        let (_response_tx, response_rx) = unbounded_channel();

        let peer = PeerCall {
            sender: Arc::new(sender),
            request_id: MessageId::new_uuid(),
            max_chunk: 256_000,
            response_rx: Some(response_rx),
            credit_router: None,
            initial_credit: crate::bifaci::frame::DEFAULT_INITIAL_CREDIT,
        };

        let arg_stream = peer.arg("media:argument");
        assert_eq!(arg_stream.media_urn, "media:argument");
        assert!(
            !arg_stream.stream_id.is_empty(),
            "stream_id must be generated"
        );
    }

    // TEST544: PeerCall::finish sends END frame
    #[tokio::test]
    async fn test544_peer_call_finish_sends_end() {
        let (sender, frames) = MockFrameSender::new();
        let (response_tx, response_rx) = unbounded_channel();

        // Close response channel immediately (simulates empty response)
        drop(response_tx);

        let request_id = MessageId::new_uuid();
        let peer = PeerCall {
            sender: Arc::new(sender),
            request_id: request_id.clone(),
            max_chunk: 256_000,
            response_rx: Some(response_rx),
            credit_router: None,
            initial_credit: crate::bifaci::frame::DEFAULT_INITIAL_CREDIT,
        };

        let _response = peer.finish().await.expect("finish must succeed");

        let captured = frames.lock().unwrap();
        let end_frame = captured
            .iter()
            .find(|f| f.frame_type == FrameType::End)
            .expect("must send END frame");

        assert_eq!(end_frame.id, request_id, "END must have correct request ID");
    }

    // TEST545: PeerCall::finish returns PeerResponse with data
    #[tokio::test]
    async fn test545_peer_call_finish_returns_response_stream() {
        let (sender, _frames) = MockFrameSender::new();
        let (response_tx, response_rx) = unbounded_channel();

        // Send response frames (simulating STREAM_START + CHUNK + STREAM_END)
        let req_id = MessageId::new_uuid();

        // STREAM_START
        let mut start = Frame::new(FrameType::StreamStart, req_id.clone());
        start.stream_id = Some("response-stream".to_string());
        start.media_urn = Some("media:response".to_string());
        response_tx.send(start).unwrap();

        // CHUNK - payload must be CBOR-encoded
        let raw_data = b"response data".to_vec();
        let mut cbor_payload = Vec::new();
        ciborium::into_writer(&Value::Bytes(raw_data.clone()), &mut cbor_payload).unwrap();
        let checksum = Frame::compute_checksum(&cbor_payload);
        response_tx
            .send(Frame::chunk(
                req_id.clone(),
                "response-stream".to_string(),
                0,
                cbor_payload,
                0,
                checksum,
            ))
            .unwrap();

        // STREAM_END, then the END that ends the response: a stream's end
        // ends that stream, and the response goes on until the request ends.
        response_tx
            .send(Frame::stream_end(
                req_id.clone(),
                "response-stream".to_string(),
                1,
            ))
            .unwrap();
        response_tx.send(Frame::end_ok(req_id.clone(), None)).unwrap();
        drop(response_tx);

        let peer = PeerCall {
            sender: Arc::new(sender),
            request_id: req_id,
            max_chunk: 256_000,
            response_rx: Some(response_rx),
            credit_router: None,
            initial_credit: crate::bifaci::frame::DEFAULT_INITIAL_CREDIT,
        };

        let response = peer.finish().await.expect("finish must succeed");

        let bytes = response
            .collect_bytes()
            .await
            .expect("collect must succeed");
        assert_eq!(bytes, b"response data");
    }

    // TEST839: LOG frames arriving BEFORE StreamStart are delivered immediately
    //
    // This tests the critical fix: during a peer call, the peer (e.g., modelcartridge)
    // sends LOG frames for minutes during model download BEFORE sending any data
    // (StreamStart + Chunk). The handler must receive these LOGs in real-time so it
    // can re-emit progress and keep the engine's activity timer alive.
    //
    // Previously, the peer response demux blocked on awaiting StreamStart before returning
    // PeerResponse, which meant the handler couldn't call recv() until data arrived —
    // causing 120s activity timeouts during long downloads.
    #[tokio::test]
    async fn test839_peer_response_delivers_logs_before_stream_start() {
        let (sender, _frames) = MockFrameSender::new();
        let (response_tx, response_rx) = unbounded_channel();

        let req_id = MessageId::new_uuid();

        // Send LOG frames BEFORE any StreamStart — simulates modelcartridge
        // sending download progress before the actual data response
        response_tx
            .send(Frame::progress(
                req_id.clone(),
                0.1,
                "downloading file 1/10",
            ))
            .unwrap();
        response_tx
            .send(Frame::progress(
                req_id.clone(),
                0.5,
                "downloading file 5/10",
            ))
            .unwrap();
        response_tx
            .send(Frame::log(
                req_id.clone(),
                "status",
                crate::AttributionClass::Internal,
                "large file in progress",
                None,
            ))
            .unwrap();

        let peer = PeerCall {
            sender: Arc::new(sender),
            request_id: req_id.clone(),
            max_chunk: 256_000,
            response_rx: Some(response_rx),
            credit_router: None,
            initial_credit: crate::bifaci::frame::DEFAULT_INITIAL_CREDIT,
        };

        // finish() must return immediately — NOT block waiting for StreamStart
        let mut response = peer.finish().await.expect("finish must succeed");

        // Handler must be able to recv() LOG frames right away
        let item1 = response.recv().await.expect("first LOG must arrive");
        match item1 {
            PeerResponseItem::Log(f) => {
                assert_eq!(f.log_progress(), Some(0.1));
                assert_eq!(f.log_message(), Some("downloading file 1/10"));
            }
            other => panic!("expected LOG frame, got {:?}", std::mem::discriminant(&other)),
        }

        let item2 = response.recv().await.expect("second LOG must arrive");
        match item2 {
            PeerResponseItem::Log(f) => {
                assert_eq!(f.log_progress(), Some(0.5));
                assert_eq!(f.log_message(), Some("downloading file 5/10"));
            }
            other => panic!("expected LOG frame, got {:?}", std::mem::discriminant(&other)),
        }

        let item3 = response.recv().await.expect("third LOG must arrive");
        match item3 {
            PeerResponseItem::Log(f) => {
                assert_eq!(f.log_message(), Some("large file in progress"));
            }
            other => panic!("expected LOG frame, got {:?}", std::mem::discriminant(&other)),
        }

        // Now send the actual data (StreamStart, Chunk, StreamEnd, End)
        let mut start = Frame::new(FrameType::StreamStart, req_id.clone());
        start.stream_id = Some("s1".to_string());
        start.media_urn = Some("media:binary".to_string());
        response_tx.send(start).unwrap();

        let raw_data = b"model output".to_vec();
        let mut cbor_payload = Vec::new();
        ciborium::into_writer(&Value::Bytes(raw_data.clone()), &mut cbor_payload).unwrap();
        let checksum = Frame::compute_checksum(&cbor_payload);
        response_tx
            .send(Frame::chunk(
                req_id.clone(),
                "s1".to_string(),
                0,
                cbor_payload,
                0,
                checksum,
            ))
            .unwrap();

        response_tx
            .send(Frame::stream_end(req_id.clone(), "s1".to_string(), 1))
            .unwrap();
        response_tx.send(Frame::end_ok(req_id.clone(), None)).unwrap();
        drop(response_tx);

        // Data must arrive after the LOGs
        let item4 = response.recv().await.expect("data item must arrive");
        match item4 {
            PeerResponseItem::Data(Ok(value), _meta) => {
                assert_eq!(value, Value::Bytes(b"model output".to_vec()));
            }
            PeerResponseItem::Data(Err(e), _) => panic!("expected data, got error: {}", e),
            other => panic!("expected data, got {:?}", std::mem::discriminant(&other)),
        }

        assert!(
            response.recv().await.is_none(),
            "the response ends at the request's END"
        );
    }

    // TEST7118: finite peer collection preserves source diagnostics instead
    // of consuming them as data or dropping them. Progress is mapped into the
    // caller's range and argument attribution survives byte-for-byte.
    #[tokio::test]
    async fn test7118_collect_bytes_forwarding_preserves_peer_side_channels() {
        let request_id = MessageId::new_uuid();
        let (item_tx, item_rx) = unbounded_channel();
        item_tx
            .send((
                PeerResponseItem::Log(Frame::progress(request_id.clone(), 0.5, "halfway")),
                None,
            ))
            .unwrap();
        item_tx
            .send((
                PeerResponseItem::Log(Frame::log(
                    request_id,
                    "warn",
                    crate::failure::AttributionClass::Resource,
                    "cache pressure",
                    Some("media:model-spec"),
                )),
                None,
            ))
            .unwrap();
        item_tx
            .send((
                PeerResponseItem::Data(Ok(ciborium::Value::Text("payload".to_string())), None),
                None,
            ))
            .unwrap();
        drop(item_tx);

        let response = PeerResponse {
            rx: item_rx,
            grants: Vec::new(),
        };
        let (sender, frames) = MockFrameSender::new();
        let output = OutputStream::new(
            Arc::new(sender),
            "output".to_string(),
            "media:test".to_string(),
            MessageId::new_uuid(),
            None,
            256_000,
        );

        let bytes = response
            .collect_bytes_forwarding(&output, 0.2, 0.4)
            .await
            .unwrap();
        assert_eq!(bytes, b"payload");

        let frames = frames.lock().unwrap();
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].log_progress(), Some(0.4));
        assert_eq!(frames[0].log_message(), Some("halfway"));
        assert_eq!(
            frames[1].attribution_class(),
            Ok(crate::failure::AttributionClass::Resource)
        );
        assert_eq!(
            frames[1].attribution_arg_urn().unwrap(),
            Some("media:model-spec")
        );
    }

    // TEST1949: a peer progress LOG with no numeric value FAILS HARD. Forwarding
    // must not silently drop it or substitute a value — a malformed frame is an
    // emitter defect and must surface as one, which is exactly the failure the
    // engine raises for the same frame.
    #[tokio::test]
    async fn test1949_peer_progress_without_numeric_value_fails_hard() {
        let request_id = MessageId::new_uuid();
        let (item_tx, item_rx) = unbounded_channel();

        // level="progress" with no `progress` key — malformed at the emitter.
        let mut malformed = Frame::new(FrameType::Log, request_id);
        let mut meta = std::collections::BTreeMap::new();
        meta.insert(
            "level".to_string(),
            ciborium::Value::Text("progress".to_string()),
        );
        meta.insert(
            "message".to_string(),
            ciborium::Value::Text("no number here".to_string()),
        );
        malformed.meta = Some(meta);
        item_tx.send((PeerResponseItem::Log(malformed), None)).unwrap();
        drop(item_tx);

        let response = PeerResponse {
            rx: item_rx,
            grants: Vec::new(),
        };
        let (sender, frames) = MockFrameSender::new();
        let output = OutputStream::new(
            Arc::new(sender),
            "output".to_string(),
            "media:test".to_string(),
            MessageId::new_uuid(),
            None,
            256_000,
        );

        let error = response
            .collect_bytes_forwarding(&output, 0.0, 1.0)
            .await
            .expect_err("a progress LOG without a numeric value must fail, not pass silently");
        let message = error.to_string();
        assert!(
            message.contains("progress"),
            "the failure must name the missing progress value: {message}"
        );
        assert!(
            frames.lock().unwrap().is_empty(),
            "no frame may be emitted from a malformed peer frame"
        );
    }

    // TEST840: PeerResponse::collect_bytes rejects unhandled LOG frames.
    #[tokio::test]
    async fn test840_peer_response_collect_bytes_rejects_unhandled_logs() {
        let (sender, _frames) = MockFrameSender::new();
        let (response_tx, response_rx) = unbounded_channel();

        let req_id = MessageId::new_uuid();

        // STREAM_START
        let mut start = Frame::new(FrameType::StreamStart, req_id.clone());
        start.stream_id = Some("s1".to_string());
        start.media_urn = Some("media:binary".to_string());
        response_tx.send(start).unwrap();

        // LOG frames require explicit forwarding.
        response_tx
            .send(Frame::progress(req_id.clone(), 0.25, "working"))
            .unwrap();
        response_tx
            .send(Frame::progress(req_id.clone(), 0.75, "almost"))
            .unwrap();

        // CHUNK
        let mut cbor_payload = Vec::new();
        ciborium::into_writer(&Value::Bytes(b"hello".to_vec()), &mut cbor_payload).unwrap();
        let checksum = Frame::compute_checksum(&cbor_payload);
        response_tx
            .send(Frame::chunk(
                req_id.clone(),
                "s1".to_string(),
                0,
                cbor_payload,
                0,
                checksum,
            ))
            .unwrap();

        // Another LOG
        response_tx
            .send(Frame::log(
                req_id.clone(),
                "info",
                crate::AttributionClass::Internal,
                "done",
                None,
            ))
            .unwrap();

        // STREAM_END
        response_tx
            .send(Frame::stream_end(req_id.clone(), "s1".to_string(), 1))
            .unwrap();
        drop(response_tx);

        let peer = PeerCall {
            sender: Arc::new(sender),
            request_id: req_id,
            max_chunk: 256_000,
            response_rx: Some(response_rx),
            credit_router: None,
            initial_credit: crate::bifaci::frame::DEFAULT_INITIAL_CREDIT,
        };

        let response = peer.finish().await.expect("finish must succeed");
        let error = response
            .collect_bytes()
            .await
            .expect_err("collect must reject an unhandled diagnostic");
        assert!(error.to_string().contains("explicit diagnostic forwarding"));
    }

    // TEST841: PeerResponse::collect_value rejects unhandled LOG frames.
    #[tokio::test]
    async fn test841_peer_response_collect_value_rejects_unhandled_logs() {
        let (sender, _frames) = MockFrameSender::new();
        let (response_tx, response_rx) = unbounded_channel();

        let req_id = MessageId::new_uuid();

        // STREAM_START
        let mut start = Frame::new(FrameType::StreamStart, req_id.clone());
        start.stream_id = Some("s1".to_string());
        start.media_urn = Some("media:binary".to_string());
        response_tx.send(start).unwrap();

        // LOG frames before the data value
        response_tx
            .send(Frame::progress(req_id.clone(), 0.5, "half"))
            .unwrap();
        response_tx
            .send(Frame::log(
                req_id.clone(),
                "debug",
                crate::AttributionClass::Internal,
                "processing",
                None,
            ))
            .unwrap();

        // Single CHUNK with a CBOR integer
        let mut cbor_payload = Vec::new();
        ciborium::into_writer(&Value::Integer(42.into()), &mut cbor_payload).unwrap();
        let checksum = Frame::compute_checksum(&cbor_payload);
        response_tx
            .send(Frame::chunk(
                req_id.clone(),
                "s1".to_string(),
                0,
                cbor_payload,
                0,
                checksum,
            ))
            .unwrap();

        // STREAM_END
        response_tx
            .send(Frame::stream_end(req_id.clone(), "s1".to_string(), 1))
            .unwrap();
        drop(response_tx);

        let peer = PeerCall {
            sender: Arc::new(sender),
            request_id: req_id,
            max_chunk: 256_000,
            response_rx: Some(response_rx),
            credit_router: None,
            initial_credit: crate::bifaci::frame::DEFAULT_INITIAL_CREDIT,
        };

        let response = peer.finish().await.expect("finish must succeed");
        let error = response
            .collect_value()
            .await
            .expect_err("collect must reject an unhandled diagnostic");
        assert!(error.to_string().contains("explicit diagnostic forwarding"));
    }

    // ==================== find_stream / require_stream Tests ====================

    // TEST678: find_stream with exact equivalent URN (same tags, different order) succeeds
    #[test]
    fn test678_find_stream_equivalent_urn_different_tag_order() {
        let streams = vec![(
            "media:enc=utf8;fmt=json;llm-generation-request;record".to_string(),
            b"data".to_vec(),
            None,
        )];
        // Tags in different order — is_equivalent is order-independent
        let found = super::find_stream(&streams, "media:enc=utf8;fmt=json;llm-generation-request;record");
        assert!(
            found.is_some(),
            "Same tags in different order must match via is_equivalent"
        );
        assert_eq!(found.unwrap(), b"data");
    }

    // TEST679: find_stream with base URN vs full URN fails — is_equivalent is strict
    // This is the root cause of the cartridge_client.rs bug. Sender sent
    // "media:llm-generation-request" but receiver looked for
    // "media:enc=utf8;fmt=json;llm-generation-request;record".
    #[test]
    fn test679_find_stream_base_urn_does_not_match_full_urn() {
        let streams = vec![(
            "media:llm-generation-request".to_string(),
            b"data".to_vec(),
            None,
        )];
        let found = super::find_stream(&streams, "media:enc=utf8;fmt=json;llm-generation-request;record");
        assert!(
            found.is_none(),
            "Base URN without tags must NOT match full URN with tags"
        );
    }

    // TEST680: require_stream with missing URN returns hard StreamError
    #[test]
    fn test680_require_stream_missing_urn_returns_error() {
        let streams = vec![(
            "media:enc=utf8;model-spec".to_string(),
            b"gpt-4".to_vec(),
            None,
        )];
        let result =
            super::require_stream(&streams, "media:enc=utf8;fmt=json;llm-generation-request;record");
        assert!(result.is_err(), "Missing stream must fail hard");
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("media:enc=utf8;fmt=json;llm-generation-request;record"),
            "Error must name the missing media URN, got: {}",
            err
        );
    }

    // TEST681: find_stream with multiple streams returns the correct one
    #[test]
    fn test681_find_stream_multiple_streams_returns_correct() {
        let streams = vec![
            (
                "media:enc=utf8;model-spec".to_string(),
                b"gpt-4".to_vec(),
                None,
            ),
            (
                "media:enc=utf8;fmt=json;llm-generation-request;record".to_string(),
                b"{\"prompt\":\"test\"}".to_vec(),
                None,
            ),
            (
                "media:numeric;temperature".to_string(),
                b"0.7".to_vec(),
                None,
            ),
        ];
        let found = super::find_stream(&streams, "media:enc=utf8;fmt=json;llm-generation-request;record");
        assert!(found.is_some());
        assert_eq!(found.unwrap(), b"{\"prompt\":\"test\"}");
    }

    // TEST682: require_stream_str returns UTF-8 string for text data
    #[test]
    fn test682_require_stream_str_returns_utf8() {
        let streams = vec![("media:enc=utf8".to_string(), b"hello world".to_vec(), None)];
        let result = super::require_stream_str(&streams, "media:enc=utf8");
        assert_eq!(result.unwrap(), "hello world");
    }

    // TEST683: find_stream returns None for invalid media URN string (not a parse error — just None)
    #[test]
    fn test683_find_stream_invalid_urn_returns_none() {
        let streams = vec![("media:valid".to_string(), b"data".to_vec(), None)];
        // Empty string is not a valid media URN
        let found = super::find_stream(&streams, "");
        assert!(found.is_none(), "Invalid URN must return None, not panic");
    }

    // TEST842: run_with_keepalive returns closure result (fast operation, no keepalive PROGRESS frames).
    //
    // `run_with_keepalive` emits two distinct families of Log
    // frames: keepalive PROGRESS ticks (built via `Frame::progress`,
    // `meta.level == "progress"`, fired only when the 5s ticker
    // expires) and diagnostic ticker-lifecycle frames (built via
    // the local `keepalive_log_frame` helper, `meta.level ==
    // "debug"`, ALWAYS fired once at start and once at stop —
    // independent of how long the work took). For an instant
    // operation we expect exactly the two diagnostic frames and
    // zero progress frames. Filtering by `frame_type == Log`
    // alone would also match the diagnostic frames and produce a
    // false positive; the test must discriminate by the `level`
    // meta field, not the frame type.
    #[tokio::test]
    async fn test842_run_with_keepalive_returns_result() {
        let (sender, frames) = MockFrameSender::new();
        let stream = OutputStream::new(
            Arc::new(sender),
            "stream-1".to_string(),
            "media:test".to_string(),
            MessageId::new_uuid(),
            None,
            DEFAULT_MAX_CHUNK,
        );

        // Run a fast operation — no keepalive PROGRESS frame
        // expected (the 5s ticker won't fire before completion).
        let result: i32 = stream
            .run_with_keepalive(0.25, "Loading model", || 42)
            .await
            .unwrap();
        assert_eq!(result, 42, "Closure result must be returned");

        let captured = frames.lock().unwrap();
        let progress_ticks: Vec<_> = captured
            .iter()
            .filter(|f| {
                if f.frame_type != FrameType::Log {
                    return false;
                }
                f.meta
                    .as_ref()
                    .and_then(|m| m.get("level"))
                    .and_then(|v| match v {
                        ciborium::Value::Text(s) => Some(s.as_str()),
                        _ => None,
                    })
                    == Some("progress")
            })
            .collect();
        assert_eq!(
            progress_ticks.len(),
            0,
            "No keepalive PROGRESS tick for instant operation. \
             Diagnostic ticker-lifecycle frames (level=\"debug\") are expected \
             and not counted here. Total Log frames captured: {}.",
            captured
                .iter()
                .filter(|f| f.frame_type == FrameType::Log)
                .count()
        );
        let diagnostics: Vec<_> = captured
            .iter()
            .filter(|frame| {
                frame.frame_type == FrameType::Log && frame.log_level() != Some("progress")
            })
            .collect();
        assert!(
            !diagnostics.is_empty(),
            "the synchronous ticker-start diagnostic must be observable"
        );
        for diagnostic in diagnostics {
            assert_eq!(
                diagnostic.attribution_class(),
                Ok(crate::AttributionClass::Internal),
                "keepalive lifecycle diagnostics must satisfy the attributed LOG wire contract",
            );
        }
    }

    // TEST7190: run_with_keepalive emits a keepalive progress frame every
    // KEEPALIVE_INTERVAL while the work runs: an operation of 5.5 s produces at
    // least one progress LOG carrying the given progress and message.
    #[tokio::test]
    async fn test7190_run_with_keepalive_emits_progress_every_interval() {
        let (sender, frames) = MockFrameSender::new();
        let stream = OutputStream::new(
            Arc::new(sender),
            "stream-1".to_string(),
            "media:test".to_string(),
            MessageId::new_uuid(),
            None,
            DEFAULT_MAX_CHUNK,
        );
        assert_eq!(KEEPALIVE_INTERVAL, std::time::Duration::from_secs(5));
        stream
            .run_with_keepalive(0.25, "Loading model", || {
                std::thread::sleep(std::time::Duration::from_millis(5500))
            })
            .await
            .unwrap();

        let captured = frames.lock().unwrap();
        let ticks: Vec<&Frame> = captured
            .iter()
            .filter(|f| f.frame_type == FrameType::Log && f.log_level() == Some("progress"))
            .collect();
        assert!(!ticks.is_empty(), "a 5.5 s operation must emit a keepalive progress frame");
        for tick in ticks {
            assert_eq!(tick.log_progress(), Some(0.25));
            assert_eq!(tick.log_message(), Some("Loading model"));
        }
    }

    // TEST843: run_with_keepalive returns Ok/Err from closure
    #[tokio::test]
    async fn test843_run_with_keepalive_returns_result_type() {
        let (sender, _frames) = MockFrameSender::new();
        let stream = OutputStream::new(
            Arc::new(sender),
            "stream-1".to_string(),
            "media:test".to_string(),
            MessageId::new_uuid(),
            None,
            DEFAULT_MAX_CHUNK,
        );

        let result: Result<String, String> = stream
            .run_with_keepalive(0.5, "Loading", || Ok("model_loaded".to_string()))
            .await
            .unwrap();
        assert_eq!(result.unwrap(), "model_loaded");
    }

    // TEST844: run_with_keepalive propagates errors from closure
    #[tokio::test]
    async fn test844_run_with_keepalive_propagates_error() {
        let (sender, _frames) = MockFrameSender::new();
        let stream = OutputStream::new(
            Arc::new(sender),
            "stream-1".to_string(),
            "media:test".to_string(),
            MessageId::new_uuid(),
            None,
            DEFAULT_MAX_CHUNK,
        );

        let result: Result<(), RuntimeError> = stream
            .run_with_keepalive(0.25, "Loading", || {
                Err(RuntimeError::Handler("load failed".to_string()))
            })
            .await
            .unwrap();
        assert!(result.is_err(), "Error from closure must propagate");
        let err = result.unwrap_err();
        match err {
            RuntimeError::Handler(msg) => assert_eq!(msg, "load failed"),
            other => panic!("Expected Handler error, got: {:?}", other),
        }
    }

    // TEST845: ProgressSender emits progress and log frames independently of OutputStream
    #[test]
    fn test845_progress_sender_emits_frames() {
        let (sender, frames) = MockFrameSender::new();
        let stream = OutputStream::new(
            Arc::new(sender),
            "stream-1".to_string(),
            "media:test".to_string(),
            MessageId::new_uuid(),
            None,
            DEFAULT_MAX_CHUNK,
        );

        let ps = stream.progress_sender();
        ps.progress(0.5, "halfway there").unwrap();
        ps.log(
            "info",
            crate::AttributionClass::Internal,
            "loading complete",
        );

        let captured = frames.lock().unwrap();
        assert_eq!(captured.len(), 2, "ProgressSender should emit 2 frames");
        assert_eq!(captured[0].frame_type, FrameType::Log);
        assert_eq!(captured[1].frame_type, FrameType::Log);
        // Verify progress frame has correct progress value
        assert_eq!(captured[0].log_progress(), Some(0.5));
        assert_eq!(captured[0].log_message(), Some("halfway there"));
        // Verify log frame
        assert_eq!(captured[1].log_level(), Some("info"));
        assert_eq!(captured[1].log_message(), Some("loading complete"));
    }

    // TEST7394: a handler's progress is clamped to [0, 1] before it is sent,
    // by the output stream, its progress sender and run_with_keepalive; a
    // progress of NaN is refused, naming it, and sends nothing.
    #[tokio::test]
    async fn test7394_a_sent_progress_is_clamped_and_nan_is_refused() {
        let (sender, frames) = MockFrameSender::new();
        let stream = OutputStream::new(
            Arc::new(sender),
            "stream-1".to_string(),
            "media:test".to_string(),
            MessageId::new_uuid(),
            None,
            DEFAULT_MAX_CHUNK,
        );
        let ps = stream.progress_sender();
        stream.progress(1.0000001, "a hair past").unwrap();
        stream.progress(1.7, "past the end").unwrap();
        stream.progress(-0.5, "").unwrap();
        ps.progress(f32::INFINITY, "unbounded").unwrap();
        ps.progress(0.25, "a quarter").unwrap();
        assert_eq!(
            stream.run_with_keepalive(7.0, "loading", || 3).await.unwrap(),
            3
        );
        let sent: Vec<(Option<f32>, Option<String>)> = frames
            .lock()
            .unwrap()
            .iter()
            .filter(|frame| frame.log_level() == Some("progress"))
            .map(|frame| (frame.log_progress(), frame.log_message().map(str::to_string)))
            .collect();
        assert_eq!(
            sent,
            vec![
                (Some(1.0), Some("a hair past".to_string())),
                (Some(1.0), Some("past the end".to_string())),
                (Some(0.0), Some(String::new())),
                (Some(1.0), Some("unbounded".to_string())),
                (Some(0.25), Some("a quarter".to_string())),
            ],
            "each value is sent clamped; the keepalive sent no tick in its instant"
        );
        for frame in frames.lock().unwrap().iter() {
            frame.log_record().expect("every LOG a sender sends keeps the contract");
        }

        // The keepalive's own diagnostics may still arrive from its ticker
        // thread; what a refusal must not send is progress.
        let progress_sent = || {
            frames
                .lock()
                .unwrap()
                .iter()
                .filter(|frame| frame.log_level() == Some("progress"))
                .count()
        };
        let sent_before = progress_sent();
        for refused in [
            stream.progress(f32::NAN, "nothing"),
            ps.progress(f32::NAN, "nothing"),
            stream.run_with_keepalive(f32::NAN, "loading", || ()).await,
        ] {
            match refused {
                Err(RuntimeError::Handler(detail)) => {
                    assert!(detail.contains("progress of NaN"), "{detail}")
                }
                other => panic!("a NaN progress must be refused, got {other:?}"),
            }
        }
        assert_eq!(progress_sent(), sent_before, "a refused progress sends nothing");
    }

    /// Verify get_own_memory_mb returns non-zero values on macOS.
    /// This function calls proc_pid_rusage(getpid()) which must always work —
    /// even in a sandbox. If it returns None on macOS, the self-reporting
    /// mechanism is broken and cartridges will report 0 footprint.
    #[test]
    #[cfg(target_os = "macos")]
    // TEST1270: Runtime memory inspection returns non-negative resident and virtual memory values.
    fn test1270_get_own_memory_mb_returns_values() {
        let result = get_own_memory_mb();
        assert!(
            result.is_some(),
            "proc_pid_rusage(getpid()) must succeed on macOS"
        );
        let (footprint_mb, rss_mb) = result.unwrap();
        // A running test process should use at least some memory
        assert!(
            rss_mb > 0,
            "RSS should be non-zero for a running process, got {}",
            rss_mb
        );
        // Footprint should also be non-zero (it's the physical memory charged to us)
        assert!(
            footprint_mb > 0,
            "Footprint should be non-zero for a running process, got {}",
            footprint_mb
        );
    }

    /// Decode a CHUNK frame's payload as the CBOR Bytes value every scalar
    /// stream carries, returning the inner bytes.
    fn chunk_inner_bytes(frame: &Frame) -> Vec<u8> {
        let decoded: ciborium::Value =
            ciborium::from_reader(frame.payload.as_ref().expect("chunk has payload").as_slice())
                .expect("chunk payload is one CBOR value");
        match decoded {
            ciborium::Value::Bytes(b) => b,
            other => panic!("scalar chunk must be CBOR Bytes, got {other:?}"),
        }
    }

    // TEST8119: the coalescing AGE bound — a write arriving after the buffer's
    // oldest byte crossed COALESCE_MAX_AGE flushes the accumulated batch, so
    // steady token emission lags the wire by at most one write-gap; the tail
    // written after that flush ships with close(). Nothing is lost, order is
    // preserved, and the frame count is the batch count, not the write count.
    #[tokio::test]
    async fn test8119_coalesce_age_bound_flushes_on_next_write() {
        let (sender, frames) = MockFrameSender::new();
        let stream = OutputStream::new(
            Arc::new(sender),
            "stream-1".to_string(),
            "media:enc=utf8".to_string(),
            MessageId::new_uuid(),
            None,
            256_000,
        );
        stream.start(false, None).unwrap();

        stream.write(b"ab").await.unwrap();
        stream.write(b"cd").await.unwrap();
        // Cross the age bound, then write again: THIS write must flush all
        // three fragments as one chunk.
        tokio::time::sleep(COALESCE_MAX_AGE + std::time::Duration::from_millis(10)).await;
        stream.write(b"ef").await.unwrap();
        // A fresh fragment after the flush stays buffered until close.
        stream.write(b"gh").await.unwrap();
        stream.close().await.unwrap();

        let captured = frames.lock().unwrap();
        let chunks: Vec<_> = captured
            .iter()
            .filter(|f| f.frame_type == FrameType::Chunk)
            .collect();
        assert_eq!(
            chunks.len(),
            2,
            "one age-flushed batch + one close-flushed tail — never one frame per write"
        );
        assert_eq!(chunk_inner_bytes(chunks[0]), b"abcdef".to_vec());
        assert_eq!(chunk_inner_bytes(chunks[1]), b"gh".to_vec());
    }

    // TEST8120: the coalescing buffer is SHARED between an OutputStream and
    // its detached StreamSender (the blocking-thread token emitter), and a
    // non-Bytes emission is an ordering barrier: buffered bytes ship first.
    // close() on the OutputStream flushes bytes buffered through the sender —
    // the runtime's auto-close is what makes detached-sender coalescing
    // lossless.
    #[tokio::test]
    async fn test8120_stream_sender_shares_buffer_and_barriers_non_bytes() {
        let (sender, frames) = MockFrameSender::new();
        let stream = OutputStream::new(
            Arc::new(sender),
            "stream-1".to_string(),
            "media:enc=utf8".to_string(),
            MessageId::new_uuid(),
            None,
            256_000,
        );
        stream.start(false, None).unwrap();
        let ss = stream.stream_sender();

        // Buffered through the detached sender…
        ss.emit_cbor(&Value::Bytes(b"tok1".to_vec())).unwrap();
        ss.emit_cbor(&Value::Bytes(b"tok2".to_vec())).unwrap();
        // …a non-Bytes value must NOT overtake them: barrier-flush first.
        ss.emit_cbor(&Value::Integer(7.into())).unwrap();
        // …and bytes buffered after the barrier flush with close().
        ss.emit_cbor(&Value::Bytes(b"tok3".to_vec())).unwrap();
        stream.close().await.unwrap();

        let captured = frames.lock().unwrap();
        let chunks: Vec<_> = captured
            .iter()
            .filter(|f| f.frame_type == FrameType::Chunk)
            .collect();
        assert_eq!(chunks.len(), 3, "batch, barrier value, close-flushed tail");
        assert_eq!(chunk_inner_bytes(chunks[0]), b"tok1tok2".to_vec());
        let barrier: ciborium::Value =
            ciborium::from_reader(chunks[1].payload.as_ref().unwrap().as_slice()).unwrap();
        assert_eq!(barrier, ciborium::Value::Integer(7.into()));
        assert_eq!(chunk_inner_bytes(chunks[2]), b"tok3".to_vec());

        let end_pos = captured
            .iter()
            .position(|f| f.frame_type == FrameType::StreamEnd)
            .expect("STREAM_END present");
        let last_chunk_pos = captured
            .iter()
            .rposition(|f| f.frame_type == FrameType::Chunk)
            .unwrap();
        assert!(last_chunk_pos < end_pos, "tail ships before STREAM_END");
        let stream_end = &captured[end_pos];
        assert_eq!(
            stream_end.chunk_count,
            Some(3),
            "STREAM_END promises the coalesced count"
        );
    }

    /// The CBOR values of a stream's CHUNK payloads, in order.
    fn chunk_values(captured: &[Frame]) -> Vec<ciborium::Value> {
        captured
            .iter()
            .filter(|f| f.frame_type == FrameType::Chunk)
            .map(|f| ciborium::from_reader(f.payload.as_ref().unwrap().as_slice()).unwrap())
            .collect()
    }

    // TEST7189: An array emitted after bytes still in the coalescing buffer
    // does not overtake them: the bytes ship first, then the array's elements,
    // each its own chunk, and STREAM_END counts all three.
    #[tokio::test]
    async fn test7189_array_emission_is_an_ordering_barrier() {
        let (sender, frames) = MockFrameSender::new();
        let stream = OutputStream::new(
            Arc::new(sender),
            "stream-1".to_string(),
            "media:test".to_string(),
            MessageId::new_uuid(),
            None,
            256_000,
        );
        stream.start(false, None).unwrap();
        stream.write(b"abc").await.unwrap();
        stream
            .emit_cbor(&Value::Array(vec![Value::Integer(1.into()), Value::Integer(2.into())]))
            .await
            .unwrap();
        stream.close().await.unwrap();

        let captured = frames.lock().unwrap();
        assert_eq!(
            chunk_values(&captured),
            vec![
                Value::Bytes(b"abc".to_vec()),
                Value::Integer(1.into()),
                Value::Integer(2.into())
            ],
            "the buffered bytes ship before the array's elements"
        );
        let stream_end = captured
            .iter()
            .find(|f| f.frame_type == FrameType::StreamEnd)
            .expect("STREAM_END present");
        assert_eq!(stream_end.chunk_count, Some(3));
    }

    // TEST8212: StreamSender::emit_cbor splits a value exactly as
    // OutputStream::emit_cbor does: a text longer than max_chunk into pieces
    // cut on character boundaries, an array into its elements, a map into its
    // [key, value] pairs, and no chunk is longer than the split allows.
    #[tokio::test]
    async fn test8212_stream_sender_splits_as_output_stream_does() {
        let values = vec![
            Value::Text("aaaaaaaé bbbbbbbb cccc".to_string()),
            Value::Array(vec![Value::Integer(1.into()), Value::Text("x".into()), Value::Bool(true)]),
            Value::Map(vec![
                (Value::Text("a".into()), Value::Integer(1.into())),
                (Value::Text("b".into()), Value::Integer(2.into())),
            ]),
        ];
        let stream_of = || {
            let (sender, frames) = MockFrameSender::new();
            let stream = OutputStream::new(
                Arc::new(sender),
                "stream-1".to_string(),
                "media:test".to_string(),
                MessageId::new_uuid(),
                None,
                8,
            );
            stream.start(false, None).unwrap();
            (stream, frames)
        };

        let (by_output, output_frames) = stream_of();
        for value in &values {
            by_output.emit_cbor(value).await.unwrap();
        }
        by_output.close().await.unwrap();

        let (by_sender, sender_frames) = stream_of();
        let detached = by_sender.stream_sender();
        for value in &values {
            detached.emit_cbor(value).unwrap();
        }
        by_sender.close().await.unwrap();

        let from_output = chunk_values(&output_frames.lock().unwrap());
        let from_sender = chunk_values(&sender_frames.lock().unwrap());
        assert_eq!(from_sender, from_output, "both handles chunk alike");
        let texts: Vec<&String> = from_sender
            .iter()
            .filter_map(|v| if let Value::Text(t) = v { Some(t) } else { None })
            .collect();
        assert!(
            texts.iter().filter(|t| t.len() > 1).count() >= 3,
            "the text is split into three or more pieces: {from_sender:?}"
        );
        assert!(texts.iter().all(|t| t.len() <= 8), "no piece exceeds max_chunk: {texts:?}");
        assert_eq!(
            from_sender.len(),
            texts.len() - 1 + 3 + 2,
            "text pieces, three element chunks and two pair chunks: {from_sender:?}"
        );
    }

    // TEST351: frames cut short before their END are an error, not a stream
    // that finished.
    //
    // A cooperative cancel closes the request's input, and the demux took the
    // closed channel for the end of every stream: a handler saw its input end
    // normally and answered with whatever part had arrived. A peer response
    // cut short the same way read as a complete response.
    #[tokio::test]
    async fn test351_frames_cut_short_are_an_error() {
        let rid = MessageId::new_uuid();
        let payload = {
            let mut bytes = Vec::new();
            ciborium::into_writer(&ciborium::Value::Bytes(b"part".to_vec()), &mut bytes).unwrap();
            bytes
        };
        let chunk = Frame::chunk(rid.clone(), "arg0".into(), 0, payload.clone(), 0, Frame::compute_checksum(&payload));

        // A request's input, closed mid-stream.
        let (raw_tx, raw_rx) = crossbeam_channel::unbounded();
        raw_tx
            .send(Frame::stream_start(rid.clone(), "arg0".into(), "media:enc=utf8".into(), None))
            .unwrap();
        raw_tx.send(chunk.clone()).unwrap();
        let mut package = demux_multi_stream(raw_rx, None, None, None);
        let mut stream = package.recv().await.unwrap().unwrap();
        let (first, _) = stream.recv().await.unwrap().unwrap();
        assert_eq!(first, ciborium::Value::Bytes(b"part".to_vec()));
        drop(raw_tx);
        assert!(
            matches!(stream.recv().await, Some(Err(StreamError::Abandoned))),
            "an open stream whose input closed errors"
        );
        assert!(
            matches!(package.recv().await, Some(Err(StreamError::Abandoned))),
            "and so does the package"
        );

        // The same input with its END is a stream that finished.
        let (raw_tx, raw_rx) = crossbeam_channel::unbounded();
        raw_tx
            .send(Frame::stream_start(rid.clone(), "arg0".into(), "media:enc=utf8".into(), None))
            .unwrap();
        raw_tx.send(chunk.clone()).unwrap();
        raw_tx.send(Frame::stream_end(rid.clone(), "arg0".into(), 1)).unwrap();
        raw_tx.send(Frame::end(rid.clone(), None)).unwrap();
        drop(raw_tx);
        let mut package = demux_multi_stream(raw_rx, None, None, None);
        let mut stream = package.recv().await.unwrap().unwrap();
        assert!(stream.recv().await.unwrap().is_ok());
        assert!(stream.recv().await.is_none(), "a stream that reached STREAM_END ends");
        assert!(package.recv().await.is_none(), "an input that reached END ends");

        // A peer response, closed before its END.
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tx.send(Frame::stream_start(rid.clone(), "r".into(), "media:enc=utf8".into(), None)).unwrap();
        tx.send(Frame::chunk(rid.clone(), "r".into(), 0, payload.clone(), 0, Frame::compute_checksum(&payload)))
            .unwrap();
        drop(tx);
        let mut response = demux_peer_response(rx, None);
        assert!(matches!(response.recv().await, Some(PeerResponseItem::Data(Ok(_), _))));
        assert!(
            matches!(response.recv().await, Some(PeerResponseItem::Data(Err(StreamError::Abandoned), _))),
            "a peer response cut short errors"
        );
        assert!(response.recv().await.is_none());
    }

    // TEST373: a request's terminal is claimed exactly once, by its handler or
    // by a cancel.
    //
    // Both used to send: a handler finishing just as a cancel arrived had its
    // END followed by the cancel's ERR. Whoever claims first ends the request,
    // however many try at once.
    /// TEST12467: a live-feed reference is the input of a cap that takes the
    /// feed's content; an argument for some other media is still refused.
    ///
    /// A CLI run of a cap whose input is a live feed hands it the feed's
    /// selector, in the slot that carries the REFERENCE urn; the runtime
    /// resolves that into the content stream afterwards. The check that the
    /// input is present asked only for the content urn, so every such run
    /// was refused: `No argument found matching expected input media type
    /// 'media:feed-frames' in CBOR arguments`.
    #[test]
    fn test12467_a_live_feed_reference_is_the_caps_input() {
        let mut cap = Cap::new(
            crate::CapUrnBuilder::new()
                .marker("drain-feed")
                .in_spec("media:feed-frames")
                .out_spec("media:enc=utf8;feed-summary;fmt=json;record")
                .build()
                .unwrap(),
            "Drain Live Feed".to_string(),
            vec!["drain_feed".to_string()],
        );
        cap.args = vec![crate::CapArg {
            media_urn: "media:live;test-frames".to_string(),
            name: "input".to_string(),
            accepts: None,
            required: true,
            is_sequence: true,
            streaming: true,
            sources: vec![
                ArgSource::Stdin { stdin: "media:feed-frames".to_string() },
                ArgSource::Position { position: 0 },
            ],
            arg_description: None,
            default_value: None,
            metadata: None,
        }];
        let payload = |urn: &str| {
            let args = ciborium::Value::Array(vec![ciborium::Value::Map(vec![
                (
                    ciborium::Value::Text("media_urn".to_string()),
                    ciborium::Value::Text(urn.to_string()),
                ),
                (
                    ciborium::Value::Text("value".to_string()),
                    ciborium::Value::Bytes(br#"{"params":{"items":3}}"#.to_vec()),
                ),
            ])]);
            let mut bytes = Vec::new();
            ciborium::into_writer(&args, &mut bytes).unwrap();
            bytes
        };
        extract_effective_payload(&payload("media:live;test-frames"), Some("application/cbor"), &cap, true)
            .expect("a feed selector in the reference slot is the cap's input");
        let refused =
            extract_effective_payload(&payload("media:txt;textable"), Some("application/cbor"), &cap, true)
                .expect_err("an argument for other media is not the cap's input");
        assert!(refused.to_string().contains("media:feed-frames"), "{refused}");
    }

    #[test]
    fn test373_a_terminal_is_claimed_exactly_once() {
        for _ in 0..200 {
            let claim = TerminalClaim::open();
            let barrier = Arc::new(std::sync::Barrier::new(2));
            let handler = {
                let (claim, barrier) = (claim.clone(), barrier.clone());
                std::thread::spawn(move || {
                    barrier.wait();
                    claim.for_handler()
                })
            };
            barrier.wait();
            let cancel = claim.for_cancel();
            let handler = handler.join().unwrap();
            assert!(handler ^ cancel, "exactly one of them ends the request");
            assert!(!claim.for_handler() && !claim.for_cancel(), "and nobody after");
        }
    }
}
