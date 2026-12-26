//! Live-feed transport resolution (13.2 §Reference Media, live family).
//!
//! A live feed is an input that arrives BY REFERENCE: the wire value is a
//! small selector record, and the resolving runtime — never the op —
//! opens the feed: the host that runs the plan opens a device feed through
//! the built-in device dispatch (`crate::capture::open`, the device analog
//! of file-path reading), and a cartridge's runtime opens a live family the
//! cartridge registered ([`LiveFamilies`]). Either delivers an UNBOUNDED
//! SEQUENCE stream of items labeled with the arg's stdin content URN. The op
//! is transport-blind: it consumes frames exactly as it would consume a
//! file's bytes, and cannot tell the difference.
//!
//! Backpressure is end-to-end and every stage has a defined full-state
//! behavior (12.5 §Overrun): wire credit stalls the op's output → the op
//! stops consuming input → the BOUNDED delivery channel fills → the feeder
//! stops draining the capture ring → the ring fills → the capture edge
//! applies the feed's declared overrun policy. Loss can occur only at the
//! capture edge, only under the declared policy, and always counted — with
//! an in-band `gap` marker on the next delivered item so downstream sees
//! the discontinuity.
//!
//! The policy is for a reader that lags, not for one that is still starting:
//! until every step that was sent the feed's data has consumed some of it, the
//! feed keeps everything it captures, up to [`KEPT_FOR_A_START`] bytes
//! (12.5 §Before the reader starts).
//!
//! This module owns the feed TRANSPORT: the selector contract, the ring +
//! feeder backpressure bridge ([`bridge_feed`]), the sink the capture
//! backends push into, the stop/drain handle, and the live families a
//! cartridge registers ([`LiveFamilies`]). The device families — which
//! devices exist and how each opens — live in `crate::capture` as plain
//! compile-time dispatch, and only the HOST that runs the plan opens them
//! (13.2 §Live feeds): it streams a device feed's items to the cap that
//! consumes them as that cap's ordinary input stream, and a cartridge given a
//! device reference refuses it. A family that is not a device (a source a
//! cartridge reaches, such as a market's quote stream) is the cartridge's
//! own: it registers the family with an opener, its runtime resolves the
//! family's references, and its feeds are bridged and stopped exactly as a
//! device's. A host that iterates such a feed itself (a live source feeding
//! a map) asks the cartridge to open it.

use crate::bifaci::cartridge_runtime::{RuntimeError, StreamMeta};
use crate::urn::media_urn::MediaUrn;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};

/// Reference-family pattern: any media URN carrying the `live` marker tag
/// is a live-feed reference (the live analog of `media:file-path`).
pub const MEDIA_LIVE_FEED: &str = "media:live";

/// The built-in deterministic test feed's reference URN.
pub const MEDIA_LIVE_SYNTHETIC: &str = "media:live;synthetic";

/// How the capture edge behaves when the ring is full because the consumer
/// lags reality (12.5 §Overrun).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OverrunPolicy {
    /// Evict the oldest ring entry, count the overrun, stamp the next
    /// delivered item with a `gap` marker. Real-time consumers prefer
    /// fresh data over complete data. The default.
    #[default]
    DropOldest,
    /// End the feed with a classified `FEED_OVERRUN` error. For pipelines
    /// that need every frame and say so explicitly.
    Fail,
}

/// Stop conditions for a feed (absent = "until stopped"). Unknown fields
/// are rejected like the selector's own: a misspelled stop condition
/// silently ignored would run an unbounded feed the caller meant to bound.
#[derive(Debug, Clone, Copy, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LiveFeedStop {
    /// End the feed after this much capture time.
    pub duration_ms: Option<u64>,
    /// End the feed after this many CAPTURED items (dropped items count —
    /// they were captured).
    pub max_items: Option<u64>,
}

/// The selector record carried as a live-feed reference arg's value (JSON).
/// An empty value is the all-defaults selector.
#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LiveFeedSelector {
    /// Backend-defined device selector. A backend with exactly one
    /// device may default this.
    pub device: Option<String>,
    /// Backend-defined capture parameters (sample rate, resolution, …).
    #[serde(default)]
    pub params: serde_json::Map<String, serde_json::Value>,
    #[serde(default)]
    pub stop: LiveFeedStop,
    #[serde(default)]
    pub on_overrun: OverrunPolicy,
}

impl LiveFeedSelector {
    /// Parse a selector from the reference value bytes. Empty (or
    /// whitespace-only) bytes are the all-defaults selector; anything else
    /// must be a valid selector record — an unparseable selector is a hard
    /// error, never a silent default.
    pub fn parse(bytes: &[u8]) -> Result<Self, RuntimeError> {
        let text = String::from_utf8_lossy(bytes);
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Ok(Self::default());
        }
        serde_json::from_str(trimmed).map_err(|e| {
            RuntimeError::Handler(format!(
                "live-feed selector is not a valid selector record: {} (value: {})",
                e, trimmed
            ))
        })
    }
}

/// One captured item, as a capture backend hands it to the sink. `seq` and gap
/// accounting are assigned by the sink/feeder — backends supply only the
/// payload and its timestamps.
#[derive(Debug)]
pub struct LiveFeedItem {
    /// Raw item bytes (one audio buffer, one video frame, …).
    pub payload: Vec<u8>,
    /// Presentation timestamp, microseconds from capture start.
    pub pts_us: u64,
    /// Wall-clock capture time, Unix microseconds.
    pub capture_ts_us: u64,
}

/// A captured item annotated by the sink at push time.
struct RingItem {
    item: LiveFeedItem,
    /// Capture-order index, monotonic from 0, counting dropped items too —
    /// a gap in delivered `seq` is real (12.4 §Live Feeds).
    seq: u64,
    /// Items dropped between the item before this one and this one.
    dropped_before: u64,
}

/// Who reads a feed, and so what says that its reader has started.
enum Reader {
    /// The op the feed is delivered to: it has started once it took an item
    /// from the delivery channel.
    Op { read: bool },
    /// The steps a host gives the feed's items to ([`LiveFeedHandle::read_by_steps`]).
    Steps {
        /// A step consumed something the feed gave it.
        read: bool,
        /// The steps that were sent something and have consumed nothing yet.
        starting: usize,
    },
}

struct FeedState {
    ring: VecDeque<RingItem>,
    /// The payload bytes the ring holds.
    ring_bytes: usize,
    /// How many items at the front of the ring were captured while a reader
    /// was starting. The overrun policy never drops one.
    kept: usize,
    /// How many items the ring holds beyond its capacity, until the reader has
    /// caught up with what was kept for it. Zero once it has.
    catching_up: usize,
    reader: Reader,
    /// Set by a stop that came before the reader had caught up: the feeder
    /// delivers what the ring holds, then ends the stream.
    drains: bool,
    /// Set when the producer finished (stop condition, device closed) —
    /// the feeder drains the ring then ends the stream.
    producer_done: bool,
    /// Set by `on_overrun = fail` with the failure message; the feeder
    /// surfaces it as the stream's terminal error.
    failed: Option<crate::bifaci::cartridge_runtime::StreamError>,
}

struct FeedShared {
    state: Mutex<FeedState>,
    cond: Condvar,
    ring_cap: usize,
    policy: OverrunPolicy,
    /// Feed closed (stop, abort, or delivery side gone): backends observe
    /// this via `push()` returning false and must stop capturing.
    closed: AtomicBool,
    /// Items captured so far (delivered + dropped) — the `seq` source and
    /// the `max_items` stop-condition counter.
    captured: AtomicU64,
    /// This feed's total overruns.
    overruns: AtomicU64,
    /// Runtime-wide overrun counter (rides heartbeat meta as
    /// `overruns_total`).
    runtime_overruns: Arc<AtomicU64>,
    /// Items the feeder handed to the consumer, and their payload bytes.
    delivered_items: AtomicU64,
    delivered_bytes: AtomicU64,
    /// The delivery channel, asked how many items wait in it.
    delivery: tokio::sync::mpsc::WeakSender<Delivered>,
}

impl FeedShared {
    /// End the feed and deliver nothing more of it: its run failed or was
    /// aborted, or its reader is gone.
    fn discard(&self) {
        let mut state = self.state.lock().unwrap();
        state.drains = false;
        self.closed.store(true, Ordering::SeqCst);
        drop(state);
        self.cond.notify_all();
    }

    /// End the capture ([`LiveFeedHandle::close`]).
    fn stop(&self, state: &mut FeedState) {
        if !self.closed.swap(true, Ordering::SeqCst) {
            state.drains = state.catching_up > 0;
        }
        self.cond.notify_all();
    }

    /// Whether what reads the feed has started: nothing that was given some of
    /// it is still to consume any.
    fn reader_started(&self, state: &mut FeedState) -> bool {
        match &mut state.reader {
            Reader::Steps { read, starting } => *read && *starting == 0,
            Reader::Op { read } => {
                // An item handed over is counted once it is in the channel, so
                // this never counts one as taken that was not. While one is
                // being handed over it can miss one that was: what it saw once
                // stands.
                let given = self.delivered_items.load(Ordering::SeqCst);
                *read = *read
                    || self.delivery.upgrade().is_none_or(|delivery| {
                        given > (delivery.max_capacity() - delivery.capacity()) as u64
                    });
                *read
            }
        }
    }

    /// Drop the oldest item that was not kept, counting it, and say so on the
    /// item after it (on `next`, when there is none).
    fn drop_oldest(&self, state: &mut FeedState, next: &mut RingItem) {
        let kept = state.kept;
        let dropped = state.ring.remove(kept).expect("a full ring holds an item that was not kept");
        state.ring_bytes -= dropped.item.payload.len();
        self.overruns.fetch_add(1, Ordering::Relaxed);
        self.runtime_overruns.fetch_add(1, Ordering::Relaxed);
        state.ring.get_mut(kept).unwrap_or(next).dropped_before += dropped.dropped_before + 1;
    }
}

impl FeedState {
    /// The next item to deliver.
    fn take(&mut self, ring_cap: usize) -> Option<RingItem> {
        let entry = self.ring.pop_front()?;
        self.ring_bytes -= entry.item.payload.len();
        self.kept = self.kept.saturating_sub(1);
        if self.kept == 0 && self.ring.len() <= ring_cap {
            self.catching_up = 0;
        }
        Some(entry)
    }
}

/// One step's reading of a feed: whether it was sent something the feed gave,
/// and whether it has consumed any of it. While a step was sent something and
/// has consumed nothing it is starting, and the feed keeps what it captures.
/// The step's credit says both: a sender takes credit for what it sends, and
/// the step grants it back as it consumes (12.5 §The laws).
pub struct StepReading {
    shared: Arc<FeedShared>,
    at: Mutex<StepAt>,
}

#[derive(Clone, Copy, PartialEq)]
enum StepAt {
    Unsent,
    Starting,
    Started,
}

impl StepReading {
    /// The step was sent something.
    pub(crate) fn sent(&self) {
        self.moved(StepAt::Unsent, StepAt::Starting);
    }

    /// The step consumed something it was sent, or ended.
    pub(crate) fn consumed(&self) {
        self.moved(StepAt::Starting, StepAt::Started);
    }

    fn moved(&self, from: StepAt, to: StepAt) {
        let mut at = self.at.lock().unwrap();
        if *at != from {
            return;
        }
        *at = to;
        if let Reader::Steps { read, starting } = &mut self.shared.state.lock().unwrap().reader {
            if to == StepAt::Starting {
                *starting += 1;
            } else {
                *starting -= 1;
                *read = true;
            }
        }
    }
}

impl std::fmt::Debug for StepReading {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StepReading").finish_non_exhaustive()
    }
}

/// The capture backend's write side of a feed. Owned by the backend's capture
/// thread; `push` applies the overrun policy at the capture edge. A clone writes
/// to the same feed.
#[derive(Clone)]
pub struct LiveFeedSink {
    shared: Arc<FeedShared>,
    max_items: Option<u64>,
}

impl LiveFeedSink {
    /// Push one captured item. Returns `false` when the feed is closed —
    /// the backend must stop capturing and release the device. While the
    /// feed's reader is starting the item is kept (12.5 §Before the reader
    /// starts); after that a full ring applies the feed's overrun policy
    /// (12.5 §Overrun); under `fail` the feed ends and this returns `false`.
    pub fn push(&self, item: LiveFeedItem) -> bool {
        let shared = &self.shared;
        let mut state = shared.state.lock().unwrap();
        if shared.closed.load(Ordering::SeqCst) {
            return false;
        }
        let seq = shared.captured.fetch_add(1, Ordering::SeqCst);
        let bytes = item.payload.len();
        let mut entry = RingItem { item, seq, dropped_before: 0 };
        let keeps = !shared.reader_started(&mut state) && state.ring_bytes + bytes <= KEPT_FOR_A_START;
        if !keeps && state.ring.len() >= shared.ring_cap + state.catching_up {
            match shared.policy {
                OverrunPolicy::DropOldest => {
                    if state.kept == 0 {
                        // The reader took all that was kept for it and still
                        // lags: it is slower than the device, and has the ring
                        // alone from here.
                        state.catching_up = 0;
                    }
                    while state.ring.len() >= shared.ring_cap + state.catching_up {
                        shared.drop_oldest(&mut state, &mut entry);
                    }
                }
                OverrunPolicy::Fail => {
                    // The item the full ring refuses is lost to the overrun
                    // that ends the feed: it is counted like any other.
                    shared.overruns.fetch_add(1, Ordering::Relaxed);
                    shared.runtime_overruns.fetch_add(1, Ordering::Relaxed);
                    state.failed = Some(crate::bifaci::cartridge_runtime::StreamError::RemoteError {
                        code: "FEED_OVERRUN".to_string(),
                        class: crate::failure::AttributionClass::Resource,
                        message: format!(
                            "FEED_OVERRUN: capture ring full at item seq={} — the consumer's \
                             window lagged reality and the feed declared on_overrun=fail",
                            seq
                        ),
                        arg_urn: None,
                        hint: None,
                    });
                    drop(state);
                    shared.discard();
                    return false;
                }
            }
        }
        state.ring_bytes += bytes;
        state.ring.push_back(entry);
        if keeps {
            state.kept = state.ring.len();
            state.catching_up = state.kept;
        }
        shared.cond.notify_all();
        drop(state);

        // max_items counts CAPTURED items; reaching it finishes the
        // producer side (the ring still drains).
        if let Some(max) = self.max_items {
            if seq + 1 >= max {
                self.finish();
                return false;
            }
        }
        !shared.closed.load(Ordering::SeqCst)
    }

    /// The producer FAILED (device error mid-capture). The feed ends with a
    /// delivered stream error — a dying device must never masquerade as a
    /// clean end-of-feed, or a 3-second recording quietly becomes 3
    /// milliseconds of data.
    pub fn fail(&self, message: String) {
        self.end_with(crate::bifaci::cartridge_runtime::StreamError::Protocol(message));
    }

    /// The producer failed with an error that declares its own identity: the
    /// stream ends with that code and class (docs/failure-taxonomy.md). One
    /// that declares none ends it as [`LiveFeedSink::fail`] does.
    pub fn fail_with(&self, error: RuntimeError) {
        use crate::bifaci::cartridge_runtime::StreamError;
        self.end_with(match error {
            RuntimeError::Classified { code, class, message, arg_urn, hint } => {
                StreamError::RemoteError { code, class, message, arg_urn, hint }
            }
            other => StreamError::Protocol(other.to_string()),
        });
    }

    fn end_with(&self, error: crate::bifaci::cartridge_runtime::StreamError) {
        let mut state = self.shared.state.lock().unwrap();
        state.failed = Some(error);
        drop(state);
        self.shared.discard();
    }

    /// The producer finished on its own (stop condition, device closed).
    /// The feeder drains the remaining ring, then the stream ends.
    pub fn finish(&self) {
        let mut state = self.shared.state.lock().unwrap();
        state.producer_done = true;
        self.shared.cond.notify_all();
    }

    /// Whether the feed has been closed (stop/abort/consumer gone).
    pub fn is_closed(&self) -> bool {
        self.shared.closed.load(Ordering::SeqCst)
    }
}

/// A handle to one open feed, held by the runtime per request so a stop
/// (a CloseStream frame to the feed-bearing request) can close the tap and
/// let the run drain (15.2 §Runs Stop).
#[derive(Clone)]
pub struct LiveFeedHandle {
    shared: Arc<FeedShared>,
    /// The input stream (bifaci `stream_id`) this feed was resolved for, once
    /// the runtime has bound it — what a CloseStream naming one stream is
    /// matched against. None for host-opened taps, which are not wire streams.
    stream_id: Option<String>,
    /// The reference the feed was opened for, and the device its stream meta
    /// names, once the runtime has bound them: what the feed's tally reports.
    source: Option<(String, Option<String>)>,
}

impl LiveFeedHandle {
    /// Bind the handle to the input stream it was resolved for.
    pub fn for_stream(mut self, stream_id: impl Into<String>) -> Self {
        self.stream_id = Some(stream_id.into());
        self
    }

    /// Bind the handle to the reference it was opened for and the device its
    /// stream meta names (`device`, when the family gives one).
    pub fn of_source(mut self, reference_urn: impl Into<String>, stream_meta: Option<&StreamMeta>) -> Self {
        let device = stream_meta.and_then(|meta| match meta.get("device") {
            Some(ciborium::Value::Text(device)) => Some(device.clone()),
            _ => None,
        });
        self.source = Some((reference_urn.into(), device));
        self
    }

    /// The input stream this feed serves, when bound.
    pub fn stream_id(&self) -> Option<&str> {
        self.stream_id.as_deref()
    }

    /// What the feed has delivered so far, once bound to its source
    /// ([`LiveFeedHandle::of_source`]); `None` for a handle never bound.
    pub fn tally(&self) -> Option<LiveFeedTally> {
        let (reference_urn, device) = self.source.clone()?;
        Some(LiveFeedTally {
            reference_urn,
            device,
            items: self.shared.delivered_items.load(Ordering::SeqCst),
            bytes: self.shared.delivered_bytes.load(Ordering::SeqCst),
            overruns: self.shared.overruns.load(Ordering::SeqCst),
        })
    }

    /// Close the tap, as a stop does: the backend's next `push` returns false
    /// and nothing more is captured. A feed whose reader has caught up ends at
    /// once: the feeder takes no item more, and what the ring still holds is
    /// not delivered. One whose reader is starting, or has yet to catch up
    /// with what was kept for it, delivers what it holds first: who stops the
    /// input wants what was captured until then. Every reader of the feed gets
    /// the same items either way. An overrun failure recorded before the close
    /// still ends the stream as its error.
    pub fn close(&self) {
        self.shared.stop(&mut self.shared.state.lock().unwrap());
    }

    /// Close the tap and deliver nothing the feed still holds: its run failed
    /// or was aborted, or nothing reads it any more.
    pub fn discard(&self) {
        self.shared.discard();
    }

    /// The feed is read by the steps a host gives its items to, and not by
    /// what takes them from the delivery channel: a host takes them long
    /// before a step that is starting does.
    pub(crate) fn read_by_steps(&self) {
        self.shared.state.lock().unwrap().reader = Reader::Steps { read: false, starting: 0 };
    }

    /// A step the feed's items reach, directly or through the steps before it.
    pub(crate) fn step(&self) -> Arc<StepReading> {
        Arc::new(StepReading { shared: Arc::clone(&self.shared), at: Mutex::new(StepAt::Unsent) })
    }

    /// Something the host gave the feed's items to has consumed one.
    pub(crate) fn read(&self) {
        if let Reader::Steps { read, .. } = &mut self.shared.state.lock().unwrap().reader {
            *read = true;
        }
    }

    /// This feed's overrun total so far.
    pub fn overruns(&self) -> u64 {
        self.shared.overruns.load(Ordering::Relaxed)
    }

    /// Whether the tap is closed (stop, abort, or feed end).
    pub fn is_closed(&self) -> bool {
        self.shared.closed.load(Ordering::SeqCst)
    }
}

/// Ring capacity when the selector's params don't override it (`ring`).
const DEFAULT_RING_CAP: usize = 64;
/// Bounded delivery-channel capacity — the op-side half of the
/// backpressure chain. Small on purpose: the ring is the elastic stage.
const DELIVERY_CHANNEL_CAP: usize = 8;

/// How many bytes of items a feed keeps for a reader that has not started
/// (12.5 §Before the reader starts). Memory is what runs out, so it is counted
/// in bytes: 93 minutes of a microphone at the default 48 kHz mono, and at
/// least 145 frames of a 1280×720 camera, whose PNG frames compress 3.7 MB of
/// RGBA each. Past it the feed goes on with its ring and its overrun policy,
/// behind what it kept.
pub const KEPT_FOR_A_START: usize = 512 * 1024 * 1024;

/// What the feeder hands to the consumer: an item with its meta, or the error
/// that ends the feed.
type Delivered = Result<(ciborium::Value, Option<StreamMeta>), crate::bifaci::cartridge_runtime::StreamError>;

/// Everything `bridge_feed` returns to the resolver: the delivery receiver the
/// `InputStream` consumes, the stream-level meta for STREAM_START, and the
/// handle the runtime registers for stop.
///
/// `Debug` is written by hand rather than derived: the handle owns the shared
/// ring behind a mutex, and deriving would drag `Debug` onto that whole graph —
/// including a `Condvar` — to print state a caller cannot read without taking
/// the lock. What a diagnostic actually needs is what this feed IS, so that is
/// what it prints.
pub struct OpenedFeed {
    pub rx: tokio::sync::mpsc::Receiver<Delivered>,
    pub stream_meta: Option<StreamMeta>,
    pub handle: LiveFeedHandle,
}

impl std::fmt::Debug for OpenedFeed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenedFeed")
            .field("stream_meta_keys", &self.stream_meta.as_ref().map(|meta| meta.len()))
            .field("overruns", &self.handle.overruns())
            .finish_non_exhaustive()
    }
}

/// Bridge one opened capture into bounded delivery: build the ring + sink,
/// hand the sink to `open_device` (a `crate::capture` backend), and spawn
/// the feeder thread enforcing the backpressure chain and the
/// `duration_ms` stop condition. `overruns_total` is the calling runtime's
/// aggregate overrun counter.
pub fn bridge_feed(
    selector: LiveFeedSelector,
    overruns_total: Arc<AtomicU64>,
    open_device: impl FnOnce(&LiveFeedSelector, LiveFeedSink) -> Result<Option<StreamMeta>, RuntimeError>,
) -> Result<OpenedFeed, RuntimeError> {
    let ring_cap = selector
        .params
        .get("ring")
        .and_then(|v| v.as_u64())
        .map(|v| v.max(1) as usize)
        .unwrap_or(DEFAULT_RING_CAP);

    let (tx, rx) = tokio::sync::mpsc::channel(DELIVERY_CHANNEL_CAP);
    let shared = Arc::new(FeedShared {
        state: Mutex::new(FeedState {
            ring: VecDeque::with_capacity(ring_cap),
            ring_bytes: 0,
            kept: 0,
            catching_up: 0,
            reader: Reader::Op { read: false },
            drains: false,
            producer_done: false,
            failed: None,
        }),
        cond: Condvar::new(),
        ring_cap,
        policy: selector.on_overrun,
        closed: AtomicBool::new(false),
        captured: AtomicU64::new(0),
        overruns: AtomicU64::new(0),
        runtime_overruns: overruns_total,
        delivered_items: AtomicU64::new(0),
        delivered_bytes: AtomicU64::new(0),
        delivery: tx.downgrade(),
    });

    let sink = LiveFeedSink {
        shared: Arc::clone(&shared),
        max_items: selector.stop.max_items,
    };
    let stream_meta = open_device(&selector, sink)?;

    // The feeder: ring → bounded delivery. Blocking sends give the real
    // backpressure — when the op lags, the feeder blocks, the ring fills,
    // and the capture edge applies the overrun policy. A `duration_ms`
    // stop condition is enforced here (uniformly across backends).
    let feeder_shared = Arc::clone(&shared);
    let deadline = selector
        .stop
        .duration_ms
        .map(|ms| std::time::Instant::now() + std::time::Duration::from_millis(ms));
    std::thread::spawn(move || {
        let mut last_delivered_pts: Option<u64> = None;
        loop {
            let RingItem { item, seq, dropped_before: dropped } = {
                let mut state = feeder_shared.state.lock().unwrap();
                loop {
                    if deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
                        feeder_shared.stop(&mut state);
                    }
                    // An overrun failure preempts remaining ring items: the
                    // feed declared on_overrun=fail, so the loss IS the
                    // outcome — surface it as the stream's terminal error.
                    if let Some(error) = state.failed.take() {
                        drop(state);
                        let _ = tx.blocking_send(Err(error));
                        return;
                    }
                    // Closed: no item more is taken, and the stream ends (tx
                    // drops), unless its reader had not caught up: what the
                    // ring holds is delivered first.
                    let closed = feeder_shared.closed.load(Ordering::SeqCst);
                    if closed && !state.drains {
                        return;
                    }
                    if let Some(entry) = state.take(feeder_shared.ring_cap) {
                        break entry;
                    }
                    if closed || state.producer_done {
                        return; // drained + done → stream ends (tx drops)
                    }
                    let (next, _timeout) = feeder_shared
                        .cond
                        .wait_timeout(state, std::time::Duration::from_millis(50))
                        .unwrap();
                    state = next;
                }
            };

            let mut meta: StreamMeta = StreamMeta::new();
            meta.insert("seq".to_string(), ciborium::Value::Integer(seq.into()));
            meta.insert(
                "pts_us".to_string(),
                ciborium::Value::Integer(item.pts_us.into()),
            );
            meta.insert(
                "capture_ts_us".to_string(),
                ciborium::Value::Integer(item.capture_ts_us.into()),
            );
            if dropped > 0 {
                let duration_us = last_delivered_pts
                    .map(|prev| item.pts_us.saturating_sub(prev))
                    .unwrap_or(0);
                meta.insert(
                    "gap".to_string(),
                    ciborium::Value::Map(vec![
                        (
                            ciborium::Value::Text("dropped".to_string()),
                            ciborium::Value::Integer(dropped.into()),
                        ),
                        (
                            ciborium::Value::Text("duration_us".to_string()),
                            ciborium::Value::Integer(duration_us.into()),
                        ),
                    ]),
                );
            }
            last_delivered_pts = Some(item.pts_us);

            let bytes = item.payload.len() as u64;
            if tx
                .blocking_send(Ok((ciborium::Value::Bytes(item.payload), Some(meta))))
                .is_err()
            {
                // Consumer gone (handler dropped the stream): close the tap
                // so the backend stops capturing.
                feeder_shared.discard();
                return;
            }
            feeder_shared.delivered_items.fetch_add(1, Ordering::SeqCst);
            feeder_shared.delivered_bytes.fetch_add(bytes, Ordering::SeqCst);
        }
    });

    Ok(OpenedFeed {
        rx,
        stream_meta,
        handle: LiveFeedHandle { shared, stream_id: None, source: None },
    })
}

/// What a live feed delivered: the run's record of the source it was (13.2
/// §Reference Media). The runtime that opened the feed reports it to the host
/// before the request's terminal, as an `info` LOG whose meta carries it under
/// [`LiveFeedTally::META_KEY`]; the host records it on the run's source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveFeedTally {
    /// The reference the feed was opened for.
    pub reference_urn: String,
    /// The device the feed's stream meta names, when its family names one.
    pub device: Option<String>,
    /// Items handed to the consumer.
    pub items: u64,
    /// Their payload bytes.
    pub bytes: u64,
    /// Items lost at the capture edge (12.5 §Overrun).
    pub overruns: u64,
}

impl LiveFeedTally {
    /// The LOG meta key the tally rides under.
    pub const META_KEY: &'static str = "live_feed";

    /// The tally as the value of [`LiveFeedTally::META_KEY`].
    pub fn to_meta_value(&self) -> ciborium::Value {
        let text = |s: &str| ciborium::Value::Text(s.to_string());
        let mut entries = vec![
            (text("reference"), text(&self.reference_urn)),
            (text("items"), ciborium::Value::Integer(self.items.into())),
            (text("bytes"), ciborium::Value::Integer(self.bytes.into())),
            (text("overruns"), ciborium::Value::Integer(self.overruns.into())),
        ];
        if let Some(device) = &self.device {
            entries.push((text("device"), text(device)));
        }
        ciborium::Value::Map(entries)
    }

    /// The tally a LOG's meta carries, `None` when it carries none. A
    /// `live_feed` entry that is not a whole tally is an error naming what is
    /// wrong with it.
    pub fn from_meta(meta: &StreamMeta) -> Result<Option<Self>, String> {
        let Some(value) = meta.get(Self::META_KEY) else {
            return Ok(None);
        };
        let ciborium::Value::Map(entries) = value else {
            return Err(format!("LOG meta `{}` is not a map: {value:?}", Self::META_KEY));
        };
        let field = |name: &str| {
            entries.iter().find_map(|(key, value)| match key {
                ciborium::Value::Text(key) if key == name => Some(value),
                _ => None,
            })
        };
        let count = |name: &str| -> Result<u64, String> {
            match field(name) {
                Some(ciborium::Value::Integer(n)) => u64::try_from(*n)
                    .map_err(|_| format!("LOG meta `{}.{name}` is not a count: {n:?}", Self::META_KEY)),
                other => Err(format!("LOG meta `{}.{name}` is not a count: {other:?}", Self::META_KEY)),
            }
        };
        let reference_urn = match field("reference") {
            Some(ciborium::Value::Text(reference)) => reference.clone(),
            other => {
                return Err(format!("LOG meta `{}.reference` is not text: {other:?}", Self::META_KEY));
            }
        };
        let device = match field("device") {
            None => None,
            Some(ciborium::Value::Text(device)) => Some(device.clone()),
            Some(other) => {
                return Err(format!("LOG meta `{}.device` is not text: {other:?}", Self::META_KEY));
            }
        };
        Ok(Some(LiveFeedTally {
            reference_urn,
            device,
            items: count("items")?,
            bytes: count("bytes")?,
            overruns: count("overruns")?,
        }))
    }

    /// What a person reads of it: the feed, the device, and what it
    /// delivered and lost.
    pub fn message(&self) -> String {
        let from = match &self.device {
            Some(device) => format!(" from '{device}'"),
            None => String::new(),
        };
        format!(
            "live feed {} ended{from}: {} item(s), {} byte(s), {} lost to overrun",
            self.reference_urn, self.items, self.bytes, self.overruns
        )
    }

    /// The LOG that reports it on request `id`: level `info`, its
    /// [`message`](Self::message), and the tally in its meta.
    pub fn log_frame(&self, id: crate::bifaci::frame::MessageId) -> crate::bifaci::frame::Frame {
        let mut frame = crate::bifaci::frame::Frame::log(
            id,
            "info",
            crate::failure::AttributionClass::Internal,
            &self.message(),
            None,
        );
        frame
            .meta
            .get_or_insert_with(Default::default)
            .insert(Self::META_KEY.to_string(), self.to_meta_value());
        frame
    }
}

// ---------------------------------------------------------------------------
// Live families a cartridge resolves itself (13.2 §Reference Media)
// ---------------------------------------------------------------------------

/// What opens one live family's feeds: handed the selector and the feed's sink,
/// it starts producing items into the sink (on a thread of its own) and returns
/// the stream-level meta for STREAM_START. The shape of `crate::capture`'s
/// built-in backends, so a cartridge's family is bridged exactly as a device is:
/// the same ring, overrun policy, stop conditions and stop.
pub type LiveFeedOpener = Arc<
    dyn Fn(&LiveFeedSelector, LiveFeedSink) -> Result<Option<StreamMeta>, RuntimeError>
        + Send
        + Sync,
>;

/// What a live output a cartridge opens does with what a run gives it (13.2
/// §Live outputs): handed the selector record naming the feed to open and the
/// items, as the run gives them, it writes them out, on a thread of its own,
/// and returns when the items end; an error fails the run, naming the output.
pub type LiveOutputOpener =
    Arc<dyn Fn(&LiveFeedSelector, LiveOutputItems) -> Result<(), RuntimeError> + Send + Sync>;

/// The items a run gives a live output, each the item's bytes, in order, as
/// they are given. The iterator ends when the run's stream to the output ends.
pub struct LiveOutputItems {
    rx: tokio::sync::mpsc::Receiver<Vec<u8>>,
}

impl LiveOutputItems {
    /// The items `rx` delivers.
    pub fn new(rx: tokio::sync::mpsc::Receiver<Vec<u8>>) -> Self {
        Self { rx }
    }
}

impl Iterator for LiveOutputItems {
    type Item = Vec<u8>;

    fn next(&mut self) -> Option<Vec<u8>> {
        self.rx.blocking_recv()
    }
}

/// One live family a cartridge resolves: every reference its pattern accepts is
/// opened by its opener and delivers its content.
#[derive(Clone)]
struct LiveFamily {
    pattern: MediaUrn,
    content_urn: String,
    opener: LiveFeedOpener,
}

/// One live output a cartridge opens: every reference its pattern accepts is
/// a feed that takes its content.
#[derive(Clone)]
struct LiveOutputFamily {
    pattern: MediaUrn,
    content_urn: String,
    opener: LiveOutputOpener,
}

/// The live families a cartridge's runtime resolves (13.2 §Reference Media):
/// the families the cartridge registered, and the live outputs it opens (13.2
/// §Live outputs). A device reference is the host's to open, never a
/// cartridge's, and is refused naming that rule; any other reference no family
/// covers is a hard, named error.
#[derive(Clone, Default)]
pub struct LiveFamilies {
    families: Vec<LiveFamily>,
    outputs: Vec<LiveOutputFamily>,
}

impl LiveFamilies {
    /// Register a family. `pattern` must be a live reference (it carries the
    /// `live` marker) and `content_urn` a media URN that is not one. A family
    /// that covers a reference a built-in device family, an already registered
    /// family or a registered live output also covers is refused, naming both:
    /// one reference has one opener.
    pub fn register(
        &mut self,
        pattern: &str,
        content_urn: &str,
        opener: LiveFeedOpener,
    ) -> Result<(), RuntimeError> {
        let parsed = self.checked_family(pattern, content_urn, "delivers")?;
        self.families.push(LiveFamily {
            pattern: parsed,
            content_urn: content_urn.to_string(),
            opener,
        });
        Ok(())
    }

    /// Register a live output: every reference `pattern` accepts is a feed
    /// that takes `content_urn`, written by `opener`. Refused for every reason
    /// a source family is (`register`), and when a source family or another
    /// output covers a reference it covers.
    pub fn register_output(
        &mut self,
        pattern: &str,
        content_urn: &str,
        opener: LiveOutputOpener,
    ) -> Result<(), RuntimeError> {
        let parsed = self.checked_family(pattern, content_urn, "takes")?;
        self.outputs.push(LiveOutputFamily {
            pattern: parsed,
            content_urn: content_urn.to_string(),
            opener,
        });
        Ok(())
    }

    /// `pattern` parsed, when it may be registered as a family that
    /// `carries` (delivers or takes) `content_urn`; else why not.
    fn checked_family(&self, pattern: &str, content_urn: &str, carries: &str) -> Result<MediaUrn, RuntimeError> {
        let parsed = MediaUrn::from_string(pattern).map_err(|e| {
            RuntimeError::Handler(format!("live family '{pattern}' is not a valid media URN: {e}"))
        })?;
        if !parsed.is_live_feed() {
            return Err(RuntimeError::Handler(format!(
                "live family '{pattern}' does not carry the `live` marker: only a live reference \
                 names a family"
            )));
        }
        let content = MediaUrn::from_string(content_urn).map_err(|e| {
            RuntimeError::Handler(format!(
                "live family '{pattern}' {carries} '{content_urn}', which is not a valid media URN: {e}"
            ))
        })?;
        if content.is_live_feed() {
            return Err(RuntimeError::Handler(format!(
                "live family '{pattern}' {carries} '{content_urn}', which is itself a live reference: \
                 a feed carries content"
            )));
        }
        let overlaps = |a: &MediaUrn, b: &MediaUrn| a.accepts(b) || b.accepts(a);
        for device in crate::capture::DEVICE_FAMILIES {
            let device_urn = MediaUrn::from_string(device)
                .expect("BUG: a device family constant is an invalid media URN");
            if overlaps(&device_urn, &parsed) {
                return Err(RuntimeError::Handler(format!(
                    "live family '{pattern}' covers references the built-in device family \
                     '{device}' covers, which capdag opens itself"
                )));
            }
        }
        let registered = self
            .families
            .iter()
            .map(|f| &f.pattern)
            .chain(self.outputs.iter().map(|o| &o.pattern));
        for existing in registered {
            if overlaps(existing, &parsed) {
                return Err(RuntimeError::Handler(format!(
                    "live family '{pattern}' covers references '{existing}', registered already, \
                     covers too: one reference has one opener"
                )));
            }
        }
        Ok(parsed)
    }

    fn find(&self, reference: &MediaUrn) -> Option<&LiveFamily> {
        self.families
            .iter()
            .find(|family| family.pattern.accepts(reference))
    }

    fn find_output(&self, reference: &MediaUrn) -> Option<&LiveOutputFamily> {
        self.outputs.iter().find(|output| output.pattern.accepts(reference))
    }

    /// Whether `reference` is a live output this runtime registered: a run
    /// writes to it, so it is never opened as a source.
    pub fn is_output(&self, reference: &MediaUrn) -> bool {
        self.find_output(reference).is_some()
    }

    /// The opener of the live output `reference` names, and the content it
    /// takes; None when no registered output covers it.
    pub fn output_for(&self, reference: &MediaUrn) -> Option<(LiveOutputOpener, String)> {
        self.find_output(reference)
            .map(|output| (Arc::clone(&output.opener), output.content_urn.clone()))
    }

    /// The content a reference's feed delivers: the registered family's that
    /// covers it. None when no registered family covers the reference — a
    /// device reference among them, which only the host opens.
    pub fn content_urn_for(&self, reference: &MediaUrn) -> Option<String> {
        self.find(reference).map(|family| family.content_urn.clone())
    }

    /// Open the feed a reference names, through the registered family that
    /// covers it. A device reference is refused ([`device_feed_refused`]): the
    /// host that runs the plan opens it. A live output is never opened as a
    /// source, and a reference no family covers is refused, naming it.
    pub fn open(
        &self,
        reference_urn: &str,
        selector: LiveFeedSelector,
        overruns_total: Arc<AtomicU64>,
    ) -> Result<OpenedFeed, RuntimeError> {
        let reference = MediaUrn::from_string(reference_urn).map_err(|e| {
            RuntimeError::Handler(format!(
                "live-feed reference URN '{reference_urn}' is not a valid media URN: {e}"
            ))
        })?;
        if crate::capture::content_urn_for(&reference).is_some() {
            return Err(RuntimeError::Handler(device_feed_refused(reference_urn)));
        }
        if self.is_output(&reference) {
            return Err(RuntimeError::Handler(format!(
                "live reference '{reference_urn}' is a live output: a run writes to it, and it is \
                 never opened as a source"
            )));
        }
        match self.find(&reference) {
            Some(family) => {
                let opener = Arc::clone(&family.opener);
                bridge_feed(selector, overruns_total, move |selector, sink| opener(selector, sink))
            }
            None => Err(RuntimeError::Handler(format!(
                "live reference '{reference_urn}' is in no live family this cartridge registered"
            ))),
        }
    }
}

/// Why a cartridge refuses a device reference: the rule that only the host
/// that runs the plan opens a device feed (13.2 §Live feeds).
pub fn device_feed_refused(reference_urn: &str) -> String {
    format!(
        "a device feed ('{reference_urn}') is opened by the host that runs the plan, never by a \
         cartridge (13.2 §Live feeds)"
    )
}


// ---------------------------------------------------------------------------
// Stop input as a verified request (15.2 §Runs Stop)
// ---------------------------------------------------------------------------

/// How long a stopped feed-bearing request is given to drain and END before
/// the stop is reported as not having ended the input.
pub const STOP_INPUT_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// What a stop-input actually did — the verdict a host returns to whoever
/// asked, in place of "a frame was written".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct StopInputsOutcome {
    /// Host-opened taps (device feeds the host opened, and a cartridge's
    /// family the host asked its cartridge to open for a map) closed.
    pub host_taps_closed: u64,
    /// Requests whose live input the stop ended: the cartridge-resolved
    /// feeds' requests, each sent a CloseStream frame, and the requests a
    /// host-opened feed streams to, whose stream the host ends.
    pub feed_requests_stopped: u64,
    /// Of those, how many have drained and ENDED — observed at the switch —
    /// within the drain timeout. Equal to `feed_requests_stopped` on success.
    pub feeds_ended: u64,
}

/// The requests a run's live inputs reach, as a stop finds them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LiveInputRequests {
    /// FEED-BEARING requests: sent a live reference the cartridge resolved
    /// into a tap of its own. A stop sends each a CloseStream.
    pub feed_bearing: Vec<crate::bifaci::frame::MessageId>,
    /// HOST-FED requests: streamed a feed the host opened. The host holds the
    /// tap: closing it ends the feed and the host ends the request's stream.
    /// A stop sends them nothing and awaits their terminal.
    pub host_fed: Vec<crate::bifaci::frame::MessageId>,
}

impl LiveInputRequests {
    /// Whether no request is reached by a live input.
    pub fn is_empty(&self) -> bool {
        self.feed_bearing.is_empty() && self.host_fed.is_empty()
    }
}

/// Why a stop-input did not stop the input.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StopInputsError {
    /// No host tap and no live-input request is open — there is nothing to
    /// stop. A precondition failure for the caller, never a success.
    #[error("no live input is open on this run")]
    NothingToStop,
    /// A stopped request did not END within the drain timeout. The stop was
    /// sent; the evidence that the input ended did not arrive.
    #[error("the input was stopped, but what reads it has not finished after {} s: it may still be working; Abort ends the run now", timeout_ms / 1000)]
    FeedDidNotEnd { rid: String, timeout_ms: u64 },
    /// A stopped request ended, but not with END: what read the input failed.
    /// `failure` is the error it ended with, and what a person is told;
    /// None when it ended without one (its run was cancelled, its host died).
    #[error("{}", failure.as_ref().map_or("the run ended before its input had: the run says why", |failure| failure.message.as_str()))]
    FeedFailed {
        rid: String,
        kind: String,
        failure: Option<crate::bifaci::request_state::RequestFailure>,
    },
    /// The switch that carried the request is gone (no host was ever built,
    /// or it was torn down): the stop cannot be delivered.
    #[error("no running host carries the live input")]
    NoHost,
    /// The run was already stopped, aborted or over: there is nothing a stop
    /// could still do to it (15.2 §Runs stop).
    #[error("the run is not running: it was already stopped, aborted or is over")]
    NotRunning,
}

/// Stop the requests a run's live inputs reach, and await the evidence that
/// each has ended. Host taps are the caller's to close, before this is called
/// (counted in `host_taps_closed`): closing one ends its feed, and the host
/// ends the stream of each request it fed.
///
/// Every feed-bearing request is sent its CloseStream first, THEN each
/// request is awaited — a stop is not serialised behind another request's
/// drain. A host-fed request is sent nothing: no tap of its input is the
/// cartridge's. A request the switch no longer knows (already ended before
/// the stop) counts as stopped and ended when it ended with END: its input
/// is not open.
pub async fn stop_feed_requests(
    switch: &crate::bifaci::relay_switch::RelaySwitch,
    requests: &LiveInputRequests,
    host_taps_closed: u64,
    timeout: std::time::Duration,
) -> Result<StopInputsOutcome, StopInputsError> {
    use crate::bifaci::request_state::TerminalKind;
    if requests.is_empty() && host_taps_closed == 0 {
        return Err(StopInputsError::NothingToStop);
    }
    let mut outcome = StopInputsOutcome {
        host_taps_closed,
        feed_requests_stopped: 0,
        feeds_ended: 0,
    };
    // A request that already ended: only a clean END is a stopped input.
    let ended_before = |rid: &crate::bifaci::frame::MessageId,
                        summary: crate::bifaci::request_state::TerminatedSummary|
     -> Result<(), StopInputsError> {
        if summary.kind != TerminalKind::End {
            return Err(StopInputsError::FeedFailed {
                rid: rid.to_string(),
                kind: summary.kind.as_str().to_string(),
                failure: summary.failure,
            });
        }
        Ok(())
    };
    let mut awaiting = Vec::with_capacity(requests.feed_bearing.len() + requests.host_fed.len());
    for rid in &requests.feed_bearing {
        if switch.stop_request_feeds(rid).await {
            outcome.feed_requests_stopped += 1;
            awaiting.push(rid.clone());
        } else if let Some(summary) = switch.recent_terminal_of_rid(rid).await {
            ended_before(rid, summary)?;
            outcome.feed_requests_stopped += 1;
            outcome.feeds_ended += 1;
        } else {
            return Err(StopInputsError::NoHost);
        }
    }
    for rid in &requests.host_fed {
        if switch.is_request_live(rid).await {
            outcome.feed_requests_stopped += 1;
            awaiting.push(rid.clone());
        } else if let Some(summary) = switch.recent_terminal_of_rid(rid).await {
            ended_before(rid, summary)?;
            outcome.feed_requests_stopped += 1;
            outcome.feeds_ended += 1;
        } else {
            return Err(StopInputsError::NoHost);
        }
    }
    for rid in awaiting {
        match switch.await_request_terminal(&rid, timeout).await {
            Ok(summary) if summary.kind == TerminalKind::End => {
                outcome.feeds_ended += 1;
            }
            Ok(summary) => {
                return Err(StopInputsError::FeedFailed {
                    rid: rid.to_string(),
                    kind: summary.kind.as_str().to_string(),
                    failure: summary.failure,
                });
            }
            Err(()) => {
                return Err(StopInputsError::FeedDidNotEnd {
                    rid: rid.to_string(),
                    timeout_ms: timeout.as_millis() as u64,
                });
            }
        }
    }
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;

    // TEST7437: a live output is registered as a source family is, and apart
    // from every source: one a source family covers, and a source family an
    // output covers, are refused, naming both; an output's reference is never
    // opened as a source; its opener and content are the output's.
    #[test]
    fn test7437_a_live_output_is_registered_apart_from_every_source() {
        const RECORD: &str = "media:enc=utf8;fmt=json;record";
        let source: LiveFeedOpener = Arc::new(|_, _| Ok(None));
        let output: LiveOutputOpener = Arc::new(|_, items| {
            assert_eq!(items.count(), 0);
            Ok(())
        });
        let mut families = LiveFamilies::default();
        families.register_output("media:live;socket", RECORD, Arc::clone(&output)).expect("an output of its own registers");
        let refused = families
            .register("media:live;socket", RECORD, Arc::clone(&source))
            .expect_err("a source an output covers is refused");
        assert!(refused.to_string().contains("one reference has one opener"), "{refused}");
        families.register("media:live;ticks", "media:tick", Arc::clone(&source)).expect("a source of its own registers");
        let refused = families
            .register_output("media:live;ticks", RECORD, Arc::clone(&output))
            .expect_err("an output a source covers is refused");
        assert!(refused.to_string().contains("one reference has one opener"), "{refused}");
        let refused = families
            .register_output("media:live;synthetic", RECORD, Arc::clone(&output))
            .expect_err("an output a device family covers is refused");
        assert!(refused.to_string().contains("built-in device family"), "{refused}");
        let refused = families
            .register_output("media:socket", RECORD, Arc::clone(&output))
            .expect_err("an output is a live reference");
        assert!(refused.to_string().contains("does not carry the `live` marker"), "{refused}");

        let socket = MediaUrn::from_string("media:live;socket").unwrap();
        assert!(families.is_output(&socket));
        assert!(!families.is_output(&MediaUrn::from_string("media:live;ticks").unwrap()));
        let (_, content) = families.output_for(&socket).expect("the output is registered");
        assert_eq!(content, RECORD);
        let refused = families
            .open("media:live;socket", LiveFeedSelector::default(), Arc::new(AtomicU64::new(0)))
            .expect_err("an output is never opened as a source");
        assert!(refused.to_string().contains("is a live output"), "{refused}");
    }

    // TEST7470: a cartridge's live families never open a device: a device
    // reference is refused, naming the rule that the host opens it, and a
    // reference no registered family covers is refused, naming it; neither
    // has a content the families deliver.
    #[test]
    fn test7470_live_families_refuse_a_device_reference() {
        let mut families = LiveFamilies::default();
        families.register("media:live;ticks", "media:tick", Arc::new(|_, _| Ok(None))).expect("a family of its own registers");
        for device in crate::capture::DEVICE_FAMILIES {
            let refused = families
                .open(device, LiveFeedSelector::default(), Arc::new(AtomicU64::new(0)))
                .expect_err("a device is the host's to open");
            assert_eq!(refused.to_string(), format!("Handler error: {}", device_feed_refused(device)));
            assert_eq!(families.content_urn_for(&MediaUrn::from_string(device).unwrap()), None, "{device}");
        }
        let refused = families
            .open("media:live;quotes", LiveFeedSelector::default(), Arc::new(AtomicU64::new(0)))
            .expect_err("no family covers it");
        assert!(refused.to_string().contains("'media:live;quotes' is in no live family"), "{refused}");
        assert_eq!(
            families.content_urn_for(&MediaUrn::from_string("media:live;ticks").unwrap()).as_deref(),
            Some("media:tick")
        );
    }

    /// A feed of the default device family, and the sink that captures into it.
    fn feed(selector: &str) -> (LiveFeedSink, OpenedFeed) {
        let mut kept_sink = None;
        let selector = LiveFeedSelector::parse(selector.as_bytes()).expect("the selector parses");
        let opened = bridge_feed(selector, Arc::new(AtomicU64::new(0)), |_, sink| {
            kept_sink = Some(sink);
            Ok(None)
        })
        .expect("the feed opens");
        (kept_sink.expect("the feed was given its sink"), opened)
    }

    fn capture(sink: &LiveFeedSink, items: std::ops::Range<u64>) {
        for index in items {
            let item = LiveFeedItem { payload: index.to_be_bytes().to_vec(), pts_us: index, capture_ts_us: index };
            assert!(sink.push(item), "the feed closed at item {index}");
        }
    }

    fn count_of(meta: &StreamMeta, key: &str) -> u64 {
        match meta.get(key) {
            Some(ciborium::Value::Integer(n)) => u64::try_from(*n).expect("a count"),
            other => panic!("`{key}` is no count: {other:?}"),
        }
    }

    /// The items left in the feed, each its `seq` and what its gap says was
    /// dropped before it.
    async fn rest_of(opened: &mut OpenedFeed) -> Vec<(u64, u64)> {
        let mut items = Vec::new();
        while let Some(item) = opened.rx.recv().await {
            let meta = item.expect("the feed ends cleanly").1.expect("an item carries its meta");
            let dropped = match meta.get("gap") {
                None => 0,
                Some(ciborium::Value::Map(gap)) => {
                    let gap = gap.iter().map(|(key, value)| (key.as_text().unwrap().to_string(), value.clone())).collect();
                    count_of(&gap, "dropped")
                }
                Some(other) => panic!("a gap is a map, got {other:?}"),
            };
            items.push((count_of(&meta, "seq"), dropped));
        }
        items
    }

    fn without_a_gap(items: std::ops::Range<u64>) -> Vec<(u64, u64)> {
        items.map(|seq| (seq, 0)).collect()
    }

    /// Wait until the feeder has taken all it can while nothing reads: the
    /// delivery channel is full and it holds one item more.
    async fn until_the_feeder_waits(opened: &OpenedFeed, captured: usize) {
        let left = captured - (DELIVERY_CHANNEL_CAP + 1);
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while opened.handle.shared.state.lock().unwrap().ring.len() != left {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the feeder fills the delivery channel");
    }

    /// Capture the feed's first item and read it: its reader has started.
    async fn started(sink: &LiveFeedSink, opened: &mut OpenedFeed) {
        capture(sink, 0..1);
        read_the_first(opened).await;
    }

    /// Read the feed's first item, and wait until the feed sees that its
    /// reader took one: it may miss it while the feeder is still handing an
    /// item over, and keeps what it captures until it does.
    async fn read_the_first(opened: &mut OpenedFeed) {
        opened.rx.recv().await.expect("the first item").expect("it is clean");
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !opened.handle.shared.reader_started(&mut opened.handle.shared.state.lock().unwrap()) {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("the feed sees that its reader took an item");
    }

    // TEST7432: stopping a feed whose reader has caught up ends its stream at
    // once: the items the feeder took before the stop are delivered, in order,
    // and none of those its ring still held, so every reader of the feed gets
    // the same items.
    #[tokio::test]
    async fn test7432_a_closed_feed_delivers_nothing_its_ring_still_holds() {
        let (sink, mut opened) = feed("");
        started(&sink, &mut opened).await;
        // The reader has started, and lags: the feeder fills the delivery
        // channel and waits, the rest of what was captured still in the ring.
        capture(&sink, 1..41);
        until_the_feeder_waits(&opened, 40).await;
        opened.handle.close();

        assert_eq!(rest_of(&mut opened).await, without_a_gap(1..2 + DELIVERY_CHANNEL_CAP as u64));
        assert!(opened.handle.is_closed());
    }

    // TEST7480: stopping a feed whose reader is still starting ends the
    // capture, and everything captured until then is delivered, in order: who
    // stops the input wants what was said before the stop. A feed discarded,
    // as by an abort, delivers nothing its ring still held.
    #[tokio::test]
    async fn test7480_a_stop_before_the_reader_starts_delivers_what_was_kept() {
        const CAPTURED: usize = 200;
        let late = LiveFeedItem { payload: vec![0], pts_us: 0, capture_ts_us: 0 };
        let (sink, mut opened) = feed("");
        capture(&sink, 0..CAPTURED as u64);
        opened.handle.close();
        assert!(!sink.push(late), "nothing is captured after the stop");
        assert_eq!(rest_of(&mut opened).await, without_a_gap(0..CAPTURED as u64));

        let (sink, mut opened) = feed("");
        capture(&sink, 0..CAPTURED as u64);
        until_the_feeder_waits(&opened, CAPTURED).await;
        opened.handle.discard();
        assert_eq!(rest_of(&mut opened).await, without_a_gap(0..1 + DELIVERY_CHANNEL_CAP as u64));
    }

    // TEST7481: a feed keeps KEPT_FOR_A_START bytes for a reader that has not
    // started. Past that nothing it kept is dropped: its ring goes on behind,
    // dropping its own oldest item and counting it, so a reader that starts
    // later is given the beginning, one gap, and the present.
    #[tokio::test]
    async fn test7481_a_feed_past_its_bound_keeps_the_beginning_and_the_present() {
        let (sink, mut opened) = feed("");
        // What the feeder takes from the ring is not in it.
        let taken = 1 + DELIVERY_CHANNEL_CAP as u64;
        capture(&sink, 0..taken);
        until_the_feeder_waits(&opened, taken as usize).await;
        for index in 0..8 {
            assert!(sink.push(LiveFeedItem { payload: vec![0; KEPT_FOR_A_START / 8], pts_us: index, capture_ts_us: index }));
        }
        assert_eq!(opened.handle.overruns(), 0, "the bound is what it keeps");
        let kept = taken + 8;
        let captured = kept + DEFAULT_RING_CAP as u64 + 6;
        capture(&sink, 0..captured - kept);
        sink.finish();

        let mut expected = without_a_gap(0..captured);
        expected.drain(kept as usize..kept as usize + 6);
        expected[kept as usize].1 = 6;
        assert_eq!(rest_of(&mut opened).await, expected);
        assert_eq!(opened.handle.overruns(), 6);
    }

    // TEST7482: a reader that starts late and is slower than its device is
    // given all that was kept for it, and from then on the ring alone: the
    // items it loses are dropped oldest first and counted, none of them one
    // that was kept.
    #[tokio::test]
    async fn test7482_what_was_kept_is_never_dropped_for_a_slow_reader() {
        const KEPT: u64 = 100;
        let (sink, mut opened) = feed("");
        capture(&sink, 0..KEPT);
        read_the_first(&mut opened).await;
        capture(&sink, KEPT..500);
        sink.finish();
        let rest = rest_of(&mut opened).await;
        assert_eq!(rest[..KEPT as usize - 1], without_a_gap(1..KEPT));
        assert_eq!(rest.last().expect("the present").0, 499);
        let lost: u64 = rest.iter().map(|(_, dropped)| dropped).sum();
        assert!(lost > 0, "a reader slower than its device loses items");
        assert_eq!(rest.len() as u64 + 1 + lost, 500, "every item is delivered or counted");
        assert_eq!(opened.handle.overruns(), lost);
    }

    // TEST24725: a feed the host gives to steps keeps everything while a step
    // that was sent some of it has consumed none, whichever step of the chain
    // it is, and its overrun policy applies once each has. A chunk that only
    // continues an item is granted back as it arrives, and says nothing of
    // what the step consumed.
    #[tokio::test]
    async fn test24725_a_feed_keeps_everything_while_a_step_it_reaches_is_starting() {
        use crate::bifaci::credit::{CreditGate, CreditRouter};
        use crate::bifaci::frame::MessageId;
        let (sink, opened) = feed("");
        let tap = &opened.handle;
        tap.read_by_steps();
        let step = || {
            let gate = Arc::new(CreditGate::new(32));
            CreditRouter::reading(vec![tap.step()]).register(MessageId::new_uuid(), None, Arc::clone(&gate));
            gate
        };
        let (first, second) = (step(), step());

        // The first step is sent an item of two chunks, and its cartridge
        // grants the second back as it arrives.
        assert!(first.try_acquire(1).unwrap());
        first.continues();
        assert!(first.try_acquire(1).unwrap());
        first.grant(1);
        capture(&sink, 0..200);
        assert_eq!(tap.overruns(), 0, "the first step has consumed nothing");
        until_the_feeder_waits(&opened, 200).await;

        // It consumes the item, and what it gives is sent to the second.
        assert!(second.try_acquire(1).unwrap());
        first.grant(1);
        capture(&sink, 200..400);
        assert_eq!(tap.overruns(), 0, "the second step has consumed nothing");

        // Both have started, and nothing takes from the feed any more.
        second.grant(1);
        capture(&sink, 400..400 + DEFAULT_RING_CAP as u64);
        assert_eq!(tap.overruns(), 0, "the ring holds this much");
        capture(&sink, 500..510);
        assert_eq!(tap.overruns(), 10, "and drops what it cannot");
    }

    // TEST7448: under on_overrun=fail, the item a full ring refuses is lost
    // to the overrun that ends the feed, and is counted as one: the feed's
    // tally and the runtime-wide counter each say one item was lost, and the
    // stream ends with the FEED_OVERRUN error naming it.
    #[tokio::test]
    async fn test7448_a_feed_that_fails_on_overrun_counts_the_item_it_refused() {
        let (sink, mut opened) = feed(r#"{"on_overrun":"fail","params":{"ring":2}}"#);
        let runtime_overruns = Arc::clone(&opened.handle.shared.runtime_overruns);
        started(&sink, &mut opened).await;
        // The reader has started, and lags: what the feeder can take is taken,
        // two items fill the ring and the next is refused.
        let mut captured = 1;
        for _ in 0..=DELIVERY_CHANNEL_CAP {
            capture(&sink, captured..captured + 1);
            captured += 1;
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while !opened.handle.shared.state.lock().unwrap().ring.is_empty() {
                    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                }
            })
            .await
            .expect("the feeder takes it");
        }
        capture(&sink, captured..captured + 2);
        let refused = captured + 2;
        assert!(
            !sink.push(LiveFeedItem { payload: vec![2], pts_us: refused, capture_ts_us: refused }),
            "a full ring under fail ends the feed"
        );

        let mut delivered = 1;
        let error = loop {
            match opened.rx.recv().await.expect("the feed ends with its error") {
                Ok(_) => delivered += 1,
                Err(error) => break error.to_string(),
            }
        };
        assert!(error.contains("FEED_OVERRUN") && error.contains(&format!("seq={refused}")), "{error}");
        assert!(opened.rx.recv().await.is_none(), "nothing follows the error");
        assert_eq!(delivered, captured, "what the feeder took is delivered");

        let tally = opened.handle.clone().of_source(MEDIA_LIVE_SYNTHETIC, None).tally().expect("a bound handle tallies");
        assert_eq!((tally.items, tally.overruns), (captured, 1), "the refused item is the one lost");
        assert_eq!(opened.handle.overruns(), 1);
        assert_eq!(runtime_overruns.load(Ordering::SeqCst), 1, "the runtime-wide counter counts it too");
    }

    // TEST7479: a feed whose reader starts late loses nothing: everything
    // captured before the reader took its first item is delivered, in order
    // from the first, with no gap and no overrun counted.
    #[tokio::test]
    async fn test7479_a_feed_keeps_everything_until_its_reader_starts() {
        // A microphone's items, 10 ms each: 5 s of them before the reader
        // starts and 1 s after.
        const CAPTURED: u64 = 600;
        let mut opened = bridge_feed(LiveFeedSelector::default(), Arc::new(AtomicU64::new(0)), |_, sink| {
            std::thread::spawn(move || {
                for index in 0..CAPTURED {
                    let item = LiveFeedItem {
                        payload: index.to_be_bytes().to_vec(),
                        pts_us: index * 10_000,
                        capture_ts_us: index,
                    };
                    assert!(sink.push(item), "the feed closed at item {index}");
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                sink.finish();
            });
            Ok(None)
        })
        .expect("the feed opens");
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;

        let mut delivered: Vec<u64> = Vec::new();
        while let Some(item) = opened.rx.recv().await {
            let (value, meta) = item.expect("the feed ends cleanly");
            let ciborium::Value::Bytes(bytes) = value else {
                panic!("a captured item is its bytes, got {value:?}");
            };
            assert!(!meta.expect("an item carries its meta").contains_key("gap"), "nothing is lost before an item");
            delivered.push(u64::from_be_bytes(bytes.try_into().expect("an index")));
        }
        assert_eq!(delivered, (0..CAPTURED).collect::<Vec<_>>());
        assert_eq!(opened.handle.overruns(), 0);
    }
}
