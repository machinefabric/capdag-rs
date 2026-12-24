//! Unified per-request state for routing runtimes (L7/L8).
//!
//! One `RequestState` per in-flight request replaces the parallel routing maps
//! (routing entry, origin, peer markers, parent→child links, response channel,
//! rid→xid index) that previously had to be mutated consistently by hand.
//! Registration and termination are single operations: a request is registered
//! once and terminated once (End | Err | Cancelled | MasterDied); after
//! `terminate` returns, zero state for the key remains (L7).
//!
//! The table is also the observability substrate: per-stream flow counters,
//! phase tracking, and a bounded ring of recently-terminated summaries feed the
//! protocol stats snapshots (L8) without retaining routing state.

use crate::bifaci::frame::{CancelReason, Frame, FrameType, MessageId};
use crate::bifaci::relay_switch::CartridgeAddress;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::mpsc;

/// (XID, RID) — the unique key of a routed request.
pub type RequestKey = (MessageId, MessageId);

/// Stable admission identity for one cartridge behind one relay master.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AdmissionKey {
    pub master_idx: usize,
    pub cartridge: CartridgeAddress,
}

/// How long a queued request waits for an admission target that has gone
/// unavailable before it is failed.
///
/// A cartridge disappearing from its host's inventory is not, by itself, a
/// reason to fail work that has not started: the process may be respawning, the
/// host may be re-publishing its roster, or a transient registry outage may have
/// briefly retired and then restored the install. 17.2 requires that queued
/// bodies are NOT assigned terminal failure from another body's process loss and
/// that "once a replacement instance advertises capacity, subsequent queued work
/// is admitted to that live instance" — this window is how long we hold the
/// queue open for that replacement to appear.
///
/// It is a bound, not a retry: when it expires the wait fails hard and the
/// failure is classified `environment`, so a target that is genuinely gone
/// surfaces promptly instead of hanging the run.
pub const ADMISSION_UNAVAILABLE_GRACE: std::time::Duration = std::time::Duration::from_secs(60);

/// One pool of one cartridge install behind one master — the unit permits
/// are held against (see `bifaci::pools`: a cap is a pool of one, `all` is
/// the pool of every cap, and a dispatch is admitted through its cap's
/// whole pool CHAIN).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PoolKey {
    pub install: AdmissionKey,
    pub pool: String,
}

/// Install-level admission state: the cartridge's pools and its waiters — the
/// model's (`formal/CapDAG/Bifaci/Pools.lean`) — and whether the cartridge is
/// there. Outages are a PROCESS fact (a respawn, a roster republish), so they
/// are tracked per install and apply to every pool of that install.
#[derive(Debug)]
struct InstallState {
    pools: crate::formal::bifaci::pools::State,
    /// `None` while the target is available; `Some(since)` from the moment it
    /// went unavailable. Kept as an instant rather than a bool so the grace
    /// window measures the OUTAGE, not the arrival time of each waiter — a
    /// request that queues late into an outage does not get a fresh window.
    /// `tokio::time::Instant` so the window is on the same clock as the timeout
    /// that waits it out (and so tests can drive it deterministically).
    unavailable_since: Option<tokio::time::Instant>,
}

impl Default for InstallState {
    fn default() -> Self {
        Self {
            pools: crate::formal::bifaci::pools::state::empty(),
            unavailable_since: None,
        }
    }
}

impl InstallState {
    fn mark_unavailable(&mut self, now: tokio::time::Instant) {
        self.unavailable_since.get_or_insert(now);
    }

    /// How long the target has been unavailable, in milliseconds; `None` while
    /// it is available.
    fn unavailable_for(&self, now: tokio::time::Instant) -> Option<lungo::Nat> {
        self.unavailable_since
            .map(|since| lungo::Nat::from(now.duration_since(since).as_millis() as u64))
    }
}

#[derive(Debug)]
struct AdmissionInner {
    installs: HashMap<AdmissionKey, InstallState>,
    /// [`ADMISSION_UNAVAILABLE_GRACE`] in production. Tests shorten it to drive
    /// the expiry path without sleeping through a real minute — the same hook
    /// the Go, Python and ObjC mirrors expose, so the four implementations test
    /// this identically.
    grace: std::time::Duration,
}

impl Default for AdmissionInner {
    fn default() -> Self {
        Self {
            installs: HashMap::new(),
            grace: ADMISSION_UNAVAILABLE_GRACE,
        }
    }
}

/// Admission shared by every request path in a RelaySwitch.
///
/// Who may go next is the proved model's decision: the first waiter, in order
/// of arrival, whose whole pool chain has room — the same rule the cartridge's
/// own runtime admits by. This owns the waiting: each request parks until the
/// model says it is its turn, its cartridge's outage outlasts the grace, or it
/// is cancelled.
#[derive(Debug, Clone, Default)]
pub struct AdmissionController {
    inner: Arc<Mutex<AdmissionInner>>,
    notify: Arc<tokio::sync::Notify>,
}

/// The pool names of a chain, and the one install they all belong to.
fn chain_of_one_install(chain: &[PoolKey]) -> Result<(AdmissionKey, Vec<String>), String> {
    let head = chain.first().ok_or_else(|| {
        "admission chain is empty — a dispatch always has at least its cap's own pool".to_string()
    })?;
    if let Some(other) = chain.iter().find(|key| key.install != head.install) {
        return Err(format!(
            "admission chain spans two installs ('{}' and '{}') — a dispatch is admitted through \
             one cartridge's pools",
            head.install.cartridge.id, other.install.cartridge.id
        ));
    }
    Ok((
        head.install.clone(),
        chain.iter().map(|key| key.pool.clone()).collect(),
    ))
}

impl AdmissionController {
    /// Advertise one install's full pool map: EFFECTIVE capacity per pool.
    /// A configure is the target advertising itself: it ENDS any outage,
    /// which is what releases waiters queued through a respawn or a roster
    /// round-trip.
    pub fn configure_pools(&self, install: AdmissionKey, pools: &[(String, usize)]) {
        use crate::formal::bifaci::pools::state;
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let entry = inner.installs.entry(install).or_default();
        entry.unavailable_since = None;
        for (pool, capacity) in pools {
            entry.pools = state::set_capacity(
                entry.pools.clone(),
                pool.clone(),
                lungo::Nat::from(*capacity as u64),
            );
        }
        drop(inner);
        self.notify.notify_waiters();
    }

    pub fn reconcile_master(
        &self,
        master_idx: usize,
        available: &std::collections::HashSet<AdmissionKey>,
    ) {
        let now = tokio::time::Instant::now();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for (install, state) in &mut inner.installs {
            if install.master_idx == master_idx && !available.contains(install) {
                state.mark_unavailable(now);
            }
        }
        drop(inner);
        self.notify.notify_waiters();
    }

    pub fn disable_master(&self, master_idx: usize) {
        let now = tokio::time::Instant::now();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for (install, state) in &mut inner.installs {
            if install.master_idx == master_idx {
                state.mark_unavailable(now);
            }
        }
        drop(inner);
        self.notify.notify_waiters();
    }

    /// Take an admission slot across a cap's whole pool CHAIN, waiting for
    /// capacity. The chain's FIRST key is the cap's singleton pool; admission
    /// requires EVERY chain pool to have room, decided in one critical section
    /// (no half-admission), and goes to the request that has waited longest
    /// among those whose chain has room.
    ///
    /// An UNAVAILABLE target (an install-level fact) does not fail the
    /// caller immediately. The request stays queued for
    /// [`ADMISSION_UNAVAILABLE_GRACE`] measured from the start of the
    /// outage, so a cartridge that is respawning — or that a transient
    /// registry outage briefly retired — resumes serving its queue instead
    /// of terminally failing every body waiting on it (17.2: one body's
    /// process loss must not terminate unrelated queued bodies). Only when
    /// the window expires does the wait fail, and it fails hard.
    pub async fn acquire(&self, chain: Vec<PoolKey>) -> Result<AdmissionPermit, String> {
        use crate::formal::bifaci::pools::{self as model, state};
        let (install, names) = chain_of_one_install(&chain)?;
        let ticket = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let Some(entry) = inner.installs.get_mut(&install) else {
                return Err(format!(
                    "cartridge '{}' has no configured admission pool '{}'",
                    install.cartridge.id, names[0]
                ));
            };
            // Join the line even while unavailable: the loop below owns the
            // grace window, so a request arriving mid-outage gets the same
            // treatment as one that was already waiting when the outage began.
            match state::join(entry.pools.clone(), names.iter().cloned().collect()) {
                model::Arrival::Queued { state: joined, ticket, .. } => {
                    entry.pools = joined;
                    ticket
                }
                model::Arrival::UnknownPool { name } => {
                    return Err(format!(
                        "cartridge '{}' has no configured admission pool '{}'",
                        install.cartridge.id, name
                    ));
                }
                model::Arrival::Admitted { .. } => {
                    unreachable!("joining the line never admits: admission is a turn taken from it")
                }
            }
        };
        let mut waiter = AdmissionWaiter {
            controller: self.clone(),
            install: install.clone(),
            ticket: ticket.clone(),
            queued: true,
        };
        loop {
            let notified = self.notify.notified();
            let wait_budget = {
                let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                let grace = inner.grace;
                let entry = inner
                    .installs
                    .get_mut(&install)
                    .expect("an install with a queued request keeps its admission state");
                let unavailable_for = entry.unavailable_for(tokio::time::Instant::now());
                if unavailable_for.is_none() {
                    if let Some(admitted) = state::admit(entry.pools.clone(), ticket.clone()) {
                        entry.pools = admitted;
                        waiter.queued = false;
                        drop(inner);
                        self.notify.notify_waiters();
                        return Ok(AdmissionPermit {
                            controller: self.clone(),
                            held: Some((install, names)),
                        });
                    }
                }
                match model::patience(unavailable_for, lungo::Nat::from(grace.as_millis() as u64)) {
                    // The target is there: wait for this request's turn.
                    model::Patience::Unbounded => None,
                    // Outage still inside its window: wait, but no longer than
                    // what is left of it.
                    model::Patience::AtMost { remaining } => Some(std::time::Duration::from_millis(
                        remaining.to_u64().expect("what is left of the grace fits its own unit"),
                    )),
                    // Outage outlived the window — the target is gone, not slow.
                    model::Patience::Exhausted => {
                        drop(inner);
                        return Err(format!(
                            "cartridge '{}' was unavailable for longer than {}s while this request \
                             waited for capacity",
                            install.cartridge.id,
                            grace.as_secs()
                        ));
                    }
                }
            };
            match wait_budget {
                None => notified.await,
                // A timeout here is not an error: it means the grace window is
                // up, and the next loop iteration asks again and decides.
                Some(remaining) => {
                    let _ = tokio::time::timeout(remaining, notified).await;
                }
            }
        }
    }

    /// Shorten the outage window. Tests only: production always uses
    /// [`ADMISSION_UNAVAILABLE_GRACE`].
    #[cfg(test)]
    fn set_grace_for_test(&self, grace: std::time::Duration) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.grace = grace;
    }

    fn cancel_waiter(&self, install: &AdmissionKey, ticket: &lungo::Nat) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = inner.installs.get_mut(install) {
            entry.pools =
                crate::formal::bifaci::pools::state::leave(entry.pools.clone(), ticket.clone());
        }
        drop(inner);
        self.notify.notify_waiters();
    }

    fn release(&self, install: &AdmissionKey, chain: &[String]) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let entry = inner
            .installs
            .get_mut(install)
            .expect("admission permit references an unknown install");
        entry.pools = crate::formal::bifaci::pools::state::release(
            entry.pools.clone(),
            chain.iter().cloned().collect(),
        );
        drop(inner);
        self.notify.notify_waiters();
    }

    /// The tickets in an install's line, in order of arrival (tests and
    /// diagnostics).
    pub fn waiting(&self, install: &AdmissionKey) -> Vec<u64> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .installs
            .get(install)
            .map(|entry| {
                (&entry.pools.queue)
                    .into_iter()
                    .map(|waiter| waiter.ticket.to_u64().expect("a ticket counts arrivals"))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Per pool of an install: how many requests hold a slot in it (tests and
    /// diagnostics).
    pub fn active(&self, install: &AdmissionKey) -> Vec<(String, u64)> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .installs
            .get(install)
            .map(|entry| {
                (&entry.pools.pools)
                    .into_iter()
                    .map(|pool| {
                        (
                            pool.name.clone(),
                            pool.active.to_u64().expect("an active count is a count of live requests"),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
}

struct AdmissionWaiter {
    controller: AdmissionController,
    install: AdmissionKey,
    ticket: lungo::Nat,
    queued: bool,
}

impl Drop for AdmissionWaiter {
    fn drop(&mut self) {
        if self.queued {
            self.controller.cancel_waiter(&self.install, &self.ticket);
        }
    }
}

pub struct AdmissionPermit {
    controller: AdmissionController,
    /// The install and the pool chain this permit holds a slot in.
    held: Option<(AdmissionKey, Vec<String>)>,
}

impl std::fmt::Debug for AdmissionPermit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdmissionPermit")
            .field("held", &self.held)
            .finish()
    }
}

impl Drop for AdmissionPermit {
    fn drop(&mut self) {
        if let Some((install, chain)) = self.held.take() {
            self.controller.release(&install, &chain);
        }
    }
}

/// A dev cartridge's identity named `id`, for tests that address a request.
#[cfg(test)]
pub(crate) fn test_cartridge(id: &str) -> CartridgeAddress {
    CartridgeAddress {
        registry_url: None,
        channel: crate::bifaci::cartridge_repo::CartridgeChannel::Nightly,
        id: id.to_string(),
        version: "1.0.0".to_string(),
        sha256: format!("{id}-sha256"),
    }
}

/// Where a request came from and where it is going: the masters, and the
/// cartridge it is addressed to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutingEntry {
    /// Master the request arrived from (None = external caller / engine).
    pub source_master_idx: Option<usize>,
    /// Master the request was dispatched to.
    pub destination_master_idx: usize,
    /// The cartridge, behind that master, the request is addressed to.
    pub destination_cartridge: CartridgeAddress,
}

/// How a request's lifecycle ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalKind {
    End,
    Err,
    Cancelled,
    MasterDied,
}

impl TerminalKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            TerminalKind::End => "end",
            TerminalKind::Err => "err",
            TerminalKind::Cancelled => "cancelled",
            TerminalKind::MasterDied => "master_died",
        }
    }
}

impl TerminalKind {
    /// The end a frame of this type is, if it is one: END or ERR. Cancellation
    /// and a dead master end a request without a frame of its flow.
    pub fn of_frame(frame_type: FrameType) -> Option<TerminalKind> {
        use crate::formal::bifaci::request::Terminal;
        match crate::formal::bifaci::request::terminal_of(frame_type.model())? {
            Terminal::Finished => Some(TerminalKind::End),
            Terminal::Failed => Some(TerminalKind::Err),
            Terminal::Cancelled => Some(TerminalKind::Cancelled),
            Terminal::MasterDied => Some(TerminalKind::MasterDied),
        }
    }
}

/// Where a routing runtime sends a frame (L6): to its request; nowhere, because
/// it crossed its request's end in flight; or nowhere, because no such request
/// is known — which is the one that means something went wrong.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Disposition {
    Route,
    /// A benign post-terminal straggler: counted, never a drop.
    Straggler,
    /// A routing anomaly: a counted `no_route` drop.
    NoRoute,
}

impl Disposition {
    /// The model's decision, given whether the frame's request is live here and
    /// whether it ended lately (`formal/CapDAG/Bifaci/Request.lean`).
    pub fn of(live: bool, ended_lately: bool) -> Disposition {
        use crate::formal::bifaci::request::Disposition as Model;
        match crate::formal::bifaci::request::dispose(live, ended_lately) {
            Model::Route => Disposition::Route,
            Model::Straggler => Disposition::Straggler,
            Model::NoRoute => Disposition::NoRoute,
        }
    }
}

/// The order of one call's frames as a receiver takes them in, checked frame
/// by frame with the proved model (`formal/CapDAG/Bifaci/Request.lean`,
/// `Emission.step`; stepping is `check`, `step_is_check`): a stream started
/// twice, a chunk or an end for a stream that is not open, a `chunk_index`
/// other than the number of chunks received on its stream, a `chunk_count`
/// that differs from it, END with a stream open, and any frame after END or
/// ERR are each refused, naming what is wrong. Frames that are not of the
/// flow (`Frame::is_flow_frame`) are not passed to the model.
#[derive(Debug, Clone)]
pub struct ReceivedFlow {
    state: crate::formal::bifaci::request::Emission,
}

impl Default for ReceivedFlow {
    fn default() -> Self {
        Self::new()
    }
}

impl ReceivedFlow {
    pub fn new() -> Self {
        Self {
            state: crate::formal::bifaci::request::emission::start(),
        }
    }

    /// Take in the next frame of the call. On a violation the flow is
    /// broken: the error says what is wrong, and the state is left where the
    /// last frame in order put it.
    pub fn receive(&mut self, frame: &Frame) -> Result<(), String> {
        use crate::formal::bifaci::request::{emission, Emitted};
        if !frame.is_flow_frame() {
            return Ok(());
        }
        let stream = || {
            frame
                .stream_id
                .clone()
                .ok_or_else(|| format!("{:?} frame names no stream", frame.frame_type))
        };
        let emitted = match frame.frame_type {
            FrameType::StreamStart => Emitted::StreamStart { stream: stream()? },
            FrameType::Chunk => Emitted::Chunk {
                stream: stream()?,
                index: lungo::Nat::from(frame.chunk_index.ok_or_else(|| {
                    format!(
                        "chunk on stream {} carries no chunk_index",
                        frame.stream_id.as_deref().unwrap_or("?")
                    )
                })?),
            },
            FrameType::StreamEnd => Emitted::StreamEnd {
                stream: stream()?,
                count: frame.chunk_count.map(lungo::Nat::from),
            },
            FrameType::End => Emitted::Fin,
            FrameType::Err => Emitted::Err,
            _ => Emitted::Other,
        };
        match emission::step(self.state.clone(), emitted) {
            Ok(next) => {
                self.state = next;
                Ok(())
            }
            Err(violation) => Err(Self::describe(violation)),
        }
    }

    fn describe(violation: crate::formal::bifaci::request::Violation) -> String {
        use crate::formal::bifaci::request::Violation;
        match violation {
            Violation::AfterEnd => "a frame after the call's END or ERR".to_string(),
            Violation::StreamRestarted { stream } => format!("stream {stream} started twice"),
            Violation::StreamNotOpen { stream } => {
                format!("a chunk or end for stream {stream}, which is not open")
            }
            Violation::ChunkOutOfPlace { stream, expected, got } => {
                format!("chunk out of place on stream {stream}: expected {expected}, got {got}")
            }
            Violation::ChunkCountWrong { stream, sent, said } => {
                format!("chunk count wrong on stream {stream}: sent {sent}, said {said}")
            }
            Violation::EndWithOpenStream { stream } => {
                format!("END with stream {stream} still open")
            }
        }
    }
}

/// Live phase of a request. `Terminated` never appears in the active table —
/// termination removes the entry (L7) and leaves a `TerminatedSummary` in the
/// recent ring instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestPhase {
    /// Registered; no flow frames observed yet.
    Created,
    /// At least one flow frame has moved through the runtime.
    Streaming,
}

/// Direction of a recorded frame relative to this runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameDirection {
    Inbound,
    Outbound,
}

/// Per-stream flow accounting. Keyed by stream_id (None = frames not tied to a
/// specific stream: REQ, END, ERR, LOG).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StreamFlowStats {
    pub frames_in: u64,
    pub frames_out: u64,
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub chunks_in: u64,
    pub chunks_out: u64,
    /// The stream's REMAINING credit window as observed by this runtime: the
    /// negotiated initial window, plus credits granted through this runtime,
    /// minus chunks that consumed them (in either direction — a stream's
    /// chunks flow one way and its grants the other). Non-negative in healthy
    /// operation; a negative value means the producer overran its window.
    /// Diagnostic — the endpoints hold the authoritative windows.
    pub credit_outstanding: i64,
    /// Stream announced with unbounded=true (no length promise).
    pub unbounded: bool,
    /// STREAM_END observed.
    pub ended: bool,
}

/// Everything a routing runtime knows about one in-flight request.
#[derive(Debug)]
pub struct RequestState {
    pub routing: RoutingEntry,
    /// Master index the response must return to (None = external caller).
    pub origin: Option<usize>,
    /// Response delivery channel for externally-registered requests.
    pub external_channel: Option<mpsc::UnboundedSender<Frame>>,
    /// Whether this is a cartridge-initiated peer invocation.
    pub is_peer: bool,
    /// Cap URN of the originating REQ, when known at registration — the
    /// request's nameable identity on the L8 surface. Without it a stats
    /// snapshot shows only anonymous rids, making background chatter
    /// indistinguishable from run traffic.
    pub cap_urn: Option<String>,
    /// Capacity slot held until the existing terminal path removes this state.
    pub admission_permit: Option<AdmissionPermit>,
    /// Child peer calls spawned under this request (cancel cascade).
    pub children: Vec<RequestKey>,
    pub phase: RequestPhase,
    /// Per-stream flow stats (None key = non-stream frames).
    pub streams: HashMap<Option<String>, StreamFlowStats>,
    /// The NEGOTIATED initial credit window of this request's destination —
    /// the ledger seed for every stream (see
    /// [`StreamFlowStats::credit_outstanding`]).
    pub initial_credit: u64,
    pub created_at: Instant,
    pub last_activity: Instant,
}

impl RequestState {
    pub fn new(
        routing: RoutingEntry,
        origin: Option<usize>,
        external_channel: Option<mpsc::UnboundedSender<Frame>>,
        is_peer: bool,
        initial_credit: u64,
    ) -> Self {
        let now = Instant::now();
        Self {
            routing,
            origin,
            external_channel,
            is_peer,
            cap_urn: None,
            admission_permit: None,
            children: Vec::new(),
            phase: RequestPhase::Created,
            streams: HashMap::new(),
            initial_credit,
            created_at: now,
            last_activity: now,
        }
    }

    /// Attach the originating REQ's cap URN — the request's nameable
    /// identity in observability surfaces.
    pub fn with_cap_urn(mut self, cap_urn: Option<String>) -> Self {
        self.cap_urn = cap_urn;
        self
    }

    pub fn with_admission_permit(mut self, permit: AdmissionPermit) -> Self {
        self.admission_permit = Some(permit);
        self
    }

    fn record(&mut self, direction: FrameDirection, frame: &Frame) {
        use crate::formal::bifaci::request as model;
        self.last_activity = Instant::now();
        self.phase = match model::phase::after(
            match self.phase {
                RequestPhase::Created => model::Phase::Created,
                RequestPhase::Streaming => model::Phase::Streaming,
            },
            frame.frame_type.model(),
        ) {
            model::Phase::Created => RequestPhase::Created,
            model::Phase::Streaming => RequestPhase::Streaming,
        };
        // A fresh stream starts with the NEGOTIATED initial window (L10): the
        // producer may send that many chunks before any CREDIT frame arrives,
        // so a ledger that starts at zero reads every healthy stream as
        // negative by exactly the initial window.
        let initial_credit = self.initial_credit as i64;
        let stats = self
            .streams
            .entry(frame.stream_id.clone())
            .or_insert_with(|| StreamFlowStats {
                credit_outstanding: initial_credit,
                ..StreamFlowStats::default()
            });
        let bytes = frame.payload.as_ref().map(|p| p.len() as u64).unwrap_or(0);
        match direction {
            FrameDirection::Inbound => {
                stats.frames_in += 1;
                stats.bytes_in += bytes;
                if frame.frame_type == FrameType::Chunk {
                    stats.chunks_in += 1;
                }
            }
            FrameDirection::Outbound => {
                stats.frames_out += 1;
                stats.bytes_out += bytes;
                if frame.frame_type == FrameType::Chunk {
                    stats.chunks_out += 1;
                }
            }
        }
        // A chunk consumes one credit from ITS stream's window regardless of
        // which way it flows past this runtime — a stream's chunks all flow
        // one direction, and its grants flow the other. The arithmetic is the
        // model's ledger.
        stats.credit_outstanding = model::ledger(
            lungo::Int::from(stats.credit_outstanding),
            frame.frame_type.model(),
            lungo::Nat::from(frame.credit_count().unwrap_or(0)),
        )
        .to_i64()
        .expect("a stream's credit ledger stays within the counts of frames that moved it");
        match frame.frame_type {
            FrameType::StreamStart if frame.is_unbounded() => stats.unbounded = true,
            FrameType::StreamEnd => stats.ended = true,
            _ => {}
        }
    }
}

/// The error a request ended with, as its ERR frame declared it
/// (docs/failure-taxonomy.md).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestFailure {
    pub code: String,
    pub class: crate::failure::AttributionClass,
    pub message: String,
}

impl RequestFailure {
    /// What `frame` declares, when it is an ERR frame that carries its code,
    /// class and message; every ERR read off the wire does.
    pub fn of_frame(frame: &Frame) -> Option<Self> {
        Some(Self {
            code: frame.error_code()?.to_string(),
            class: frame.attribution_class().ok()?,
            message: frame.error_message()?.to_string(),
        })
    }
}

/// Summary of a finished request, retained in a bounded ring for stats.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TerminatedSummary {
    pub xid: String,
    pub rid: String,
    pub kind: TerminalKind,
    /// WHY a `Cancelled` termination happened — the Cancel's attribution, in
    /// the ERR vocabulary: the terminal code (`CANCELLED` /
    /// `ABORTED_COLLATERAL` / `ABORTED`, always present for a cancelled kind),
    /// the class (`user` for an operator's cancel, the originating failure's
    /// class for collateral, the host's for a host abort; None when the
    /// cancel was unattributed), and the reason. Never present for any other
    /// kind. Surfaces read it to say "aborted — step X failed" instead of
    /// the one word "cancelled".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancel_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancel_class: Option<crate::failure::AttributionClass>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancel_reason: Option<String>,
    /// WHY an `Err` termination happened: the ERR frame's own identity and
    /// message. None for any other kind, and for a request the switch itself
    /// gave up on with no ERR frame (a probe).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<RequestFailure>,
    pub is_peer: bool,
    #[serde(default)]
    pub cap_urn: Option<String>,
    pub lifetime_ms: u64,
    pub frames_in: u64,
    pub frames_out: u64,
    pub bytes_in: u64,
    pub bytes_out: u64,
}

/// How many terminated-request summaries the ring retains.
const RECENT_TERMINATED_CAP: usize = 64;

/// The unified request table (L7): one entry per in-flight request, one
/// registration, one termination, plus the rid→xid secondary index and the
/// recently-terminated ring.
pub struct RequestTable {
    entries: HashMap<RequestKey, RequestState>,
    rid_index: HashMap<MessageId, MessageId>,
    recent_terminated: VecDeque<TerminatedSummary>,
    /// How many terminated-request summaries the ring keeps.
    recent_capacity: usize,
    total_registered: u64,
    terminated_by_kind: BTreeMap<&'static str, u64>,
    /// Called with every termination's summary, synchronously under the
    /// table guard — observers must be cheap and non-blocking (an engine
    /// aggregating per-run history, a test recorder). The bounded ring
    /// serves polling; this hook serves accumulation that must not miss
    /// terminations between polls (the ring evicts at 64).
    terminate_observer: Option<Box<dyn Fn(&TerminatedSummary) + Send + Sync>>,
}

impl std::fmt::Debug for RequestTable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RequestTable")
            .field("entries", &self.entries.len())
            .field("recent_terminated", &self.recent_terminated.len())
            .field("total_registered", &self.total_registered)
            .finish()
    }
}

impl Default for RequestTable {
    fn default() -> Self {
        Self::with_recent_capacity(RECENT_TERMINATED_CAP)
    }
}

impl RequestTable {
    pub fn new() -> Self {
        Self::default()
    }

    /// A table that remembers the last `recent_capacity` terminations. Every
    /// runtime uses [`RECENT_TERMINATED_CAP`]; a smaller ring is how the
    /// conformance scripts reach eviction in a handful of steps.
    pub fn with_recent_capacity(recent_capacity: usize) -> Self {
        assert!(recent_capacity > 0, "a request table remembers at least its last termination");
        Self {
            entries: HashMap::new(),
            rid_index: HashMap::new(),
            recent_terminated: VecDeque::new(),
            recent_capacity,
            total_registered: 0,
            terminated_by_kind: BTreeMap::new(),
            terminate_observer: None,
        }
    }

    /// Where a frame for `rid` goes: to its request while one is live, and
    /// otherwise a straggler or a routing anomaly by whether it ended lately.
    pub fn disposition(&self, rid: &MessageId) -> Disposition {
        Disposition::of(self.rid_index.contains_key(rid), self.recently_terminated_rid(rid))
    }

    /// How many requests were ever registered.
    pub fn total_registered(&self) -> u64 {
        self.total_registered
    }

    /// Register a request. A request is registered exactly once (L7):
    /// re-registering a live key, or a RID already indexed to a different
    /// XID, is a protocol violation and is rejected.
    pub fn register(&mut self, key: RequestKey, state: RequestState) -> Result<(), String> {
        if self.entries.contains_key(&key) {
            return Err(format!(
                "request ({}, {}) already registered — a request is registered exactly once (L7)",
                key.0, key.1
            ));
        }
        if let Some(existing_xid) = self.rid_index.get(&key.1) {
            if *existing_xid != key.0 {
                return Err(format!(
                    "rid {} already indexed to xid {} — cannot re-index to xid {} (L7)",
                    key.1, existing_xid, key.0
                ));
            }
        }
        self.rid_index.insert(key.1.clone(), key.0.clone());
        self.entries.insert(key, state);
        self.total_registered += 1;
        Ok(())
    }

    pub fn get(&self, key: &RequestKey) -> Option<&RequestState> {
        self.entries.get(key)
    }

    pub fn get_mut(&mut self, key: &RequestKey) -> Option<&mut RequestState> {
        self.entries.get_mut(key)
    }

    pub fn contains(&self, key: &RequestKey) -> bool {
        self.entries.contains_key(key)
    }

    /// Look up the XID a bare RID belongs to (continuation frames arriving
    /// without routing IDs).
    pub fn xid_for_rid(&self, rid: &MessageId) -> Option<MessageId> {
        self.rid_index.get(rid).cloned()
    }

    /// Terminate a request: remove the entry and its rid index atomically,
    /// record a summary, and return the removed state (children for cancel
    /// cascades, the external channel for final delivery). After this returns,
    /// zero state for the key remains (L7). Returns None if the key is not
    /// live (already terminated — termination happens exactly once).
    ///
    /// `Cancelled` terminations go through [`Self::terminate_cancelled`] —
    /// a cancellation without a cause is not a state this table represents.
    pub fn terminate(&mut self, key: &RequestKey, kind: TerminalKind) -> Option<RequestState> {
        assert!(
            kind != TerminalKind::Cancelled,
            "RequestTable::terminate: Cancelled terminations carry a cause — use terminate_cancelled"
        );
        self.terminate_with(key, kind, None, None, None, None)
    }

    /// Terminate a request its responder ended with an ERR frame, recording
    /// the error on its summary.
    pub fn terminate_failed(&mut self, key: &RequestKey, err: &Frame) -> Option<RequestState> {
        self.terminate_with(key, TerminalKind::Err, None, None, None, RequestFailure::of_frame(err))
    }

    /// Terminate a request as cancelled, recording WHY (the Cancel frame's
    /// attribution) on its summary. An unattributed reason records the
    /// terminal code `CANCELLED` and no class.
    pub fn terminate_cancelled(
        &mut self,
        key: &RequestKey,
        reason: &CancelReason,
    ) -> Option<RequestState> {
        self.terminate_with(
            key,
            TerminalKind::Cancelled,
            Some(reason.terminal_code().to_string()),
            reason.class,
            reason.message.clone(),
            None,
        )
    }

    fn terminate_with(
        &mut self,
        key: &RequestKey,
        kind: TerminalKind,
        cancel_code: Option<String>,
        cancel_class: Option<crate::failure::AttributionClass>,
        cancel_reason: Option<String>,
        failure: Option<RequestFailure>,
    ) -> Option<RequestState> {
        let state = self.entries.remove(key)?;
        // Only remove the rid index if it points at THIS xid — a re-used RID
        // under another XID (never valid per register, but defensive against
        // the impossible) must not lose its index.
        if self.rid_index.get(&key.1) == Some(&key.0) {
            self.rid_index.remove(&key.1);
        }

        let totals = state
            .streams
            .values()
            .fold((0u64, 0u64, 0u64, 0u64), |acc, s| {
                (
                    acc.0 + s.frames_in,
                    acc.1 + s.frames_out,
                    acc.2 + s.bytes_in,
                    acc.3 + s.bytes_out,
                )
            });
        if self.recent_terminated.len() == self.recent_capacity {
            self.recent_terminated.pop_front();
        }
        self.recent_terminated.push_back(TerminatedSummary {
            xid: key.0.to_string(),
            rid: key.1.to_string(),
            kind,
            cancel_code,
            cancel_class,
            cancel_reason,
            failure,
            is_peer: state.is_peer,
            cap_urn: state.cap_urn.clone(),
            lifetime_ms: state.created_at.elapsed().as_millis() as u64,
            frames_in: totals.0,
            frames_out: totals.1,
            bytes_in: totals.2,
            bytes_out: totals.3,
        });
        *self.terminated_by_kind.entry(kind.as_str()).or_insert(0) += 1;
        if let Some(observer) = &self.terminate_observer {
            observer(
                self.recent_terminated
                    .back()
                    .expect("summary was just pushed"),
            );
        }
        Some(state)
    }

    /// Install the termination observer (see field docs). One observer;
    /// installing replaces any previous one.
    pub fn set_terminate_observer(
        &mut self,
        observer: Box<dyn Fn(&TerminatedSummary) + Send + Sync>,
    ) {
        self.terminate_observer = Some(observer);
    }

    /// Whether this RID belongs to a recently terminated request (the bounded
    /// `recent_terminated` ring).
    ///
    /// This is the discriminator between the two ways a frame can arrive with
    /// no routing state. A hit here means the frame CROSSED its request's
    /// terminal in flight — the ordinary teardown race of credit-based flow
    /// control (a grant or straggler emitted before the sender observed
    /// END/ERR) — which receivers count as a BENIGN post-terminal straggler
    /// (nothing went wrong; never a drop). A miss means the
    /// table has never known the RID within the ring's horizon: a genuine
    /// `no_route` anomaly worth alarming on. The ring holds the last
    /// [`RECENT_TERMINATED_CAP`] terminations; the race window is
    /// milliseconds, so eviction cannot misclassify a real race, only age a
    /// pathologically late frame back into `no_route` — where something that
    /// stale belongs.
    pub fn recently_terminated_rid(&self, rid: &MessageId) -> bool {
        let rid = rid.to_string();
        self.recent_terminated.iter().any(|s| s.rid == rid)
    }

    /// How a recently terminated RID ended (newest summary for the RID), or
    /// None when the RID is live or unknown within the ring's horizon.
    pub fn recent_terminal_of_rid(&self, rid: &MessageId) -> Option<&TerminatedSummary> {
        let rid = rid.to_string();
        self.recent_terminated.iter().rev().find(|s| s.rid == rid)
    }

    /// Record a frame moving through the runtime for this request.
    /// Unknown keys are ignored — the caller decides whether that is a
    /// counted drop (it is, at the routing layer) — recording is accounting,
    /// not routing.
    pub fn record_frame(&mut self, key: &RequestKey, direction: FrameDirection, frame: &Frame) {
        if let Some(state) = self.entries.get_mut(key) {
            state.record(direction, frame);
        }
    }

    /// Register a child peer call under its parent (cancel cascade).
    pub fn link_child(&mut self, parent: &RequestKey, child: RequestKey) {
        if let Some(state) = self.entries.get_mut(parent) {
            state.children.push(child);
        }
    }

    /// Keys of all live requests (for sweeps). Cloned so the caller can
    /// mutate the table while iterating.
    pub fn keys(&self) -> Vec<RequestKey> {
        self.entries.keys().cloned().collect()
    }

    /// Keys of live requests matching a predicate on their state.
    pub fn keys_where(&self, pred: impl Fn(&RequestState) -> bool) -> Vec<RequestKey> {
        self.entries
            .iter()
            .filter(|(_, s)| pred(s))
            .map(|(k, _)| k.clone())
            .collect()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Serializable snapshot of the table: live requests + recent terminations
    /// + lifetime totals. Field names are the mirror contract.
    pub fn snapshot(&self) -> RequestTableSnapshot {
        let mut active: Vec<RequestSnapshot> = self
            .entries
            .iter()
            .map(|(key, s)| RequestSnapshot {
                xid: key.0.to_string(),
                rid: key.1.to_string(),
                phase: s.phase,
                is_peer: s.is_peer,
                cap_urn: s.cap_urn.clone(),
                origin_master: s.origin,
                destination_master: s.routing.destination_master_idx,
                age_ms: s.created_at.elapsed().as_millis() as u64,
                idle_ms: s.last_activity.elapsed().as_millis() as u64,
                children: s.children.len() as u64,
                streams: s
                    .streams
                    .iter()
                    .map(|(id, stats)| StreamSnapshot {
                        stream_id: id.clone(),
                        stats: stats.clone(),
                    })
                    .collect(),
            })
            .collect();
        active.sort_by(|a, b| a.rid.cmp(&b.rid));
        RequestTableSnapshot {
            active,
            recent_terminated: self.recent_terminated.iter().cloned().collect(),
            total_registered: self.total_registered,
            terminated_by_kind: self
                .terminated_by_kind
                .iter()
                .map(|(k, v)| (k.to_string(), *v))
                .collect(),
        }
    }
}

/// One stream's stats in a snapshot.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamSnapshot {
    pub stream_id: Option<String>,
    #[serde(flatten)]
    pub stats: StreamFlowStats,
}

/// One live request in a snapshot.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RequestSnapshot {
    pub xid: String,
    pub rid: String,
    pub phase: RequestPhase,
    pub is_peer: bool,
    #[serde(default)]
    pub cap_urn: Option<String>,
    pub origin_master: Option<usize>,
    pub destination_master: usize,
    pub age_ms: u64,
    pub idle_ms: u64,
    pub children: u64,
    pub streams: Vec<StreamSnapshot>,
}

/// Full table snapshot: the L8 observability surface for request state.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RequestTableSnapshot {
    pub active: Vec<RequestSnapshot>,
    pub recent_terminated: Vec<TerminatedSummary>,
    pub total_registered: u64,
    pub terminated_by_kind: BTreeMap<String, u64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn admission_key() -> AdmissionKey {
        AdmissionKey {
            master_idx: 0,
            cartridge: CartridgeAddress {
                registry_url: Some("https://registry.example".to_string()),
                channel: crate::bifaci::cartridge_repo::CartridgeChannel::Release,
                id: "candle".to_string(),
                version: "1.0.0".to_string(),
                sha256: "abc123".to_string(),
            },
        }
    }

    fn pool_key(install: &AdmissionKey, pool: &str) -> PoolKey {
        PoolKey {
            install: install.clone(),
            pool: pool.to_string(),
        }
    }

    /// The minimal chain: a cap addressed through its install's `all` pool.
    fn all_chain(install: &AdmissionKey) -> Vec<PoolKey> {
        vec![pool_key(install, "all")]
    }

    // TEST7110: admission is strict FIFO and a terminal request releases exactly
    // one capacity slot for the next body.
    #[tokio::test]
    async fn test7110_admission_fifo_releases_one_waiter() {
        let controller = AdmissionController::default();
        let key = admission_key();
        controller.configure_pools(key.clone(), &[("all".to_string(), 1)]);
        let first = controller.acquire(all_chain(&key)).await.unwrap();

        let second_controller = controller.clone();
        let second_key = key.clone();
        let second = tokio::spawn(async move { second_controller.acquire(all_chain(&second_key)).await });
        tokio::task::yield_now().await;
        let third_controller = controller.clone();
        let third_key = key.clone();
        let third = tokio::spawn(async move { third_controller.acquire(all_chain(&third_key)).await });
        tokio::task::yield_now().await;
        assert!(!second.is_finished());
        assert!(!third.is_finished());

        drop(first);
        let second_permit = tokio::time::timeout(std::time::Duration::from_secs(1), second)
            .await
            .expect("second FIFO waiter must be admitted")
            .expect("second waiter task must not fail")
            .expect("second waiter must acquire its slot");
        assert!(!third.is_finished(), "one release admits only one waiter");
        drop(second_permit);
        tokio::time::timeout(std::time::Duration::from_secs(1), third)
            .await
            .expect("third FIFO waiter must be admitted next")
            .expect("third waiter task must not fail")
            .expect("third waiter must acquire its slot");
    }

    // TEST7111: cancelling a queued body removes its ticket; it cannot strand
    // later ForEach bodies behind a dead queue head.
    #[tokio::test]
    async fn test7111_cancelled_admission_waiter_cannot_block_queue() {
        let controller = AdmissionController::default();
        let key = admission_key();
        controller.configure_pools(key.clone(), &[("all".to_string(), 1)]);
        let active = controller.acquire(all_chain(&key)).await.unwrap();

        let cancelled_controller = controller.clone();
        let cancelled_key = key.clone();
        let cancelled =
            tokio::spawn(async move { cancelled_controller.acquire(all_chain(&cancelled_key)).await });
        tokio::task::yield_now().await;
        cancelled.abort();
        let _ = cancelled.await;

        let next_controller = controller.clone();
        let next_key = key.clone();
        let next = tokio::spawn(async move { next_controller.acquire(all_chain(&next_key)).await });
        tokio::task::yield_now().await;
        drop(active);
        tokio::time::timeout(std::time::Duration::from_secs(1), next)
            .await
            .expect("later waiter must pass the cancelled ticket")
            .expect("later waiter task must not fail")
            .expect("later waiter must acquire its slot");
    }

    // TEST7112: the post-HELLO capacity update wakes already queued work. This
    // is what changes an unstarted cartridge's one bootstrap slot to its
    // authoritative runtime capacity without waiting for the first body to end.
    #[tokio::test]
    async fn test7112_capacity_reconfiguration_wakes_existing_waiters() {
        let controller = AdmissionController::default();
        let key = admission_key();
        controller.configure_pools(key.clone(), &[("all".to_string(), 1)]);
        let active = controller.acquire(all_chain(&key)).await.unwrap();

        let waiting_controller = controller.clone();
        let waiting_key = key.clone();
        let waiting = tokio::spawn(async move { waiting_controller.acquire(all_chain(&waiting_key)).await });
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished());

        controller.configure_pools(key, &[("all".to_string(), 0)]);
        let concurrently_admitted =
            tokio::time::timeout(std::time::Duration::from_secs(1), waiting)
                .await
                .expect("unlimited HELLO capacity must wake queued work")
                .expect("queued waiter task must not fail")
                .expect("queued waiter must acquire its slot");
        drop(concurrently_admitted);
        drop(active);
    }

    // TEST7114: a cartridge that disappears and comes back does NOT terminally
    // fail the work queued behind it. This is 17.2's "queued bodies are not
    // assigned terminal failure from another body's process loss; once a
    // replacement instance advertises capacity, subsequent queued work is
    // admitted to that live instance".
    //
    // The regression this pins: a single failed registry-manifest fetch retired
    // three live cartridges for ~24s, and every queued ForEach body was failed
    // with "became unavailable while waiting for capacity" — 195 bodies lost to
    // an outage that had already healed.
    #[tokio::test]
    async fn test7114_transient_unavailability_does_not_fail_queued_work() {
        let controller = AdmissionController::default();
        let key = admission_key();
        controller.configure_pools(key.clone(), &[("all".to_string(), 1)]);
        let active = controller.acquire(all_chain(&key)).await.unwrap();

        let waiting_controller = controller.clone();
        let waiting_key = key.clone();
        let waiting = tokio::spawn(async move { waiting_controller.acquire(all_chain(&waiting_key)).await });
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished());

        // The target vanishes from its host's inventory...
        controller.disable_master(key.master_idx);
        tokio::task::yield_now().await;
        assert!(
            !waiting.is_finished(),
            "an outage inside the grace window must not fail queued work"
        );

        // ...and comes back, which is what must release the queue.
        controller.configure_pools(key.clone(), &[("all".to_string(), 1)]);
        drop(active);
        tokio::time::timeout(std::time::Duration::from_secs(1), waiting)
            .await
            .expect("a restored admission target must admit the work queued on it")
            .expect("queued waiter task must not fail")
            .expect("queued work must acquire the restored target");
    }

    // TEST1943: the grace window is a BOUND, not a hang. A target that stays
    // gone fails its queued work once the window expires, so a cartridge that
    // is genuinely retired surfaces as a failure instead of stalling the run
    // forever.
    #[tokio::test]
    async fn test1943_outage_outliving_the_grace_window_fails_queued_work() {
        let controller = AdmissionController::default();
        // Shorten the window so the expiry path is exercised without sleeping
        // through a real minute. Production uses ADMISSION_UNAVAILABLE_GRACE.
        controller.set_grace_for_test(std::time::Duration::from_millis(150));
        let key = admission_key();
        controller.configure_pools(key.clone(), &[("all".to_string(), 1)]);
        let active = controller.acquire(all_chain(&key)).await.unwrap();

        let waiting_controller = controller.clone();
        let waiting_key = key.clone();
        let waiting = tokio::spawn(async move { waiting_controller.acquire(all_chain(&waiting_key)).await });
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished());

        controller.disable_master(key.master_idx);
        let error = tokio::time::timeout(std::time::Duration::from_secs(3), waiting)
            .await
            .expect("an expired grace window must wake queued work")
            .expect("queued waiter task must not fail")
            .expect_err("queued work must not acquire a target that never came back");
        assert!(
            error.contains("unavailable for longer than"),
            "the failure must name the outage, not a generic routing error: {error}"
        );
        drop(active);
    }

    // TEST1524: chain admission is ATOMIC — a request is admitted only when
    // EVERY pool in its chain has room, and holds all of them until release.
    // A free singleton behind a full shared pool waits; releasing the shared
    // pool's holder admits it.
    #[tokio::test]
    async fn test1524_chain_admission_is_atomic_across_pools() {
        let controller = AdmissionController::default();
        let key = admission_key();
        controller.configure_pools(
            key.clone(),
            &[
                ("cap:a".to_string(), 0),
                ("cap:b".to_string(), 0),
                ("gpu".to_string(), 1),
                ("all".to_string(), 0),
            ],
        );
        let chain_a = vec![
            pool_key(&key, "cap:a"),
            pool_key(&key, "gpu"),
            pool_key(&key, "all"),
        ];
        let chain_b = vec![
            pool_key(&key, "cap:b"),
            pool_key(&key, "gpu"),
            pool_key(&key, "all"),
        ];

        let holder = controller.acquire(chain_a).await.unwrap();

        // cap:b's own singleton is free, but the shared "gpu" pool is full —
        // the whole chain must wait.
        let waiting_controller = controller.clone();
        let waiting =
            tokio::spawn(async move { waiting_controller.acquire(chain_b).await });
        tokio::task::yield_now().await;
        assert!(
            !waiting.is_finished(),
            "a full shared pool must block the whole chain"
        );

        drop(holder);
        tokio::time::timeout(std::time::Duration::from_secs(1), waiting)
            .await
            .expect("releasing the shared pool must admit the queued chain")
            .expect("queued chain task must not fail")
            .expect("queued chain must acquire all its pools");
    }

    // TEST1525: pools are ISOLATED — saturating one cap's singleton does not
    // block a different cap whose chain shares only unlimited pools.
    #[tokio::test]
    async fn test1525_disjoint_bounded_pools_admit_independently() {
        let controller = AdmissionController::default();
        let key = admission_key();
        controller.configure_pools(
            key.clone(),
            &[
                ("cap:a".to_string(), 1),
                ("cap:b".to_string(), 1),
                ("all".to_string(), 0),
            ],
        );
        let chain_a = vec![pool_key(&key, "cap:a"), pool_key(&key, "all")];
        let chain_b = vec![pool_key(&key, "cap:b"), pool_key(&key, "all")];

        let _a = controller.acquire(chain_a).await.unwrap();
        // cap:a is saturated; cap:b must admit immediately.
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            controller.acquire(chain_b),
        )
        .await
        .expect("a saturated sibling singleton must not delay this cap")
        .expect("disjoint chain must acquire immediately");
    }

    // TEST1526: acquiring a chain naming a pool the install never advertised
    // fails hard — an unknown pool is a protocol defect, never a free pass.
    #[tokio::test]
    async fn test1526_unknown_pool_in_chain_fails_hard() {
        let controller = AdmissionController::default();
        let key = admission_key();
        controller.configure_pools(key.clone(), &[("all".to_string(), 0)]);
        let error = controller
            .acquire(vec![pool_key(&key, "cap:ghost"), pool_key(&key, "all")])
            .await
            .expect_err("an unadvertised pool must refuse admission");
        assert!(
            error.contains("cap:ghost"),
            "the failure must name the unknown pool: {error}"
        );
    }

    // TEST12387: the switch admits as the model's scripts say. Every arrival
    // is a waiting task; after each thing that happens — an arrival, a release,
    // a waiter giving up, a limit changing — exactly the requests the model
    // admits have been admitted, in the model's order across caps, and each
    // pool holds what the model says it holds.
    #[tokio::test]
    async fn test12387_switch_admission_follows_the_model() {
        use crate::bifaci::conformance_tests::{conclude, rows, uint};
        let scripts = rows("admission");
        let mut wrong = Vec::new();
        for script in scripts {
            let controller = AdmissionController::default();
            let install = admission_key();
            let limits: HashMap<&str, u64> = script["capacities"]
                .as_array()
                .unwrap()
                .iter()
                .map(|c| (c["pool"].as_str().unwrap(), uint(&c["capacity"])))
                .collect();
            let names: Vec<String> =
                script["pools"].as_array().unwrap().iter().map(|n| n.as_str().unwrap().to_string()).collect();
            let advertised: Vec<(String, usize)> = names
                .iter()
                .map(|name| (name.clone(), limits.get(name.as_str()).copied().unwrap_or(0) as usize))
                .collect();
            controller.configure_pools(install.clone(), &advertised);
            let chain_of = |cap: &str| -> Vec<PoolKey> {
                let mut chain = vec![pool_key(&install, cap)];
                for pool in script["shared"].as_array().unwrap() {
                    if pool["caps"].as_array().unwrap().iter().any(|c| c.as_str() == Some(cap)) {
                        chain.push(pool_key(&install, pool["name"].as_str().unwrap()));
                    }
                }
                chain.push(pool_key(&install, "all"));
                chain
            };

            // Every arrival, by ticket: its cap, and its task until it is
            // admitted, then its permit until it is released.
            let mut waiting: Vec<(String, Option<tokio::task::JoinHandle<Result<AdmissionPermit, String>>>)> =
                Vec::new();
            let mut holding: Vec<(u64, String, AdmissionPermit)> = Vec::new();
            let mut went_before: Vec<u64> = Vec::new();

            let ops = script["ops"].as_array().unwrap();
            let steps = script["steps"].as_array().unwrap();
            for (index, (op, step)) in ops.iter().zip(steps).enumerate() {
                match op["op"].as_str().unwrap() {
                    "arrive" => {
                        let cap = op["cap"].as_str().unwrap().to_string();
                        let arriving = controller.clone();
                        let chain = chain_of(&cap);
                        waiting.push((cap, Some(tokio::spawn(async move { arriving.acquire(chain).await }))));
                    }
                    "release" => {
                        let cap = op["cap"].as_str().unwrap();
                        let at = holding
                            .iter()
                            .position(|(_, held, _)| held == cap)
                            .expect("the script releases only what is held");
                        drop(holding.remove(at));
                    }
                    "leave_oldest" => {
                        let (_, task) = waiting
                            .iter_mut()
                            .find(|(_, task)| task.is_some())
                            .expect("the script's oldest waiter is waiting here");
                        let task = task.take().unwrap();
                        task.abort();
                        let _ = task.await;
                    }
                    "capacity" => controller.configure_pools(
                        install.clone(),
                        &[(op["pool"].as_str().unwrap().to_string(), uint(&op["capacity"]) as usize)],
                    ),
                    other => panic!("unknown admission operation '{other}'"),
                }
                // Let everyone who was woken take their turn.
                for _ in 0..16 {
                    tokio::task::yield_now().await;
                }
                let mut went = Vec::new();
                for (ticket, (cap, task)) in waiting.iter_mut().enumerate() {
                    if task.as_ref().is_some_and(|task| task.is_finished()) {
                        let permit = task.take().unwrap().await.unwrap().expect("an admitted request");
                        went.push(ticket as u64);
                        holding.push((ticket as u64, cap.clone(), permit));
                    }
                }
                went_before.extend(went.iter().copied());
                let numbers = |field: &str| -> Vec<u64> {
                    step[field].as_array().unwrap().iter().map(uint).collect()
                };
                let mut expected_went = numbers("admitted");
                expected_went.sort_unstable();
                let active: Vec<u64> = {
                    let by_name: HashMap<String, u64> = controller.active(&install).into_iter().collect();
                    names.iter().map(|name| by_name[name]).collect()
                };
                let in_line: Vec<u64> = waiting
                    .iter()
                    .enumerate()
                    .filter(|(_, (_, task))| task.is_some())
                    .map(|(ticket, _)| ticket as u64)
                    .collect();
                // Who the test still waits for, and who the controller has in
                // line: a waiter that gave up must be gone from both.
                if went != expected_went
                    || active != numbers("active")
                    || in_line != numbers("waiting")
                    || controller.waiting(&install) != numbers("waiting")
                {
                    wrong.push(format!(
                        "step {index} of {script}: admitted {went:?}, active {active:?}, waiting {in_line:?}"
                    ));
                    break;
                }
            }
            for (_, task) in waiting {
                if let Some(task) = task {
                    task.abort();
                }
            }
        }
        conclude("admission", scripts.len(), wrong);
    }

    // TEST12388: a request that joins the line late into an outage is given
    // what is left of the outage's window, not a window of its own: the time is
    // the outage's.
    #[tokio::test(start_paused = true)]
    async fn test12388_a_late_arrival_gets_what_is_left_of_the_outage() {
        let controller = AdmissionController::default();
        controller.set_grace_for_test(std::time::Duration::from_millis(1000));
        let key = admission_key();
        controller.configure_pools(key.clone(), &[("all".to_string(), 1)]);
        controller.disable_master(key.master_idx);
        tokio::time::advance(std::time::Duration::from_millis(900)).await;

        let arrived = tokio::time::Instant::now();
        let error = controller
            .acquire(all_chain(&key))
            .await
            .expect_err("a target that never came back admits nobody");
        assert!(error.contains("unavailable for longer than"), "{error}");
        let waited = arrived.elapsed();
        assert!(
            waited >= std::time::Duration::from_millis(100) && waited < std::time::Duration::from_millis(200),
            "it waited {waited:?}: the 100ms left of the outage's window, not a second of its own"
        );
    }

    fn key(x: u64, r: u64) -> RequestKey {
        (MessageId::Uint(x), MessageId::Uint(r))
    }

    /// The ledger seed every test request negotiates — deliberately a small
    /// odd-sized window so seed arithmetic is visible in assertions.
    const TEST_INITIAL_CREDIT: u64 = 8;

    fn state(dest: usize, origin: Option<usize>, is_peer: bool) -> RequestState {
        RequestState::new(
            RoutingEntry {
                source_master_idx: origin,
                destination_master_idx: dest,
                destination_cartridge: test_cartridge("test"),
            },
            origin,
            None,
            is_peer,
            TEST_INITIAL_CREDIT,
        )
    }

    #[test]
    fn test7092_cap_urn_attribution_survives_lifecycle() {
        // TEST7092: A request registered with its originating REQ's cap URN
        // carries that identity through the ACTIVE snapshot and into the
        // terminated ring — observability surfaces can always NAME a request
        // (background chatter vs run traffic), never just show a bare rid.
        // A request registered without one (pre-attribution mirror, unknown
        // origin) snapshots with cap_urn null — absent, never invented.
        let mut table = RequestTable::new();
        let named = key(1, 9);
        table
            .register(
                named.clone(),
                state(0, Some(1), false).with_cap_urn(Some("cap:effect=none".to_string())),
            )
            .unwrap();
        let anonymous = key(2, 10);
        table
            .register(anonymous.clone(), state(0, Some(1), true))
            .unwrap();

        let snapshot = table.snapshot();
        let by_rid = |rid: &str| snapshot.active.iter().find(|r| r.rid == rid).unwrap();
        assert_eq!(
            by_rid("9").cap_urn.as_deref(),
            Some("cap:effect=none"),
            "active snapshot names the request's cap"
        );
        assert_eq!(by_rid("10").cap_urn, None, "unknown identity stays absent");

        table.terminate(&named, TerminalKind::End).unwrap();
        let snapshot = table.snapshot();
        assert_eq!(
            snapshot.recent_terminated[0].cap_urn.as_deref(),
            Some("cap:effect=none"),
            "the terminated ring keeps the cap identity"
        );
    }

    #[test]
    fn test7087_snapshot_field_names_are_stable() {
        let mut table = RequestTable::new();
        let k = key(1, 9);
        table.register(k.clone(), state(0, Some(1), true)).unwrap();
        let rid = MessageId::Uint(9);
        let ss = Frame::stream_start(
            rid,
            "s".to_string(),
            "media:enc=utf8".to_string(),
            Some(false),
        );
        table.record_frame(&k, FrameDirection::Inbound, &ss);

        let json = serde_json::to_value(table.snapshot()).unwrap();
        for field in [
            "active",
            "recent_terminated",
            "total_registered",
            "terminated_by_kind",
        ] {
            assert!(
                json.get(field).is_some(),
                "missing top-level field {}",
                field
            );
        }
        let req = &json["active"][0];
        for field in [
            "xid",
            "rid",
            "phase",
            "is_peer",
            "origin_master",
            "destination_master",
            "age_ms",
            "idle_ms",
            "children",
            "streams",
        ] {
            assert!(req.get(field).is_some(), "missing request field {}", field);
        }
        assert_eq!(req["phase"], "streaming", "phase serializes snake_case");
        let stream = &req["streams"][0];
        for field in [
            "stream_id",
            "frames_in",
            "frames_out",
            "bytes_in",
            "bytes_out",
            "chunks_in",
            "chunks_out",
            "credit_outstanding",
            "unbounded",
            "ended",
        ] {
            assert!(
                stream.get(field).is_some(),
                "missing stream field {}",
                field
            );
        }

        table.terminate(&k, TerminalKind::MasterDied).unwrap();
        let json = serde_json::to_value(table.snapshot()).unwrap();
        let summary = &json["recent_terminated"][0];
        for field in [
            "xid",
            "rid",
            "kind",
            "is_peer",
            "lifetime_ms",
            "frames_in",
            "frames_out",
            "bytes_in",
            "bytes_out",
        ] {
            assert!(
                summary.get(field).is_some(),
                "missing summary field {}",
                field
            );
        }
        assert_eq!(summary["kind"], "master_died", "kind serializes snake_case");
    }

    // TEST7088: last_activity is monotonic non-decreasing across a long-lived streaming request — idle time resets on every recorded frame and never runs backwards.
    #[test]
    fn test7088_last_activity_monotonic() {
        let mut table = RequestTable::new();
        let k = key(1, 5);
        table.register(k.clone(), state(0, None, false)).unwrap();
        let rid = MessageId::Uint(5);

        let mut last_activity_points = Vec::new();
        for i in 0..3u64 {
            std::thread::sleep(std::time::Duration::from_millis(15));
            let payload = vec![0u8; 4];
            let checksum = Frame::compute_checksum(&payload);
            let chunk = Frame::chunk(rid.clone(), "s".to_string(), i, payload, i, checksum);
            table.record_frame(&k, FrameDirection::Inbound, &chunk);
            let entry = table.get(&k).unwrap();
            assert!(
                entry.last_activity >= entry.created_at,
                "activity never precedes creation"
            );
            last_activity_points.push(entry.last_activity);
        }
        for pair in last_activity_points.windows(2) {
            assert!(
                pair[1] >= pair[0],
                "last_activity must be monotonic non-decreasing"
            );
        }
        // idle_ms in the snapshot reflects the LAST activity, not the first:
        // it must be (much) smaller than the request's age.
        std::thread::sleep(std::time::Duration::from_millis(15));
        let snap = table.snapshot();
        let req = &snap.active[0];
        assert!(
            req.idle_ms <= req.age_ms,
            "idle {}ms cannot exceed age {}ms",
            req.idle_ms,
            req.age_ms
        );
        assert!(
            req.age_ms >= 45,
            "age accumulates across the request lifetime"
        );
    }

    // TEST7030: A request registers exactly once and terminates exactly once — duplicate registration and double termination are rejected, and after terminate zero state remains for the key.
    #[test]
    fn test7030_register_once_terminate_once() {
        let mut table = RequestTable::new();
        let k = key(1, 100);

        table.register(k.clone(), state(0, None, false)).unwrap();
        assert!(table.contains(&k));
        assert_eq!(
            table.xid_for_rid(&MessageId::Uint(100)),
            Some(MessageId::Uint(1))
        );

        // Duplicate registration of a live key is a protocol violation.
        let err = table
            .register(k.clone(), state(0, None, false))
            .unwrap_err();
        assert!(err.contains("already registered"));

        // Same RID under a different XID is rejected while live.
        let err = table
            .register(key(2, 100), state(0, None, false))
            .unwrap_err();
        assert!(err.contains("already indexed"));

        let removed = table.terminate(&k, TerminalKind::End).expect("live entry");
        assert!(!removed.is_peer);
        assert!(!table.contains(&k), "no entry remains after terminate");
        assert_eq!(
            table.xid_for_rid(&MessageId::Uint(100)),
            None,
            "rid index removed with the entry (L7)"
        );
        assert!(
            table.terminate(&k, TerminalKind::End).is_none(),
            "termination happens exactly once"
        );
    }

    // TEST7031: The rid index and the entry table never disagree across register/terminate cycles, and a terminated rid is immediately reusable.
    #[test]
    fn test7031_rid_index_consistency() {
        let mut table = RequestTable::new();
        for round in 0..3u64 {
            for n in 0..10u64 {
                let k = key(round * 100 + n, n);
                table.register(k, state(0, None, false)).unwrap();
            }
            for n in 0..10u64 {
                let k = key(round * 100 + n, n);
                let xid = table.xid_for_rid(&MessageId::Uint(n)).expect("indexed");
                assert_eq!(xid, k.0, "index resolves to the live entry's xid");
                assert!(table.contains(&(xid, MessageId::Uint(n))));
                table.terminate(&k, TerminalKind::End).unwrap();
                assert_eq!(table.xid_for_rid(&MessageId::Uint(n)), None);
            }
        }
        assert!(table.is_empty());
        assert_eq!(table.snapshot().total_registered, 30);
    }

    // TEST7032: record_frame accumulates per-stream frame/byte/chunk counters by direction, flips phase Created→Streaming on the first flow frame, and tracks unbounded/ended/credit stream markers.
    #[test]
    fn test7032_record_frame_stats_and_phase() {
        let mut table = RequestTable::new();
        let k = key(1, 7);
        table.register(k.clone(), state(0, None, false)).unwrap();
        assert_eq!(table.get(&k).unwrap().phase, RequestPhase::Created);

        let rid = MessageId::Uint(7);
        let ss = Frame::stream_start_unbounded(
            rid.clone(),
            "s1".to_string(),
            "media:enc=utf8".to_string(),
            None,
        );
        table.record_frame(&k, FrameDirection::Inbound, &ss);
        assert_eq!(table.get(&k).unwrap().phase, RequestPhase::Streaming);

        let payload = vec![0u8; 100];
        let checksum = Frame::compute_checksum(&payload);
        let chunk = Frame::chunk(rid.clone(), "s1".to_string(), 0, payload, 0, checksum);
        table.record_frame(&k, FrameDirection::Inbound, &chunk);
        table.record_frame(&k, FrameDirection::Outbound, &chunk);

        let credit = Frame::credit(
            rid.clone(),
            Some("s1".to_string()),
            4,
            crate::bifaci::frame::CreditDirection::Response,
        );
        table.record_frame(&k, FrameDirection::Outbound, &credit);

        let se = Frame::stream_end_unbounded(rid, "s1".to_string());
        table.record_frame(&k, FrameDirection::Inbound, &se);

        let entry = table.get(&k).unwrap();
        let s1 = entry.streams.get(&Some("s1".to_string())).unwrap();
        assert_eq!(s1.frames_in, 3, "stream_start + chunk + stream_end");
        assert_eq!(s1.frames_out, 2, "chunk + credit");
        assert_eq!(s1.chunks_in, 1);
        assert_eq!(s1.chunks_out, 1);
        assert_eq!(s1.bytes_in, 100);
        assert_eq!(s1.bytes_out, 100);
        assert!(s1.unbounded);
        assert!(s1.ended);
        // The ledger is the REMAINING WINDOW: seeded with the negotiated
        // initial credit, +4 granted, -1 per chunk in EITHER direction (the
        // inbound chunk and the outbound chunk each consumed one).
        assert_eq!(
            s1.credit_outstanding,
            TEST_INITIAL_CREDIT as i64 + 4 - 2,
            "window = seed + grants - chunks"
        );
    }

    // TEST7033: Terminated requests leave a bounded ring of summaries carrying kind, lifetime, and flow totals, and the ring evicts oldest-first at capacity.
    #[test]
    fn test7033_terminated_summaries_ring() {
        let mut table = RequestTable::new();
        for n in 0..(RECENT_TERMINATED_CAP as u64 + 3) {
            let k = key(n, n);
            table.register(k.clone(), state(0, Some(2), true)).unwrap();
            let payload = vec![0u8; 10];
            let checksum = Frame::compute_checksum(&payload);
            let chunk = Frame::chunk(MessageId::Uint(n), "s".to_string(), 0, payload, 0, checksum);
            table.record_frame(&k, FrameDirection::Inbound, &chunk);
            table.terminate_cancelled(&k, &CancelReason::user(false)).unwrap();
        }
        let snap = table.snapshot();
        assert_eq!(snap.recent_terminated.len(), RECENT_TERMINATED_CAP);
        // Oldest evicted: first retained summary is rid "3"
        assert_eq!(
            snap.recent_terminated[0].rid,
            MessageId::Uint(3).to_string()
        );
        let last = snap.recent_terminated.last().unwrap();
        assert_eq!(last.kind, TerminalKind::Cancelled);
        assert_eq!(last.cancel_code.as_deref(), Some("CANCELLED"));
        assert_eq!(last.cancel_class, Some(crate::failure::AttributionClass::User));
        assert!(last.is_peer);
        assert_eq!(last.frames_in, 1);
        assert_eq!(last.bytes_in, 10);
        assert_eq!(
            snap.terminated_by_kind.get("cancelled"),
            Some(&(RECENT_TERMINATED_CAP as u64 + 3))
        );
    }

    // TEST8115: recently_terminated_rid discriminates the teardown race from
    // genuine routing loss: true for a rid whose request just terminated,
    // false for a rid the table never knew, false again once the summary is
    // evicted past the ring's horizon — a pathologically late frame ages back
    // into no_route, where something that stale belongs.
    #[test]
    fn test8115_recently_terminated_rid_discriminates_and_ages_out() {
        let mut table = RequestTable::new();

        let k = key(1, 500);
        table.register(k.clone(), state(0, None, false)).unwrap();
        assert!(
            !table.recently_terminated_rid(&MessageId::Uint(500)),
            "a LIVE request is not recently terminated"
        );
        table.terminate(&k, TerminalKind::End).unwrap();
        assert!(
            table.recently_terminated_rid(&MessageId::Uint(500)),
            "a just-terminated rid must be in the ring"
        );
        assert!(
            !table.recently_terminated_rid(&MessageId::Uint(9999)),
            "an unknown rid is a genuine routing anomaly, never a benign straggler"
        );

        // Push the ring past its horizon: rid 500's summary must age out.
        for n in 1000..(1000 + RECENT_TERMINATED_CAP as u64) {
            let k = key(n, n);
            table.register(k.clone(), state(0, None, false)).unwrap();
            table.terminate(&k, TerminalKind::End).unwrap();
        }
        assert!(
            !table.recently_terminated_rid(&MessageId::Uint(500)),
            "eviction past RECENT_TERMINATED_CAP ends benign-straggler classification"
        );
        assert!(
            table.recently_terminated_rid(&MessageId::Uint(1000 + RECENT_TERMINATED_CAP as u64 - 1)),
            "the newest termination is still in the ring"
        );
    }
}
