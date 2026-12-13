//! In-Process Cartridge Host — Direct dispatch to FrameHandler trait objects
//!
//! Sits where CartridgeHostRuntime sits (connected to RelaySlave via local socket pair),
//! but routes requests to `Arc<dyn FrameHandler>` trait objects instead of cartridge binaries.
//!
//! ## Architecture
//!
//! ```text
//! RelaySlave ←→ InProcessCartridgeHost ←→ Handler A (streaming frames)
//!                                   ←→ Handler B (streaming frames)
//!                                   ←→ Handler C (streaming frames)
//! ```
//!
//! ## Design
//!
//! The host does NOT accumulate data. On REQ, it spawns a handler task with
//! channels for frame I/O. All continuation frames (STREAM_START, CHUNK, STREAM_END,
//! END) are forwarded to the handler. The handler processes frames natively —
//! streaming or accumulating as it sees fit.
//!
//! This matches how real cartridges work: CartridgeRuntime forwards frames to handlers,
//! and each handler decides how to consume/produce data.

use crate::bifaci::cartridge_runtime::{
    ChannelFrameSender, FrameSender, PeerCall, PeerInvoker, RuntimeError,
};
use crate::bifaci::frame::{FlowKey, Frame, FrameType, Limits, MessageId, SeqAssigner};
use crate::bifaci::io::{CborError, FrameReader, FrameWriter};
use crate::bifaci::relay_switch::RelayNotifyCapabilitiesPayload;
use crate::cap::caller::CapArgumentValue;
use crate::cap::definition::Cap;
use crate::standard::caps::{identity_urn, CAP_IDENTITY};
use crate::{CapUrn, MediaUrn};
use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

// =============================================================================
// FRAME HANDLER TRAIT
// =============================================================================

/// Handler for streaming frame-based requests.
///
/// Handlers receive input frames (STREAM_START, CHUNK, STREAM_END, END) via a
/// channel and send response frames via a ResponseWriter. The host never
/// accumulates — handlers decide how to process input (stream or accumulate).
///
/// Handlers can invoke other caps via `peer` (a PeerInvoker). This mirrors the
/// peer call mechanism in external cartridges: the handler sends a REQ frame
/// through the host, the relay routes it to the destination cap, and response
/// frames (including LOG frames with queue/progress status) flow back to the
/// handler through the PeerResponse.
///
/// For handlers that don't need streaming, use `accumulate_input()` to collect
/// all input streams into `Vec<CapArgumentValue>`.
#[async_trait]
pub trait FrameHandler: Send + Sync + std::fmt::Debug {
    /// Handle a streaming request.
    ///
    /// Called in a dedicated task for each incoming request. The handler reads
    /// input frames from `input` and sends response frames via `output`.
    /// The handler can invoke other caps via `peer`.
    ///
    /// The REQ frame has already been consumed by the host. `input` receives:
    /// STREAM_START, CHUNK, STREAM_END (per argument stream), then END.
    ///
    /// The handler MUST send a complete response: either response frames
    /// (STREAM_START + CHUNK(s) + STREAM_END + END) or an error (via `output.emit_error()`).
    ///
    /// `network` is the host's live policy (12.2 §Policy): a handler that
    /// reaches the network asks it before every call.
    async fn handle_request(
        &self,
        cap_urn: &str,
        input: mpsc::UnboundedReceiver<Frame>,
        output: ResponseWriter,
        peer: Arc<dyn PeerInvoker>,
        network: crate::bifaci::policy::NetworkAccess,
    );
}

// =============================================================================
// RESPONSE WRITER
// =============================================================================

/// Wraps an output channel with automatic request_id and routing_id stamping.
///
/// All frames sent via ResponseWriter get the correct request_id and routing_id
/// for relay routing. Seq is left at 0 — the wire writer's SeqAssigner handles it.
///
/// A response is labelled as a cartridge runtime labels it (13.2): by default
/// with what the served cap's effect derives, and with a label the handler
/// states only when it is inside the cap's declared output.
pub struct ResponseWriter {
    request_id: MessageId,
    routing_id: Option<MessageId>,
    tx: mpsc::UnboundedSender<Frame>,
    max_chunk: usize,
    /// The cap the request is served with.
    cap: CapUrn,
}

impl ResponseWriter {
    fn new(
        request_id: MessageId,
        routing_id: Option<MessageId>,
        tx: mpsc::UnboundedSender<Frame>,
        max_chunk: usize,
        cap: CapUrn,
    ) -> Self {
        Self {
            request_id,
            routing_id,
            tx,
            max_chunk,
            cap,
        }
    }

    /// The label a response opens with: the default the served cap's effect
    /// derives, or `label` when the cap lets a handler state it. `Err` is why
    /// it may not, naming both labels.
    fn response_label(&self, label: Option<&MediaUrn>) -> Result<String, String> {
        let default = crate::bifaci::cartridge_runtime::derive_response_media(&self.cap.to_string())
            .map_err(|e| e.to_string())?;
        match label {
            None => Ok(default),
            Some(stated) => {
                crate::bifaci::cartridge_runtime::LabelRule::for_main_output(&self.cap)
                    .check(&default, stated)?;
                Ok(stated.to_string())
            }
        }
    }

    /// Send a frame, stamping it with the request_id and routing_id.
    pub fn send(&self, mut frame: Frame) {
        frame.id = self.request_id.clone();
        frame.routing_id = self.routing_id.clone();
        frame.seq = 0; // SeqAssigner handles this
        let _ = self.tx.send(frame);
    }

    /// Max chunk size for this connection.
    pub fn max_chunk(&self) -> usize {
        self.max_chunk
    }

    /// Send a complete data response with metadata on STREAM_START.
    ///
    /// `label` is what the handler states the data is; `None` sends the label
    /// the served cap's effect derives. A label the cap does not let the
    /// handler state (outside a declared cap's `out=`, or any label for an
    /// `effect=none` or `effect=patch` cap) sends ERR `HANDLER_ERROR` naming
    /// both labels, in place of the response.
    pub fn emit_response_with_meta(
        &self,
        label: Option<&MediaUrn>,
        data: &[u8],
        meta: Option<crate::StreamMeta>,
    ) {
        let media_urn = match self.response_label(label) {
            Ok(media_urn) => media_urn,
            Err(refused) => return self.emit_error(crate::EngineCode::HandlerError.as_str(), &refused),
        };
        let stream_id = "result".to_string();

        let mut start = Frame::stream_start(
            MessageId::Uint(0),
            stream_id.clone(),
            media_urn,
            Some(false),
        );
        start.meta = meta;
        self.send(start);

        if data.is_empty() {
            let mut cbor_payload = Vec::new();
            ciborium::into_writer(&ciborium::Value::Bytes(Vec::new()), &mut cbor_payload)
                .expect("BUG: CBOR encode empty bytes");
            let checksum = Frame::compute_checksum(&cbor_payload);
            self.send(Frame::chunk(
                MessageId::Uint(0),
                stream_id.clone(),
                0,
                cbor_payload,
                0,
                checksum,
            ));
            self.send(Frame::stream_end(MessageId::Uint(0), stream_id, 1));
        } else {
            let chunks: Vec<&[u8]> = data.chunks(self.max_chunk).collect();
            let chunk_count = chunks.len() as u64;
            for (i, chunk_data) in chunks.iter().enumerate() {
                let mut cbor_payload = Vec::new();
                ciborium::into_writer(
                    &ciborium::Value::Bytes(chunk_data.to_vec()),
                    &mut cbor_payload,
                )
                .expect("BUG: CBOR encode chunk bytes");
                let checksum = Frame::compute_checksum(&cbor_payload);
                self.send(Frame::chunk(
                    MessageId::Uint(0),
                    stream_id.clone(),
                    0,
                    cbor_payload,
                    i as u64,
                    checksum,
                ));
            }
            self.send(Frame::stream_end(
                MessageId::Uint(0),
                stream_id,
                chunk_count,
            ));
        }

        self.send(Frame::end_ok(MessageId::Uint(0), None));
    }

    /// Send a complete data response: STREAM_START + CBOR-encoded CHUNK(s) + STREAM_END + END.
    /// `label` as [`emit_response_with_meta`](Self::emit_response_with_meta).
    pub fn emit_response(&self, label: Option<&MediaUrn>, data: &[u8]) {
        self.emit_response_with_meta(label, data, None);
    }

    /// Send a list response: STREAM_START + one CHUNK per item + STREAM_END + END.
    ///
    /// Each item is CBOR-encoded and sent as a raw chunk payload (matching
    /// `OutputStream::emit_list_item` semantics). The receiver concatenates
    /// payloads to produce an RFC 8742 CBOR sequence — one self-delimiting
    /// CBOR value per item.
    ///
    /// This differs from `emit_response`, which wraps each chunk in `Bytes()`.
    /// `emit_list_response` is for list-typed cap outputs where the executor's
    /// list path expects a CBOR sequence without transport wrapping.
    ///
    /// `label` as [`emit_response_with_meta`](Self::emit_response_with_meta):
    /// one label for the whole sequence, the least type holding every item.
    pub fn emit_list_response(&self, label: Option<&MediaUrn>, items: &[ciborium::Value]) {
        self.emit_list_response_with_metas(label, items, &[]);
    }

    /// Emit a sequence response with optional per-item metadata.
    /// Each item in `item_metas` corresponds to the item at the same index.
    /// If `item_metas` is shorter than `items`, remaining items get no meta.
    pub fn emit_list_response_with_metas(
        &self,
        label: Option<&MediaUrn>,
        items: &[ciborium::Value],
        item_metas: &[Option<crate::StreamMeta>],
    ) {
        let media_urn = match self.response_label(label) {
            Ok(media_urn) => media_urn,
            Err(refused) => return self.emit_error(crate::EngineCode::HandlerError.as_str(), &refused),
        };
        let stream_id = "result".to_string();

        self.send(Frame::stream_start(
            MessageId::Uint(0),
            stream_id.clone(),
            media_urn,
            Some(true),
        ));

        for (i, item) in items.iter().enumerate() {
            let mut cbor_payload = Vec::new();
            ciborium::into_writer(item, &mut cbor_payload).expect("BUG: CBOR encode list item");
            let checksum = Frame::compute_checksum(&cbor_payload);
            let mut chunk = Frame::chunk(
                MessageId::Uint(0),
                stream_id.clone(),
                0,
                cbor_payload,
                i as u64,
                checksum,
            );
            if let Some(Some(meta)) = item_metas.get(i) {
                chunk.meta = Some(meta.clone());
            }
            self.send(chunk);
        }

        self.send(Frame::stream_end(
            MessageId::Uint(0),
            stream_id,
            items.len() as u64,
        ));
        self.send(Frame::end_ok(MessageId::Uint(0), None));
    }

    /// Send an error response.
    pub fn emit_error(&self, code: &str, message: &str) {
        self.send(Frame::err(
            MessageId::Uint(0),
            code,
            crate::failure::AttributionClass::Internal,
            message,
            None,
        ));
    }
}

// =============================================================================
// PEER INVOCATION FOR IN-PROCESS HANDLERS
// =============================================================================

/// Tracks a pending peer request from an in-process handler.
/// The main read loop routes response frames to the sender channel.
struct PendingPeerRequest {
    sender: mpsc::UnboundedSender<Frame>,
    origin_request_id: MessageId,
}

/// PeerInvoker implementation for in-process handlers.
///
/// Sends REQ frames through the host's write channel (same channel used for
/// handler responses). The host's main read loop routes response frames back
/// to the PeerCall's receiver via the pending_peer_requests map.
struct InProcessPeerInvoker {
    write_tx: mpsc::UnboundedSender<Frame>,
    pending_requests: Arc<Mutex<HashMap<MessageId, PendingPeerRequest>>>,
    origin_request_id: MessageId,
    max_chunk: usize,
}

#[async_trait]
impl PeerInvoker for InProcessPeerInvoker {
    fn call(&self, cap_urn: &str) -> Result<PeerCall, RuntimeError> {
        let request_id = MessageId::new_uuid();

        // Create channel for response frames
        let (sender, receiver) = mpsc::unbounded_channel();

        // Register before sending REQ
        {
            let mut pending = self.pending_requests.lock().unwrap();
            pending.insert(
                request_id.clone(),
                PendingPeerRequest {
                    sender,
                    origin_request_id: self.origin_request_id.clone(),
                },
            );
        }

        // Send REQ frame through the host's write channel, stamped with parent_rid for cancel cascade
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
        self.write_tx.send(req_frame).map_err(|_| {
            self.pending_requests.lock().unwrap().remove(&request_id);
            RuntimeError::PeerRequest("Host write channel closed".to_string())
        })?;

        // Create FrameSender for PeerCall's arg OutputStreams
        let sender_arc: Arc<dyn FrameSender> = Arc::new(ChannelFrameSender {
            tx: self.write_tx.clone(),
            drops: Arc::new(crate::bifaci::stats::DropCounters::new()),
        });

        Ok(PeerCall {
            sender: sender_arc,
            request_id,
            max_chunk: self.max_chunk,
            response_rx: Some(receiver),
            // In-process dispatch shares one address space — frames land in
            // handler channels directly, so peer args are uncredited here.
            credit_router: None,
            initial_credit: crate::bifaci::frame::DEFAULT_INITIAL_CREDIT,
        })
    }
}

// =============================================================================
// INPUT ACCUMULATION UTILITY
// =============================================================================

/// Accumulate all input streams from a frame channel into CapArgumentValues.
///
/// Reads frames until END. CBOR-decodes chunk payloads to extract raw bytes.
/// For handlers that don't need streaming — they accumulate all input, process,
/// then emit a response.
///
/// Returns Err on CBOR decode failure (protocol violation), and when the input
/// does not reach its END: an ERR from upstream, or the host closing the input
/// because the request was cancelled or its connection ended. Incomplete input
/// is never returned as if it were the request's arguments.
///
/// Accumulate input frames into argument values and request-level metadata.
///
/// Returns `(args, meta)` where `meta` is the stream metadata from the first
/// input stream's STREAM_START frame. In a ForEach body, this carries
/// provenance context (e.g., "title": "page_3") from the upstream producer.
pub async fn accumulate_input(
    input: &mut mpsc::UnboundedReceiver<Frame>,
) -> Result<(Vec<CapArgumentValue>, Option<crate::StreamMeta>), String> {
    let mut streams: Vec<(String, String, Vec<u8>)> = Vec::new(); // (stream_id, media_urn, data)
    let mut active: HashMap<String, usize> = HashMap::new();
    let mut request_meta: Option<crate::StreamMeta> = None;
    let mut ended = false;

    while let Some(frame) = input.recv().await {
        match frame.frame_type {
            FrameType::StreamStart => {
                let sid = frame.stream_id.clone().unwrap_or_default();
                let media_urn = frame.media_urn.clone().unwrap_or_default();
                // Capture meta from the first input stream
                if request_meta.is_none() {
                    request_meta = frame.meta.clone();
                }
                let idx = streams.len();
                streams.push((sid.clone(), media_urn, Vec::new()));
                active.insert(sid, idx);
            }
            FrameType::Chunk => {
                let sid = frame.stream_id.clone().unwrap_or_default();
                if let Some(&idx) = active.get(&sid) {
                    if let Some(payload) = &frame.payload {
                        // CBOR-decode chunk payload to extract raw bytes
                        let value: ciborium::Value =
                            ciborium::from_reader(&payload[..]).map_err(|e| {
                                format!(
                                    "chunk payload is not valid CBOR (stream={}, {} bytes): {}",
                                    sid,
                                    payload.len(),
                                    e
                                )
                            })?;
                        match value {
                            ciborium::Value::Bytes(b) => streams[idx].2.extend_from_slice(&b),
                            ciborium::Value::Text(s) => {
                                streams[idx].2.extend_from_slice(s.as_bytes())
                            }
                            other => {
                                return Err(format!(
                                    "unexpected CBOR type in chunk payload: {:?}",
                                    other
                                ));
                            }
                        }
                    }
                }
            }
            FrameType::StreamEnd => {} // nothing to do
            FrameType::End => {
                ended = true;
                break;
            }
            FrameType::Err => return Err(abandoned_by_err(&frame)),
            _ => {} // ignore unexpected frame types
        }
    }
    if !ended {
        return Err(INPUT_ENDED_WITHOUT_END.to_string());
    }

    let args = streams
        .into_iter()
        .map(|(_, media_urn, data)| CapArgumentValue::new(media_urn, data))
        .collect();
    Ok((args, request_meta))
}

// =============================================================================
// BUILT-IN IDENTITY HANDLER
// =============================================================================

/// Why a request's input stopped before its END: the host closed it, because
/// the request was cancelled or the connection ended. Its arguments are
/// incomplete, and answering them would answer a request that no longer
/// exists — the cancel bug was a handler responding with whatever had arrived.
pub const INPUT_ENDED_WITHOUT_END: &str =
    "the request's input ended before its END: the request was cancelled or its connection closed";

/// An ERR from upstream for a request whose input was still arriving.
fn abandoned_by_err(frame: &Frame) -> String {
    format!(
        "the request failed upstream before its input was complete: {}: {}",
        frame.error_code().unwrap_or("ERR"),
        frame.error_message().unwrap_or("")
    )
}

/// Identity handler: raw byte passthrough (no CBOR decode/encode).
///
/// Echoes all accumulated chunk payloads back as-is. This is the protocol-level
/// identity verification — it proves the transport works end-to-end.
#[derive(Debug)]
struct IdentityHandler;

#[async_trait]
impl FrameHandler for IdentityHandler {
    async fn handle_request(
        &self,
        _cap_urn: &str,
        mut input: mpsc::UnboundedReceiver<Frame>,
        output: ResponseWriter,
        _peer: Arc<dyn PeerInvoker>,
        _network: crate::bifaci::policy::NetworkAccess,
    ) {
        // Accumulate raw payload bytes (no CBOR decode — identity is raw passthrough)
        let mut data = Vec::new();
        let mut ended = false;
        while let Some(frame) = input.recv().await {
            match frame.frame_type {
                FrameType::Chunk => {
                    if let Some(p) = &frame.payload {
                        data.extend_from_slice(p);
                    }
                }
                FrameType::End => {
                    ended = true;
                    break;
                }
                // The request failed upstream: it is over, and has no answer.
                FrameType::Err => return,
                _ => {} // STREAM_START, STREAM_END — skip
            }
        }
        // Input that stopped before its END belongs to a request that was
        // cancelled or whose connection closed. Echoing what had arrived would
        // answer a request that no longer exists.
        if !ended {
            return;
        }

        // Echo back as a single stream (raw bytes, no CBOR encode)
        let stream_id = "identity".to_string();
        output.send(Frame::stream_start(
            MessageId::Uint(0),
            stream_id.clone(),
            "media:".to_string(),
            Some(false),
        ));

        let checksum = Frame::compute_checksum(&data);
        output.send(Frame::chunk(
            MessageId::Uint(0),
            stream_id.clone(),
            0,
            data,
            0,
            checksum,
        ));

        output.send(Frame::stream_end(MessageId::Uint(0), stream_id, 1));
        output.send(Frame::end_ok(MessageId::Uint(0), None));
    }
}

// =============================================================================
// IN-PROCESS CARTRIDGE HOST
// =============================================================================

/// Entry for a registered in-process handler.
struct HandlerEntry {
    #[allow(dead_code)]
    name: String,
    caps: Vec<Cap>,
    handler: Arc<dyn FrameHandler>,
}

/// Identity values an `InProcessCartridgeHost` advertises in its
/// RelayNotify payload. The host has no on-disk cartridge directory,
/// so the embedding application must supply the same four-tuple identity
/// (`registry_url`, `channel`, `id`, `version`) it would have read
/// from a cartridge.json — plus a content-derived `sha256` so the
/// engine treats the in-process cartridge indistinguishably from any
/// other installed cartridge.
///
/// The fields propagate verbatim into the RelayNotify
/// `installed_cartridges[*]` entry. Engine-side consumers (e.g.
/// `CapService::get_installed_cartridges`) that key by id-version and
/// require a non-empty sha256 will then accept the in-process entry
/// without special cases.
#[derive(Debug, Clone)]
pub struct InProcessHostIdentity {
    /// Registry URL the embedding binary was built for. `None` ⇔ dev
    /// build. Pass through verbatim from the binary's compile-time
    /// `option_env!("MFR_CARTRIDGE_REGISTRY_URL")` (or equivalent).
    pub registry_url: Option<String>,
    /// Channel the embedding binary was built for. Comes from the
    /// same compile-time constant the embedding binary uses to
    /// validate sibling-cartridge channels.
    pub channel: crate::bifaci::cartridge_repo::CartridgeChannel,
    /// Stable id for this host. Should match `CARGO_PKG_NAME`-style
    /// canonical lowercase identity that is unique per binary.
    pub id: String,
    /// Version of the embedding binary. Pass through verbatim from
    /// `env!("CARGO_PKG_VERSION")` or equivalent.
    pub version: String,
    /// Content-derived hash of the host. The engine asserts this is
    /// non-empty; supply the binary's content sha256 (or any
    /// stable-per-build digest) so the in-process entry has a real
    /// identity hash like an on-disk cartridge.
    pub sha256: String,
}

impl InProcessHostIdentity {
    /// The identity the switch addresses this host's calls to: an
    /// in-process host is one cartridge.
    pub fn address(&self) -> crate::bifaci::relay_switch::CartridgeAddress {
        crate::bifaci::relay_switch::CartridgeAddress {
            registry_url: self.registry_url.clone(),
            channel: self.channel,
            id: self.id.clone(),
            version: self.version.clone(),
            sha256: self.sha256.clone(),
        }
    }

    /// Identity values for unit/integration tests. Carries a
    /// fixed-bytes sha256 so the engine's non-empty-hash assertion
    /// passes; channel and version are stable test defaults. Tests
    /// that need to distinguish multiple in-process hosts pass
    /// distinct ids via this builder.
    pub fn for_test(id: impl Into<String>) -> Self {
        Self {
            registry_url: None,
            channel: crate::bifaci::cartridge_repo::CartridgeChannel::Release,
            id: id.into(),
            version: "0.0.0-test".to_string(),
            sha256: "0000000000000000000000000000000000000000000000000000000000000000".to_string(),
        }
    }
}

/// A cartridge host that dispatches to in-process FrameHandler implementations.
///
/// Speaks the Frame protocol to a RelaySlave, but routes requests to
/// `Arc<dyn FrameHandler>` trait objects via frame channels — no accumulation
/// at the host level, handlers own the streaming.
pub struct InProcessCartridgeHost {
    identity: InProcessHostIdentity,
    handlers: Vec<HandlerEntry>,
}

impl std::fmt::Debug for InProcessCartridgeHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InProcessCartridgeHost")
            .field("identity_id", &self.identity.id)
            .field("identity_version", &self.identity.version)
            .field("handler_count", &self.handlers.len())
            .finish()
    }
}

impl InProcessCartridgeHost {
    /// Create a new in-process cartridge host with the given handlers.
    ///
    /// `identity` declares the host's on-the-wire identity (the
    /// embedding binary supplies it; see `InProcessHostIdentity`).
    /// Each handler is a tuple of (name, caps, handler).
    pub fn new(
        identity: InProcessHostIdentity,
        handlers: Vec<(String, Vec<Cap>, Arc<dyn FrameHandler>)>,
    ) -> Self {
        let handlers = handlers
            .into_iter()
            .map(|(name, caps, handler)| HandlerEntry {
                name,
                caps,
                handler,
            })
            .collect();
        Self { identity, handlers }
    }

    /// Build the aggregate RelayNotify manifest payload.
    ///
    /// The host has no on-disk cartridge directory, but the embedder
    /// supplies an `InProcessHostIdentity` that mirrors a real
    /// cartridge install's identity tuple. We assemble one
    /// `InstalledCartridgeRecord` from that and put every
    /// handler-contributed cap into its lone cap group. The wire
    /// format is symmetric with out-of-process hosts: the engine
    /// reads `cap_groups` from `installed_cartridges` and derives the
    /// flat cap list itself.
    fn build_manifest(&self) -> Vec<u8> {
        use crate::bifaci::manifest::CapGroup as ManifestCapGroup;
        use crate::bifaci::relay_switch::InstalledCartridgeRecord;

        // Collect all handler caps; prepend the identity cap exactly once.
        let identity = identity_urn();
        let mut caps: Vec<Cap> = vec![crate::standard::caps::identity_cap()];
        for entry in &self.handlers {
            for cap in &entry.caps {
                if !cap.urn.is_equivalent(&identity) {
                    caps.push(cap.clone());
                }
            }
        }

        let cap_urn_list: Vec<String> = caps.iter().map(|c| c.urn.to_string()).collect();
        let cartridge = InstalledCartridgeRecord {
            registry_url: self.identity.registry_url.clone(),
            channel: self.identity.channel,
            id: self.identity.id.clone(),
            version: self.identity.version.clone(),
            sha256: self.identity.sha256.clone(),
            cap_groups: vec![ManifestCapGroup {
                name: self.identity.id.clone(),
                caps,
                adapter_urns: Vec::new(),
            }],
            attachment_error: None,
            runtime_stats: Some(crate::bifaci::relay_switch::CartridgeRuntimeStats {
                running: true,
                // In-process handlers are task-backed and have no fixed
                // concurrency ceiling: every pool is unlimited, at rest at
                // manifest-build time.
                pools: Self::pool_states_snapshot(&cap_urn_list, &HashMap::new()),
                pid: Some(std::process::id()),
                active_request_count: 0,
                peer_request_count: 0,
                memory_footprint_mb: 0,
                memory_rss_mb: 0,
                last_heartbeat_unix_seconds: None,
                restart_count: 0,
                protocol_drops_total: None,
                protocol_stragglers_total: None,
                protocol_overruns_total: None,
            }),
            // In-process cartridges have no on-disk presence to
            // inspect and no registry to verify against — the
            // embedder constructed them directly. They are
            // operational from the moment the host advertises them.
            lifecycle: crate::bifaci::relay_switch::CartridgeLifecycle::Operational,
        };

        let payload = RelayNotifyCapabilitiesPayload::new(vec![cartridge]);
        serde_json::to_vec(&payload)
            .expect("BUG: InProcessCartridgeHost RelayNotify payload must serialize")
    }

    /// Every handler's caps as parsed values, in handler order and then each
    /// handler's cap order, with the owning handler's index at the same
    /// position.
    fn registered_caps(handlers: &[HandlerEntry]) -> (Vec<CapUrn>, Vec<usize>) {
        let mut caps = Vec::new();
        let mut owners = Vec::new();
        for (idx, entry) in handlers.iter().enumerate() {
            for cap in &entry.caps {
                caps.push(cap.urn.clone());
                owners.push(idx);
            }
        }
        (caps, owners)
    }

    /// The handler that serves `request`, and the cap it serves it with.
    ///
    /// The proved selection (`CapUrn::select`): least ranking key; of equal
    /// keys, the first registered.
    fn find_handler_for_cap(
        caps: &[CapUrn],
        owners: &[usize],
        request: &CapUrn,
    ) -> Option<(usize, CapUrn)> {
        CapUrn::select(caps, request).map(|i| (owners[i], caps[i].clone()))
    }

    /// The host's full pool-state map: one at-rest singleton per advertised
    /// cap plus the mandatory `all` pool, with live per-cap active counts.
    /// In-process handlers are task-backed with no fixed concurrency
    /// ceiling, so every capacity is 0 (unlimited) and nothing ever queues.
    fn pool_states_snapshot(
        cap_urns: &[String],
        serving: &HashMap<MessageId, String>,
    ) -> crate::bifaci::pools::PoolStates {
        let mut states = crate::bifaci::pools::PoolStates::new();
        let mut all_active: u64 = 0;
        for cap in cap_urns {
            let active = serving.values().filter(|c| *c == cap).count() as u64;
            all_active += active;
            states.insert(
                cap.clone(),
                crate::bifaci::pools::PoolState {
                    declared: 0,
                    configured: 0,
                    available: None,
                    active,
                    queued: 0,
                    caps: Vec::new(),
                },
            );
        }
        states.insert(
            crate::bifaci::pools::POOL_ALL.to_string(),
            crate::bifaci::pools::PoolState {
                declared: 0,
                configured: 0,
                available: None,
                active: all_active,
                queued: 0,
                caps: cap_urns.to_vec(),
            },
        );
        states
    }

    /// Run the host. Returns when the local connection closes.
    ///
    /// `local_read` / `local_write` connect to the RelaySlave's local side.
    pub async fn run<
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    >(
        self,
        local_read: R,
        local_write: W,
    ) -> Result<(), CborError> {
        let mut reader = FrameReader::new(local_read);

        // Writer runs in a separate task with SeqAssigner
        let (write_tx, mut write_rx) = mpsc::unbounded_channel::<Frame>();
        let writer_task = tokio::spawn(async move {
            use crate::formal::bifaci::request::{write, Write};
            let mut writer = FrameWriter::new(local_write);
            let mut seq_assigner = SeqAssigner::new();
            // A request has one terminal. Whether a frame is written, and
            // whether writing it ends its flow, is the proved model's
            // decision (L4), the same one the cartridge runtime's writer
            // makes: a handler still emitting after a Cancel's ERR, or a
            // Cancel arriving after the handler's END, produces post-terminal
            // frames, and those are suppressed here, never written.
            let mut terminated = crate::bifaci::stats::TerminatedFlows::new(1024);
            let stragglers = crate::bifaci::stats::StragglerCounters::new();

            while let Some(mut frame) = write_rx.recv().await {
                let key = FlowKey::from_frame(&frame);
                let ends = match write(terminated.contains(&key), frame.frame_type.model()) {
                    Write::Send { ends } => ends,
                    Write::Suppress => {
                        let total = stragglers.record(frame.frame_type);
                        tracing::debug!(
                            target: "in_process_host",
                            rid = ?frame.id,
                            ftype = frame.frame_type.as_str(),
                            straggler_total = total,
                            "post-terminal frame suppressed — END/ERR already written for this flow (L4)"
                        );
                        continue;
                    }
                };
                seq_assigner.assign(&mut frame);
                if let Err(e) = writer.write(&frame).await {
                    tracing::error!("[InProcessCartridgeHost] writer error: {}", e);
                    break;
                }
                if ends {
                    seq_assigner.remove(&key);
                    terminated.insert(key);
                }
            }
        });

        // Send initial RelayNotify with aggregate caps
        let manifest = self.build_manifest();
        let notify = Frame::relay_notify(&manifest, &Limits::default());
        write_tx
            .send(notify)
            .map_err(|_| CborError::Protocol("writer channel closed on startup".into()))?;

        // The one cartridge this host is, as the switch addresses it.
        let address = self.identity.address();

        // Move handlers to Arc for sharing with handler tasks
        let handlers = Arc::new(self.handlers);
        let (registered_caps, owners) = Self::registered_caps(&handlers);

        // Advertised caps (canonical URNs) — the singleton pool roster.
        let mut advertised_caps: Vec<String> = vec![CAP_IDENTITY.to_string()];
        for entry in handlers.iter() {
            for cap in &entry.caps {
                let urn = cap.urn.to_string();
                if !advertised_caps.contains(&urn) {
                    advertised_caps.push(urn);
                }
            }
        }
        // Live per-request cap attribution for pool `active` counts:
        // request_id → registered cap URN, removed when the handler task
        // completes (or the request is cancelled).
        let serving: Arc<Mutex<HashMap<MessageId, String>>> =
            Arc::new(Mutex::new(HashMap::new()));
        // Operator `configured` overlay delivered via heartbeat probes.
        // The in-process host enforces nothing itself (handlers are
        // task-backed); reporting the configured values back in the pool
        // map is what makes the ENGINE's admission enforce them.
        let mut configured_overlay: crate::bifaci::pools::DesiredCapacities =
            crate::bifaci::pools::DesiredCapacities::new();

        // Active request channels: request_id → input_tx for forwarding frames to handler
        let mut active: HashMap<MessageId, mpsc::UnboundedSender<Frame>> = HashMap::new();
        // Handler JoinHandles for per-request abort on Cancel
        let mut handler_handles: HashMap<MessageId, JoinHandle<()>> = HashMap::new();

        // Pending peer requests: peer_rid → sender for routing response frames back
        // Shared with InProcessPeerInvoker instances (handlers insert, main loop routes)
        let pending_peer_requests: Arc<Mutex<HashMap<MessageId, PendingPeerRequest>>> =
            Arc::new(Mutex::new(HashMap::new()));

        // Built-in identity handler
        let identity_handler: Arc<dyn FrameHandler> = Arc::new(IdentityHandler);
        // The switch's latest policy (12.2 §Policy), read live by every
        // handler; empty until the switch sends the first.
        let policy = crate::bifaci::policy::LivePolicy::unset();

        let max_chunk = Limits::default().max_chunk;

        // Main read loop — forward frames to handlers or peer response channels
        loop {
            let frame = match reader.read().await {
                Ok(Some(f)) => f,
                Ok(None) => {
                    break;
                }
                Err(e) => {
                    tracing::error!("[InProcessCartridgeHost] read error: {}", e);
                    break;
                }
            };

            match frame.frame_type {
                FrameType::Req => {
                    let rid = frame.id.clone();
                    let xid = frame.routing_id.clone();
                    let cap_urn = match &frame.cap {
                        Some(c) => c.clone(),
                        None => {
                            let mut err = Frame::err(
                                rid,
                                crate::EngineCode::ProtocolError.as_str(),
                                crate::failure::AttributionClass::Internal,
                                "REQ missing cap URN",
                                None,
                            );
                            err.routing_id = xid;
                            let _ = write_tx.send(err);
                            continue;
                        }
                    };

                    let parsed_cap = match CapUrn::from_string(&cap_urn) {
                        Ok(parsed) => parsed,
                        Err(e) => {
                            let mut err = Frame::err(
                                rid,
                                crate::EngineCode::InvalidRequest.as_str(),
                                crate::failure::AttributionClass::Internal,
                                &format!("REQ cap '{cap_urn}' is no cap URN: {e}"),
                                None,
                            );
                            err.routing_id = xid;
                            let _ = write_tx.send(err);
                            continue;
                        }
                    };

                    // The switch addresses every call to a cartridge, the
                    // identity probe included; this host is one, and serves
                    // only calls addressed to it. A REQ naming none, or naming
                    // one in words that are no address, did not come from a
                    // switch.
                    let mut frame = frame;
                    let named = frame
                        .meta
                        .as_mut()
                        .and_then(|meta| meta.remove(crate::bifaci::relay_switch::TARGET_CARTRIDGE_META));
                    if frame.meta.as_ref().is_some_and(|meta| meta.is_empty()) {
                        frame.meta = None;
                    }
                    let refusal = match named
                        .as_ref()
                        .map(crate::bifaci::relay_switch::CartridgeAddress::from_meta)
                    {
                        None => Some((
                            crate::EngineCode::ProtocolViolation.as_str(),
                            format!(
                                "request for '{cap_urn}' names no cartridge ('{}'): the switch addresses \
                                 every call to its cartridge",
                                crate::bifaci::relay_switch::TARGET_CARTRIDGE_META
                            ),
                        )),
                        Some(Err(e)) => Some((
                            crate::EngineCode::ProtocolViolation.as_str(),
                            format!("request for '{cap_urn}' {e}: the switch addresses every call to its cartridge"),
                        )),
                        Some(Ok(target)) if target != address => Some((
                            crate::EngineCode::CartridgeNotFound.as_str(),
                            format!("Cartridge '{target}' not found on this host"),
                        )),
                        Some(Ok(_)) => None,
                    };
                    if let Some((code, message)) = refusal {
                        let class = if code == crate::EngineCode::CartridgeNotFound.as_str() {
                            crate::failure::AttributionClass::Environment
                        } else {
                            crate::failure::AttributionClass::Internal
                        };
                        let mut err = Frame::err(rid, code, class, &message, None);
                        err.routing_id = xid;
                        let _ = write_tx.send(err);
                        continue;
                    }

                    // The identity cap, by equivalence.
                    let is_identity = parsed_cap.is_equivalent(&identity_urn());

                    // Nothing but the identity check is served before the
                    // switch's policy (12.2 §Policy): the switch sends one
                    // before anything it routes.
                    if !is_identity && policy.current().is_none() {
                        let mut err = Frame::err(
                            rid,
                            crate::EngineCode::ProtocolViolation.as_str(),
                            crate::failure::AttributionClass::Internal,
                            &format!(
                                "request for '{cap_urn}' arrived before the switch sent its policy"
                            ),
                            None,
                        );
                        err.routing_id = xid;
                        let _ = write_tx.send(err);
                        continue;
                    }

                    let (handler, served): (Arc<dyn FrameHandler>, CapUrn) = if is_identity
                    {
                        (Arc::clone(&identity_handler), identity_urn())
                    } else {
                        match Self::find_handler_for_cap(&registered_caps, &owners, &parsed_cap) {
                            Some((idx, registered)) => {
                                (Arc::clone(&handlers[idx].handler), registered)
                            }
                            None => {
                                // No registered handler for a dispatched cap
                                // is a deployment mismatch — Environment.
                                let mut err = Frame::err(
                                    rid,
                                    crate::EngineCode::NoHandler.as_str(),
                                    crate::failure::AttributionClass::Environment,
                                    &format!("no handler for cap: {}", cap_urn),
                                    None,
                                );
                                err.routing_id = xid;
                                let _ = write_tx.send(err);
                                continue;
                            }
                        }
                    };

                    // Create channel for forwarding frames to handler
                    let (input_tx, input_rx) = mpsc::unbounded_channel::<Frame>();
                    active.insert(rid.clone(), input_tx);

                    // Create peer invoker for this handler
                    let peer: Arc<dyn PeerInvoker> = Arc::new(InProcessPeerInvoker {
                        write_tx: write_tx.clone(),
                        pending_requests: pending_peer_requests.clone(),
                        origin_request_id: rid.clone(),
                        max_chunk,
                    });

                    // Spawn handler task
                    let registered_cap = if is_identity {
                        CAP_IDENTITY.to_string()
                    } else {
                        served.to_string()
                    };
                    let output = ResponseWriter::new(
                        rid.clone(),
                        xid.clone(),
                        write_tx.clone(),
                        max_chunk,
                        served,
                    );
                    let cap_urn_owned = cap_urn.clone();
                    let handler_rid = rid.clone();
                    serving
                        .lock()
                        .expect("serving mutex poisoned")
                        .insert(rid.clone(), registered_cap);
                    let serving_done = serving.clone();
                    let done_rid = rid.clone();
                    let network = crate::bifaci::policy::NetworkAccess::new(Arc::clone(&policy));
                    let handle = tokio::spawn(async move {
                        handler
                            .handle_request(&cap_urn_owned, input_rx, output, peer, network)
                            .await;
                        serving_done
                            .lock()
                            .expect("serving mutex poisoned")
                            .remove(&done_rid);
                    });
                    handler_handles.insert(handler_rid, handle);
                }

                // Continuation frames: forward to active request or peer response
                FrameType::StreamStart
                | FrameType::Chunk
                | FrameType::StreamEnd
                | FrameType::Log => {
                    // Try active request first (incoming request continuation)
                    if let Some(tx) = active.get(&frame.id) {
                        let _ = tx.send(frame);
                        continue;
                    }

                    // Try peer response (response to handler's peer call)
                    let pending = pending_peer_requests.lock().unwrap();
                    if let Some(pr) = pending.get(&frame.id) {
                        let _ = pr.sender.send(frame);
                    } else {
                        tracing::warn!("[InProcessCartridgeHost] {:?} rid={:?} not found in active or pending_peer_requests", frame.frame_type, frame.id);
                    }
                    drop(pending);
                }

                FrameType::End => {
                    // Try active request first — send END then remove
                    if let Some(tx) = active.remove(&frame.id) {
                        let rid = frame.id.clone();
                        let _ = tx.send(frame);
                        // Clean up handler handle (handler will exit naturally after receiving END)
                        handler_handles.remove(&rid);
                        continue;
                    }

                    // Try peer response — send END then remove
                    let mut pending = pending_peer_requests.lock().unwrap();
                    if let Some(pr) = pending.remove(&frame.id) {
                        let _ = pr.sender.send(frame);
                    }
                    drop(pending);
                }

                FrameType::Err => {
                    tracing::error!(
                        "[InProcessCartridgeHost] ERR received: rid={:?} code={:?} msg={:?}",
                        frame.id,
                        frame.error_code(),
                        frame.error_message()
                    );
                    // Try active request first — forward ERR then remove
                    if let Some(tx) = active.remove(&frame.id) {
                        let rid = frame.id.clone();
                        let _ = tx.send(frame);
                        handler_handles.remove(&rid);
                        continue;
                    }

                    // Try peer response
                    let mut pending = pending_peer_requests.lock().unwrap();
                    if let Some(pr) = pending.remove(&frame.id) {
                        let _ = pr.sender.send(frame);
                    }
                    drop(pending);
                }

                // The switch's policy: every handler reads it live.
                FrameType::Policy => match frame.host_policy() {
                    Some(Ok(new_policy)) => policy.set(new_policy),
                    Some(Err(why)) => {
                        tracing::error!("[InProcessCartridgeHost] {}", why);
                        break;
                    }
                    None => unreachable!("a Policy frame always answers host_policy"),
                },

                FrameType::CloseStream => {
                    // An in-process handler holds no live feed taps: a
                    // CloseStream has nothing to close and never aborts the
                    // request — it is logged and the request continues.
                    tracing::warn!(
                        target: "in_process_host",
                        rid = ?frame.id,
                        "[InProcessHost] CloseStream for a request with no live feed — nothing to close, request continues"
                    );
                    continue;
                }

                FrameType::Cancel => {
                    let target_rid = frame.id.clone();
                    let xid = frame.routing_id.clone();
                    // The attribution rides in meta like an ERR's; an
                    // unattributed Cancel is still a cancel.
                    let reason = frame
                        .cancel_reason()
                        .expect("a Cancel frame always yields a reason");

                    // Terminal ERR under the cancel's own cause, queued BEFORE
                    // the handler learns of the cancel: a handler that saw its
                    // input close first could fail and queue its own ERR ahead
                    // of this one, and the cancel's attribution would be the
                    // frame suppressed. Whatever the stopping handler emits
                    // after it — or the whole ERR, when the handler had
                    // already sent its END — is a post-terminal frame the
                    // writer suppresses (L4).
                    let mut err = Frame::err(
                        target_rid.clone(),
                        reason.terminal_code(),
                        reason.terminal_class(),
                        &reason.terminal_message(),
                        None,
                    );
                    err.routing_id = xid;
                    let _ = write_tx.send(err);

                    // Drop active sender → handler's input recv() returns None
                    active.remove(&target_rid);
                    serving
                        .lock()
                        .expect("serving mutex poisoned")
                        .remove(&target_rid);

                    // Abort handler JoinHandle
                    if let Some(handle) = handler_handles.remove(&target_rid) {
                        handle.abort();
                    }

                    // Cancel peer calls originating from this request
                    {
                        let mut pending = pending_peer_requests.lock().unwrap();
                        let peer_rids_to_cancel: Vec<MessageId> = pending
                            .iter()
                            .filter(|(_, pr)| pr.origin_request_id == target_rid)
                            .map(|(rid, _)| rid.clone())
                            .collect();
                        for peer_rid in &peer_rids_to_cancel {
                            pending.remove(peer_rid);
                            let cancel = Frame::cancel(peer_rid.clone(), &reason);
                            let _ = write_tx.send(cancel);
                        }
                    }

                }

                FrameType::Heartbeat => {
                    // The heartbeat is the capacity CONFIG channel (see
                    // cartridge_runtime): a probe may carry the operator's
                    // desired `configured` values. Validate the whole batch
                    // against the pool roster first — an unknown pool
                    // refuses it all with an ERR naming it.
                    if let Some(bytes) = frame.desired_capacity_bytes() {
                        let desired = match crate::bifaci::pools::decode_desired(bytes) {
                            Ok(desired) => desired,
                            Err(reason) => {
                                let err = Frame::err(
                                    frame.id,
                                    crate::EngineCode::UnknownPool.as_str(),
                                    crate::failure::AttributionClass::Internal,
                                    &format!("desired capacities refused: {reason}"),
                                    None,
                                );
                                let _ = write_tx.send(err);
                                continue;
                            }
                        };
                        if let Some(unknown) = desired.keys().find(|name| {
                            name.as_str() != crate::bifaci::pools::POOL_ALL
                                && !advertised_caps.contains(name)
                        }) {
                            let err = Frame::err(
                                frame.id,
                                crate::EngineCode::UnknownPool.as_str(),
                                crate::failure::AttributionClass::Internal,
                                &format!(
                                    "desired capacities refused: unknown pool '{unknown}'"
                                ),
                                None,
                            );
                            let _ = write_tx.send(err);
                            continue;
                        }
                        configured_overlay.extend(desired);
                    }
                    let mut states = Self::pool_states_snapshot(
                        &advertised_caps,
                        &serving.lock().expect("serving mutex poisoned"),
                    );
                    for (name, configured) in &configured_overlay {
                        states
                            .get_mut(name)
                            .expect("overlay pools validated on receipt")
                            .configured = *configured;
                    }
                    let mut response = Frame::heartbeat(frame.id.clone());
                    response.meta.get_or_insert_default().insert(
                        crate::bifaci::pools::META_POOLS.to_string(),
                        ciborium::Value::Bytes(crate::bifaci::pools::encode_pool_states(
                            &states,
                        )),
                    );
                    let _ = write_tx.send(response);
                }

                _ => {
                    // RelayNotify, RelayState, etc. — not expected from relay side
                }
            }
        }

        // Drop all active channels to signal handlers to exit
        active.clear();

        // Abort any remaining handler tasks
        for (_, handle) in handler_handles {
            handle.abort();
        }

        drop(write_tx);
        let _ = writer_task.await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bifaci::frame::CancelReason;
    use crate::bifaci::decode_chunk_payload;
    use crate::bifaci::io::{FrameReader, FrameWriter};
    use crate::bifaci::local_socket::UnixStream;
    use crate::Cap;
    use tokio::io::{BufReader, BufWriter};

    /// Address a REQ to the in-process host built with
    /// `InProcessHostIdentity::for_test(id)`, as the switch does.
    fn address_to(req: &mut Frame, id: &str) {
        InProcessHostIdentity::for_test(id).address().stamp(req);
    }

    /// Echo handler: accumulates input, echoes raw bytes back.
    #[derive(Debug)]
    struct EchoHandler;

    #[async_trait]
    impl FrameHandler for EchoHandler {
        async fn handle_request(
            &self,
            _cap_urn: &str,
            mut input: mpsc::UnboundedReceiver<Frame>,
            output: ResponseWriter,
            _peer: Arc<dyn PeerInvoker>,
            _network: crate::bifaci::policy::NetworkAccess,
        ) {
            match accumulate_input(&mut input).await {
                Ok((args, meta)) => {
                    let data: Vec<u8> = args.iter().flat_map(|a| a.value.clone()).collect();
                    output.emit_response_with_meta(None, &data, meta);
                }
                Err(e) => {
                    output.emit_error("ACCUMULATE_ERROR", &e);
                }
            }
        }
    }

    /// A handler that answers however its input ended: at END, or when the
    /// host closed its input. It stands for every handler that does not check
    /// — the host, not the handler, is what keeps a request to one terminal.
    /// `answered` is signalled once it has sent its answer.
    #[derive(Debug)]
    struct AnswersAnywayHandler {
        answered: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl FrameHandler for AnswersAnywayHandler {
        async fn handle_request(
            &self,
            _cap_urn: &str,
            mut input: mpsc::UnboundedReceiver<Frame>,
            output: ResponseWriter,
            _peer: Arc<dyn PeerInvoker>,
            _network: crate::bifaci::policy::NetworkAccess,
        ) {
            while let Some(frame) = input.recv().await {
                if frame.frame_type == FrameType::End {
                    break;
                }
            }
            output.emit_response(None, b"an answer");
            self.answered.notify_one();
        }
    }

    // TEST344: input that does not reach its END is refused, not returned as
    // the request's arguments.
    //
    // The host closes a handler's input when the request is cancelled or its
    // connection ends, and forwards an ERR from upstream. Each was accumulated
    // as if the request were complete, so a handler answered a request that
    // no longer existed, with whatever part of its input had arrived.
    #[tokio::test]
    async fn test344_accumulate_refuses_input_that_never_ended() {
        let rid = MessageId::new_uuid();
        let start = Frame::stream_start(rid.clone(), "arg0".into(), "media:text".into(), None);
        let payload = cbor_bytes_payload(b"part");
        let chunk = Frame::chunk(rid.clone(), "arg0".into(), 0, payload.clone(), 0, Frame::compute_checksum(&payload));

        // Closed before END: cancelled, or the connection went.
        let (tx, mut rx) = mpsc::unbounded_channel();
        tx.send(start.clone()).unwrap();
        tx.send(chunk.clone()).unwrap();
        drop(tx);
        let refused = accumulate_input(&mut rx).await.unwrap_err();
        assert_eq!(refused, INPUT_ENDED_WITHOUT_END);

        // An ERR from upstream.
        let (tx, mut rx) = mpsc::unbounded_channel();
        tx.send(start.clone()).unwrap();
        tx.send(Frame::err(rid.clone(), "UPSTREAM_DIED", crate::failure::AttributionClass::Internal, "the producer failed", None))
            .unwrap();
        let refused = accumulate_input(&mut rx).await.unwrap_err();
        assert!(refused.contains("UPSTREAM_DIED") && refused.contains("the producer failed"), "{refused}");

        // Reaching END is the request's arguments.
        let (tx, mut rx) = mpsc::unbounded_channel();
        tx.send(start).unwrap();
        tx.send(chunk).unwrap();
        tx.send(Frame::stream_end(rid.clone(), "arg0".into(), 1)).unwrap();
        tx.send(Frame::end(rid, None)).unwrap();
        drop(tx);
        let (args, _) = accumulate_input(&mut rx).await.unwrap();
        assert_eq!(args.len(), 1);
        assert_eq!(args[0].value, b"part");
    }

    // TEST345: once a request has its terminal, the host sends nothing more
    // for it.
    //
    // Two ways a request ended and more followed: a CANCEL arriving after the
    // handler finished, answered with a second terminal; and a CANCEL while
    // input was open, after which a handler that answers anyway sent its
    // response around the cancel's ERR. The ERR must be that request's only
    // frame.
    #[tokio::test]
    async fn test345_a_request_ends_once() {
        let cap_urn = "cap:in=\"media:text\";echo;out=\"media:text\"";
        // Runs `script` against a fresh host and returns every frame the host
        // sent for the request, up to the connection's end.
        async fn frames_for(
            cap_urn: &str,
            script: impl FnOnce(
                MessageId,
                FrameWriter<BufWriter<crate::bifaci::local_socket::OwnedWriteHalf>>,
                FrameReader<BufReader<crate::bifaci::local_socket::OwnedReadHalf>>,
                Arc<tokio::sync::Notify>,
            ) -> std::pin::Pin<
                Box<
                    dyn std::future::Future<
                            Output = (
                                Vec<Frame>,
                                FrameReader<BufReader<crate::bifaci::local_socket::OwnedReadHalf>>,
                            ),
                        > + Send,
                >,
            >,
        ) -> Vec<Frame> {
            let answered = Arc::new(tokio::sync::Notify::new());
            let handlers = vec![(
                "answers".to_string(),
                vec![make_test_cap("test", cap_urn)],
                Arc::new(AnswersAnywayHandler { answered: answered.clone() }) as Arc<dyn FrameHandler>,
            )];
            let host = InProcessCartridgeHost::new(InProcessHostIdentity::for_test("in-process-test"), handlers);
            let (host_sock, test_sock) = UnixStream::pair().unwrap();
            let (host_read, host_write) = host_sock.into_split();
            let (test_read, test_write) = test_sock.into_split();
            let host_task = tokio::spawn(async move { host.run(host_read, host_write).await });
            let mut reader = FrameReader::new(BufReader::new(test_read));
            let mut writer = FrameWriter::new(BufWriter::new(test_write));
            // The switch gives its policy before it routes anything (12.2 §Policy).
            writer.write(&Frame::policy(&crate::bifaci::policy::HostPolicy::new(crate::bifaci::policy::NetworkPolicy::Full))).await.unwrap();
            assert_eq!(reader.read().await.unwrap().unwrap().frame_type, FrameType::RelayNotify);

            let rid = MessageId::new_uuid();
            let (mut seen, mut reader) = script(rid.clone(), writer, reader, answered).await;
            // The script dropped its writer: the host ends, and everything it
            // sent is read to the connection's end.
            while let Some(frame) = reader.read().await.unwrap() {
                seen.push(frame);
            }
            host_task.await.unwrap().unwrap();
            seen.into_iter().filter(|f| f.id == rid).collect()
        }
        let open = |rid: &MessageId| {
            let mut req = Frame::req(rid.clone(), cap_urn, vec![], "application/cbor");
            address_to(&mut req, "in-process-test");
            req.routing_id = Some(MessageId::Uint(1));
            [req, Frame::stream_start(rid.clone(), "arg0".into(), "media:text".into(), None)]
        };

        // A CANCEL after the handler finished: the request's END stands alone.
        let after_end = frames_for(cap_urn, |rid, mut writer, mut reader, answered| {
            Box::pin(async move {
                for frame in open(&rid) {
                    writer.write(&frame).await.unwrap();
                }
                writer.write(&Frame::end(rid.clone(), None)).await.unwrap();
                answered.notified().await;
                let mut seen = Vec::new();
                loop {
                    let frame = reader.read().await.unwrap().unwrap();
                    let end = frame.id == rid && frame.frame_type == FrameType::End;
                    seen.push(frame);
                    if end {
                        break;
                    }
                }
                let mut cancel = Frame::cancel(MessageId::Uint(0), &CancelReason::user(false));
                cancel.id = rid;
                cancel.routing_id = Some(MessageId::Uint(1));
                writer.write(&cancel).await.unwrap();
                drop(writer);
                (seen, reader)
            })
        })
        .await;
        let types: Vec<FrameType> = after_end.iter().map(|f| f.frame_type).collect();
        assert_eq!(types.last(), Some(&FrameType::End), "{types:?}");
        assert_eq!(types.iter().filter(|t| **t == FrameType::Err).count(), 0, "a cancel after END adds no terminal: {types:?}");

        // A CANCEL while input is open: its ERR is the request's only frame.
        let cancelled = frames_for(cap_urn, |rid, mut writer, reader, _answered| {
            Box::pin(async move {
                for frame in open(&rid) {
                    writer.write(&frame).await.unwrap();
                }
                let mut cancel = Frame::cancel(MessageId::Uint(0), &CancelReason::user(false));
                cancel.id = rid;
                cancel.routing_id = Some(MessageId::Uint(1));
                writer.write(&cancel).await.unwrap();
                drop(writer);
                (Vec::new(), reader)
            })
        })
        .await;
        assert_eq!(cancelled.len(), 1, "{cancelled:?}");
        assert_eq!(cancelled[0].frame_type, FrameType::Err);
        assert_eq!(cancelled[0].error_code(), Some("CANCELLED"));
    }

    /// A cap of `urn_str`, selected by `alias`.
    fn make_test_cap(alias: &str, urn_str: &str) -> Cap {
        Cap {
            dims: Vec::new(),
            urn: CapUrn::from_string(urn_str).unwrap(),
            version: 1,
            title: "test".to_string(),
            cap_description: None,
            documentation: None,
            metadata: HashMap::new(),
            aliases: vec![alias.to_string()],
            is_abstract: false,
            args: Vec::new(),
            outputs: Vec::new(),
            metadata_json: None,
            registered_by: None,
            supported_model_types: Vec::new(),
        }
    }

    /// Build a CBOR-encoded chunk payload from raw bytes (matching build_request_frames).
    fn cbor_bytes_payload(data: &[u8]) -> Vec<u8> {
        let mut buf = Vec::new();
        ciborium::into_writer(&ciborium::Value::Bytes(data.to_vec()), &mut buf)
            .expect("BUG: CBOR encode");
        buf
    }

    // TEST6748: InProcessCartridgeHost routes REQ to matching handler and returns response
    #[tokio::test]
    async fn test6748_routes_req_to_handler() {
        let cap_urn = "cap:in=\"media:text\";echo;out=\"media:text\"";
        let cap = make_test_cap("test", cap_urn);
        let handlers = vec![(
            "echo".to_string(),
            vec![cap],
            Arc::new(EchoHandler) as Arc<dyn FrameHandler>,
        )];

        let host = InProcessCartridgeHost::new(
            InProcessHostIdentity::for_test("in-process-test"),
            handlers,
        );

        let (host_sock, test_sock) = UnixStream::pair().unwrap();
        let (host_read, host_write) = host_sock.into_split();
        let (test_read, test_write) = test_sock.into_split();

        let host_task = tokio::spawn(async move { host.run(host_read, host_write).await });

        let mut reader = FrameReader::new(BufReader::new(test_read));
        let mut writer = FrameWriter::new(BufWriter::new(test_write));
        // The switch gives its policy before it routes anything (12.2 §Policy).
        writer.write(&Frame::policy(&crate::bifaci::policy::HostPolicy::new(crate::bifaci::policy::NetworkPolicy::Full))).await.unwrap();

        // First frame should be RelayNotify with manifest
        let notify = reader.read().await.unwrap().unwrap();
        assert_eq!(notify.frame_type, FrameType::RelayNotify);
        let manifest = notify.relay_notify_manifest().unwrap();
        let payload: RelayNotifyCapabilitiesPayload = serde_json::from_slice(manifest).unwrap();
        let caps = payload.cap_urns();
        assert!(caps.len() >= 2); // identity + echo cap
        assert_eq!(caps[0], CAP_IDENTITY);
        // The InProcessCartridgeHost wraps its handlers in one synthetic
        // installed-cartridge entry so the wire schema (cap_groups inside
        // installed_cartridges) is satisfied.
        assert_eq!(payload.installed_cartridges.len(), 1);
        // The in-process host now declares whatever identity its
        // embedder supplied (we use `for_test("in-process-test")`
        // / `for_test("thumb-host")` etc above) — the manifest
        // round-trips that id verbatim, no synthetic placeholder.
        assert_eq!(payload.installed_cartridges[0].id, "in-process-test");

        // Send a REQ + STREAM_START + CHUNK (CBOR-encoded) + STREAM_END + END
        let rid = MessageId::new_uuid();
        let mut req = Frame::req(rid.clone(), cap_urn, vec![], "application/cbor");
        address_to(&mut req, "in-process-test");
        req.routing_id = Some(MessageId::Uint(1));
        writer.write(&req).await.unwrap();

        let ss = Frame::stream_start(
            rid.clone(),
            "arg0".to_string(),
            "media:text".to_string(),
            None,
        );
        writer.write(&ss).await.unwrap();

        let payload = cbor_bytes_payload(b"hello world");
        let checksum = Frame::compute_checksum(&payload);
        let chunk = Frame::chunk(rid.clone(), "arg0".to_string(), 0, payload, 0, checksum);
        writer.write(&chunk).await.unwrap();

        let se = Frame::stream_end(rid.clone(), "arg0".to_string(), 1);
        writer.write(&se).await.unwrap();

        let end = Frame::end(rid.clone(), None);
        writer.write(&end).await.unwrap();

        // Read response: STREAM_START + CHUNK (CBOR-encoded) + STREAM_END + END
        let resp_ss = reader.read().await.unwrap().unwrap();
        assert_eq!(resp_ss.frame_type, FrameType::StreamStart);
        assert_eq!(resp_ss.id, rid);
        assert_eq!(resp_ss.stream_id.as_deref(), Some("result"));
        // What a handler answers with is its cap's main output: the stream
        // names no output.
        assert_eq!(resp_ss.output_urn(), None);

        let resp_chunk = reader.read().await.unwrap().unwrap();
        assert_eq!(resp_chunk.frame_type, FrameType::Chunk);
        let resp_data = decode_chunk_payload(resp_chunk.payload.as_deref().unwrap()).unwrap();
        assert_eq!(resp_data, b"hello world");

        let resp_se = reader.read().await.unwrap().unwrap();
        assert_eq!(resp_se.frame_type, FrameType::StreamEnd);

        let resp_end = reader.read().await.unwrap().unwrap();
        assert_eq!(resp_end.frame_type, FrameType::End);

        drop(writer);
        drop(reader);
        host_task.await.unwrap().unwrap();
    }

    // TEST7201: every response stream the in-process host opens states its
    // cardinality: a handler's emit_response stream and the identity echo
    // each open with is_sequence false, so the engine's output audit can
    // hold them to the declared shape.
    #[tokio::test]
    async fn test7201_response_streams_state_is_sequence() {
        let cap_urn = "cap:in=\"media:text\";echo;out=\"media:text\"";
        let handlers = vec![(
            "echo".to_string(),
            vec![make_test_cap("test", cap_urn)],
            Arc::new(EchoHandler) as Arc<dyn FrameHandler>,
        )];
        let host = InProcessCartridgeHost::new(InProcessHostIdentity::for_test("in-process-test"), handlers);
        let (host_sock, test_sock) = UnixStream::pair().unwrap();
        let (host_read, host_write) = host_sock.into_split();
        let (test_read, test_write) = test_sock.into_split();
        let host_task = tokio::spawn(async move { host.run(host_read, host_write).await });
        let mut reader = FrameReader::new(BufReader::new(test_read));
        let mut writer = FrameWriter::new(BufWriter::new(test_write));
        writer.write(&Frame::policy(&crate::bifaci::policy::HostPolicy::new(crate::bifaci::policy::NetworkPolicy::Full))).await.unwrap();
        let _notify = reader.read().await.unwrap().unwrap();

        for (xid, cap, stream, media, payload) in [
            (1u64, cap_urn, "arg0", "media:text", cbor_bytes_payload(b"hello")),
            (2u64, CAP_IDENTITY, "identity-verify", "media:", crate::bifaci::io::identity_nonce()),
        ] {
            let rid = MessageId::new_uuid();
            let mut req = Frame::req(rid.clone(), cap, vec![], "application/cbor");
            address_to(&mut req, "in-process-test");
            req.routing_id = Some(MessageId::Uint(xid));
            writer.write(&req).await.unwrap();
            writer.write(&Frame::stream_start(rid.clone(), stream.to_string(), media.to_string(), None)).await.unwrap();
            let checksum = Frame::compute_checksum(&payload);
            writer.write(&Frame::chunk(rid.clone(), stream.to_string(), 0, payload, 0, checksum)).await.unwrap();
            writer.write(&Frame::stream_end(rid.clone(), stream.to_string(), 1)).await.unwrap();
            writer.write(&Frame::end(rid.clone(), None)).await.unwrap();

            let start = reader.read().await.unwrap().unwrap();
            assert_eq!(start.frame_type, FrameType::StreamStart, "{cap}");
            assert_eq!(start.is_sequence, Some(false), "{cap}: the response stream states it is scalar");
            loop {
                if reader.read().await.unwrap().unwrap().frame_type == FrameType::End {
                    break;
                }
            }
        }

        drop(writer);
        drop(reader);
        host_task.await.unwrap().unwrap();
    }

    /// Answers every request with an empty JSON list, labelled as it is told.
    #[derive(Debug)]
    struct LabellingHandler(Option<MediaUrn>);

    #[async_trait]
    impl FrameHandler for LabellingHandler {
        async fn handle_request(
            &self,
            _cap_urn: &str,
            mut input: mpsc::UnboundedReceiver<Frame>,
            output: ResponseWriter,
            _peer: Arc<dyn PeerInvoker>,
            _network: crate::bifaci::policy::NetworkAccess,
        ) {
            match accumulate_input(&mut input).await {
                Ok(_) => output.emit_response(self.0.as_ref(), b"[]"),
                Err(e) => output.emit_error("ACCUMULATE_ERROR", &e),
            }
        }
    }

    // TEST7274: a handler in the in-process host labels its response as a
    // cartridge runtime's handler does. Stating no label sends the label the
    // served cap's effect derives; a label inside a declared cap's out= is
    // sent as stated; a label outside it, or any label for an effect=none
    // cap, sends ERR HANDLER_ERROR naming both labels, and no response stream.
    #[tokio::test]
    async fn test7274_in_process_handler_states_its_label_inside_the_cap() {
        let save = r#"cap:in="media:enc=utf8;fmt=json;!ext";save;out="media:enc=utf8;fmt=json;?list;?record""#;
        let tidy = r#"cap:effect=none;in="media:enc=utf8;fmt=json";tidy;out="media:enc=utf8;fmt=json""#;
        let media = |urn: &str| MediaUrn::from_string(urn).unwrap();
        let declared_out = media("media:enc=utf8;fmt=json;?list;?record").to_string();
        let list_of_records = media("media:enc=utf8;fmt=json;list;record");
        let yaml = media("media:enc=utf8;fmt=yaml");

        // The frames the host sends for one request to `cap_urn`, served by a
        // handler that states `label`, up to its terminal.
        async fn answer(cap_urn: &str, label: Option<MediaUrn>) -> Vec<Frame> {
            let handlers = vec![(
                "labelling".to_string(),
                vec![make_test_cap("test", cap_urn)],
                Arc::new(LabellingHandler(label)) as Arc<dyn FrameHandler>,
            )];
            let host = InProcessCartridgeHost::new(InProcessHostIdentity::for_test("in-process-test"), handlers);
            let (host_sock, test_sock) = UnixStream::pair().unwrap();
            let (host_read, host_write) = host_sock.into_split();
            let (test_read, test_write) = test_sock.into_split();
            let host_task = tokio::spawn(async move { host.run(host_read, host_write).await });
            let mut reader = FrameReader::new(BufReader::new(test_read));
            let mut writer = FrameWriter::new(BufWriter::new(test_write));
            writer.write(&Frame::policy(&crate::bifaci::policy::HostPolicy::new(crate::bifaci::policy::NetworkPolicy::Full))).await.unwrap();
            assert_eq!(reader.read().await.unwrap().unwrap().frame_type, FrameType::RelayNotify);

            let rid = MessageId::new_uuid();
            let mut req = Frame::req(rid.clone(), cap_urn, vec![], "application/cbor");
            address_to(&mut req, "in-process-test");
            req.routing_id = Some(MessageId::Uint(1));
            writer.write(&req).await.unwrap();
            writer.write(&Frame::stream_start(rid.clone(), "arg0".into(), "media:enc=utf8;fmt=json".into(), None)).await.unwrap();
            let payload = cbor_bytes_payload(b"[]");
            let checksum = Frame::compute_checksum(&payload);
            writer.write(&Frame::chunk(rid.clone(), "arg0".into(), 0, payload, 0, checksum)).await.unwrap();
            writer.write(&Frame::stream_end(rid.clone(), "arg0".into(), 1)).await.unwrap();
            writer.write(&Frame::end(rid.clone(), None)).await.unwrap();

            let mut frames = Vec::new();
            loop {
                let frame = reader.read().await.unwrap().unwrap();
                let terminal = matches!(frame.frame_type, FrameType::End | FrameType::Err);
                frames.push(frame);
                if terminal {
                    break;
                }
            }
            drop(writer);
            drop(reader);
            host_task.await.unwrap().unwrap();
            frames
        }
        let label_of = |frames: &[Frame]| {
            assert_eq!(frames.last().unwrap().frame_type, FrameType::End, "{frames:?}");
            frames
                .iter()
                .find(|f| f.frame_type == FrameType::StreamStart)
                .and_then(|f| f.media_urn.clone())
                .expect("the response opens a stream")
        };
        let refusal = |frames: &[Frame]| {
            assert_eq!(frames.len(), 1, "the refusal is the request's only frame: {frames:?}");
            assert_eq!(frames[0].frame_type, FrameType::Err);
            assert_eq!(frames[0].error_code(), Some("HANDLER_ERROR"));
            frames[0].error_message().unwrap().to_string()
        };

        assert_eq!(label_of(&answer(save, None).await), declared_out, "no label: the derived one");
        assert_eq!(label_of(&answer(save, Some(list_of_records.clone())).await), list_of_records.to_string());

        let outside = refusal(&answer(save, Some(yaml.clone())).await);
        assert!(outside.contains(&yaml.to_string()) && outside.contains(&declared_out), "{outside}");
        let fixed = refusal(&answer(tidy, Some(list_of_records.clone())).await);
        assert!(fixed.contains("fixed by its input") && fixed.contains(&list_of_records.to_string()), "{fixed}");
        assert_eq!(label_of(&answer(tidy, None).await), media("media:enc=utf8;fmt=json").to_string());
    }

    // TEST1961: the in-process host answers a Cancel in the cancel's OWN
    // attribution — ERR ABORTED/resource for a host abort (message carries
    // the reason), ERR ABORTED_COLLATERAL with the originating failure's
    // class for collateral, ERR CANCELLED/user for an operator's cancel, and
    // ERR CANCELLED/internal for an UNATTRIBUTED cancel, which still
    // cancels. A CloseStream is a no-op for a handler with no live feed: the
    // request continues and completes normally with END.
    #[tokio::test]
    async fn test1961_cancel_terminal_carries_its_attribution() {
        use crate::failure::AttributionClass;
        let cap_urn = "cap:in=\"media:text\";echo;out=\"media:text\"";
        let run = |control: Frame| async move {
            let cap = make_test_cap("test", cap_urn);
            let handlers = vec![(
                "echo".to_string(),
                vec![cap],
                Arc::new(EchoHandler) as Arc<dyn FrameHandler>,
            )];
            let host = InProcessCartridgeHost::new(
                InProcessHostIdentity::for_test("in-process-test"),
                handlers,
            );
            let (host_sock, test_sock) = UnixStream::pair().unwrap();
            let (host_read, host_write) = host_sock.into_split();
            let (test_read, test_write) = test_sock.into_split();
            let host_task = tokio::spawn(async move { host.run(host_read, host_write).await });
            let mut reader = FrameReader::new(BufReader::new(test_read));
            let mut writer = FrameWriter::new(BufWriter::new(test_write));
            // The switch gives its policy before it routes anything (12.2 §Policy).
            writer.write(&Frame::policy(&crate::bifaci::policy::HostPolicy::new(crate::bifaci::policy::NetworkPolicy::Full))).await.unwrap();
            let notify = reader.read().await.unwrap().unwrap();
            assert_eq!(notify.frame_type, FrameType::RelayNotify);

            // Open the request and its input stream, but do not END it —
            // the handler is active when the control frame arrives.
            let rid = MessageId::new_uuid();
            let mut req = Frame::req(rid.clone(), cap_urn, vec![], "application/cbor");
            address_to(&mut req, "in-process-test");
            req.routing_id = Some(MessageId::Uint(1));
            writer.write(&req).await.unwrap();
            let ss = Frame::stream_start(
                rid.clone(),
                "arg0".to_string(),
                "media:text".to_string(),
                None,
            );
            writer.write(&ss).await.unwrap();

            let is_close = control.frame_type == FrameType::CloseStream;
            let mut control = control;
            control.id = rid.clone();
            control.routing_id = Some(MessageId::Uint(1));
            writer.write(&control).await.unwrap();

            let outcome = if is_close {
                // Finish the request: it was never cancelled.
                let payload = cbor_bytes_payload(b"still here");
                let checksum = Frame::compute_checksum(&payload);
                writer
                    .write(&Frame::chunk(rid.clone(), "arg0".to_string(), 0, payload, 0, checksum))
                    .await
                    .unwrap();
                writer
                    .write(&Frame::stream_end(rid.clone(), "arg0".to_string(), 1))
                    .await
                    .unwrap();
                writer.write(&Frame::end(rid.clone(), None)).await.unwrap();
                let mut last = None;
                loop {
                    let frame = reader.read().await.unwrap().unwrap();
                    assert_eq!(frame.id, rid);
                    assert_ne!(frame.frame_type, FrameType::Err, "a CloseStream never aborts");
                    let done = frame.frame_type == FrameType::End;
                    last = Some(frame);
                    if done {
                        break;
                    }
                }
                last.unwrap()
            } else {
                let frame = reader.read().await.unwrap().unwrap();
                assert_eq!(frame.id, rid);
                frame
            };
            drop(writer);
            drop(reader);
            host_task.await.unwrap().unwrap();
            outcome
        };
        let cancel = |reason: CancelReason| Frame::cancel(MessageId::Uint(0), &reason);

        let err = run(cancel(CancelReason::host(AttributionClass::Resource, "memory pressure relief", false))).await;
        assert_eq!(err.frame_type, FrameType::Err);
        assert_eq!(err.error_code(), Some("ABORTED"));
        assert_eq!(err.attribution_class().unwrap(), AttributionClass::Resource);
        assert!(err.error_message().unwrap_or("").contains("memory pressure relief"));

        let err = run(cancel(CancelReason::collateral(AttributionClass::Input, "step s1 failed"))).await;
        assert_eq!(err.error_code(), Some("ABORTED_COLLATERAL"));
        assert_eq!(err.attribution_class().unwrap(), AttributionClass::Input);

        let err = run(cancel(CancelReason::user(false))).await;
        assert_eq!(err.error_code(), Some("CANCELLED"));
        assert_eq!(err.attribution_class().unwrap(), AttributionClass::User);

        let err = run(cancel(CancelReason::unattributed(false))).await;
        assert_eq!(err.error_code(), Some("CANCELLED"), "an unattributed Cancel still cancels");
        assert_eq!(err.attribution_class().unwrap(), AttributionClass::Internal);

        let end = run(Frame::close_stream(MessageId::Uint(0), None)).await;
        assert_eq!(end.frame_type, FrameType::End);
    }

    // TEST6749: InProcessCartridgeHost handles identity verification (echo nonce)
    #[tokio::test]
    async fn test6749_identity_verification() {
        let host =
            InProcessCartridgeHost::new(InProcessHostIdentity::for_test("in-process-test"), vec![]);

        let (host_sock, test_sock) = UnixStream::pair().unwrap();
        let (host_read, host_write) = host_sock.into_split();
        let (test_read, test_write) = test_sock.into_split();

        let host_task = tokio::spawn(async move { host.run(host_read, host_write).await });

        let mut reader = FrameReader::new(BufReader::new(test_read));
        let mut writer = FrameWriter::new(BufWriter::new(test_write));
        // The switch gives its policy before it routes anything (12.2 §Policy).
        writer.write(&Frame::policy(&crate::bifaci::policy::HostPolicy::new(crate::bifaci::policy::NetworkPolicy::Full))).await.unwrap();

        // Skip RelayNotify
        let _notify = reader.read().await.unwrap().unwrap();

        // Send identity verification
        let rid = MessageId::new_uuid();
        let mut req = Frame::req(rid.clone(), CAP_IDENTITY, vec![], "application/cbor");
        address_to(&mut req, "in-process-test");
        req.routing_id = Some(MessageId::Uint(0));
        writer.write(&req).await.unwrap();

        // Send nonce via stream (already CBOR-encoded by identity_nonce)
        let nonce = crate::bifaci::io::identity_nonce();
        let ss = Frame::stream_start(
            rid.clone(),
            "identity-verify".to_string(),
            "media:".to_string(),
            None,
        );
        writer.write(&ss).await.unwrap();

        let checksum = Frame::compute_checksum(&nonce);
        let chunk = Frame::chunk(
            rid.clone(),
            "identity-verify".to_string(),
            0,
            nonce.clone(),
            0,
            checksum,
        );
        writer.write(&chunk).await.unwrap();

        let se = Frame::stream_end(rid.clone(), "identity-verify".to_string(), 1);
        writer.write(&se).await.unwrap();

        let end = Frame::end(rid.clone(), None);
        writer.write(&end).await.unwrap();

        // Read echoed response — identity echoes raw bytes (no CBOR decode/encode)
        let resp_ss = reader.read().await.unwrap().unwrap();
        assert_eq!(resp_ss.frame_type, FrameType::StreamStart);

        let resp_chunk = reader.read().await.unwrap().unwrap();
        assert_eq!(resp_chunk.frame_type, FrameType::Chunk);
        assert_eq!(resp_chunk.payload.as_deref(), Some(nonce.as_slice()));

        let resp_se = reader.read().await.unwrap().unwrap();
        assert_eq!(resp_se.frame_type, FrameType::StreamEnd);

        let resp_end = reader.read().await.unwrap().unwrap();
        assert_eq!(resp_end.frame_type, FrameType::End);

        drop(writer);
        drop(reader);
        host_task.await.unwrap().unwrap();
    }

    // TEST7197: The identity cap is recognised by equivalence, not by its
    // text: a REQ for the identity spelled with its directions written out,
    // sent before any policy, is served as the identity (the only request
    // served before a policy), and a REQ whose cap is no cap URN is refused
    // as an invalid request naming it.
    #[tokio::test]
    async fn test7197_identity_request_recognised_by_equivalence() {
        let host =
            InProcessCartridgeHost::new(InProcessHostIdentity::for_test("in-process-test"), vec![]);

        let (host_sock, test_sock) = UnixStream::pair().unwrap();
        let (host_read, host_write) = host_sock.into_split();
        let (test_read, test_write) = test_sock.into_split();

        let host_task = tokio::spawn(async move { host.run(host_read, host_write).await });

        let mut reader = FrameReader::new(BufReader::new(test_read));
        let mut writer = FrameWriter::new(BufWriter::new(test_write));
        let _notify = reader.read().await.unwrap().unwrap();

        let rid = MessageId::new_uuid();
        let mut req = Frame::req(
            rid.clone(),
            "cap:effect=none;in=media:;out=media:",
            vec![],
            "application/cbor",
        );
        address_to(&mut req, "in-process-test");
        req.routing_id = Some(MessageId::Uint(0));
        writer.write(&req).await.unwrap();
        let nonce = crate::bifaci::io::identity_nonce();
        writer
            .write(&Frame::stream_start(rid.clone(), "identity-verify".to_string(), "media:".to_string(), None))
            .await
            .unwrap();
        writer
            .write(&Frame::chunk(
                rid.clone(),
                "identity-verify".to_string(),
                0,
                nonce.clone(),
                0,
                Frame::compute_checksum(&nonce),
            ))
            .await
            .unwrap();
        writer
            .write(&Frame::stream_end(rid.clone(), "identity-verify".to_string(), 1))
            .await
            .unwrap();
        writer.write(&Frame::end(rid.clone(), None)).await.unwrap();

        let first = reader.read().await.unwrap().unwrap();
        assert_eq!(
            first.frame_type,
            FrameType::StreamStart,
            "the identity spelled out is served before any policy, got {:?} {:?}",
            first.error_code(),
            first.error_message()
        );
        let echoed = reader.read().await.unwrap().unwrap();
        assert_eq!(echoed.payload.as_deref(), Some(nonce.as_slice()));
        assert_eq!(reader.read().await.unwrap().unwrap().frame_type, FrameType::StreamEnd);
        assert_eq!(reader.read().await.unwrap().unwrap().frame_type, FrameType::End);

        // Frame::req refuses to build a REQ for no cap URN; a peer that sends
        // one anyway is written by hand.
        let bad = MessageId::new_uuid();
        let mut req = Frame::new(FrameType::Req, bad.clone());
        req.cap = Some("cap:in=".to_string());
        req.payload = Some(vec![]);
        req.content_type = Some("application/cbor".to_string());
        req.routing_id = Some(MessageId::Uint(1));
        writer.write(&req).await.unwrap();
        let err = reader.read().await.unwrap().unwrap();
        assert_eq!(err.frame_type, FrameType::Err);
        assert_eq!(err.id, bad);
        assert_eq!(err.error_code(), Some("INVALID_REQUEST"));
        assert!(err.error_message().unwrap_or_default().contains("cap:in="), "{:?}", err.error_message());

        drop(writer);
        drop(reader);
        host_task.await.unwrap().unwrap();
    }

    // TEST6750: InProcessCartridgeHost returns NO_HANDLER for unregistered cap
    #[tokio::test]
    async fn test6750_no_handler_returns_err() {
        let host =
            InProcessCartridgeHost::new(InProcessHostIdentity::for_test("in-process-test"), vec![]);

        let (host_sock, test_sock) = UnixStream::pair().unwrap();
        let (host_read, host_write) = host_sock.into_split();
        let (test_read, test_write) = test_sock.into_split();

        let host_task = tokio::spawn(async move { host.run(host_read, host_write).await });

        let mut reader = FrameReader::new(BufReader::new(test_read));
        let mut writer = FrameWriter::new(BufWriter::new(test_write));
        // The switch gives its policy before it routes anything (12.2 §Policy).
        writer.write(&Frame::policy(&crate::bifaci::policy::HostPolicy::new(crate::bifaci::policy::NetworkPolicy::Full))).await.unwrap();

        // Skip RelayNotify
        let _notify = reader.read().await.unwrap().unwrap();

        let rid = MessageId::new_uuid();
        let mut req = Frame::req(
            rid.clone(),
            "cap:in=\"media:document;ext=pdf\";unknown;out=\"media:text\"",
            vec![],
            "application/cbor",
        );
        address_to(&mut req, "in-process-test");
        req.routing_id = Some(MessageId::Uint(1));
        writer.write(&req).await.unwrap();

        // Should get ERR back
        let err_frame = reader.read().await.unwrap().unwrap();
        assert_eq!(err_frame.frame_type, FrameType::Err);
        assert_eq!(err_frame.id, rid);
        assert_eq!(err_frame.error_code(), Some("NO_HANDLER"));

        drop(writer);
        drop(reader);
        host_task.await.unwrap().unwrap();
    }

    // TEST7422: an in-process host serves only calls addressed to it. A REQ
    // addressed to another cartridge is answered CARTRIDGE_NOT_FOUND naming
    // it, and one that names no cartridge PROTOCOL_VIOLATION (internal);
    // neither reaches a handler, and the host keeps serving.
    #[tokio::test]
    async fn test7422_an_in_process_host_refuses_a_call_not_addressed_to_it() {
        let host =
            InProcessCartridgeHost::new(InProcessHostIdentity::for_test("in-process-test"), vec![]);

        let (host_sock, test_sock) = UnixStream::pair().unwrap();
        let (host_read, host_write) = host_sock.into_split();
        let (test_read, test_write) = test_sock.into_split();
        let host_task = tokio::spawn(async move { host.run(host_read, host_write).await });

        let mut reader = FrameReader::new(BufReader::new(test_read));
        let mut writer = FrameWriter::new(BufWriter::new(test_write));
        writer.write(&Frame::policy(&crate::bifaci::policy::HostPolicy::new(crate::bifaci::policy::NetworkPolicy::Full))).await.unwrap();
        let _notify = reader.read().await.unwrap().unwrap();

        let elsewhere = MessageId::new_uuid();
        let mut req = Frame::req(elsewhere.clone(), CAP_IDENTITY, vec![], "application/cbor");
        address_to(&mut req, "another-cartridge");
        req.routing_id = Some(MessageId::Uint(1));
        writer.write(&req).await.unwrap();
        let err = reader.read().await.unwrap().unwrap();
        assert_eq!(err.frame_type, FrameType::Err);
        assert_eq!(err.id, elsewhere);
        assert_eq!(err.error_code(), Some("CARTRIDGE_NOT_FOUND"));
        let message = err.error_message().unwrap();
        assert!(message.contains("another-cartridge"), "{message}");

        let unaddressed = MessageId::new_uuid();
        let mut req = Frame::req(unaddressed.clone(), CAP_IDENTITY, vec![], "application/cbor");
        req.routing_id = Some(MessageId::Uint(2));
        writer.write(&req).await.unwrap();
        let err = reader.read().await.unwrap().unwrap();
        assert_eq!(err.frame_type, FrameType::Err);
        assert_eq!(err.id, unaddressed);
        assert_eq!(err.error_code(), Some("PROTOCOL_VIOLATION"));
        assert_eq!(err.attribution_class(), Ok(crate::failure::AttributionClass::Internal));

        drop(writer);
        drop(reader);
        host_task.await.unwrap().unwrap();
    }

    // TEST6751: InProcessCartridgeHost manifest includes identity cap and handler caps
    #[test]
    fn test6751_manifest_includes_all_caps() {
        let cap_urn = "cap:in=\"media:document;ext=pdf\";thumbnail;out=\"media:ext=png;image\"";
        let cap = make_test_cap("test", cap_urn);
        let host = InProcessCartridgeHost::new(
            InProcessHostIdentity::for_test("thumb-host"),
            vec![(
                "thumb".to_string(),
                vec![cap],
                Arc::new(EchoHandler) as Arc<dyn FrameHandler>,
            )],
        );

        let manifest = host.build_manifest();
        let payload: RelayNotifyCapabilitiesPayload = serde_json::from_slice(&manifest).unwrap();
        let caps = payload.cap_urns();
        assert_eq!(caps[0], CAP_IDENTITY);
        assert!(caps.iter().any(|u| u.contains("thumbnail")));
        // The InProcessCartridgeHost wraps the handlers in a single
        // installed-cartridge entry whose identity comes from the
        // `InProcessHostIdentity` the test passed at construction
        // (here, `for_test("thumb-host")`).
        assert_eq!(payload.installed_cartridges.len(), 1);
        assert_eq!(payload.installed_cartridges[0].id, "thumb-host");
        assert_eq!(payload.installed_cartridges[0].cap_groups.len(), 1);
        let stats = payload.installed_cartridges[0]
            .runtime_stats
            .as_ref()
            .unwrap();
        assert!(stats.running);
        // The pool map is the capacity surface: one at-rest unlimited
        // singleton per advertised cap plus the mandatory `all` pool.
        let all = stats
            .pools
            .get(crate::bifaci::pools::POOL_ALL)
            .expect("mandatory 'all' pool");
        assert_eq!(all.configured, 0, "in-process hosts are unlimited");
        assert_eq!(all.caps.len(), 2, "identity + thumbnail singletons");
        assert!(stats.pools.contains_key(CAP_IDENTITY));
        assert_eq!(stats.pools.len(), 3);
    }

    // TEST658: InProcessCartridgeHost handles heartbeat by echoing same ID
    #[tokio::test]
    async fn test658_heartbeat_response() {
        let host =
            InProcessCartridgeHost::new(InProcessHostIdentity::for_test("in-process-test"), vec![]);

        let (host_sock, test_sock) = UnixStream::pair().unwrap();
        let (host_read, host_write) = host_sock.into_split();
        let (test_read, test_write) = test_sock.into_split();

        let host_task = tokio::spawn(async move { host.run(host_read, host_write).await });

        let mut reader = FrameReader::new(BufReader::new(test_read));
        let mut writer = FrameWriter::new(BufWriter::new(test_write));
        // The switch gives its policy before it routes anything (12.2 §Policy).
        writer.write(&Frame::policy(&crate::bifaci::policy::HostPolicy::new(crate::bifaci::policy::NetworkPolicy::Full))).await.unwrap();

        // Skip RelayNotify
        let _notify = reader.read().await.unwrap().unwrap();

        let hb_id = MessageId::new_uuid();
        let hb = Frame::heartbeat(hb_id.clone());
        writer.write(&hb).await.unwrap();

        let resp = reader.read().await.unwrap().unwrap();
        assert_eq!(resp.frame_type, FrameType::Heartbeat);
        assert_eq!(resp.id, hb_id);
        // The heartbeat reply's mandatory pool map replaces the retired
        // scalar handler_capacity meta.
        let states = crate::bifaci::pools::decode_pool_states(
            resp.pool_state_bytes()
                .expect("heartbeat reply must carry the pool map"),
        )
        .expect("heartbeat pool map must decode");
        let all = states
            .get(crate::bifaci::pools::POOL_ALL)
            .expect("mandatory 'all' pool");
        assert_eq!(all.configured, 0, "in-process hosts are unlimited");
        assert_eq!(all.active, 0);

        drop(writer);
        drop(reader);
        host_task.await.unwrap().unwrap();
    }

    // TEST659: InProcessCartridgeHost handler error returns ERR frame
    #[tokio::test]
    async fn test659_handler_error_returns_err_frame() {
        /// Handler that always fails.
        #[derive(Debug)]
        struct FailHandler;

        #[async_trait]
        impl FrameHandler for FailHandler {
            async fn handle_request(
                &self,
                _cap_urn: &str,
                mut input: mpsc::UnboundedReceiver<Frame>,
                output: ResponseWriter,
                _peer: Arc<dyn PeerInvoker>,
                _network: crate::bifaci::policy::NetworkAccess,
            ) {
                // Drain input
                while let Some(frame) = input.recv().await {
                    if frame.frame_type == FrameType::End {
                        break;
                    }
                }
                output.emit_error("CARTRIDGE_ERROR", "cartridge crashed");
            }
        }

        let cap_urn = "cap:in=\"media:void\";fail;out=\"media:void\"";
        let cap = make_test_cap("test", cap_urn);
        let host = InProcessCartridgeHost::new(
            InProcessHostIdentity::for_test("fail-host"),
            vec![(
                "fail".to_string(),
                vec![cap],
                Arc::new(FailHandler) as Arc<dyn FrameHandler>,
            )],
        );

        let (host_sock, test_sock) = UnixStream::pair().unwrap();
        let (host_read, host_write) = host_sock.into_split();
        let (test_read, test_write) = test_sock.into_split();

        let host_task = tokio::spawn(async move { host.run(host_read, host_write).await });

        let mut reader = FrameReader::new(BufReader::new(test_read));
        let mut writer = FrameWriter::new(BufWriter::new(test_write));
        // The switch gives its policy before it routes anything (12.2 §Policy).
        writer.write(&Frame::policy(&crate::bifaci::policy::HostPolicy::new(crate::bifaci::policy::NetworkPolicy::Full))).await.unwrap();

        // Skip RelayNotify
        let _notify = reader.read().await.unwrap().unwrap();

        // Send REQ + END (no streams, void input)
        let rid = MessageId::new_uuid();
        let mut req = Frame::req(rid.clone(), cap_urn, vec![], "application/cbor");
        address_to(&mut req, "fail-host");
        req.routing_id = Some(MessageId::Uint(1));
        writer.write(&req).await.unwrap();

        let end = Frame::end(rid.clone(), None);
        writer.write(&end).await.unwrap();

        // Should get ERR frame
        let err_frame = reader.read().await.unwrap().unwrap();
        assert_eq!(err_frame.frame_type, FrameType::Err);
        assert_eq!(err_frame.id, rid);
        assert_eq!(err_frame.error_code(), Some("CARTRIDGE_ERROR"));
        assert!(err_frame
            .error_message()
            .unwrap()
            .contains("cartridge crashed"));

        drop(writer);
        drop(reader);
        host_task.await.unwrap().unwrap();
    }

    // TEST660: InProcessCartridgeHost closest-specificity routing prefers specific over identity
    #[test]
    fn test660_closest_specificity_routing() {
        let specific_urn = "cap:in=\"media:document;ext=pdf\";thumbnail;out=\"media:ext=png;image\"";
        let generic_urn = "cap:in=\"media:image\";thumbnail;out=\"media:ext=png;image\"";

        let specific_cap = make_test_cap("specific-thumbnail", specific_urn);
        let generic_cap = make_test_cap("generic-thumbnail", generic_urn);

        /// Handler that tags its output with its name.
        #[derive(Debug)]
        struct TaggedHandler(String);

        #[async_trait]
        impl FrameHandler for TaggedHandler {
            async fn handle_request(
                &self,
                _cap_urn: &str,
                mut input: mpsc::UnboundedReceiver<Frame>,
                output: ResponseWriter,
                _peer: Arc<dyn PeerInvoker>,
                _network: crate::bifaci::policy::NetworkAccess,
            ) {
                // Drain input
                while let Some(frame) = input.recv().await {
                    if frame.frame_type == FrameType::End {
                        break;
                    }
                }
                output.emit_response(None, self.0.as_bytes());
            }
        }

        let handlers = vec![
            (
                "generic".to_string(),
                vec![generic_cap],
                Arc::new(TaggedHandler("generic".into())) as Arc<dyn FrameHandler>,
            ),
            (
                "specific".to_string(),
                vec![specific_cap],
                Arc::new(TaggedHandler("specific".into())) as Arc<dyn FrameHandler>,
            ),
        ];

        let host = InProcessCartridgeHost::new(
            InProcessHostIdentity::for_test("in-process-test"),
            handlers,
        );
        let (caps, owners) = InProcessCartridgeHost::registered_caps(&host.handlers);

        // Request for pdf thumbnail should match specific (pdf, specificity 3) over generic (image, specificity 2)
        let request = CapUrn::from_string(
            "cap:in=\"media:document;ext=pdf\";thumbnail;out=\"media:ext=png;image\"",
        )
        .unwrap();
        let result = InProcessCartridgeHost::find_handler_for_cap(&caps, &owners, &request);
        let (idx, registered) = result.expect("specific handler must match");
        assert_eq!(idx, 1); // specific handler
        assert_eq!(registered, CapUrn::from_string(specific_urn).unwrap());
    }

    // TEST7240: The in-process host chooses among tied handlers by the proved selection: the first registered, every time
    #[test]
    fn test7240_in_process_host_ties_go_to_the_first_registered() {
        let first = "cap:in=media:;op;out=media:;x=a";
        let second = "cap:in=media:;op;out=media:;y=b";
        let request = CapUrn::from_string("cap:in=media:;op;out=media:").unwrap();
        let chosen = |order: [(&str, &str); 2]| -> String {
            let handlers = order
                .iter()
                .map(|(name, urn)| {
                    (
                        name.to_string(),
                        vec![make_test_cap(name, urn)],
                        Arc::new(IdentityHandler) as Arc<dyn FrameHandler>,
                    )
                })
                .collect();
            let host = InProcessCartridgeHost::new(InProcessHostIdentity::for_test("ties"), handlers);
            let (caps, owners) = InProcessCartridgeHost::registered_caps(&host.handlers);
            let (idx, _) = InProcessCartridgeHost::find_handler_for_cap(&caps, &owners, &request)
                .expect("both handlers serve the request");
            host.handlers[idx].name.clone()
        };
        for _ in 0..32 {
            assert_eq!(chosen([("first", first), ("second", second)]), "first");
            assert_eq!(chosen([("second", second), ("first", first)]), "second");
        }
    }
}
