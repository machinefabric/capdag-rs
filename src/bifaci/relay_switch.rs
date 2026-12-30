//! RelaySwitch — Cap-aware routing multiplexer for multiple RelayMasters
//!
//! The RelaySwitch sits above multiple RelayMasters and provides deterministic
//! request routing based on cap URN matching. It plays the same role for RelayMasters
//! that CartridgeHost plays for cartridges.
//!
//! ## Architecture
//!
//! ```text
//! ┌─────────────────────────────┐
//! │   Test Engine / API Client  │
//! └──────────────┬──────────────┘
//!                │
//! ┌──────────────▼──────────────┐
//! │       RelaySwitch            │
//! │  • Aggregates capabilities   │
//! │  • Routes REQ by cap URN     │
//! │  • Routes frames by req_id   │
//! │  • Tracks peer requests      │
//! └─┬───┬───┬───┬───────────────┘
//!   │   │   │   │
//!   ▼   ▼   ▼   ▼
//!  RM  RM  RM  RM   (RelayMasters)
//!   │   │   │   │
//!   ▼   ▼   ▼   ▼
//!  RS  RS  RS  RS   (RelaySlaves)
//!   │   │   │   │
//!   ▼   ▼   ▼   ▼
//!  PH  PH  PH  PH   (CartridgeHosts)
//! ```
//!
//! ## Routing Rules
//!
//! **Engine → Cartridge**:
//! - REQ: route by cap URN using `is_dispatchable` + closest-specificity matching
//! - Continuation frames: route by req_id
//!
//! **Cartridge → Cartridge** (peer invocations):
//! - REQ from master: route to destination master (may be same or different)
//! - Mark is_peer on the unified request entry (special cleanup semantics)
//! - Response frames: route back to source master
//!
//! **Cleanup**:
//! - Engine-initiated: cartridge's END → cleanup immediately
//! - Peer-initiated: engine's response END → cleanup (wait for final response)
//!
//! ## Concurrency Model
//!
//! RelaySwitch uses interior mutability to allow concurrent DAG executions:
//! - All methods take `&self` (not `&mut self`)
//! - xid_counter: AtomicU64
//! - Routing maps: RwLock<HashMap<...>>
//! - Per-master socket writers: Mutex<FrameWriter<...>>
//! - Each run_step_chain spawns its own pump that cooperatively routes frames

use crate::bifaci::frame::{CancelReason, FlowKey, Frame, FrameType, Limits, MessageId, SeqAssigner};
use crate::bifaci::io::{identity_probe_frames, CborError, FrameReader, FrameWriter, IdentityEcho};
use crate::bifaci::local_socket::{OwnedReadHalf, OwnedWriteHalf, UnixStream};
use crate::bifaci::peer_hold::{
    Arrived, Holds, PeerHoldBound, PeerProvider, PeerRefusal, Released, Settlement,
};
use crate::bifaci::peer_watch::PeerWatcher;
use crate::cap::registry::FabricRegistry;
use crate::planner::live_cap_fab::{LiveCapFab, ReachableTargets, Strand};
use crate::planner::plan_space::PlanError;
use crate::urn::media_urn::MediaUrn;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;
use tokio::io::{BufReader, BufWriter};
use tokio::sync::{mpsc, Mutex, RwLock};
use tracing::{debug, error, info, warn};

// =============================================================================
// ERROR TYPES
// =============================================================================

/// Errors that can occur in the relay switch.
#[derive(Debug, Clone, thiserror::Error)]
pub enum RelaySwitchError {
    #[error("CBOR error: {0}")]
    Cbor(String),

    #[error("I/O error: {0}")]
    Io(String),

    #[error("No handler found for cap: {0}")]
    NoHandler(String),

    /// A request, or the cap it prefers, names no cap URN: the request is
    /// malformed, never one that nothing serves.
    #[error("{0}")]
    InvalidRequest(String),

    #[error("Unknown request ID: {0:?}")]
    UnknownRequest(MessageId),

    #[error("Protocol violation: {0}")]
    Protocol(String),

    #[error("All masters are unhealthy")]
    AllMastersUnhealthy,

    /// The cartridge that would serve this request is not available: it left
    /// its host's inventory and did not come back within the admission grace
    /// window. Distinct from `Protocol` because nothing violated the protocol —
    /// the deployment changed under a valid request, which is an `environment`
    /// failure, not an engine defect (docs/failure-taxonomy.md).
    #[error("Cartridge unavailable: {0}")]
    CartridgeUnavailable(String),
}

impl From<CborError> for RelaySwitchError {
    fn from(e: CborError) -> Self {
        RelaySwitchError::Cbor(e.to_string())
    }
}

impl From<std::io::Error> for RelaySwitchError {
    fn from(e: std::io::Error) -> Self {
        RelaySwitchError::Io(e.to_string())
    }
}

// =============================================================================
// DATA STRUCTURES
// =============================================================================

// RoutingEntry lives in `request_state` — the unified per-request state module
// shared by every routing runtime (L7).
use crate::bifaci::request_state::{
    AdmissionController, AdmissionKey, AdmissionPermit, FrameDirection, RequestState, RequestTable,
    RoutingEntry, TerminalKind, TerminatedSummary,
};
use crate::bifaci::stats::DropCounters;

/// Health status snapshot for a single master connection.
/// Returned by `RelaySwitch::get_master_health()` for monitoring.
#[derive(Debug, Clone)]
pub struct MasterHealthStatus {
    /// Master index (0-based)
    pub index: usize,
    /// Whether the master is currently healthy
    pub healthy: bool,
    /// Number of capabilities registered by this master
    pub cap_count: usize,
    /// Time when this master was connected (seconds since connection)
    pub connected_seconds: u64,
    /// Last error that caused unhealthy state (if any)
    pub last_error: Option<String>,
}

/// Kinds of attachment failure for a cartridge. Matches the
/// `CartridgeAttachmentErrorKind` enum defined in `cartridge.proto`; this enum
/// is the authoritative, language-neutral domain definition.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum CartridgeAttachmentErrorKind {
    /// Manifest parsed but violates the cartridge schema (missing required
    /// CAP_IDENTITY, min_app_version not met, old-format cap_groups, etc.).
    Incompatible,
    /// cartridge.json or HELLO manifest failed to parse as JSON, or lacked
    /// required top-level fields.
    ManifestInvalid,
    /// HELLO handshake did not complete (timeout, bad frame sequence, I/O).
    HandshakeFailed,
    /// CAP_IDENTITY echo protocol check failed.
    IdentityRejected,
    /// Entry point binary missing or not executable.
    EntryPointMissing,
    /// Cartridge repeatedly crashed the host during discovery; held in quarantine.
    Quarantined,
    /// On-disk install context disagrees with the cartridge.json the
    /// cartridge declares — the top-level folder holds no charter that
    /// verifies, or its charter's anchor is not the manifest's
    /// `registry_url`, the channel folder doesn't match the manifest's
    /// `channel`, or the name/version directory components don't match. The cartridge is structurally
    /// well-formed but cannot be trusted because its placement on
    /// disk does not match what it claims to be. Distinct from
    /// `Quarantined` (host decided after a crash) and from
    /// `ManifestInvalid` (cartridge.json is itself unreadable or
    /// schema-broken). Hosts grace-period the offending directory and
    /// then delete it; the record is surfaced so the operator sees
    /// what landed where before it disappears. Recovery is "reinstall".
    ///
    /// This was called `BadInstallation` and meant two unrelated things:
    /// this one, and "the registry does not list this version" — which is
    /// now [`NotListed`](Self::NotListed). One kind covering two situations
    /// with different remedies cannot state either of them.
    Misplaced,
    /// The cartridge's registry verified, and does not list this
    /// (channel, id, version). The registry acknowledges the cartridge's
    /// provenance claim by NOT acknowledging it: the artefact says it came
    /// from somewhere that has never heard of it. Distinct from
    /// [`RegistryUnverified`](Self::RegistryUnverified), where the registry's
    /// answer could not be obtained or could not be trusted — there we do not
    /// know, here we do. Recovery is "wait for the publish, or rebuild as a
    /// dev cartridge".
    NotListed,
    /// Operator explicitly disabled this cartridge through the host
    /// UI. The cartridge is on disk and would otherwise have attached
    /// cleanly; the host treats it as if the binary were yanked out
    /// of the system — its caps are not registered with the engine,
    /// and any in-flight request the cartridge process was handling
    /// fails hard. Re-enabling is a UI-driven operator action.
    /// Enforced at the host level (macfloom's XPC service); the
    /// engine doesn't act on it differently from any other failed
    /// attachment, but preserves the kind so consumers can render the
    /// right reason and offer the right recovery action.
    Disabled,
    /// The cartridge declares a non-null `registry_url` and that registry's
    /// verdict does not permit attaching
    /// ([`RegistryVerdictState::permits_attachment`](crate::RegistryVerdictState::permits_attachment)),
    /// so the cartridge's provenance claim is unconfirmed and it is held back.
    ///
    /// WHY it is unconfirmed belongs to the registry, not to the cartridge:
    /// a [`RegistryVerdict`](crate::RegistryVerdict) is one fact per registry
    /// URL, shared by every cartridge from it, and consumers join on
    /// `registry_url` to state it once. This kind deliberately carries no
    /// reason of its own — the previous kind did, called itself
    /// `RegistryUnreachable`, and so reported a signature this build could not
    /// read as a network outage with "check your connection" as the remedy.
    ///
    /// Network fetch is performed by the main app (which has outbound network
    /// entitlement) and pushed to the host as a verdict map; a sandboxed host
    /// cannot fetch registries directly.
    RegistryUnverified,
    /// The cartridge was built against a different fabric registry
    /// manifest version than this engine is pinned to. Both engine
    /// and cartridge bake their fabric manifest version at build
    /// time from `MFR_FABRIC_MANIFEST_VERSION` (sourced from
    /// `fabric/manifest-version.txt`); the engine refuses to load
    /// any cartridge whose baked version does not match its own.
    /// Recovery action is "rebuild the cartridge against the
    /// engine's fabric manifest version" — there is no in-engine
    /// fallback because URN resolution between mismatched versions
    /// is fundamentally unsafe (cap and media definitions may have
    /// changed shape across manifest versions).
    FabricManifestVersionMismatch,
    /// Another artifact of this cartridge's full identity (registry,
    /// channel, id, version and directory SHA-256) is on the same host.
    /// A call is addressed to a cartridge by its identity, so two of one
    /// identity cannot be addressed apart, and the host attaches neither:
    /// each carries this error, naming the identity and where both are.
    /// Recovery is "remove one of them".
    Duplicate,
}

/// In-progress lifecycle phases that run BEFORE a cartridge becomes
/// dispatchable. See `macfloom/docs/cartridge state machine.md` for
/// the canonical state diagram.
///
/// Mutually exclusive with `attachment_error` on
/// [`InstalledCartridgeRecord`]: when the cartridge has a failed
/// terminal classification, `attachment_error` is `Some` and
/// `lifecycle` is irrelevant (consumers must check the error first).
/// When `attachment_error` is `None`, the cartridge is in one of the
/// in-progress phases or has reached `Operational`; only
/// `Operational` cartridges are dispatchable.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum CartridgeLifecycle {
    /// Discovery scan has found the version directory and is about
    /// to inspect it. Transient — the host normally moves to
    /// `Inspecting` in the same scan tick. Surfaced as a distinct
    /// state so the UI has a first-render badge before hashing
    /// starts.
    Discovered,
    /// Reading `cartridge.json`, computing directory hash,
    /// validating on-disk install context (slug/channel/name/version
    /// folder components vs the manifest). Hashing can take seconds
    /// for large model cartridges; runs on a background queue so
    /// other cartridges' inspections proceed in parallel.
    Inspecting,
    /// Inspection succeeded. The host is awaiting a verdict from
    /// the registry verifier service for the cartridge's
    /// `(registry_url, channel, id, version)` 4-tuple. Skipped for
    /// dev cartridges (`registry_url == None`) and bundle
    /// cartridges (shipped with the .app, presence guaranteed by
    /// build) — those go straight to `Operational`.
    Verifying,
    /// Cleared every gate. Caps are registered with the engine and
    /// dispatch can route requests to this cartridge.
    Operational,
}

impl Default for CartridgeLifecycle {
    /// Default is `Discovered` so a freshly-constructed identity
    /// without an explicit lifecycle is treated as "scan saw it,
    /// nothing further yet" — never as `Operational` (which would
    /// silently expose an un-inspected cartridge for dispatch).
    fn default() -> Self {
        CartridgeLifecycle::Discovered
    }
}

/// Structured per-cartridge attachment failure.
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct CartridgeAttachmentError {
    pub kind: CartridgeAttachmentErrorKind,
    pub message: String,
    /// Unix timestamp seconds when the failure was first detected.
    pub detected_at_unix_seconds: i64,
}

/// Live runtime statistics for an attached cartridge.
///
/// All fields are gathered by the `CartridgeHostRuntime` that owns the
/// cartridge process — it is the only component with the authoritative
/// routing tables and process handles. Memory figures are self-reported
/// by the cartridge in its heartbeat reply (using `proc_pid_rusage` on
/// its own pid) so the host never needs to inspect another process's
/// state — this keeps the path sandbox-compatible.
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct CartridgeRuntimeStats {
    /// Process is currently running and serving requests.
    pub running: bool,
    /// The cartridge's full concurrency-pool state map (`bifaci::pools`):
    /// declared/configured/available/active/queued per pool — singleton
    /// pools keyed by cap URN, declared shared pools, and `all`. This IS
    /// the capacity surface; there is no scalar.
    pub pools: crate::bifaci::pools::PoolStates,
    /// OS pid of the cartridge process when running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// Number of incoming requests the host is currently routing to this
    /// cartridge (entries in `incoming_rxids` whose value is this
    /// cartridge index).
    pub active_request_count: u64,
    /// Number of outstanding peer invocations this cartridge has issued
    /// (entries in `outgoing_rids` whose value is this cartridge index).
    pub peer_request_count: u64,
    /// Physical memory footprint in MB, self-reported via heartbeat.
    pub memory_footprint_mb: u64,
    /// Resident set size in MB, self-reported via heartbeat.
    pub memory_rss_mb: u64,
    /// Unix timestamp seconds of the last heartbeat response received.
    /// `None` means no heartbeat has completed a round trip yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_heartbeat_unix_seconds: Option<i64>,
    /// Number of times this cartridge has been respawned after death.
    pub restart_count: u64,
    /// Total protocol-level frame drops inside the cartridge runtime
    /// (closed-channel sends, credit violations, …), self-reported as
    /// `drops_total` on every heartbeat response meta (L8: every drop is
    /// countable end-to-end). `None` until the first heartbeat round-trip
    /// delivers a reading. Drops mean something went wrong.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol_drops_total: Option<u64>,
    /// Total BENIGN post-terminal stragglers suppressed by the cartridge's
    /// writer gate (late keepalive/emitter frames that crossed their flow's
    /// terminal — the expected teardown race), self-reported as
    /// `stragglers_total` on every heartbeat response meta. Separate from
    /// drops: nothing went wrong. `None` until the first reading.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol_stragglers_total: Option<u64>,
    /// Total live-feed OVERRUNS at this cartridge's capture edges
    /// (12.5 §Overrun: real-time items discarded because the consumer
    /// lagged — inherent to live capture, its own category, never a
    /// drop), self-reported as `overruns_total` on heartbeat meta.
    /// `None` until the first reading.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol_overruns_total: Option<u64>,
}

impl CartridgeRuntimeStats {
    /// Snapshot of a registered but not-yet-running cartridge.
    pub fn not_running() -> Self {
        Self {
            running: false,
            pools: crate::bifaci::pools::PoolStates::new(),
            pid: None,
            active_request_count: 0,
            peer_request_count: 0,
            memory_footprint_mb: 0,
            memory_rss_mb: 0,
            last_heartbeat_unix_seconds: None,
            restart_count: 0,
            protocol_drops_total: None,
            protocol_stragglers_total: None,
            protocol_overruns_total: None,
        }
    }
}

/// Identity of an installed cartridge as known to the bifaci protocol.
///
/// `(registry_url, channel, id)` is the install's full identity. The
/// same id can independently be installed in multiple registries × both
/// channels with different versions and metadata; each combination is a
/// distinct install that lives in its own subtree on disk
/// (`{registry_slug}/{channel}/{id}/{version}/`).
///
/// `registry_url` is sourced from `cartridge.json:registry_url`
/// (written by the installer when the cartridge was placed on disk)
/// and round-trips out to every consumer that needs to render or act
/// on installed cartridges. `None` ⇔ dev install (the cartridge was
/// built and installed locally without `--registry`); the on-disk
/// folder is the literal `dev`.
///
/// The field is required-but-nullable on the wire — missing
/// `registry_url` is a parse error so a downstream reader can never
/// silently accept an old-schema payload.
/// Order-theoretic note: this struct derives only `PartialEq`/`Eq` —
/// not `PartialOrd`/`Ord` via `derive`. The relay sorts and dedups
/// these for inventory aggregation, and the natural sort key is the
/// install's **identity tuple** `(registry_url, channel, id,
/// version, sha256)` — five flat strings/enums that ARE totally
/// ordered. The `cap_groups` field, on the other hand, contains
/// `Cap` URNs whose semantic order is the triple partial order of
/// `(in, out, y)` with mixed variance (see `../docs/02-formal-foundations.md`).
/// Cap URNs intentionally do NOT implement `Ord`: a totally-ordered
/// `Ord::cmp` would either flatten the 3D mixed-variance domain (one
/// of capdag's documented failure modes — §18 of formal foundations)
/// or pick a meaningless lexicographic-of-canonical-form ordering.
///
/// We therefore implement `PartialOrd`/`Ord` *manually*, comparing
/// only the identity tuple and ignoring `cap_groups` for purposes of
/// sortability. Two installs of the same identity but different
/// manifests still compare equal under this ordering — which is the
/// correct semantic for an *inventory* sort: the inventory is keyed
/// by identity. Equality (`PartialEq`/`Eq`) still includes
/// `cap_groups` (manifest changes are real changes the watcher must
/// notice), but we drop `cap_groups` from `Hash` for the same reason
/// — actually we don't derive `Hash`, so this only matters for the
/// `Eq`-implies-`Hash`-consistency rule via the manual impls below.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct InstalledCartridgeRecord {
    /// Registry URL the cartridge was published from. `None` ⇔ dev
    /// install. Compared byte-wise; never normalized.
    pub registry_url: Option<String>,
    pub channel: crate::bifaci::cartridge_repo::CartridgeChannel,
    pub id: String,
    pub version: String,
    pub sha256: String,
    /// Cap groups exactly as the cartridge declared them in its
    /// manifest. Each group bundles a set of caps with the
    /// `adapter_urns` it volunteers to inspect. Empty when the
    /// cartridge failed attachment before its manifest could be parsed.
    /// This is the per-cartridge ground truth; the relay's flat cap
    /// snapshot is computed from these groups, not stored separately
    /// on the wire.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cap_groups: Vec<crate::bifaci::manifest::CapGroup>,
    /// Present when the cartridge failed attachment (manifest, handshake,
    /// identity, etc.). Absent when the cartridge is attached and healthy.
    /// Serialized field name is `attachment_error` so the Swift-side
    /// payload (snake_case JSON) and the engine agree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachment_error: Option<CartridgeAttachmentError>,
    /// Live runtime statistics from the owning host. `None` for cartridges
    /// on hosts that don't track process state (e.g. in-process
    /// cartridges handled directly by the engine).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_stats: Option<CartridgeRuntimeStats>,
    /// Positive lifecycle phase. Mutually exclusive with
    /// `attachment_error`: when the cartridge has a failed terminal
    /// classification, `attachment_error` is `Some` and `lifecycle`
    /// should be ignored. When `attachment_error` is `None`,
    /// `lifecycle` carries the in-progress phase
    /// (`Discovered` → `Inspecting` → `Verifying` → `Operational`)
    /// and the cartridge is dispatchable iff `lifecycle ==
    /// Operational`.
    ///
    /// Defaults to `Discovered` so a freshly-constructed identity
    /// without an explicit lifecycle never accidentally appears as
    /// `Operational` (the safe-default rule). Producers MUST set
    /// the field explicitly; relying on the default is a bug.
    #[serde(default)]
    pub lifecycle: CartridgeLifecycle,
}

/// How long a cartridge's answer to the identity probe is waited for once it
/// is running.
const IDENTITY_PROBE_ANSWER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// How long the identity probe of a master waits for its echo. The probe is
/// addressed to a cartridge, and a host starts a cartridge that is not running
/// to answer it, so the probe waits as long as the host gives a start
/// ([`CARTRIDGE_START_TIMEOUT`](crate::bifaci::host_runtime::CARTRIDGE_START_TIMEOUT))
/// and then for the answer. A start that fails is answered at once, with the
/// host's reason, well within it.
pub(crate) const IDENTITY_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(
    crate::bifaci::host_runtime::CARTRIDGE_START_TIMEOUT.as_secs() + IDENTITY_PROBE_ANSWER_TIMEOUT.as_secs(),
);

/// What a master's host has said of what it holds since its connection
/// attached: the RelayNotify the switch last read from it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum HostSaid {
    /// No RelayNotify yet: the switch knows only what the connection's
    /// opening said, which for a host that has just been given its
    /// cartridges is nothing yet.
    Nothing,
    /// A RelayNotify the switch applied.
    Holdings,
    /// A RelayNotify the switch refused, and why: the host is routed to no
    /// more until it says what it holds in a form the switch reads.
    Refused(String),
}

/// Why a wait for a cartridge, or for a cap, ended without it being ready to
/// take a request ([`RelaySwitch::wait_for_cartridge`],
/// [`RelaySwitch::wait_for_cap`]). Each is known as soon as it holds, except
/// [`StillStarting`](Self::StillStarting), which is what the wait's bound says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotReady {
    /// The cartridge could not be started or attached: the host's reason.
    CartridgeFailed { cartridge: String, reason: String },
    /// The host the cartridge is on failed its identity check, or its
    /// connection ended.
    HostFailed { host: String, reason: String },
    /// No cartridge on the switch provides it, and none is still starting.
    NotProvided,
    /// It was still starting when the wait's bound ran out.
    StillStarting { waited: std::time::Duration },
}

impl std::fmt::Display for NotReady {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NotReady::CartridgeFailed { cartridge, reason } => {
                write!(f, "the cartridge '{cartridge}' could not be started: {reason}")
            }
            NotReady::HostFailed { host, reason } => {
                write!(f, "the cartridge host '{host}' could not be used: {reason}")
            }
            NotReady::NotProvided => write!(f, "no cartridge provides it"),
            NotReady::StillStarting { waited } => {
                write!(f, "its cartridge was still starting after {} s", waited.as_secs())
            }
        }
    }
}

/// The REQ meta key the switch names the cartridge a call is addressed to
/// under ([`CartridgeAddress::to_meta`]). Only the switch writes it, and the
/// host that receives the REQ delivers it to that cartridge.
pub const TARGET_CARTRIDGE_META: &str = "target_cartridge";

/// The full identity a cartridge is addressed by: its registry (`None` for a
/// dev cartridge), channel, id, version and the SHA-256 of its directory. The
/// switch chooses a cartridge, not a host, and names it to the host by this
/// identity; an id alone can name several installs.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CartridgeAddress {
    pub registry_url: Option<String>,
    pub channel: crate::bifaci::cartridge_repo::CartridgeChannel,
    pub id: String,
    pub version: String,
    pub sha256: String,
}

impl CartridgeAddress {
    /// The identity of an installed cartridge's record.
    pub fn of(record: &InstalledCartridgeRecord) -> Self {
        Self {
            registry_url: record.registry_url.clone(),
            channel: record.channel,
            id: record.id.clone(),
            version: record.version.clone(),
            sha256: record.sha256.clone(),
        }
    }

    /// Whether `record` is the cartridge this identity names.
    pub fn names(&self, record: &InstalledCartridgeRecord) -> bool {
        self.registry_url == record.registry_url
            && self.channel == record.channel
            && self.id == record.id
            && self.version == record.version
            && self.sha256 == record.sha256
    }

    /// The identity as the REQ meta value under [`TARGET_CARTRIDGE_META`]: a
    /// map of its five fields, `registry_url` null for a dev cartridge.
    pub fn to_meta(&self) -> ciborium::Value {
        use ciborium::Value;
        Value::Map(vec![
            (
                Value::Text("registry_url".to_string()),
                match &self.registry_url {
                    Some(url) => Value::Text(url.clone()),
                    None => Value::Null,
                },
            ),
            (Value::Text("channel".to_string()), Value::Text(self.channel.as_str().to_string())),
            (Value::Text("id".to_string()), Value::Text(self.id.clone())),
            (Value::Text("version".to_string()), Value::Text(self.version.clone())),
            (Value::Text("sha256".to_string()), Value::Text(self.sha256.clone())),
        ])
    }

    /// Address `req` to this cartridge: its meta names it under
    /// [`TARGET_CARTRIDGE_META`].
    pub fn stamp(&self, req: &mut Frame) {
        req.meta
            .get_or_insert_with(Default::default)
            .insert(TARGET_CARTRIDGE_META.to_string(), self.to_meta());
    }

    /// The identity a REQ meta value under [`TARGET_CARTRIDGE_META`] names.
    /// Anything but a map of exactly the five fields, each of its type, is
    /// refused, naming what is wrong.
    pub fn from_meta(value: &ciborium::Value) -> Result<Self, String> {
        use ciborium::Value;
        let Value::Map(entries) = value else {
            return Err(format!("'{TARGET_CARTRIDGE_META}' is not a map: {value:?}"));
        };
        let mut registry_url: Option<Option<String>> = None;
        let mut channel: Option<crate::bifaci::cartridge_repo::CartridgeChannel> = None;
        let mut id: Option<String> = None;
        let mut version: Option<String> = None;
        let mut sha256: Option<String> = None;
        for (key, field) in entries {
            let Value::Text(key) = key else {
                return Err(format!("'{TARGET_CARTRIDGE_META}' has a key that is not text: {key:?}"));
            };
            let text = |field: &Value| match field {
                Value::Text(text) => Ok(text.clone()),
                other => Err(format!("'{TARGET_CARTRIDGE_META}.{key}' is not text: {other:?}")),
            };
            let seen = match key.as_str() {
                "registry_url" => registry_url
                    .replace(match field {
                        Value::Null => None,
                        other => Some(text(other)?),
                    })
                    .is_some(),
                "channel" => {
                    let name = text(field)?;
                    let parsed = crate::bifaci::cartridge_repo::CartridgeChannel::parse(&name)
                        .map_err(|e| format!("'{TARGET_CARTRIDGE_META}.channel': {e}"))?;
                    channel.replace(parsed).is_some()
                }
                "id" => id.replace(text(field)?).is_some(),
                "version" => version.replace(text(field)?).is_some(),
                "sha256" => sha256.replace(text(field)?).is_some(),
                other => return Err(format!("'{TARGET_CARTRIDGE_META}' has an unknown field '{other}'")),
            };
            if seen {
                return Err(format!("'{TARGET_CARTRIDGE_META}' names '{key}' twice"));
            }
        }
        let missing = |name: &str| format!("'{TARGET_CARTRIDGE_META}' has no '{name}'");
        Ok(Self {
            registry_url: registry_url.ok_or_else(|| missing("registry_url"))?,
            channel: channel.ok_or_else(|| missing("channel"))?,
            id: id.ok_or_else(|| missing("id"))?,
            version: version.ok_or_else(|| missing("version"))?,
            sha256: sha256.ok_or_else(|| missing("sha256"))?,
        })
    }
}

impl std::fmt::Display for CartridgeAddress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} {} ({}, {}, sha256 {})",
            self.id,
            self.version,
            self.channel.as_str(),
            self.registry_url.as_deref().unwrap_or("dev"),
            self.sha256
        )
    }
}

impl InstalledCartridgeRecord {
    /// Order key for inventory sort/dedup. Only the five fields that
    /// uniquely identify an install participate in the lexicographic
    /// comparison — `cap_groups` / `attachment_error` / `runtime_stats`
    /// carry content that has no natural total order (cap URNs are
    /// 3D mixed-variance partial orders; runtime stats are observation-
    /// time data), so they're excluded from the sort key.
    ///
    /// This is the same five-field tuple that `dedup_by` collapses
    /// after sorting, so identical identities become adjacent and
    /// dedup regardless of whether their manifests or runtime stats
    /// happened to differ at snapshot time.
    pub fn identity_cmp(&self, other: &Self) -> std::cmp::Ordering {
        (
            &self.registry_url,
            &self.channel,
            &self.id,
            &self.version,
            &self.sha256,
        )
            .cmp(&(
                &other.registry_url,
                &other.channel,
                &other.id,
                &other.version,
                &other.sha256,
            ))
    }
}

impl InstalledCartridgeRecord {
    /// Flat cap-URN view across this cartridge's groups, deduplicated
    /// while preserving the order in which urns first appear. Returned
    /// rather than stored on the wire — `cap_groups` is the canonical
    /// source.
    pub fn cap_urns(&self) -> Vec<String> {
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut out: Vec<String> = Vec::new();
        for group in &self.cap_groups {
            for cap in &group.caps {
                let urn = cap.urn.to_string();
                if seen.insert(urn.clone()) {
                    out.push(urn);
                }
            }
        }
        out
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct RelayNotifyCapabilitiesPayload {
    pub installed_cartridges: Vec<InstalledCartridgeRecord>,
    /// Host-level protocol observability (L8): drop counters, routing-table
    /// sizes, GC totals. Refreshed with each stats republish so the engine
    /// can surface the state of communications per host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_protocol_stats: Option<crate::bifaci::host_runtime::HostProtocolStats>,
}

impl RelayNotifyCapabilitiesPayload {
    /// Construct a payload from a list of installed-cartridge identities.
    pub fn new(installed_cartridges: Vec<InstalledCartridgeRecord>) -> Self {
        Self {
            installed_cartridges,
            host_protocol_stats: None,
        }
    }

    /// Attach the host's protocol stats snapshot.
    pub fn with_host_protocol_stats(
        mut self,
        stats: crate::bifaci::host_runtime::HostProtocolStats,
    ) -> Self {
        self.host_protocol_stats = Some(stats);
        self
    }

    /// Flat cap-URN union across every cartridge in the payload,
    /// deduplicated while preserving first-seen order. Computed view —
    /// not stored on the wire.
    pub fn cap_urns(&self) -> Vec<String> {
        cap_urns_of(&self.installed_cartridges)
    }
}

/// The caps of `cartridges`, each once, in first-seen order.
fn cap_urns_of(cartridges: &[InstalledCartridgeRecord]) -> Vec<String> {
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    cartridges.iter().flat_map(|cartridge| cartridge.cap_urns()).filter(|urn| seen.insert(urn.clone())).collect()
}

/// The caps each of `cartridges` declares, by its identity: those whose
/// records carry cap groups.
fn declared_caps(cartridges: &[InstalledCartridgeRecord]) -> HashMap<CartridgeAddress, Vec<crate::CapUrn>> {
    cartridges
        .iter()
        .filter(|record| !record.cap_groups.is_empty())
        .map(|record| {
            let caps = record.cap_groups.iter().flat_map(|group| group.caps.iter().map(|cap| cap.urn.clone())).collect();
            (CartridgeAddress::of(record), caps)
        })
        .collect()
}

/// What the identity check of one cartridge of a host came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Checked {
    /// It echoed the nonce.
    Passed,
    /// It, or its host for it, answered otherwise.
    Failed,
    /// Nothing answered within [`IDENTITY_PROBE_TIMEOUT`].
    Silent,
}

/// What a switch does next about whether a host is ready.
#[derive(Debug, Clone, PartialEq, Eq)]
enum HostReadiness {
    /// Check this cartridge.
    Check(CartridgeAddress),
    Ready,
    /// The host answered no check at all.
    Unanswered,
}

/// Whether a host is ready, from the cartridges it holds and what the checks
/// made of it so far came to.
///
/// One cartridge that echoes proves the host's whole path, so the host is
/// ready with the first that passes. A cartridge that does not pass is no
/// longer attached, and the next attached one is checked, in attach order. A
/// host with none left to check is ready with nothing attached, as a host that
/// never had one is: its cartridges are at fault, and each says why. Only a
/// host that answered none of its checks is not ready.
fn host_readiness(cartridges: &[InstalledCartridgeRecord], checked: &[Checked]) -> HostReadiness {
    if checked.contains(&Checked::Passed) {
        return HostReadiness::Ready;
    }
    if let Some(next) = cartridges.iter().find(|cartridge| cartridge.attachment_error.is_none()) {
        return HostReadiness::Check(CartridgeAddress::of(next));
    }
    if !checked.is_empty() && checked.iter().all(|check| *check == Checked::Silent) {
        return HostReadiness::Unanswered;
    }
    HostReadiness::Ready
}

/// Whether a host that says it holds `cartridges` has one to check.
fn has_attached(cartridges: &[InstalledCartridgeRecord]) -> bool {
    matches!(host_readiness(cartridges, &[]), HostReadiness::Check(_))
}

/// Why the identity check of a cartridge did not pass.
#[derive(Debug)]
enum CheckFailure {
    /// The cartridge's: the host goes on.
    Cartridge(Checked, String),
    /// The connection's, or what the host says on it: the host cannot go on.
    Host(String),
}

/// The cartridges of a master that did not pass the switch's identity check,
/// with why. Their host may go on listing one as attached — it can start a
/// cartridge that then answers no call — so each inventory the host sends is
/// read with these over it, for as long as it lists them.
#[derive(Debug, Default)]
struct FailedChecks(HashMap<CartridgeAddress, CartridgeAttachmentError>);

impl FailedChecks {
    fn add(&mut self, cartridge: CartridgeAddress, why: &str) {
        self.0.insert(
            cartridge,
            CartridgeAttachmentError {
                kind: CartridgeAttachmentErrorKind::IdentityRejected,
                message: why.to_string(),
                detected_at_unix_seconds: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0),
            },
        );
    }

    /// Mark in `cartridges` those that failed: not attached, with no caps to
    /// route to. The host's own reason for one stands. One the host no longer
    /// lists is forgotten.
    fn mark(&mut self, cartridges: &mut [InstalledCartridgeRecord]) {
        self.0.retain(|failed, _| cartridges.iter().any(|cartridge| failed.names(cartridge)));
        for cartridge in cartridges.iter_mut().filter(|cartridge| cartridge.attachment_error.is_none()) {
            if let Some(error) = self.0.get(&CartridgeAddress::of(cartridge)) {
                cartridge.attachment_error = Some(error.clone());
                cartridge.cap_groups = Vec::new();
            }
        }
    }
}

/// What a host has said of itself as its connection opens, and what the checks
/// made on that connection found.
struct Opening {
    manifest: Vec<u8>,
    payload: RelayNotifyCapabilitiesPayload,
    limits: Limits,
    declared: HashMap<CartridgeAddress, Vec<crate::CapUrn>>,
    failed: FailedChecks,
}

impl Opening {
    fn read(notify: &Frame) -> Result<Self, RelaySwitchError> {
        let manifest =
            notify.relay_notify_manifest().map_err(|e| RelaySwitchError::Protocol(e.to_string()))?.to_vec();
        let payload = parse_relay_notify_payload(&manifest)?;
        let limits = notify.relay_notify_limits().map_err(|e| RelaySwitchError::Protocol(e.to_string()))?;
        let declared = declared_caps(&payload.installed_cartridges);
        Ok(Self { manifest, payload, limits, declared, failed: FailedChecks::default() })
    }

    /// The host has said what it holds again.
    fn update(&mut self, notify: &Frame) -> Result<(), RelaySwitchError> {
        let Self { manifest, payload, limits, declared, .. } = Self::read(notify)?;
        (self.manifest, self.payload, self.limits) = (manifest, payload, limits);
        self.declared.extend(declared);
        self.failed.mark(&mut self.payload.installed_cartridges);
        Ok(())
    }

    /// Check the host's cartridges until it is known whether it is ready
    /// ([`host_readiness`]). An error says why it is not.
    async fn check_host(
        &mut self,
        reader: &mut FrameReader<BufReader<OwnedReadHalf>>,
        writer: &mut FrameWriter<BufWriter<OwnedWriteHalf>>,
        seq: &mut SeqAssigner,
        xids: &AtomicU64,
    ) -> Result<(), String> {
        let mut checked = Vec::new();
        let mut reasons = Vec::new();
        loop {
            let target = match host_readiness(&self.payload.installed_cartridges, &checked) {
                HostReadiness::Ready => return Ok(()),
                HostReadiness::Unanswered => return Err(reasons.join("; ")),
                HostReadiness::Check(target) => target,
            };
            let xid = MessageId::Uint(xids.fetch_add(1, Ordering::SeqCst) + 1);
            match self.check_cartridge(&target, reader, writer, seq, xid).await {
                Ok(()) => checked.push(Checked::Passed),
                Err(CheckFailure::Host(why)) => return Err(why),
                Err(CheckFailure::Cartridge(check, why)) => {
                    say_check_failed(&target, &why);
                    self.failed.add(target, &why);
                    self.failed.mark(&mut self.payload.installed_cartridges);
                    checked.push(check);
                    reasons.push(why);
                }
            }
        }
    }

    /// Check that `target` answers a call made of it over this connection.
    async fn check_cartridge(
        &mut self,
        target: &CartridgeAddress,
        reader: &mut FrameReader<BufReader<OwnedReadHalf>>,
        writer: &mut FrameWriter<BufWriter<OwnedWriteHalf>>,
        seq: &mut SeqAssigner,
        xid: MessageId,
    ) -> Result<(), CheckFailure> {
        let rid = MessageId::new_uuid();
        for mut frame in addressed_identity_probe_frames(&rid, &xid, target) {
            seq.assign(&mut frame);
            writer
                .write(&frame)
                .await
                .map_err(|e| CheckFailure::Host(format!("identity verification send failed: {e}")))?;
        }
        seq.remove(&FlowKey { rid: rid.clone(), xid: Some(xid) });

        let deadline = tokio::time::Instant::now() + IDENTITY_PROBE_TIMEOUT;
        let mut echo = IdentityEcho::default();
        loop {
            let frame = match tokio::time::timeout_at(deadline, reader.read()).await {
                Err(_) => {
                    return Err(CheckFailure::Cartridge(
                        Checked::Silent,
                        format!("identity verification timed out after {IDENTITY_PROBE_TIMEOUT:?}"),
                    ))
                }
                Ok(Err(e)) => return Err(CheckFailure::Host(format!("identity verification read failed: {e}"))),
                Ok(Ok(None)) => {
                    return Err(CheckFailure::Host("connection closed during identity verification".to_string()))
                }
                Ok(Ok(Some(frame))) => frame,
            };
            // The host says again what it holds when a start it made for the
            // check changed it, and says so before it answers the check.
            if frame.frame_type == FrameType::RelayNotify {
                self.update(&frame).map_err(|e| CheckFailure::Host(e.to_string()))?;
                continue;
            }
            // What answers an earlier check, too late, says nothing of this one.
            if frame.id != rid {
                continue;
            }
            match echo.accept(&frame) {
                Ok(Some(())) => return Ok(()),
                Ok(None) => {}
                Err(e) => {
                    return Err(CheckFailure::Cartridge(
                        Checked::Failed,
                        format!("identity verification failed: {e}"),
                    ))
                }
            }
        }
    }
}

/// A cartridge that did not pass its check, in the log; the inventory carries
/// the same reason to who looks at the cartridges.
fn say_check_failed(cartridge: &CartridgeAddress, why: &str) {
    tracing::error!(
        target: "relay_switch",
        cartridge = %cartridge.id,
        error = %why,
        "[RelaySwitch] a cartridge did not pass its identity check and is not attached; its host goes on without it"
    );
}

/// The identity probe's frames ([`identity_probe_frames`]), its REQ naming
/// the cartridge it is addressed to.
fn addressed_identity_probe_frames(
    rid: &MessageId,
    xid: &MessageId,
    target: &CartridgeAddress,
) -> Vec<Frame> {
    let mut frames = identity_probe_frames(rid, xid);
    target.stamp(&mut frames[0]);
    frames
}

/// One cap of one attached cartridge in the switch's cap table: the cap, the
/// master that reaches the cartridge, and the cartridge's identity.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RouteEntry {
    cap: crate::CapUrn,
    master_idx: usize,
    cartridge: CartridgeAddress,
}

/// Where a call goes: the cartridge chosen for it, the cap of that cartridge
/// that serves it, and the master that reaches the cartridge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    pub master_idx: usize,
    pub cap: String,
    pub cartridge: CartridgeAddress,
}

/// Connection to a single RelayMaster with its socket I/O.
/// Interior mutability: writer and seq_assigner are behind Mutex.
struct MasterConnection {
    /// Stable identity of this master across (re)connections.
    ///
    /// Each cardinality slot the engine wires up at startup gets a
    /// caller-chosen id (e.g. `"in-process"`, `"bundled-cartridges"`,
    /// `"xpc-service"`). When a master dies and the host
    /// reconnects, [`RelaySwitch::add_master`] reattaches the new
    /// socket to the existing slot whose id matches — the slot
    /// index never changes for the lifetime of the engine.
    /// Re-adding the same id while the slot is still healthy is a
    /// caller bug and is rejected.
    ///
    /// `id` itself never changes after the slot is created, so it
    /// is held as plain `String` (no interior lock needed).
    id: String,
    /// Writer for frames to slave (Mutex for concurrent access).
    /// Replaced wholesale on reattach.
    socket_writer: Mutex<FrameWriter<BufWriter<OwnedWriteHalf>>>,
    /// Seq assigner for frames written to this master.
    /// Reset on reattach (sequence numbering restarts per session).
    seq_assigner: Mutex<SeqAssigner>,
    /// Latest manifest from RelayNotify
    manifest: RwLock<Vec<u8>>,
    /// Latest limits from RelayNotify
    limits: RwLock<Limits>,
    /// Parsed capability URNs from manifest
    caps: RwLock<Vec<String>>,
    /// Installed cartridge identities reported by this master
    installed_cartridges: RwLock<Vec<InstalledCartridgeRecord>>,
    /// Latest per-host protocol stats (drops, routing-table sizes, GC
    /// totals) reported by this master's RelayNotify. `None` until the
    /// first advertisement that carries them. Previously this payload
    /// field was parsed and silently discarded — the L8 surface now
    /// retains it so `protocol_stats()` can name the host behind a drop.
    host_protocol_stats: RwLock<Option<crate::bifaci::host_runtime::HostProtocolStats>>,
    /// Connection health status
    healthy: AtomicBool,
    /// Whether the runtime identity probe of this master is queued or running:
    /// it is unhealthy because it has not been verified yet, not because it
    /// failed. Set with the probe's queueing and cleared once its outcome has
    /// been written to `healthy` and `last_error`, so a waiter that sees it
    /// clear sees that outcome.
    probe_pending: AtomicBool,
    /// What this connection's host has said of what it holds since it
    /// attached ([`HostSaid`]).
    host_said: std::sync::Mutex<HostSaid>,
    /// The caps each cartridge of this master has declared, by its identity,
    /// kept when a later RelayNotify reports it failed (a failed cartridge's
    /// record carries no cap groups): what lets a wait for a cap name the
    /// cartridge that would have served it.
    declared_caps: RwLock<HashMap<CartridgeAddress, Vec<crate::CapUrn>>>,
    /// The cartridges that did not pass this switch's identity check.
    failed_checks: Mutex<FailedChecks>,
    /// Reader task handle. `Mutex<Option<…>>` so reattach can swap
    /// it under a `read()` lock on the masters Vec — keeping the
    /// hot dispatch path unblocked during a registration. The
    /// previous handle is aborted defensively when replaced.
    reader_handle: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// Time when this master was connected. Reset on reattach.
    /// Held in a Mutex so reattach can update under a `read()`
    /// lock on the masters Vec. Uses `std::sync::Mutex` (not
    /// Tokio) because all touches are non-await: a brief lock to
    /// read or write an `Instant`.
    connected_at: std::sync::Mutex<Instant>,
    /// Last error message (if unhealthy)
    last_error: RwLock<Option<String>>,
    /// Whether the master's owner has retired this connection. Replaced
    /// on reattach: a new connection is not retired.
    retirement: std::sync::Mutex<MasterRetirement>,
}

/// The mark a master's owner sets before it ends a master's connection on
/// purpose ([`RelaySwitch::master_retirement`]). The switch then takes the
/// end of that connection as expected rather than as the master dying: it
/// still detaches the master and fails what was pending on it, and says so
/// at debug.
#[derive(Clone, Debug, Default)]
pub struct MasterRetirement(Arc<AtomicBool>);

impl MasterRetirement {
    /// Mark the connection as ended by its owner. Called before ending it.
    pub fn retire(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    /// Whether the owner has retired the connection: its end from here on
    /// is expected.
    pub fn is_retired(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// Spawn the task that reads a master's frames into the switch's inbound
/// channel until its connection ends. The end of a retired connection is
/// expected and said at debug; any other end is the master dying.
fn spawn_master_reader(
    master_idx: usize,
    mut reader: FrameReader<BufReader<OwnedReadHalf>>,
    tx: mpsc::UnboundedSender<Inbound>,
    retirement: MasterRetirement,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            match reader.read().await {
                Ok(Some(frame)) => {
                    if tx.send(Inbound::Frame(master_idx, Ok(frame))).is_err() {
                        warn!("[RelaySwitch] master {} reader: frame_tx closed", master_idx);
                        break;
                    }
                }
                Ok(None) => {
                    if retirement.is_retired() {
                        debug!("[RelaySwitch] master {} reader: socket closed (EOF) after retirement", master_idx);
                    } else {
                        warn!("[RelaySwitch] master {} reader: socket closed (EOF)", master_idx);
                    }
                    let _ = tx.send(Inbound::Frame(master_idx, Err(CborError::UnexpectedEof)));
                    break;
                }
                Err(e) => {
                    if retirement.is_retired() {
                        debug!("[RelaySwitch] master {} reader: socket error after retirement: {}", master_idx, e);
                    } else {
                        error!("[RelaySwitch] master {} reader: socket error: {}", master_idx, e);
                    }
                    let _ = tx.send(Inbound::Frame(master_idx, Err(e)));
                    break;
                }
            }
        }
    })
}

impl std::fmt::Debug for MasterConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MasterConnection")
            .field("healthy", &self.healthy.load(Ordering::SeqCst))
            .finish()
    }
}

/// The switch's LiveCapFab, and the rebuilds that keep it the graph of the
/// caps the switch advertises (its routable aggregate).
///
/// A rebuild reads every advertised cap's definition, the fabric's file types
/// and its live feeds from the registry, which may fetch what it does not
/// hold, so nothing a master or a dispatch waits on ever waits on one: asking
/// for a rebuild ([`request`](Self::request)) counts the request and starts a
/// task, and returns. The tasks take turns, and each builds from the caps
/// advertised when its turn comes, so the graph is that of the last caps
/// advertised, and the requests made while one was building are answered by
/// the next build. A search ([`graph`](Self::graph)) waits until the graph is
/// built from every request made before it, so it never reads a graph of caps
/// the switch no longer advertises, nor one that misses a cap it advertises.
struct LiveCapFabKeeper {
    /// The graph every search walks, replaced whole by each rebuild.
    graph: RwLock<LiveCapFab>,
    /// The switch's routable caps, a JSON array of cap URNs: what a rebuild
    /// builds from (the switch's `aggregate_capabilities`).
    advertised: Arc<RwLock<Vec<u8>>>,
    /// Where a rebuild reads the caps' definitions, the fabric's file types,
    /// the bookends of the graph and the live feeds' content from. They are
    /// kept inside the LiveCapFab, and no traversal reads the registry.
    registry: Arc<FabricRegistry>,
    /// Held by the task whose turn it is to rebuild.
    turn: Mutex<()>,
    /// How many rebuilds have been asked for.
    requested: AtomicU64,
    /// The request the graph is built from, and why the last rebuild left no
    /// graph, when it did.
    built: tokio::sync::watch::Sender<LiveCapFabBuilt>,
}

/// What the last rebuild of a [`LiveCapFabKeeper`]'s graph came to.
#[derive(Debug, Clone)]
struct LiveCapFabBuilt {
    /// The number of the last request the rebuild answered: the graph is
    /// built from the caps advertised when that request was made, or later.
    request: u64,
    /// Why the rebuild ended without a graph, when it did: the graph in place
    /// is not that of the caps advertised.
    failure: Option<String>,
}

impl LiveCapFabKeeper {
    fn new(advertised: Arc<RwLock<Vec<u8>>>, registry: Arc<FabricRegistry>) -> Self {
        let (built, _) = tokio::sync::watch::channel(LiveCapFabBuilt { request: 0, failure: None });
        Self {
            graph: RwLock::new(LiveCapFab::new()),
            advertised,
            registry,
            turn: Mutex::new(()),
            requested: AtomicU64::new(0),
            built,
        }
    }

    /// Ask for the graph to be rebuilt from the caps advertised now, for
    /// `reason`. Returns at once: the rebuild runs in a task of its own.
    fn request(self: &Arc<Self>, reason: &'static str) {
        self.requested.fetch_add(1, Ordering::SeqCst);
        let keeper = Arc::clone(self);
        tokio::spawn(async move { keeper.rebuild(reason).await });
    }

    /// One rebuild's turn: when no rebuild since answered the requests made
    /// so far, build the graph from the caps advertised now and put it in
    /// place. The graph is built in a task of its own, so a build that
    /// panics leaves its account here for every search that waits on it,
    /// and the next request builds again.
    async fn rebuild(self: Arc<Self>, reason: &'static str) {
        let _turn = self.turn.lock().await;
        let request = self.requested.load(Ordering::SeqCst);
        if self.built.borrow().request >= request {
            return;
        }
        let keeper = Arc::clone(&self);
        let outcome = tokio::spawn(async move { keeper.build(reason).await }).await;
        self.settle(request, reason, outcome).await;
    }

    /// Put what the build for `request` came to in place: its graph, or the
    /// account of a build that ended without one, for every search waiting on
    /// it. A build that was cancelled is neither: nothing cancels one but the
    /// runtime's shutdown, which ends every search waiting on the graph and
    /// the switch with them, so it answers no request and records no failure.
    async fn settle(
        &self,
        request: u64,
        reason: &'static str,
        outcome: Result<LiveCapFab, tokio::task::JoinError>,
    ) {
        match outcome {
            Ok(fresh) => {
                *self.graph.write().await = fresh;
                self.built.send_replace(LiveCapFabBuilt { request, failure: None });
            }
            Err(ended) if ended.is_cancelled() => {
                tracing::debug!(
                    target: "relay_switch",
                    reason = reason,
                    "[RelaySwitch] the cap graph's rebuild was cancelled: the runtime is shutting down"
                );
            }
            Err(ended) => {
                let failure = format!(
                    "the cap graph could not be rebuilt from the advertised caps ({reason}): \
                     its rebuild ended without one: {ended}"
                );
                tracing::error!(target: "relay_switch", reason = reason, "[RelaySwitch] {failure}");
                self.built.send_replace(LiveCapFabBuilt { request, failure: Some(failure) });
            }
        }
    }

    /// The graph of the caps advertised now, built apart. Its caps and
    /// bookends are read from the registry, which may fetch definitions the
    /// cache does not hold (a file type no cap has named yet, the live media
    /// definitions, which no cap names). A registry that cannot give the file
    /// types or the live feeds is kept as such in the graph, and a plan is
    /// refused with its account, never from a graph taken to know no file
    /// type or no feed.
    async fn build(&self, reason: &'static str) -> LiveCapFab {
        let all_caps: Vec<String> = {
            let advertised = self.advertised.read().await;
            serde_json::from_slice(&advertised)
                .expect("aggregate_capabilities must be a JSON array of cap URNs")
        };
        let mut fresh = LiveCapFab::new();
        let outcome = fresh.sync_from_cap_urns(&all_caps, &self.registry).await;
        if let Some(error) = &outcome.file_types_unavailable {
            tracing::error!(
                target: "relay_switch",
                reason = reason,
                error = %error,
                "[RelaySwitch] the fabric's file types could not be read; every plan is refused until they can"
            );
        }
        match LiveCapFab::live_contents_of(&self.registry).await {
            Ok(contents) => fresh.set_live_contents(&contents),
            Err(error) => {
                tracing::error!(
                    target: "relay_switch",
                    reason = reason,
                    error = %error,
                    "[RelaySwitch] the fabric's live feeds could not be read; a plan from content is refused until they can"
                );
                fresh.set_live_contents_unavailable(error.to_string());
            }
        }
        match LiveCapFab::live_outputs_of(&self.registry).await {
            Ok(outputs) => fresh.set_live_outputs(&outputs),
            Err(error) => {
                tracing::error!(
                    target: "relay_switch",
                    reason = reason,
                    error = %error,
                    "[RelaySwitch] the fabric's live outputs could not be read; no route ends on one until they can"
                );
            }
        }
        // Said at info, with what it kept: the graph every path search walks
        // is replaced with it, and a rebuild that kept less than the one
        // before it is the difference between a wizard offering thirty paths
        // and one.
        tracing::info!(
            target: "relay_switch",
            reason = reason,
            advertised = outcome.advertised,
            in_the_graph = outcome.in_the_graph,
            identity = outcome.identity,
            dropped = outcome.dropped,
            "[RelaySwitch] LiveCapFab rebuilt from current capabilities"
        );
        fresh
    }

    /// The graph, once it is built from every rebuild asked for before this
    /// call. When the rebuild that answers them ended without a graph, its
    /// account.
    async fn graph(&self) -> Result<tokio::sync::RwLockReadGuard<'_, LiveCapFab>, String> {
        let request = self.requested.load(Ordering::SeqCst);
        let mut built = self.built.subscribe();
        let answered = built
            .wait_for(|built| built.request >= request)
            .await
            .expect("the keeper holds the sender of its own rebuilds")
            .clone();
        if let Some(failure) = answered.failure {
            return Err(failure);
        }
        Ok(self.graph.read().await)
    }
}

/// RelaySwitch — Cap-aware routing multiplexer for multiple RelayMasters.
///
/// Aggregates capabilities from multiple RelayMasters and routes requests
/// based on cap URN matching. Handles both engine→cartridge and cartridge→cartridge
/// (peer) invocations with correct routing semantics.
///
/// Uses interior mutability for concurrent DAG execution support.
/// All public methods take `&self`, not `&mut self`.
pub struct RelaySwitch {
    /// Managed relay master connections
    masters: RwLock<Vec<MasterConnection>>,
    /// Routing: every cap of every attached cartridge of every healthy
    /// master, in attach order ([`RouteEntry`]).
    cap_table: RwLock<Vec<RouteEntry>>,
    /// Unified per-request state (L7): routing, origin, peer markers,
    /// cancel-cascade children, external response channel, per-stream flow
    /// stats, and the rid→xid index — one entry, one registration, one
    /// termination. Replaces the six parallel routing maps.
    requests: RwLock<RequestTable>,
    /// FIFO capacity gate keyed by exact relay-master + cartridge identity.
    admission: AdmissionController,
    /// Dropped-frame accounting (L8): frames lost to something going WRONG
    /// (no routing state, dead channels, credit violations) — counted per
    /// reason × frame type, never silent losses and never protocol errors.
    drops: Arc<DropCounters>,
    /// Benign post-terminal stragglers: flow frames that crossed their
    /// request's terminal in flight — the ordinary, protocol-legal teardown
    /// race (a callee ENDing before draining input, a final credit grant
    /// racing END). Counted per frame type and indicated as benign in every
    /// stats surface — NOT drops, nothing went wrong.
    stragglers: Arc<crate::bifaci::stats::StragglerCounters>,
    /// Aggregate capabilities (union of all masters), which the LiveCapFab is
    /// rebuilt from.
    aggregate_capabilities: Arc<RwLock<Vec<u8>>>,
    /// Aggregate installed cartridge identities (union of all healthy masters).
    /// Includes both attached-successfully and attachment-failed cartridges;
    /// failed ones carry `attachment_error`.
    aggregate_installed_cartridges: RwLock<Vec<InstalledCartridgeRecord>>,
    /// Watch channel broadcasting the latest `aggregate_installed_cartridges`.
    /// Subscribers (e.g. the Mac gRPC bridge) receive the current value on
    /// subscribe and a fresh value every time `rebuild_capabilities` produces
    /// a different snapshot.
    aggregate_installed_cartridges_tx: tokio::sync::watch::Sender<Vec<InstalledCartridgeRecord>>,
    /// Watch channel broadcasting the latest `aggregate_capabilities` bytes
    /// (the JSON array of *routable* cap URNs — union of healthy masters
    /// only). Subscribers receive the current value on subscribe and a fresh
    /// value every time `rebuild_capabilities` changes the routable set. This
    /// is the signal an engine-facing relay (e.g. the interop router) uses to
    /// re-advertise routability: a cap only appears here once its master is
    /// healthy (identity-verified), so it is the correct readiness signal —
    /// unlike `aggregate_installed_cartridges`, which is the inventory view
    /// and is deliberately NOT health-filtered.
    aggregate_capabilities_tx: tokio::sync::watch::Sender<Vec<u8>>,
    /// Negotiated limits (minimum across all masters)
    negotiated_limits: RwLock<Limits>,
    /// Channel receiver for frames from master reader tasks, and for the
    /// end of bringing a held peer request's provider (Mutex for exclusive
    /// receive): one stream, handled in order, so a held request's replay is
    /// ordered with every frame its caller sends after.
    frame_rx: Mutex<mpsc::UnboundedReceiver<Inbound>>,
    /// Channel sender for spawning new reader tasks (stored for add_master)
    frame_tx: mpsc::UnboundedSender<Inbound>,
    /// XID counter for assigning unique routing IDs (RelaySwitch assigns on first arrival)
    xid_counter: AtomicU64,
    /// Precomputed capability graph for path finding and reachability
    /// queries, rebuilt apart from everything a master or a dispatch waits on
    /// ([`LiveCapFabKeeper`]).
    live_cap_fab: Arc<LiveCapFabKeeper>,
    /// Unified registry, which the LiveCapFab is rebuilt from.
    fabric_registry: Arc<FabricRegistry>,
    /// Stop flag for the persistent background drain pump and the
    /// runtime identity-probe driver. Set by `Drop` so both tasks
    /// exit on their next iteration.
    background_pump_stop: Arc<AtomicBool>,
    /// Handles for the persistent background tasks (frame pump +
    /// identity-probe driver), stored so `Drop` can abort them when
    /// the switch goes away. Empty until `start_background_pump` is
    /// called exactly once after the switch is Arc-wrapped.
    background_pump_handle: std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>,
    /// Queue of master indexes that went from no attached cartridge to
    /// one since the last identity probe. The
    /// background pump drains this queue and runs end-to-end identity
    /// probes against each named master, gating cap-table publication
    /// on probe success — the runtime counterpart to the synchronous
    /// `add_master` probe that fires at handshake. We push from
    /// `handle_master_frame`'s RelayNotify-update branch and consume
    /// from a dedicated task in `start_background_pump`.
    pending_identity_probes_tx: mpsc::UnboundedSender<usize>,
    /// Receive end of the probe queue, owned by the relay so we can
    /// hand it to the background pump's verification task at startup.
    /// `Mutex<Option<…>>` so the pump can `take` it exactly once;
    /// re-call attempts are caller-error.
    pending_identity_probes_rx: std::sync::Mutex<Option<mpsc::UnboundedReceiver<usize>>>,
    /// Serialises [`RelaySwitch::add_master`] so concurrent
    /// registrations (in particular the steady-state Mac-app
    /// reconnect path racing engine startup) cannot pick the same
    /// `master_idx` for two different slots, and so the
    /// "find existing slot by id" lookup observes a stable
    /// `masters` Vec across the registration's network I/O.
    /// Tokio Mutex because the held region awaits on socket I/O.
    add_master_lock: tokio::sync::Mutex<()>,
    /// What the engine allows the cartridges behind this switch to do (12.2
    /// §Policy). Given at construction, so no master is ever connected
    /// without one; sent to each master before anything else, and to every
    /// master on each change ([`RelaySwitch::set_policy`]).
    policy: std::sync::Mutex<crate::bifaci::policy::HostPolicy>,
    /// What brings a provider for a peer request no master serves, and the
    /// requests held while it does ([`RelaySwitch::set_peer_provider`]).
    /// Unset: such a request is refused with NO_HANDLER.
    peer_providing: std::sync::OnceLock<PeerProviding>,
    /// What sees the peer calls it routes ([`RelaySwitch::set_peer_watcher`]).
    peer_watcher: std::sync::OnceLock<Arc<dyn PeerWatcher>>,
}

/// One item of the switch's inbound stream.
enum Inbound {
    /// A frame from a master, or the end of its connection.
    Frame(usize, Result<Frame, CborError>),
    /// Bringing the provider of held peer request `rid` ended.
    Settled(MessageId, Settlement),
}

/// A switch's [`PeerProvider`] and the requests held while it brings one.
struct PeerProviding {
    provider: Arc<dyn PeerProvider>,
    switch: std::sync::Weak<RelaySwitch>,
    holds: std::sync::Mutex<Holds>,
}

impl std::fmt::Debug for RelaySwitch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RelaySwitch")
            .field("xid_counter", &self.xid_counter.load(Ordering::SeqCst))
            .finish()
    }
}

/// The switch's protocol observability snapshot (L8): live request state,
/// recent terminations, and per-reason drop counters. Serializable; field
/// names are the mirror contract.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct RelaySwitchProtocolStats {
    pub requests: crate::bifaci::request_state::RequestTableSnapshot,
    pub drops: crate::bifaci::stats::DropSnapshot,
    /// Benign post-terminal stragglers — the expected teardown crossing,
    /// counted per frame type. Indicated separately from `drops` because
    /// nothing went wrong.
    #[serde(default)]
    pub stragglers: crate::bifaci::stats::StragglerSnapshot,
    /// Per-master host protocol stats, keyed by master id, as reported in
    /// each host's latest RelayNotify. A master that has not yet advertised
    /// host stats is absent (never a zeroed placeholder).
    #[serde(default)]
    pub hosts: std::collections::BTreeMap<String, crate::bifaci::host_runtime::HostProtocolStats>,
}

// =============================================================================
// IMPLEMENTATION
// =============================================================================

impl RelaySwitch {
    /// Create a new RelaySwitch with the given socket streams and unified registry.
    ///
    /// Each UnixStream is split into read/write halves internally.
    /// Performs handshake with all masters and builds initial capability table.
    ///
    /// The fabric registry is used to look up Cap definitions for building
    /// the LiveCapFab and to read its bookends, the media definitions that
    /// list file extensions.
    /// Construct a RelaySwitch from a list of `(id, socket)` pairs,
    /// one per cardinality slot the engine wires up at startup.
    ///
    /// Each id is the stable identity of its slot — used by
    /// [`add_master`] on subsequent reconnects to find the slot
    /// to reattach to. Ids must be unique within the list; a
    /// duplicate is a wiring bug and surfaces as a hard error
    /// rather than letting the second slot silently shadow the
    /// first in routing.
    pub async fn new(
        sockets: Vec<(String, UnixStream)>,
        fabric_registry: Arc<FabricRegistry>,
        policy: crate::bifaci::policy::HostPolicy,
    ) -> Result<Self, RelaySwitchError> {
        // Reject duplicate ids up front. Without this, two slots
        // would be created with the same id; the first reconnect
        // would reattach to whichever slot is found first by the
        // linear scan in `add_master`, leaving the other slot
        // stuck unhealthy forever — the exact bug class we are
        // closing.
        {
            let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
            for (id, _) in &sockets {
                if !seen.insert(id.as_str()) {
                    return Err(RelaySwitchError::Protocol(format!(
                        "RelaySwitch::new: duplicate master id '{}' in cardinality list — \
                         each slot must have a unique stable id",
                        id
                    )));
                }
            }
        }

        let mut masters = Vec::new();
        let (frame_tx, frame_rx) = mpsc::unbounded_channel();
        let xid_counter = AtomicU64::new(0);

        // Phase 1: For each master, read RelayNotify and verify identity.
        // Reader tasks are spawned only after verification succeeds.
        let mut pending_readers: Vec<(usize, FrameReader<BufReader<OwnedReadHalf>>)> = Vec::new();
        // Carry ids alongside the index so we can stamp each slot
        // when we push it.
        let mut slot_ids: Vec<String> = Vec::with_capacity(sockets.len());

        for (master_idx, (id, socket)) in sockets.into_iter().enumerate() {
            slot_ids.push(id);
            let (read_half, write_half) = socket.into_split();
            let mut socket_reader = FrameReader::new(BufReader::new(read_half));
            let mut socket_writer = FrameWriter::new(BufWriter::new(write_half));

            // Read RelayNotify (first frame from each master)
            let notify_frame = socket_reader
                .read()
                .await
                .map_err(|e| RelaySwitchError::Cbor(format!("master {}: {}", master_idx, e)))?
                .ok_or_else(|| {
                    RelaySwitchError::Protocol(format!(
                        "master {}: connection closed before RelayNotify",
                        master_idx
                    ))
                })?;

            if notify_frame.frame_type != FrameType::RelayNotify {
                return Err(RelaySwitchError::Protocol(format!(
                    "master {}: expected RelayNotify, got {:?}",
                    master_idx, notify_frame.frame_type
                )));
            }

            let mut opening =
                Opening::read(&notify_frame).map_err(|e| notify_refused(&format!("master {master_idx}"), e))?;

            // The policy goes first, before the identity probe or anything
            // routed: the host gives it to each cartridge it connects.
            socket_writer.write(&Frame::policy(&policy)).await.map_err(|e| {
                RelaySwitchError::Protocol(format!("master {}: sending the policy failed: {}", master_idx, e))
            })?;

            let mut seq_assigner = SeqAssigner::new();

            // End-to-end identity verification: a cartridge of the host answers
            // a call. A host with none attached has nothing to check; it joins
            // so its `installed_cartridges` attachment errors reach the engine.
            opening
                .check_host(&mut socket_reader, &mut socket_writer, &mut seq_assigner, &xid_counter)
                .await
                .map_err(|why| RelaySwitchError::Protocol(format!("master {master_idx}: {why}")))?;

            // Stash reader for spawning after all masters are verified
            pending_readers.push((master_idx, socket_reader));

            masters.push(MasterConnection {
                id: slot_ids[master_idx].clone(),
                socket_writer: Mutex::new(socket_writer),
                seq_assigner: Mutex::new(seq_assigner),
                manifest: RwLock::new(opening.manifest),
                limits: RwLock::new(opening.limits),
                caps: RwLock::new(opening.payload.cap_urns()),
                declared_caps: RwLock::new(opening.declared),
                failed_checks: Mutex::new(opening.failed),
                installed_cartridges: RwLock::new(opening.payload.installed_cartridges),
                host_protocol_stats: RwLock::new(opening.payload.host_protocol_stats),
                healthy: AtomicBool::new(true),
                probe_pending: AtomicBool::new(false),
                host_said: std::sync::Mutex::new(HostSaid::Nothing),
                reader_handle: Mutex::new(None), // Spawned in phase 2
                connected_at: std::sync::Mutex::new(Instant::now()),
                last_error: RwLock::new(None),
                retirement: std::sync::Mutex::new(MasterRetirement::default()),
            });
        }

        // Phase 2: All masters verified — spawn reader tasks
        for (master_idx, socket_reader) in pending_readers {
            let retirement = masters[master_idx]
                .retirement
                .lock()
                .expect("retirement mutex poisoned")
                .clone();
            let reader_handle =
                spawn_master_reader(master_idx, socket_reader, frame_tx.clone(), retirement);
            // `reader_handle` is `Mutex<Option<…>>`; lock briefly
            // to install the freshly-spawned task. No `await` is
            // crossed while the inner Mutex is held.
            *masters[master_idx].reader_handle.lock().await = Some(reader_handle);
        }

        let (aggregate_installed_cartridges_tx, _) = tokio::sync::watch::channel(Vec::new());
        let (aggregate_capabilities_tx, _) = tokio::sync::watch::channel(
            serde_json::to_vec(&Vec::<String>::new())
                .expect("empty capability snapshot must serialize"),
        );
        let (probes_tx, probes_rx) = mpsc::unbounded_channel::<usize>();
        let aggregate_capabilities = Arc::new(RwLock::new(
            serde_json::to_vec(&Vec::<String>::new()).expect("empty capability snapshot must serialize"),
        ));
        let live_cap_fab = Arc::new(LiveCapFabKeeper::new(
            Arc::clone(&aggregate_capabilities),
            Arc::clone(&fabric_registry),
        ));
        let switch = Self {
            masters: RwLock::new(masters),
            cap_table: RwLock::new(Vec::new()),
            requests: RwLock::new(RequestTable::new()),
            admission: AdmissionController::default(),
            drops: Arc::new(DropCounters::new()),
            stragglers: Arc::new(crate::bifaci::stats::StragglerCounters::new()),
            aggregate_capabilities,
            aggregate_installed_cartridges: RwLock::new(Vec::new()),
            aggregate_installed_cartridges_tx,
            aggregate_capabilities_tx,
            negotiated_limits: RwLock::new(Limits::default()),
            frame_rx: Mutex::new(frame_rx),
            frame_tx,
            xid_counter,
            live_cap_fab,
            fabric_registry,
            background_pump_stop: Arc::new(AtomicBool::new(false)),
            background_pump_handle: std::sync::Mutex::new(Vec::new()),
            pending_identity_probes_tx: probes_tx,
            pending_identity_probes_rx: std::sync::Mutex::new(Some(probes_rx)),
            add_master_lock: tokio::sync::Mutex::new(()),
            policy: std::sync::Mutex::new(policy),
            peer_providing: std::sync::OnceLock::new(),
            peer_watcher: std::sync::OnceLock::new(),
        };

        let initial_inventories = {
            let masters = switch.masters.read().await;
            let mut inventories = Vec::with_capacity(masters.len());
            for master in masters.iter() {
                inventories.push(master.installed_cartridges.read().await.clone());
            }
            inventories
        };
        for (master_idx, cartridges) in initial_inventories.iter().enumerate() {
            switch.configure_master_admission(master_idx, cartridges)?;
        }

        // Build routing tables from already-populated caps
        switch.rebuild_cap_table().await;
        switch.rebuild_capabilities().await;
        switch.rebuild_limits().await;

        // The first graph. The file types and live feeds a plan begins on are
        // the fabric's, whatever is advertised, and with no cartridge up and
        // the fabric's definitions cached nothing else asks for a build: every
        // file was then refused as no file type.
        switch.live_cap_fab.request("switch_made");

        Ok(switch)
    }

    /// Get the aggregate capabilities of all healthy masters.
    pub async fn capabilities(&self) -> Vec<u8> {
        self.aggregate_capabilities.read().await.clone()
    }

    /// Get the aggregate installed cartridges of all healthy masters.
    pub async fn installed_cartridges(&self) -> Vec<InstalledCartridgeRecord> {
        self.aggregate_installed_cartridges.read().await.clone()
    }

    /// Subscribe to per-cartridge attachment-state changes. The returned
    /// receiver yields the current snapshot immediately and a fresh snapshot
    /// every time the aggregate changes.
    pub fn subscribe_installed_cartridges(
        &self,
    ) -> tokio::sync::watch::Receiver<Vec<InstalledCartridgeRecord>> {
        self.aggregate_installed_cartridges_tx.subscribe()
    }

    /// Subscribe to changes in the *routable* capability set. The returned
    /// receiver yields the current `aggregate_capabilities` bytes (a JSON
    /// array of cap URNs) immediately and a fresh snapshot every time the
    /// routable set changes — including when a deferred identity probe
    /// completes and a previously-unhealthy master's caps become routable.
    /// An engine-facing relay uses this to advertise readiness that is tied
    /// to master health, not to mere inventory presence.
    pub fn subscribe_capabilities(&self) -> tokio::sync::watch::Receiver<Vec<u8>> {
        self.aggregate_capabilities_tx.subscribe()
    }

    /// Spawn the persistent background drain pump.
    ///
    /// `frame_rx` accumulates inbound frames from every connected master
    /// (RelayNotify capability updates, peer invocations, responses to
    /// `execute_cap`). Without a running drain the channel fills up and
    /// control frames queue until the next per-execution pump runs —
    /// which means capability updates (e.g. a newly installed cartridge)
    /// are invisible to the engine until the next cap execution happens.
    ///
    /// This pump runs for the switch's lifetime and consumes frames
    /// through `handle_master_frame` — the same dispatch path the
    /// per-execution pumps use. Frames destined for response channels
    /// are routed there; pass-through frames returned by
    /// `handle_master_frame` are discarded because no single consumer
    /// owns them (the lock serializes so there is no data loss).
    ///
    /// Idempotent — a second call is a no-op. Must be called with the
    /// switch already wrapped in `Arc` so the task can outlive the
    /// caller.
    pub fn start_background_pump(self: &Arc<Self>) {
        let mut guard = self
            .background_pump_handle
            .lock()
            .expect("background_pump_handle mutex poisoned");
        if !guard.is_empty() {
            return;
        }

        let weak = Arc::downgrade(self);
        let stop = self.background_pump_stop.clone();
        let handle = tokio::spawn(async move {
            loop {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let Some(switch) = weak.upgrade() else {
                    break;
                };
                match switch
                    .read_from_masters_timeout(std::time::Duration::from_millis(200))
                    .await
                {
                    Ok(Some(_frame)) => {
                        // Dispatched internally by handle_master_frame via
                        // the unified request table / peer routing. The
                        // returned pass-through frame has no owner in the
                        // background path — drop it.
                    }
                    Ok(None) => {
                        // Timeout or all-masters-closed; loop to re-check
                        // the stop flag before blocking again.
                    }
                    Err(e) => {
                        tracing::warn!(
                            "[RelaySwitch] background pump: relay error (continuing): {}",
                            e
                        );
                    }
                }
            }
        });
        guard.push(handle);

        // Spawn the runtime identity-probe driver (see
        // `spawn_identity_probe_driver`). Separated so a host that drives
        // master reads with its own loop — and therefore must NOT start
        // the background frame pump above — can still service runtime
        // capability transitions by calling that method directly.
        if let Some(probe_handle) = self.spawn_identity_probe_driver() {
            guard.push(probe_handle);
        }

        // Registry definitions can arrive after a RelayNotify advertised
        // their URNs. LiveCapFab intentionally drops caps whose canonical
        // definitions are not yet cached; this listener retries the current
        // aggregate cap set whenever the registry cache warms, without
        // requiring a cartridge reconnect or capability-set change.
        let mut cache_revisions = self.fabric_registry.subscribe_cache_revisions();
        let weak_registry = Arc::downgrade(self);
        let stop_registry = self.background_pump_stop.clone();
        let registry_handle = tokio::spawn(async move {
            loop {
                if stop_registry.load(Ordering::Relaxed) {
                    break;
                }
                if cache_revisions.changed().await.is_err() {
                    break;
                }
                let Some(switch) = weak_registry.upgrade() else {
                    break;
                };
                switch.live_cap_fab.request("registry_cache_revision");
            }
        });
        guard.push(registry_handle);
    }

    /// Spawn the runtime identity-probe driver. It owns the
    /// `pending_identity_probes_rx` receiver (taken once) and serially
    /// probes each master that went from no attached cartridge to one
    /// in the last RelayNotify update; on success it flips the master
    /// healthy and rebuilds the cap table so its caps become routable, on
    /// failure it keeps the master unhealthy and stamps `last_error`.
    ///
    /// Probes run in their own task so they never block the caller's frame
    /// loop — the probe writes via `write_to_master_idx`, the caller's
    /// master-read loop (the background pump, or a host process's own
    /// multiplexer) still drives master reads, and the response routes back
    /// through the request entry's external response channel that
    /// `run_identity_probe_via_relay` registers.
    ///
    /// `start_background_pump` calls this. A host that runs its OWN
    /// master-read loop (e.g. the interop router process, which forwards
    /// master frames to stdout and so must not start the background pump)
    /// calls this directly, so dynamic capability transitions advertised
    /// via a later RelayNotify still get probed and become routable.
    /// Returns the task handle, or `None` if the receiver was already
    /// taken — idempotent, a second call is a no-op.
    pub fn spawn_identity_probe_driver(self: &Arc<Self>) -> Option<tokio::task::JoinHandle<()>> {
        let probes_rx = self
            .pending_identity_probes_rx
            .lock()
            .expect("pending_identity_probes_rx mutex poisoned")
            .take()?;
        let weak_probe = Arc::downgrade(self);
        let stop_probe = self.background_pump_stop.clone();
        Some(tokio::spawn(async move {
            let mut rx = probes_rx;
            loop {
                if stop_probe.load(Ordering::Relaxed) {
                    break;
                }
                let master_idx = match rx.recv().await {
                    Some(idx) => idx,
                    None => break, // sender dropped — relay torn down
                };
                let Some(switch) = weak_probe.upgrade() else {
                    break;
                };
                match switch.run_identity_probe_via_relay(master_idx).await {
                    Ok(()) => {
                        // Probe passed — flip the master back to healthy and
                        // rebuild the cap table so its caps become routable.
                        // We held the master unhealthy from the moment it
                        // attached a cartridge until verification completed; this
                        // is the natural reverse.
                        let masters = switch.masters.read().await;
                        if let Some(master) = masters.get(master_idx) {
                            master.healthy.store(true, Ordering::SeqCst);
                            master.last_error.write().await.take();
                        }
                        drop(masters);
                        switch.rebuild_cap_table().await;
                        switch.rebuild_capabilities().await;
                        switch.settle_probe(master_idx).await;
                        info!(
                            target: "relay_switch",
                            master_idx = master_idx,
                            "[RelaySwitch] runtime identity probe passed — master is now healthy"
                        );
                    }
                    Err(detail) => {
                        // Probe failed — keep the master unhealthy and stamp
                        // `last_error` so the inventory surface shows the
                        // reason. The master's caps stay published as-is
                        // (they came from the host's RelayNotify), but
                        // `cap_table` skips unhealthy masters during dispatch
                        // so engine REQs won't route here.
                        tracing::error!(
                            target: "relay_switch",
                            master_idx = master_idx,
                            error = %detail,
                            "[RelaySwitch] runtime identity probe FAILED — master remains unhealthy"
                        );
                        let masters = switch.masters.read().await;
                        if let Some(master) = masters.get(master_idx) {
                            master.healthy.store(false, Ordering::SeqCst);
                            *master.last_error.write().await = Some(detail);
                        }
                        drop(masters);
                        switch.rebuild_cap_table().await;
                        switch.rebuild_capabilities().await;
                        switch.settle_probe(master_idx).await;
                    }
                }
            }
        }))
    }

    /// Get the negotiated limits (minimum across all masters).
    pub async fn limits(&self) -> Limits {
        self.negotiated_limits.read().await.clone()
    }

    /// Get all reachable targets from a source media URN.
    ///
    /// Uses the prebuilt LiveCapFab for efficient BFS traversal.
    /// Results are sorted by (min_path_length, display_name). A source that
    /// is no file type is refused (`LiveCapFab::admits_source`). The graph
    /// takes no step to a type the fabric publishes no definition for, and
    /// says which targets that left out (`ReachableTargets::excluded`).
    pub async fn get_reachable_targets(
        &self,
        source: &MediaUrn,
        is_sequence: bool,
        max_depth: usize,
    ) -> Result<ReachableTargets, PlanError> {
        let graph = self.live_cap_fab.graph().await.map_err(PlanError::Internal)?;
        graph.get_reachable_targets(source, is_sequence, max_depth)
    }

    /// The bookends of the prebuilt LiveCapFab: the file types a plan may
    /// begin on and end on (`LiveCapFab::bookends`), in structural order. The
    /// registry's account of why they could not be had, when they could not.
    pub async fn bookends(&self) -> Result<Vec<MediaUrn>, String> {
        let graph = self.live_cap_fab.graph().await?;
        graph.bookends().map(<[MediaUrn]>::to_vec).map_err(str::to_string)
    }

    /// Find all paths from source to an exact target media URN.
    ///
    /// `is_sequence` is the initial cardinality state from context.
    /// Results are sorted by (total_steps, specificity desc, cap_urns).
    pub async fn find_paths_to_exact_target(
        &self,
        source: &MediaUrn,
        target: &MediaUrn,
        is_sequence: bool,
        max_depth: usize,
        max_paths: usize,
    ) -> Result<Vec<Strand>, PlanError> {
        self.find_paths_to_exact_target_with_step_title_query(
            source,
            target,
            is_sequence,
            max_depth,
            max_paths,
            None,
        )
        .await
    }

    pub async fn find_paths_to_exact_target_with_step_title_query(
        &self,
        source: &MediaUrn,
        target: &MediaUrn,
        is_sequence: bool,
        max_depth: usize,
        max_paths: usize,
        step_title_query: Option<&str>,
    ) -> Result<Vec<Strand>, PlanError> {
        let graph = self.live_cap_fab.graph().await.map_err(PlanError::Internal)?;
        graph.find_paths_to_exact_target_with_step_title_query(
            source,
            target,
            is_sequence,
            max_depth,
            max_paths,
            step_title_query,
        )
    }

    /// Plan candidate machines through the unified configurable planner —
    /// THE general entry (multi-source convergence, multi-target divergence,
    /// every knob of `PlanRequest`). The historical calls above are presets
    /// over the same graph: `|sources| == 1` with default policies reproduces
    /// `find_paths_to_exact_target`'s strands exactly.
    pub async fn plan(
        &self,
        request: &crate::planner::PlanRequest,
    ) -> Result<crate::planner::PlanOutcome, crate::planner::PlanError> {
        let graph = self.live_cap_fab.graph().await.map_err(PlanError::Internal)?;
        graph.plan(request, &self.fabric_registry)
    }

    /// `plan` with a streaming observer: `on_candidate` fires per NEW
    /// (deduplicated) candidate as it is assembled — the transport behind the
    /// PlanMachinesStream RPC. The returned outcome carries the final ranked
    /// list plus any dead-end sources.
    pub async fn plan_with_observer<F>(
        &self,
        request: &crate::planner::PlanRequest,
        on_candidate: F,
    ) -> Result<crate::planner::PlanOutcome, crate::planner::PlanError>
    where
        F: FnMut(&crate::planner::PlanCandidate),
    {
        let graph = self.live_cap_fab.graph().await.map_err(PlanError::Internal)?;
        graph.plan_with_observer(request, &self.fabric_registry, on_candidate)
    }

    /// Discover the reachable targets for a (possibly heterogeneous) source
    /// set: convergent targets tagged with their apex, plus independent (map)
    /// targets, plus any DEAD-END sources (no reachable target at all). The
    /// multi-source generalization of `get_reachable_targets`.
    pub async fn discover_convergent_targets(
        &self,
        sources: &[crate::planner::SourceSpec],
        max_depth: usize,
    ) -> Result<crate::planner::ConvergentTargets, crate::planner::PlanError> {
        let graph = self.live_cap_fab.graph().await.map_err(PlanError::Internal)?;
        graph.discover_convergent_targets(sources, max_depth)
    }

    /// Find paths with streaming progress callback. A source that is no file
    /// type is refused (`LiveCapFab::admits_source`) before any event.
    pub async fn find_paths_streaming<F>(
        &self,
        source: &MediaUrn,
        target: &MediaUrn,
        is_sequence: bool,
        max_depth: usize,
        max_paths: usize,
        cancelled: &std::sync::atomic::AtomicBool,
        on_event: F,
    ) -> Result<Vec<Strand>, PlanError>
    where
        F: FnMut(crate::planner::PathFindingEvent),
    {
        self.find_paths_streaming_with_step_title_query(
            source,
            target,
            is_sequence,
            max_depth,
            max_paths,
            None,
            cancelled,
            on_event,
        )
        .await
    }

    pub async fn find_paths_streaming_with_step_title_query<F>(
        &self,
        source: &MediaUrn,
        target: &MediaUrn,
        is_sequence: bool,
        max_depth: usize,
        max_paths: usize,
        step_title_query: Option<&str>,
        cancelled: &std::sync::atomic::AtomicBool,
        on_event: F,
    ) -> Result<Vec<Strand>, PlanError>
    where
        F: FnMut(crate::planner::PathFindingEvent),
    {
        let graph = self.live_cap_fab.graph().await.map_err(PlanError::Internal)?;
        graph.find_paths_streaming_with_step_title_query(
            source,
            target,
            is_sequence,
            max_depth,
            max_paths,
            step_title_query,
            cancelled,
            on_event,
        )
    }

    /// Get the unified fabric registry used by this switch.
    pub fn fabric_registry(&self) -> &Arc<FabricRegistry> {
        &self.fabric_registry
    }

    /// Get health status of all masters.
    ///
    /// Returns a snapshot of each master's health status including:
    /// - Whether the master is healthy
    /// - Number of capabilities it provides
    /// - How long it has been connected
    /// - Last error message if unhealthy
    pub async fn get_master_health(&self) -> Vec<MasterHealthStatus> {
        let masters = self.masters.read().await;
        let mut result = Vec::with_capacity(masters.len());
        for (idx, master) in masters.iter().enumerate() {
            let healthy = master.healthy.load(Ordering::SeqCst);
            let cap_count = master.caps.read().await.len();
            let connected_seconds = master
                .connected_at
                .lock()
                .expect("connected_at mutex poisoned")
                .elapsed()
                .as_secs();
            let last_error = master.last_error.read().await.clone();
            result.push(MasterHealthStatus {
                index: idx,
                healthy,
                cap_count,
                connected_seconds,
                last_error,
            });
        }
        result
    }

    /// Get the total count of masters (healthy and unhealthy).
    pub async fn master_count(&self) -> usize {
        self.masters.read().await.len()
    }

    /// The retirement mark of master `master_idx`'s current connection: its
    /// owner retires it before ending the connection on purpose, so the
    /// switch takes that end as expected rather than as the master dying.
    pub async fn master_retirement(&self, master_idx: usize) -> Result<MasterRetirement, RelaySwitchError> {
        let masters = self.masters.read().await;
        let master = masters.get(master_idx).ok_or_else(|| {
            RelaySwitchError::Protocol(format!(
                "master_retirement: no master {} (the switch has {})",
                master_idx,
                masters.len()
            ))
        })?;
        let retirement = master.retirement.lock().expect("retirement mutex poisoned").clone();
        Ok(retirement)
    }

    /// Whether `add_master(id, …)` is legitimate RIGHT NOW: no slot
    /// carries this id, or the slot's socket reader has exited (the
    /// previous connection is gone and the slot awaits reattachment).
    ///
    /// A host that reconnects on every control-plane event must ask
    /// this BEFORE dialling: `add_master` can only learn the answer
    /// after consuming a fresh socket, and a socket dialled into a slot
    /// that is still attached is a duplicate connection the host side
    /// has to refuse. A slot that is merely UNHEALTHY (identity probe
    /// pending or failed) with a live reader is still attached: its
    /// socket is open and will deliver EOF when the host really goes.
    pub async fn slot_accepts_attach(&self, id: &str) -> bool {
        let masters = self.masters.read().await;
        let Some(slot) = masters.iter().find(|m| m.id == id) else {
            return true;
        };
        let reader = slot.reader_handle.lock().await;
        match reader.as_ref() {
            None => true,
            Some(handle) => handle.is_finished(),
        }
    }

    /// Get the count of healthy masters.
    pub async fn healthy_master_count(&self) -> usize {
        let masters = self.masters.read().await;
        masters
            .iter()
            .filter(|m| m.healthy.load(Ordering::SeqCst))
            .count()
    }

    /// Mark a master's runtime identity probe done: its outcome is already in
    /// `healthy` and `last_error`.
    async fn settle_probe(&self, master_idx: usize) {
        if let Some(master) = self.masters.read().await.get(master_idx) {
            master.probe_pending.store(false, Ordering::SeqCst);
        }
    }

    /// Wait until the host behind master `master_idx` has said what it holds:
    /// a RelayNotify of its own has been applied, or refused, or its
    /// connection has ended. A host given its cartridges as it is attached
    /// says so in its first RelayNotify, which comes after the connection's
    /// opening; until it has, no question about its cartridges or caps has an
    /// answer. One of these is certain to come — the host sends its
    /// RelayNotify as it starts, the switch applies or refuses each it reads,
    /// and a host that ends closes its connection — so this has no clock. A
    /// refused RelayNotify ends the wait with
    /// [`HostFailed`](NotReady::HostFailed) and the switch's reason.
    pub async fn wait_for_host(&self, master_idx: usize) -> Result<(), NotReady> {
        loop {
            {
                let masters = self.masters.read().await;
                let master = masters.get(master_idx).ok_or_else(|| NotReady::HostFailed {
                    host: format!("#{master_idx}"),
                    reason: format!("the switch has no master {master_idx}"),
                })?;
                let said = master.host_said.lock().expect("host_said is never poisoned").clone();
                match said {
                    HostSaid::Nothing => {}
                    HostSaid::Holdings => return Ok(()),
                    HostSaid::Refused(reason) => {
                        return Err(NotReady::HostFailed { host: master.id.clone(), reason });
                    }
                }
                let ended = master.reader_handle.lock().await.as_ref().is_none_or(|h| h.is_finished());
                if ended {
                    let reason = master.last_error.read().await.clone();
                    return Err(NotReady::HostFailed {
                        host: master.id.clone(),
                        reason: reason.unwrap_or_else(|| "its connection ended before it said what it holds".to_string()),
                    });
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    /// Wait until a master advertises a cap that is dispatchable for the given
    /// request URN, and return that master's index.
    ///
    /// This is the synchronization point between async master setup (where a
    /// RelayNotify with real caps lands some time after the master is added,
    /// and the master's identity probe starts a cartridge) and a caller that
    /// wants to invoke `execute_cap` and have it route to the right master.
    ///
    /// The wait goes on only while some master's identity probe is pending —
    /// a cartridge is being started and checked. Once none is, the answer is
    /// known at once: the cap is served, or [`NotReady`] says why not — the
    /// cartridge that would provide it could not be started, its host failed,
    /// or nothing provides it. `timeout` bounds the wait on a start, and is at
    /// least [`IDENTITY_PROBE_TIMEOUT`] for the probe's verdict to come first.
    pub async fn wait_for_cap(
        &self,
        request: &crate::CapUrn,
        timeout: std::time::Duration,
    ) -> Result<usize, NotReady> {
        let started = std::time::Instant::now();
        loop {
            // Whether a probe is pending is read before the cap table: a probe
            // is settled only after its outcome is in the table, so a table
            // read after seeing none pending holds every outcome.
            let probing = {
                let masters = self.masters.read().await;
                masters.iter().any(|m| m.probe_pending.load(Ordering::SeqCst))
            };
            if let Some(idx) = self.find_master_for_cap(request, None).await {
                return Ok(idx);
            }
            if !probing {
                return Err(self.why_no_provider(request).await);
            }
            if started.elapsed() >= timeout {
                return Err(NotReady::StillStarting { waited: timeout });
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    /// Why no healthy master serves `request`, once no probe is pending: a
    /// cartridge declaring a cap that serves it could not be started, or the
    /// host holding it failed; otherwise nothing provides it.
    async fn why_no_provider(&self, request: &crate::CapUrn) -> NotReady {
        let masters = self.masters.read().await;
        for master in masters.iter() {
            let declared = master.declared_caps.read().await;
            for cartridge in master.installed_cartridges.read().await.iter() {
                let Some(caps) = declared.get(&CartridgeAddress::of(cartridge)) else {
                    continue;
                };
                if crate::CapUrn::select_route(caps, request, None).is_none() {
                    continue;
                }
                if let Some(error) = &cartridge.attachment_error {
                    return NotReady::CartridgeFailed {
                        cartridge: cartridge.id.clone(),
                        reason: error.message.clone(),
                    };
                }
                if !master.healthy.load(Ordering::SeqCst) {
                    return NotReady::HostFailed {
                        host: master.id.clone(),
                        reason: master
                            .last_error
                            .read()
                            .await
                            .clone()
                            .unwrap_or_else(|| "it is not healthy".to_string()),
                    };
                }
            }
        }
        NotReady::NotProvided
    }

    /// Wait until a healthy master reports the cartridge `cartridge_id`, so a
    /// request can be addressed to it
    /// ([`register_external_request_for_cartridge`](Self::register_external_request_for_cartridge)),
    /// and return that master's index.
    ///
    /// A cartridge appears in its master's inventory when the master
    /// advertises it, which can be before the master passes its identity
    /// probe; until it does, a request addressed to the cartridge is refused
    /// as going to an unhealthy master. This waits for both, and only while
    /// a master listing the cartridge has its probe pending: a cartridge the
    /// host could not start, a master whose probe failed, and a cartridge no
    /// master lists end the wait at once with what [`NotReady`] says.
    /// `timeout` bounds the wait on a start, as in [`wait_for_cap`](Self::wait_for_cap).
    pub async fn wait_for_cartridge(
        &self,
        cartridge_id: &str,
        timeout: std::time::Duration,
    ) -> Result<usize, NotReady> {
        let started = std::time::Instant::now();
        loop {
            {
                let masters = self.masters.read().await;
                let mut starting = false;
                let mut failure: Option<NotReady> = None;
                for (idx, master) in masters.iter().enumerate() {
                    let cartridges = master.installed_cartridges.read().await;
                    let listed: Vec<&InstalledCartridgeRecord> =
                        cartridges.iter().filter(|c| c.id == cartridge_id).collect();
                    if listed.is_empty() {
                        continue;
                    }
                    if listed.iter().any(|c| c.attachment_error.is_none()) {
                        // Pending is read before health: a probe is settled
                        // only after its outcome is in `healthy`.
                        let pending = master.probe_pending.load(Ordering::SeqCst);
                        if master.healthy.load(Ordering::SeqCst) {
                            return Ok(idx);
                        }
                        if pending {
                            starting = true;
                        } else if failure.is_none() {
                            failure = Some(NotReady::HostFailed {
                                host: master.id.clone(),
                                reason: master
                                    .last_error
                                    .read()
                                    .await
                                    .clone()
                                    .unwrap_or_else(|| "it is not healthy".to_string()),
                            });
                        }
                    } else if failure.is_none() {
                        let reason = listed
                            .iter()
                            .find_map(|c| c.attachment_error.as_ref())
                            .map(|error| error.message.clone())
                            .expect("a listed cartridge with no attachable record has an attachment error");
                        failure = Some(NotReady::CartridgeFailed { cartridge: cartridge_id.to_string(), reason });
                    }
                }
                if !starting {
                    return Err(failure.unwrap_or(NotReady::NotProvided));
                }
            }
            if started.elapsed() >= timeout {
                return Err(NotReady::StillStarting { waited: timeout });
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    /// Execute a cap and return a receiver for streaming response frames.
    ///
    /// This is the high-level API for calling caps programmatically.
    /// The returned receiver will receive all response frames (STREAM_START, CHUNK, END, ERR, etc.)
    /// until the request completes.
    ///
    /// # Arguments
    /// * `cap_urn` - The capability URN to execute
    /// * `payload` - The request payload bytes
    /// * `content_type` - The content type of the payload (e.g., "application/cbor", "application/json")
    ///
    /// # Returns
    /// A tuple of (request_id, receiver). The request_id can be used with
    /// `send_to_master()` to send streaming continuation frames (STREAM_START,
    /// CHUNK, STREAM_END, END) for this request. The receiver streams response
    /// frames — read from it until END or ERR.
    /// Protocol observability snapshot (L8): every live request's phase, age,
    /// per-stream flow counters, and children; the recently-terminated ring;
    /// and the per-reason drop totals. Poll this to understand the state of
    /// communications and the flow of requests through the switch.
    /// Install a termination observer on the request table (L8): called with
    /// every termination's summary, under the table guard — must be cheap.
    /// Lets an engine accumulate complete per-run history without missing
    /// terminations between stats polls (the ring evicts at 64).
    pub async fn set_terminate_observer(
        &self,
        observer: Box<dyn Fn(&crate::bifaci::request_state::TerminatedSummary) + Send + Sync>,
    ) {
        self.requests.write().await.set_terminate_observer(observer);
    }

    pub async fn protocol_stats(&self) -> RelaySwitchProtocolStats {
        let mut hosts = std::collections::BTreeMap::new();
        {
            let masters = self.masters.read().await;
            for master in masters.iter() {
                if let Some(stats) = master.host_protocol_stats.read().await.clone() {
                    hosts.insert(master.id.clone(), stats);
                }
            }
        }
        RelaySwitchProtocolStats {
            requests: self.requests.read().await.snapshot(),
            drops: self.drops.snapshot(),
            stragglers: self.stragglers.snapshot(),
            hosts,
        }
    }

    /// Account a flow frame that found no routing state, for the narrow case
    /// it actually is: when the terminated ledger vouches the request JUST
    /// terminated, the frame is a benign post-terminal straggler — the
    /// expected teardown crossing, counted per frame type and logged as
    /// benign, never as a drop. Otherwise the RID is one the table never
    /// knew: a genuine routing anomaly, counted as a `no_route` drop and
    /// logged as a warning.
    fn account_unrouted_frame(&self, recently_terminated: bool, frame: &Frame, context: &str) {
        // Which of the two it is is the model's decision (`Disposition`); a
        // frame handed here has no live request, so it is never routed.
        if crate::bifaci::request_state::Disposition::of(false, recently_terminated)
            == crate::bifaci::request_state::Disposition::Straggler
        {
            let total = self.stragglers.record(frame.frame_type);
            tracing::debug!(
                rid = ?frame.id,
                xid = ?frame.routing_id,
                ftype = frame.frame_type.as_str(),
                straggler_total = total,
                "[RelaySwitch] benign post-terminal straggler ({}): frame crossed its \
                 request's terminal in flight — expected teardown race, nothing lost",
                context
            );
        } else {
            let total = self
                .drops
                .record(crate::bifaci::frame::DropReason::NoRoute, frame.frame_type);
            tracing::warn!(
                rid = ?frame.id,
                xid = ?frame.routing_id,
                ftype = frame.frame_type.as_str(),
                no_route_total = total,
                "[RelaySwitch] dropped {} — RID has no routing state and never terminated here (no_route)",
                context
            );
        }
    }

    fn admission_key(master_idx: usize, cartridge: &InstalledCartridgeRecord) -> AdmissionKey {
        AdmissionKey {
            master_idx,
            cartridge: CartridgeAddress::of(cartridge),
        }
    }

    fn configure_master_admission(
        &self,
        master_idx: usize,
        cartridges: &[InstalledCartridgeRecord],
    ) -> Result<(), RelaySwitchError> {
        let mut available = HashSet::with_capacity(cartridges.len());
        for cartridge in cartridges {
            // An INCOMPATIBLE install (attachment_error set) is inventory, not
            // a handler: it was never spawned, so it legitimately has no
            // runtime stats and nothing to admit. It must not cost the master
            // its admission — one broken cartridge.json on disk would
            // otherwise refuse the ENTIRE relay, taking every healthy
            // cartridge on it down with it (exactly the cascade a surfaced
            // incompatible exists to prevent). The cap table already leaves
            // these records out (`rebuild_cap_table`), so skipping them here
            // admits nothing a call could be addressed to.
            if cartridge.attachment_error.is_some() {
                continue;
            }
            let Some(stats) = cartridge.runtime_stats.as_ref() else {
                return Err(RelaySwitchError::Protocol(format!(
                    "cartridge '{}' on master {} is missing mandatory runtime_stats",
                    cartridge.id, master_idx
                )));
            };
            let key = Self::admission_key(master_idx, cartridge);
            // Two artifacts of one identity on a master are refused by its
            // host when they attach, so each key here is one cartridge.
            if !available.insert(key.clone()) {
                return Err(RelaySwitchError::Protocol(format!(
                    "master {master_idx} advertises cartridge {} attached twice: a host refuses \
                     two artifacts of one identity",
                    key.cartridge
                )));
            }
            self.admission
                .configure_pools(key, &Self::pool_capacities(stats, &cartridge.id)?);
        }
        self.admission.reconcile_master(master_idx, &available);
        Ok(())
    }

    /// The EFFECTIVE capacity of every pool a record advertises, as the
    /// admission slots to configure. A NOT-RUNNING cartridge admits one
    /// probe request total: `all` is clamped to 1 until the process is up
    /// and a fresh map has arrived — the canary rule. This is deliberately
    /// NOT about missing information (declared capacities are known while
    /// cold); it is failure containment: a binary that dies on spawn eats
    /// one request, not a declared-width fan-out, and a cold process cannot
    /// yet self-report the `available` it would declare one heartbeat after
    /// spawning.
    fn pool_capacities(
        stats: &CartridgeRuntimeStats,
        cartridge_id: &str,
    ) -> Result<Vec<(String, usize)>, RelaySwitchError> {
        if stats.pools.is_empty() {
            if stats.running {
                return Err(RelaySwitchError::Protocol(format!(
                    "cartridge '{cartridge_id}' is running but advertises no concurrency pools — the pool map is mandatory once HELLO has completed"
                )));
            }
            // A cold record before its first HELLO legitimately has no pool
            // map yet (registered-dir cartridges spawn on first dispatch).
            // Admit through the canary alone: `all` clamped to 1, so the
            // first body proves the spawn before real capacities exist.
            return Ok(vec![(crate::bifaci::pools::POOL_ALL.to_string(), 1)]);
        }
        let mut capacities = Vec::with_capacity(stats.pools.len());
        for (name, state) in &stats.pools {
            capacities.push((name.clone(), Self::advertised(stats.running, name, state, cartridge_id)?));
        }
        Ok(capacities)
    }

    /// The capacity this switch admits against for one advertised pool
    /// (`pools::advertised_capacity` — the cold-start canary included).
    fn advertised(
        running: bool,
        name: &str,
        state: &crate::bifaci::pools::PoolState,
        cartridge_id: &str,
    ) -> Result<usize, RelaySwitchError> {
        usize::try_from(crate::bifaci::pools::advertised_capacity(running, name, state)).map_err(|_| {
            RelaySwitchError::Protocol(format!(
                "cartridge '{cartridge_id}' pool '{name}' capacity exceeds this host's address space"
            ))
        })
    }

    /// The pool chain a call routed by `route` is admitted against: the
    /// chosen cartridge's, for the cap of it that serves the call.
    async fn cap_admission_target(
        &self,
        route: &Route,
    ) -> Result<Vec<(crate::bifaci::request_state::PoolKey, usize)>, RelaySwitchError> {
        let master_idx = route.master_idx;
        let registered_cap = route.cap.as_str();
        let cartridge = {
            let masters = self.masters.read().await;
            let master = masters.get(master_idx).ok_or_else(|| {
                RelaySwitchError::Protocol(format!(
                    "selected master index {} no longer exists",
                    master_idx
                ))
            })?;
            let cartridges = master.installed_cartridges.read().await;
            cartridges
                .iter()
                .find(|cartridge| cartridge.attachment_error.is_none() && route.cartridge.names(cartridge))
                .cloned()
                .ok_or_else(|| {
                    RelaySwitchError::Protocol(format!(
                        "master {} no longer carries cartridge {}, chosen for cap '{}'",
                        master_idx, route.cartridge, registered_cap
                    ))
                })?
        };
        let cartridge = &cartridge;
        let key = Self::admission_key(master_idx, cartridge);
        let stats = cartridge.runtime_stats.as_ref().ok_or_else(|| {
            RelaySwitchError::Protocol(format!(
                "cartridge '{}' on master {} is missing mandatory runtime_stats",
                cartridge.id, master_idx
            ))
        })?;
        self.admission
            .configure_pools(key.clone(), &Self::pool_capacities(stats, &cartridge.id)?);
        Self::admission_chain(&key, stats, registered_cap, &cartridge.id)
    }

    /// The cap's pool CHAIN over one record's advertised pool map — each
    /// admission domain a dispatch of this cap is held against, in order
    /// (singleton, declared pools, `all`), paired with that pool's effective
    /// capacity (0 = unlimited). A cap the pool map does not cover is a
    /// protocol error, never a free pass.
    fn admission_chain(
        install: &AdmissionKey,
        stats: &CartridgeRuntimeStats,
        registered_cap: &str,
        cartridge_id: &str,
    ) -> Result<Vec<(crate::bifaci::request_state::PoolKey, usize)>, RelaySwitchError> {
        if stats.pools.is_empty() {
            if stats.running {
                return Err(RelaySwitchError::Protocol(format!(
                    "cartridge '{cartridge_id}' is running but advertises no concurrency pools — the pool map is mandatory once HELLO has completed"
                )));
            }
            // Cold record before its first HELLO: the whole dispatch is the
            // canary — one body through the clamped `all` pool, which is
            // what triggers the spawn and the real pool map.
            return Ok(vec![(
                crate::bifaci::request_state::PoolKey {
                    install: install.clone(),
                    pool: crate::bifaci::pools::POOL_ALL.to_string(),
                },
                1,
            )]);
        }
        let canonical = crate::urn::cap_urn::CapUrn::from_string(registered_cap)
            .map_err(|e| {
                RelaySwitchError::Protocol(format!(
                    "registered cap '{registered_cap}' is not a valid cap URN: {e}"
                ))
            })?
            .to_string();
        let names = crate::bifaci::pools::chain_from_states(&stats.pools, &canonical).map_err(
            |uncovered| {
                RelaySwitchError::Protocol(format!(
                    "cartridge '{cartridge_id}' advertises cap '{canonical}' with no pool coverage — {uncovered}"
                ))
            },
        )?;
        let mut chain = Vec::with_capacity(names.len());
        for name in names {
            let effective = Self::advertised(stats.running, &name, &stats.pools[&name], cartridge_id)?;
            chain.push((
                crate::bifaci::request_state::PoolKey {
                    install: install.clone(),
                    pool: name,
                },
                effective,
            ));
        }
        Ok(chain)
    }

    async fn acquire_cap_admission(&self, route: &Route) -> Result<AdmissionPermit, RelaySwitchError> {
        let chain = self.cap_admission_target(route).await?;
        self.admission
            .acquire(chain.into_iter().map(|(key, _)| key).collect())
            .await
            .map_err(RelaySwitchError::CartridgeUnavailable)
    }

    /// Return the authoritative minimum effective capacity across the pool
    /// chain serving a cap (0 = every pool unlimited). A positive capacity is
    /// an execution boundary: callers must not pre-acquire that request as
    /// part of a multi-cap live pipeline, because the permit represents an
    /// actively owned process slot. Zero means unlimited and permits live
    /// pre-opening.
    pub async fn admission_capacity_for_cap(
        &self,
        cap_urn: &str,
    ) -> Result<usize, RelaySwitchError> {
        let chain = self.admission_target_for_cap(cap_urn).await?;
        Ok(chain
            .into_iter()
            .map(|(_, capacity)| capacity)
            .filter(|&capacity| capacity > 0)
            .min()
            .unwrap_or(0))
    }

    /// The ADMISSION CHAIN serving a cap — each (master, install, pool)
    /// permit domain a dispatch is held against, paired with that pool's
    /// effective capacity (0 = unlimited). One relay slot can aggregate MANY
    /// cartridge processes (floom-engine's external-cartridges RelaySlave), each
    /// with its own independent pools. Callers deciding whether two caps
    /// contend for the same permits must compare CHAIN MEMBERSHIP: two caps
    /// contend iff their chains share any pool with capacity > 0.
    pub async fn admission_target_for_cap(
        &self,
        cap_urn: &str,
    ) -> Result<Vec<(crate::bifaci::request_state::PoolKey, usize)>, RelaySwitchError> {
        let route = self
            .find_route_for_cap(&request_cap(cap_urn)?, None)
            .await
            .ok_or_else(|| RelaySwitchError::NoHandler(cap_urn.to_string()))?;
        self.cap_admission_target(&route).await
    }

    /// Admission for a call addressed to `cartridge` on master `master_idx`:
    /// that cartridge's `all` pool.
    async fn acquire_cartridge_admission(
        &self,
        master_idx: usize,
        cartridge: &InstalledCartridgeRecord,
    ) -> Result<AdmissionPermit, RelaySwitchError> {
        let stats = cartridge.runtime_stats.as_ref().ok_or_else(|| {
            RelaySwitchError::Protocol(format!(
                "cartridge '{}' on master {} is missing mandatory runtime_stats",
                cartridge.id, master_idx
            ))
        })?;
        if !stats.pools.contains_key(crate::bifaci::pools::POOL_ALL)
            && !(stats.pools.is_empty() && !stats.running)
        {
            return Err(RelaySwitchError::Protocol(format!(
                "cartridge '{}' pool map is missing the mandatory '{}' pool",
                cartridge.id,
                crate::bifaci::pools::POOL_ALL
            )));
        }
        let key = Self::admission_key(master_idx, &cartridge);
        self.admission
            .configure_pools(key.clone(), &Self::pool_capacities(stats, &cartridge.id)?);
        let chain = vec![crate::bifaci::request_state::PoolKey {
            install: key,
            pool: crate::bifaci::pools::POOL_ALL.to_string(),
        }];
        self.admission
            .acquire(chain)
            .await
            .map_err(RelaySwitchError::CartridgeUnavailable)
    }

    /// The live pool CHAIN serving a cap, with FULL pool states — the
    /// display shape (run cap-node capacity meters, step inspector chain
    /// rows): the owning cartridge id plus each chain pool's name and
    /// state, in admission order. Read-only roster truth; refreshed by
    /// every heartbeat republish.
    pub async fn pool_chain_states_for_cap(
        &self,
        cap_urn: &str,
    ) -> Result<(String, Vec<(String, crate::bifaci::pools::PoolState)>), RelaySwitchError> {
        let Route { master_idx, cap: registered_cap, cartridge } = self
            .find_route_for_cap(&request_cap(cap_urn)?, None)
            .await
            .ok_or_else(|| RelaySwitchError::NoHandler(cap_urn.to_string()))?;
        let masters = self.masters.read().await;
        let master = masters.get(master_idx).ok_or_else(|| {
            RelaySwitchError::Protocol(format!(
                "selected master index {master_idx} no longer exists"
            ))
        })?;
        let cartridges = master.installed_cartridges.read().await;
        let record = cartridges
            .iter()
            .find(|record| record.attachment_error.is_none() && cartridge.names(record))
            .ok_or_else(|| {
                RelaySwitchError::Protocol(format!(
                    "master {master_idx} no longer carries cartridge {cartridge}, chosen for cap '{registered_cap}'"
                ))
            })?;
        let stats = record.runtime_stats.as_ref().ok_or_else(|| {
            RelaySwitchError::Protocol(format!(
                "cartridge '{}' on master {master_idx} is missing mandatory runtime_stats",
                record.id
            ))
        })?;
        let canonical = crate::urn::cap_urn::CapUrn::from_string(&registered_cap)
            .map_err(|e| {
                RelaySwitchError::Protocol(format!(
                    "registered cap '{registered_cap}' is not a valid cap URN: {e}"
                ))
            })?
            .to_string();
        let chain = crate::bifaci::pools::chain_from_states(&stats.pools, &canonical)
            .map_err(|uncovered| {
                RelaySwitchError::Protocol(format!(
                    "cartridge '{}' advertises cap '{canonical}' with no pool coverage — {uncovered}",
                    record.id
                ))
            })?
            .into_iter()
            .map(|name| {
                let state = stats.pools[&name].clone();
                (name, state)
            })
            .collect();
        Ok((record.id.clone(), chain))
    }

    /// Deliver operator `configured` values for one cartridge's pools to
    /// the master that carries it (the heartbeat is the config channel on
    /// the far side — see `bifaci::pools`). Validated hard against the
    /// roster's last-known pool map: an unknown cartridge or pool name is
    /// refused with the offender named, and nothing is sent. Delivery rides
    /// a RelayState frame (master→slave control plane); the slave's host
    /// applies the values and the refreshed pool map returns on the next
    /// roster republish.
    pub async fn send_desired_capacities(
        &self,
        cartridge_id: &str,
        desired: &crate::bifaci::pools::DesiredCapacities,
    ) -> Result<(), RelaySwitchError> {
        // Resolve the owning master + validate against its advertised map.
        let masters = self.masters.read().await;
        let mut target: Option<usize> = None;
        for (idx, master) in masters.iter().enumerate() {
            let cartridges = master.installed_cartridges.read().await;
            let mut matches = cartridges
                .iter()
                .filter(|record| record.attachment_error.is_none() && record.id == cartridge_id);
            if let Some(record) = matches.next() {
                if target.is_some() {
                    return Err(RelaySwitchError::Protocol(format!(
                        "cartridge id '{cartridge_id}' is carried by multiple masters; addressing is ambiguous"
                    )));
                }
                let stats = record.runtime_stats.as_ref().ok_or_else(|| {
                    RelaySwitchError::Protocol(format!(
                        "cartridge '{cartridge_id}' on master {idx} is missing mandatory runtime_stats"
                    ))
                })?;
                for pool in desired.keys() {
                    if !stats.pools.contains_key(pool) {
                        return Err(RelaySwitchError::Protocol(format!(
                            "desired capacities name pool '{pool}', which cartridge '{cartridge_id}' does not declare"
                        )));
                    }
                }
                target = Some(idx);
            }
        }
        let Some(master_idx) = target else {
            return Err(RelaySwitchError::Protocol(format!(
                "desired capacities address cartridge '{cartridge_id}', which no master carries"
            )));
        };
        let payload = serde_json::to_vec(&serde_json::json!({
            "desired_capacities": {
                "cartridge_id": cartridge_id,
                "capacities": desired,
            }
        }))
        .expect("desired-capacities RelayState payload is always JSON-encodable");
        let frame = Frame::relay_state(&payload);
        let master = &masters[master_idx];
        let mut writer = master.socket_writer.lock().await;
        writer.write(&frame).await.map_err(|e| {
            RelaySwitchError::Protocol(format!(
                "failed to send desired-capacities RelayState to master {master_idx}: {e}"
            ))
        })
    }

    /// Register an externally-originated request (engine / execute_cap
    /// caller): response channel, routing, origin, and rid index land in one
    /// atomic table registration (L7). Duplicate registration is a protocol
    /// violation and fails hard.
    async fn register_external(
        &self,
        key: (MessageId, MessageId),
        dest_idx: usize,
        cartridge: CartridgeAddress,
        tx: mpsc::UnboundedSender<Frame>,
        cap_urn: Option<String>,
        permit: Option<AdmissionPermit>,
    ) -> Result<(), RelaySwitchError> {
        let initial_credit = self.master_initial_credit(dest_idx).await;
        let mut state = RequestState::new(
            RoutingEntry {
                source_master_idx: None,
                destination_master_idx: dest_idx,
                destination_cartridge: cartridge,
            },
            None,
            Some(tx),
            false,
            initial_credit,
        )
        .with_cap_urn(cap_urn);
        if let Some(permit) = permit {
            state = state.with_admission_permit(permit);
        }
        self.requests
            .write()
            .await
            .register(key, state)
            .map_err(RelaySwitchError::Protocol)
    }

    /// Forward the first REQ after registration, to the master and naming
    /// the cartridge its registration was routed to: the switch addresses
    /// every call to a cartridge, and the host delivers it there. If the
    /// write fails there can be no terminal response, so remove that exact
    /// request immediately; dropping its state also releases its admission
    /// permit.
    async fn write_initial_request(
        &self,
        key: &(MessageId, MessageId),
        frame: &mut Frame,
    ) -> Result<(), RelaySwitchError> {
        let routing = self
            .requests
            .read()
            .await
            .get(key)
            .map(|state| state.routing.clone())
            .ok_or_else(|| {
                RelaySwitchError::Protocol(format!(
                    "REQ ({:?}, {:?}) is forwarded without a registration",
                    key.0, key.1
                ))
            })?;
        routing.destination_cartridge.stamp(frame);
        match self.write_to_master_idx(routing.destination_master_idx, frame).await {
            Ok(()) => Ok(()),
            Err(error) => {
                self.requests
                    .write()
                    .await
                    .terminate(key, TerminalKind::MasterDied);
                Err(error.into())
            }
        }
    }

    pub async fn execute_cap(
        &self,
        cap_urn: &str,
        payload: Vec<u8>,
        content_type: &str,
    ) -> Result<(MessageId, mpsc::UnboundedReceiver<Frame>), RelaySwitchError> {
        // Generate unique request ID
        let rid = MessageId::Uint(self.xid_counter.fetch_add(1, Ordering::SeqCst) + 1);

        // The cap the request names, parsed before anything is built of it:
        // one that is no cap URN is a malformed request.
        let cap = request_cap(cap_urn)?;

        // Build REQ frame
        let req_frame = Frame::req(rid.clone(), cap_urn, payload, content_type);

        // Create response channel
        let (tx, rx) = mpsc::unbounded_channel();

        // The cartridge that serves this cap (no preference for internal requests)
        let route = self
            .find_route_for_cap(&cap, None)
            .await
            .ok_or_else(|| RelaySwitchError::NoHandler(cap_urn.to_string()))?;
        let permit = self.acquire_cap_admission(&route).await?;

        // Assign XID
        let xid = MessageId::Uint(self.xid_counter.fetch_add(1, Ordering::SeqCst) + 1);
        let key = (xid.clone(), rid.clone());

        // Register response channel + routing + rid index BEFORE sending (L7)
        self.register_external(
            key.clone(),
            route.master_idx,
            route.cartridge,
            tx,
            Some(cap_urn.to_string()),
            Some(permit),
        )
        .await?;

        // Build frame with XID
        let mut frame_with_xid = req_frame;
        frame_with_xid.routing_id = Some(xid);

        // Forward to destination
        self.write_initial_request(&key, &mut frame_with_xid).await?;

        Ok((rid, rx))
    }

    /// Register an external request and return the assigned XID and response channel.
    ///
    /// This is used when the caller builds their own frames via `build_request_frames`.
    /// The caller must stamp the returned XID onto all frames (via `frame.routing_id = Some(xid)`)
    /// before sending them via `send_to_master`. The switch will route responses to the
    /// returned channel.
    ///
    /// Unlike `execute_cap`, this doesn't send any frames - it only sets up routing.
    ///
    /// Returns `(xid, response_receiver)` - the caller MUST set `frame.routing_id = Some(xid)`
    /// on all frames before sending them.
    pub async fn register_external_request(
        &self,
        rid: MessageId,
        cap_urn: &str,
        preferred_cap: Option<&str>,
    ) -> Result<(MessageId, mpsc::UnboundedReceiver<Frame>), RelaySwitchError> {
        // The cartridge that serves this cap
        let route = self
            .find_route_for_cap(&request_cap(cap_urn)?, preferred(preferred_cap)?.as_ref())
            .await
            .ok_or_else(|| RelaySwitchError::NoHandler(cap_urn.to_string()))?;
        let permit = self.acquire_cap_admission(&route).await?;

        // Assign XID
        let xid = MessageId::Uint(self.xid_counter.fetch_add(1, Ordering::SeqCst) + 1);
        let key = (xid.clone(), rid.clone());

        // Create response channel
        let (tx, rx) = mpsc::unbounded_channel();

        // Register response channel + routing + rid index BEFORE sending (L7)
        self.register_external(
            key.clone(),
            route.master_idx,
            route.cartridge,
            tx,
            Some(cap_urn.to_string()),
            Some(permit),
        )
        .await?;

        Ok((xid, rx))
    }

    /// Register an external request addressed to the attached cartridge
    /// whose id is `cartridge_id`, instead of routing it by its cap. Like
    /// every call, its REQ reaches the cartridge's master naming the
    /// cartridge by its full identity, and the host delivers it there.
    ///
    /// Returns `(xid, response_receiver)` — same as `register_external_request`.
    ///
    /// Fails descriptively if:
    /// - No master reports a cartridge with this id
    /// - Several attached cartridges have this id
    /// - The master owning the cartridge is unhealthy
    pub async fn register_external_request_for_cartridge(
        &self,
        rid: MessageId,
        cap_urn: &str,
        cartridge_id: &str,
    ) -> Result<(MessageId, mpsc::UnboundedReceiver<Frame>), RelaySwitchError> {
        // The one attached cartridge with this id, on whichever master.
        let (dest_idx, cartridge) = {
            let masters = self.masters.read().await;
            let mut found: Vec<(usize, InstalledCartridgeRecord)> = Vec::new();
            for (idx, master) in masters.iter().enumerate() {
                let cartridges = master.installed_cartridges.read().await;
                found.extend(
                    cartridges
                        .iter()
                        .filter(|c| c.attachment_error.is_none() && c.id == cartridge_id)
                        .map(|c| (idx, c.clone())),
                );
            }
            let (dest_idx, cartridge) = match found.len() {
                0 => {
                    return Err(RelaySwitchError::Protocol(format!(
                        "Unknown cartridge '{}': not reported by any master. \
                         Cannot route adapter-selection request.",
                        cartridge_id
                    )))
                }
                1 => found.remove(0),
                _ => {
                    let installs: Vec<String> = found
                        .iter()
                        .map(|(idx, c)| format!("{} on master '{}'", CartridgeAddress::of(c), masters[*idx].id))
                        .collect();
                    return Err(RelaySwitchError::Protocol(format!(
                        "cartridge id '{}' names {} attached cartridges ({}); addressing is ambiguous",
                        cartridge_id,
                        found.len(),
                        installs.join("; ")
                    )));
                }
            };
            if !masters[dest_idx].healthy.load(Ordering::SeqCst) {
                let last_error = masters[dest_idx].last_error.read().await;
                return Err(RelaySwitchError::Protocol(format!(
                    "Master for cartridge '{}' is unhealthy: {}",
                    cartridge_id,
                    last_error.as_deref().unwrap_or("unknown error")
                )));
            }
            (dest_idx, cartridge)
        };

        // Assign XID
        let xid = MessageId::Uint(self.xid_counter.fetch_add(1, Ordering::SeqCst) + 1);
        let key = (xid.clone(), rid.clone());

        // Create response channel
        let (tx, rx) = mpsc::unbounded_channel();

        // Register response channel + routing + rid index BEFORE sending (L7)
        let permit = self
            .acquire_cartridge_admission(dest_idx, &cartridge)
            .await?;
        self.register_external(
            key.clone(),
            dest_idx,
            CartridgeAddress::of(&cartridge),
            tx,
            Some(cap_urn.to_string()),
            Some(permit),
        )
        .await?;

        Ok((xid, rx))
    }

    /// Run an end-to-end identity probe against an already-registered
    /// master, using the relay's normal frame routing (writes via
    /// `write_to_master_idx`, response collected via the same
    /// unified-request-table machinery as `execute_cap`).
    ///
    /// This is the post-registration counterpart to the synchronous
    /// probe `add_master` runs at handshake time. It is required for
    /// any RelayNotify update that takes a master from no attached
    /// cartridge to one: `add_master` skipped the probe while none was
    /// attached, so the runtime path must not let the master start
    /// serving caps without proving its handler chain answers identity
    /// end-to-end. The master's cartridges are checked until it is known
    /// whether it is ready ([`host_readiness`]), each that does not pass being
    /// marked so in the master's inventory; a master whose cartridges were all
    /// detached again before the probe ran has nothing to probe and nothing to
    /// route.
    ///
    /// On success returns `Ok(())`. On failure returns a typed error
    /// string suitable for `MasterConnection.last_error`.
    async fn run_identity_probe_via_relay(&self, master_idx: usize) -> Result<(), String> {
        let mut checked = Vec::new();
        let mut reasons = Vec::new();
        loop {
            let readiness = {
                let masters = self.masters.read().await;
                let master = masters
                    .get(master_idx)
                    .ok_or_else(|| format!("identity probe: master index {master_idx} no longer exists"))?;
                let cartridges = master.installed_cartridges.read().await;
                host_readiness(&cartridges, &checked)
            };
            let target = match readiness {
                HostReadiness::Ready => return Ok(()),
                HostReadiness::Unanswered => return Err(reasons.join("; ")),
                HostReadiness::Check(target) => target,
            };
            match self.probe_identity_of(master_idx, &target).await {
                Ok(()) => checked.push(Checked::Passed),
                Err(CheckFailure::Host(why)) => return Err(why),
                Err(CheckFailure::Cartridge(check, why)) => {
                    say_check_failed(&target, &why);
                    if let Some(master) = self.masters.read().await.get(master_idx) {
                        let mut failed = master.failed_checks.lock().await;
                        let mut cartridges = master.installed_cartridges.write().await;
                        failed.add(target, &why);
                        failed.mark(&mut cartridges);
                        *master.caps.write().await = cap_urns_of(&cartridges);
                    }
                    self.rebuild_capabilities().await;
                    checked.push(check);
                    reasons.push(why);
                }
            }
        }
    }

    /// Check that the cartridge `target` of a registered master answers a call
    /// made of it through the relay's own routing.
    async fn probe_identity_of(&self, master_idx: usize, target: &CartridgeAddress) -> Result<(), CheckFailure> {
        use crate::standard::caps::CAP_IDENTITY;
        use std::time::Duration;

        const RUNTIME_PROBE_TIMEOUT: Duration = IDENTITY_PROBE_TIMEOUT;

        // Build (xid, rid) and a one-shot response channel keyed by
        // them. The frame loop's request-table channel lookup
        // delivers the master's reply frames here.
        let xid = MessageId::Uint(self.xid_counter.fetch_add(1, Ordering::SeqCst) + 1);
        let rid = MessageId::new_uuid();
        let key = (xid.clone(), rid.clone());

        let (tx, mut rx) = mpsc::unbounded_channel::<Frame>();
        self.register_external(
            key.clone(),
            master_idx,
            target.clone(),
            tx,
            Some(CAP_IDENTITY.to_string()),
            None,
        )
        .await
        .map_err(|e| CheckFailure::Host(format!("identity probe registration failed: {}", e)))?;

        // Inner async block that runs the probe round-trip. Wrapped
        // so the function tail can clean up the registered channel
        // and routing maps regardless of which branch produced the
        // outcome.
        let probe_outcome = async {
            // Send the probe frames. All five carry the same (xid, rid)
            // so the master returns its echo on the same flow.
            for mut frame in addressed_identity_probe_frames(&rid, &xid, target) {
                self.write_to_master_idx(master_idx, &mut frame)
                    .await
                    .map_err(|e| CheckFailure::Host(format!("identity probe send failed: {}", e)))?;
            }

            // Drain the echo, judged as the handshake judges it.
            let started_at = Instant::now();
            let mut echo = IdentityEcho::default();
            loop {
                let elapsed = started_at.elapsed();
                let remaining = RUNTIME_PROBE_TIMEOUT
                    .checked_sub(elapsed)
                    .unwrap_or(Duration::ZERO);
                if remaining.is_zero() {
                    return Err(CheckFailure::Cartridge(
                        Checked::Silent,
                        format!("runtime identity probe timed out after {RUNTIME_PROBE_TIMEOUT:?}"),
                    ));
                }
                let frame = match tokio::time::timeout(remaining, rx.recv()).await {
                    Ok(Some(f)) => f,
                    Ok(None) => {
                        return Err(CheckFailure::Host("runtime identity probe channel closed before END".to_string()));
                    }
                    Err(_) => {
                        return Err(CheckFailure::Cartridge(
                            Checked::Silent,
                            format!("runtime identity probe timed out after {RUNTIME_PROBE_TIMEOUT:?}"),
                        ));
                    }
                };
                if echo
                    .accept(&frame)
                    .map_err(|e| CheckFailure::Cartridge(Checked::Failed, format!("identity verification failed: {e}")))?
                    .is_some()
                {
                    return Ok(());
                }
            }
        }
        .await;

        // Always terminate the request — whether the probe succeeded, failed,
        // or timed out. Leaking the entry would waste memory and confuse
        // introspection over time. Success ends via the probe's END; failure
        // is an Err-kind termination.
        let kind = if probe_outcome.is_ok() {
            TerminalKind::End
        } else {
            TerminalKind::Err
        };
        self.requests.write().await.terminate(&key, kind);

        probe_outcome
    }

    /// STOP a feed-bearing request's live inputs (15.2 §Runs Stop): send a
    /// CloseStream FRAME to the request's destination WITHOUT touching
    /// host-side request state. The cartridge runtime closes the request's
    /// open taps and the request then ends NATURALLY — END after the drain —
    /// so routing, forwarding, collection, and every downstream cap stay live
    /// and the run completes WITH its outputs. Not a cancel in any form:
    /// contrast [`Self::cancel_request`], which terminates host state,
    /// cascades to children, and delivers a terminal ERR (the abort path).
    ///
    /// Returns whether the request was live and the stop was sent to its
    /// destination. A request that is unknown (already terminated) is not
    /// stopped, and the caller must not claim that it was.
    pub async fn stop_request_feeds(&self, rid: &MessageId) -> bool {
        let (xid, destination) = {
            let requests = self.requests.read().await;
            let Some(xid) = requests.xid_for_rid(rid) else {
                return false;
            };
            let key = (xid.clone(), rid.clone());
            let Some(state) = requests.get(&key) else {
                return false;
            };
            (xid, state.routing.destination_master_idx)
        };
        let mut close_frame = Frame::close_stream(rid.clone(), None);
        close_frame.routing_id = Some(xid);
        self.write_to_master_idx(destination, &mut close_frame)
            .await
            .is_ok()
    }

    /// Whether a RID is live in the request table (registered, not yet
    /// terminated).
    pub async fn is_request_live(&self, rid: &MessageId) -> bool {
        self.requests.read().await.xid_for_rid(rid).is_some()
    }

    /// How a recently terminated RID ended, or None while it is live or once
    /// it has aged out of the terminated ring.
    pub async fn recent_terminal_of_rid(&self, rid: &MessageId) -> Option<TerminatedSummary> {
        self.requests
            .read()
            .await
            .recent_terminal_of_rid(rid)
            .cloned()
    }

    /// Wait for a live request to terminate, polling the request table, and
    /// return how it ended. `Err(())` when it is still live at the deadline.
    /// A RID that is neither live nor in the terminated ring is reported as
    /// not ended — the caller holds a RID the switch never knew, and must not
    /// claim evidence it does not have.
    pub async fn await_request_terminal(
        &self,
        rid: &MessageId,
        timeout: std::time::Duration,
    ) -> Result<TerminatedSummary, ()> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if let Some(summary) = self.recent_terminal_of_rid(rid).await {
                return Ok(summary);
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    }

    /// Cancel a specific in-flight request by RID, for a stated reason.
    ///
    /// 1. Terminates the request as cancelled WITH the reason — removing ALL
    ///    its state (L7) and recording the attribution on its summary
    /// 2. Sends the Cancel frame (attribution in meta, force_kill) to the
    ///    destination master
    /// 3. Recursively cancels the child peer calls recorded on the entry,
    ///    under the same reason
    /// 4. Sends the terminal ERR to the external response channel if present,
    ///    in the reason's own words: `CANCELLED`/`user` for an operator's
    ///    cancel, `ABORTED_COLLATERAL` with the originating failure's class
    ///    for collateral, `ABORTED` with the host's class for a host abort —
    ///    so "cancelled" is never said of an abort.
    ///
    /// The reason is optional attribution, never a precondition: an
    /// unattributed reason cancels all the same (terminal `CANCELLED`).
    /// Closing a live input without cancelling is [`Self::stop_request_feeds`].
    pub async fn cancel_request(&self, rid: &MessageId, reason: &CancelReason) {
        // Find XID for this RID
        let xid = {
            let requests = self.requests.read().await;
            match requests.xid_for_rid(rid) {
                Some(xid) => xid,
                None => return,
            }
        };

        let key = (xid.clone(), rid.clone());

        // Terminate FIRST: one atomic removal yields the destination, the
        // children for the cascade, and the external channel for the final
        // ERR. A concurrent terminal for the same key loses the race and
        // becomes a counted no_route drop, never a double-cleanup.
        let Some(state) = self
            .requests
            .write()
            .await
            .terminate_cancelled(&key, reason)
        else {
            return;
        };

        // Send Cancel frame to destination
        let mut cancel_frame = Frame::cancel(rid.clone(), reason);
        cancel_frame.routing_id = Some(xid.clone());
        let _ = self
            .write_to_master_idx(state.routing.destination_master_idx, &mut cancel_frame)
            .await;

        // Recursively cancel children, under the same reason
        for (_child_xid, child_rid) in &state.children {
            // Use Box::pin for recursive async
            Box::pin(self.cancel_request(child_rid, reason)).await;
        }

        // Send the terminal ERR to external response channel if present
        if let Some(tx) = state.external_channel {
            let mut err_frame = Frame::err(
                rid.clone(),
                reason.terminal_code(),
                reason.terminal_class(),
                &reason.terminal_message(),
                None,
            );
            err_frame.routing_id = Some(xid.clone());
            let _ = tx.send(err_frame);
        }
    }

    /// Cancel all external-origin (engine-initiated) in-flight requests, for a
    /// stated reason.
    ///
    /// Returns the list of cancelled RIDs.
    pub async fn cancel_all_requests(&self, reason: &CancelReason) -> Vec<MessageId> {
        // Snapshot all external-origin request RIDs (origin = None)
        let rids: Vec<MessageId> = {
            let requests = self.requests.read().await;
            requests
                .keys_where(|s| s.origin.is_none())
                .into_iter()
                .map(|(_, rid)| rid)
                .collect()
        };

        for rid in &rids {
            self.cancel_request(rid, reason).await;
        }

        rids
    }

    /// Dynamically add a new master connection to the switch.
    ///
    /// Performs handshake (reads RelayNotify, verifies identity) with the new master,
    /// spawns a reader task, and returns the master index.
    ///
    /// This is used for dynamically connecting new hosts (e.g., Mac client connecting via gRPC).
    /// The policy in force (12.2 §Policy).
    pub fn policy(&self) -> crate::bifaci::policy::HostPolicy {
        *self.policy.lock().expect("relay switch policy mutex poisoned")
    }

    /// Replace the policy and send it to every attached master, whose hosts
    /// pass it to their cartridges (12.2 §Policy). Setting the policy in
    /// force sends nothing. A master that is not attached is given the
    /// current policy when it attaches; a master the send fails on is
    /// retired like any other write failure, and the failures are returned.
    pub async fn set_policy(
        &self,
        policy: crate::bifaci::policy::HostPolicy,
    ) -> Result<(), RelaySwitchError> {
        let _add_master_guard = self.add_master_lock.lock().await;
        {
            let mut current = self.policy.lock().expect("relay switch policy mutex poisoned");
            if *current == policy {
                return Ok(());
            }
            *current = policy;
        }
        let attached: Vec<usize> = {
            let masters = self.masters.read().await;
            let mut attached = Vec::new();
            for (idx, master) in masters.iter().enumerate() {
                let live = match master.reader_handle.lock().await.as_ref() {
                    None => false,
                    Some(handle) => !handle.is_finished(),
                };
                if live {
                    attached.push(idx);
                }
            }
            attached
        };
        let mut failures = Vec::new();
        for idx in attached {
            let mut frame = Frame::policy(&policy);
            if let Err(e) = self.write_to_master_idx(idx, &mut frame).await {
                failures.push(format!("master {idx}: {e}"));
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(RelaySwitchError::Protocol(format!(
                "the policy '{}' did not reach every master: {}",
                policy.network,
                failures.join("; ")
            )))
        }
    }

    pub async fn add_master(
        &self,
        id: impl Into<String>,
        socket: UnixStream,
    ) -> Result<usize, RelaySwitchError> {
        let id: String = id.into();

        // Serialise add_master across the whole RelaySwitch.
        //
        // `master_idx` is the routing key for both the request table
        // and `cap_table`. It MUST be decided once and stay stable
        // for the slot's lifetime. Concurrent `add_master` calls
        // would race on `self.masters.len()` — two appenders could
        // both decide they are slot N. The fix is to take a
        // dedicated mutex for the duration of the call, so an
        // append's index choice (or a reattach's id-lookup) cannot
        // be undermined by another in-flight registration.
        //
        // The mutex covers I/O too (RelayNotify read + identity
        // probe) on purpose: those steps need to see a stable view
        // of `self.masters` for the reattach branch, and the lock
        // is per-RelaySwitch so contention is bounded by the
        // (small) number of cardinality slots.
        let _add_master_guard = self.add_master_lock.lock().await;

        // Each engine cardinality slot is wired up with a
        // caller-chosen stable id (`"in-process"`,
        // `"bundled-cartridges"`, `"xpc-service"` for the website
        // edition). When the host backing a slot dies and
        // reconnects, the new socket reattaches to the SAME slot
        // index — preserving the request-table / cap_table
        // entries that were keyed by index.
        //
        // - Existing slot with same id whose previous socket is GONE
        //   (its reader task has exited on EOF/error) → reattach in
        //   place at that index.
        // - Existing slot with same id whose socket is still open →
        //   caller bug; the same master must not be attached twice.
        //   This is decided by the reader's liveness, not the health
        //   flag: a slot with its identity probe pending is unhealthy
        //   yet attached, and reattaching over it would abort a live
        //   reader and strand the host on the other end. Surface it
        //   loudly so the wiring mistake is fixed instead of silently
        //   growing zombie slots. `slot_accepts_attach` answers the
        //   same question without consuming a socket.
        // - No existing slot with that id → append a fresh slot at
        //   `masters.len()`. The index is committed atomically at
        //   the bottom of the function once the I/O has succeeded.
        let existing_slot: Option<usize> = {
            let masters = self.masters.read().await;
            let mut found = None;
            for (idx, master) in masters.iter().enumerate() {
                if master.id == id {
                    let attached = match master.reader_handle.lock().await.as_ref() {
                        None => false,
                        Some(handle) => !handle.is_finished(),
                    };
                    if attached {
                        let state = if master.healthy.load(Ordering::SeqCst) {
                            "healthy"
                        } else {
                            "attached but unhealthy"
                        };
                        return Err(RelaySwitchError::Protocol(format!(
                            "add_master: id '{}' is already attached to a {} slot at index {} — \
                             cardinality violation (each id may only be attached once at a time)",
                            id, state, idx
                        )));
                    }
                    found = Some(idx);
                    break;
                }
            }
            found
        };

        // Final slot index. For the append case this is the current
        // length under the add_master mutex (no concurrent appender
        // can intervene); for the reattach case it is the existing
        // slot index. The reader closure below captures this by
        // value so per-frame routing always carries the right index.
        let master_idx = match existing_slot {
            Some(idx) => idx,
            None => self.masters.read().await.len(),
        };

        let (read_half, write_half) = socket.into_split();
        let mut socket_reader = FrameReader::new(BufReader::new(read_half));
        let mut socket_writer = FrameWriter::new(BufWriter::new(write_half));

        // Read RelayNotify
        let notify_frame = socket_reader
            .read()
            .await
            .map_err(|e| RelaySwitchError::Cbor(format!("new master {}: {}", master_idx, e)))?
            .ok_or_else(|| {
                RelaySwitchError::Protocol(format!(
                    "new master {}: closed before RelayNotify",
                    master_idx
                ))
            })?;

        if notify_frame.frame_type != FrameType::RelayNotify {
            return Err(RelaySwitchError::Protocol(format!(
                "new master {}: expected RelayNotify, got {:?}",
                master_idx, notify_frame.frame_type
            )));
        }

        let mut opening =
            Opening::read(&notify_frame).map_err(|e| notify_refused(&format!("new master {master_idx}"), e))?;

        // The current policy goes first, before the identity probe or
        // anything routed. `set_policy` holds the add-master lock this call
        // holds, so a change cannot fall between this send and the slot
        // joining the list it broadcasts to.
        let policy = self.policy();
        socket_writer.write(&Frame::policy(&policy)).await.map_err(|e| {
            RelaySwitchError::Protocol(format!("new master {}: sending the policy failed: {}", master_idx, e))
        })?;

        let mut seq_assigner = SeqAssigner::new();

        // End-to-end identity verification: a cartridge of the host answers a
        // call made through the relay. The host starts the cartridge for it,
        // so each check has a limit ([`IDENTITY_PROBE_TIMEOUT`]), and one that
        // does not pass leaves the host to the next. A host that is not ready
        // joins all the same, unhealthy, with why: its `installed_cartridges`
        // carry what a person is to be shown.
        let check_started_at = std::time::Instant::now();
        let identity_failure = opening
            .check_host(&mut socket_reader, &mut socket_writer, &mut seq_assigner, &self.xid_counter)
            .await
            .err()
            .map(|why| format!("new master {master_idx}: {why} (after {} ms)", check_started_at.elapsed().as_millis()));

        // Spawn reader task, on this connection's own retirement mark: a
        // reattached slot starts a connection that is not retired.
        let retirement = MasterRetirement::default();
        let reader_handle =
            spawn_master_reader(master_idx, socket_reader, self.frame_tx.clone(), retirement.clone());

        let caps = opening.payload.cap_urns();
        let cap_count = caps.len();
        let healthy_at_register = identity_failure.is_none();

        // Commit the connection state into the slot.
        //
        // Append branch: push a brand-new MasterConnection at the
        // index reserved earlier. Under the add_master mutex this
        // is race-free — `master_idx` equals `masters.len()` at
        // the moment of push, so the index the reader closure
        // captured matches the slot it ends up in.
        //
        // Reattach branch: overwrite the existing dead slot's
        // fields in place. The slot index, the id, and the routing
        // entries keyed by either are preserved. The previous
        // reader handle is aborted defensively — by the time
        // reattach happens the old reader has already exited on
        // EOF, but abort is idempotent and rules out any race with
        // a still-running zombie task that happens to have
        // outlived the socket close.
        match existing_slot {
            None => {
                // Append branch. Take the Vec write lock briefly to
                // push a fully-constructed `MasterConnection`. The
                // captured `master_idx` MUST equal the new length;
                // if not, a concurrent appender bypassed
                // `add_master_lock`, which is a protocol violation
                // we surface loudly. The hot dispatch path's
                // `masters.read()` is blocked only for the duration
                // of the push.
                let mut masters = self.masters.write().await;
                if masters.len() != master_idx {
                    return Err(RelaySwitchError::Protocol(format!(
                        "add_master: append-index race for id '{}': reserved {} but masters.len() is now {} \
                         (a concurrent caller bypassed add_master_lock — this is a protocol violation)",
                        id, master_idx, masters.len()
                    )));
                }
                masters.push(MasterConnection {
                    id: id.clone(),
                    socket_writer: Mutex::new(socket_writer),
                    seq_assigner: Mutex::new(seq_assigner),
                    manifest: RwLock::new(opening.manifest),
                    limits: RwLock::new(opening.limits),
                    caps: RwLock::new(caps),
                    declared_caps: RwLock::new(opening.declared),
                    failed_checks: Mutex::new(opening.failed),
                    installed_cartridges: RwLock::new(opening.payload.installed_cartridges),
                    host_protocol_stats: RwLock::new(opening.payload.host_protocol_stats),
                    healthy: AtomicBool::new(healthy_at_register),
                    probe_pending: AtomicBool::new(false),
                    host_said: std::sync::Mutex::new(HostSaid::Nothing),
                    reader_handle: Mutex::new(Some(reader_handle)),
                    connected_at: std::sync::Mutex::new(Instant::now()),
                    last_error: RwLock::new(identity_failure.clone()),
                    retirement: std::sync::Mutex::new(retirement),
                });
            }
            Some(slot_idx) => {
                // Reattach branch. Take only a read lock on the Vec
                // (the slot's index doesn't change; only its
                // interior fields do, and every field is interior-
                // mutable). The hot dispatch path can keep dispatching
                // throughout. The previous reader handle is aborted
                // defensively — by the time reattach runs the dead
                // master's reader has already exited on EOF, but
                // abort is idempotent and rules out any race with a
                // still-running zombie task that happens to have
                // outlived the socket close.
                let masters = self.masters.read().await;
                let slot: &MasterConnection = &masters[slot_idx];
                if slot.id != id {
                    return Err(RelaySwitchError::Protocol(format!(
                        "add_master: reattach-id mismatch at index {}: expected '{}' but found '{}' \
                         (masters Vec was reordered concurrently — this is a protocol violation)",
                        slot_idx, id, slot.id
                    )));
                }
                *slot.socket_writer.lock().await = socket_writer;
                *slot.seq_assigner.lock().await = seq_assigner;
                *slot.manifest.write().await = opening.manifest;
                *slot.limits.write().await = opening.limits;
                *slot.caps.write().await = caps;
                *slot.declared_caps.write().await = opening.declared;
                *slot.failed_checks.lock().await = opening.failed;
                *slot.installed_cartridges.write().await = opening.payload.installed_cartridges;
                *slot.host_protocol_stats.write().await = opening.payload.host_protocol_stats;
                slot.healthy.store(healthy_at_register, Ordering::SeqCst);
                slot.probe_pending.store(false, Ordering::SeqCst);
                *slot.host_said.lock().expect("host_said is never poisoned") = HostSaid::Nothing;
                *slot.last_error.write().await = identity_failure.clone();
                *slot.retirement.lock().expect("retirement mutex poisoned") = retirement;
                {
                    let mut handle_slot = slot.reader_handle.lock().await;
                    if let Some(prev) = handle_slot.take() {
                        prev.abort();
                    }
                    *handle_slot = Some(reader_handle);
                }
                *slot
                    .connected_at
                    .lock()
                    .expect("connected_at mutex poisoned") = Instant::now();
            }
        }

        let inventory = {
            let masters = self.masters.read().await;
            let inventory = masters[master_idx]
                .installed_cartridges
                .read()
                .await
                .clone();
            inventory
        };
        self.configure_master_admission(master_idx, &inventory)?;

        // Rebuild tables
        self.rebuild_cap_table().await;
        self.rebuild_capabilities().await;
        self.rebuild_limits().await;

        if healthy_at_register {
            info!(
                master_idx = master_idx,
                cap_count = cap_count,
                appending = existing_slot.is_none(),
                "[RelaySwitch] Master connected successfully"
            );
        } else {
            tracing::error!(
                master_idx = master_idx,
                cap_count = cap_count,
                error = %identity_failure.as_deref().unwrap_or(""),
                "[RelaySwitch] Master registered as UNHEALTHY (identity probe failed) — installed_cartridges remain in inventory but the master is not in the routing table"
            );
        }

        Ok(master_idx)
    }

    /// Send a frame to the appropriate master (engine → cartridge direction).
    ///
    /// REQ frames: Assigned XID if absent, routed by cap URN.
    /// Continuation frames: Routed by (XID, RID) pair.
    /// Send a frame to the appropriate master.
    ///
    /// `preferred_cap`: when `Some`, uses `is_dispatchable` routing and prefers
    /// the master whose registered cap is equivalent to this URN.
    /// When `None`, uses standard `is_dispatchable` + closest-specificity routing.
    pub async fn send_to_master(
        &self,
        mut frame: Frame,
        preferred_cap: Option<&str>,
    ) -> Result<(), RelaySwitchError> {
        match frame.frame_type {
            FrameType::Req => {
                let cap_urn = frame.cap.clone().ok_or_else(|| {
                    RelaySwitchError::Protocol("REQ frame missing cap URN".to_string())
                })?;
                let cap_urn = &cap_urn;

                // The switch alone names the cartridge a call goes to. A
                // caller addresses one through
                // `register_external_request_for_cartridge`, never in the
                // REQ it gives.
                if frame
                    .meta
                    .as_ref()
                    .is_some_and(|meta| meta.contains_key(TARGET_CARTRIDGE_META))
                {
                    return Err(RelaySwitchError::Protocol(format!(
                        "REQ for '{cap_urn}' names its cartridge ('{TARGET_CARTRIDGE_META}'): the switch \
                         addresses every call itself; address a cartridge with \
                         register_external_request_for_cartridge"
                    )));
                }

                // A REQ arriving WITH an XID is the pre-registered path:
                // the caller obtained the XID (and its response channel) from
                // `register_external_request*` and is now sending the frames
                // itself. The request is already in the table — registering
                // again would violate L7's register-once. It goes where its
                // registration routed it (the registration's dispatch
                // decision is authoritative). An XID-stamped REQ with no
                // registration is a caller bug and fails hard.
                if let Some(existing_xid) = frame.routing_id.clone() {
                    let key = (existing_xid, frame.id.clone());
                    if self.requests.read().await.get(&key).is_none() {
                        return Err(RelaySwitchError::Protocol(format!(
                            "REQ ({}, {}) carries an XID but was never registered — \
                             obtain the XID from register_external_request (L7)",
                            key.0, key.1
                        )));
                    }
                    self.write_initial_request(&key, &mut frame).await?;
                    return Ok(());
                }

                // No XID: first arrival at the RelaySwitch — route, admit,
                // assign and register (origin None = external caller via
                // send_to_master, no response channel; responses return via
                // read_from_masters), then forward (L7).
                let route = self
                    .find_route_for_cap(&request_cap(cap_urn)?, preferred(preferred_cap)?.as_ref())
                    .await
                    .ok_or_else(|| RelaySwitchError::NoHandler(cap_urn.clone()))?;
                let xid = MessageId::Uint(self.xid_counter.fetch_add(1, Ordering::SeqCst) + 1);
                frame.routing_id = Some(xid.clone());
                let key = (xid, frame.id.clone());
                let permit = self.acquire_cap_admission(&route).await?;

                let initial_credit = self.master_initial_credit(route.master_idx).await;
                self.requests
                    .write()
                    .await
                    .register(
                        key.clone(),
                        RequestState::new(
                            RoutingEntry {
                                source_master_idx: None,
                                destination_master_idx: route.master_idx,
                                destination_cartridge: route.cartridge,
                            },
                            None,
                            None,
                            false,
                            initial_credit,
                        )
                        .with_cap_urn(frame.cap.clone())
                        .with_admission_permit(permit),
                    )
                    .map_err(RelaySwitchError::Protocol)?;

                // Forward to destination with XID
                self.write_initial_request(&key, &mut frame).await?;
                Ok(())
            }

            FrameType::StreamStart
            | FrameType::Chunk
            | FrameType::StreamEnd
            | FrameType::End
            | FrameType::Err
            | FrameType::Cancel
            | FrameType::CloseStream
            | FrameType::Credit => {
                // Continuation/control frames from engine: look up XID from
                // RID if missing, resolve the destination, and RECORD the
                // outbound frame in the request's flow ledger — one table
                // write. Engine-originated grants and chunks are half of
                // every stream's credit arithmetic; skipping them made the
                // snapshot ledger read healthy streams as deep-negative.
                // Unknown RID is a hard error back to the caller: the engine
                // is a direct API client and must observe that the request no
                // longer exists (already terminated) so it stops sending.
                let (dest_idx, xid) = {
                    let mut requests = self.requests.write().await;
                    let xid = match frame.routing_id.clone() {
                        Some(xid) => xid,
                        None => requests
                            .xid_for_rid(&frame.id)
                            .ok_or_else(|| RelaySwitchError::UnknownRequest(frame.id.clone()))?,
                    };
                    let key = (xid.clone(), frame.id.clone());
                    let dest_idx = requests
                        .get(&key)
                        .map(|entry| entry.routing.destination_master_idx)
                        .ok_or_else(|| RelaySwitchError::UnknownRequest(frame.id.clone()))?;
                    requests.record_frame(&key, FrameDirection::Outbound, &frame);
                    (dest_idx, xid)
                };
                frame.routing_id = Some(xid);

                // Forward to destination
                self.write_to_master_idx(dest_idx, &mut frame).await?;

                Ok(())
            }

            _ => Err(RelaySwitchError::Protocol(format!(
                "Unexpected frame type from engine: {:?}",
                frame.frame_type
            ))),
        }
    }

    /// Read the next frame from any master (cartridge → engine direction).
    ///
    /// Awaits until a frame is available from any master. Returns Ok(None) when all masters have closed.
    /// Peer requests (cartridge → cartridge) are handled internally and not returned.
    pub async fn read_from_masters(&self) -> Result<Option<Frame>, RelaySwitchError> {
        loop {
            // Hold lock through handle_inbound — see read_from_masters_timeout comment.
            let mut rx = self.frame_rx.lock().await;
            let Some(item) = rx.recv().await else {
                return Ok(None);
            };
            let handled = self.handle_inbound(item).await;
            drop(rx);
            if let Some(frame) = handled? {
                return Ok(Some(frame));
            }
        }
    }

    /// Process one pending frame from any master, non-blocking.
    ///
    /// Returns Ok(Some(frame)) if a frame was processed and should be returned to caller.
    /// Returns Ok(None) if no frame was available or the frame was handled internally.
    /// Use this in tokio::select! loops for concurrent frame processing.
    pub async fn pump_one(&self) -> Result<Option<Frame>, RelaySwitchError> {
        // Hold lock through handle_inbound — see read_from_masters_timeout comment.
        let mut rx = self.frame_rx.lock().await;
        match rx.try_recv() {
            Ok(item) => {
                let handled = self.handle_inbound(item).await;
                drop(rx);
                handled
            }
            // No frames available
            Err(mpsc::error::TryRecvError::Empty) => Ok(None),
            // All reader tasks have exited
            Err(mpsc::error::TryRecvError::Disconnected) => Err(RelaySwitchError::Protocol(
                "All masters disconnected".to_string(),
            )),
        }
    }

    /// Wait for the next frame from any master with timeout.
    ///
    /// Returns Ok(Some(frame)) if a frame arrives, Ok(None) on timeout, Err on error.
    pub async fn read_from_masters_timeout(
        &self,
        timeout: std::time::Duration,
    ) -> Result<Option<Frame>, RelaySwitchError> {
        self.next_master_frame(Some(tokio::time::Instant::now() + timeout), None).await
    }

    /// Wait for the next frame from any master until `stopped` says to stop.
    ///
    /// Returns Ok(Some(frame)) if a frame arrives, Ok(None) once `stopped`
    /// is set (or its sender is gone), Err on error. A stop is seen at once
    /// while the reader waits, for the receive lock or for a frame, and
    /// never while a frame is being routed: one dequeued is always handled.
    pub async fn read_from_masters_until(
        &self,
        stopped: &tokio::sync::watch::Receiver<bool>,
    ) -> Result<Option<Frame>, RelaySwitchError> {
        self.next_master_frame(None, Some(stopped)).await
    }

    /// The next frame from any master, read until `deadline` passes or
    /// `stopped` says to stop, whichever is given.
    async fn next_master_frame(
        &self,
        deadline: Option<tokio::time::Instant>,
        stopped: Option<&tokio::sync::watch::Receiver<bool>>,
    ) -> Result<Option<Frame>, RelaySwitchError> {
        let mut stopped = stopped.cloned();
        loop {
            if deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline) {
                return Ok(None); // Timeout
            }

            // Receive and process under the same lock. Multiple pump tasks
            // call this method concurrently — the lock ensures that a REQ's
            // routing table writes (request registration) complete
            // before the next frame is dequeued. Without this, a continuation
            // frame can be dequeued by a second pump before the first pump
            // finishes inserting the REQ's routing entries. Waiting for the
            // lock and for a frame are both given up on a stop: neither has
            // taken a frame yet.
            let mut rx = tokio::select! {
                biased;
                _ = stop_asked(&mut stopped) => return Ok(None),
                rx = self.frame_rx.lock() => rx,
            };
            let received = tokio::select! {
                biased;
                _ = stop_asked(&mut stopped) => return Ok(None),
                received = async {
                    match deadline {
                        Some(deadline) => tokio::time::timeout_at(deadline, rx.recv()).await.ok(),
                        None => Some(rx.recv().await),
                    }
                } => received,
            };
            let item = match received {
                Some(Some(item)) => item,
                Some(None) => {
                    drop(rx);
                    return Err(RelaySwitchError::Protocol(
                        "All masters disconnected".to_string(),
                    ));
                }
                None => {
                    drop(rx);
                    return Ok(None); // Timeout
                }
            };
            // Process the item while still holding the lock — this serializes
            // handle_master_frame so routing table mutations from a REQ are
            // visible before the next recv can return its continuation frames.
            let handled = self.handle_inbound(item).await;
            drop(rx);
            if let Some(frame) = handled? {
                return Ok(Some(frame));
            }
        }
    }

    /// One item of the inbound stream: a master's frame, its connection's
    /// end, or the end of bringing a held request's provider. Called with
    /// the receive lock held, so items are handled one at a time, in order.
    async fn handle_inbound(&self, item: Inbound) -> Result<Option<Frame>, RelaySwitchError> {
        match item {
            Inbound::Frame(master_idx, Ok(frame)) => self.handle_master_frame(master_idx, frame).await,
            Inbound::Frame(master_idx, Err(_e)) => {
                self.handle_master_death(master_idx).await?;
                Ok(None)
            }
            Inbound::Settled(rid, settlement) => {
                self.release_held_request(&rid, settlement).await?;
                Ok(None)
            }
        }
    }

    // =========================================================================
    // FRAME OUTPUT (all writes to masters go through this)
    // =========================================================================

    /// Low-level frame write that assigns seq and writes to the master transport.
    /// This helper does not perform master retirement on failure.
    async fn write_to_master_idx_raw(
        &self,
        master_idx: usize,
        frame: &mut Frame,
    ) -> Result<(), CborError> {
        let masters = self.masters.read().await;
        // A destination that no longer exists (master detached between route
        // resolution and delivery) is a DELIVERY failure, never a panic — a
        // routed frame must not be able to crash the switch.
        let Some(master) = masters.get(master_idx) else {
            return Err(CborError::Io(std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                format!(
                    "master {master_idx} is not attached (of {}) — destination detached before delivery",
                    masters.len()
                ),
            )));
        };

        // Lock seq_assigner and socket_writer separately to minimize lock contention
        {
            let mut seq = master.seq_assigner.lock().await;
            seq.assign(frame);
        }

        let write_result = {
            let mut writer = master.socket_writer.lock().await;
            writer.write(frame).await
        };

        if frame.frame_type.is_terminal() {
            let mut seq = master.seq_assigner.lock().await;
            seq.remove(&FlowKey::from_frame(frame));
        }

        write_result
    }

    /// Write a frame to a master, assigning seq via the per-master SeqAssigner.
    /// Cleans up seq tracking on terminal frames (END/ERR).
    async fn write_to_master_idx(
        &self,
        master_idx: usize,
        frame: &mut Frame,
    ) -> Result<(), CborError> {
        let write_result = self.write_to_master_idx_raw(master_idx, frame).await;

        match write_result {
            Ok(()) => Ok(()),
            Err(error) => {
                let reason = format!("Write to master {} failed: {}", master_idx, error);
                if let Err(cleanup_error) = self
                    .handle_master_death_with_reason(master_idx, &reason)
                    .await
                {
                    tracing::error!(
                        master_idx = master_idx,
                        write_error = %error,
                        cleanup_error = %cleanup_error,
                        "[RelaySwitch] Failed to retire dead master after write failure"
                    );
                }
                Err(error)
            }
        }
    }

    // =========================================================================
    // INTERNAL ROUTING
    // =========================================================================

    /// The master of the cartridge a cap's call is routed to
    /// ([`Self::find_route_for_cap`]), or `None` when nothing serves it.
    async fn find_master_for_cap(
        &self,
        request: &crate::CapUrn,
        preferred: Option<&crate::CapUrn>,
    ) -> Option<usize> {
        self.find_route_for_cap(request, preferred)
            .await
            .map(|route| route.master_idx)
    }

    /// The cartridge a call for `cap_urn` is routed to, among every cap of
    /// every attached cartridge of every healthy master, in the order they
    /// were attached (docs 14.2, Choosing the host). The switch chooses a
    /// cartridge, not a host: two cartridges serving one cap are two entries,
    /// whichever masters hold them, and neither refuses the call.
    ///
    /// The router's choice is the proved one (`CapUrn::select_route`): among
    /// the caps that serve the request, the first attached that is
    /// equivalent to `preferred` when the caller names one and one is there;
    /// otherwise the one `CapUrn::select` chooses: equivalent first, then more
    /// specific, then more generic, and of equals the first attached.
    ///
    /// `None` when nothing serves the call. A route names the master and the
    /// cartridge, so one identity attached on two masters is addressed apart;
    /// two artifacts of one identity on one host are refused by that host
    /// when they attach and are never in the table.
    async fn find_route_for_cap(
        &self,
        request: &crate::CapUrn,
        preferred: Option<&crate::CapUrn>,
    ) -> Option<Route> {
        let cap_table = self.cap_table.read().await;
        let caps: Vec<crate::CapUrn> = cap_table.iter().map(|entry| entry.cap.clone()).collect();
        let chosen = &cap_table[crate::CapUrn::select_route(&caps, request, preferred)?];
        Some(Route {
            master_idx: chosen.master_idx,
            cap: chosen.cap.to_string(),
            cartridge: chosen.cartridge.clone(),
        })
    }

    /// Bring a provider for the peer requests no master serves, holding each
    /// while it does, within `bound` (14.2 §Peer requests no master serves).
    /// Set once, before the switch routes anything that may need it; a second
    /// provider is refused.
    pub fn set_peer_provider(
        self: &Arc<Self>,
        provider: Arc<dyn PeerProvider>,
        bound: PeerHoldBound,
    ) -> Result<(), RelaySwitchError> {
        self.peer_providing
            .set(PeerProviding {
                provider,
                switch: Arc::downgrade(self),
                holds: std::sync::Mutex::new(Holds::new(bound)),
            })
            .map_err(|_| {
                RelaySwitchError::Protocol(
                    "this switch already has a peer provider".to_string(),
                )
            })
    }

    /// Show `watcher` the peer calls this switch routes from now on. Set once;
    /// a second watcher is refused.
    pub fn set_peer_watcher(&self, watcher: Arc<dyn PeerWatcher>) -> Result<(), RelaySwitchError> {
        self.peer_watcher
            .set(watcher)
            .map_err(|_| RelaySwitchError::Protocol("this switch already has a peer watcher".to_string()))
    }

    /// Hold peer REQ `frame` and start bringing the provider of its cap. The
    /// end of bringing it arrives on the inbound stream
    /// ([`Inbound::Settled`]), in order with every frame the caller sends.
    async fn hold_peer_request(
        &self,
        providing: &PeerProviding,
        source_idx: usize,
        frame: Frame,
        request: crate::CapUrn,
    ) -> Result<Option<Frame>, RelaySwitchError> {
        let rid = frame.id.clone();
        let cap_urn = frame.cap.clone().expect("a REQ names its cap");
        let held = providing
            .holds
            .lock()
            .expect("peer holds mutex poisoned")
            .hold(source_idx, frame);
        if let Err(mut err) = held {
            warn!(cap = %cap_urn, rid = ?rid, "[RelaySwitch] peer REQ is more than a hold keeps — refused");
            let _ = self.write_to_master_idx_raw(source_idx, &mut err).await;
            return Ok(None);
        }
        info!(
            cap = %cap_urn, rid = ?rid, from_master = source_idx,
            "[RelaySwitch] no master serves the peer REQ — held while its provider is brought"
        );
        let deadline = providing
            .holds
            .lock()
            .expect("peer holds mutex poisoned")
            .bound()
            .deadline;
        let provider = providing.provider.clone();
        let switch = providing.switch.clone();
        let tx = self.frame_tx.clone();
        tokio::spawn(async move {
            let settlement = bring_provider(provider, switch, &cap_urn, &request, deadline).await;
            // A closed stream is a switch that is gone: nobody is left to answer.
            let _ = tx.send(Inbound::Settled(rid, settlement));
        });
        Ok(None)
    }

    /// A frame from master `source_idx` for one of the requests it made that
    /// is held: kept, or the end of the request. `Err(frame)` when the frame
    /// is not for a held request.
    async fn arrive_for_held_request(
        &self,
        source_idx: usize,
        frame: Frame,
    ) -> Result<Result<(), Frame>, RelaySwitchError> {
        let Some(providing) = self.peer_providing.get() else {
            return Ok(Err(frame));
        };
        let arrived = {
            let mut holds = providing.holds.lock().expect("peer holds mutex poisoned");
            if !holds.is_held(source_idx, &frame.id) {
                return Ok(Err(frame));
            }
            holds.arrive(frame)
        };
        match arrived {
            Arrived::Kept => {}
            Arrived::Overflowed(request, refusal) => {
                // The caller is answered with an ERR saying why, which is how
                // the failure reaches a person; this is the switch's own
                // account of it, a diagnostic.
                info!(
                    cap = %request.cap_urn, kept = request.frames.len(),
                    "[RelaySwitch] held peer request sent more than its hold keeps — ended"
                );
                let rid = request.frames[0].id.clone();
                let mut err = refusal.err_frame(&rid, &request.xid);
                let _ = self.write_to_master_idx_raw(source_idx, &mut err).await;
            }
            Arrived::Cancelled(request, mut err) => {
                info!(cap = %request.cap_urn, "[RelaySwitch] held peer request cancelled by its caller");
                let _ = self.write_to_master_idx_raw(source_idx, &mut err).await;
            }
        }
        Ok(Ok(()))
    }

    /// Bringing held request `rid`'s provider ended: replay its frames, in
    /// the order they came, or answer its caller with why not.
    async fn release_held_request(
        &self,
        rid: &MessageId,
        settlement: Settlement,
    ) -> Result<(), RelaySwitchError> {
        let providing = self
            .peer_providing
            .get()
            .expect("only a switch with a peer provider holds requests");
        let released = providing
            .holds
            .lock()
            .expect("peer holds mutex poisoned")
            .settle(rid, settlement);
        match released {
            // Cancelled, overflowed, or its caller's master died meanwhile.
            None => Ok(()),
            Some(Released::Fail(request, mut err)) => {
                // The caller is answered with an ERR saying why, which is how
                // the failure reaches a person; this is the switch's own
                // account of it, a diagnostic.
                info!(cap = %request.cap_urn, "[RelaySwitch] held peer request's provider was not brought — ended");
                let _ = self.write_to_master_idx_raw(request.source_idx, &mut err).await;
                Ok(())
            }
            Some(Released::Replay(request)) => {
                info!(cap = %request.cap_urn, frames = request.frames.len(), "[RelaySwitch] held peer request replayed");
                let source_idx = request.source_idx;
                let mut frames = request.frames.into_iter();
                let req = frames.next().expect("a held request holds its REQ first");
                self.route_peer_request(source_idx, req, true).await?;
                for frame in frames {
                    // A peer request's own frames are routed internally; none
                    // is ever handed to the engine.
                    self.handle_master_frame(source_idx, frame).await?;
                }
                Ok(())
            }
        }
    }

    /// Route peer REQ `frame` from master `source_idx`, already given its
    /// routing id: to the master that serves its cap; or, when none does, held
    /// while the switch's [`PeerProvider`] brings one, or refused with
    /// NO_HANDLER — as the model decides (`formal/CapDAG/Bifaci/Hold.lean`).
    /// `replayed` is a REQ that was held before: it is never held again.
    ///
    /// No router admission permit is taken: a parent holding one while it waits
    /// for this child could deadlock its chain; the provider's own pools queue
    /// the request (17.2).
    async fn route_peer_request(
        &self,
        source_idx: usize,
        mut frame: Frame,
        replayed: bool,
    ) -> Result<Option<Frame>, RelaySwitchError> {
        let cap_urn = frame.cap.clone().ok_or_else(|| {
            RelaySwitchError::Protocol("REQ frame missing cap URN".to_string())
        })?;
        let cap_urn = &cap_urn;
        let xid = frame
            .routing_id
            .clone()
            .expect("a peer REQ is given its routing id before it is routed");

        // A cap that is no cap URN is a malformed request, answered as one:
        // never "no handler", and never held for a provider.
        let request = match request_cap(cap_urn) {
            Ok(request) => request,
            Err(invalid) => {
                tracing::warn!(
                    "[RelaySwitch] INVALID_REQUEST for peer REQ rid={:?} from_master={}: {invalid}",
                    frame.id, source_idx
                );
                let mut err_frame = Frame::err(
                    frame.id.clone(),
                    crate::EngineCode::InvalidRequest.as_str(),
                    crate::failure::AttributionClass::Internal,
                    &invalid.to_string(),
                    None,
                );
                err_frame.routing_id = Some(xid.clone());
                let _ = self
                    .write_to_master_idx_raw(source_idx, &mut err_frame)
                    .await;
                return Ok(None);
            }
        };

        // The cartridge that serves it (no preference for peer requests).
        let route = self.find_route_for_cap(&request, None).await;
        if route.is_none() {
            if let Some(providing) = self.peer_providing.get() {
                if crate::bifaci::peer_hold::holds(true, replayed) {
                    return self.hold_peer_request(providing, source_idx, frame, request).await;
                }
            }
            // No handler registered for this cap. Rather than returning
            // Err(NoHandler) — which the pump logs and discards, leaving
            // the caller hanging until the 120s activity timeout — send
            // an ERR frame immediately back to the source master so the
            // peer call fails fast with a clear error. Stamp the
            // synthetic XID assigned above so the receiving cartridge
            // host runtime accepts it (path-C invariant).
            tracing::warn!(
                "[RelaySwitch] NO_HANDLER for peer REQ cap='{}' rid={:?} from_master={} — sending ERR to caller",
                cap_urn, frame.id, source_idx
            );
            // No master serving this cap is a deployment/manifest
            // mismatch — Environment (docs/failure-taxonomy.md).
            let mut err_frame = Frame::err(
                frame.id.clone(),
                crate::EngineCode::NoHandler.as_str(),
                crate::failure::AttributionClass::Environment,
                &if replayed {
                    format!(
                        "No handler found for cap: {cap_urn} — its provider was brought, \
                         and no master serves it even so"
                    )
                } else {
                    format!("No handler found for cap: {}", cap_urn)
                },
                None,
            );
            err_frame.routing_id = Some(xid.clone());
            let _ = self
                .write_to_master_idx_raw(source_idx, &mut err_frame)
                .await;
            return Ok(None);
        }
        let route = route.expect("a route that is none returned above");
        let dest_idx = route.master_idx;

        let rid = frame.id.clone();
        let key = (xid.clone(), rid.clone());

        // Register the peer request and link it under its parent for
        // the cancel cascade — one table write guard (L7). The ledger
        // seed is read BEFORE taking the guard (it awaits the master
        // table's own lock).
        let initial_credit = self.master_initial_credit(dest_idx).await;
        {
            let mut requests = self.requests.write().await;
            requests
                .register(
                    key.clone(),
                    RequestState::new(
                        RoutingEntry {
                            source_master_idx: Some(source_idx),
                            destination_master_idx: dest_idx,
                            destination_cartridge: route.cartridge,
                        },
                        Some(source_idx),
                        None,
                        true,
                        initial_credit,
                    )
                    .with_cap_urn(frame.cap.clone()),
                )
                .map_err(RelaySwitchError::Protocol)?;

            // Track parent→child for cancel cascade
            if let Some(parent_rid) = frame
                .meta
                .as_ref()
                .and_then(|m| m.get("parent_rid"))
                .and_then(|v| match v {
                    ciborium::Value::Bytes(bytes) if bytes.len() == 16 => {
                        let mut arr = [0u8; 16];
                        arr.copy_from_slice(bytes);
                        Some(MessageId::Uuid(arr))
                    }
                    ciborium::Value::Integer(i) => {
                        let n: i128 = (*i).into();
                        Some(MessageId::Uint(n as u64))
                    }
                    _ => None,
                })
            {
                // Find parent's XID from its RID
                if let Some(parent_xid) = requests.xid_for_rid(&parent_rid) {
                    let parent_key = (parent_xid, parent_rid);
                    requests.link_child(&parent_key, key.clone());
                }
            }
        }

        if let Some(watcher) = self.peer_watcher.get() {
            watcher.asked(&key, &frame);
        }

        // Forward to destination with XID
        self.write_initial_request(&key, &mut frame).await?;

        // Do NOT return to engine (internal routing)
        Ok(None)
    }

    /// Handle a frame arriving from a master (cartridge → engine direction).
    ///
    /// Returns Some(frame) if the frame should be forwarded to the engine.
    /// Returns None if the frame was handled internally (peer request).
    async fn handle_master_frame(
        &self,
        source_idx: usize,
        mut frame: Frame,
    ) -> Result<Option<Frame>, RelaySwitchError> {
        // A frame a cartridge sends for its own peer request that is held
        // (its argument streams, its grants, its cancel) is the hold's: kept
        // to be replayed after the REQ, or the request's end.
        let for_own_request = match frame.frame_type {
            FrameType::StreamStart
            | FrameType::Chunk
            | FrameType::StreamEnd
            | FrameType::End
            | FrameType::Err
            | FrameType::Log
            | FrameType::Credit => frame.routing_id.is_none(),
            FrameType::Cancel | FrameType::CloseStream => true,
            _ => false,
        };
        if for_own_request {
            match self.arrive_for_held_request(source_idx, frame).await? {
                Ok(()) => return Ok(None),
                Err(not_held) => frame = not_held,
            }
        }
        match frame.frame_type {
            FrameType::Req => {
                if frame.cap.is_none() {
                    return Err(RelaySwitchError::Protocol("REQ frame missing cap URN".to_string()));
                }

                // Validate XID-absence and assign XID FIRST, before any
                // dispatch-failure paths: every frame the switch emits
                // toward a master must carry an XID (the host_runtime's
                // path-C invariant), including the synthetic ERR we may
                // produce below for unhandled caps. Doing the assign
                // up-front means the failure-path ERR can carry the same
                // XID as the (failed) request would have, satisfying that
                // invariant uniformly.
                if frame.routing_id.is_some() {
                    return Err(RelaySwitchError::Protocol(
                        "REQ from cartridge should not have XID".to_string(),
                    ));
                }
                let xid = MessageId::Uint(self.xid_counter.fetch_add(1, Ordering::SeqCst) + 1);
                frame.routing_id = Some(xid);

                self.route_peer_request(source_idx, frame, false).await
            }

            FrameType::StreamStart
            | FrameType::Chunk
            | FrameType::StreamEnd
            | FrameType::End
            | FrameType::Err
            | FrameType::Log
            | FrameType::Credit => {
                // Branch based on XID presence to distinguish request vs response direction
                if frame.routing_id.is_some() {
                    // ========================================
                    // HAS XID = RESPONSE CONTINUATION
                    // ========================================
                    // Frame already has XID, so it's a response flowing back to origin
                    let xid = frame.routing_id.clone().unwrap();
                    let rid = frame.id.clone();
                    let key = (xid.clone(), rid.clone());

                    let is_terminal =
                        frame.frame_type.is_terminal();

                    /// Where a response frame must go next.
                    enum RouteBack {
                        External(Option<mpsc::UnboundedSender<Frame>>),
                        Master(usize),
                    }

                    // One table guard: record flow stats, resolve the return
                    // path, and — on terminal — remove the whole entry
                    // atomically (L7). The terminal is forwarded using the
                    // state `terminate` hands back, so routing state release
                    // and terminal delivery cannot disagree (L6). A frame for
                    // a released key is a counted no_route drop, never a
                    // protocol error and never silent (L8).
                    let (route, cap_for_log) = {
                        let mut requests = self.requests.write().await;
                        requests.record_frame(&key, FrameDirection::Inbound, &frame);
                        if is_terminal {
                            let kind = TerminalKind::of_frame(frame.frame_type)
                                .expect("a terminal frame is an END or an ERR");
                            let ended = match kind {
                                TerminalKind::Err => requests.terminate_failed(&key, &frame),
                                kind => requests.terminate(&key, kind),
                            };
                            match ended {
                                Some(state) => {
                                    let route = match state.origin {
                                        None => RouteBack::External(state.external_channel),
                                        Some(idx) => RouteBack::Master(idx),
                                    };
                                    (route, state.cap_urn)
                                }
                                None => {
                                    // Classify by the terminated ring: a frame
                                    // for a request that JUST terminated is the
                                    // ordinary teardown race — a benign
                                    // straggler, not a drop; only a RID the
                                    // table never knew is a routing anomaly
                                    // (`no_route`).
                                    self.account_unrouted_frame(
                                        requests.recently_terminated_rid(&rid),
                                        &frame,
                                        "duplicate terminal for released request",
                                    );
                                    return Ok(None);
                                }
                            }
                        } else {
                            match requests.get(&key) {
                                Some(state) => {
                                    let route = match state.origin {
                                        None => RouteBack::External(state.external_channel.clone()),
                                        Some(idx) => RouteBack::Master(idx),
                                    };
                                    (route, state.cap_urn.clone())
                                }
                                None => {
                                    self.account_unrouted_frame(
                                        requests.recently_terminated_rid(&rid),
                                        &frame,
                                        "response frame with no routing state",
                                    );
                                    return Ok(None);
                                }
                            }
                        }
                    };

                    match route {
                        RouteBack::External(Some(tx)) => {
                            // Send to external response channel (keep XID)
                            if tx.send(frame.clone()).is_err() {
                                let total = self.drops.record(
                                    crate::bifaci::frame::DropReason::ChannelClosed,
                                    frame.frame_type,
                                );
                                tracing::warn!(
                                    rid = ?rid,
                                    cap = cap_for_log.as_deref().unwrap_or("?"),
                                    ftype = ?frame.frame_type,
                                    channel_closed_total = total,
                                    "[RelaySwitch] response channel receiver gone (channel_closed)"
                                );
                                // A dead consumer on a LIVE request means the
                                // caller abandoned it (dropped/timed-out
                                // future). Nobody can ever read this response —
                                // cancel upstream so the cartridge stops
                                // producing for a dead channel, instead of
                                // letting the request run to completion and
                                // counting a drop for every remaining frame
                                // (TEST7093). Terminal frames need no cancel:
                                // the entry is already terminated.
                                if !is_terminal {
                                    self.cancel_request(
                                        &rid,
                                        &CancelReason::host(
                                            crate::failure::AttributionClass::Internal,
                                            "response channel receiver gone: the caller abandoned the request",
                                            false,
                                        ),
                                    )
                                    .await;
                                }
                            }
                            Ok(None)
                        }
                        RouteBack::External(None) => {
                            // No response channel (sent via send_to_master, not
                            // execute_cap). Strip XID and return to caller.
                            frame.routing_id = None;
                            Ok(Some(frame))
                        }
                        RouteBack::Master(master_idx) => {
                            if let Some(watcher) = self.peer_watcher.get() {
                                watcher.answered(&key, &frame);
                            }
                            // Route back to source master — KEEP XID.
                            self.write_to_master_idx(master_idx, &mut frame).await?;
                            Ok(None)
                        }
                    }
                } else {
                    // ========================================
                    // NO XID = REQUEST CONTINUATION
                    // ========================================
                    // Frame has no XID, so it's a request continuation
                    // (peer-call argument streams / grants) flowing to the
                    // destination. An unknown RID means the request already
                    // terminated: counted drop (L6), not an error.
                    let rid = frame.id.clone();
                    let lookup = {
                        let mut requests = self.requests.write().await;
                        let hit = requests.xid_for_rid(&rid).and_then(|xid| {
                            let key = (xid.clone(), rid.clone());
                            requests.record_frame(&key, FrameDirection::Inbound, &frame);
                            requests
                                .get(&key)
                                .map(|state| (xid, state.routing.destination_master_idx))
                        });
                        match hit {
                            Some(found) => Ok(found),
                            // Classify under the same table guard: a
                            // continuation for a request that JUST terminated
                            // is the ordinary teardown race — a benign
                            // straggler (a grant or in-flight frame that
                            // crossed END); a RID the table never knew is a
                            // routing anomaly (`no_route`).
                            None => Err(requests.recently_terminated_rid(&rid)),
                        }
                    };
                    let (xid, dest_idx) = match lookup {
                        Ok(found) => found,
                        Err(recently_terminated) => {
                            self.account_unrouted_frame(
                                recently_terminated,
                                &frame,
                                "continuation with no routing state",
                            );
                            return Ok(None);
                        }
                    };

                    // Add XID to frame for forwarding
                    frame.routing_id = Some(xid.clone());
                    if let Some(watcher) = self.peer_watcher.get() {
                        watcher.asked(&(xid, rid), &frame);
                    }

                    // Forward to destination master (keep XID)
                    self.write_to_master_idx(dest_idx, &mut frame).await?;
                    return Ok(None);
                }
            }

            FrameType::Cancel | FrameType::CloseStream => {
                // Cancel / CloseStream from cartridge — route to destination like a
                // continuation frame. Cartridge is cancelling (or closing the live
                // input of) its own peer call. Unknown RID means the request already
                // completed: a well-defined no-op.
                let rid = frame.id.clone();
                let lookup = {
                    let requests = self.requests.read().await;
                    let xid = match frame.routing_id.clone() {
                        Some(xid) => Some(xid),
                        None => requests.xid_for_rid(&rid),
                    };
                    xid.and_then(|xid| {
                        requests
                            .get(&(xid.clone(), rid.clone()))
                            .map(|state| (xid, state.routing.destination_master_idx))
                    })
                };
                let Some((xid, dest_idx)) = lookup else {
                    return Ok(None);
                };
                frame.routing_id = Some(xid);
                self.write_to_master_idx(dest_idx, &mut frame).await?;
                Ok(None)
            }

            FrameType::RelayNotify => {
                // Capability update from host — update our cap table.
                // Both are read before anything is changed: a RelayNotify
                // missing either, or with a limit that is not a positive
                // integer, ends the master and leaves what it last said.
                let caps_payload = frame.relay_notify_manifest().map_err(|e| {
                    RelaySwitchError::Protocol(format!("master {}: {}", source_idx, e))
                })?;
                let new_limits = frame.relay_notify_limits().map_err(|e| {
                    RelaySwitchError::Protocol(format!("master {}: {}", source_idx, e))
                })?;

                let mut payload = match parse_relay_notify_payload(caps_payload) {
                    Ok(payload) => payload,
                    Err(malformed) => {
                        // A master whose manifest is malformed (a cap that is
                        // no cap URN, caps without the identity) is routed to
                        // no more: it is unhealthy, and its error says why.
                        let refused = {
                            let masters = self.masters.read().await;
                            match masters.get(source_idx) {
                                Some(master) => {
                                    let refused = notify_refused(&format!("master '{}'", master.id), malformed);
                                    master.healthy.store(false, Ordering::SeqCst);
                                    *master.last_error.write().await = Some(refused.to_string());
                                    *master.host_said.lock().expect("host_said is never poisoned") =
                                        HostSaid::Refused(refused.to_string());
                                    refused
                                }
                                None => notify_refused(&format!("master {source_idx}"), malformed),
                            }
                        };
                        tracing::error!(target: "relay_switch", master_idx = source_idx, "{refused}");
                        self.rebuild_cap_table().await;
                        self.rebuild_capabilities().await;
                        self.rebuild_limits().await;
                        return Err(refused);
                    }
                };
                let declared = declared_caps(&payload.installed_cartridges);
                if let Some(master) = self.masters.read().await.get(source_idx) {
                    master.failed_checks.lock().await.mark(&mut payload.installed_cartridges);
                }
                let new_caps = payload.cap_urns();
                self.configure_master_admission(source_idx, &payload.installed_cartridges)?;

                // Detect the transition from no attached cartridge to
                // one. The initial RelayNotify (during `add_master`)
                // skipped the identity probe when the host had none
                // attached; if the host now attaches one we must probe
                // it end-to-end before letting the new caps become
                // routable. The master is held unhealthy until the
                // probe driver task confirms identity.
                let probe_required = {
                    let masters = self.masters.read().await;
                    let prior_unattached = if let Some(master) = masters.get(source_idx) {
                        !has_attached(&master.installed_cartridges.read().await)
                    } else {
                        // No master at this index — drop the update
                        // silently, the master's reader will exit on
                        // its own.
                        return Ok(Some(frame));
                    };
                    prior_unattached && has_attached(&payload.installed_cartridges)
                };

                // Apply the update. We always write the new
                // installed_cartridges and limits (those are
                // observation-only inventory data the engine wants
                // to surface immediately). Caps are also written so
                // RelayNotify-update lookups stay consistent — but
                // when probe_required is true we mark the master
                // unhealthy below so cap_table rebuild excludes it.
                {
                    let masters = self.masters.read().await;
                    if let Some(master) = masters.get(source_idx) {
                        *master.caps.write().await = new_caps;
                        master.declared_caps.write().await.extend(declared);
                        *master.installed_cartridges.write().await = payload.installed_cartridges;
                        *master.host_protocol_stats.write().await = payload.host_protocol_stats;
                        *master.manifest.write().await = caps_payload.to_vec();
                        *master.limits.write().await = new_limits;
                        if probe_required {
                            master.healthy.store(false, Ordering::SeqCst);
                            master.probe_pending.store(true, Ordering::SeqCst);
                            *master.last_error.write().await = Some(
                                "runtime identity probe pending — caps held back from routing"
                                    .to_string(),
                            );
                        }
                        *master.host_said.lock().expect("host_said is never poisoned") = HostSaid::Holdings;
                    }
                }

                // Rebuild cap_table / aggregate / limits from all
                // masters. cap_table only includes healthy masters,
                // so an unhealthy master's caps don't surface as
                // dispatch targets until the probe driver flips it
                // back to healthy.
                self.rebuild_cap_table().await;
                self.rebuild_capabilities().await;
                self.rebuild_limits().await;

                if probe_required {
                    // Hand off to the probe driver task. Sending on
                    // an unbounded channel cannot block; if the
                    // receiver has been dropped the relay is being
                    // torn down and we silently skip.
                    let _ = self.pending_identity_probes_tx.send(source_idx);
                }

                // Pass through to engine (for visibility)
                Ok(Some(frame))
            }

            _ => {
                // All other frames: pass through to engine
                Ok(Some(frame))
            }
        }
    }

    /// Handle master death: ERR all pending requests, mark unhealthy, rebuild tables.
    async fn handle_master_death(&self, master_idx: usize) -> Result<(), RelaySwitchError> {
        self.handle_master_death_with_reason(master_idx, "Connection closed unexpectedly")
            .await
    }

    /// Handle master death with a specific error reason.
    async fn handle_master_death_with_reason(
        &self,
        master_idx: usize,
        reason: &str,
    ) -> Result<(), RelaySwitchError> {
        // Own the reason string for use across await points
        let reason_owned = reason.to_string();

        // Get master info before marking unhealthy
        let (was_healthy, cap_count, connected_seconds, retired) = {
            let masters = self.masters.read().await;
            if master_idx >= masters.len() {
                let total = masters.len();
                error!(
                    master_idx = master_idx,
                    total_masters = total,
                    "[RelaySwitch] handle_master_death called with invalid master index"
                );
                return Ok(());
            }
            let master = &masters[master_idx];
            let was_healthy = master.healthy.load(Ordering::SeqCst);
            let cap_count = master.caps.read().await.len();
            let connected_seconds = master
                .connected_at
                .lock()
                .expect("connected_at mutex poisoned")
                .elapsed()
                .as_secs();
            // A connection its owner retired ended on purpose: the same
            // clean-up follows, said at debug, since nothing went wrong.
            let retired = master
                .retirement
                .lock()
                .expect("retirement mutex poisoned")
                .is_retired();
            (was_healthy, cap_count, connected_seconds, retired)
        };

        // The slot is DETACHED from here on, whatever the health flag
        // said: the connection is declared dead, so its reader is
        // retired (it has usually exited already — EOF is what brought
        // us here — but a death declared from a probe failure or a
        // write error finds it alive) and the slot becomes reattachable
        // to `add_master` / `slot_accepts_attach`, which decide by the
        // reader's liveness. This runs BEFORE the already-handled
        // short-circuit below: an unhealthy-but-attached slot (probe
        // pending) whose socket then closes must detach too, or the
        // host could never reconnect to it.
        {
            let masters = self.masters.read().await;
            let retired = masters[master_idx].reader_handle.lock().await.take();
            if let Some(handle) = retired {
                handle.abort();
            }
        }

        // The requests it held for its cartridges have nobody left to answer.
        if let Some(providing) = self.peer_providing.get() {
            let forgotten = providing
                .holds
                .lock()
                .expect("peer holds mutex poisoned")
                .forget_source(master_idx);
            if forgotten > 0 && retired {
                debug!(master_idx, forgotten, "[RelaySwitch] held peer requests of a retired master dropped");
            } else if forgotten > 0 {
                warn!(master_idx, forgotten, "[RelaySwitch] held peer requests of a dead master dropped");
            }
        }

        if !was_healthy {
            return Ok(()); // Already handled
        }

        // Mark unhealthy and record error
        {
            let masters = self.masters.read().await;
            masters[master_idx].healthy.store(false, Ordering::SeqCst);
            *masters[master_idx].last_error.write().await = Some(reason_owned.clone());
        }
        self.admission.disable_master(master_idx);

        if retired {
            debug!(
                master_idx = master_idx,
                cap_count = cap_count,
                connected_seconds = connected_seconds,
                "[RelaySwitch] Master retired by its owner - marking unhealthy and cleaning up"
            );
        } else {
            error!(
                master_idx = master_idx,
                cap_count = cap_count,
                connected_seconds = connected_seconds,
                reason = %reason_owned,
                "[RelaySwitch] Master died - marking unhealthy and cleaning up"
            );
        }

        // Find all pending requests routed to this master
        let dead_keys = {
            let requests = self.requests.read().await;
            requests.keys_where(|s| s.routing.destination_master_idx == master_idx)
        };

        if !dead_keys.is_empty() && retired {
            debug!(
                master_idx = master_idx,
                pending_requests = dead_keys.len(),
                "[RelaySwitch] Failing pending requests of a retired master"
            );
        } else if !dead_keys.is_empty() {
            warn!(
                master_idx = master_idx,
                pending_requests = dead_keys.len(),
                "[RelaySwitch] Failing pending requests due to master death"
            );
        }

        // Terminate each pending request (MasterDied) and deliver a synthetic
        // ERR to whoever was waiting on it. terminate() atomically removes ALL
        // state for the key (L7) and hands back the origin + channel needed
        // for delivery.
        for key in dead_keys {
            let Some(state) = self
                .requests
                .write()
                .await
                .terminate(&key, TerminalKind::MasterDied)
            else {
                continue; // raced another terminal — already fully cleaned
            };
            let (xid, rid) = &key;

            // Create ERR frame
            // A dead relay master is a runtime-environment failure —
            // Environment (docs/failure-taxonomy.md).
            let mut err_frame = Frame::err(
                rid.clone(),
                crate::EngineCode::MasterDied.as_str(),
                crate::failure::AttributionClass::Environment,
                &format!("Relay master {} connection closed: {}", master_idx, reason),
                None,
            );
            err_frame.routing_id = Some(xid.clone());

            match state.origin {
                None => {
                    // External caller - send to response channel if exists
                    if let Some(tx) = state.external_channel {
                        let _ = tx.send(err_frame);
                    }
                }
                Some(src_master_idx) => {
                    // Send ERR back to source master
                    let is_healthy = {
                        let masters = self.masters.read().await;
                        masters[src_master_idx].healthy.load(Ordering::SeqCst)
                    };
                    if is_healthy {
                        let _ = self
                            .write_to_master_idx_raw(src_master_idx, &mut err_frame)
                            .await;
                    }
                }
            }
        }

        // Rebuild tables
        self.rebuild_cap_table().await;
        self.rebuild_capabilities().await;
        self.rebuild_limits().await;

        // Log remaining healthy masters
        let (healthy_count, total_count) = {
            let masters = self.masters.read().await;
            let healthy = masters
                .iter()
                .filter(|m| m.healthy.load(Ordering::SeqCst))
                .count();
            let total = masters.len();
            (healthy, total)
        };
        if retired {
            debug!(
                healthy_masters = healthy_count,
                total_masters = total_count,
                "[RelaySwitch] Master health updated after retirement"
            );
        } else {
            info!(
                healthy_masters = healthy_count,
                total_masters = total_count,
                "[RelaySwitch] Master health updated after death"
            );
        }

        Ok(())
    }

    // =========================================================================
    // TABLE MANAGEMENT
    // =========================================================================

    /// Rebuild cap_table from all healthy masters: one entry per cap of every
    /// attached cartridge (none with an attachment error), in the order the
    /// masters and their cartridges were attached. Each cap is the one its
    /// cartridge's definition holds, parsed when the master's RelayNotify was
    /// read: a RelayNotify naming a cap that is no cap URN is refused whole
    /// (`parse_relay_notify_payload`), so none reaches the table.
    async fn rebuild_cap_table(&self) {
        let mut new_cap_table = Vec::new();
        let masters = self.masters.read().await;
        for (idx, master) in masters.iter().enumerate() {
            if !master.healthy.load(Ordering::SeqCst) {
                continue;
            }
            let cartridges = master.installed_cartridges.read().await;
            for cartridge in cartridges.iter().filter(|c| c.attachment_error.is_none()) {
                let address = CartridgeAddress::of(cartridge);
                let mut seen: Vec<&crate::CapUrn> = Vec::new();
                for cap in cartridge.cap_groups.iter().flat_map(|group| group.caps.iter()) {
                    if seen.contains(&&cap.urn) {
                        continue;
                    }
                    seen.push(&cap.urn);
                    new_cap_table.push(RouteEntry {
                        cap: cap.urn.clone(),
                        master_idx: idx,
                        cartridge: address.clone(),
                    });
                }
            }
        }
        *self.cap_table.write().await = new_cap_table;
    }

    /// Rebuild aggregate capabilities (union of all healthy masters).
    /// Logs changes if the capability set differs from the previous state.
    async fn rebuild_capabilities(&self) {
        // Collect caps per master for detailed logging
        let mut caps_by_master: Vec<(usize, String, bool, Vec<String>)> = Vec::new();
        let mut installed_cartridges_by_master: Vec<(bool, Vec<InstalledCartridgeRecord>)> =
            Vec::new();
        let masters = self.masters.read().await;
        for (idx, master) in masters.iter().enumerate() {
            let healthy = master.healthy.load(Ordering::SeqCst);
            let caps = master.caps.read().await.clone();
            let installed_cartridges = master.installed_cartridges.read().await.clone();
            caps_by_master.push((idx, master.id.clone(), healthy, caps));
            installed_cartridges_by_master.push((healthy, installed_cartridges));
        }
        drop(masters);

        // Collect all caps from healthy masters
        let mut all_caps: Vec<String> = Vec::new();
        for (_, _, healthy, caps) in &caps_by_master {
            if *healthy {
                all_caps.extend(caps.iter().cloned());
            }
        }

        // Deduplicate
        all_caps.sort();
        all_caps.dedup();

        // Compare with previous capabilities
        let old_caps: Vec<String> = {
            let old_bytes = self.aggregate_capabilities.read().await;
            serde_json::from_slice(&old_bytes)
                .expect("aggregate_capabilities must be a JSON array of cap URNs")
        };

        let changed = old_caps != all_caps;

        // Build manifest as JSON array (same format as RelayNotify payloads)
        *self.aggregate_capabilities.write().await =
            serde_json::to_vec(&all_caps).expect("cap URNs must serialize to JSON");
        // Broadcast the routable-cap change to subscribers (the engine-facing
        // relay re-advertises readiness off this). Only fire on an actual
        // change so a deferred probe completing — which flips a master
        // healthy and adds its caps here — wakes the engine, without a notify
        // storm from unrelated rebuilds. Use `send_replace`, NOT `send`:
        // `send` is a no-op (drops the value, leaves the stored snapshot
        // stale) when there are momentarily zero receivers, which is exactly
        // the synchronous-verification case — `new()` rebuilds capabilities
        // before the engine-facing relay has subscribed, so a plain `send`
        // would silently lose the initial routable set and the engine would
        // never see readiness. `send_replace` always stores the new value.
        if changed {
            let _ = self.aggregate_capabilities_tx.send_replace(
                serde_json::to_vec(&all_caps).expect("cap URNs must serialize to JSON"),
            );
        }
        // Installed-cartridges aggregate is the inventory view — what is
        // physically installed and known to any master, regardless of
        // current per-master reachability. We do NOT filter by health
        // here. The reachability story lives in
        // `InstalledCartridgeRecord.runtime_stats.running` (per
        // cartridge), not in whether the parent master happens to be
        // unhealthy at this exact tick. Filtering the inventory by
        // master health caused the "all cartridges disappeared"
        // symptom on every transient master flap (XPC bridge
        // reconnect, in-process master restart, RelayNotify race at
        // startup before the first heartbeat round-trip).
        let mut all_installed_cartridges: Vec<InstalledCartridgeRecord> = Vec::new();
        for (_healthy, installed_cartridges) in installed_cartridges_by_master {
            all_installed_cartridges.extend(installed_cartridges);
        }
        // Sort by the install's identity tuple — see
        // `InstalledCartridgeRecord::identity_cmp` for the
        // rationale (cap URNs aren't totally ordered, so the
        // manifest/runtime-stats fields are excluded from the key). Of
        // one identity the attached record comes first: it is the one
        // that serves, and what a lookup by id finds.
        all_installed_cartridges.sort_by(|left, right| {
            left.identity_cmp(right).then_with(|| {
                left.attachment_error.is_some().cmp(&right.attachment_error.is_some())
            })
        });
        // Identity tuple is `(registry_url, channel, id, version, sha256)`.
        // Two installs of the same id+version from different registries
        // (or different channels) are distinct cartridges with their own
        // attached process and on-disk tree; collapsing them here would
        // make the second one invisible to the engine. One host may
        // refuse a copy of a cartridge another host serves: both records
        // stay, or the refusal would be said nowhere.
        all_installed_cartridges.dedup_by(|left, right| {
            left.registry_url == right.registry_url
                && left.channel == right.channel
                && left.id == right.id
                && left.version == right.version
                && left.sha256 == right.sha256
                && left.attachment_error.is_some() == right.attachment_error.is_some()
        });
        let prior_installed = self.aggregate_installed_cartridges.read().await.clone();
        *self.aggregate_installed_cartridges.write().await = all_installed_cartridges.clone();
        // Publish to subscribers only when the snapshot actually changed —
        // watch::send always wakes receivers so we guard against redundant
        // notify storms from unrelated capability rebuilds.
        if prior_installed != all_installed_cartridges {
            // send_replace is infallible; receivers dropped is fine.
            let _ = self
                .aggregate_installed_cartridges_tx
                .send(all_installed_cartridges);
        }

        // Log only if changed
        if changed {
            info!(
                total_caps = all_caps.len(),
                previous_caps = old_caps.len(),
                "[RelaySwitch] Capabilities changed"
            );

            self.live_cap_fab.request("capabilities_changed");
        }
    }

    /// The destination master's negotiated initial credit — the ledger seed
    /// for requests routed to it ([`RequestState::initial_credit`]). When the
    /// slot has already detached (a resolve/attach race — the registration
    /// that follows will fail on delivery), the switch-level negotiated
    /// minimum is the correct window bound.
    async fn master_initial_credit(&self, dest_idx: usize) -> u64 {
        let masters = self.masters.read().await;
        match masters.get(dest_idx) {
            Some(master) => master.limits.read().await.initial_credit,
            None => self.negotiated_limits.read().await.initial_credit,
        }
    }

    /// Rebuild negotiated limits (minimum across all healthy masters).
    async fn rebuild_limits(&self) {
        let mut min_max_frame = usize::MAX;
        let mut min_max_chunk = usize::MAX;
        let mut min_initial_credit = u64::MAX;

        let masters = self.masters.read().await;
        for master in masters.iter() {
            if master.healthy.load(Ordering::SeqCst) {
                let limits = master.limits.read().await;
                min_max_frame = min_max_frame.min(limits.max_frame);
                min_max_chunk = min_max_chunk.min(limits.max_chunk);
                min_initial_credit = min_initial_credit.min(limits.initial_credit);
            }
        }

        *self.negotiated_limits.write().await = Limits {
            max_frame: if min_max_frame == usize::MAX {
                crate::bifaci::frame::DEFAULT_MAX_FRAME
            } else {
                min_max_frame
            },
            max_chunk: if min_max_chunk == usize::MAX {
                crate::bifaci::frame::DEFAULT_MAX_CHUNK
            } else {
                min_max_chunk
            },
            initial_credit: if min_initial_credit == u64::MAX {
                crate::bifaci::frame::DEFAULT_INITIAL_CREDIT
            } else {
                min_initial_credit
            },
            ..Limits::default()
        };
    }
}

impl Drop for RelaySwitch {
    fn drop(&mut self) {
        // Signal both background tasks (frame pump + identity probe
        // driver) to exit on their next iteration. The tasks hold
        // `Weak<Self>` so they also drop out when the last Arc goes
        // away, but setting the flag lets them exit before their
        // next blocking call returns.
        self.background_pump_stop.store(true, Ordering::Relaxed);
        if let Ok(mut guard) = self.background_pump_handle.lock() {
            for handle in guard.drain(..) {
                handle.abort();
            }
        }
    }
}

/// A task that reads frames from a switch's masters while its owner waits on
/// its own responses elsewhere, so the requests a master sends meanwhile (a
/// cartridge's peer calls) are routed. Each frame it reads is handled by the
/// switch; one that passes through, which nobody here owns, is dropped. It
/// stops when asked, at once: between frames, never while one is being
/// routed, so it is stopped with [`stop`](Self::stop) and never aborted.
pub struct FramePump {
    stop: tokio::sync::watch::Sender<bool>,
    handle: tokio::task::JoinHandle<()>,
}

impl FramePump {
    /// Start reading `switch`'s masters. `label` names the pump in what it
    /// logs.
    pub fn start(switch: Arc<RelaySwitch>, label: &'static str) -> Self {
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let handle = tokio::spawn(async move {
            loop {
                match switch.read_from_masters_until(&stopped).await {
                    Ok(Some(_passed_through)) => {}
                    Ok(None) => break,
                    Err(e) => {
                        tracing::warn!("[{label}] relay error (continuing): {}", e);
                    }
                }
            }
        });
        Self { stop, handle }
    }

    /// Stop reading, once the frame being routed (if any) is handled, and
    /// wait for the task to end. The error is a panic of the task.
    pub async fn stop(self) -> Result<(), tokio::task::JoinError> {
        self.stop.send_replace(true);
        self.handle.await
    }
}

// =============================================================================
// HELPER FUNCTIONS
// =============================================================================

/// Resolves once `stopped` says a reader is to stop, or its sender is gone
/// (the reader's owner is, and nobody can ask any more); never, when there is
/// no `stopped`.
async fn stop_asked(stopped: &mut Option<tokio::sync::watch::Receiver<bool>>) {
    match stopped {
        Some(stopped) => {
            let _ = stopped.wait_for(|stop| *stop).await;
        }
        None => std::future::pending::<()>().await,
    }
}

/// The cap a request names, parsed where the request arrives: text that is no
/// cap URN is a malformed request, never one that nothing serves.
fn request_cap(text: &str) -> Result<crate::CapUrn, RelaySwitchError> {
    crate::CapUrn::from_string(text)
        .map_err(|e| RelaySwitchError::InvalidRequest(format!("'{text}' is no cap URN: {e}")))
}

/// The cap a request prefers, parsed as [`request_cap`] parses its cap.
fn preferred(text: Option<&str>) -> Result<Option<crate::CapUrn>, RelaySwitchError> {
    text.map(|text| {
        crate::CapUrn::from_string(text).map_err(|e| {
            RelaySwitchError::InvalidRequest(format!("the preferred cap '{text}' is no cap URN: {e}"))
        })
    })
    .transpose()
}

/// Bring the provider of `cap_urn` (`request`, parsed) for a held request,
/// within `deadline`: find it, wait for it to be ready, then for a master to
/// serve the cap. Bringing it goes on past the deadline — only the wait ends.
async fn bring_provider(
    provider: Arc<dyn PeerProvider>,
    switch: std::sync::Weak<RelaySwitch>,
    cap_urn: &str,
    request: &crate::CapUrn,
    deadline: std::time::Duration,
) -> Settlement {
    let provision = match while_it_moves(provider.as_ref(), deadline, provider.provision(cap_urn)).await {
        None => {
            return Settlement::Expired(PeerRefusal {
                code: crate::EngineCode::PeerProviderTimeout.as_str().to_string(),
                class: crate::failure::AttributionClass::Environment,
                message: format!(
                    "no cartridge providing {cap_urn} was found within {} s",
                    deadline.as_secs()
                ),
                hint: None,
            })
        }
        Some(Err(refusal)) => return Settlement::Refused(refusal),
        Some(Ok(provision)) => provision,
    };
    let on_expiry = provision.on_expiry;
    let ready = tokio::spawn(provision.ready);
    let served = while_it_moves(provider.as_ref(), deadline, async move {
        match ready.await {
            Ok(Ok(())) => {}
            Ok(Err(refusal)) => return Err(refusal),
            Err(join) => {
                return Err(PeerRefusal {
                    code: crate::EngineCode::PeerProviderFailed.as_str().to_string(),
                    class: crate::failure::AttributionClass::Internal,
                    message: format!("bringing the provider of {cap_urn} stopped: {join}"),
                    hint: None,
                })
            }
        }
        loop {
            let Some(switch) = switch.upgrade() else {
                return Err(PeerRefusal {
                    code: crate::EngineCode::PeerProviderFailed.as_str().to_string(),
                    class: crate::failure::AttributionClass::Internal,
                    message: "the relay switch closed while the provider was brought".to_string(),
                    hint: None,
                });
            };
            if switch.find_route_for_cap(request, None).await.is_some() {
                return Ok(());
            }
            drop(switch);
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await;
    match served {
        Some(Ok(())) => Settlement::Provided,
        Some(Err(refusal)) => Settlement::Refused(refusal),
        None => Settlement::Expired(on_expiry()),
    }
}

/// `work`, waited for until nothing has come of what `provider` brings for
/// `still`: `None` then. Counted from the start where nothing has come yet.
async fn while_it_moves<T>(
    provider: &dyn PeerProvider,
    still: std::time::Duration,
    work: impl std::future::Future<Output = T>,
) -> Option<T> {
    let started = Instant::now();
    tokio::pin!(work);
    loop {
        let last = provider.last_moved().map_or(started, |moved| moved.max(started));
        let left = still.saturating_sub(last.elapsed());
        if left.is_zero() {
            return None;
        }
        tokio::select! {
            biased;
            done = &mut work => return Some(done),
            () = tokio::time::sleep(left) => {}
        }
    }
}

/// A refused RelayNotify, said of the master `who` that sent it.
fn notify_refused(who: &str, refusal: RelaySwitchError) -> RelaySwitchError {
    match refusal {
        RelaySwitchError::Protocol(reason) => RelaySwitchError::Protocol(format!("{who} {reason}")),
        other => other,
    }
}

/// The first cap a RelayNotify payload names that is no cap URN, with why,
/// read from the payload as JSON so a refusal can name it.
fn malformed_cap(notify_payload: &[u8]) -> Option<(String, String)> {
    let value: serde_json::Value = serde_json::from_slice(notify_payload).ok()?;
    value
        .get("installed_cartridges")?
        .as_array()?
        .iter()
        .filter_map(|cartridge| cartridge.get("cap_groups")?.as_array())
        .flatten()
        .filter_map(|group| group.get("caps")?.as_array())
        .flatten()
        .filter_map(|cap| cap.get("urn")?.as_str())
        .find_map(|urn| crate::CapUrn::from_string(urn).err().map(|e| (urn.to_string(), e.to_string())))
}

/// Parse capabilities payload from RelayNotify.
/// RelayNotify contains a JSON object with capability URNs and installed cartridge identities.
///
/// If the host advertises any caps, CAP_IDENTITY must be among them — this
/// is the contract that makes the engine's end-to-end identity probe
/// meaningful. If the host advertises an empty cap set, this is a valid
/// state meaning "this host has no cartridges that passed the attachment
/// checklist"; the `installed_cartridges` list may still report
/// attachment failures the UI needs to surface.
fn parse_relay_notify_payload(
    notify_payload: &[u8],
) -> Result<RelayNotifyCapabilitiesPayload, RelaySwitchError> {
    let payload: RelayNotifyCapabilitiesPayload = match serde_json::from_slice(notify_payload) {
        Ok(payload) => payload,
        Err(e) => {
            return Err(RelaySwitchError::Protocol(match malformed_cap(notify_payload) {
                Some((cap, why)) => format!("advertises '{cap}', which is no cap URN: {why}"),
                None => format!("sent an invalid RelayNotify payload: {e}"),
            }))
        }
    };

    // A non-empty cap set must include the identity cap — advertising any cap
    // without it is a broken host. The identity is a definition, recognised
    // by equivalence: a wider pattern the identity refines (`cap:?effect`)
    // is not the identity.
    let mut caps = payload
        .installed_cartridges
        .iter()
        .flat_map(|c| c.cap_groups.iter())
        .flat_map(|g| g.caps.iter())
        .peekable();
    if caps.peek().is_some() {
        let identity = crate::standard::caps::identity_urn();
        if !caps.any(|cap| cap.urn.is_equivalent(&identity)) {
            return Err(RelaySwitchError::Protocol(
                "RelayNotify advertised caps but none is the identity cap (cap:effect=none)"
                    .to_string(),
            ));
        }
    }

    Ok(payload)
}

// =============================================================================
// TESTS
// =============================================================================

#[cfg(test)]
mod tests {
    /// A cap URN a test names.
    fn test_cap(text: &str) -> crate::CapUrn {
        crate::CapUrn::from_string(text).expect("a test's cap is a cap URN")
    }

    /// A directory hash no other mock cartridge of this test binary has: each
    /// mock master advertises a cartridge of its own identity, as distinct
    /// installs do. A host refuses two artifacts of one identity.
    fn unique_test_sha256() -> String {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        format!("{:064x}", NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst))
    }

    use super::*;
    use crate::bifaci::frame::{Frame, SeqAssigner};
    use crate::bifaci::local_socket::UnixStream;
    use crate::standard::caps::CAP_IDENTITY;

    /// Create a test FabricRegistry for use in tests. Tests that need
    /// bookend-eligible URNs should populate via
    /// `insert_cached_media_def_for_test` after construction.
    fn test_fabric_registry() -> Arc<FabricRegistry> {
        Arc::new(FabricRegistry::new_for_test())
    }

    /// Wrap a single test socket in the `(id, socket)` shape that
    /// `RelaySwitch::new` now requires. Tests that don't care about
    /// reattach semantics use this helper to keep the call sites
    /// terse; the synthesised ids are positional (`"test-master-N"`)
    /// so each test's slot count drives unique-id generation
    /// without collision.
    /// The policy a test switch is built with: `full`, so nothing a test
    /// routes is refused for reaching the network.
    fn test_policy() -> crate::bifaci::policy::HostPolicy {
        crate::bifaci::policy::HostPolicy::new(crate::bifaci::policy::NetworkPolicy::Full)
    }

    fn wrap_with_test_ids(sockets: Vec<UnixStream>) -> Vec<(String, UnixStream)> {
        sockets
            .into_iter()
            .enumerate()
            .map(|(i, s)| (format!("test-master-{}", i), s))
            .collect()
    }

    fn test_media_def(
        urn: &str,
        title: &str,
        extensions: &[&str],
    ) -> crate::fabric::registry::StoredMediaDef {
        crate::fabric::registry::StoredMediaDef {
            dims: Vec::new(),
            version: 0,
            urn: urn.to_string(),
            media_type: urn.to_string(),
            title: title.to_string(),
            profile_uri: None,
            schema: None,
            description: None,
            documentation: None,
            validation: None,
            metadata: None,
            extensions: extensions.iter().map(|ext| ext.to_string()).collect(),
        }
    }

    // TEST8216: the switch's graph knows what the fabric's live feeds deliver.
    // With the live market quotes' definition at hand, a market quote record
    // asked as one value is planned as a sequence. With the feed listed in the
    // manifest and its definition not to be had, a source that is no file type
    // is refused with the registry's account, naming it, and never taken to be
    // no feed's content; a file is planned all the same.
    #[tokio::test]
    async fn test8216_the_switch_plans_from_a_live_feeds_content_and_says_when_the_feeds_are_unknown() {
        let quote = MediaUrn::from_string("media:enc=utf8;fmt=json;market-quote;record").unwrap();
        let record_file = MediaUrn::from_string("media:enc=utf8;ext=json;fmt=json;record").unwrap();
        let feed = crate::fabric::registry::StoredMediaDef {
            media_type: "application/x-live-feed-reference".to_string(),
            metadata: Some(serde_json::json!({ "direction": "in", "content": "media:enc=utf8;fmt=json;market-quote;record" })),
            ..test_media_def("media:live;market-quotes", "Market Quotes Feed", &[])
        };
        let switch_with = |registry: Arc<FabricRegistry>| async move {
            registry.insert_cached_media_def_for_test(test_media_def(
                "media:enc=utf8;fmt=json;market-quote;record",
                "Market Quote",
                &[],
            )).expect("the registry cache holds the test media def");
            registry.insert_cached_media_def_for_test(test_media_def(
                "media:enc=utf8;ext=json;fmt=json;record",
                "JSON Record File",
                &["json"],
            )).expect("the registry cache holds the test media def");
            let switch = RelaySwitch::new(wrap_with_test_ids(vec![]), registry, test_policy())
                .await
                .expect("empty relay switch must construct");
            switch.live_cap_fab.request("test: the feeds are read");
            switch
        };

        let known = test_fabric_registry();
        known.insert_cached_media_def_for_test(feed).expect("the registry cache holds the test media def");
        let switch = switch_with(known).await;
        switch
            .get_reachable_targets(&quote, false, 4)
            .await
            .expect("the live market quotes deliver quotes, planned as a sequence");

        let unknown = test_fabric_registry();
        unknown.list_media_in_manifest_for_test("media:live;market-quotes", 1).expect("the test manifest lists the media");
        unknown.set_offline(true);
        let switch = switch_with(unknown).await;
        match switch.get_reachable_targets(&quote, true, 4).await {
            Err(error @ PlanError::LiveFeedsUnavailable { .. }) => {
                let said = error.to_string();
                assert!(
                    said.starts_with(
                        "the fabric's live feeds could not be had from the registry, so whether \
                         'media:enc=utf8;fmt=json;market-quote;record' is what one delivers is not known: "
                    ),
                    "{said}"
                );
            }
            other => panic!("expected the quote to be refused for want of the feeds, got {other:?}"),
        }
        switch
            .get_reachable_targets(&record_file, false, 4)
            .await
            .expect("a file is planned whatever the feeds");
    }

    // TEST8063: the switch's graph takes its bookends from the registry, not
    // from what the media cache happens to hold. A file type the manifest
    // publishes and no one has fetched yet is admitted as a source, its
    // definition fetched from the registry, and the cap from it reaches the
    // file type it gives. When the registry cannot give the fabric's file
    // types, every source is refused with its account, a cached file type too.
    #[tokio::test]
    async fn test8063_the_switch_plans_from_a_file_type_the_cache_does_not_hold() {
        use crate::fabric::stub_registry::{Answer, StubRegistry};
        const NOTES: &str = "media:enc=utf8;ext=tnote;test-notes";
        const OUTPUT: &str = "media:enc=utf8;ext=txt;test-output;text=prose";
        let cap_urn = format!("cap:render-notes;in=\"{NOTES}\";out=\"{OUTPUT}\"");
        let notes = MediaUrn::from_string(NOTES).unwrap();
        let output = MediaUrn::from_string(OUTPUT).unwrap();
        let notes_path = {
            let url = crate::fabric::registry::layout_locations("http://stub").definition(
                "media",
                &crate::fabric::cache::key_hash(&notes.to_string()),
                1,
            );
            url.strip_prefix("http://stub").unwrap().to_string()
        };
        let notes_def = serde_json::to_vec(&crate::fabric::registry::StoredMediaDef {
            version: 1,
            ..test_media_def(&notes.to_string(), "Test Notes", &["tnote"])
        })
        .unwrap();

        // A registry whose manifest names the notes and whose cache holds the
        // cap and the output, never the notes; the stub serves the notes when
        // `served`, and answers 404 otherwise.
        let switch_on = |served: bool| {
            let cap_urn = cap_urn.clone();
            let notes_path = notes_path.clone();
            let notes_def = notes_def.clone();
            async move {
                let stub = StubRegistry::start(move |path| match served && path == notes_path {
                    true => Answer::Body(notes_def.clone()),
                    false => Answer::Status(404),
                })
                .await;
                let registry = Arc::new(FabricRegistry::new_for_test_with_config(
                    crate::fabric::registry::RegistryConfig::new().with_anchor(stub.anchor.clone()),
                ));
                registry.list_media_in_manifest_for_test(NOTES, 1).expect("the test manifest lists the media");
                registry.insert_cached_media_def_for_test(test_media_def(OUTPUT, "Test Output", &["txt"])).expect("the registry cache holds the test media def");
                let mut cap = crate::cap::definition::Cap::with_description(
                    crate::urn::cap_urn::CapUrn::from_string(&cap_urn).unwrap(),
                    "Render Notes".to_string(),
                    vec!["render-notes".to_string()],
                    "Renders test notes as text.".to_string(),
                );
                cap.args.push(crate::cap::definition::CapArg::new(
                    NOTES.to_string(),
                    "input",
                    true,
                    vec![crate::cap::definition::ArgSource::Stdin { stdin: NOTES.to_string() }],
                ));
                registry.add_caps_to_cache(vec![cap]).expect("the registry cache holds the test caps");
                let switch = RelaySwitch::new(wrap_with_test_ids(vec![]), registry, test_policy())
                    .await
                    .expect("empty relay switch must construct");
                *switch.aggregate_capabilities.write().await =
                    serde_json::to_vec(&vec![CAP_IDENTITY.to_string(), cap_urn]).unwrap();
                switch.live_cap_fab.request("test: the cap is advertised");
                (switch, stub)
            }
        };

        let (switch, _stub) = switch_on(true).await;
        let targets = switch
            .get_reachable_targets(&notes, false, 4)
            .await
            .expect("a file type the registry publishes is a file type, cached or not");
        assert!(
            targets.targets.iter().any(|t| t.media_def == output),
            "{:?}",
            targets.targets.iter().map(|t| t.media_def.to_string()).collect::<Vec<_>>()
        );
        let paths = switch
            .find_paths_to_exact_target(&notes, &output, false, 2, 8)
            .await
            .expect("a file type the registry publishes is a file type, cached or not");
        assert_eq!(paths.len(), 1, "the notes are rendered as text");

        let (switch, _stub) = switch_on(false).await;
        for source in [&notes, &output] {
            match switch.get_reachable_targets(source, false, 4).await {
                Err(error @ PlanError::FileTypesUnavailable { .. }) => {
                    let said = error.to_string();
                    let opening = format!(
                        "the fabric's file types could not be had from the registry, so whether \
                         '{source}' is a file type is not known: "
                    );
                    assert!(said.starts_with(&opening), "{said}");
                    assert!(said.contains(NOTES), "the registry's account names the notes: {said}");
                }
                other => panic!("expected {source} to be refused for want of the file types, got {other:?}"),
            }
        }
    }

    // TEST8497: A host none of whose cartridges is up plans from what the fabric cache
    // already holds: a file's type is a source though no cap is advertised and
    // no definition has been fetched since the switch was made.
    #[tokio::test]
    async fn test8497_the_first_graph_is_built_with_no_cartridge_up_and_the_definitions_cached() {
        let registry = test_fabric_registry();
        registry.insert_cached_media_def_for_test(test_media_def(
            "media:enc=utf8;ext=tsrc;test-source",
            "Test Source",
            &["tsrc"],
        )).expect("the registry cache holds the test media def");
        let switch = Arc::new(
            RelaySwitch::new(wrap_with_test_ids(vec![]), registry.clone(), test_policy())
                .await
                .expect("empty relay switch must construct"),
        );
        switch.start_background_pump();

        let source = MediaUrn::from_string("media:enc=utf8;ext=tsrc;test-source")
            .expect("test source media URN must parse");
        switch
            .get_reachable_targets(&source, false, 2)
            .await
            .expect("a file type is a source, whatever is advertised");
        assert_eq!(switch.bookends().await.expect("the file types are had"), vec![source]);
    }

    // TEST0130: A cartridge can advertise a cap before the registry cache
    // has finished hydrating that cap's canonical definition. LiveCapFab
    // must retry the already-advertised aggregate capability set when the
    // registry cache later warms; otherwise the cap remains absent from
    // machine selection until an unrelated cartridge reconnect occurs.
    #[tokio::test]
    async fn test0130_registry_cache_revision_rebuilds_live_cap_fab_without_capability_change() {
        let registry = test_fabric_registry();
        registry.insert_cached_media_def_for_test(test_media_def(
            "media:enc=utf8;ext=tsrc;test-source",
            "Test Source",
            &["tsrc"],
        )).expect("the registry cache holds the test media def");
        registry.insert_cached_media_def_for_test(test_media_def(
            "media:enc=utf8;ext=txt;test-output;text=prose",
            "Test Output",
            &["txt"],
        )).expect("the registry cache holds the test media def");

        let switch = Arc::new(
            RelaySwitch::new(wrap_with_test_ids(vec![]), registry.clone(), test_policy())
                .await
                .expect("empty relay switch must construct"),
        );

        let cap_urn = "cap:test-transform;in=\"media:enc=utf8;ext=tsrc;test-source\";out=\"media:enc=utf8;ext=txt;test-output;text=prose\"";
        *switch.aggregate_capabilities.write().await =
            serde_json::to_vec(&vec![CAP_IDENTITY.to_string(), cap_urn.to_string()])
                .expect("aggregate cap URNs must serialize");

        let source = MediaUrn::from_string("media:enc=utf8;ext=tsrc;test-source")
            .expect("test source media URN must parse");
        let target = MediaUrn::from_string("media:enc=utf8;ext=txt;test-output;text=prose")
            .expect("test target media URN must parse");
        switch.live_cap_fab.request("test: the cap is advertised");
        assert!(
            switch
                .find_paths_to_exact_target(&source, &target, false, 2, 8)
                .await
                .expect("the test source is a file type")
                .is_empty(),
            "cap must not be reachable before its registry definition is cached"
        );

        switch.start_background_pump();

        let mut cap = crate::cap::definition::Cap::with_description(
            crate::urn::cap_urn::CapUrn::from_string(cap_urn).expect("test cap URN must parse"),
            "Test Transform".to_string(),
            vec!["test-transform".to_string()],
            "Transforms test source into test output.".to_string(),
        );
        // A cached cap the planner will traverse must declare its main input —
        // `sequence_shape()` reads that arg to decide cardinality.
        cap.args.push(crate::cap::definition::CapArg::new(
            "media:enc=utf8;ext=tsrc;test-source".to_string(), "input",
            true,
            vec![crate::cap::definition::ArgSource::Stdin {
                stdin: "media:enc=utf8;ext=tsrc;test-source".to_string(),
            }],
        ));
        registry.add_caps_to_cache(vec![cap]).expect("the registry cache holds the test caps");

        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let paths = switch
                    .find_paths_to_exact_target(&source, &target, false, 2, 8)
                    .await
                    .expect("the test source is a file type");
                if !paths.is_empty() {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("registry cache revision must make the advertised cap reachable");
    }

    /// Build a roster pools map for test stats: one at-rest singleton per
    /// cap (canonical URN) plus the mandatory `all` pool at the given
    /// capacity — the pool-map equivalent of the retired scalar
    /// handler_capacity.
    fn test_pool_states_json(
        cap_urns: &[&str],
        all_capacity: u64,
        active: u64,
    ) -> serde_json::Value {
        let mut map = serde_json::Map::new();
        for urn in cap_urns {
            let canonical = crate::urn::cap_urn::CapUrn::from_string(urn)
                .expect("test cap URN must parse")
                .to_string();
            map.insert(
                canonical,
                serde_json::json!({ "declared": 0, "configured": 0, "active": active, "queued": 0 }),
            );
        }
        map.insert(
            crate::bifaci::pools::POOL_ALL.to_string(),
            serde_json::json!({
                "declared": all_capacity,
                "configured": all_capacity,
                "active": active,
                "queued": 0
            }),
        );
        serde_json::Value::Object(map)
    }

    /// Helper: send RelayNotify with given caps/limits, then handle identity verification.
    /// Returns (FrameReader, FrameWriter) ready for further communication.
    ///
    /// `caps_json` is a JSON array of cap-URN strings. The helper wraps
    /// them in a single synthetic installed-cartridge entry so the new
    /// payload schema (cap_groups inside installed_cartridges) is
    /// satisfied without each test having to spell out the wrapping.
    /// Read the frame a switch sends right after a master's first RelayNotify:
    /// its policy (12.2 §Policy).
    async fn expect_policy<R: tokio::io::AsyncRead + Unpin>(reader: &mut FrameReader<R>) {
        let frame = reader.read().await.unwrap().expect("expected the switch's policy after RelayNotify");
        assert_eq!(frame.frame_type, FrameType::Policy, "the frame after RelayNotify must be the switch's policy");
    }

    /// A fake master that has answered stays connected until the switch hangs
    /// up, as a real one does. Returning right after the answer closed the
    /// socket while the switch was still writing to it, and on Windows a socket
    /// closed with unread data is reset: the switch's next write failed (os
    /// error 10054), or the answer itself was discarded before the switch read
    /// it, so a probe that had passed never reached the switch (TEST0135) and
    /// one that had failed read as a failed send (TEST488). The writer is kept
    /// by the caller for as long as this runs.
    async fn hold_until_hangup<R: tokio::io::AsyncRead + Unpin>(reader: &mut FrameReader<R>) {
        while let Ok(Some(_)) = reader.read().await {}
    }

    async fn slave_notify_with_identity(
        socket: UnixStream,
        caps_json: &serde_json::Value,
        limits: &Limits,
    ) -> (
        FrameReader<BufReader<crate::bifaci::local_socket::OwnedReadHalf>>,
        FrameWriter<BufWriter<crate::bifaci::local_socket::OwnedWriteHalf>>,
    ) {
        let (read_half, write_half) = socket.into_split();
        let mut reader = FrameReader::new(BufReader::new(read_half));
        let mut writer = FrameWriter::new(BufWriter::new(write_half));

        // Build a single synthetic installed-cartridge whose lone
        // cap_group carries the test's caps. Each cap is rendered with
        // the minimal Cap schema (urn/title/command/args=[]) so the
        // payload deserializes cleanly under the production parser.
        let cap_urns_array = caps_json
            .as_array()
            .expect("caps_json must be a JSON array of cap URN strings");
        let group_caps: Vec<serde_json::Value> = cap_urns_array
            .iter()
            .map(|v| {
                let urn = v.as_str().expect("cap URN must be a string").to_string();
                serde_json::json!({
                    "urn": urn,
                    "title": "test",
                    "aliases": ["test"],
                    "args": [],
                })
            })
            .collect();

        let notify_payload = serde_json::json!({
            "installed_cartridges": [
                {
                    "registry_url": null,
                    "channel": "release",
                    "id": "test-cartridge",
                    "version": "0.0.0",
                    "sha256": unique_test_sha256(),
                    "runtime_stats": {
                        "running": true,
                        "pools": test_pool_states_json(
                            &cap_urns_array
                                .iter()
                                .map(|v| v.as_str().expect("cap URN must be a string"))
                                .collect::<Vec<_>>(),
                            0,
                            0,
                        ),
                        "active_request_count": 0,
                        "peer_request_count": 0,
                        "memory_footprint_mb": 0,
                        "memory_rss_mb": 0,
                        "restart_count": 0
                    },
                    "cap_groups": [
                        {
                            "name": "test",
                            "caps": group_caps,
                            "adapter_urns": [],
                        }
                    ],
                }
            ],
        });
        let notify = Frame::relay_notify(&serde_json::to_vec(&notify_payload).unwrap(), limits);
        writer.write(&notify).await.unwrap();
        expect_policy(&mut reader).await;

        // Handle identity verification REQ
        let req = reader
            .read()
            .await
            .unwrap()
            .expect("expected identity REQ after RelayNotify");
        assert_eq!(
            req.frame_type,
            FrameType::Req,
            "first frame after RelayNotify must be identity REQ"
        );

        // Read request body: STREAM_START → CHUNK(s) → STREAM_END → END
        let mut payload = Vec::new();
        loop {
            let f = reader.read().await.unwrap().expect("expected frame");
            match f.frame_type {
                FrameType::StreamStart => {}
                FrameType::Chunk => payload.extend(f.payload.unwrap_or_default()),
                FrameType::StreamEnd => {}
                FrameType::End => break,
                other => panic!(
                    "unexpected frame type during identity verification: {:?}",
                    other
                ),
            }
        }

        // Echo response: STREAM_START → CHUNK → STREAM_END → END
        let stream_id = "identity-echo".to_string();
        let ss = Frame::stream_start(
            req.id.clone(),
            stream_id.clone(),
            "media:".to_string(),
            None,
        );
        writer.write(&ss).await.unwrap();
        let checksum = Frame::compute_checksum(&payload);
        let chunk = Frame::chunk(req.id.clone(), stream_id.clone(), 0, payload, 0, checksum);
        writer.write(&chunk).await.unwrap();
        let se = Frame::stream_end(req.id.clone(), stream_id, 1);
        writer.write(&se).await.unwrap();
        let end = Frame::end(req.id, None);
        writer.write(&end).await.unwrap();

        (reader, writer)
    }

    /// How a test responder echoes an identity probe.
    #[derive(Clone, Copy)]
    enum Echo {
        /// The probe's value as two CBOR byte strings (3 bytes, then the rest).
        SplitBytes,
        /// A CBOR text "bifaci" — the nonce's content, but not a byte string.
        Text,
    }

    /// Read one identity probe and answer it as `echo` says.
    async fn answer_identity_probe<R, W>(reader: &mut FrameReader<R>, writer: &mut FrameWriter<W>, echo: Echo)
    where
        R: tokio::io::AsyncRead + Unpin,
        W: tokio::io::AsyncWrite + Unpin,
    {
        let req = reader.read().await.unwrap().expect("the identity REQ");
        assert_eq!(req.frame_type, FrameType::Req);
        let mut value = Vec::new();
        loop {
            let frame = reader.read().await.unwrap().expect("the probe's frames");
            match frame.frame_type {
                FrameType::Chunk => {
                    match ciborium::from_reader::<ciborium::Value, _>(frame.payload.as_deref().unwrap()).unwrap() {
                        ciborium::Value::Bytes(bytes) => value.extend(bytes),
                        other => panic!("the probe carries its nonce as a byte string, got {other:?}"),
                    }
                }
                FrameType::End => break,
                _ => {}
            }
        }
        let payloads: Vec<ciborium::Value> = match echo {
            Echo::SplitBytes => vec![
                ciborium::Value::Bytes(value[..3].to_vec()),
                ciborium::Value::Bytes(value[3..].to_vec()),
            ],
            Echo::Text => vec![ciborium::Value::Text("bifaci".to_string())],
        };
        let stream = "identity-echo".to_string();
        let mut seq = SeqAssigner::new();
        let mut frames = vec![Frame::stream_start(req.id.clone(), stream.clone(), "media:".to_string(), Some(false))];
        for (i, value) in payloads.iter().enumerate() {
            let mut payload = Vec::new();
            ciborium::into_writer(value, &mut payload).unwrap();
            let checksum = Frame::compute_checksum(&payload);
            frames.push(Frame::chunk(req.id.clone(), stream.clone(), i as u64, payload, i as u64, checksum));
        }
        frames.push(Frame::stream_end(req.id.clone(), stream, payloads.len() as u64));
        frames.push(Frame::end(req.id.clone(), None));
        for mut frame in frames {
            frame.routing_id = req.routing_id.clone();
            seq.assign(&mut frame);
            writer.write(&frame).await.unwrap();
        }
    }

    // TEST7194: the handshake's identity verification and the relay switch's
    // probe judge an echo alike: the nonce echoed as two CBOR byte strings (3
    // and 4 bytes) passes both, and a CBOR text "bifaci" fails both, naming
    // "Expected bytes chunk": the switch leaves the cartridge unattached.
    #[tokio::test]
    async fn test7194_identity_echo_judged_alike() {
        for (echo, passes) in [(Echo::SplitBytes, true), (Echo::Text, false)] {
            // The handshake's verification.
            let (host_side, cartridge_side) = tokio::io::duplex(64 * 1024);
            let (host_r, host_w) = tokio::io::split(host_side);
            let (cart_r, cart_w) = tokio::io::split(cartridge_side);
            let responder = tokio::spawn(async move {
                let mut reader = FrameReader::new(cart_r);
                let mut writer = FrameWriter::new(cart_w);
                answer_identity_probe(&mut reader, &mut writer, echo).await;
            });
            let mut reader = FrameReader::new(host_r);
            let mut writer = FrameWriter::new(host_w);
            let verified = crate::bifaci::io::verify_identity(&mut reader, &mut writer).await;
            responder.await.unwrap();
            match (passes, verified) {
                (true, Ok(())) => {}
                (false, Err(e)) => assert!(e.to_string().contains("Expected bytes chunk"), "{e}"),
                (_, other) => panic!("verify_identity: unexpected {other:?}"),
            }

            // The relay switch's probe when a master joins.
            let (engine_sock, slave_sock) = UnixStream::pair().unwrap();
            let slave = tokio::spawn(async move {
                let (read_half, write_half) = slave_sock.into_split();
                let mut reader = FrameReader::new(BufReader::new(read_half));
                let mut writer = FrameWriter::new(BufWriter::new(write_half));
                let manifest = serde_json::json!({
                    "installed_cartridges": [{
                        "registry_url": null,
                        "channel": "release",
                        "id": "cart",
                        "version": "1.0.0",
                        "sha256": "aa".repeat(32),
                        "runtime_stats": {
                            "running": true,
                            "pools": test_pool_states_json(&[CAP_IDENTITY], 0, 0),
                            "active_request_count": 0,
                            "peer_request_count": 0,
                            "memory_footprint_mb": 0,
                            "memory_rss_mb": 0,
                            "restart_count": 0
                        },
                        "cap_groups": [{
                            "name": "default",
                            "caps": [{"urn": CAP_IDENTITY, "title": "identity", "aliases": ["identity"], "args": []}],
                            "adapter_urns": []
                        }]
                    }]
                });
                writer
                    .write(&Frame::relay_notify(&serde_json::to_vec(&manifest).unwrap(), &Limits::default()))
                    .await
                    .unwrap();
                expect_policy(&mut reader).await;
                answer_identity_probe(&mut reader, &mut writer, echo).await;
                hold_until_hangup(&mut reader).await;
            });
            let joined = RelaySwitch::new(wrap_with_test_ids(vec![engine_sock]), test_fabric_registry(), test_policy()).await;
            let switch = joined.expect("the host joins, whatever its cartridge echoes");
            match (passes, failure_of(&switch, "cart").await) {
                (true, None) => {}
                (false, Some(why)) => assert!(why.message.contains("Expected bytes chunk"), "{}", why.message),
                (_, other) => panic!("the switch's probe: unexpected {other:?}"),
            }
            slave.abort();
        }
    }

    // TEST22116: the engine sends a sequence item split across CHUNKs at
    // max_chunk, as a cartridge's emit_list_item does: a 40-byte item at
    // max_chunk 16 goes as three chunks numbered 0, 1, 2, none longer than 16
    // bytes, whose concatenation is the item, and STREAM_END counts three. A
    // scalar input stream states is_sequence false.
    #[tokio::test]
    async fn test22116_engine_splits_sequence_items_at_max_chunk() {
        use crate::orchestrator::stream_io::send_one_stream;
        const SERVED: &str = "cap:in=\"media:void\";test;out=\"media:void\"";
        let (engine_sock, slave_sock) = UnixStream::pair().unwrap();
        let (frames_tx, frames_rx) = tokio::sync::oneshot::channel::<Vec<Frame>>();
        let slave = tokio::spawn(async move {
            let (mut reader, _writer) = slave_notify_with_identity(
                slave_sock,
                &serde_json::json!(["cap:effect=none", SERVED]),
                &Limits::default(),
            )
            .await;
            let mut frames = Vec::new();
            let mut ends = 0;
            while ends < 2 {
                let frame = reader.read().await.unwrap().expect("the engine's frames");
                if frame.frame_type == FrameType::End {
                    ends += 1;
                }
                frames.push(frame);
            }
            let _ = frames_tx.send(frames);
            hold_until_hangup(&mut reader).await;
        });
        let switch = Arc::new(
            RelaySwitch::new(wrap_with_test_ids(vec![engine_sock]), test_fabric_registry(), test_policy())
                .await
                .unwrap(),
        );

        // One CBOR item of exactly 40 bytes: a byte string of 38 (2-byte header).
        let mut item = Vec::new();
        ciborium::into_writer(&ciborium::Value::Bytes(vec![7u8; 38]), &mut item).unwrap();
        assert_eq!(item.len(), 40);
        let sequence_rid = MessageId::new_uuid();
        switch.send_to_master(Frame::req(sequence_rid.clone(), SERVED, vec![], "application/cbor"), None).await.unwrap();
        send_one_stream(&switch, &sequence_rid, "media:", &item, None, true, 16, None).await.unwrap();
        switch.send_to_master(Frame::end(sequence_rid.clone(), None), None).await.unwrap();
        let scalar_rid = MessageId::new_uuid();
        switch.send_to_master(Frame::req(scalar_rid.clone(), SERVED, vec![], "application/cbor"), None).await.unwrap();
        send_one_stream(&switch, &scalar_rid, "media:", b"abc", None, false, 16, None).await.unwrap();
        switch.send_to_master(Frame::end(scalar_rid.clone(), None), None).await.unwrap();

        let frames = tokio::time::timeout(std::time::Duration::from_secs(5), frames_rx)
            .await
            .expect("the master receives both requests")
            .unwrap();
        let of = |rid: &MessageId| frames.iter().filter(|f| &f.id == rid).cloned().collect::<Vec<_>>();
        let sequence = of(&sequence_rid);
        let chunks: Vec<&Frame> = sequence.iter().filter(|f| f.frame_type == FrameType::Chunk).collect();
        assert_eq!(chunks.len(), 3, "a 40-byte item at max_chunk 16 is three chunks");
        let mut joined = Vec::new();
        for (i, chunk) in chunks.iter().enumerate() {
            assert_eq!(chunk.chunk_index, Some(i as u64));
            let payload = chunk.payload.as_deref().unwrap();
            assert!(payload.len() <= 16, "chunk {i} is {} bytes", payload.len());
            joined.extend_from_slice(payload);
        }
        assert_eq!(joined, item, "the fragments concatenate to the item");
        let stream_end = sequence.iter().find(|f| f.frame_type == FrameType::StreamEnd).unwrap();
        assert_eq!(stream_end.chunk_count, Some(3));
        let sequence_start = sequence.iter().find(|f| f.frame_type == FrameType::StreamStart).unwrap();
        assert_eq!(sequence_start.is_sequence, Some(true));
        let scalar_start = of(&scalar_rid).into_iter().find(|f| f.frame_type == FrameType::StreamStart).unwrap();
        assert_eq!(scalar_start.is_sequence, Some(false), "a scalar input stream states it");

        drop(switch);
        slave.abort();
    }

    // TEST7193: a peer request takes no router admission permit. With the
    // serving cartridge's `all` pool at capacity one and that one permit held
    // by an engine call, a peer REQ for the same cap from another master's
    // cartridge still reaches the serving master at once, while a second
    // engine call stays queued.
    #[tokio::test]
    async fn test7193_peer_request_takes_no_admission_permit() {
        const SERVED: &str = "cap:in=\"media:void\";test;out=\"media:void\"";
        let (engine_sock0, slave_sock0) = UnixStream::pair().unwrap();
        let (engine_sock1, slave_sock1) = UnixStream::pair().unwrap();
        let (engine_seen_tx, engine_seen_rx) = tokio::sync::oneshot::channel();
        let (peer_seen_tx, peer_seen_rx) = tokio::sync::oneshot::channel::<Frame>();
        let (send_peer_tx, send_peer_rx) = tokio::sync::oneshot::channel::<()>();

        let server = tokio::spawn(async move {
            let (mut reader, mut writer) = slave_notify_with_identity(
                slave_sock0,
                &serde_json::json!(["cap:effect=none", SERVED]),
                &Limits::default(),
            )
            .await;
            let capacity_one = serde_json::json!({
                "installed_cartridges": [{
                    "registry_url": null,
                    "channel": "release",
                    "id": "server-cartridge",
                    "version": "0.0.0",
                    "sha256": "0".repeat(64),
                    "runtime_stats": {
                        "running": true,
                        "pools": test_pool_states_json(&["cap:effect=none", SERVED], 1, 0),
                        "active_request_count": 0,
                        "peer_request_count": 0,
                        "memory_footprint_mb": 0,
                        "memory_rss_mb": 0,
                        "restart_count": 0
                    },
                    "cap_groups": [{
                        "name": "test",
                        "caps": [
                            {"urn": "cap:effect=none", "title": "identity", "aliases": ["identity"], "args": []},
                            {"urn": SERVED, "title": "test", "aliases": ["test"], "args": []}
                        ],
                        "adapter_urns": []
                    }]
                }]
            });
            writer
                .write(&Frame::relay_notify(&serde_json::to_vec(&capacity_one).unwrap(), &Limits::default()))
                .await
                .unwrap();
            let mut engine_seen_tx = Some(engine_seen_tx);
            let mut peer_seen_tx = Some(peer_seen_tx);
            while let Ok(Some(frame)) = reader.read().await {
                if frame.frame_type != FrameType::Req {
                    continue;
                }
                if let Some(tx) = engine_seen_tx.take() {
                    let _ = tx.send(());
                } else if let Some(tx) = peer_seen_tx.take() {
                    let _ = tx.send(frame);
                }
            }
        });
        let caller = tokio::spawn(async move {
            let (mut reader, mut writer) = slave_notify_with_identity(
                slave_sock1,
                &serde_json::json!(["cap:effect=none"]),
                &Limits::default(),
            )
            .await;
            send_peer_rx.await.unwrap();
            writer
                .write(&Frame::req(MessageId::new_uuid(), SERVED, vec![], "application/cbor"))
                .await
                .unwrap();
            hold_until_hangup(&mut reader).await;
        });

        let switch = Arc::new(
            RelaySwitch::new(
                wrap_with_test_ids(vec![engine_sock0, engine_sock1]),
                test_fabric_registry(),
                test_policy(),
            )
            .await
            .unwrap(),
        );
        // Consume the capacity update before the engine calls.
        switch.read_from_masters().await.unwrap();

        let (_held, _held_rx) = switch
            .execute_cap(SERVED, vec![], "application/cbor")
            .await
            .unwrap();
        engine_seen_rx.await.unwrap();
        let queued_switch = switch.clone();
        let second_call = tokio::spawn(async move {
            queued_switch.execute_cap(SERVED, vec![], "application/cbor").await
        });
        tokio::task::yield_now().await;
        assert!(!second_call.is_finished(), "the second engine call waits for the one permit");

        send_peer_tx.send(()).unwrap();
        let peer = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            let mut peer_seen_rx = peer_seen_rx;
            loop {
                switch.pump_one().await.unwrap();
                match peer_seen_rx.try_recv() {
                    Ok(frame) => break frame,
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty) => tokio::task::yield_now().await,
                    Err(e) => panic!("the server task ended before the peer REQ arrived: {e}"),
                }
            }
        })
        .await
        .expect("the peer REQ reaches the serving master while the only permit is held");
        let peer_cap = crate::CapUrn::from_string(peer.cap.as_deref().expect("a REQ names its cap")).unwrap();
        assert!(peer_cap.is_equivalent(&crate::CapUrn::from_string(SERVED).unwrap()), "{peer_cap}");
        assert!(!second_call.is_finished(), "the second engine call still waits");

        second_call.abort();
        drop(switch);
        server.abort();
        caller.abort();
    }

    // TEST7420: one master carries two cartridges that serve one cap. Each
    // call is addressed to the cartridge the router chooses, the first
    // attached, by its full identity, and admitted against that cartridge's
    // pools: with its `all` pool of one held, a second call waits, though the
    // other cartridge's pool is free.
    #[tokio::test]
    async fn test7420_two_cartridges_on_one_master_serve_one_cap_and_each_call_is_addressed_and_admitted_on_the_chosen_one() {
        const SERVED: &str = "cap:in=\"media:void\";stamp;out=\"media:void\"";
        fn cartridge(id: &str, sha256: &str, all: u64) -> serde_json::Value {
            serde_json::json!({
                "registry_url": null,
                "channel": "release",
                "id": id,
                "version": "1.0.0",
                "sha256": sha256,
                "runtime_stats": {
                    "running": true,
                    "pools": test_pool_states_json(&["cap:effect=none", SERVED], all, 0),
                    "active_request_count": 0,
                    "peer_request_count": 0,
                    "memory_footprint_mb": 0,
                    "memory_rss_mb": 0,
                    "restart_count": 0
                },
                "cap_groups": [{
                    "name": "stamp",
                    "caps": [
                        {"urn": "cap:effect=none", "title": "identity", "aliases": ["identity"], "args": []},
                        {"urn": SERVED, "title": "stamp", "aliases": ["stamp"], "args": []}
                    ],
                    "adapter_urns": []
                }]
            })
        }
        let first_sha = "a".repeat(64);
        let second_sha = "b".repeat(64);

        let (engine_sock, slave_sock) = UnixStream::pair().unwrap();
        let (req_tx, mut req_rx) = tokio::sync::mpsc::unbounded_channel::<Frame>();
        let master = tokio::spawn({
            let roster = serde_json::json!({
                "installed_cartridges": [
                    cartridge("stamper-a", &first_sha, 1),
                    cartridge("stamper-b", &second_sha, 8),
                ]
            });
            async move {
                let (mut reader, mut writer) = slave_notify_with_identity(
                    slave_sock,
                    &serde_json::json!(["cap:effect=none"]),
                    &Limits::default(),
                )
                .await;
                writer
                    .write(&Frame::relay_notify(&serde_json::to_vec(&roster).unwrap(), &Limits::default()))
                    .await
                    .unwrap();
                while let Ok(Some(frame)) = reader.read().await {
                    if frame.frame_type == FrameType::Req {
                        let _ = req_tx.send(frame);
                    }
                }
            }
        });

        let switch = Arc::new(
            RelaySwitch::new(wrap_with_test_ids(vec![engine_sock]), test_fabric_registry(), test_policy())
                .await
                .unwrap(),
        );
        // Consume the two-cartridge roster before the engine calls.
        switch.read_from_masters().await.unwrap();

        let (_first, _first_rx) = switch.execute_cap(SERVED, vec![], "application/cbor").await.unwrap();
        let req = tokio::time::timeout(std::time::Duration::from_secs(2), req_rx.recv())
            .await
            .expect("the first call reaches the master")
            .expect("the master is connected");
        let named = req
            .meta
            .as_ref()
            .and_then(|meta| meta.get(TARGET_CARTRIDGE_META))
            .expect("the switch names the cartridge the call is addressed to");
        assert_eq!(
            CartridgeAddress::from_meta(named).unwrap(),
            CartridgeAddress {
                registry_url: None,
                channel: crate::bifaci::cartridge_repo::CartridgeChannel::Release,
                id: "stamper-a".to_string(),
                version: "1.0.0".to_string(),
                sha256: first_sha.clone(),
            },
            "the call is addressed to the first attached cartridge"
        );

        let queued_switch = switch.clone();
        let second_call =
            tokio::spawn(async move { queued_switch.execute_cap(SERVED, vec![], "application/cbor").await });
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(
            !second_call.is_finished(),
            "the second call waits for the chosen cartridge's one permit, though the other cartridge is free"
        );
        assert!(req_rx.try_recv().is_err(), "no second call reaches the master");

        second_call.abort();
        drop(switch);
        master.abort();
    }

    // TEST7424: whether a host is ready, and which of its cartridges is checked
    // next. The first attached one is, in attach order, past those the host
    // refused (a twin of one identity among them); one that did not pass is not
    // attached, and the next is checked. The host is ready with the first that
    // passes, and with none left to check; it is not when it answered no check.
    #[test]
    fn test7424_a_host_is_checked_by_its_attached_cartridges_in_turn() {
        fn record(id: &str, sha256: &str, refused: Option<CartridgeAttachmentErrorKind>) -> InstalledCartridgeRecord {
            let mut record: InstalledCartridgeRecord = serde_json::from_value(serde_json::json!({
                "registry_url": null,
                "channel": "release",
                "id": id,
                "version": "1.0.0",
                "sha256": sha256,
                "cap_groups": []
            }))
            .expect("the record parses");
            record.attachment_error = refused.map(|kind| CartridgeAttachmentError {
                kind,
                message: format!("{id} is refused"),
                detected_at_unix_seconds: 0,
            });
            record
        }
        let twin = record("twin", &"a".repeat(64), Some(CartridgeAttachmentErrorKind::Duplicate));
        let first = record("first", &"b".repeat(64), None);
        let second = record("second", &"c".repeat(64), None);

        let check = |cartridge: &InstalledCartridgeRecord| HostReadiness::Check(CartridgeAddress::of(cartridge));

        let host = [twin.clone(), twin.clone(), first.clone(), second.clone()];
        assert_eq!(host_readiness(&host, &[]), check(&first), "the first attached, past the refused twins");
        assert_eq!(host_readiness(&[second.clone(), first.clone()], &[]), check(&second), "attach order decides, not the identity");
        assert_eq!(host_readiness(&host, &[Checked::Passed]), HostReadiness::Ready, "one that passes is enough");
        assert_eq!(host_readiness(&[twin.clone(), twin.clone()], &[]), HostReadiness::Ready, "nothing attached is not checked");

        let mut failed = FailedChecks::default();
        let mut host = host;
        for outcome in [Checked::Failed, Checked::Silent] {
            failed.add(CartridgeAddress::of(&first), "it answered wrongly");
            failed.mark(&mut host);
            assert_eq!(host_readiness(&host, &[outcome]), check(&second), "the next is checked, whatever the first came to");
        }
        assert_eq!(host[2].attachment_error.as_ref().unwrap().message, "it answered wrongly");
        assert_eq!(host[0].attachment_error.as_ref().unwrap().message, "twin is refused", "the host's own reason stands");
        failed.add(CartridgeAddress::of(&second), "it answered wrongly too");
        failed.mark(&mut host);
        assert_eq!(host_readiness(&host, &[Checked::Silent, Checked::Failed]), HostReadiness::Ready, "none is left, and the host answers");
        assert_eq!(host_readiness(&host, &[Checked::Silent, Checked::Silent]), HostReadiness::Unanswered);

        // The host goes on listing the first as attached, and no longer lists the second.
        let mut again = [first.clone()];
        failed.mark(&mut again);
        assert!(again[0].attachment_error.is_some(), "it stays failed");
        let mut back = [second];
        failed.mark(&mut back);
        assert!(back[0].attachment_error.is_none(), "one that was removed and comes back is checked anew");
    }

    // TEST7113: a capacity-one cartridge owns only the active body. If that
    // invocation dies, its ERR releases the slot and the next queued body is
    // dispatched; the queued body is not failed as pending work of the dead
    // process.
    #[tokio::test]
    async fn test7113_cartridge_loss_releases_next_engine_invocation() {
        let (engine_sock, slave_sock) = UnixStream::pair().unwrap();
        let (first_seen_tx, first_seen_rx) = tokio::sync::oneshot::channel();
        let (fail_first_tx, fail_first_rx) = tokio::sync::oneshot::channel();
        let (second_seen_tx, second_seen_rx) = tokio::sync::oneshot::channel();

        let slave = tokio::spawn(async move {
            let (mut reader, mut writer) = slave_notify_with_identity(
                slave_sock,
                &serde_json::json!(["cap:effect=none"]),
                &Limits::default(),
            )
            .await;

            let capacity_update = serde_json::json!({
                "installed_cartridges": [{
                    "registry_url": null,
                    "channel": "release",
                    "id": "test-cartridge",
                    "version": "0.0.0",
                    "sha256": unique_test_sha256(),
                    "runtime_stats": {
                        "running": true,
                        "pools": test_pool_states_json(&["cap:effect=none"], 1, 1),
                        "active_request_count": 1,
                        "peer_request_count": 0,
                        "memory_footprint_mb": 0,
                        "memory_rss_mb": 0,
                        "restart_count": 0
                    },
                    "cap_groups": [{
                        "name": "test",
                        "caps": [{
                            "urn": "cap:effect=none",
                            "title": "test",
                            "aliases": ["test"],
                            "args": []
                        }],
                        "adapter_urns": []
                    }]
                }]
            });
            writer
                .write(&Frame::relay_notify(
                    &serde_json::to_vec(&capacity_update).unwrap(),
                    &Limits::default(),
                ))
                .await
                .unwrap();

            let first = loop {
                let frame = reader.read().await.unwrap().expect("first request");
                if frame.frame_type == FrameType::Req {
                    break frame;
                }
            };
            first_seen_tx.send(()).unwrap();
            fail_first_rx.await.unwrap();
            let mut died = Frame::err(
                first.id,
                "CARTRIDGE_DIED",
                crate::AttributionClass::Environment,
                "active cartridge process exited",
                None,
            );
            died.routing_id = first.routing_id;
            writer.write(&died).await.unwrap();

            let second = loop {
                let frame = reader.read().await.unwrap().expect("second request");
                if frame.frame_type == FrameType::Req {
                    break frame;
                }
            };
            second_seen_tx.send(()).unwrap();
            let mut end = Frame::end(second.id, None);
            end.routing_id = second.routing_id;
            writer.write(&end).await.unwrap();
        });

        let switch = Arc::new(
            RelaySwitch::new(
                wrap_with_test_ids(vec![engine_sock]),
                test_fabric_registry(),
                test_policy(),
            )
            .await
            .unwrap(),
        );
        // Consume the capacity update before starting the two invocations.
        switch.read_from_masters().await.unwrap();

        let (_first_rid, mut first_rx) = switch
            .execute_cap("cap:effect=none", vec![], "application/cbor")
            .await
            .unwrap();
        first_seen_rx.await.unwrap();

        let queued_switch = switch.clone();
        let second_call = tokio::spawn(async move {
            queued_switch
                .execute_cap("cap:effect=none", vec![], "application/cbor")
                .await
        });
        tokio::task::yield_now().await;
        assert!(
            !second_call.is_finished(),
            "the second body must remain outside the capacity-one process"
        );

        fail_first_tx.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                switch.pump_one().await.unwrap();
                if !first_rx.is_empty() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("active failure must be routed to its body");
        let failed = first_rx
            .recv()
            .await
            .expect("first body receives terminal ERR");
        assert_eq!(failed.frame_type, FrameType::Err);
        assert_eq!(failed.error_code(), Some("CARTRIDGE_DIED"));

        let (_second_rid, mut second_rx) =
            tokio::time::timeout(std::time::Duration::from_secs(1), second_call)
                .await
                .expect("the failed body must release the next admission slot")
                .expect("second invocation task must not fail")
                .expect("second invocation must register");
        second_seen_rx.await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                switch.pump_one().await.unwrap();
                if !second_rx.is_empty() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("replacement request must receive its terminal frame");
        assert_eq!(
            second_rx
                .recv()
                .await
                .expect("replacement request completes")
                .frame_type,
            FrameType::End
        );
        slave.await.unwrap();
    }

    /// Test slave for the DEFERRED runtime-identity-probe path. Sends an
    /// EMPTY initial RelayNotify (so `RelaySwitch::new` skips synchronous
    /// verification and the master joins capless+healthy), then a populated
    /// RelayNotify carrying `caps_json` (the empty→non-empty transition the
    /// relay must re-verify before routing). It then answers the runtime
    /// identity probe: if `succeed`, it echoes the probe's nonce back on the
    /// same flow (probe passes → master flips healthy → caps routable); if
    /// `!succeed`, it replies ERR (probe fails → the cartridge is not attached,
    /// its caps held back). Mirrors what a real CartridgeHost does when a cartridge
    /// attaches AFTER the host first connected.
    async fn slave_deferred_identity(
        socket: UnixStream,
        caps_json: &serde_json::Value,
        limits: &Limits,
        succeed: bool,
    ) {
        slave_deferred_identity_after(socket, caps_json, limits, succeed, std::time::Duration::ZERO).await
    }

    /// `slave_deferred_identity` whose echo comes `starting` after the probe
    /// has arrived, as from a host whose cartridge takes that long to start.
    async fn slave_deferred_identity_after(
        socket: UnixStream,
        caps_json: &serde_json::Value,
        limits: &Limits,
        succeed: bool,
        starting: std::time::Duration,
    ) {
        if let Some((mut reader, _writer)) =
            slave_deferred_identity_until_probed(socket, caps_json, limits, succeed, starting).await
        {
            hold_until_hangup(&mut reader).await;
        }
    }

    /// The RelayNotify payload of a host with one cartridge whose one cap
    /// group carries `caps_json` (a JSON array of cap URN strings).
    fn one_cartridge_notify_payload(caps_json: &serde_json::Value) -> serde_json::Value {
        let cap_urns_array = caps_json
            .as_array()
            .expect("caps_json must be a JSON array of cap URN strings");
        let group_caps: Vec<serde_json::Value> = cap_urns_array
            .iter()
            .map(|v| {
                let urn = v.as_str().expect("cap URN must be a string").to_string();
                serde_json::json!({ "urn": urn, "title": "test", "aliases": ["test"], "args": [] })
            })
            .collect();
        serde_json::json!({
            "installed_cartridges": [
                {
                    "registry_url": null,
                    "channel": "release",
                    "id": "test-cartridge",
                    "version": "0.0.0",
                    "sha256": unique_test_sha256(),
                    "runtime_stats": {
                        "running": true,
                        "pools": test_pool_states_json(
                            &cap_urns_array
                                .iter()
                                .map(|v| v.as_str().expect("cap URN must be a string"))
                                .collect::<Vec<_>>(),
                            0,
                            0,
                        ),
                        "active_request_count": 0,
                        "peer_request_count": 0,
                        "memory_footprint_mb": 0,
                        "memory_rss_mb": 0,
                        "restart_count": 0
                    },
                    "cap_groups": [
                        { "name": "test", "caps": group_caps, "adapter_urns": [] }
                    ],
                }
            ],
        })
    }

    /// `slave_deferred_identity` up to its answer to the identity probe: the
    /// host's reader and writer once it has echoed the probe (`succeed`), so
    /// a test can go on as the host; `None` once it has refused it.
    async fn slave_deferred_identity_until_probed(
        socket: UnixStream,
        caps_json: &serde_json::Value,
        limits: &Limits,
        succeed: bool,
        starting: std::time::Duration,
    ) -> Option<(
        FrameReader<BufReader<crate::bifaci::local_socket::OwnedReadHalf>>,
        FrameWriter<BufWriter<crate::bifaci::local_socket::OwnedWriteHalf>>,
    )> {
        let (read_half, write_half) = socket.into_split();
        let mut reader = FrameReader::new(BufReader::new(read_half));
        let mut writer = FrameWriter::new(BufWriter::new(write_half));

        // 1. Empty initial RelayNotify — new() skips the synchronous probe.
        let empty = serde_json::json!({ "installed_cartridges": [] });
        writer
            .write(&Frame::relay_notify(
                &serde_json::to_vec(&empty).unwrap(),
                limits,
            ))
            .await
            .unwrap();
        expect_policy(&mut reader).await;

        // 2. Populated RelayNotify — the empty→non-empty transition.
        let notify_payload = one_cartridge_notify_payload(caps_json);
        writer
            .write(&Frame::relay_notify(
                &serde_json::to_vec(&notify_payload).unwrap(),
                limits,
            ))
            .await
            .unwrap();

        // 3. Answer the runtime identity probe.
        let mut probe_rid = None;
        let mut probe_xid = None;
        let mut nonce: Vec<u8> = Vec::new();
        loop {
            let f = match reader.read().await {
                Ok(Some(f)) => f,
                _ => return None,
            };
            match f.frame_type {
                FrameType::Req => {
                    probe_rid = Some(f.id.clone());
                    probe_xid = f.routing_id.clone();
                    if !succeed {
                        // Broken identity handler: reply ERR on the same flow.
                        let mut err = Frame::err(
                            f.id.clone(),
                            "BROKEN",
                            crate::AttributionClass::Internal,
                            "test cartridge",
                            None,
                        );
                        err.routing_id = f.routing_id.clone();
                        let _ = writer.write(&err).await;
                        hold_until_hangup(&mut reader).await;
                        return None;
                    }
                }
                FrameType::Chunk => nonce.extend(f.payload.unwrap_or_default()),
                FrameType::End => {
                    // Echo the nonce back on the probe's flow → probe passes.
                    tokio::time::sleep(starting).await;
                    let rid = probe_rid.clone().expect("probe REQ must precede END");
                    let stream_id = "identity-echo".to_string();
                    let mut ss = Frame::stream_start(
                        rid.clone(),
                        stream_id.clone(),
                        "media:".to_string(),
                        None,
                    );
                    ss.routing_id = probe_xid.clone();
                    let checksum = Frame::compute_checksum(&nonce);
                    let mut chunk = Frame::chunk(
                        rid.clone(),
                        stream_id.clone(),
                        0,
                        nonce.clone(),
                        0,
                        checksum,
                    );
                    chunk.routing_id = probe_xid.clone();
                    let mut se = Frame::stream_end(rid.clone(), stream_id, 1);
                    se.routing_id = probe_xid.clone();
                    let mut end = Frame::end(rid, None);
                    end.routing_id = probe_xid.clone();
                    for fr in [ss, chunk, se, end] {
                        writer.write(&fr).await.unwrap();
                    }
                    return Some((reader, writer));
                }
                _ => {}
            }
        }
    }

    // TEST429: Cap routing logic (find_master_for_cap)
    #[tokio::test]
    async fn test429_find_master_for_cap() {
        let (engine_sock1, slave_sock1) = UnixStream::pair().unwrap();
        let (engine_sock2, slave_sock2) = UnixStream::pair().unwrap();

        // Spawn slave 1 (identity cap only)
        tokio::spawn(async move {
            slave_notify_with_identity(
                slave_sock1,
                &serde_json::json!(["cap:effect=none"]),
                &Limits::default(),
            )
            .await;
        });

        // Spawn slave 2 (identity + double cap)
        tokio::spawn(async move {
            slave_notify_with_identity(
                slave_sock2,
                &serde_json::json!([
                    "cap:effect=none",
                    "cap:in=\"media:void\";double;out=\"media:void\""
                ]),
                &Limits::default(),
            )
            .await;
        });

        // Constructor reads RelayNotify + verifies identity for both masters
        let switch = RelaySwitch::new(
            wrap_with_test_ids(vec![engine_sock1, engine_sock2]),
            test_fabric_registry(),
            test_policy(),
        )
        .await
        .unwrap();

        // Verify routing (caps already populated during construction)
        assert_eq!(
            switch.find_master_for_cap(&test_cap("cap:effect=none"), None).await,
            Some(0)
        );
        assert_eq!(
            switch
                .find_master_for_cap(&test_cap("cap:in=\"media:void\";double;out=\"media:void\""), None)
                .await,
            Some(1)
        );
        assert_eq!(
            switch
                .find_master_for_cap(&test_cap("cap:in=\"media:void\";unknown;out=\"media:void\""), None)
                .await,
            None
        );

        // Verify aggregate capabilities (plain JSON array)
        let cap_list: Vec<String> = serde_json::from_slice(&switch.capabilities().await).unwrap();
        assert_eq!(cap_list.len(), 2);
    }

    // TEST426: Single master REQ/response routing
    #[tokio::test]
    async fn test426_single_master_req_response() {
        let (engine_sock, slave_sock) = UnixStream::pair().unwrap();

        tokio::spawn(async move {
            let mut seq = SeqAssigner::new();
            let (mut reader, mut writer) = slave_notify_with_identity(
                slave_sock,
                &serde_json::json!(["cap:effect=none"]),
                &Limits::default(),
            )
            .await;

            // Read REQ frame
            let (req_id, xid) = if let Some(frame) = reader.read().await.unwrap() {
                if frame.frame_type == FrameType::Req {
                    (Some(frame.id.clone()), frame.routing_id.clone())
                } else {
                    (None, None)
                }
            } else {
                (None, None)
            };

            // Read END frame
            if let Some(frame) = reader.read().await.unwrap() {
                if frame.frame_type == FrameType::End && req_id.is_some() {
                    let rid = req_id.unwrap();
                    let xid_clone = xid.clone();
                    let mut response = Frame::end(rid.clone(), Some(vec![42]));
                    response.routing_id = xid;
                    seq.assign(&mut response);
                    writer.write(&response).await.unwrap();
                    seq.remove(&FlowKey {
                        rid: rid.clone(),
                        xid: xid_clone,
                    });
                }
            }
        });

        let switch = RelaySwitch::new(
            wrap_with_test_ids(vec![engine_sock]),
            test_fabric_registry(),
            test_policy(),
        )
        .await
        .unwrap();

        // Send REQ + END (caps already populated from construction)
        let req_id = MessageId::Uint(1);
        let req = Frame::req(
            req_id.clone(),
            "cap:effect=none",
            vec![1, 2, 3],
            "text/plain",
        );
        switch.send_to_master(req, None).await.unwrap();
        let end = Frame::end(req_id.clone(), None);
        switch.send_to_master(end, None).await.unwrap();

        let response = switch.read_from_masters().await.unwrap().unwrap();
        assert_eq!(response.frame_type, FrameType::End);
        assert_eq!(response.id, MessageId::Uint(1));
        assert_eq!(response.payload, Some(vec![42]));
    }

    // TEST427: Multi-master cap routing
    #[tokio::test]
    async fn test427_multi_master_cap_routing() {
        let (engine_sock1, slave_sock1) = UnixStream::pair().unwrap();
        let (engine_sock2, slave_sock2) = UnixStream::pair().unwrap();

        tokio::spawn(async move {
            let mut seq = SeqAssigner::new();
            let (mut reader, mut writer) = slave_notify_with_identity(
                slave_sock1,
                &serde_json::json!(["cap:effect=none"]),
                &Limits::default(),
            )
            .await;
            loop {
                match reader.read().await.unwrap() {
                    Some(frame) if frame.frame_type == FrameType::Req => {
                        let rid = frame.id.clone();
                        let xid = frame.routing_id.clone();
                        let mut response = Frame::end(rid.clone(), Some(vec![1]));
                        response.routing_id = xid.clone();
                        seq.assign(&mut response);
                        writer.write(&response).await.unwrap();
                        seq.remove(&FlowKey {
                            rid: rid.clone(),
                            xid,
                        });
                    }
                    Some(frame) if frame.frame_type == FrameType::End => {}
                    None => break,
                    _ => {}
                }
            }
        });

        tokio::spawn(async move {
            let mut seq = SeqAssigner::new();
            let (mut reader, mut writer) = slave_notify_with_identity(
                slave_sock2,
                &serde_json::json!([
                    "cap:effect=none",
                    "cap:in=\"media:void\";double;out=\"media:void\""
                ]),
                &Limits::default(),
            )
            .await;
            loop {
                match reader.read().await.unwrap() {
                    Some(frame) if frame.frame_type == FrameType::Req => {
                        let rid = frame.id.clone();
                        let xid = frame.routing_id.clone();
                        let mut response = Frame::end(rid.clone(), Some(vec![2]));
                        response.routing_id = xid.clone();
                        seq.assign(&mut response);
                        writer.write(&response).await.unwrap();
                        seq.remove(&FlowKey {
                            rid: rid.clone(),
                            xid,
                        });
                    }
                    Some(frame) if frame.frame_type == FrameType::End => {}
                    None => break,
                    _ => {}
                }
            }
        });

        let switch = RelaySwitch::new(
            wrap_with_test_ids(vec![engine_sock1, engine_sock2]),
            test_fabric_registry(),
            test_policy(),
        )
        .await
        .unwrap();

        // Caps already populated from construction — send requests directly
        let req1_id = MessageId::Uint(1);
        switch
            .send_to_master(
                Frame::req(req1_id.clone(), "cap:effect=none", vec![], "text/plain"),
                None,
            )
            .await
            .unwrap();
        switch
            .send_to_master(Frame::end(req1_id, None), None)
            .await
            .unwrap();
        let resp1 = switch.read_from_masters().await.unwrap().unwrap();
        assert_eq!(resp1.payload, Some(vec![1]));

        let req2_id = MessageId::Uint(2);
        switch
            .send_to_master(
                Frame::req(
                    req2_id.clone(),
                    "cap:in=\"media:void\";double;out=\"media:void\"",
                    vec![],
                    "text/plain",
                ),
                None,
            )
            .await
            .unwrap();
        switch
            .send_to_master(Frame::end(req2_id, None), None)
            .await
            .unwrap();
        let resp2 = switch.read_from_masters().await.unwrap().unwrap();
        assert_eq!(resp2.payload, Some(vec![2]));
    }

    // TEST428: Unknown cap returns error
    #[tokio::test]
    async fn test428_unknown_cap_returns_error() {
        let (engine_sock, slave_sock) = UnixStream::pair().unwrap();

        tokio::spawn(async move {
            slave_notify_with_identity(
                slave_sock,
                &serde_json::json!(["cap:effect=none"]),
                &Limits::default(),
            )
            .await;
        });

        let switch = RelaySwitch::new(
            wrap_with_test_ids(vec![engine_sock]),
            test_fabric_registry(),
            test_policy(),
        )
        .await
        .unwrap();

        let req = Frame::req(
            MessageId::Uint(1),
            "cap:in=\"media:void\";unknown;out=\"media:void\"",
            vec![],
            "text/plain",
        );
        let result = switch.send_to_master(req, None).await;
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            RelaySwitchError::NoHandler(_)
        ));
    }

    // TEST430: Tie-breaking (same cap on multiple masters - first match wins, routing is consistent)
    #[tokio::test]
    async fn test430_tie_breaking_same_cap_multiple_masters() {
        let same_cap = "cap:effect=none";

        let (engine_sock1, slave_sock1) = UnixStream::pair().unwrap();
        let (engine_sock2, slave_sock2) = UnixStream::pair().unwrap();

        tokio::spawn(async move {
            let mut seq = SeqAssigner::new();
            let (mut reader, mut writer) = slave_notify_with_identity(
                slave_sock1,
                &serde_json::json!([same_cap]),
                &Limits::default(),
            )
            .await;
            loop {
                match reader.read().await.unwrap() {
                    Some(frame) if frame.frame_type == FrameType::Req => {
                        let rid = frame.id.clone();
                        let xid = frame.routing_id.clone();
                        let mut response = Frame::end(rid.clone(), Some(vec![1]));
                        response.routing_id = xid.clone();
                        seq.assign(&mut response);
                        writer.write(&response).await.unwrap();
                        seq.remove(&FlowKey {
                            rid: rid.clone(),
                            xid,
                        });
                    }
                    Some(frame) if frame.frame_type == FrameType::End => {}
                    None => break,
                    _ => {}
                }
            }
        });

        tokio::spawn(async move {
            let mut seq = SeqAssigner::new();
            let (mut reader, mut writer) = slave_notify_with_identity(
                slave_sock2,
                &serde_json::json!([same_cap]),
                &Limits::default(),
            )
            .await;
            loop {
                match reader.read().await.unwrap() {
                    Some(frame) if frame.frame_type == FrameType::Req => {
                        let rid = frame.id.clone();
                        let xid = frame.routing_id.clone();
                        let mut response = Frame::end(rid.clone(), Some(vec![2]));
                        response.routing_id = xid.clone();
                        seq.assign(&mut response);
                        writer.write(&response).await.unwrap();
                        seq.remove(&FlowKey {
                            rid: rid.clone(),
                            xid,
                        });
                    }
                    Some(frame) if frame.frame_type == FrameType::End => {}
                    None => break,
                    _ => {}
                }
            }
        });

        let switch = RelaySwitch::new(
            wrap_with_test_ids(vec![engine_sock1, engine_sock2]),
            test_fabric_registry(),
            test_policy(),
        )
        .await
        .unwrap();

        // First request — should go to master 0 (first match)
        let req1_id = MessageId::Uint(1);
        switch
            .send_to_master(
                Frame::req(req1_id.clone(), same_cap, vec![], "text/plain"),
                None,
            )
            .await
            .unwrap();
        switch
            .send_to_master(Frame::end(req1_id, None), None)
            .await
            .unwrap();
        let resp1 = switch.read_from_masters().await.unwrap().unwrap();
        assert_eq!(resp1.payload, Some(vec![1]));

        // Second request — should ALSO go to master 0 (consistent routing)
        let req2_id = MessageId::Uint(2);
        switch
            .send_to_master(
                Frame::req(req2_id.clone(), same_cap, vec![], "text/plain"),
                None,
            )
            .await
            .unwrap();
        switch
            .send_to_master(Frame::end(req2_id, None), None)
            .await
            .unwrap();
        let resp2 = switch.read_from_masters().await.unwrap().unwrap();
        assert_eq!(resp2.payload, Some(vec![1]));
    }

    // TEST431: Continuation frame routing (CHUNK, END follow REQ)
    #[tokio::test]
    async fn test431_continuation_frame_routing() {
        let (engine_sock, slave_sock) = UnixStream::pair().unwrap();

        tokio::spawn(async move {
            let mut seq = SeqAssigner::new();
            let (mut reader, mut writer) = slave_notify_with_identity(
                slave_sock,
                &serde_json::json!([
                    "cap:effect=none",
                    "cap:in=\"media:void\";test;out=\"media:void\""
                ]),
                &Limits::default(),
            )
            .await;

            let req = reader.read().await.unwrap().unwrap();
            assert_eq!(req.frame_type, FrameType::Req);
            let xid = req.routing_id.clone();

            let chunk = reader.read().await.unwrap().unwrap();
            assert_eq!(chunk.frame_type, FrameType::Chunk);
            assert_eq!(chunk.id, req.id);

            let end = reader.read().await.unwrap().unwrap();
            assert_eq!(end.frame_type, FrameType::End);
            assert_eq!(end.id, req.id);

            let rid = req.id.clone();
            let xid_clone = xid.clone();
            let mut response = Frame::end(rid.clone(), Some(vec![42]));
            response.routing_id = xid;
            seq.assign(&mut response);
            writer.write(&response).await.unwrap();
            seq.remove(&FlowKey {
                rid: rid.clone(),
                xid: xid_clone,
            });
        });

        let switch = RelaySwitch::new(
            wrap_with_test_ids(vec![engine_sock]),
            test_fabric_registry(),
            test_policy(),
        )
        .await
        .unwrap();

        let req_id = MessageId::Uint(1);
        switch
            .send_to_master(
                Frame::req(
                    req_id.clone(),
                    "cap:in=\"media:void\";test;out=\"media:void\"",
                    vec![],
                    "text/plain",
                ),
                None,
            )
            .await
            .unwrap();
        let payload = vec![1, 2, 3];
        let checksum = Frame::compute_checksum(&payload);
        switch
            .send_to_master(
                Frame::chunk(
                    req_id.clone(),
                    "stream1".to_string(),
                    0,
                    payload,
                    0,
                    checksum,
                ),
                None,
            )
            .await
            .unwrap();
        switch
            .send_to_master(Frame::end(req_id.clone(), None), None)
            .await
            .unwrap();

        let response = switch.read_from_masters().await.unwrap().unwrap();
        assert_eq!(response.frame_type, FrameType::End);
        assert_eq!(response.payload, Some(vec![42]));
    }

    // TEST432: Empty masters list creates empty switch, add_master works
    #[tokio::test]
    async fn test432_empty_masters_allowed() {
        let switch = RelaySwitch::new(wrap_with_test_ids(vec![]), test_fabric_registry(), test_policy())
            .await
            .unwrap();

        // Empty switch has no caps
        let caps: Vec<String> = serde_json::from_slice(&switch.capabilities().await).unwrap();
        assert!(caps.is_empty(), "empty switch should have no caps");

        // No handler for any cap
        assert_eq!(
            switch.find_master_for_cap(&test_cap("cap:effect=none"), None).await,
            None
        );
    }

    // TEST433: Capability aggregation deduplicates caps
    #[tokio::test]
    async fn test433_capability_aggregation_deduplicates() {
        let (engine_sock1, slave_sock1) = UnixStream::pair().unwrap();
        let (engine_sock2, slave_sock2) = UnixStream::pair().unwrap();

        tokio::spawn(async move {
            slave_notify_with_identity(
                slave_sock1,
                &serde_json::json!([
                    "cap:effect=none",
                    "cap:in=\"media:void\";double;out=\"media:void\""
                ]),
                &Limits::default(),
            )
            .await;
        });

        tokio::spawn(async move {
            slave_notify_with_identity(
                slave_sock2,
                &serde_json::json!([
                    "cap:effect=none",
                    "cap:in=\"media:void\";triple;out=\"media:void\""
                ]),
                &Limits::default(),
            )
            .await;
        });

        let switch = RelaySwitch::new(
            wrap_with_test_ids(vec![engine_sock1, engine_sock2]),
            test_fabric_registry(),
            test_policy(),
        )
        .await
        .unwrap();

        // Caps already populated during construction (plain JSON array
        // of canonical cap URN strings — alphabetical tag order, no
        // unnecessary quoting, `cap:effect=none` for the identity cap).
        let mut cap_list: Vec<String> =
            serde_json::from_slice(&switch.capabilities().await).unwrap();
        cap_list.sort();

        assert_eq!(cap_list.len(), 3);
        assert!(cap_list.contains(&"cap:double;in=media:void;out=media:void".to_string()));
        assert!(cap_list.contains(&crate::standard::caps::CAP_IDENTITY.to_string()));
        assert!(cap_list.contains(&"cap:in=media:void;out=media:void;triple".to_string()));
    }

    // TEST434: Limits negotiation takes minimum
    #[tokio::test]
    async fn test434_limits_negotiation_minimum() {
        let (engine_sock1, slave_sock1) = UnixStream::pair().unwrap();
        let (engine_sock2, slave_sock2) = UnixStream::pair().unwrap();

        tokio::spawn(async move {
            slave_notify_with_identity(
                slave_sock1,
                &serde_json::json!(["cap:effect=none"]),
                &Limits {
                    max_frame: 1_000_000,
                    max_chunk: 100_000,
                    ..Limits::default()
                },
            )
            .await;
        });

        tokio::spawn(async move {
            slave_notify_with_identity(
                slave_sock2,
                &serde_json::json!(["cap:effect=none"]),
                &Limits {
                    max_frame: 2_000_000,
                    max_chunk: 50_000,
                    ..Limits::default()
                },
            )
            .await;
        });

        let switch = RelaySwitch::new(
            wrap_with_test_ids(vec![engine_sock1, engine_sock2]),
            test_fabric_registry(),
            test_policy(),
        )
        .await
        .unwrap();

        // Limits already negotiated during construction
        assert_eq!(switch.limits().await.max_frame, 1_000_000);
        assert_eq!(switch.limits().await.max_chunk, 50_000);
    }

    // TEST435: URN matching (exact vs accepts())
    #[tokio::test]
    async fn test435_urn_matching_exact_and_accepts() {
        let registered_cap = "cap:in=\"media:text;utf8\";process;out=\"media:text;utf8\"";

        let (engine_sock, slave_sock) = UnixStream::pair().unwrap();

        tokio::spawn(async move {
            let mut seq = SeqAssigner::new();
            let (mut reader, mut writer) = slave_notify_with_identity(
                slave_sock,
                &serde_json::json!(["cap:effect=none", registered_cap]),
                &Limits::default(),
            )
            .await;
            loop {
                match reader.read().await.unwrap() {
                    Some(frame) if frame.frame_type == FrameType::Req => {
                        let rid = frame.id.clone();
                        let xid = frame.routing_id.clone();
                        let mut response = Frame::end(rid.clone(), Some(vec![42]));
                        response.routing_id = xid.clone();
                        seq.assign(&mut response);
                        writer.write(&response).await.unwrap();
                        seq.remove(&FlowKey {
                            rid: rid.clone(),
                            xid,
                        });
                    }
                    Some(frame) if frame.frame_type == FrameType::End => {}
                    None => break,
                    _ => {}
                }
            }
        });

        let switch = RelaySwitch::new(
            wrap_with_test_ids(vec![engine_sock]),
            test_fabric_registry(),
            test_policy(),
        )
        .await
        .unwrap();

        // Exact match should work
        let req1_id = MessageId::Uint(1);
        switch
            .send_to_master(
                Frame::req(req1_id.clone(), registered_cap, vec![], "text/plain"),
                None,
            )
            .await
            .unwrap();
        switch
            .send_to_master(Frame::end(req1_id, None), None)
            .await
            .unwrap();
        let resp1 = switch.read_from_masters().await.unwrap().unwrap();
        assert_eq!(resp1.payload, Some(vec![42]));

        // Request with more specific input and less specific output SHOULD match
        // Input (contravariant): request's `media:text;utf8;normalized` conforms to candidate's `media:text;utf8`
        // Output (covariant): candidate's `media:text;utf8` conforms to request's `media:text`
        let req2_id = MessageId::Uint(2);
        switch
            .send_to_master(
                Frame::req(
                    req2_id.clone(),
                    "cap:in=\"media:text;utf8;normalized\";process;out=\"media:text\"",
                    vec![],
                    "text/plain",
                ),
                None,
            )
            .await
            .unwrap();
        switch
            .send_to_master(Frame::end(req2_id, None), None)
            .await
            .unwrap();
        let resp2 = switch.read_from_masters().await.unwrap().unwrap();
        assert_eq!(resp2.payload, Some(vec![42]));

        // Request with INCOMPATIBLE input should NOT match (different type family)
        let req3 = Frame::req(
            MessageId::Uint(3),
            "cap:in=\"media:ext=png;image\";process;out=\"media:text\"",
            vec![],
            "text/plain",
        );
        let result = switch.send_to_master(req3, None).await;
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            RelaySwitchError::NoHandler(_)
        ));
    }

    // =========================================================================
    // Preferred cap routing tests
    // =========================================================================

    // TEST437: find_master_for_cap with preferred_cap routes to generic handler
    //
    // With is_dispatchable semantics:
    // - Generic candidate (in=media:) CAN dispatch specific request (in="media:document;ext=pdf")
    //   because media: (wildcard) accepts any input type
    // - Preference routes to preferred among dispatchable candidates
    #[tokio::test]
    async fn test437_preferred_cap_routes_to_generic() {
        let (engine_sock0, slave_sock0) = UnixStream::pair().unwrap();
        let (engine_sock1, slave_sock1) = UnixStream::pair().unwrap();

        // Master 0: generic thumbnail handler (like internal ThumbnailCartridge)
        let generic_cap = "cap:in=media:;generate-thumbnail;out=\"media:ext=png;image;thumbnail\"";
        tokio::spawn(async move {
            slave_notify_with_identity(
                slave_sock0,
                &serde_json::json!(["cap:effect=none", generic_cap]),
                &Limits::default(),
            )
            .await;
        });

        // Master 1: specific thumbnail handler (like pdfcartridge)
        let specific_cap =
            "cap:in=\"media:document;ext=pdf\";generate-thumbnail;out=\"media:ext=png;image;thumbnail\"";
        tokio::spawn(async move {
            slave_notify_with_identity(
                slave_sock1,
                &serde_json::json!(["cap:effect=none", specific_cap]),
                &Limits::default(),
            )
            .await;
        });

        let switch = RelaySwitch::new(
            wrap_with_test_ids(vec![engine_sock0, engine_sock1]),
            test_fabric_registry(),
            test_policy(),
        )
        .await
        .unwrap();

        // Specific request for PDF thumbnail
        let request =
            "cap:in=\"media:document;ext=pdf\";generate-thumbnail;out=\"media:ext=png;image;thumbnail\"";

        // Without preference: routes to master 1 (specific, closest-specificity)
        assert_eq!(switch.find_master_for_cap(&test_cap(request), None).await, Some(1));

        // With preference for generic cap: routes to master 0 (generic, via is_equivalent)
        assert_eq!(
            switch.find_master_for_cap(&test_cap(request), Some(&test_cap(generic_cap))).await,
            Some(0)
        );

        // With preference for specific cap: routes to master 1 (specific, matches preference)
        assert_eq!(
            switch
                .find_master_for_cap(&test_cap(request), Some(&test_cap(specific_cap)))
                .await,
            Some(1)
        );
    }

    // TEST438: find_master_for_cap with preference falls back to closest-specificity
    //          when preferred cap is not in the comparable set
    #[tokio::test]
    async fn test438_preferred_cap_falls_back_when_not_comparable() {
        let (engine_sock, slave_sock) = UnixStream::pair().unwrap();

        // Master 0: only has a specific cap
        let registered =
            "cap:in=\"media:document;ext=pdf\";generate-thumbnail;out=\"media:ext=png;image;thumbnail\"";
        tokio::spawn(async move {
            slave_notify_with_identity(
                slave_sock,
                &serde_json::json!(["cap:effect=none", registered]),
                &Limits::default(),
            )
            .await;
        });

        let switch = RelaySwitch::new(
            wrap_with_test_ids(vec![engine_sock]),
            test_fabric_registry(),
            test_policy(),
        )
        .await
        .unwrap();

        let request =
            "cap:in=\"media:document;ext=pdf\";generate-thumbnail;out=\"media:ext=png;image;thumbnail\"";

        // Preference for an unrelated cap — no equivalent match, falls back to closest-specificity
        let unrelated =
            "cap:in=\"media:enc=utf8;ext=txt;text=prose\";generate-thumbnail;out=\"media:ext=png;image;thumbnail\"";
        assert_eq!(
            switch.find_master_for_cap(&test_cap(request), Some(&test_cap(unrelated))).await,
            Some(0)
        );
    }

    // TEST439: Generic candidate CAN dispatch specific request
    //          (but only matches if no more specific candidate exists)
    //
    // With is_dispatchable: generic candidate (in=media:) CAN handle specific
    // request (in="media:document;ext=pdf") because media: accepts any input type.
    // With preference, can route to generic even when more specific exists.
    #[tokio::test]
    async fn test439_generic_candidate_can_dispatch_specific_request() {
        let (engine_sock, slave_sock) = UnixStream::pair().unwrap();

        // Master 0: only generic handler (in=media: wildcard)
        let generic_cap = "cap:in=media:;generate-thumbnail;out=\"media:ext=png;image;thumbnail\"";
        tokio::spawn(async move {
            slave_notify_with_identity(
                slave_sock,
                &serde_json::json!(["cap:effect=none", generic_cap]),
                &Limits::default(),
            )
            .await;
        });

        let switch = RelaySwitch::new(
            wrap_with_test_ids(vec![engine_sock]),
            test_fabric_registry(),
            test_policy(),
        )
        .await
        .unwrap();

        // Specific PDF request — generic handler CAN dispatch it
        // because candidate's wildcard input (media:) accepts any input type
        let request =
            "cap:in=\"media:document;ext=pdf\";generate-thumbnail;out=\"media:ext=png;image;thumbnail\"";
        assert_eq!(
            switch.find_master_for_cap(&test_cap(request), None).await,
            Some(0),
            "Generic candidate can dispatch specific request as fallback"
        );

        // With preference for generic — routes to master 0
        assert_eq!(
            switch.find_master_for_cap(&test_cap(request), Some(&test_cap(generic_cap))).await,
            Some(0),
            "Preference routes to generic candidate"
        );
    }

    // TEST7431: the router chooses by the proved rule, on parsed caps: of two
    // masters whose caps tie, the first registered, every time; a request
    // whose cap is no cap URN, and one whose preferred cap is none, is a
    // malformed request (INVALID_REQUEST), never one nothing serves; and a
    // master that advertises a cap that is no cap URN is routed to no more,
    // marked unhealthy, its error naming the cap.
    #[tokio::test]
    async fn test7431_the_router_routes_parsed_caps_by_the_proved_choice() {
        use crate::standard::caps::CAP_IDENTITY;
        const SHARED: &str = "cap:in=\"media:void\";shared;out=\"media:void\"";
        let (engine_sock0, slave_sock0) = UnixStream::pair().unwrap();
        let (engine_sock1, slave_sock1) = UnixStream::pair().unwrap();
        for slave in [slave_sock0, slave_sock1] {
            tokio::spawn(async move {
                slave_notify_with_identity(slave, &serde_json::json!([CAP_IDENTITY, SHARED]), &Limits::default())
                    .await;
            });
        }
        let switch = RelaySwitch::new(
            wrap_with_test_ids(vec![engine_sock0, engine_sock1]),
            test_fabric_registry(),
            test_policy(),
        )
        .await
        .unwrap();

        for _ in 0..16 {
            assert_eq!(
                switch.find_master_for_cap(&test_cap(SHARED), None).await,
                Some(0),
                "of caps that tie, the first registered is chosen, every time"
            );
        }

        match switch.execute_cap("not-a-cap", Vec::new(), "application/cbor").await {
            Err(RelaySwitchError::InvalidRequest(message)) => {
                assert!(message.starts_with("'not-a-cap' is no cap URN: "), "{message}")
            }
            other => panic!("a request whose cap is no cap URN is malformed, got {other:?}"),
        }
        match switch
            .register_external_request(MessageId::Uint(1), SHARED, Some("not-a-cap"))
            .await
        {
            Err(RelaySwitchError::InvalidRequest(message)) => {
                assert!(message.starts_with("the preferred cap 'not-a-cap' is no cap URN: "), "{message}")
            }
            other => panic!("a request whose preferred cap is no cap URN is malformed, got {other:?}"),
        }

        // A cartridge whose cap group advertises a cap that is no cap URN.
        let mut malformed = one_cartridge_notify_payload(&serde_json::json!([CAP_IDENTITY, SHARED]));
        malformed["installed_cartridges"][0]["cap_groups"][0]["caps"]
            .as_array_mut()
            .expect("the cap group lists its caps")
            .push(serde_json::json!({ "urn": "not-a-cap", "title": "test", "aliases": ["test"], "args": [] }));
        let refused = switch
            .handle_master_frame(
                0,
                Frame::relay_notify(&serde_json::to_vec(&malformed).unwrap(), &Limits::default()),
            )
            .await
            .expect_err("a RelayNotify naming a cap that is no cap URN is refused");
        assert!(refused.to_string().contains("advertises 'not-a-cap', which is no cap URN"), "{refused}");
        let masters = switch.masters.read().await;
        assert!(!masters[0].healthy.load(Ordering::SeqCst), "the master is unhealthy");
        assert!(
            masters[0].last_error.read().await.as_deref().is_some_and(|e| e.contains("'not-a-cap'")),
            "its error names the cap"
        );
        drop(masters);
        assert_eq!(
            switch.find_master_for_cap(&test_cap(SHARED), None).await,
            Some(1),
            "the malformed master is routed to no more"
        );
    }

    // =========================================================================
    // Identity verification integration tests
    // =========================================================================

    // TEST487: RelaySwitch construction verifies identity through relay chain
    #[tokio::test]
    async fn test487_relay_switch_identity_verification_succeeds() {
        let (engine_sock, slave_sock) = UnixStream::pair().unwrap();

        tokio::spawn(async move {
            slave_notify_with_identity(
                slave_sock,
                &serde_json::json!([
                    "cap:effect=none",
                    "cap:in=\"media:void\";test;out=\"media:void\""
                ]),
                &Limits::default(),
            )
            .await;
        });

        let switch = RelaySwitch::new(
            wrap_with_test_ids(vec![engine_sock]),
            test_fabric_registry(),
            test_policy(),
        )
        .await
        .unwrap();

        // Construction succeeded — caps are populated
        assert_eq!(
            switch.find_master_for_cap(&test_cap("cap:effect=none"), None).await,
            Some(0)
        );
        assert_eq!(
            switch
                .find_master_for_cap(&test_cap("cap:in=\"media:void\";test;out=\"media:void\""), None)
                .await,
            Some(0)
        );
    }

    // TEST12908: the switch gives a master its policy before the identity probe or anything
    // routed, and every later change of it; setting the policy in force sends nothing
    #[tokio::test]
    async fn test12908_switch_gives_each_master_its_policy_and_every_change() {
        use crate::bifaci::policy::{HostPolicy, NetworkPolicy};
        let (engine_sock, slave_sock) = UnixStream::pair().unwrap();
        let (seen_tx, mut seen) = tokio::sync::mpsc::unbounded_channel::<Frame>();
        tokio::spawn(async move {
            // slave_notify_with_identity asserts the policy came first.
            let (mut reader, _writer) =
                slave_notify_with_identity(slave_sock, &serde_json::json!(["cap:effect=none"]), &Limits::default()).await;
            while let Ok(Some(frame)) = reader.read().await {
                if seen_tx.send(frame).is_err() {
                    break;
                }
            }
        });
        let switch = RelaySwitch::new(wrap_with_test_ids(vec![engine_sock]), test_fabric_registry(), test_policy())
            .await
            .unwrap();
        assert_eq!(switch.policy(), test_policy());

        switch.set_policy(test_policy()).await.unwrap();
        switch.set_policy(HostPolicy::new(NetworkPolicy::Offline)).await.unwrap();
        let next = tokio::time::timeout(std::time::Duration::from_secs(5), seen.recv()).await.unwrap().unwrap();
        assert_eq!(next.host_policy(), Some(Ok(HostPolicy::new(NetworkPolicy::Offline))), "the unchanged policy sent nothing");
        assert_eq!(switch.policy(), HostPolicy::new(NetworkPolicy::Offline));
    }

    // TEST488: a host whose only cartridge fails its identity check joins with
    // nothing attached: the cartridge is listed with why, and its cap is not
    // routed.
    #[tokio::test]
    async fn test488_relay_switch_identity_verification_fails() {
        let (engine_sock, slave_sock) = UnixStream::pair().unwrap();

        tokio::spawn(async move {
            let (read_half, write_half) = slave_sock.into_split();
            let mut reader = FrameReader::new(BufReader::new(read_half));
            let mut writer = FrameWriter::new(BufWriter::new(write_half));

            // Send RelayNotify — an installed cartridge whose single
            // cap-group declares CAP_IDENTITY so the host clears the
            // payload-level identity check before the engine probes.
            let caps = serde_json::json!({
                "installed_cartridges": [
                    {
                        "registry_url": null,
                        "channel": "release",
                        "id": "broken-cartridge",
                        "version": "0.0.0",
                        "sha256": unique_test_sha256(),
                    "runtime_stats": {
                        "running": true,
                        "pools": test_pool_states_json(&["cap:effect=none"], 0, 0),
                        "active_request_count": 0,
                        "peer_request_count": 0,
                        "memory_footprint_mb": 0,
                        "memory_rss_mb": 0,
                        "restart_count": 0
                    },
                        "cap_groups": [
                            {
                                "name": "test",
                                "caps": [
                                    {
                                        "urn": "cap:effect=none",
                                        "title": "Identity",
                                        "aliases": ["identity"],
                                        "args": [],
                                    }
                                ],
                                "adapter_urns": [],
                            }
                        ],
                    }
                ],
            });
            let notify =
                Frame::relay_notify(&serde_json::to_vec(&caps).unwrap(), &Limits::default());
            writer.write(&notify).await.unwrap();
            expect_policy(&mut reader).await;

            // Read identity REQ, respond with ERR
            let req = reader.read().await.unwrap().expect("expected identity REQ");
            assert_eq!(req.frame_type, FrameType::Req);
            let err = Frame::err(
                req.id,
                "BROKEN",
                crate::AttributionClass::Internal,
                "identity verification broken",
                None,
            );
            writer.write(&err).await.unwrap();
            // The switch is still sending the rest of the request (stream,
            // chunk, end) when the ERR goes out.
            hold_until_hangup(&mut reader).await;
        });

        let switch = RelaySwitch::new(
            wrap_with_test_ids(vec![engine_sock]),
            test_fabric_registry(),
            test_policy(),
        )
        .await
        .expect("a host joins without its broken cartridge");
        assert_eq!(switch.healthy_master_count().await, 1);
        let why = failure_of(&switch, "broken-cartridge").await.expect("it is not attached");
        assert_eq!(why.kind, CartridgeAttachmentErrorKind::IdentityRejected);
        assert!(why.message.contains("identity verification broken"), "{}", why.message);
        assert_eq!(switch.find_master_for_cap(&test_cap("cap:effect=none"), None).await, None);
    }

    // TEST0131: When a master initially advertises empty caps (so
    // `add_master` skips the identity probe) and later sends a
    // RelayNotify update with non-empty caps, the relay must run an
    // end-to-end identity probe before the new caps become routable.
    // A cartridge that fails to answer the runtime probe with the
    // expected nonce echo must end up not attached, saying why, and
    // its caps must NOT appear in the cap_table.
    //
    // This test guards the wire-protocol regression where the
    // RelayNotify-update path published caps without re-verifying
    // identity end-to-end. Removing the runtime probe re-introduces
    // the hole; this test fails loudly when that happens.
    #[tokio::test]
    async fn test0131_runtime_identity_probe_required_on_empty_to_nonempty_transition() {
        let (engine_sock, slave_sock) = UnixStream::pair().unwrap();

        tokio::spawn(async move {
            let (read_half, write_half) = slave_sock.into_split();
            let mut reader = FrameReader::new(BufReader::new(read_half));
            let mut writer = FrameWriter::new(BufWriter::new(write_half));

            // Initial RelayNotify — empty installed_cartridges so
            // `add_master` skips the synchronous identity probe.
            let initial = serde_json::json!({ "installed_cartridges": [] });
            writer
                .write(&Frame::relay_notify(
                    &serde_json::to_vec(&initial).unwrap(),
                    &Limits::default(),
                ))
                .await
                .unwrap();
            expect_policy(&mut reader).await;

            // Send a runtime RelayNotify update with a real cartridge
            // declaring CAP_IDENTITY plus another cap. The relay's
            // RelayNotify-update branch should detect the empty →
            // non-empty transition and queue a runtime identity probe.
            let updated = serde_json::json!({
                "installed_cartridges": [
                    {
                        "registry_url": null,
                        "channel": "release",
                        "id": "test-cartridge",
                        "version": "0.0.0",
                        "sha256": unique_test_sha256(),
                    "runtime_stats": {
                        "running": true,
                        "pools": test_pool_states_json(&["cap:effect=none", "cap:in=\"media:void\";test;out=\"media:void\""], 0, 0),
                        "active_request_count": 0,
                        "peer_request_count": 0,
                        "memory_footprint_mb": 0,
                        "memory_rss_mb": 0,
                        "restart_count": 0
                    },
                        "cap_groups": [
                            {
                                "name": "test",
                                "caps": [
                                    {
                                        "urn": "cap:effect=none",
                                        "title": "Identity",
                                        "aliases": ["identity"],
                                        "args": [],
                                    },
                                    {
                                        "urn": "cap:in=\"media:void\";test;out=\"media:void\"",
                                        "title": "Test",
                                        "aliases": ["test"],
                                        "args": [],
                                    }
                                ],
                                "adapter_urns": [],
                            }
                        ],
                    }
                ],
            });
            writer
                .write(&Frame::relay_notify(
                    &serde_json::to_vec(&updated).unwrap(),
                    &Limits::default(),
                ))
                .await
                .unwrap();

            // Read the identity REQ from the relay and respond with
            // an ERR — this models a cartridge whose identity
            // handler is broken. The runtime probe driver must
            // observe the ERR and take the cartridge as not attached.
            loop {
                let frame = match reader.read().await {
                    Ok(Some(f)) => f,
                    Ok(None) => return,
                    Err(_) => return,
                };
                if frame.frame_type == FrameType::Req {
                    let mut err = Frame::err(
                        frame.id.clone(),
                        "BROKEN",
                        crate::AttributionClass::Internal,
                        "test cartridge",
                        None,
                    );
                    err.routing_id = frame.routing_id.clone();
                    let _ = writer.write(&err).await;
                    hold_until_hangup(&mut reader).await;
                    return;
                }
            }
        });

        let switch = Arc::new(
            RelaySwitch::new(
                wrap_with_test_ids(vec![engine_sock]),
                test_fabric_registry(),
                test_policy(),
            )
            .await
            .expect("RelaySwitch construction must succeed for empty-cap initial notify"),
        );
        switch.start_background_pump();

        // Wait for the runtime probe driver to process the failure.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        let mut failed = None;
        while failed.is_none() && std::time::Instant::now() < deadline {
            let masters = switch.masters.read().await;
            if !masters[0].probe_pending.load(Ordering::SeqCst) {
                failed = masters[0].installed_cartridges.read().await.iter().find_map(|c| c.attachment_error.clone());
            }
            drop(masters);
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let failed = failed.expect("the cartridge that failed the runtime identity probe is not attached");
        assert_eq!(failed.kind, CartridgeAttachmentErrorKind::IdentityRejected);
        assert!(failed.message.contains("[BROKEN] test cartridge"), "it says why: {}", failed.message);
        assert_eq!(switch.healthy_master_count().await, 1, "its host answers, and has none left to check: it is ready");

        // The cartridge's caps must NOT appear in the cap_table — even
        // though the host advertised them, the failed probe means
        // the relay refuses to route to it.
        let cap_table = switch.cap_table.read().await;
        assert!(
            !cap_table
                .iter()
                .any(|entry| entry.cap.is_equivalent(&test_cap("cap:in=\"media:void\";test;out=\"media:void\""))),
            "an unverified cartridge's caps must be excluded from cap_table, got: {:?}",
            *cap_table
        );
    }

    /// The RelayNotify payload of a host with the cartridges `ids`, in this
    /// attach order, each serving identity and a cap of its own name.
    fn notify_payload_of(ids: &[&str]) -> serde_json::Value {
        let rows: Vec<serde_json::Value> = ids
            .iter()
            .map(|id| {
                let mut one = one_cartridge_notify_payload(&serde_json::json!([CAP_IDENTITY, own_cap(id)]));
                one["installed_cartridges"][0]["id"] = serde_json::json!(id);
                one["installed_cartridges"][0].take()
            })
            .collect();
        serde_json::json!({ "installed_cartridges": rows })
    }

    fn own_cap(id: &str) -> String {
        format!("cap:in=\"media:void\";test-{id};out=\"media:void\"")
    }

    /// A connected host that answers each identity probe for the cartridge it
    /// is addressed to: with an echo when `runs` holds it, and otherwise with
    /// the ERR of a cartridge that is broken. It goes on listing every one as
    /// attached. The ids it was asked for go to `asked`.
    async fn answer_probes(
        mut reader: FrameReader<BufReader<OwnedReadHalf>>,
        mut writer: FrameWriter<BufWriter<OwnedWriteHalf>>,
        runs: &'static [&'static str],
        asked: mpsc::UnboundedSender<String>,
    ) {
        let mut value = Vec::new();
        let mut call: Option<Frame> = None;
        while let Ok(Some(frame)) = reader.read().await {
            match frame.frame_type {
                FrameType::Req => call = Some(frame),
                FrameType::Chunk => value.extend(frame.payload.unwrap_or_default()),
                FrameType::End => {
                    let call = call.take().expect("a call ends after it began");
                    let named = &call.meta.as_ref().expect("a call is addressed")[TARGET_CARTRIDGE_META];
                    let id = CartridgeAddress::from_meta(named).unwrap().id;
                    let echoed = std::mem::take(&mut value);
                    let checksum = Frame::compute_checksum(&echoed);
                    let frames = if runs.contains(&id.as_str()) {
                        vec![
                            Frame::stream_start(call.id.clone(), "echo".to_string(), "media:".to_string(), Some(false)),
                            Frame::chunk(call.id.clone(), "echo".to_string(), 0, echoed, 0, checksum),
                            Frame::stream_end(call.id.clone(), "echo".to_string(), 1),
                            Frame::end(call.id.clone(), None),
                        ]
                    } else {
                        vec![Frame::err(call.id.clone(), "BROKEN", crate::AttributionClass::Environment, &format!("{id} is broken"), None)]
                    };
                    let _ = asked.send(id);
                    let mut seq = SeqAssigner::new();
                    for mut frame in frames {
                        frame.routing_id = call.routing_id.clone();
                        seq.assign(&mut frame);
                        writer.write(&frame).await.unwrap();
                    }
                }
                _ => {}
            }
        }
    }

    /// Whether the switch reaches the cartridge `id`, by its own cap.
    async fn serves(switch: &RelaySwitch, id: &str) -> bool {
        switch.find_master_for_cap(&test_cap(&own_cap(id)), None).await.is_some()
    }

    async fn failure_of(switch: &RelaySwitch, id: &str) -> Option<CartridgeAttachmentError> {
        let rows = switch.masters.read().await[0].installed_cartridges.read().await.clone();
        rows.into_iter().find(|row| row.id == id).expect("the host lists it").attachment_error
    }

    // TEST25061: a cartridge that does not pass the check made of a host as it
    // joins does not keep the host's others from running: the next attached one
    // is checked, and the first that passes makes the host ready. Each that did
    // not is listed with its reason and never routed to, also once the host has
    // listed it as attached again.
    #[tokio::test]
    async fn test25061_a_host_is_ready_with_the_first_of_its_cartridges_that_runs() {
        let switch = RelaySwitch::new(vec![], test_fabric_registry(), test_policy()).await.unwrap();
        let (engine_sock, host_sock) = UnixStream::pair().unwrap();
        let (asked, mut probed) = mpsc::unbounded_channel();
        let held = notify_payload_of(&["one", "two", "three", "four"]);
        let notify = Frame::relay_notify(&serde_json::to_vec(&held).unwrap(), &Limits::default());
        let said = notify.clone();
        tokio::spawn(async move {
            let (read, write) = host_sock.into_split();
            let mut reader = FrameReader::new(BufReader::new(read));
            let mut writer = FrameWriter::new(BufWriter::new(write));
            writer.write(&said).await.unwrap();
            expect_policy(&mut reader).await;
            answer_probes(reader, writer, &["three", "four"], asked).await;
        });
        switch.add_master("host", engine_sock).await.unwrap();

        assert_eq!(switch.healthy_master_count().await, 1);
        let mut order = Vec::new();
        while let Ok(id) = probed.try_recv() {
            order.push(id);
        }
        assert_eq!(order, ["one", "two", "three"], "in attach order, until one passes");
        for again in [false, true] {
            if again {
                switch.handle_master_frame(0, notify.clone()).await.expect("the host says again what it holds");
            }
            for broken in ["one", "two"] {
                let why = failure_of(&switch, broken).await.expect("it is not attached");
                assert_eq!(why.kind, CartridgeAttachmentErrorKind::IdentityRejected);
                assert!(why.message.contains(&format!("{broken} is broken")), "{}", why.message);
                assert!(!serves(&switch, broken).await, "again: {again}");
            }
            for running in ["three", "four"] {
                assert!(failure_of(&switch, running).await.is_none());
                assert!(serves(&switch, running).await, "again: {again}");
            }
        }
    }

    // TEST25062: the same of a host whose cartridges come after it has joined,
    // checked at run time.
    #[tokio::test]
    async fn test25062_a_running_host_is_ready_with_the_first_of_its_new_cartridges_that_runs() {
        let switch = Arc::new(RelaySwitch::new(vec![], test_fabric_registry(), test_policy()).await.unwrap());
        let (engine_sock, host_sock) = UnixStream::pair().unwrap();
        let (asked, _probed) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let (read, write) = host_sock.into_split();
            let mut reader = FrameReader::new(BufReader::new(read));
            let mut writer = FrameWriter::new(BufWriter::new(write));
            let mut say = Vec::new();
            for held in [&[][..], &["one", "two"][..]] {
                say.push(Frame::relay_notify(&serde_json::to_vec(&notify_payload_of(held)).unwrap(), &Limits::default()));
            }
            writer.write(&say[0]).await.unwrap();
            expect_policy(&mut reader).await;
            writer.write(&say[1]).await.unwrap();
            answer_probes(reader, writer, &["two"], asked).await;
        });
        switch.add_master("host", engine_sock).await.unwrap();
        switch.start_background_pump();
        switch.wait_for_host(0).await.unwrap();

        let ten = std::time::Duration::from_secs(10);
        assert_eq!(switch.wait_for_cap(&test_cap(&own_cap("two")), ten).await, Ok(0));
        assert!(failure_of(&switch, "one").await.is_some());
        match switch.wait_for_cap(&test_cap(&own_cap("one")), ten).await {
            Err(NotReady::CartridgeFailed { cartridge, reason }) => {
                assert_eq!(cartridge, "one");
                assert!(reason.contains("one is broken"), "{reason}");
            }
            other => panic!("a wait for the broken one's cap says that it failed, not {other:?}"),
        }
    }

    // TEST0135: the runtime identity probe SUCCESS path — a master that
    // advertises caps AFTER connecting (empty→non-empty) and then passes the
    // probe must flip healthy and its caps must become routable. This is the
    // companion to test0131 (which covers probe FAILURE → not attached):
    // together they pin both outcomes of the deferred-probe state machine.
    #[tokio::test]
    async fn test0135_runtime_identity_probe_success_makes_caps_routable() {
        let (engine_sock, slave_sock) = UnixStream::pair().unwrap();

        tokio::spawn(async move {
            slave_deferred_identity(
                slave_sock,
                &serde_json::json!([
                    "cap:effect=none",
                    "cap:in=\"media:void\";test;out=\"media:void\""
                ]),
                &Limits::default(),
                true, // probe succeeds
            )
            .await;
        });

        let switch = Arc::new(
            RelaySwitch::new(
                wrap_with_test_ids(vec![engine_sock]),
                test_fabric_registry(),
                test_policy(),
            )
            .await
            .expect("RelaySwitch construction must succeed for empty-cap initial notify"),
        );
        switch.start_background_pump();

        // Poll until the probe driver completes the round-trip: the
        // post-init advertised cap becomes routable only AFTER the probe
        // passes (it is held back while the master is unhealthy).
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        let mut routable = false;
        while std::time::Instant::now() < deadline {
            if switch
                .find_master_for_cap(&test_cap("cap:in=\"media:void\";test;out=\"media:void\""), None)
                .await
                == Some(0)
            {
                routable = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(
            routable,
            "after a successful runtime identity probe the master's post-init advertised cap must become routable"
        );
        let masters = switch.masters.read().await;
        assert!(
            masters[0].healthy.load(Ordering::SeqCst),
            "master must be marked healthy after a successful runtime identity probe"
        );
    }

    // TEST8178: A host whose RelayNotify the switch refuses has said what it
    // holds, in a form the switch cannot read: a wait for the host ends with
    // the host failed and the switch's reason, at once, rather than waiting
    // on a RelayNotify the switch would apply.
    #[tokio::test]
    async fn test8178_a_wait_for_a_host_ends_when_its_relay_notify_is_refused() {
        use crate::standard::caps::CAP_IDENTITY;
        const SERVED: &str = "cap:in=\"media:void\";served;out=\"media:void\"";
        let (engine_sock, slave_sock) = UnixStream::pair().unwrap();
        // The host stays connected: its connection ending would end the wait
        // on its own.
        tokio::spawn(async move {
            let _connection =
                slave_notify_with_identity(slave_sock, &serde_json::json!([CAP_IDENTITY, SERVED]), &Limits::default())
                    .await;
            std::future::pending::<()>().await;
        });
        let switch = RelaySwitch::new(wrap_with_test_ids(vec![engine_sock]), test_fabric_registry(), test_policy())
            .await
            .unwrap();

        // A cap without an alias, which a RelayNotify must give every cap.
        let mut refused = one_cartridge_notify_payload(&serde_json::json!([CAP_IDENTITY, SERVED]));
        refused["installed_cartridges"][0]["cap_groups"][0]["caps"][1]["aliases"] = serde_json::json!([]);
        switch
            .handle_master_frame(0, Frame::relay_notify(&serde_json::to_vec(&refused).unwrap(), &Limits::default()))
            .await
            .expect_err("a RelayNotify with a cap that has no alias is refused");

        let waited = tokio::time::timeout(std::time::Duration::from_secs(5), switch.wait_for_host(0))
            .await
            .expect("the wait ends once the host's RelayNotify is refused");
        match waited {
            Err(NotReady::HostFailed { reason, .. }) => {
                assert!(reason.contains("must declare at least one alias"), "the switch's reason is given: {reason}")
            }
            other => panic!("a host whose RelayNotify is refused has failed, not {other:?}"),
        }
    }

    // TEST1715: a runtime identity probe whose answer comes after longer than
    // the probe's answer alone is given, as when its host starts the cartridge
    // to answer it, passes: the probe waits as long as a host gives a start,
    // and the master's caps become routable.
    #[tokio::test]
    async fn test1715_an_identity_probe_waits_for_its_cartridge_to_start() {
        let (engine_sock, slave_sock) = UnixStream::pair().unwrap();
        let starting = std::time::Duration::from_secs(12);
        tokio::spawn(async move {
            slave_deferred_identity_after(
                slave_sock,
                &serde_json::json!(["cap:effect=none", "cap:in=\"media:void\";test;out=\"media:void\""]),
                &Limits::default(),
                true,
                starting,
            )
            .await;
        });
        let switch = Arc::new(
            RelaySwitch::new(wrap_with_test_ids(vec![engine_sock]), test_fabric_registry(), test_policy())
                .await
                .expect("RelaySwitch construction must succeed for empty-cap initial notify"),
        );
        switch.start_background_pump();
        switch.wait_for_host(0).await.expect("the host says what it holds");

        let served = switch
            .wait_for_cap(&test_cap("cap:in=\"media:void\";test;out=\"media:void\""), starting * 3)
            .await;
        assert_eq!(served, Ok(0), "the probe waited for the start, and the cap is routable");
    }

    // TEST8438: a rebuild of the switch's cap graph holds no master back. Two
    // masters attach their cartridges after connecting, and the graph's
    // rebuild for the first caps is held on a registry fetch of the fabric's
    // file types. While it is held, each master's identity probe runs, each
    // master turns healthy and its caps dispatchable, and a later RelayNotify
    // of the first master is read and its new cap made dispatchable: no
    // master's frames, probe, health or dispatch wait on the rebuild. Once
    // the fetch is answered, a search of the graph sees the file type, and
    // the manifest's media were read once for every rebuild.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test8438_a_held_cap_graph_rebuild_holds_no_master_back() {
        use crate::fabric::stub_registry::{Answer, StubRegistry};
        const NOTES: &str = "media:enc=utf8;ext=tnote;test-notes";
        const CAP_A: &str = "cap:in=\"media:void\";test-a;out=\"media:void\"";
        const CAP_A_LATER: &str = "cap:in=\"media:void\";test-a-later;out=\"media:void\"";
        const CAP_B: &str = "cap:in=\"media:void\";test-b;out=\"media:void\"";
        let notes = MediaUrn::from_string(NOTES).unwrap();
        let notes_path = {
            let url = crate::fabric::registry::layout_locations("http://stub").definition(
                "media",
                &crate::fabric::cache::key_hash(&notes.to_string()),
                1,
            );
            url.strip_prefix("http://stub").unwrap().to_string()
        };
        let notes_def = serde_json::to_vec(&crate::fabric::registry::StoredMediaDef {
            version: 1,
            ..test_media_def(&notes.to_string(), "Test Notes", &["tnote"])
        })
        .unwrap();

        // The registry's manifest names the notes, a file type the cache does
        // not hold: the first rebuild fetches it, and the stub holds that
        // fetch until the test releases it.
        let (release, released) = tokio::sync::watch::channel(false);
        let stub = {
            let notes_path = notes_path.clone();
            StubRegistry::start(move |path| match path == notes_path {
                true => Answer::After(released.clone(), Box::new(Answer::Body(notes_def.clone()))),
                false => Answer::Status(404),
            })
            .await
        };
        let registry = Arc::new(FabricRegistry::new_for_test_with_config(
            crate::fabric::registry::RegistryConfig::new().with_anchor(stub.anchor.clone()),
        ));
        registry.list_media_in_manifest_for_test(NOTES, 1).expect("the test manifest lists the media");

        let (engine_a, host_a) = UnixStream::pair().unwrap();
        let (engine_b, host_b) = UnixStream::pair().unwrap();
        let (later, later_rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            let caps = serde_json::json!([CAP_IDENTITY, CAP_A]);
            let Some((mut reader, mut writer)) =
                slave_deferred_identity_until_probed(host_a, &caps, &Limits::default(), true, std::time::Duration::ZERO).await
            else {
                return;
            };
            if later_rx.await.is_err() {
                return;
            }
            let more = one_cartridge_notify_payload(&serde_json::json!([CAP_IDENTITY, CAP_A, CAP_A_LATER]));
            writer
                .write(&Frame::relay_notify(&serde_json::to_vec(&more).unwrap(), &Limits::default()))
                .await
                .unwrap();
            hold_until_hangup(&mut reader).await;
        });
        tokio::spawn(async move {
            slave_deferred_identity(host_b, &serde_json::json!([CAP_IDENTITY, CAP_B]), &Limits::default(), true)
                .await;
        });

        let switch = Arc::new(
            RelaySwitch::new(wrap_with_test_ids(vec![engine_a, engine_b]), Arc::clone(&registry), test_policy())
                .await
                .expect("RelaySwitch construction must succeed for empty-cap initial notifies"),
        );
        switch.start_background_pump();

        let within = |what: &'static str| {
            let switch = Arc::clone(&switch);
            async move {
                tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    loop {
                        let dispatchable = match what {
                            "a" => switch.find_master_for_cap(&test_cap(CAP_A), None).await == Some(0),
                            "a later" => switch.find_master_for_cap(&test_cap(CAP_A_LATER), None).await == Some(0),
                            "b" => switch.find_master_for_cap(&test_cap(CAP_B), None).await == Some(1),
                            _ => unreachable!("the test names a, a later and b"),
                        };
                        if dispatchable {
                            return;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    }
                })
                .await
                .unwrap_or_else(|_| panic!("{what}'s cap was not dispatchable within 5 s while the rebuild was held"))
            }
        };
        within("a").await;
        within("b").await;
        later.send(()).expect("the first host waits to advertise its later cap");
        within("a later").await;

        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while stub.requests_for(&notes_path) == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("a rebuild fetches the fabric's file types");
        assert_eq!(
            switch.live_cap_fab.built.borrow().request,
            0,
            "no rebuild has finished: every master was served while the first was held"
        );
        {
            let masters = switch.masters.read().await;
            assert!(masters.iter().all(|m| m.healthy.load(Ordering::SeqCst)), "both masters are healthy");
        }

        release.send(true).expect("the stub holds the fetch");
        let bookends = tokio::time::timeout(std::time::Duration::from_secs(10), switch.bookends())
            .await
            .expect("the graph is rebuilt once the fetch is answered")
            .expect("the fabric's file types are had");
        assert!(bookends.iter().any(|b| b.is_equivalent(&notes)), "{bookends:?}");
        assert_eq!(registry.media_index_reads_for_test(), 1, "the manifest's media were read once for every rebuild");
    }

    /// A switch on a registry whose cache holds the cap rendering notes as
    /// text and the text's definition, and whose manifest names the notes, a
    /// file type it does not hold: the stub serves the notes' definition once
    /// the test sends `true` on the returned sender. Nothing is advertised.
    async fn switch_with_held_notes() -> (Arc<RelaySwitch>, crate::fabric::stub_registry::StubRegistry, tokio::sync::watch::Sender<bool>, String, MediaUrn, MediaUrn) {
        use crate::fabric::stub_registry::{Answer, StubRegistry};
        const NOTES: &str = "media:enc=utf8;ext=tnote;test-notes";
        const OUTPUT: &str = "media:enc=utf8;ext=txt;test-output;text=prose";
        let cap_urn = format!("cap:render-notes;in=\"{NOTES}\";out=\"{OUTPUT}\"");
        let notes = MediaUrn::from_string(NOTES).unwrap();
        let output = MediaUrn::from_string(OUTPUT).unwrap();
        let notes_path = {
            let url = crate::fabric::registry::layout_locations("http://stub").definition(
                "media",
                &crate::fabric::cache::key_hash(&notes.to_string()),
                1,
            );
            url.strip_prefix("http://stub").unwrap().to_string()
        };
        let notes_def = serde_json::to_vec(&crate::fabric::registry::StoredMediaDef {
            version: 1,
            ..test_media_def(NOTES, "Test Notes", &["tnote"])
        })
        .unwrap();
        let (release, released) = tokio::sync::watch::channel(false);
        let stub = StubRegistry::start(move |path| match path == notes_path {
            true => Answer::After(released.clone(), Box::new(Answer::Body(notes_def.clone()))),
            false => Answer::Status(404),
        })
        .await;
        let registry = Arc::new(FabricRegistry::new_for_test_with_config(
            crate::fabric::registry::RegistryConfig::new().with_anchor(stub.anchor.clone()),
        ));
        registry.list_media_in_manifest_for_test(NOTES, 1).expect("the test manifest lists the media");
        registry
            .insert_cached_media_def_for_test(test_media_def(OUTPUT, "Test Output", &["txt"]))
            .expect("the registry cache holds the test media def");
        let mut cap = crate::cap::definition::Cap::with_description(
            crate::urn::cap_urn::CapUrn::from_string(&cap_urn).unwrap(),
            "Render Notes".to_string(),
            vec!["render-notes".to_string()],
            "Renders test notes as text.".to_string(),
        );
        cap.args.push(crate::cap::definition::CapArg::new(
            NOTES.to_string(),
            "input",
            true,
            vec![crate::cap::definition::ArgSource::Stdin { stdin: NOTES.to_string() }],
        ));
        registry.add_caps_to_cache(vec![cap]).expect("the registry cache holds the test caps");
        let switch = Arc::new(
            RelaySwitch::new(wrap_with_test_ids(vec![]), registry, test_policy())
                .await
                .expect("empty relay switch must construct"),
        );
        (switch, stub, release, cap_urn, notes, output)
    }

    // TEST8439: a search asked after the advertised caps changed waits for the
    // graph's rebuild for that change and answers against it, never against
    // the graph before it: while the rebuild is held on a registry fetch the
    // search has not answered, and once the fetch is answered it finds the
    // newly advertised cap's path.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test8439_a_search_after_a_change_waits_for_its_rebuild_and_sees_it() {
        let (switch, _stub, release, cap_urn, notes, output) = switch_with_held_notes().await;
        *switch.aggregate_capabilities.write().await =
            serde_json::to_vec(&vec![CAP_IDENTITY.to_string(), cap_urn]).unwrap();
        switch.live_cap_fab.request("test: the cap is advertised");

        let search = {
            let switch = Arc::clone(&switch);
            let (notes, output) = (notes.clone(), output.clone());
            tokio::spawn(async move { switch.find_paths_to_exact_target(&notes, &output, false, 2, 8).await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(!search.is_finished(), "the search waits for the rebuild of the change made before it");

        release.send(true).expect("the stub holds the fetch");
        let paths = tokio::time::timeout(std::time::Duration::from_secs(10), search)
            .await
            .expect("the search answers once the rebuild is done")
            .expect("the search task ends")
            .expect("the notes are a file type");
        assert_eq!(paths.len(), 1, "the newly advertised cap renders the notes as text");
    }

    // TEST8447: a rebuild whose build was cancelled, which only the runtime's
    // shutdown does, records no failure and answers no request: a command
    // that ended while its cartridges' caps were being rebuilt reported the
    // rebuild as failed. A build that ends otherwise without a graph is still
    // recorded as failed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test8447_a_cancelled_rebuild_is_no_failed_rebuild() {
        let (switch, _stub, _release, _cap_urn, _notes, _output) = switch_with_held_notes().await;
        let keeper = &switch.live_cap_fab;
        let before = keeper.built.borrow().clone();

        let build = tokio::spawn(std::future::pending::<LiveCapFab>());
        build.abort();
        let cancelled = build.await;
        assert!(cancelled.as_ref().is_err_and(|ended| ended.is_cancelled()), "the build was cancelled");
        keeper.settle(before.request + 1, "test: the runtime shuts down", cancelled).await;
        let after = keeper.built.borrow().clone();
        assert_eq!(after.failure, None, "a cancelled build is no failed rebuild");
        assert_eq!(after.request, before.request, "a cancelled build answers no request");

        let build = tokio::spawn(async { panic!("the build broke") });
        let panicked: Result<LiveCapFab, _> = build.await;
        keeper.settle(before.request + 1, "test: the build panics", panicked).await;
        let failure = keeper.built.borrow().failure.clone().expect("a build that panicked is a failed rebuild");
        assert!(
            failure.starts_with("the cap graph could not be rebuilt from the advertised caps (test: the build panics): "),
            "{failure}"
        );
    }

    // TEST8446: a rebuild that ends without a graph fails every search waiting
    // on it with its account, and none is answered from the graph it was to
    // replace; the next change rebuilds again, and the searches after it are
    // answered against the new graph. The caps advertised here are no JSON
    // array, which ends the rebuild.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test8446_a_failed_rebuild_fails_the_searches_waiting_on_it() {
        let (switch, _stub, release, cap_urn, notes, output) = switch_with_held_notes().await;
        release.send(true).expect("the stub serves the notes");
        *switch.aggregate_capabilities.write().await =
            serde_json::to_vec(&vec![CAP_IDENTITY.to_string(), cap_urn.clone()]).unwrap();
        switch.live_cap_fab.request("test: the cap is advertised");
        let paths = switch
            .find_paths_to_exact_target(&notes, &output, false, 2, 8)
            .await
            .expect("the graph is built");
        assert_eq!(paths.len(), 1, "the graph before the failed rebuild renders the notes");

        *switch.aggregate_capabilities.write().await = b"no JSON array of caps".to_vec();
        switch.live_cap_fab.request("test: the caps are unreadable");
        match switch.find_paths_to_exact_target(&notes, &output, false, 2, 8).await {
            Err(PlanError::Internal(said)) => {
                assert!(
                    said.starts_with(
                        "the cap graph could not be rebuilt from the advertised caps (test: the caps are unreadable): "
                    ),
                    "{said}"
                );
            }
            other => panic!("expected the search to fail with the rebuild's account, got {other:?}"),
        }
        match switch.bookends().await {
            Err(said) => assert!(said.starts_with("the cap graph could not be rebuilt"), "{said}"),
            Ok(bookends) => panic!("expected the bookends to fail with the rebuild's account, got {bookends:?}"),
        }

        *switch.aggregate_capabilities.write().await =
            serde_json::to_vec(&vec![CAP_IDENTITY.to_string(), cap_urn]).unwrap();
        switch.live_cap_fab.request("test: the cap is advertised again");
        let paths = switch
            .find_paths_to_exact_target(&notes, &output, false, 2, 8)
            .await
            .expect("the next change rebuilds the graph");
        assert_eq!(paths.len(), 1);
    }

    // TEST7502: a cartridge one host serves and another host refuses, as a copy
    // of it, stays in the inventory both ways: the attached record first, then the
    // refused one with its reason.
    #[tokio::test]
    async fn test7502_a_refused_copy_of_a_served_cartridge_stays_in_the_inventory() {
        let served = one_cartridge_notify_payload(&serde_json::json!([crate::standard::caps::CAP_IDENTITY]));
        let mut refused = served.clone();
        let copied = &mut refused["installed_cartridges"][0];
        copied["cap_groups"] = serde_json::json!([]);
        copied["attachment_error"] = serde_json::json!({
            "kind": "duplicate", "message": "there are two of it", "detected_at_unix_seconds": 0
        });

        // The host that refuses it is there first.
        let mut sockets = Vec::new();
        for (payload, attached) in [(refused, false), (served, true)] {
            let (engine_sock, slave_sock) = UnixStream::pair().unwrap();
            sockets.push(engine_sock);
            tokio::spawn(async move {
                let (read_half, write_half) = slave_sock.into_split();
                let mut reader = FrameReader::new(BufReader::new(read_half));
                let mut writer = FrameWriter::new(BufWriter::new(write_half));
                writer
                    .write(&Frame::relay_notify(&serde_json::to_vec(&payload).unwrap(), &Limits::default()))
                    .await
                    .unwrap();
                expect_policy(&mut reader).await;
                if attached {
                    answer_identity_probe(&mut reader, &mut writer, Echo::SplitBytes).await;
                }
                hold_until_hangup(&mut reader).await;
            });
        }
        let switch = RelaySwitch::new(wrap_with_test_ids(sockets), test_fabric_registry(), test_policy())
            .await
            .unwrap();

        let inventory = switch.installed_cartridges().await;
        assert_eq!(inventory.len(), 2, "the refusal is not hidden behind the served one: {inventory:?}");
        assert!(inventory[0].attachment_error.is_none());
        assert_eq!(inventory[1].attachment_error.as_ref().expect("the refused copy").message, "there are two of it");
        assert_eq!(inventory[0].identity_cmp(&inventory[1]), std::cmp::Ordering::Equal);
    }

    // TEST1897: the installed-cartridge INVENTORY is NOT health-filtered. A
    // master held unhealthy by its runtime identity probe still has its
    // cartridges visible in the aggregate inventory (so a transient master
    // flap does not make cartridges "disappear" from the engine's view),
    // even though its caps are excluded from ROUTING. This pins the
    // deliberate asymmetry between the inventory aggregate (unfiltered) and
    // the cap table / routable set (health-filtered).
    #[tokio::test]
    async fn test1897_unhealthy_master_inventory_retained_but_not_routable() {
        let (engine_sock, slave_sock) = UnixStream::pair().unwrap();

        tokio::spawn(async move {
            slave_deferred_identity_after(
                slave_sock,
                &serde_json::json!([
                    "cap:effect=none",
                    "cap:in=\"media:void\";test;out=\"media:void\""
                ]),
                &Limits::default(),
                true,
                std::time::Duration::from_secs(3600), // not answered here: the master stays unhealthy
            )
            .await;
        });

        let switch = Arc::new(
            RelaySwitch::new(
                wrap_with_test_ids(vec![engine_sock]),
                test_fabric_registry(),
                test_policy(),
            )
            .await
            .expect("RelaySwitch construction must succeed for empty-cap initial notify"),
        );
        switch.start_background_pump();

        // Wait for the master to be held unhealthy for its probe.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        let mut unhealthy = false;
        while std::time::Instant::now() < deadline {
            {
                let masters = switch.masters.read().await;
                if let Some(master) = masters.first() {
                    if !master.healthy.load(Ordering::SeqCst)
                        && master.last_error.read().await.is_some()
                    {
                        unhealthy = true;
                        break;
                    }
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(unhealthy, "a master is unhealthy until its probe is answered");

        // ROUTING: the unhealthy master's caps are excluded.
        assert_eq!(
            switch
                .find_master_for_cap(&test_cap("cap:in=\"media:void\";test;out=\"media:void\""), None)
                .await,
            None,
            "an unhealthy master's caps must NOT be routable"
        );

        // INVENTORY: the cartridge is STILL visible — the inventory aggregate
        // is deliberately not health-filtered.
        let inventory = switch.installed_cartridges().await;
        assert!(
            inventory.iter().any(|c| c.id == "test-cartridge"),
            "an unhealthy master's installed cartridges must remain visible in the inventory aggregate, got: {:?}",
            inventory.iter().map(|c| c.id.clone()).collect::<Vec<_>>()
        );
    }

    // TEST1898: the routable-capability watch (subscribe_capabilities). A
    // subscriber must receive the CURRENT routable cap set on subscribe even
    // though it was rebuilt during construction — BEFORE any receiver
    // existed (the channel must persist the value, i.e. use send_replace, not
    // send, which drops the value when there are momentarily zero receivers).
    // The delivered set must be the health-filtered routable cap URNs. This
    // is the engine-readiness signal: a cap appears here only once its master
    // is verified and routable.
    #[tokio::test]
    async fn test1898_subscribe_capabilities_delivers_routable_set() {
        let (engine_sock, slave_sock) = UnixStream::pair().unwrap();

        tokio::spawn(async move {
            slave_notify_with_identity(
                slave_sock,
                &serde_json::json!([
                    "cap:effect=none",
                    "cap:in=\"media:void\";test;out=\"media:void\""
                ]),
                &Limits::default(),
            )
            .await;
        });

        // Capabilities are rebuilt inside new() — before we subscribe.
        let switch = RelaySwitch::new(
            wrap_with_test_ids(vec![engine_sock]),
            test_fabric_registry(),
            test_policy(),
        )
        .await
        .unwrap();

        let rx = switch.subscribe_capabilities();
        let watched = rx.borrow().clone();

        // The watch must mirror the synchronous getter: identical serialized
        // routable-set snapshot. This is a snapshot-identity check (same
        // bytes from the same source), NOT a URN comparison. It is also what
        // catches the bug this test guards: the snapshot is rebuilt inside
        // new() BEFORE any subscriber exists, so the channel must persist it
        // (send_replace). A plain `send` is a no-op with zero receivers and
        // would leave the watch holding the empty initial value while the
        // getter returns the populated set — making these two diverge.
        assert_eq!(
            watched,
            switch.capabilities().await,
            "the capability watch must deliver the same routable-set snapshot as capabilities()"
        );

        // Prove that snapshot is the live ROUTABLE set the only correct way —
        // via dispatch conformance, not string comparison of URNs. The
        // request cap is the pattern; find_master_for_cap parses it and
        // checks each candidate with is_dispatchable. A healthy, verified
        // master makes its advertised cap dispatchable.
        assert_eq!(
            switch
                .find_master_for_cap(&test_cap("cap:in=\"media:void\";test;out=\"media:void\""), None)
                .await,
            Some(0),
            "the routable set the watch delivers must make the master's advertised cap dispatchable"
        );
    }

    // TEST905: send_to_master + build_request_frames through RelaySwitch → RelaySlave → InProcessCartridgeHost roundtrip
    #[tokio::test]
    async fn test905_send_to_master_build_request_frames_roundtrip() {
        use crate::bifaci::cartridge_runtime::PeerInvoker;
        use crate::bifaci::in_process_host::{
            accumulate_input, FrameHandler, InProcessCartridgeHost, ResponseWriter,
        };
        use crate::bifaci::relay::RelaySlave;
        use crate::cap::caller::CapArgumentValue;
        use crate::cap::definition::Cap;
        use async_trait::async_trait;
        use tokio::sync::mpsc;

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
                    Err(e) => output.emit_error("ACCUMULATE_ERROR", &e),
                }
            }
        }

        let cap_urn_str = "cap:in=\"media:text\";echo;out=\"media:text\"";
        let cap = Cap {
            dims: Vec::new(),
            urn: crate::CapUrn::from_string(cap_urn_str).unwrap(),
            version: 1,
            title: "echo".to_string(),
            cap_description: None,
            documentation: None,
            metadata: std::collections::HashMap::new(),
            aliases: vec!["echo".to_string()],
            is_abstract: false,
            args: Vec::new(),
            outputs: Vec::new(),
            metadata_json: None,
            registered_by: None,
            supported_model_types: Vec::new(),
        };

        let host = InProcessCartridgeHost::new(
            crate::bifaci::in_process_host::InProcessHostIdentity::for_test("echo-host"),
            vec![(
                "echo".to_string(),
                vec![cap],
                std::sync::Arc::new(EchoHandler) as std::sync::Arc<dyn FrameHandler>,
            )],
        );

        // Create socket pairs (one for host↔slave, one for slave↔switch)
        let (host_sock, slave_local_sock) = UnixStream::pair().unwrap();
        let (slave_sock, switch_sock) = UnixStream::pair().unwrap();

        let (host_read, host_write) = host_sock.into_split();
        let host_task = tokio::spawn(async move {
            host.run(host_read, host_write).await.unwrap();
        });

        let (slave_local_read, slave_local_write) = slave_local_sock.into_split();
        let slave = RelaySlave::new(slave_local_read, slave_local_write);
        let (slave_read, slave_write) = slave_sock.into_split();
        let slave_task = tokio::spawn(async move {
            let socket_reader = FrameReader::new(BufReader::new(slave_read));
            let socket_writer = FrameWriter::new(BufWriter::new(slave_write));
            slave.run(socket_reader, socket_writer, None).await.unwrap();
        });

        let switch = RelaySwitch::new(
            wrap_with_test_ids(vec![switch_sock]),
            test_fabric_registry(),
            test_policy(),
        )
        .await
        .unwrap();

        // Verify the switch has our echo cap registered
        let caps_json: Vec<String> = serde_json::from_slice(&switch.capabilities().await).unwrap();
        assert!(
            caps_json.iter().any(|c| c.contains("echo")),
            "switch should have echo cap, got: {:?}",
            caps_json
        );

        // Build request frames using the helper
        let rid = MessageId::new_uuid();
        let max_chunk = switch.limits().await.max_chunk;
        let frames = CapArgumentValue::build_request_frames(
            &rid,
            cap_urn_str,
            &[CapArgumentValue::new(
                "media:text",
                b"hello streaming world".to_vec(),
            )],
            max_chunk,
        );

        // Send each frame via send_to_master (no preference)
        for frame in frames {
            switch.send_to_master(frame, None).await.unwrap();
        }

        // Read response frames via read_from_masters_timeout
        // Response chunks are CBOR-encoded (matching emit_response)
        let mut response_data = Vec::new();
        let mut got_end = false;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            match switch
                .read_from_masters_timeout(std::time::Duration::from_millis(200))
                .await
            {
                Ok(Some(frame)) if frame.id == rid => {
                    match frame.frame_type {
                        FrameType::Chunk => {
                            if let Some(payload) = &frame.payload {
                                // CBOR-decode chunk payload to get raw bytes
                                let value: ciborium::Value = ciborium::from_reader(&payload[..])
                                    .expect("response chunk not valid CBOR");
                                match value {
                                    ciborium::Value::Bytes(b) => {
                                        response_data.extend_from_slice(&b)
                                    }
                                    ciborium::Value::Text(s) => {
                                        response_data.extend_from_slice(s.as_bytes())
                                    }
                                    other => {
                                        panic!("unexpected CBOR type in response: {:?}", other)
                                    }
                                }
                            }
                        }
                        FrameType::End => {
                            got_end = true;
                            break;
                        }
                        FrameType::Err => {
                            panic!(
                                "Got ERR: [{:?}] {:?}",
                                frame.error_code(),
                                frame.error_message()
                            );
                        }
                        _ => {} // STREAM_START, STREAM_END — skip
                    }
                }
                Ok(Some(_)) => {} // Frame for different RID (e.g., RelayNotify)
                Ok(None) => {}    // Timeout — retry
                Err(e) => panic!("read_from_masters_timeout error: {}", e),
            }
        }

        assert!(got_end, "should have received END frame");
        assert_eq!(
            response_data, b"hello streaming world",
            "echo handler should return input"
        );

        drop(switch);
        drop(slave_task);
        drop(host_task);
    }

    // TEST0132: add_master dynamically connects new host to running switch
    #[tokio::test]
    async fn test0132_add_master_dynamic() {
        use crate::bifaci::cartridge_runtime::PeerInvoker;
        use crate::bifaci::in_process_host::{
            FrameHandler, InProcessCartridgeHost, ResponseWriter,
        };
        use crate::bifaci::relay::RelaySlave;
        use crate::cap::caller::CapArgumentValue;
        use crate::cap::definition::Cap;
        use async_trait::async_trait;
        use tokio::sync::mpsc;

        /// Handler that returns a constant byte string (ignores input).
        #[derive(Debug)]
        struct ConstHandler(&'static str);

        #[async_trait]
        impl FrameHandler for ConstHandler {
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

        // Helper to wire up host + slave and return switch-side socket + task handles
        async fn wire_host(
            host: InProcessCartridgeHost,
        ) -> (
            UnixStream,
            tokio::task::JoinHandle<()>,
            tokio::task::JoinHandle<()>,
        ) {
            let (host_sock, slave_local_sock) = UnixStream::pair().unwrap();
            let (slave_sock, switch_sock) = UnixStream::pair().unwrap();

            let (host_read, host_write) = host_sock.into_split();
            let host_task = tokio::spawn(async move {
                host.run(host_read, host_write).await.unwrap();
            });

            let (slave_local_read, slave_local_write) = slave_local_sock.into_split();
            let slave = RelaySlave::new(slave_local_read, slave_local_write);
            let (slave_read, slave_write) = slave_sock.into_split();
            let slave_task = tokio::spawn(async move {
                let sr = FrameReader::new(BufReader::new(slave_read));
                let sw = FrameWriter::new(BufWriter::new(slave_write));
                slave.run(sr, sw, None).await.unwrap();
            });

            (switch_sock, host_task, slave_task)
        }

        // Create initial switch with handler A
        let cap_a = "cap:in=\"media:void\";alpha;out=\"media:void\"";
        let host_a = InProcessCartridgeHost::new(
            crate::bifaci::in_process_host::InProcessHostIdentity::for_test("alpha-host"),
            vec![(
                "alpha".to_string(),
                vec![Cap {
                    dims: Vec::new(),
                    version: 1,
                    urn: crate::CapUrn::from_string(cap_a).unwrap(),
                    title: "alpha".to_string(),
                    cap_description: None,
                    documentation: None,
                    metadata: std::collections::HashMap::new(),
                    aliases: vec!["alpha".to_string()],
                    is_abstract: false,
                    args: Vec::new(),
                    outputs: Vec::new(),
                    metadata_json: None,
                    registered_by: None,
                    supported_model_types: Vec::new(),
                }],
                std::sync::Arc::new(ConstHandler("alpha")) as std::sync::Arc<dyn FrameHandler>,
            )],
        );

        let (switch_sock_a, ht_a, st_a) = wire_host(host_a).await;
        let switch = RelaySwitch::new(
            wrap_with_test_ids(vec![switch_sock_a]),
            test_fabric_registry(),
            test_policy(),
        )
        .await
        .unwrap();
        assert_eq!(switch.masters.read().await.len(), 1);

        // Add handler B dynamically
        let cap_b = "cap:in=\"media:void\";beta;out=\"media:void\"";
        let host_b = InProcessCartridgeHost::new(
            crate::bifaci::in_process_host::InProcessHostIdentity::for_test("beta-host"),
            vec![(
                "beta".to_string(),
                vec![Cap {
                    dims: Vec::new(),
                    version: 1,
                    urn: crate::CapUrn::from_string(cap_b).unwrap(),
                    title: "beta".to_string(),
                    cap_description: None,
                    documentation: None,
                    metadata: std::collections::HashMap::new(),
                    aliases: vec!["beta".to_string()],
                    is_abstract: false,
                    args: Vec::new(),
                    outputs: Vec::new(),
                    metadata_json: None,
                    registered_by: None,
                    supported_model_types: Vec::new(),
                }],
                std::sync::Arc::new(ConstHandler("beta")) as std::sync::Arc<dyn FrameHandler>,
            )],
        );

        let (switch_sock_b, ht_b, st_b) = wire_host(host_b).await;
        // Use a distinct id so this test exercises the append branch
        // of `add_master` (the constructor already filled `test-master-0`
        // via `wrap_with_test_ids`; this is a fresh slot at index 1).
        let idx = switch
            .add_master("test-master-1", switch_sock_b)
            .await
            .unwrap();
        assert_eq!(idx, 1);
        assert_eq!(switch.masters.read().await.len(), 2);

        // Verify both caps are in aggregate capabilities
        let caps_json: Vec<String> = serde_json::from_slice(&switch.capabilities().await).unwrap();
        assert!(caps_json.iter().any(|c| c.contains("alpha")));
        assert!(caps_json.iter().any(|c| c.contains("beta")));

        // Execute against beta (dynamically added master) using send_to_master + build_request_frames
        let rid = MessageId::new_uuid();
        let max_chunk = switch.limits().await.max_chunk;
        let frames = CapArgumentValue::build_request_frames(&rid, cap_b, &[], max_chunk);
        for frame in frames {
            switch.send_to_master(frame, None).await.unwrap();
        }

        // Response chunks are CBOR-encoded
        let mut response_data = Vec::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            match switch
                .read_from_masters_timeout(std::time::Duration::from_millis(200))
                .await
            {
                Ok(Some(frame)) if frame.id == rid => match frame.frame_type {
                    FrameType::Chunk => {
                        if let Some(p) = &frame.payload {
                            let value: ciborium::Value = ciborium::from_reader(&p[..])
                                .expect("response chunk not valid CBOR");
                            match value {
                                ciborium::Value::Bytes(b) => response_data.extend_from_slice(&b),
                                other => panic!("unexpected CBOR: {:?}", other),
                            }
                        }
                    }
                    FrameType::End => break,
                    FrameType::Err => panic!("ERR: {:?}", frame.error_message()),
                    _ => {}
                },
                Ok(Some(_)) => {}
                Ok(None) => {}
                Err(e) => panic!("read error: {}", e),
            }
        }

        assert_eq!(response_data, b"beta");

        drop(switch);
        drop(st_a);
        drop(ht_a);
        drop(st_b);
        drop(ht_b);
    }

    // ============================================================
    // Reattach-by-id tests for the cardinality-stable slot model.
    //
    // The core regression these guard against: when a master dies
    // and the host reconnects, the new socket MUST attach to the
    // same slot index that the dead master held — preserving any
    // routing state keyed by index (cap_table, the request
    // table). The engine has at most a handful of cardinality
    // slots (3 in the website edition: in-process, bundled
    // cartridges, XPC-service); accumulating zombie slots on each
    // reconnect was the bug class that left "Master 0 unhealthy"
    // permanently in the engine logs while masters 3, 4, 5, …
    // appeared as fresh slots holding the actual reconnected
    // gguf cartridge caps.

    /// Reattach-by-id keeps the slot index stable.
    ///
    /// After a master at slot index 0 dies, a new socket added with
    /// the same id MUST be placed into slot 0 (not appended at index 1).
    /// Without this, request-table entries keyed by `master_idx=0`
    /// would dangle pointing at a permanently-unhealthy zombie slot
    /// while the live caps came back at slot 1 — exactly the
    /// observed bug.
    #[tokio::test]
    async fn test0133_reattach_by_id_preserves_slot_index() {
        // Phase 1: build a switch with one slot at id "xpc-service",
        // serviced by a freestanding `slave_notify_with_identity`
        // task. We don't use the full `InProcessCartridgeHost` /
        // `RelaySlave` plumbing here because reattach correctness
        // is a pure RelaySwitch property — the slave just needs to
        // satisfy the handshake.
        let initial_caps = serde_json::json!([
            "cap:effect=none",
            "cap:in=\"media:void\";trivial;out=\"media:void\"",
        ]);
        let (engine_sock_1, slave_sock_1) = UnixStream::pair().unwrap();
        let _slave_task_1 = tokio::spawn({
            let initial_caps = initial_caps.clone();
            async move {
                let _kept_open =
                    slave_notify_with_identity(slave_sock_1, &initial_caps, &Limits::default())
                        .await;
                // Hold the (reader, writer) pair open until the
                // engine marks the slot dead — at which point we
                // drop and the socket closes. The test marks the
                // slot dead via `handle_master_death` directly so
                // this task doesn't actually need to do anything
                // after the handshake.
                std::future::pending::<()>().await;
            }
        });
        let switch = Arc::new(
            RelaySwitch::new(
                vec![("xpc-service".to_string(), engine_sock_1)],
                test_fabric_registry(),
                test_policy(),
            )
            .await
            .unwrap(),
        );
        assert_eq!(switch.masters.read().await.len(), 1);
        assert_eq!(switch.masters.read().await[0].id, "xpc-service");
        assert!(switch.masters.read().await[0]
            .healthy
            .load(Ordering::SeqCst));

        // Phase 2: simulate master death. handle_master_death is
        // the same code path the frame pump invokes on EOF — using
        // it directly keeps the test focused on the reattach
        // contract. The slot stays in `masters` (size unchanged)
        // but its `healthy` flag flips to false.
        switch.handle_master_death(0).await.unwrap();
        assert!(
            !switch.masters.read().await[0]
                .healthy
                .load(Ordering::SeqCst),
            "slot 0 must be unhealthy after handle_master_death"
        );
        assert_eq!(
            switch.masters.read().await.len(),
            1,
            "handle_master_death must NOT remove the slot — reattach depends on it staying in place"
        );

        // Phase 3: reconnect with the SAME id. The new socket
        // should reattach to slot 0, not append a new slot.
        let (engine_sock_2, slave_sock_2) = UnixStream::pair().unwrap();
        let _slave_task_2 = tokio::spawn({
            let initial_caps = initial_caps.clone();
            async move {
                let _kept_open =
                    slave_notify_with_identity(slave_sock_2, &initial_caps, &Limits::default())
                        .await;
                std::future::pending::<()>().await;
            }
        });

        let new_idx = switch
            .add_master("xpc-service", engine_sock_2)
            .await
            .expect("reattach should succeed");
        assert_eq!(
            new_idx, 0,
            "reattach MUST return the same slot index (0), not append a new slot"
        );
        assert_eq!(
            switch.masters.read().await.len(),
            1,
            "reattach MUST NOT grow the slot count — that was the zombie-slot bug"
        );
        assert!(
            switch.masters.read().await[0]
                .healthy
                .load(Ordering::SeqCst),
            "slot must be healthy after reattach"
        );
        assert_eq!(
            switch.masters.read().await[0].id,
            "xpc-service",
            "slot id MUST be preserved across reattach"
        );

        drop(switch);
    }

    /// Adding a master with an id that matches an already-HEALTHY
    /// slot is a wiring bug — the same master must not be
    /// registered twice. The switch surfaces this as a hard
    /// `Protocol` error rather than silently producing a duplicate
    /// slot.
    #[tokio::test]
    async fn test0134_add_master_with_duplicate_healthy_id_errors() {
        let initial_caps = serde_json::json!([
            "cap:effect=none",
            "cap:in=\"media:void\";trivial;out=\"media:void\"",
        ]);
        let (engine_sock, slave_sock) = UnixStream::pair().unwrap();
        let _slave_task = tokio::spawn({
            let initial_caps = initial_caps.clone();
            async move {
                let _kept_open =
                    slave_notify_with_identity(slave_sock, &initial_caps, &Limits::default()).await;
                std::future::pending::<()>().await;
            }
        });
        let switch = Arc::new(
            RelaySwitch::new(
                vec![("xpc-service".to_string(), engine_sock)],
                test_fabric_registry(),
                test_policy(),
            )
            .await
            .unwrap(),
        );
        assert!(
            switch.masters.read().await[0]
                .healthy
                .load(Ordering::SeqCst),
            "slot 0 must be healthy after construction"
        );

        // Try to add a second master with the same id while the
        // existing slot is still healthy. add_master should error
        // BEFORE doing any I/O — there is no need to wire a real
        // slave on the dummy socket; the dispatcher rejects the
        // call at the cardinality check.
        let (_dummy_a, dummy_b) = UnixStream::pair().unwrap();
        let err = switch
            .add_master("xpc-service", dummy_b)
            .await
            .expect_err("re-adding a healthy id must error");
        let msg = format!("{}", err);
        assert!(
            msg.contains("already attached to a healthy slot"),
            "error message should name the cardinality violation: {}",
            msg
        );
        assert_eq!(
            switch.masters.read().await.len(),
            1,
            "no slot should be created when the duplicate-id check fires"
        );

        drop(switch);
    }

    /// TEST1965: attachment is decided by the SOCKET, not the health
    /// flag. A slot whose identity probe is pending is unhealthy yet
    /// attached — its socket is open — and reattaching over it would
    /// abort a live reader and strand the host; `slot_accepts_attach`
    /// says no and `add_master` refuses, so a host that asks first
    /// never dials a slot it holds. Once the socket is gone (the slave
    /// dropped it → reader EOF → death handling detached the slot) the
    /// same id reattaches in place. This is the engine half of the
    /// 2026-08-22 outage, where a redial on every control-plane event
    /// hit an attached slot and the host side answered by crashing.
    #[tokio::test]
    async fn test1965_attach_decided_by_socket_liveness_not_health() {
        let initial_caps = serde_json::json!([
            "cap:effect=none",
            "cap:in=\"media:void\";trivial;out=\"media:void\"",
        ]);
        let (engine_sock, slave_sock) = UnixStream::pair().unwrap();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let slave_task = tokio::spawn({
            let initial_caps = initial_caps.clone();
            async move {
                let kept_open =
                    slave_notify_with_identity(slave_sock, &initial_caps, &Limits::default()).await;
                // Hold the socket open until released, then drop it.
                let _ = release_rx.await;
                drop(kept_open);
            }
        });
        let switch = Arc::new(
            RelaySwitch::new(
                vec![("xpc-service".to_string(), engine_sock)],
                test_fabric_registry(),
                test_policy(),
            )
            .await
            .unwrap(),
        );
        assert!(
            !switch.slot_accepts_attach("xpc-service").await,
            "a healthy attached slot must not accept a second attach"
        );
        assert!(
            switch.slot_accepts_attach("never-seen").await,
            "an id with no slot is always attachable"
        );

        // Unhealthy but attached: the health flag alone must not open
        // the slot. (This is the identity-probe-pending state.)
        switch.masters.read().await[0]
            .healthy
            .store(false, Ordering::SeqCst);
        assert!(
            !switch.slot_accepts_attach("xpc-service").await,
            "an unhealthy slot whose socket is still open is still attached"
        );
        let (_dummy_a, dummy_b) = UnixStream::pair().unwrap();
        let err = switch
            .add_master("xpc-service", dummy_b)
            .await
            .expect_err("attaching over an open socket must be refused");
        assert!(
            format!("{err}").contains("attached but unhealthy"),
            "the refusal names the real state: {err}"
        );
        switch.masters.read().await[0]
            .healthy
            .store(true, Ordering::SeqCst);

        // The slave drops its socket: the reader sees EOF, the pump
        // declares the master dead, the slot detaches.
        switch.start_background_pump();
        let _ = release_tx.send(());
        slave_task.await.unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !switch.slot_accepts_attach("xpc-service").await {
            assert!(
                std::time::Instant::now() < deadline,
                "the slot must detach once its socket is gone"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(
            !switch.masters.read().await[0]
                .healthy
                .load(Ordering::SeqCst),
            "a detached slot is unhealthy"
        );

        // Reattach in place.
        let (engine_sock_2, slave_sock_2) = UnixStream::pair().unwrap();
        let _slave_task_2 = tokio::spawn({
            let initial_caps = initial_caps.clone();
            async move {
                let _kept_open =
                    slave_notify_with_identity(slave_sock_2, &initial_caps, &Limits::default())
                        .await;
                std::future::pending::<()>().await;
            }
        });
        let idx = switch
            .add_master("xpc-service", engine_sock_2)
            .await
            .expect("a detached slot reattaches");
        assert_eq!(idx, 0);
        assert_eq!(switch.masters.read().await.len(), 1);
        assert!(!switch.slot_accepts_attach("xpc-service").await);
        drop(switch);
    }

    /// `RelaySwitch::new` rejects duplicate ids in its cardinality
    /// list. Without this guard the first reconnect would
    /// reattach to whichever slot is found first by the linear
    /// scan, leaving the other slot stuck unhealthy forever.
    #[tokio::test]
    async fn test6745_relay_switch_new_rejects_duplicate_ids() {
        let (sock_a, _sock_a_other) = UnixStream::pair().unwrap();
        let (sock_b, _sock_b_other) = UnixStream::pair().unwrap();

        let result = RelaySwitch::new(
            vec![
                ("dup-id".to_string(), sock_a),
                ("dup-id".to_string(), sock_b),
            ],
            test_fabric_registry(),
            test_policy(),
        )
        .await;

        let err = result.expect_err("duplicate ids must be rejected");
        let msg = format!("{}", err);
        assert!(
            msg.contains("duplicate master id 'dup-id'"),
            "error should name the duplicate id: {}",
            msg
        );
    }

    // TEST666: Preferred cap routing - routes to exact equivalent when multiple masters match
    #[tokio::test]
    async fn test666_preferred_cap_routing() {
        use crate::bifaci::cartridge_runtime::PeerInvoker;
        use crate::bifaci::in_process_host::{
            FrameHandler, InProcessCartridgeHost, ResponseWriter,
        };
        use crate::bifaci::relay::RelaySlave;
        use crate::cap::definition::Cap;
        use async_trait::async_trait;
        use tokio::sync::mpsc;

        /// Handler that returns a marker string identifying itself
        #[derive(Debug)]
        struct MarkerHandler(&'static str);

        #[async_trait]
        impl FrameHandler for MarkerHandler {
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

        // Helper to wire up host + slave
        async fn wire_host(
            host: InProcessCartridgeHost,
        ) -> (
            UnixStream,
            tokio::task::JoinHandle<()>,
            tokio::task::JoinHandle<()>,
        ) {
            let (host_sock, slave_local_sock) = UnixStream::pair().unwrap();
            let (slave_sock, switch_sock) = UnixStream::pair().unwrap();

            let (host_read, host_write) = host_sock.into_split();
            let host_task = tokio::spawn(async move {
                host.run(host_read, host_write).await.unwrap();
            });

            let (slave_local_read, slave_local_write) = slave_local_sock.into_split();
            let slave = RelaySlave::new(slave_local_read, slave_local_write);
            let (slave_read, slave_write) = slave_sock.into_split();
            let slave_task = tokio::spawn(async move {
                let sr = FrameReader::new(BufReader::new(slave_read));
                let sw = FrameWriter::new(BufWriter::new(slave_write));
                slave.run(sr, sw, None).await.unwrap();
            });

            (switch_sock, host_task, slave_task)
        }

        // Master 1: Exact-match handler (matches request exactly — closest specificity)
        let cap_exact = "cap:in=\"media:void\";test;out=\"media:void\"";
        let host_exact = InProcessCartridgeHost::new(
            crate::bifaci::in_process_host::InProcessHostIdentity::for_test("exact-host"),
            vec![(
                "exact".to_string(),
                vec![Cap {
                    dims: Vec::new(),
                    version: 1,
                    urn: crate::CapUrn::from_string(cap_exact).unwrap(),
                    title: "exact".to_string(),
                    cap_description: None,
                    documentation: None,
                    metadata: std::collections::HashMap::new(),
                    aliases: vec!["exact".to_string()],
                    is_abstract: false,
                    args: Vec::new(),
                    outputs: Vec::new(),
                    metadata_json: None,
                    registered_by: None,
                    supported_model_types: Vec::new(),
                }],
                std::sync::Arc::new(MarkerHandler("EXACT")) as std::sync::Arc<dyn FrameHandler>,
            )],
        );

        // Master 2: More-specific handler (has extra tag — also matches, but further from request)
        let cap_extra = "cap:in=\"media:void\";test;ext=pdf;out=\"media:void\"";
        let host_extra = InProcessCartridgeHost::new(
            crate::bifaci::in_process_host::InProcessHostIdentity::for_test("extra-host"),
            vec![(
                "extra".to_string(),
                vec![Cap {
                    dims: Vec::new(),
                    version: 1,
                    urn: crate::CapUrn::from_string(cap_extra).unwrap(),
                    title: "extra".to_string(),
                    cap_description: None,
                    documentation: None,
                    metadata: std::collections::HashMap::new(),
                    aliases: vec!["extra".to_string()],
                    is_abstract: false,
                    args: Vec::new(),
                    outputs: Vec::new(),
                    metadata_json: None,
                    registered_by: None,
                    supported_model_types: Vec::new(),
                }],
                std::sync::Arc::new(MarkerHandler("EXTRA")) as std::sync::Arc<dyn FrameHandler>,
            )],
        );

        let (switch_sock_exact, ht_exact, st_exact) = wire_host(host_exact).await;
        let (switch_sock_extra, ht_extra, st_extra) = wire_host(host_extra).await;

        let switch = RelaySwitch::new(
            wrap_with_test_ids(vec![switch_sock_exact, switch_sock_extra]),
            test_fabric_registry(),
            test_policy(),
        )
        .await
        .unwrap();
        assert_eq!(switch.masters.read().await.len(), 2);

        // Test 1: Without preferred_cap, routes to exact match (closest specificity)
        let req_cap = "cap:in=\"media:void\";test;out=\"media:void\"";
        let req1 = Frame::req(
            MessageId::Uint(1),
            req_cap,
            Vec::new(),
            "application/octet-stream",
        );

        switch.send_to_master(req1.clone(), None).await.unwrap();
        switch
            .send_to_master(Frame::end(MessageId::Uint(1), None), None)
            .await
            .unwrap();

        let mut response_data1 = Vec::new();
        for _ in 0..10 {
            match switch.read_from_masters().await {
                Ok(Some(frame)) => {
                    match frame.frame_type {
                        FrameType::Chunk => {
                            // Chunk payload is CBOR-encoded bytes — decode it
                            let payload = frame.payload.as_ref().unwrap();
                            let val: ciborium::Value =
                                ciborium::from_reader(payload.as_slice()).unwrap();
                            if let ciborium::Value::Bytes(b) = val {
                                response_data1.extend_from_slice(&b);
                            }
                        }
                        FrameType::End => break,
                        FrameType::Err => panic!("ERR: {:?}", frame.error_message()),
                        _ => {}
                    }
                }
                Ok(None) => break,
                Err(e) => panic!("read error: {}", e),
            }
        }

        // Test 2: With preferred_cap = cap_extra, routes to extra handler (preferred override)
        let req2 = Frame::req(
            MessageId::Uint(2),
            req_cap,
            Vec::new(),
            "application/octet-stream",
        );

        switch
            .send_to_master(req2.clone(), Some(cap_extra))
            .await
            .unwrap();
        switch
            .send_to_master(Frame::end(MessageId::Uint(2), None), None)
            .await
            .unwrap();

        let mut response_data2 = Vec::new();
        for _ in 0..10 {
            match switch.read_from_masters().await {
                Ok(Some(frame)) => match frame.frame_type {
                    FrameType::Chunk => {
                        let payload = frame.payload.as_ref().unwrap();
                        let val: ciborium::Value =
                            ciborium::from_reader(payload.as_slice()).unwrap();
                        if let ciborium::Value::Bytes(b) = val {
                            response_data2.extend_from_slice(&b);
                        }
                    }
                    FrameType::End => break,
                    FrameType::Err => panic!("ERR: {:?}", frame.error_message()),
                    _ => {}
                },
                Ok(None) => break,
                Err(e) => panic!("read error: {}", e),
            }
        }

        // Verify routing: without preference routes to exact match (closest), with preference routes to extra (override)
        assert_eq!(
            response_data1, b"EXACT",
            "Without preferred_cap, should route to exact-match handler (closest specificity)"
        );
        assert_eq!(
            response_data2, b"EXTRA",
            "With preferred_cap, should route to extra handler (preferred override)"
        );

        drop(switch);
        drop(st_exact);
        drop(ht_exact);
        drop(st_extra);
        drop(ht_extra);
    }

    // ============================================================
    // Wire-format tests for `CartridgeAttachmentErrorKind`
    // ============================================================
    //
    // The kind enum crosses three boundaries:
    //   * RelayNotify JSON over the relay socket (Swift host → engine)
    //   * gRPC enum in cartridge.proto (engine → Mac app)
    //   * NSXPC reply dictionaries (XPC service → Mac app)
    //
    // Every variant's serde rename MUST match its proto snake_case
    // name byte-for-byte. The proto mapping in
    // `floom-engine/src/grpc/service/cartridge_grpc_service.rs` is
    // exhaustive (no wildcard arm), so a missing variant there
    // would fail to compile — but the JSON wire format is strings
    // and silently accepts new variants. These tests are the only
    // thing that catches a rename / typo on the JSON side before
    // it hits a relay-disconnect-with-bad-payload bug in the wild.

    /// TEST1720: Every variant serializes to the snake_case
    /// string the proto and the Swift / Go / Python ports use.
    /// Adding a new variant requires an entry here AND a matching
    /// CARTRIDGE_ATTACHMENT_ERROR_FOO entry in cartridge.proto;
    /// the test fails with a clear "expected X for Y" message
    /// when the two sides drift.
    #[test]
    fn test1720_kind_serde_renames_match_proto_snake_case() {
        use super::CartridgeAttachmentErrorKind;
        let cases = [
            (CartridgeAttachmentErrorKind::Incompatible, "incompatible"),
            (
                CartridgeAttachmentErrorKind::ManifestInvalid,
                "manifest_invalid",
            ),
            (
                CartridgeAttachmentErrorKind::HandshakeFailed,
                "handshake_failed",
            ),
            (
                CartridgeAttachmentErrorKind::IdentityRejected,
                "identity_rejected",
            ),
            (
                CartridgeAttachmentErrorKind::EntryPointMissing,
                "entry_point_missing",
            ),
            (CartridgeAttachmentErrorKind::Quarantined, "quarantined"),
            (CartridgeAttachmentErrorKind::Misplaced, "misplaced"),
            (CartridgeAttachmentErrorKind::NotListed, "not_listed"),
            (CartridgeAttachmentErrorKind::Disabled, "disabled"),
            (
                CartridgeAttachmentErrorKind::RegistryUnverified,
                "registry_unverified",
            ),
            (
                CartridgeAttachmentErrorKind::FabricManifestVersionMismatch,
                "fabric_manifest_version_mismatch",
            ),
            (CartridgeAttachmentErrorKind::Duplicate, "duplicate"),
        ];
        for (variant, expected) in cases {
            let json = serde_json::to_string(&variant).expect("variant must serialize");
            // serde_json emits scalar enums as JSON strings:
            // surrounded by quotes. Strip them for the byte
            // comparison so the test message reads naturally.
            let trimmed = json.trim_matches('"');
            assert_eq!(
                trimmed, expected,
                "variant {:?} must serialize as '{}' to match cartridge.proto's CartridgeAttachmentErrorKind (got '{}')",
                variant, expected, trimmed
            );
        }
    }

    /// TEST1721: Wire-format JSON deserializes into the right
    /// variant. This is the engine-receives-from-a-host path: a host
    /// emits `{"kind":"misplaced",...}` and the engine must resolve it
    /// to `Misplaced`. Asserts every variant explicitly so a
    /// single-variant typo in the rename map can't hide behind a
    /// passing healthy-case.
    #[test]
    fn test1721_kind_decodes_wire_format_into_expected_variants() {
        use super::CartridgeAttachmentErrorKind;
        let cases: [(&str, CartridgeAttachmentErrorKind); 12] = [
            ("incompatible", CartridgeAttachmentErrorKind::Incompatible),
            (
                "manifest_invalid",
                CartridgeAttachmentErrorKind::ManifestInvalid,
            ),
            (
                "handshake_failed",
                CartridgeAttachmentErrorKind::HandshakeFailed,
            ),
            (
                "identity_rejected",
                CartridgeAttachmentErrorKind::IdentityRejected,
            ),
            (
                "entry_point_missing",
                CartridgeAttachmentErrorKind::EntryPointMissing,
            ),
            ("quarantined", CartridgeAttachmentErrorKind::Quarantined),
            ("misplaced", CartridgeAttachmentErrorKind::Misplaced),
            ("not_listed", CartridgeAttachmentErrorKind::NotListed),
            ("disabled", CartridgeAttachmentErrorKind::Disabled),
            (
                "registry_unverified",
                CartridgeAttachmentErrorKind::RegistryUnverified,
            ),
            (
                "fabric_manifest_version_mismatch",
                CartridgeAttachmentErrorKind::FabricManifestVersionMismatch,
            ),
            ("duplicate", CartridgeAttachmentErrorKind::Duplicate),
        ];
        for (raw, expected_variant) in cases {
            let json = format!("\"{}\"", raw);
            let decoded: CartridgeAttachmentErrorKind = serde_json::from_str(&json)
                .unwrap_or_else(|e| panic!("wire kind '{}' must decode: {}", raw, e));
            assert_eq!(
                decoded, expected_variant,
                "wire kind '{}' must decode to {:?}",
                raw, expected_variant
            );
        }
    }

    /// TEST1730: Every `CartridgeLifecycle` variant serializes to
    /// its proto snake_case name byte-for-byte. Adding a variant
    /// requires an entry here AND a `CARTRIDGE_LIFECYCLE_FOO`
    /// constant in `cartridge.proto`. Cross-language drift on this
    /// enum makes lifecycle states silently invisible to one side
    /// of the wire.
    #[test]
    fn test1730_lifecycle_serde_renames_match_proto_snake_case() {
        use super::CartridgeLifecycle;
        let cases = [
            (CartridgeLifecycle::Discovered, "discovered"),
            (CartridgeLifecycle::Inspecting, "inspecting"),
            (CartridgeLifecycle::Verifying, "verifying"),
            (CartridgeLifecycle::Operational, "operational"),
        ];
        for (variant, expected) in cases {
            let json = serde_json::to_string(&variant).expect("serialize");
            let trimmed = json.trim_matches('"');
            assert_eq!(
                trimmed, expected,
                "lifecycle variant {:?} must serialize as '{}' (got '{}')",
                variant, expected, trimmed
            );
        }
    }

    /// TEST1731: `CartridgeLifecycle` defaults to `Discovered`
    /// (the safe sentinel) — never `Operational`. Pins the
    /// safe-default rule the doc explicitly calls out: a
    /// freshly-constructed record without an explicit lifecycle
    /// MUST NOT silently expose an un-inspected cartridge for
    /// dispatch.
    #[test]
    fn test1731_lifecycle_default_is_discovered() {
        use super::CartridgeLifecycle;
        assert_eq!(
            CartridgeLifecycle::default(),
            CartridgeLifecycle::Discovered,
            "CartridgeLifecycle::default() must be Discovered (safe sentinel), not Operational"
        );
    }

    /// TEST1732: An `InstalledCartridgeRecord` deserialized from a
    /// JSON payload that omits the `lifecycle` field defaults to
    /// `Discovered` — never `Operational`. The wire-shape contract
    /// covered by the safe-default rule.
    #[test]
    fn test1732_installed_cartridge_record_lifecycle_defaults_when_missing() {
        use super::CartridgeLifecycle;
        use crate::bifaci::cartridge_repo::CartridgeChannel;
        let json = r#"{
            "registry_url": null,
            "id": "test",
            "channel": "release",
            "version": "0.0.1",
            "sha256": "deadbeef"
        }"#;
        let record: super::InstalledCartridgeRecord = serde_json::from_str(json).expect("decode");
        assert_eq!(
            record.lifecycle,
            CartridgeLifecycle::Discovered,
            "InstalledCartridgeRecord without `lifecycle` field must default to Discovered, not Operational"
        );
        // Also assert other fields landed correctly so the test
        // exposes a regression that drops more than just lifecycle.
        assert_eq!(record.id, "test");
        assert_eq!(record.channel, CartridgeChannel::Release);
    }

    /// TEST1722: An unknown wire kind FAILS to decode rather than
    /// silently coercing to a default variant. Older capdag binaries
    /// that don't know `bad_installation` or `disabled` will see
    /// those strings on the wire from a newer Swift side; rejecting
    /// the unknown variant is the correct behaviour because silently
    /// coercing it would hide the version-skew bug. The engine's
    /// per-master JSON parse failure path is what surfaces this to
    /// the operator (the master's manifest fails to parse and the
    /// master is held unhealthy until the version is patched).
    #[test]
    fn test1722_unknown_kind_fails_to_decode() {
        use super::CartridgeAttachmentErrorKind;
        let json = "\"completely_made_up_kind\"";
        let result: Result<CartridgeAttachmentErrorKind, _> = serde_json::from_str(json);
        assert!(
            result.is_err(),
            "unknown wire kind must error rather than silently coerce; got: {:?}",
            result
        );
    }
    // TEST7085: The RelayNotify capabilities payload carries the host's protocol stats snapshot, surviving the wire round-trip.
    #[test]
    fn test7085_relay_notify_carries_host_protocol_stats() {
        let stats = crate::bifaci::host_runtime::HostProtocolStats {
            drops: {
                let counters = crate::bifaci::stats::DropCounters::new();
                counters.record(crate::bifaci::frame::DropReason::NoRoute, FrameType::Chunk);
                counters.record(crate::bifaci::frame::DropReason::NoRoute, FrameType::Credit);
                counters.snapshot()
            },
            stragglers: {
                let counters = crate::bifaci::stats::StragglerCounters::new();
                counters.record(FrameType::Credit);
                counters.snapshot()
            },
            outgoing_rids: 3,
            incoming_rxids: 5,
            incoming_to_peer_rids: 1,
            outgoing_max_seq: 4,
            routing_gc_runs_total: 2,
            routing_gc_evicted_total: 7,
        };
        let payload = RelayNotifyCapabilitiesPayload::new(vec![]).with_host_protocol_stats(stats);
        let bytes = serde_json::to_vec(&payload).unwrap();

        let parsed = parse_relay_notify_payload(&bytes).expect("payload must parse");
        let got = parsed
            .host_protocol_stats
            .expect("host stats must survive the round trip");
        assert_eq!(got.drops.total, 2);
        assert_eq!(got.drops.by_reason.get("no_route"), Some(&2));
        assert_eq!(
            got.drops
                .by_reason_frame_type
                .get("no_route")
                .and_then(|m| m.get("credit")),
            Some(&1),
            "the per-frame-type breakdown survives the wire round-trip"
        );
        assert_eq!(got.stragglers.total, 1);
        assert_eq!(
            got.stragglers.by_frame_type.get("credit"),
            Some(&1),
            "the benign straggler counters survive the wire round-trip"
        );
        assert_eq!(got.incoming_rxids, 5);
        assert_eq!(got.routing_gc_evicted_total, 7);

        // A payload WITHOUT stats (initial capability advertisement) still
        // parses — the field is a per-republish refresh, not a requirement.
        let bare = RelayNotifyCapabilitiesPayload::new(vec![]);
        let bytes = serde_json::to_vec(&bare).unwrap();
        let parsed = parse_relay_notify_payload(&bytes).expect("bare payload parses");
        assert!(parsed.host_protocol_stats.is_none());
    }

    // TEST7199: Every RelayNotify carries all four limits as positive integers:
    // a master whose first RelayNotify says max_chunk 0 is not taken
    // (RelaySwitch::new fails naming max_chunk), and a later RelayNotify
    // missing initial_credit is a protocol error naming it, leaving the limits
    // the master last announced.
    #[tokio::test]
    async fn test7199_relay_notify_limits_required_every_time() {
        let with_limit = |key: &str, value: Option<ciborium::Value>| {
            let manifest = serde_json::to_vec(&RelayNotifyCapabilitiesPayload::new(vec![])).unwrap();
            let mut frame = Frame::relay_notify(&manifest, &Limits::default());
            let meta = frame.meta.as_mut().unwrap();
            match value {
                Some(v) => meta.insert(key.to_string(), v),
                None => meta.remove(key),
            };
            frame
        };

        let (engine_sock, slave_sock) = UnixStream::pair().unwrap();
        let first = with_limit("max_chunk", Some(ciborium::Value::Integer(0.into())));
        let slave = tokio::spawn(async move {
            let (read_half, write_half) = slave_sock.into_split();
            let mut reader = FrameReader::new(BufReader::new(read_half));
            let mut writer = FrameWriter::new(BufWriter::new(write_half));
            writer.write(&first).await.unwrap();
            hold_until_hangup(&mut reader).await;
        });
        match RelaySwitch::new(wrap_with_test_ids(vec![engine_sock]), test_fabric_registry(), test_policy()).await {
            Err(RelaySwitchError::Protocol(msg)) => assert!(msg.contains("max_chunk"), "{msg}"),
            Err(other) => panic!("a zero max_chunk must be a protocol error, got {other:?}"),
            Ok(_) => panic!("a master announcing max_chunk 0 must not be taken"),
        }
        slave.await.unwrap();

        let (engine_sock, slave_sock) = UnixStream::pair().unwrap();
        let announced = Limits { max_frame: 2_000_000, ..Limits::default() };
        let update = with_limit("initial_credit", None);
        let (sent_tx, sent_rx) = tokio::sync::oneshot::channel();
        let slave = tokio::spawn(async move {
            let (mut reader, mut writer) =
                slave_notify_with_identity(slave_sock, &serde_json::json!(["cap:effect=none"]), &announced)
                    .await;
            writer.write(&update).await.unwrap();
            let _ = sent_tx.send(());
            hold_until_hangup(&mut reader).await;
        });
        let switch = RelaySwitch::new(wrap_with_test_ids(vec![engine_sock]), test_fabric_registry(), test_policy())
            .await
            .expect("a master announcing every limit is taken");
        assert_eq!(switch.limits().await.max_frame, 2_000_000);
        sent_rx.await.unwrap();
        match switch.read_from_masters().await {
            Err(RelaySwitchError::Protocol(msg)) => assert!(msg.contains("initial_credit"), "{msg}"),
            other => panic!("a RelayNotify missing initial_credit must be a protocol error, got {other:?}"),
        }
        let kept = switch.limits().await;
        assert_eq!(kept.max_frame, 2_000_000, "the limits last announced are kept");
        assert_eq!(kept.initial_credit, Limits::default().initial_credit);
        drop(switch);
        slave.await.unwrap();
    }

    // TEST7196: A RelayNotify that advertises caps must name the identity cap
    // itself, recognised by equivalence: a host whose only cap the identity
    // refines is the wider pattern `cap:?effect` is refused, and one whose
    // identity is spelled with its directions written out is taken.
    #[test]
    fn test7196_relay_notify_identity_by_equivalence() {
        let mut transform = crate::Cap::new(
            crate::CapUrn::from_string(r#"cap:in="media:pdf";convert;out="media:png""#).unwrap(),
            "Convert".to_string(),
            vec!["convert".to_string()],
        );
        transform.add_output(crate::cap::definition::CapOutput::new("media:png", "png", "The image"));
        let payload_with = |caps: Vec<crate::Cap>| {
            let record = InstalledCartridgeRecord {
                registry_url: None,
                channel: crate::bifaci::cartridge_repo::CartridgeChannel::Nightly,
                id: "cart".to_string(),
                version: "1.0.0".to_string(),
                sha256: "aa".repeat(32),
                cap_groups: vec![crate::bifaci::manifest::CapGroup {
                    name: "default".to_string(),
                    caps,
                    adapter_urns: Vec::new(),
                }],
                attachment_error: None,
                runtime_stats: None,
                lifecycle: CartridgeLifecycle::Operational,
            };
            serde_json::to_vec(&RelayNotifyCapabilitiesPayload::new(vec![record])).unwrap()
        };

        let wide = crate::Cap::new(
            crate::CapUrn::from_string("cap:?effect").unwrap(),
            "Any effect".to_string(),
            vec!["any-effect".to_string()],
        );
        match parse_relay_notify_payload(&payload_with(vec![wide, transform.clone()])) {
            Err(RelaySwitchError::Protocol(msg)) => {
                assert!(msg.contains("identity cap"), "{msg}")
            }
            other => panic!("a host without the identity cap must be refused, got {other:?}"),
        }

        let mut spelled = crate::standard::caps::identity_cap();
        spelled.urn = crate::CapUrn::from_string("cap:effect=none;in=media:;out=media:").unwrap();
        let parsed = parse_relay_notify_payload(&payload_with(vec![spelled, transform]))
            .expect("the identity spelled out is the identity");
        assert_eq!(parsed.cap_urns().len(), 2);
    }

    // TEST7093: A response frame for a LIVE request whose external consumer is
    // gone (dropped/timed-out caller future) is a counted channel_closed drop
    // AND cancels the request upstream — the destination receives Cancel, the
    // entry terminates as cancelled, and the cartridge stops producing for a
    // dead channel instead of running to completion against it.
    #[tokio::test]
    async fn test7093_dead_consumer_cancels_upstream() {
        let (engine_sock, slave_sock) = UnixStream::pair().unwrap();

        let slave = tokio::spawn(async move {
            let (mut reader, mut writer) = slave_notify_with_identity(
                slave_sock,
                &serde_json::json!(["cap:effect=none"]),
                &Limits::default(),
            )
            .await;

            // Serve one REQ: read it, then stream a response frame. The
            // engine-side consumer will already be gone — the switch must
            // answer with Cancel on this connection.
            let req = loop {
                let f = reader.read().await.unwrap().expect("expected REQ");
                if f.frame_type == FrameType::Req {
                    break f;
                }
            };
            let mut log = Frame::log(
                req.id.clone(),
                "info",
                crate::AttributionClass::Internal,
                "first result row",
                None,
            );
            log.routing_id = req.routing_id.clone();
            writer.write(&log).await.unwrap();

            // The switch must now cancel this request (dead consumer).
            loop {
                let f = reader.read().await.unwrap().expect("expected Cancel");
                if f.frame_type == FrameType::Cancel {
                    assert_eq!(f.id, req.id, "cancel targets the abandoned request");
                    return;
                }
            }
        });

        let switch = Arc::new(
            RelaySwitch::new(
                wrap_with_test_ids(vec![engine_sock]),
                test_fabric_registry(),
                test_policy(),
            )
            .await
            .unwrap(),
        );
        switch.start_background_pump();

        let (rid, rx) = switch
            .execute_cap("cap:effect=none", vec![], "application/cbor")
            .await
            .expect("execute_cap");
        // The caller abandons the request (timed-out/cancelled future).
        drop(rx);
        let _ = rid;

        // The slave streams a frame into the dead channel; the switch must
        // count the drop and cancel upstream (the slave task asserts Cancel).
        tokio::time::timeout(std::time::Duration::from_secs(5), slave)
            .await
            .expect("slave must observe Cancel before timeout")
            .expect("slave task must not panic");

        let stats = switch.protocol_stats().await;
        assert_eq!(
            stats.drops.by_reason.get("channel_closed"),
            Some(&1),
            "the abandoned frame is a counted channel_closed drop"
        );
        assert_eq!(
            stats.requests.terminated_by_kind.get("cancelled"),
            Some(&1),
            "the abandoned request terminates as cancelled — it never lingers"
        );
        assert!(
            stats.requests.active.is_empty(),
            "no state remains for the abandoned request (L7)"
        );
    }

    // TEST7091: Host protocol stats carried by a master's RelayNotify are
    // RETAINED by the switch (not parsed-and-discarded) and surface in
    // `protocol_stats().hosts` keyed by master id; a master that has not yet
    // advertised stats is absent from the map — never a zeroed placeholder.
    #[tokio::test]
    async fn test7091_switch_retains_host_protocol_stats_from_relay_notify() {
        let (engine_sock, slave_sock) = UnixStream::pair().unwrap();

        let slave = tokio::spawn(async move {
            let (reader, mut writer) = slave_notify_with_identity(
                slave_sock,
                &serde_json::json!(["cap:effect=none"]),
                &Limits::default(),
            )
            .await;

            // Republish the SAME inventory (no cap change → no re-verify),
            // now carrying host protocol stats — the periodic refresh path.
            let notify_payload = serde_json::json!({
                "installed_cartridges": [
                    {
                        "registry_url": null,
                        "channel": "release",
                        "id": "test-cartridge",
                        "version": "0.0.0",
                        "sha256": unique_test_sha256(),
                    "runtime_stats": {
                        "running": true,
                        "pools": test_pool_states_json(&["cap:effect=none"], 0, 0),
                        "active_request_count": 0,
                        "peer_request_count": 0,
                        "memory_footprint_mb": 0,
                        "memory_rss_mb": 0,
                        "restart_count": 0
                    },
                        "cap_groups": [
                            {
                                "name": "test",
                                "caps": [
                                    { "urn": "cap:effect=none", "title": "test", "aliases": ["test"], "args": [] }
                                ],
                                "adapter_urns": [],
                            }
                        ],
                    }
                ],
                "host_protocol_stats": {
                    "drops": { "total": 1, "by_reason": { "no_route": 1 } },
                    "stragglers": { "total": 2, "by_frame_type": { "credit": 2 } },
                    "outgoing_rids": 4,
                    "incoming_rxids": 6,
                    "incoming_to_peer_rids": 0,
                    "outgoing_max_seq": 2,
                    "routing_gc_runs_total": 1,
                    "routing_gc_evicted_total": 9,
                },
            });
            writer
                .write(&Frame::relay_notify(
                    &serde_json::to_vec(&notify_payload).unwrap(),
                    &Limits::default(),
                ))
                .await
                .unwrap();
            // Keep the connection open until the assertion side finishes.
            (reader, writer)
        });

        let switch = Arc::new(
            RelaySwitch::new(
                wrap_with_test_ids(vec![engine_sock]),
                test_fabric_registry(),
                test_policy(),
            )
            .await
            .unwrap(),
        );

        // The initial advertisement carried no host stats: absent, not zeroed.
        assert!(
            switch.protocol_stats().await.hosts.is_empty(),
            "no host stats before a RelayNotify carries them"
        );

        switch.start_background_pump();

        let stats = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let stats = switch.protocol_stats().await;
                if let Some(host) = stats.hosts.get("test-master-0") {
                    return host.clone();
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("host stats must surface in protocol_stats().hosts after RelayNotify");

        assert_eq!(stats.drops.total, 1);
        assert_eq!(stats.drops.by_reason.get("no_route"), Some(&1));
        assert_eq!(
            stats.stragglers.by_frame_type.get("credit"),
            Some(&2),
            "benign stragglers surface separately from drops"
        );
        assert_eq!(stats.incoming_rxids, 6);
        assert_eq!(stats.routing_gc_evicted_total, 9);
        drop(slave);
    }

    // TEST7025: A flow frame for a request with no routing state is a counted no_route drop — not a protocol error and not a silent loss — observable in the protocol stats snapshot.
    #[tokio::test]
    async fn test7025_unroutable_flow_frame_is_counted_drop() {
        let registry = test_fabric_registry();
        let switch = RelaySwitch::new(wrap_with_test_ids(vec![]), registry, test_policy())
            .await
            .expect("empty relay switch must construct");

        // Response continuation (has XID) for a key that was never registered
        // (or already terminated): must be dropped + counted, never an error.
        let mut orphan = Frame::progress(MessageId::new_uuid(), 0.5, "orphan");
        orphan.routing_id = Some(MessageId::Uint(999));
        let result = switch
            .handle_master_frame(0, orphan)
            .await
            .expect("unroutable frame must not surface as an error (L6)");
        assert!(result.is_none(), "nothing to deliver");

        // Request continuation (no XID) for an unknown RID: same law.
        let mut chunk = Frame::new(FrameType::Chunk, MessageId::new_uuid());
        chunk.stream_id = Some("s".to_string());
        chunk.chunk_index = Some(0);
        chunk.checksum = Some(0);
        let result = switch
            .handle_master_frame(0, chunk)
            .await
            .expect("unknown request continuation must not error");
        assert!(result.is_none());

        let stats = switch.protocol_stats().await;
        assert_eq!(
            stats.drops.by_reason.get("no_route"),
            Some(&2),
            "both drops counted, exactly once each (L8): {:?}",
            stats.drops
        );
        assert!(stats.requests.active.is_empty());
    }

    // TEST7035: After END, the switch holds zero state for the request — entry, rid index, and response channel all released atomically, with the terminal delivered and a terminated summary recorded.
    #[tokio::test]
    async fn test7035_end_terminates_and_releases_all_state() {
        let registry = test_fabric_registry();
        let switch = RelaySwitch::new(wrap_with_test_ids(vec![]), registry, test_policy())
            .await
            .expect("empty relay switch must construct");

        let xid = MessageId::Uint(11);
        let rid = MessageId::new_uuid();
        let key = (xid.clone(), rid.clone());
        let (tx, mut rx) = mpsc::unbounded_channel();
        switch
            .requests
            .write()
            .await
            .register(
                key.clone(),
                RequestState::new(
                    RoutingEntry {
                        source_master_idx: None,
                        destination_master_idx: 0,
                        destination_cartridge: crate::bifaci::request_state::test_cartridge("test"),
                    },
                    None,
                    Some(tx),
                    false,
                    crate::bifaci::frame::DEFAULT_INITIAL_CREDIT,
                ),
            )
            .expect("registration must succeed");
        assert_eq!(switch.protocol_stats().await.requests.active.len(), 1);

        // Terminal END arrives from the master side.
        let mut end = Frame::end_ok_with(rid.clone(), None, Some(1.0), None);
        end.routing_id = Some(xid.clone());
        switch
            .handle_master_frame(0, end)
            .await
            .expect("terminal must route");

        // The terminal was DELIVERED to the waiting channel...
        let delivered = rx
            .recv()
            .await
            .expect("END must reach the response channel");
        assert_eq!(delivered.frame_type, FrameType::End);
        assert_eq!(delivered.final_progress(), Some(1.0));

        // ...and zero state remains (L7), with the lifecycle recorded.
        let stats = switch.protocol_stats().await;
        assert!(stats.requests.active.is_empty(), "no live entry after END");
        assert_eq!(stats.requests.terminated_by_kind.get("end"), Some(&1));
        let summary = stats
            .requests
            .recent_terminated
            .last()
            .expect("terminated summary must be recorded");
        assert_eq!(summary.rid, rid.to_string());
        assert_eq!(
            summary.frames_in, 1,
            "ingress recording captured the terminal frame"
        );

        // A follow-up frame for the released key is a BENIGN post-terminal
        // straggler — the expected teardown race, counted separately and
        // never as a drop; no_route stays reserved for RIDs the table never
        // knew (TEST8114).
        let mut late = Frame::progress(rid.clone(), 1.0, "late");
        late.routing_id = Some(xid);
        switch
            .handle_master_frame(0, late)
            .await
            .expect("post-terminal straggler must not error");
        let stats = switch.protocol_stats().await;
        assert_eq!(stats.stragglers.by_frame_type.get("log"), Some(&1));
        assert_eq!(
            stats.drops.total, 0,
            "a just-terminated request's straggler is benign — never a drop"
        );
    }

    // TEST7036: After ERR, the same total-cleanup invariant holds as after END, with kind err.
    #[tokio::test]
    async fn test7036_err_terminates_and_releases_all_state() {
        let registry = test_fabric_registry();
        let switch = RelaySwitch::new(wrap_with_test_ids(vec![]), registry, test_policy())
            .await
            .expect("empty relay switch must construct");

        let xid = MessageId::Uint(21);
        let rid = MessageId::new_uuid();
        let (tx, mut rx) = mpsc::unbounded_channel();
        switch
            .requests
            .write()
            .await
            .register(
                (xid.clone(), rid.clone()),
                RequestState::new(
                    RoutingEntry {
                        source_master_idx: None,
                        destination_master_idx: 0,
                        destination_cartridge: crate::bifaci::request_state::test_cartridge("test"),
                    },
                    None,
                    Some(tx),
                    false,
                    crate::bifaci::frame::DEFAULT_INITIAL_CREDIT,
                ),
            )
            .unwrap();

        let mut err = Frame::err(
            rid.clone(),
            "HANDLER_ERROR",
            crate::AttributionClass::Internal,
            "boom",
            None,
        );
        err.routing_id = Some(xid);
        switch.handle_master_frame(0, err).await.unwrap();

        let delivered = rx.recv().await.expect("ERR must reach the channel");
        assert_eq!(delivered.frame_type, FrameType::Err);
        assert_eq!(delivered.error_code(), Some("HANDLER_ERROR"));

        let stats = switch.protocol_stats().await;
        assert!(stats.requests.active.is_empty());
        assert_eq!(stats.requests.terminated_by_kind.get("err"), Some(&1));
    }

    // TEST7037: Cancelling a request terminates it AND its recursively-linked peer children — Cancel frames reach the destination, waiting channels get ERR CANCELLED, and zero state remains for parent or child.
    #[tokio::test]
    async fn test7037_cancel_cascades_to_children_and_cleans_all_state() {
        let (engine_socket, slave_socket) = UnixStream::pair().expect("socket pair");

        let limits = Limits::default();
        let caps = serde_json::json!([CAP_IDENTITY]);
        let slave_task = tokio::spawn(async move {
            let (mut reader, _writer) =
                slave_notify_with_identity(slave_socket, &caps, &limits).await;
            // Collect the Cancel frames the cascade sends us.
            let mut cancels = Vec::new();
            while cancels.len() < 2 {
                match reader.read().await {
                    Ok(Some(f)) if f.frame_type == FrameType::Cancel => cancels.push(f.id),
                    Ok(Some(_)) => {}
                    _ => break,
                }
            }
            cancels
        });

        let switch = RelaySwitch::new(
            wrap_with_test_ids(vec![engine_socket]),
            test_fabric_registry(),
            test_policy(),
        )
        .await
        .expect("switch with one master must construct");

        // Parent (engine-origin, has a waiting channel) + child peer call.
        let parent_key = (MessageId::Uint(1), MessageId::new_uuid());
        let child_key = (MessageId::Uint(2), MessageId::new_uuid());
        let (ptx, mut prx) = mpsc::unbounded_channel();
        {
            let mut requests = switch.requests.write().await;
            requests
                .register(
                    parent_key.clone(),
                    RequestState::new(
                        RoutingEntry {
                            source_master_idx: None,
                            destination_master_idx: 0,
                            destination_cartridge: crate::bifaci::request_state::test_cartridge("test"),
                        },
                        None,
                        Some(ptx),
                        false,
                    crate::bifaci::frame::DEFAULT_INITIAL_CREDIT,
                    ),
                )
                .unwrap();
            requests
                .register(
                    child_key.clone(),
                    RequestState::new(
                        RoutingEntry {
                            source_master_idx: Some(0),
                            destination_master_idx: 0,
                            destination_cartridge: crate::bifaci::request_state::test_cartridge("test"),
                        },
                        Some(0),
                        None,
                        true,
                    crate::bifaci::frame::DEFAULT_INITIAL_CREDIT,
                    ),
                )
                .unwrap();
            requests.link_child(&parent_key, child_key.clone());
        }

        switch.cancel_request(&parent_key.1, &CancelReason::user(false)).await;

        // Parent's waiter observes ERR CANCELLED.
        let delivered = prx.recv().await.expect("parent channel gets ERR");
        assert_eq!(delivered.error_code(), Some("CANCELLED"));

        // Both parent and child are fully released (L7), recorded cancelled.
        let stats = switch.protocol_stats().await;
        assert!(
            stats.requests.active.is_empty(),
            "no state for parent or child remains: {:?}",
            stats.requests.active
        );
        assert_eq!(stats.requests.terminated_by_kind.get("cancelled"), Some(&2));

        // The destination master received Cancel for BOTH rids.
        let cancels = slave_task.await.expect("slave task");
        assert_eq!(cancels.len(), 2, "parent + cascaded child Cancel frames");
        assert!(cancels.contains(&parent_key.1));
        assert!(cancels.contains(&child_key.1));
    }

    // TEST1958: a cancel carries its ATTRIBUTION end to end — a collateral
    // cancel delivers ERR ABORTED_COLLATERAL (never CANCELLED) in the
    // ORIGINATING failure's class, naming the failed step; the Cancel frame
    // the destination receives carries the same attribution in its meta; the
    // cascaded child is cancelled under the same reason; and the terminated
    // ring records code, class and reason.
    #[tokio::test]
    async fn test1958_cancel_attribution_reaches_err_frame_and_terminated_ring() {
        use crate::failure::AttributionClass;
        let (engine_socket, slave_socket) = UnixStream::pair().expect("socket pair");

        let limits = Limits::default();
        let caps = serde_json::json!([CAP_IDENTITY]);
        let slave_task = tokio::spawn(async move {
            let (mut reader, _writer) =
                slave_notify_with_identity(slave_socket, &caps, &limits).await;
            let mut cancels = Vec::new();
            while cancels.len() < 2 {
                match reader.read().await {
                    Ok(Some(f)) if f.frame_type == FrameType::Cancel => cancels.push(f),
                    Ok(Some(_)) => {}
                    _ => break,
                }
            }
            cancels
        });

        let switch = RelaySwitch::new(
            wrap_with_test_ids(vec![engine_socket]),
            test_fabric_registry(),
            test_policy(),
        )
        .await
        .expect("switch with one master must construct");

        let parent_key = (MessageId::Uint(1), MessageId::new_uuid());
        let child_key = (MessageId::Uint(2), MessageId::new_uuid());
        let (ptx, mut prx) = mpsc::unbounded_channel();
        {
            let mut requests = switch.requests.write().await;
            requests
                .register(
                    parent_key.clone(),
                    RequestState::new(
                        RoutingEntry {
                            source_master_idx: None,
                            destination_master_idx: 0,
                            destination_cartridge: crate::bifaci::request_state::test_cartridge("test"),
                        },
                        None,
                        Some(ptx),
                        false,
                        crate::bifaci::frame::DEFAULT_INITIAL_CREDIT,
                    ),
                )
                .unwrap();
            requests
                .register(
                    child_key.clone(),
                    RequestState::new(
                        RoutingEntry {
                            source_master_idx: Some(0),
                            destination_master_idx: 0,
                            destination_cartridge: crate::bifaci::request_state::test_cartridge("test"),
                        },
                        Some(0),
                        None,
                        true,
                        crate::bifaci::frame::DEFAULT_INITIAL_CREDIT,
                    ),
                )
                .unwrap();
            requests.link_child(&parent_key, child_key.clone());
        }

        let reason = CancelReason::collateral(
            AttributionClass::Resource,
            "step s2 (cap:gen) failed: GPU_OUT_OF_MEMORY",
        );
        switch.cancel_request(&parent_key.1, &reason).await;

        let delivered = prx.recv().await.expect("parent channel gets ERR");
        assert_eq!(delivered.error_code(), Some("ABORTED_COLLATERAL"));
        assert_eq!(delivered.attribution_class().unwrap(), AttributionClass::Resource);
        let message = delivered.error_message().unwrap_or("");
        assert!(
            message.contains("step s2 (cap:gen) failed"),
            "the ERR names the originating failure: {message}"
        );
        assert!(!message.to_lowercase().contains("cancelled"), "{message}");

        let stats = switch.protocol_stats().await;
        assert!(stats.requests.active.is_empty());
        let parent_rid = parent_key.1.to_string();
        let child_rid = child_key.1.to_string();
        for rid in [&parent_rid, &child_rid] {
            let summary = stats
                .requests
                .recent_terminated
                .iter()
                .find(|t| &t.rid == rid)
                .expect("terminated ring holds the request");
            assert_eq!(summary.kind, TerminalKind::Cancelled);
            assert_eq!(summary.cancel_code.as_deref(), Some("ABORTED_COLLATERAL"));
            assert_eq!(summary.cancel_class, Some(AttributionClass::Resource));
            assert_eq!(summary.cancel_reason.as_deref(), reason.message.as_deref());
        }

        let cancels = slave_task.await.expect("slave task");
        assert_eq!(cancels.len(), 2);
        for frame in &cancels {
            assert_eq!(frame.cancel_reason(), Some(reason.clone()));
        }
    }

    // TEST1959: stop_request_feeds sends a CloseStream frame — not a Cancel
    // of any kind — and LEAVES the request live (the request ends naturally
    // after the drain), reports true for a live request and false for an
    // unknown one; and a request that does terminate afterwards is observable
    // via await_request_terminal — the evidence a stop verdict is built on.
    #[tokio::test]
    async fn test1959_stop_request_feeds_is_a_close_stream_with_evidence() {
        let (engine_socket, slave_socket) = UnixStream::pair().expect("socket pair");

        let limits = Limits::default();
        let caps = serde_json::json!([CAP_IDENTITY]);
        let slave_task = tokio::spawn(async move {
            let (mut reader, _writer) =
                slave_notify_with_identity(slave_socket, &caps, &limits).await;
            loop {
                match reader.read().await {
                    Ok(Some(f)) if f.frame_type == FrameType::CloseStream => break Some(f),
                    Ok(Some(f)) if f.frame_type == FrameType::Cancel => {
                        panic!("a stop must never be a Cancel frame")
                    }
                    Ok(Some(_)) => {}
                    _ => break None,
                }
            }
        });

        let switch = RelaySwitch::new(
            wrap_with_test_ids(vec![engine_socket]),
            test_fabric_registry(),
            test_policy(),
        )
        .await
        .expect("switch with one master must construct");

        let key = (MessageId::Uint(1), MessageId::new_uuid());
        let (tx, _rx) = mpsc::unbounded_channel();
        switch
            .requests
            .write()
            .await
            .register(
                key.clone(),
                RequestState::new(
                    RoutingEntry {
                        source_master_idx: None,
                        destination_master_idx: 0,
                        destination_cartridge: crate::bifaci::request_state::test_cartridge("test"),
                    },
                    None,
                    Some(tx),
                    false,
                    crate::bifaci::frame::DEFAULT_INITIAL_CREDIT,
                ),
            )
            .unwrap();

        assert!(
            !switch.stop_request_feeds(&MessageId::new_uuid()).await,
            "an unknown request is not stopped"
        );
        assert!(switch.stop_request_feeds(&key.1).await, "a live request is stopped");
        assert!(
            switch.is_request_live(&key.1).await,
            "a stop leaves host-side request state live — the request ends naturally"
        );
        let frame = slave_task
            .await
            .expect("slave task")
            .expect("destination receives the CloseStream");
        assert_eq!(frame.frame_type, FrameType::CloseStream);
        assert_eq!(frame.id, key.1);
        assert!(frame.stream_id.is_none(), "a run stop closes every live feed of the request");

        // No terminal yet: the await times out rather than inventing one.
        assert!(switch
            .await_request_terminal(&key.1, std::time::Duration::from_millis(60))
            .await
            .is_err());

        // The request ends naturally (END) — the evidence arrives.
        switch
            .requests
            .write()
            .await
            .terminate(&key, TerminalKind::End)
            .expect("live request terminates once");
        let summary = switch
            .await_request_terminal(&key.1, std::time::Duration::from_secs(1))
            .await
            .expect("terminal observed");
        assert_eq!(summary.kind, TerminalKind::End);
        assert!(summary.cancel_code.is_none());
    }

    // TEST1960: the stop verdict is built from evidence — nothing open is
    // NothingToStop (never a success), a stopped request that drains to END
    // counts as ended, one that ends with ERR is FeedFailed carrying that
    // error and said in its words, and one that never ends is FeedDidNotEnd at the deadline.
    #[tokio::test]
    async fn test1960_stop_feed_requests_verdict_from_evidence() {
        use crate::bifaci::live_feed::{stop_feed_requests, LiveInputRequests, StopInputsError};
        let closing = |rid: &MessageId| LiveInputRequests { feed_bearing: vec![rid.clone()], host_fed: Vec::new() };
        let (engine_socket, slave_socket) = UnixStream::pair().expect("socket pair");
        let limits = Limits::default();
        let caps = serde_json::json!([CAP_IDENTITY]);
        let _slave = tokio::spawn(async move {
            let (mut reader, _writer) =
                slave_notify_with_identity(slave_socket, &caps, &limits).await;
            while let Ok(Some(_)) = reader.read().await {}
        });
        let switch = Arc::new(
            RelaySwitch::new(
                wrap_with_test_ids(vec![engine_socket]),
                test_fabric_registry(),
                test_policy(),
            )
            .await
            .expect("switch with one master must construct"),
        );

        assert_eq!(
            stop_feed_requests(&switch, &LiveInputRequests::default(), 0, std::time::Duration::from_millis(50)).await,
            Err(StopInputsError::NothingToStop)
        );

        let register = |n: u64| {
            let key = (MessageId::Uint(n), MessageId::new_uuid());
            let (tx, rx) = mpsc::unbounded_channel();
            (key, tx, rx)
        };
        let (ends, tx_end, _rx_end) = register(1);
        let (fails, tx_fail, _rx_fail) = register(2);
        let (hangs, tx_hang, _rx_hang) = register(3);
        {
            let mut requests = switch.requests.write().await;
            for (key, tx) in [(&ends, tx_end), (&fails, tx_fail), (&hangs, tx_hang)] {
                requests
                    .register(
                        key.clone(),
                        RequestState::new(
                            RoutingEntry {
                                source_master_idx: None,
                                destination_master_idx: 0,
                                destination_cartridge: crate::bifaci::request_state::test_cartridge("test"),
                            },
                            None,
                            Some(tx),
                            false,
                            crate::bifaci::frame::DEFAULT_INITIAL_CREDIT,
                        ),
                    )
                    .unwrap();
            }
        }

        // Drive the terminals while the stop awaits them.
        let driver = {
            let switch = Arc::clone(&switch);
            let ends = ends.clone();
            let fails = fails.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(40)).await;
                let mut requests = switch.requests.write().await;
                requests.terminate(&ends, TerminalKind::End).unwrap();
                let silent = Frame::err(
                    fails.1.clone(),
                    "SILENT_INPUT",
                    crate::failure::AttributionClass::Input,
                    "nothing was heard",
                    None,
                );
                requests.terminate_failed(&fails, &silent).unwrap();
            })
        };

        let verdict = stop_feed_requests(
            &switch,
            &closing(&ends.1),
            1,
            std::time::Duration::from_secs(2),
        )
        .await
        .expect("a request that ENDs after the stop is a stopped input");
        assert_eq!(verdict.host_taps_closed, 1);
        assert_eq!(verdict.feed_requests_stopped, 1);
        assert_eq!(verdict.feeds_ended, 1);
        driver.await.unwrap();

        // Already ended before the stop: counted as stopped and ended.
        let verdict = stop_feed_requests(
            &switch,
            &closing(&ends.1),
            0,
            std::time::Duration::from_millis(50),
        )
        .await
        .expect("an already-ended request's input is not open");
        assert_eq!((verdict.feed_requests_stopped, verdict.feeds_ended), (1, 1));

        // Ended with ERR: the stop did not end the input cleanly.
        match stop_feed_requests(
            &switch,
            &closing(&fails.1),
            0,
            std::time::Duration::from_millis(50),
        )
        .await
        {
            Ok(outcome) => panic!("an ERR-terminated request is not a clean stop: {outcome:?}"),
            Err(error @ StopInputsError::FeedFailed { .. }) => {
                assert_eq!(error.to_string(), "nothing was heard", "said as the request's own reason, and nothing else");
                let StopInputsError::FeedFailed { rid, kind, failure } = error else { unreachable!() };
                assert_eq!(rid, fails.1.to_string());
                assert_eq!(kind, "err");
                let failure = failure.expect("the ERR's identity is carried");
                assert_eq!((failure.code.as_str(), failure.class), ("SILENT_INPUT", crate::failure::AttributionClass::Input));
            }
            Err(other) => panic!("expected FeedFailed, got {other:?}"),
        }

        // Never ends: the deadline names the request.
        match stop_feed_requests(
            &switch,
            &closing(&hangs.1),
            0,
            std::time::Duration::from_millis(80),
        )
        .await
        {
            Err(error @ StopInputsError::FeedDidNotEnd { .. }) => {
                let said = error.to_string();
                assert!(said.contains("has not finished") && !said.contains(&hangs.1.to_string()), "{said}");
                let StopInputsError::FeedDidNotEnd { rid, timeout_ms } = error else { unreachable!() };
                assert_eq!(rid, hangs.1.to_string());
                assert_eq!(timeout_ms, 80);
            }
            other => panic!("expected FeedDidNotEnd, got {other:?}"),
        }
    }

    // TEST7468: a request a host-opened feed streams to is sent nothing by a
    // stop — the host holds its tap — and its terminal is the evidence: END
    // counts it stopped and ended, beside the host taps the caller closed;
    // ERR is FeedFailed naming it; one the switch never knew is NoHost.
    #[tokio::test]
    async fn test7468_a_host_fed_request_is_awaited_and_never_sent_a_close_stream() {
        use crate::bifaci::live_feed::{stop_feed_requests, LiveInputRequests, StopInputsError};
        let (engine_socket, slave_socket) = UnixStream::pair().expect("socket pair");
        let limits = Limits::default();
        let caps = serde_json::json!([CAP_IDENTITY]);
        let (seen_tx, mut seen) = mpsc::unbounded_channel::<FrameType>();
        let _slave = tokio::spawn(async move {
            let (mut reader, _writer) = slave_notify_with_identity(slave_socket, &caps, &limits).await;
            while let Ok(Some(frame)) = reader.read().await {
                let _ = seen_tx.send(frame.frame_type);
            }
        });
        let switch = Arc::new(
            RelaySwitch::new(wrap_with_test_ids(vec![engine_socket]), test_fabric_registry(), test_policy())
                .await
                .expect("switch with one master must construct"),
        );
        let register = |n: u64| {
            let key = (MessageId::Uint(n), MessageId::new_uuid());
            let (tx, rx) = mpsc::unbounded_channel();
            (key, tx, rx)
        };
        let (ends, tx_end, _rx_end) = register(1);
        let (fails, tx_fail, _rx_fail) = register(2);
        {
            let mut requests = switch.requests.write().await;
            for (key, tx) in [(&ends, tx_end), (&fails, tx_fail)] {
                requests
                    .register(
                        key.clone(),
                        RequestState::new(
                            RoutingEntry {
                                source_master_idx: None,
                                destination_master_idx: 0,
                                destination_cartridge: crate::bifaci::request_state::test_cartridge("test"),
                            },
                            None,
                            Some(tx),
                            false,
                            crate::bifaci::frame::DEFAULT_INITIAL_CREDIT,
                        ),
                    )
                    .unwrap();
            }
        }
        let fed = |rid: &MessageId| LiveInputRequests { feed_bearing: Vec::new(), host_fed: vec![rid.clone()] };

        // The host ended the stream it fed; the request ENDs while the stop awaits it.
        let driver = {
            let switch = Arc::clone(&switch);
            let (ends, fails) = (ends.clone(), fails.clone());
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(40)).await;
                let mut requests = switch.requests.write().await;
                requests.terminate(&ends, TerminalKind::End).unwrap();
                let silent = Frame::err(
                    fails.1.clone(),
                    "SILENT_INPUT",
                    crate::failure::AttributionClass::Input,
                    "nothing was heard",
                    None,
                );
                requests.terminate_failed(&fails, &silent).unwrap();
            })
        };
        let verdict = stop_feed_requests(&switch, &fed(&ends.1), 1, std::time::Duration::from_secs(2))
            .await
            .expect("a host-fed request that ENDs after the stop is a stopped input");
        assert_eq!(
            (verdict.host_taps_closed, verdict.feed_requests_stopped, verdict.feeds_ended),
            (1, 1, 1)
        );
        driver.await.unwrap();
        match stop_feed_requests(&switch, &fed(&fails.1), 0, std::time::Duration::from_millis(50)).await {
            Err(error @ StopInputsError::FeedFailed { .. }) => {
                assert_eq!(error.to_string(), "nothing was heard", "said as the request's own reason, and nothing else");
                let StopInputsError::FeedFailed { rid, kind, failure } = error else { unreachable!() };
                assert_eq!(rid, fails.1.to_string());
                assert_eq!(kind, "err");
                let failure = failure.expect("the ERR's identity is carried");
                assert_eq!((failure.code.as_str(), failure.class), ("SILENT_INPUT", crate::failure::AttributionClass::Input));
            }
            other => panic!("expected FeedFailed, got {other:?}"),
        }
        assert_eq!(
            stop_feed_requests(&switch, &fed(&MessageId::new_uuid()), 0, std::time::Duration::from_millis(50)).await,
            Err(StopInputsError::NoHost)
        );
        // Nothing of the stop reached the cartridge.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        while let Ok(frame_type) = seen.try_recv() {
            assert_ne!(frame_type, FrameType::CloseStream, "a host-fed request is never sent a CloseStream");
        }
    }

    // TEST7038: Master death terminates every request routed to it with kind master_died, delivering synthetic MASTER_DIED ERRs to waiting channels and leaving zero state.
    #[tokio::test]
    async fn test7038_master_death_terminates_pending_requests() {
        let (engine_socket, slave_socket) = UnixStream::pair().expect("socket pair");

        let limits = Limits::default();
        let caps = serde_json::json!([CAP_IDENTITY]);
        let slave = tokio::spawn(async move {
            // Keep the connection alive until the test drops it.
            slave_notify_with_identity(slave_socket, &caps, &limits).await
        });

        let switch = RelaySwitch::new(
            wrap_with_test_ids(vec![engine_socket]),
            test_fabric_registry(),
            test_policy(),
        )
        .await
        .expect("switch with one master must construct");
        let _halves = slave.await.expect("slave handshake");

        let key = (MessageId::Uint(5), MessageId::new_uuid());
        let (tx, mut rx) = mpsc::unbounded_channel();
        switch
            .requests
            .write()
            .await
            .register(
                key.clone(),
                RequestState::new(
                    RoutingEntry {
                        source_master_idx: None,
                        destination_master_idx: 0,
                        destination_cartridge: crate::bifaci::request_state::test_cartridge("test"),
                    },
                    None,
                    Some(tx),
                    false,
                    crate::bifaci::frame::DEFAULT_INITIAL_CREDIT,
                ),
            )
            .unwrap();

        switch
            .handle_master_death(0)
            .await
            .expect("death handling must succeed");

        let delivered = rx.recv().await.expect("synthetic ERR must be delivered");
        assert_eq!(delivered.error_code(), Some("MASTER_DIED"));

        let stats = switch.protocol_stats().await;
        assert!(stats.requests.active.is_empty(), "zero state remains (L7)");
        assert_eq!(
            stats.requests.terminated_by_kind.get("master_died"),
            Some(&1)
        );
        let summary = stats.requests.recent_terminated.last().unwrap();
        assert_eq!(summary.rid, key.1.to_string());
    }

    /// A one-master switch whose master's connection ends, retired by its
    /// owner first or not, with a request pending on it: what was logged at
    /// warn and above meanwhile, and the code of the ERR the request got.
    async fn end_of_a_master(retire: bool) -> (Vec<(tracing::Level, String)>, Option<String>) {
        // This test's runtime runs every task on this thread, the switch's
        // reader included, so the thread's subscriber sees all they log.
        let (_collecting, logged) = crate::bifaci::logged::collect();

        let (engine_socket, slave_socket) = UnixStream::pair().expect("socket pair");
        let limits = Limits::default();
        let caps = serde_json::json!([CAP_IDENTITY]);
        let slave = tokio::spawn(async move { slave_notify_with_identity(slave_socket, &caps, &limits).await });
        let switch = RelaySwitch::new(
            wrap_with_test_ids(vec![engine_socket]),
            test_fabric_registry(),
            test_policy(),
        )
        .await
        .expect("switch with one master must construct");
        let halves = slave.await.expect("slave handshake");

        let key = (MessageId::Uint(5), MessageId::new_uuid());
        let (tx, mut rx) = mpsc::unbounded_channel();
        switch
            .requests
            .write()
            .await
            .register(
                key,
                RequestState::new(
                    RoutingEntry {
                        source_master_idx: None,
                        destination_master_idx: 0,
                        destination_cartridge: crate::bifaci::request_state::test_cartridge("test"),
                    },
                    None,
                    Some(tx),
                    false,
                    crate::bifaci::frame::DEFAULT_INITIAL_CREDIT,
                ),
            )
            .unwrap();

        if retire {
            switch.master_retirement(0).await.expect("master 0 exists").retire();
        }
        drop(halves);
        let reader = switch.masters.read().await[0]
            .reader_handle
            .lock()
            .await
            .take()
            .expect("master 0 has a reader");
        reader.await.expect("the reader ends at the connection's end");
        switch
            .handle_master_death(0)
            .await
            .expect("the end of a master is handled");

        let delivered = rx.recv().await.expect("the pending request is answered");
        let logged = logged
            .lock()
            .unwrap()
            .iter()
            .filter(|(level, _)| *level <= tracing::Level::WARN)
            .cloned()
            .collect();
        (logged, delivered.error_code().map(str::to_string))
    }

    // TEST8077: the end of a master's connection that its owner retired
    // first (a run's host shut down at the run's end) is no death: nothing
    // is logged at warn or above, while the switch still detaches it and
    // fails what was pending on it. The same end unretired is a death, said
    // at warn and error.
    #[tokio::test]
    async fn test8077_a_retired_master_ends_without_warning() {
        let (retired, retired_err) = end_of_a_master(true).await;
        assert!(retired.is_empty(), "a retired master's end is logged below warn: {retired:?}");
        assert_eq!(retired_err.as_deref(), Some("MASTER_DIED"), "what was pending on it is failed");

        let (died, died_err) = end_of_a_master(false).await;
        assert_eq!(died_err.as_deref(), Some("MASTER_DIED"));
        assert!(
            died.iter().any(|(level, message)| *level == tracing::Level::WARN && message.contains("socket closed (EOF)")),
            "an unretired end is warned of: {died:?}"
        );
        assert!(
            died.iter().any(|(level, message)| *level == tracing::Level::ERROR && message.contains("Master died")),
            "an unretired end is a death: {died:?}"
        );
    }

    // TEST1532: the cold-start canary — a NOT-RUNNING record's `all` pool is
    // clamped to capacity 1 regardless of what the pool map claims, so the
    // first dispatch to a cold cartridge is a single canary body and a
    // spawn-time failure costs one body, not a fleet. Running records keep
    // their advertised effective capacities, and an EMPTY pool map on an
    // operational record is a protocol error, never a free pass.
    #[test]
    fn test1532_not_running_canary_clamps_all_to_one() {
        let mut stats = CartridgeRuntimeStats::not_running();
        stats.pools = crate::bifaci::pools::decode_pool_states(
            test_pool_states_json(&["cap:effect=none"], 8, 0)
                .to_string()
                .as_bytes(),
        )
        .expect("test pool map must decode");

        let capacities = RelaySwitch::pool_capacities(&stats, "coldcart")
            .expect("a populated map must configure");
        let all = capacities
            .iter()
            .find(|(name, _)| name == crate::bifaci::pools::POOL_ALL)
            .expect("the mandatory 'all' pool");
        assert_eq!(all.1, 1, "cold start admits exactly one canary body");

        stats.running = true;
        let capacities = RelaySwitch::pool_capacities(&stats, "warmcart")
            .expect("a populated map must configure");
        let all = capacities
            .iter()
            .find(|(name, _)| name == crate::bifaci::pools::POOL_ALL)
            .expect("the mandatory 'all' pool");
        assert_eq!(all.1, 8, "a running record keeps its advertised capacity");

        stats.pools.clear();
        let error = RelaySwitch::pool_capacities(&stats, "emptycart")
            .expect_err("an empty pool map must refuse, never default");
        assert!(
            format!("{error}").contains("emptycart"),
            "the refusal must name the cartridge: {error}"
        );
    }

        // TEST1515: one INCOMPATIBLE install on a master's roster must not cost
    // the master its admission. An incompatible record (attachment_error set)
    // was never spawned, so it legitimately carries no runtime stats — it is
    // inventory the UI shows, not a handler anything routes to. Before this
    // rule, a single unparseable cartridge.json on disk refused the ENTIRE
    // daemon relay ("missing mandatory runtime_stats", retried forever),
    // taking every healthy cartridge down with it. The mandatory-stats rule
    // still holds where it means something: an OPERATIONAL record without
    // stats refuses the master.
    #[tokio::test]
    async fn test1515_incompatible_roster_record_does_not_refuse_the_master() {
        let registry = test_fabric_registry();
        let switch = RelaySwitch::new(wrap_with_test_ids(vec![]), registry, test_policy())
            .await
            .expect("empty relay switch must construct");

        let healthy = InstalledCartridgeRecord {
            registry_url: None,
            channel: crate::bifaci::cartridge_repo::CartridgeChannel::Nightly,
            id: "healthycart".to_string(),
            version: "1.0.0".to_string(),
            sha256: "aa".repeat(32),
            cap_groups: Vec::new(),
            attachment_error: None,
            runtime_stats: Some(CartridgeRuntimeStats {
                running: true,
                pools: crate::bifaci::pools::decode_pool_states(
                    test_pool_states_json(&[], 2, 0).to_string().as_bytes(),
                )
                .expect("test pool map must decode"),
                ..CartridgeRuntimeStats::not_running()
            }),
            lifecycle: CartridgeLifecycle::Operational,
        };
        let incompatible = InstalledCartridgeRecord {
            registry_url: Some("https://cartridges-staging.machinefabric.com/v1/manifest".to_string()),
            channel: crate::bifaci::cartridge_repo::CartridgeChannel::Nightly,
            id: "brokencart".to_string(),
            version: "1.2.3".to_string(),
            sha256: "bb".repeat(32),
            cap_groups: Vec::new(),
            attachment_error: Some(CartridgeAttachmentError {
                kind: CartridgeAttachmentErrorKind::ManifestInvalid,
                message: "invalid cartridge.json: unknown variant `x`".to_string(),
                detected_at_unix_seconds: 1_780_000_000,
            }),
            runtime_stats: None,
            lifecycle: CartridgeLifecycle::Discovered,
        };

        switch
            .configure_master_admission(0, &[healthy.clone(), incompatible])
            .expect("an incompatible record is inventory, not an admission failure");

        // The mandatory-stats rule is untouched where it is meaningful: an
        // operational record with no stats is a real protocol violation.
        let stats_less_operational = InstalledCartridgeRecord {
            runtime_stats: None,
            ..healthy
        };
        let err = switch
            .configure_master_admission(0, &[stats_less_operational])
            .expect_err("an operational record must carry runtime stats");
        assert!(
            err.to_string().contains("runtime_stats"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn test8114_straggler_for_terminated_request_is_benign_not_a_drop() {
        let registry = test_fabric_registry();
        let switch = RelaySwitch::new(wrap_with_test_ids(vec![]), registry, test_policy())
            .await
            .expect("empty relay switch must construct");

        let xid = MessageId::Uint(21);
        let rid = MessageId::new_uuid();
        let key = (xid.clone(), rid.clone());
        let (tx, mut rx) = mpsc::unbounded_channel();
        switch
            .requests
            .write()
            .await
            .register(
                key.clone(),
                RequestState::new(
                    RoutingEntry {
                        source_master_idx: None,
                        destination_master_idx: 0,
                        destination_cartridge: crate::bifaci::request_state::test_cartridge("test"),
                    },
                    None,
                    Some(tx),
                    false,
                    crate::bifaci::frame::DEFAULT_INITIAL_CREDIT,
                ),
            )
            .expect("registration must succeed");

        let mut end = Frame::end_ok_with(rid.clone(), None, Some(1.0), None);
        end.routing_id = Some(xid.clone());
        switch
            .handle_master_frame(0, end)
            .await
            .expect("terminal must route");
        assert_eq!(
            rx.recv().await.expect("END delivered").frame_type,
            FrameType::End
        );

        // A response continuation (has XID) that raced the END.
        let mut late = Frame::progress(rid.clone(), 0.9, "late");
        late.routing_id = Some(xid.clone());
        switch
            .handle_master_frame(0, late)
            .await
            .expect("post-terminal straggler must not error (L6)");

        // A request continuation (no XID) for the same terminated RID.
        let mut chunk = Frame::new(FrameType::Chunk, rid.clone());
        chunk.stream_id = Some("s".to_string());
        chunk.chunk_index = Some(0);
        chunk.checksum = Some(0);
        switch
            .handle_master_frame(0, chunk)
            .await
            .expect("post-terminal continuation must not error");

        // A duplicate terminal for the released request.
        let mut dup_end = Frame::end_ok_with(rid.clone(), None, Some(1.0), None);
        dup_end.routing_id = Some(xid.clone());
        switch
            .handle_master_frame(0, dup_end)
            .await
            .expect("duplicate terminal must not error");

        let stats = switch.protocol_stats().await;
        assert_eq!(
            stats.stragglers.total, 3,
            "all three post-terminal frames counted as benign stragglers: {:?}",
            stats.stragglers
        );
        assert_eq!(
            stats.stragglers.by_frame_type.get("log"),
            Some(&1),
            "the late progress LOG is named by frame type"
        );
        assert_eq!(
            stats.stragglers.by_frame_type.get("chunk"),
            Some(&1),
            "the late request continuation CHUNK is named by frame type"
        );
        assert_eq!(
            stats.stragglers.by_frame_type.get("end"),
            Some(&1),
            "the duplicate terminal END is named by frame type"
        );
        assert_eq!(
            stats.drops.total, 0,
            "a terminated request's stragglers are benign — never drops, never routing anomalies: {:?}",
            stats.drops
        );
    }

    // TEST8118: the flow ledger is a WINDOW — seeded with the request's
    // negotiated initial credit, consumed by chunks, replenished by grants —
    // and engine-originated frames sent through send_to_master are recorded
    // as its outbound half. Before this, engine grants and chunks bypassed
    // the ledger entirely, so every healthy stream snapshot read as negative
    // by exactly the un-seeded initial window.
    #[tokio::test]
    async fn test8118_send_to_master_records_outbound_flow_and_window() {
        let registry = test_fabric_registry();
        let switch = RelaySwitch::new(wrap_with_test_ids(vec![]), registry, test_policy())
            .await
            .expect("empty relay switch must construct");

        let xid = MessageId::Uint(31);
        let rid = MessageId::Uint(310);
        let key = (xid.clone(), rid.clone());
        switch
            .requests
            .write()
            .await
            .register(
                key.clone(),
                RequestState::new(
                    RoutingEntry {
                        source_master_idx: None,
                        destination_master_idx: 0,
                        destination_cartridge: crate::bifaci::request_state::test_cartridge("test"),
                    },
                    None,
                    None,
                    false,
                    5, // negotiated window under test — odd-sized so seed arithmetic is visible
                ),
            )
            .expect("registration must succeed");

        // An outbound chunk and an outbound grant from the engine side. There
        // is no master 0 attached, so delivery fails — but the ledger records
        // BEFORE the write, exactly like the inbound path records before
        // routing, so stats never depend on delivery succeeding.
        let payload = vec![0u8; 7];
        let checksum = Frame::compute_checksum(&payload);
        let mut chunk = Frame::chunk(rid.clone(), "s".to_string(), 0, payload, 0, checksum);
        chunk.routing_id = Some(xid.clone());
        let _ = switch.send_to_master(chunk, None).await;

        let mut credit = Frame::credit(
            rid.clone(),
            Some("s".to_string()),
            3,
            crate::bifaci::frame::CreditDirection::Response,
        );
        credit.routing_id = Some(xid.clone());
        let _ = switch.send_to_master(credit, None).await;

        let stats = switch.protocol_stats().await;
        let req = stats
            .requests
            .active
            .iter()
            .find(|r| r.rid == rid.to_string())
            .expect("request must still be active");
        let stream = req
            .streams
            .iter()
            .find(|s| s.stream_id == Some("s".to_string()))
            .expect("stream ledger must exist for the outbound flow");
        assert_eq!(stream.stats.chunks_out, 1, "outbound chunk recorded");
        assert_eq!(stream.stats.bytes_out, 7, "outbound bytes recorded");
        assert_eq!(
            stream.stats.credit_outstanding,
            5 - 1 + 3,
            "window = seed - chunks + grants, never a bare running delta"
        );
    }

    // TEST7446: a frame pump asked to stop while it waits for a frame stops at
    // once, never when a read of its would have timed out: whoever stops it
    // (a run, once its last step is collected) is not kept waiting. The
    // runtime's clock is paused, so any wait on a timer shows as time passed.
    #[tokio::test(start_paused = true)]
    async fn test7446_a_frame_pump_asked_to_stop_stops_at_once() {
        let switch = Arc::new(
            RelaySwitch::new(wrap_with_test_ids(vec![]), test_fabric_registry(), test_policy())
                .await
                .expect("empty relay switch must construct"),
        );
        let pump = FramePump::start(switch.clone(), "test pump");
        // The pump is waiting on the switch, which receives nothing.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let asked = tokio::time::Instant::now();
        pump.stop().await.expect("the pump ends without a panic");
        assert_eq!(asked.elapsed(), std::time::Duration::ZERO, "the pump stops without waiting on a timer");

        // A pump stopped before it ever waits stops at once too.
        let pump = FramePump::start(switch, "test pump");
        let asked = tokio::time::Instant::now();
        pump.stop().await.expect("the pump ends without a panic");
        assert_eq!(asked.elapsed(), std::time::Duration::ZERO, "the pump stops without waiting on a timer");
    }
}
