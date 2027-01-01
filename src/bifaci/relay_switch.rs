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
use crate::bifaci::local_socket::UnixStream;
use crate::bifaci::peer_hold::{
    Arrived, Holds, PeerHoldBound, PeerProvider, PeerRefusal, Released, Settlement,
};
use crate::bifaci::peer_watch::PeerWatcher;
use crate::formal::bifaci::announce as model;
use crate::cap::registry::FabricRegistry;
use crate::planner::live_cap_fab::{LiveCapFab, ReachableTargets, Strand};
use crate::planner::plan_space::PlanError;
use crate::urn::media_urn::MediaUrn;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;
use tokio::io::{AsyncRead, AsyncWrite, BufReader, BufWriter};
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
    /// Why the host is not ready, once there is a reason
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
    /// Held back, and nothing is wrong with it: its host is starting it for the
    /// first time, to see what it can do. It is attached, or refused, as soon as
    /// it has greeted or has not.
    AwaitsGreeting,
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
#[serde(try_from = "AnnouncedRecord")]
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
    /// The caps the host knows a cartridge with an `attachment_error` to
    /// declare. Nothing is routed by them: they name the cartridge that would
    /// have served.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub declared_caps: Vec<crate::CapUrn>,
    /// Live runtime statistics from the owning host. `None` for cartridges
    /// on hosts that don't track process state (e.g. in-process
    /// cartridges handled directly by the engine).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_stats: Option<CartridgeRuntimeStats>,
}

/// A record as it arrives. An attached cartridge and one that is not have one
/// shape each, and a record that is neither is refused.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct AnnouncedRecord {
    registry_url: Option<String>,
    channel: crate::bifaci::cartridge_repo::CartridgeChannel,
    id: String,
    version: String,
    sha256: String,
    cap_groups: Option<Vec<crate::bifaci::manifest::CapGroup>>,
    attachment_error: Option<CartridgeAttachmentError>,
    declared_caps: Option<Vec<crate::CapUrn>>,
    runtime_stats: Option<CartridgeRuntimeStats>,
}

impl TryFrom<AnnouncedRecord> for InstalledCartridgeRecord {
    type Error = String;

    fn try_from(record: AnnouncedRecord) -> Result<Self, String> {
        match (&record.attachment_error, &record.cap_groups, &record.declared_caps) {
            (Some(_), Some(_), _) => {
                return Err(format!("the record of '{}' carries both 'attachment_error' and 'cap_groups'", record.id))
            }
            (None, _, Some(_)) => {
                return Err(format!("the record of '{}' carries 'declared_caps' and no 'attachment_error'", record.id))
            }
            _ => {}
        }
        Ok(Self {
            registry_url: record.registry_url,
            channel: record.channel,
            id: record.id,
            version: record.version,
            sha256: record.sha256,
            cap_groups: record.cap_groups.unwrap_or_default(),
            attachment_error: record.attachment_error,
            declared_caps: record.declared_caps.unwrap_or_default(),
            runtime_stats: record.runtime_stats,
        })
    }
}

/// How long a host that has connected is given to announce. It does so at once,
/// whether or not it has looked at what is installed.
const HOST_OPENING_LIMIT: std::time::Duration = std::time::Duration::from_secs(30);

/// What a host sends, read to its end: the host hung up.
type ToSwitch = Box<dyn AsyncRead + Send + Unpin>;

/// What is sent to a host, which reads its end once this is dropped.
type FromSwitch = Box<dyn AsyncWrite + Send + Unpin>;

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
    /// The caps its host knows it to have: those it is attached with, or those
    /// it declared when it is not attached.
    fn known_caps(&self) -> Vec<crate::CapUrn> {
        match &self.attachment_error {
            Some(_) => self.declared_caps.clone(),
            None => self.cap_groups.iter().flat_map(|group| group.caps.iter().map(|cap| cap.urn.clone())).collect(),
        }
    }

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

/// What a host announces in a RelayNotify: everything installed, whole. It
/// stands in place of the announcement before it.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RelayNotifyCapabilitiesPayload {
    /// Whether the host has looked at what is installed. One that joins before
    /// its first discovery has ended announces nothing installed, and false.
    pub discovered: bool,
    pub installed_cartridges: Vec<InstalledCartridgeRecord>,
    /// Host-level protocol observability (L8): drop counters, routing-table
    /// sizes, GC totals. Refreshed with each stats republish so the engine
    /// can surface the state of communications per host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_protocol_stats: Option<crate::bifaci::host_runtime::HostProtocolStats>,
}

impl RelayNotifyCapabilitiesPayload {
    /// What a host that has looked (`discovered`), or not yet, announces.
    pub fn new(discovered: bool, installed_cartridges: Vec<InstalledCartridgeRecord>) -> Self {
        Self {
            discovered,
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

/// How long a question to a host stays unanswered before the next of its
/// cartridges is asked as well, and how long after every one was asked in vain
/// the questions begin again (`hostTick`).
const HOST_TICK: std::time::Duration = std::time::Duration::from_secs(10);

/// A question put to a host: a call of the identity capability of one of the
/// cartridges it attaches.
#[derive(Debug, Clone)]
struct HostQuestion {
    master_idx: usize,
    /// The connection it is asked on ([`HostWatch::connection`]).
    connection: u64,
    /// Which question of that connection it is.
    number: u64,
    cartridge: CartridgeAddress,
}

/// What the switch holds of one host: whether it answers on its present
/// connection, and the questions put to it. Every decision is the proved
/// model's (`CapDAG.Bifaci.Announce`); this carries them out. It holds nothing
/// about whether a cartridge may be used: that is what the host announced.
struct HostWatch {
    master_idx: usize,
    /// The number of the slot's present connection. What comes of an earlier
    /// one — a frame, its end, an answer — is not this one's.
    connection: u64,
    connected: bool,
    view: model::HostView,
    /// Whether the host has said it has looked at what is installed.
    discovered: bool,
    /// How many announcements of this connection were taken or refused.
    announcements: u64,
    /// The cartridges the last announcement attaches, in its order.
    attached: Vec<CartridgeAddress>,
    /// The open questions, by the cartridge asked.
    open: HashMap<String, u64>,
    numbered: u64,
    /// Why each cartridge asked was no answer, since the host attaches it.
    unanswered: Vec<(String, String)>,
    /// Why nothing goes to the host whatever it is asked: its last announcement
    /// could not be read, or its connection ended.
    trouble: Option<String>,
    /// When time is next counted against the host ([`HOST_TICK`]).
    tick_at: Option<tokio::time::Instant>,
}

impl HostWatch {
    /// A host whose connection has just opened.
    fn opened(master_idx: usize, connection: u64) -> Self {
        Self {
            master_idx,
            connection,
            connected: true,
            view: model::host_view::host_opened(),
            discovered: false,
            announcements: 0,
            attached: Vec::new(),
            open: HashMap::new(),
            numbered: 0,
            unanswered: Vec::new(),
            trouble: None,
            tick_at: None,
        }
    }

    fn ready(&self) -> bool {
        self.connected && model::host_view::host_ready(self.view.clone())
    }

    /// Whether the host may still turn out to be ready: it is being asked.
    fn being_asked(&self) -> bool {
        self.connected
            && !self.view.unreadable
            && !self.ready()
            && !model::host_view::host_silent(self.view.clone())
    }

    /// Why the host is not ready, as far as is known: nothing while it is ready,
    /// or has been asked nothing it has failed to answer.
    fn why_not_ready(&self) -> Option<String> {
        if self.ready() {
            return None;
        }
        if let Some(trouble) = &self.trouble {
            return Some(trouble.clone());
        }
        let said: Vec<&str> = self.unanswered.iter().map(|(_, why)| why.as_str()).collect();
        (!said.is_empty()).then(|| said.join("; "))
    }

    /// The cartridges calls go to.
    fn routes(&self) -> HashSet<String> {
        if !self.connected {
            return HashSet::new();
        }
        model::host_view::host_routes(self.view.clone()).iter().cloned().collect()
    }

    /// The host announced this.
    fn announced(&mut self, discovered: bool, attached: Vec<CartridgeAddress>) -> Option<HostQuestion> {
        self.announcements += 1;
        self.discovered = discovered;
        self.trouble = None;
        let names: Vec<String> = attached.iter().map(ToString::to_string).collect();
        self.attached = attached;
        self.unanswered.retain(|(cartridge, _)| names.contains(cartridge));
        let step = model::host_view::host_announced(self.view.clone(), names.into_iter().collect());
        self.take(step)
    }

    /// The host announced something that cannot be read, and why.
    fn malformed(&mut self, why: String) {
        self.announcements += 1;
        self.trouble = Some(why);
        self.view = model::host_view::host_malformed(self.view.clone());
        self.settle();
    }

    /// What came of `question`: an answer, or why it was none.
    fn answered(&mut self, question: &HostQuestion, answer: Result<(), String>) -> Option<HostQuestion> {
        let cartridge = question.cartridge.to_string();
        if question.connection != self.connection || self.open.get(&cartridge) != Some(&question.number) {
            return None;
        }
        let proven = answer.is_ok();
        if let Err(why) = answer {
            self.unanswered.retain(|(asked, _)| *asked != cartridge);
            self.unanswered.push((cartridge.clone(), format!("'{}' {why}", question.cartridge.id)));
        }
        let step = model::host_view::host_answered(self.view.clone(), cartridge, proven);
        let next = self.take(step);
        if model::host_view::host_silent(self.view.clone()) {
            self.tick_at = Some(tokio::time::Instant::now() + HOST_TICK);
        }
        next
    }

    /// Count the time, when it is time to.
    fn tick(&mut self, now: tokio::time::Instant) -> Option<HostQuestion> {
        if !self.tick_at.is_some_and(|at| at <= now) {
            return None;
        }
        self.tick_at = None;
        let step = model::host_view::host_tick(self.view.clone());
        self.take(step)
    }

    /// The connection ended, and why.
    fn ended(&mut self, why: String) {
        self.connected = false;
        self.view = model::host_view::host_opened();
        self.attached.clear();
        self.unanswered.clear();
        self.trouble = Some(why);
        self.settle();
    }

    fn take(&mut self, step: model::HostStep) -> Option<HostQuestion> {
        self.view = step.view;
        let question = step.ask.map(|name| {
            self.numbered += 1;
            let cartridge = self
                .attached
                .iter()
                .find(|cartridge| cartridge.to_string() == name)
                .expect("the model asks only a cartridge the host attaches")
                .clone();
            self.open.insert(name, self.numbered);
            self.tick_at = None;
            HostQuestion {
                master_idx: self.master_idx,
                connection: self.connection,
                number: self.numbered,
                cartridge,
            }
        });
        self.settle();
        question
    }

    /// Bring what follows from the view in line with it: the open questions,
    /// and whether time counts against the host.
    fn settle(&mut self) {
        let open: HashSet<String> =
            self.view.asked.iter().filter(|asked| asked.opened).map(|asked| asked.cartridge.clone()).collect();
        self.open.retain(|cartridge, _| open.contains(cartridge));
        if self.ready() {
            self.unanswered.clear();
        }
        if !(self.connected && model::host_view::host_timed(self.view.clone())) {
            self.tick_at = None;
        } else if self.tick_at.is_none() {
            self.tick_at = Some(tokio::time::Instant::now() + HOST_TICK);
        }
    }
}

/// What a RelayNotify says, read whole before anything of it is taken.
struct Announcement {
    manifest: Vec<u8>,
    payload: RelayNotifyCapabilitiesPayload,
    limits: Limits,
    /// The pools of each cartridge it attaches, to admit calls by.
    pools: Vec<(CartridgeAddress, Vec<(String, usize)>)>,
}

impl Announcement {
    /// Read `notify`; the error says what is wrong with it.
    fn read(notify: &Frame) -> Result<Self, RelaySwitchError> {
        let manifest =
            notify.relay_notify_manifest().map_err(|e| RelaySwitchError::Protocol(e.to_string()))?.to_vec();
        let payload = parse_relay_notify_payload(&manifest)?;
        let limits = notify.relay_notify_limits().map_err(|e| RelaySwitchError::Protocol(e.to_string()))?;
        let mut pools: Vec<(CartridgeAddress, Vec<(String, usize)>)> = Vec::new();
        for cartridge in attached(&payload.installed_cartridges) {
            let address = CartridgeAddress::of(cartridge);
            let stats = cartridge.runtime_stats.as_ref().ok_or_else(|| {
                RelaySwitchError::Protocol(format!("attaches '{}' with no runtime_stats", cartridge.id))
            })?;
            if pools.iter().any(|(other, _)| *other == address) {
                return Err(RelaySwitchError::Protocol(format!(
                    "attaches {address} twice: a host refuses two artifacts of one identity"
                )));
            }
            pools.push((address, RelaySwitch::pool_capacities(stats, &cartridge.id)?));
        }
        Ok(Self { manifest, payload, limits, pools })
    }
}

/// Those of `cartridges` their host attaches.
fn attached(cartridges: &[InstalledCartridgeRecord]) -> impl Iterator<Item = &InstalledCartridgeRecord> {
    cartridges.iter().filter(|cartridge| cartridge.attachment_error.is_none())
}

/// What is installed, as the hosts of a switch have announced it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Inventory {
    pub hosts: Vec<HostInventory>,
}

/// What one host has announced, and whether it answers.
#[derive(Debug, Clone, PartialEq)]
pub struct HostInventory {
    /// The slot's id ([`RelaySwitch::add_master`]).
    pub id: String,
    /// Whether the host has looked at what is installed; false once its
    /// connection has ended.
    pub discovered: bool,
    /// Whether calls go to it.
    pub ready: bool,
    /// Why it is not ready, once it has been asked and has not answered, or
    /// cannot be.
    pub waiting_reason: Option<String>,
    pub cartridges: Vec<InstalledCartridgeRecord>,
}

impl Inventory {
    /// Every installed cartridge, sorted by identity
    /// ([`InstalledCartridgeRecord::identity_cmp`]), a cartridge of two hosts
    /// once. One host may refuse a copy of a cartridge another attaches: both
    /// records stay, the attached one first, or the refusal would be said
    /// nowhere.
    pub fn cartridges(&self) -> Vec<InstalledCartridgeRecord> {
        let mut all: Vec<InstalledCartridgeRecord> =
            self.hosts.iter().flat_map(|host| host.cartridges.iter().cloned()).collect();
        all.sort_by(|left, right| {
            left.identity_cmp(right)
                .then_with(|| left.attachment_error.is_some().cmp(&right.attachment_error.is_some()))
        });
        all.dedup_by(|left, right| {
            left.identity_cmp(right).is_eq() && left.attachment_error.is_some() == right.attachment_error.is_some()
        });
        all
    }
}

/// Put `question` and tell the switch what came of it. The switch is held only
/// while it is spoken to, so a question nobody answers keeps none alive.
async fn ask_host(switch: std::sync::Weak<RelaySwitch>, question: HostQuestion) {
    let Some(asked) = switch.upgrade() else { return };
    let sent = asked.send_question(&question).await;
    drop(asked);
    let answer = match sent {
        Err(why) => Err(why),
        Ok((key, mut frames)) => {
            let answer = tokio::time::timeout(IDENTITY_PROBE_TIMEOUT, hear_host(&mut frames))
                .await
                .unwrap_or_else(|_| Err(format!("did not answer within {} s", IDENTITY_PROBE_TIMEOUT.as_secs())));
            let Some(asked) = switch.upgrade() else { return };
            // Ended here too when nothing ended it: a request is never left open.
            let kind = if answer.is_ok() { TerminalKind::End } else { TerminalKind::Err };
            asked.requests.write().await.terminate(&key, kind);
            answer
        }
    };
    if let Some(asked) = switch.upgrade() {
        asked.host_answered(&question, answer).await;
    }
}

/// Whether what comes back of a question is an answer of the host: the echo, or
/// its refusal of the cartridge asked (`provesHost`). The error says what else
/// it was.
async fn hear_host(frames: &mut mpsc::UnboundedReceiver<Frame>) -> Result<(), String> {
    let mut echo = IdentityEcho::default();
    loop {
        let Some(frame) = frames.recv().await else {
            return Err("was not answered: the question was dropped".to_string());
        };
        if frame.frame_type == FrameType::Err
            && frame.error_code().is_some_and(|code| model::proves_host(code.to_string()))
        {
            return Ok(());
        }
        match echo.accept(&frame) {
            Ok(Some(())) => return Ok(()),
            Ok(None) => {}
            Err(why) => return Err(format!("answered wrongly: {why}")),
        }
    }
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
    socket_writer: Mutex<FrameWriter<BufWriter<FromSwitch>>>,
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
    /// Whether the host answers, and what is asked of it ([`HostWatch`]).
    watch: std::sync::Mutex<HostWatch>,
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
    /// Whether the master's owner has retired this connection. Replaced
    /// on reattach: a new connection is not retired.
    retirement: std::sync::Mutex<MasterRetirement>,
}

impl MasterConnection {
    fn watch(&self) -> std::sync::MutexGuard<'_, HostWatch> {
        self.watch.lock().expect("a host's watch is never poisoned")
    }

    /// Whether calls go to this host.
    fn ready(&self) -> bool {
        self.watch().ready()
    }

    /// Why none do, in words.
    fn why_not_ready(&self) -> String {
        self.watch().why_not_ready().unwrap_or_else(|| "its host has not answered yet".to_string())
    }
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
///
/// It reads nothing before `opened`: what the host sends after its opening is
/// taken after the opening is, by a slot that holds the connection. An `opened`
/// that is dropped is a join that did not come about, and nothing is read.
fn spawn_master_reader(
    master_idx: usize,
    connection: u64,
    mut reader: FrameReader<BufReader<ToSwitch>>,
    tx: mpsc::UnboundedSender<Inbound>,
    retirement: MasterRetirement,
    opened: tokio::sync::oneshot::Receiver<()>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        if opened.await.is_err() {
            return;
        }
        loop {
            match reader.read().await {
                Ok(Some(frame)) => {
                    if tx.send(Inbound::Frame(master_idx, connection, Ok(frame))).is_err() {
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
                    let _ = tx.send(Inbound::Frame(master_idx, connection, Err(CborError::UnexpectedEof)));
                    break;
                }
                Err(e) => {
                    if retirement.is_retired() {
                        debug!("[RelaySwitch] master {} reader: socket error after retirement: {}", master_idx, e);
                    } else {
                        error!("[RelaySwitch] master {} reader: socket error: {}", master_idx, e);
                    }
                    let _ = tx.send(Inbound::Frame(master_idx, connection, Err(e)));
                    break;
                }
            }
        }
    })
}

impl std::fmt::Debug for MasterConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MasterConnection")
            .field("ready", &self.ready())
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
    /// How many graphs have been put in place.
    rebuilt: tokio::sync::watch::Sender<u64>,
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
            rebuilt: tokio::sync::watch::channel(0).0,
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
                self.rebuilt.send_modify(|rebuilt| *rebuilt += 1);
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
    /// Held while what follows from the hosts is built anew, from reading them to
    /// writing it, so that what is written last was read last.
    deriving: Mutex<()>,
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
    /// What the hosts have announced, and whether each answers, published
    /// whenever any of it changes.
    inventory_tx: tokio::sync::watch::Sender<Inventory>,
    /// Watch channel broadcasting the latest `aggregate_capabilities` bytes
    /// (the JSON array of *routable* cap URNs — union of healthy masters
    /// only). Subscribers receive the current value on subscribe and a fresh
    /// value every time `rebuild_capabilities` changes the routable set. This
    /// is the signal an engine-facing relay (e.g. the interop router) uses to
    /// re-advertise routability: a cap only appears here once its master is
    /// ready (it has answered), so it is the correct readiness signal —
    /// unlike the inventory, which is deliberately NOT filtered by it.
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
    /// host-question driver. Set by `Drop` so both tasks
    /// exit on their next iteration.
    background_pump_stop: Arc<AtomicBool>,
    /// Handles for the persistent background tasks (frame pump +
    /// host-question driver), stored so `Drop` can abort them when
    /// the switch goes away. Empty until `start_background_pump` is
    /// called exactly once after the switch is Arc-wrapped.
    background_pump_handle: std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>,
    /// The questions to put to hosts, and `None` when only the time of the next
    /// one has changed. The task that puts them
    /// ([`spawn_host_question_driver`](Self::spawn_host_question_driver))
    /// takes the other end.
    questions_tx: mpsc::UnboundedSender<Option<HostQuestion>>,
    questions_rx: std::sync::Mutex<Option<mpsc::UnboundedReceiver<Option<HostQuestion>>>>,
    /// The number the next connection takes ([`HostWatch::connection`]).
    connections: AtomicU64,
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
    /// A frame from a master, or the end of its connection, and which of the
    /// slot's connections it came by ([`HostWatch::connection`]).
    Frame(usize, u64, Result<Frame, CborError>),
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
    /// Each socket joins as by [`add_master`](Self::add_master). Whether a
    /// host answers is asked once the switch's background tasks run.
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
        // never ready.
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

        let (frame_tx, frame_rx) = mpsc::unbounded_channel();
        let (inventory_tx, _) = tokio::sync::watch::channel(Inventory::default());
        let (aggregate_capabilities_tx, _) = tokio::sync::watch::channel(
            serde_json::to_vec(&Vec::<String>::new())
                .expect("empty capability snapshot must serialize"),
        );
        let (questions_tx, questions_rx) = mpsc::unbounded_channel();
        let aggregate_capabilities = Arc::new(RwLock::new(
            serde_json::to_vec(&Vec::<String>::new()).expect("empty capability snapshot must serialize"),
        ));
        let live_cap_fab = Arc::new(LiveCapFabKeeper::new(
            Arc::clone(&aggregate_capabilities),
            Arc::clone(&fabric_registry),
        ));
        let switch = Self {
            masters: RwLock::new(Vec::new()),
            cap_table: RwLock::new(Vec::new()),
            requests: RwLock::new(RequestTable::new()),
            admission: AdmissionController::default(),
            drops: Arc::new(DropCounters::new()),
            stragglers: Arc::new(crate::bifaci::stats::StragglerCounters::new()),
            aggregate_capabilities,
            inventory_tx,
            aggregate_capabilities_tx,
            negotiated_limits: RwLock::new(Limits::default()),
            deriving: Mutex::new(()),
            frame_rx: Mutex::new(frame_rx),
            frame_tx,
            xid_counter: AtomicU64::new(0),
            live_cap_fab,
            fabric_registry,
            background_pump_stop: Arc::new(AtomicBool::new(false)),
            background_pump_handle: std::sync::Mutex::new(Vec::new()),
            questions_tx,
            questions_rx: std::sync::Mutex::new(Some(questions_rx)),
            connections: AtomicU64::new(0),
            add_master_lock: tokio::sync::Mutex::new(()),
            policy: std::sync::Mutex::new(policy),
            peer_providing: std::sync::OnceLock::new(),
            peer_watcher: std::sync::OnceLock::new(),
        };

        for (id, socket) in sockets {
            switch.add_master(id, socket).await?;
        }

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

    /// Every installed cartridge the hosts have announced, attached or with why
    /// it is not ([`Inventory::cartridges`]).
    pub async fn installed_cartridges(&self) -> Vec<InstalledCartridgeRecord> {
        self.inventory_tx.borrow().cartridges()
    }

    /// What the hosts have announced, and whether each answers: the present
    /// inventory at once, and each later one. A later one is published once the
    /// rebuild of the graph it calls for has been asked for
    /// ([`graph_is_current`](Self::graph_is_current)).
    pub fn subscribe_inventory(&self) -> tokio::sync::watch::Receiver<Inventory> {
        self.inventory_tx.subscribe()
    }

    /// Wait until the graph that targets and paths are found in holds every
    /// change made before this call. The error is why it could not be built.
    pub async fn graph_is_current(&self) -> Result<(), String> {
        self.live_cap_fab.graph().await.map(drop)
    }

    /// A number that changes each time the graph that targets and paths are
    /// found in has been rebuilt.
    pub fn subscribe_graph_rebuilds(&self) -> tokio::sync::watch::Receiver<u64> {
        self.live_cap_fab.rebuilt.subscribe()
    }

    /// Subscribe to changes in the *routable* capability set. The returned
    /// receiver yields the current `aggregate_capabilities` bytes (a JSON
    /// array of cap URNs) immediately and a fresh snapshot every time the
    /// routable set changes — including when a
    /// host has answered and its caps become routable.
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

        // Separate, so that an owner that reads the masters with its own loop,
        // and so must NOT start the frame pump above, can start it alone.
        if let Some(driver) = self.spawn_host_question_driver() {
            guard.push(driver);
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

    /// Start the task that finds out whether the hosts answer: it puts to them
    /// the questions the model asks (`CapDAG.Bifaci.Announce`), as the hosts
    /// announce, answer or let time pass. Each question runs in a task of its
    /// own and holds up neither another question nor the switch.
    ///
    /// The answers come as frames from the masters, so the switch's owner has
    /// to be reading them: [`start_background_pump`](Self::start_background_pump)
    /// reads and calls this; an owner with a read loop of its own, such as the
    /// interop router, calls this alone. Returns the task, or `None` when it has
    /// been started before.
    pub fn spawn_host_question_driver(self: &Arc<Self>) -> Option<tokio::task::JoinHandle<()>> {
        let mut questions =
            self.questions_rx.lock().expect("the questions' receiver is never poisoned").take()?;
        let weak = Arc::downgrade(self);
        Some(tokio::spawn(async move {
            loop {
                let Some(next_tick) = weak.upgrade().map(|switch| async move { switch.next_host_tick().await }) else {
                    break;
                };
                let next_tick = next_tick.await;
                tokio::select! {
                    question = questions.recv() => match question {
                        Some(Some(question)) => {
                            tokio::spawn(ask_host(weak.clone(), question));
                        }
                        Some(None) => {}
                        None => break, // the switch is gone
                    },
                    () = async {
                        match next_tick {
                            Some(at) => tokio::time::sleep_until(at).await,
                            None => std::future::pending().await,
                        }
                    } => {
                        let Some(switch) = weak.upgrade() else { break };
                        switch.tick_hosts().await;
                    }
                }
            }
        }))
    }

    /// When time next counts against a host.
    async fn next_host_tick(&self) -> Option<tokio::time::Instant> {
        self.masters.read().await.iter().filter_map(|master| master.watch().tick_at).min()
    }

    /// Count the time against the hosts it is due for.
    async fn tick_hosts(&self) {
        let now = tokio::time::Instant::now();
        let questions: Vec<HostQuestion> =
            self.masters.read().await.iter().filter_map(|master| master.watch().tick(now)).collect();
        for question in questions {
            self.put_question(Some(question));
        }
    }

    /// Hand a question, or the news that the time of the next has changed, to
    /// the driver. Before the driver is started it waits for it.
    fn put_question(&self, question: Option<HostQuestion>) {
        // A closed channel is a switch whose tasks have been stopped.
        let _ = self.questions_tx.send(question);
    }

    /// What came of `question`.
    async fn host_answered(&self, question: &HostQuestion, answer: Result<(), String>) {
        let next = {
            let masters = self.masters.read().await;
            let Some(master) = masters.get(question.master_idx) else { return };
            let mut watch = master.watch();
            if question.connection != watch.connection {
                return;
            }
            let was_ready = watch.ready();
            match &answer {
                Ok(()) => debug!(master = %master.id, cartridge = %question.cartridge, "[RelaySwitch] a host answered"),
                Err(why) => warn!(
                    target: "relay_switch",
                    master = %master.id,
                    cartridge = %question.cartridge,
                    reason = %why,
                    "[RelaySwitch] a question to a host was not answered"
                ),
            }
            let next = watch.answered(question, answer);
            if watch.ready() != was_ready {
                info!(master = %master.id, ready = watch.ready(), "[RelaySwitch] a host answers");
            } else if model::host_view::host_silent(watch.view.clone()) {
                error!(
                    target: "relay_switch",
                    master = %master.id,
                    reason = %watch.why_not_ready().unwrap_or_default(),
                    "[RelaySwitch] a host answers through none of its cartridges; it is asked again"
                );
            }
            next
        };
        self.put_question(next);
        self.rebuild_derived().await;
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
    /// - Why it is not ready, once there is a reason
    pub async fn get_master_health(&self) -> Vec<MasterHealthStatus> {
        let masters = self.masters.read().await;
        let mut result = Vec::with_capacity(masters.len());
        for (idx, master) in masters.iter().enumerate() {
            let (healthy, last_error) = {
                let watch = master.watch();
                (watch.ready(), watch.why_not_ready())
            };
            let cap_count = master.caps.read().await.len();
            let connected_seconds = master
                .connected_at
                .lock()
                .expect("connected_at mutex poisoned")
                .elapsed()
                .as_secs();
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
    /// has to refuse. A slot whose host is not ready (it has not
    /// answered yet) and whose reader lives is still attached: its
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
            .filter(|master| master.ready())
            .count()
    }

    /// Wait until the host behind master `master_idx` has looked at what is
    /// installed: an announcement of it says so, or cannot be read, or its
    /// connection has ended. A host given its cartridges as it is attached says
    /// so in its first announcement, which comes after the connection's
    /// opening; until it has, no question about its cartridges or caps has an
    /// answer. This has no clock: a host announces what it found when it has
    /// looked, and one that ends closes its connection.
    pub async fn wait_for_host(&self, master_idx: usize) -> Result<(), NotReady> {
        loop {
            {
                let masters = self.masters.read().await;
                let master = masters.get(master_idx).ok_or_else(|| NotReady::HostFailed {
                    host: format!("#{master_idx}"),
                    reason: format!("the switch has no master {master_idx}"),
                })?;
                let watch = master.watch();
                if let Some(reason) = &watch.trouble {
                    return Err(NotReady::HostFailed { host: master.id.clone(), reason: reason.clone() });
                }
                if watch.discovered {
                    return Ok(());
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
    /// and the question whether its host answers starts a cartridge) and a caller that
    /// wants to invoke `execute_cap` and have it route to the right master.
    ///
    /// The wait goes on only while some host is being asked whether it answers —
    /// a cartridge is being started for it. Once none is, the answer is
    /// known at once: the cap is served, or [`NotReady`] says why not — the
    /// cartridge that would provide it could not be started, its host failed,
    /// or nothing provides it. `timeout` bounds the wait on a start, and is at
    /// least [`IDENTITY_PROBE_TIMEOUT`] for the host's answer to come first.
    pub async fn wait_for_cap(
        &self,
        request: &crate::CapUrn,
        timeout: std::time::Duration,
    ) -> Result<usize, NotReady> {
        let started = std::time::Instant::now();
        loop {
            if let Some(idx) = self.find_master_for_cap(request, None).await {
                return Ok(idx);
            }
            let (asking, ready) = {
                let masters = self.masters.read().await;
                let asking = masters.iter().any(|master| master.watch().being_asked());
                (asking, self.ready_provider(&masters, request).await)
            };
            // A host that is ready and provides it is in the cap table in a
            // moment: it is rebuilt right after the host becomes ready.
            if !asking && !ready {
                return Err(self.why_no_provider(request).await);
            }
            if started.elapsed() >= timeout {
                return Err(NotReady::StillStarting { waited: timeout });
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    /// Whether a ready host attaches a cartridge that serves `request`, by what
    /// it announced.
    async fn ready_provider(&self, masters: &[MasterConnection], request: &crate::CapUrn) -> bool {
        for master in masters.iter().filter(|master| master.ready()) {
            for cartridge in attached(&master.installed_cartridges.read().await) {
                if crate::CapUrn::select_route(&cartridge.known_caps(), request, None).is_some() {
                    return true;
                }
            }
        }
        false
    }

    /// Why no ready host serves `request`, once none is being asked: a
    /// cartridge declaring a cap that serves it could not be started, or the
    /// host holding it failed; otherwise nothing provides it.
    async fn why_no_provider(&self, request: &crate::CapUrn) -> NotReady {
        let masters = self.masters.read().await;
        for master in masters.iter() {
            for cartridge in master.installed_cartridges.read().await.iter() {
                if crate::CapUrn::select_route(&cartridge.known_caps(), request, None).is_none() {
                    continue;
                }
                if let Some(error) = &cartridge.attachment_error {
                    return NotReady::CartridgeFailed {
                        cartridge: cartridge.id.clone(),
                        reason: error.message.clone(),
                    };
                }
                if !master.ready() {
                    return NotReady::HostFailed { host: master.id.clone(), reason: master.why_not_ready() };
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
    /// advertises it, which can be before the host has answered; until it has,
    /// a request addressed to the cartridge is refused as going to a host that
    /// is not ready. This waits for both, and only while a host attaching the
    /// cartridge is being asked: a cartridge its host refuses, a host that
    /// answers nothing, and a cartridge no host lists end the wait at once with
    /// what [`NotReady`] says.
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
                        let (ready, asking) = {
                            let watch = master.watch();
                            (watch.ready(), watch.being_asked())
                        };
                        if ready {
                            return Ok(idx);
                        }
                        if asking {
                            starting = true;
                        } else if failure.is_none() {
                            failure =
                                Some(NotReady::HostFailed { host: master.id.clone(), reason: master.why_not_ready() });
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

    /// Admit calls to the cartridges a host attaches by the pools it announces,
    /// and to no other of it. One it does not attach is never called, so it has
    /// nothing to admit.
    fn configure_master_admission(&self, master_idx: usize, pools: &[(CartridgeAddress, Vec<(String, usize)>)]) {
        let mut available = HashSet::with_capacity(pools.len());
        for (cartridge, capacities) in pools {
            let key = AdmissionKey { master_idx, cartridge: cartridge.clone() };
            available.insert(key.clone());
            self.admission.configure_pools(key, capacities);
        }
        self.admission.reconcile_master(master_idx, &available);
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
            if !masters[dest_idx].ready() {
                return Err(RelaySwitchError::Protocol(format!(
                    "the host of cartridge '{}' is not ready: {}",
                    cartridge_id,
                    masters[dest_idx].why_not_ready()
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

    /// Put a question to a host: call the identity capability of the cartridge
    /// it names, through the switch's own routing. The frames that answer come
    /// by the channel given back.
    async fn send_question(
        &self,
        question: &HostQuestion,
    ) -> Result<((MessageId, MessageId), mpsc::UnboundedReceiver<Frame>), String> {
        let xid = MessageId::Uint(self.xid_counter.fetch_add(1, Ordering::SeqCst) + 1);
        let rid = MessageId::new_uuid();
        let key = (xid.clone(), rid.clone());
        let (tx, rx) = mpsc::unbounded_channel::<Frame>();
        self.register_external(
            key.clone(),
            question.master_idx,
            question.cartridge.clone(),
            tx,
            Some(crate::standard::caps::CAP_IDENTITY.to_string()),
            None,
        )
        .await
        .map_err(|e| format!("could not be asked: {e}"))?;
        for mut frame in addressed_identity_probe_frames(&rid, &xid, &question.cartridge) {
            if let Err(e) = self.write_to_master_idx(question.master_idx, &mut frame).await {
                self.requests.write().await.terminate(&key, TerminalKind::Err);
                return Err(format!("could not be asked: {e}"));
            }
        }
        Ok((key, rx))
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

    /// The slot a host named `id` joins: the one it had, whose connection is gone,
    /// or none yet. An error when that slot is still attached.
    async fn slot_for(&self, id: &str) -> Result<Option<usize>, RelaySwitchError> {
        let masters = self.masters.read().await;
        let Some((idx, master)) = masters.iter().enumerate().find(|(_, master)| master.id == id) else {
            return Ok(None);
        };
        let attached = match master.reader_handle.lock().await.as_ref() {
            None => false,
            Some(handle) => !handle.is_finished(),
        };
        if attached {
            let state = if master.ready() { "ready" } else { "attached, not yet ready" };
            return Err(RelaySwitchError::Protocol(format!(
                "add_master: id '{}' is already attached to a {} slot at index {} — \
                 cardinality violation (each id may only be attached once at a time)",
                id, state, idx
            )));
        }
        Ok(Some(idx))
    }

    pub async fn add_master(
        &self,
        id: impl Into<String>,
        socket: UnixStream,
    ) -> Result<usize, RelaySwitchError> {
        let (from_host, to_host) = socket.into_split();
        self.join_host(id.into(), Box::new(from_host), Box::new(to_host)).await
    }

    /// [`add_master`](Self::add_master) by the two directions of the connection,
    /// whatever carries them.
    async fn join_host(&self, id: String, from_host: ToSwitch, to_host: FromSwitch) -> Result<usize, RelaySwitchError> {
        // One that is attached already is refused before anything is read of it.
        self.slot_for(&id).await?;

        let mut socket_reader = FrameReader::new(BufReader::new(from_host));
        let mut socket_writer = FrameWriter::new(BufWriter::new(to_host));

        // A host announces as its connection opens. One that says nothing is
        // waited for with nothing held up by it: not another host's join, nor a
        // change of the policy.
        let notify_frame = tokio::time::timeout(HOST_OPENING_LIMIT, socket_reader.read())
            .await
            .map_err(|_| {
                let waited = HOST_OPENING_LIMIT.as_secs();
                RelaySwitchError::Protocol(format!("new master '{id}': announced nothing within {waited} s"))
            })?
            .map_err(|e| RelaySwitchError::Cbor(format!("new master '{id}': {e}")))?
            .ok_or_else(|| RelaySwitchError::Protocol(format!("new master '{id}': closed before RelayNotify")))?;

        if notify_frame.frame_type != FrameType::RelayNotify {
            return Err(RelaySwitchError::Protocol(format!(
                "new master '{id}': expected RelayNotify, got {:?}",
                notify_frame.frame_type
            )));
        }

        // A frame that is no announcement, or lacks a limit, is no opening. An
        // announcement that cannot be read lets its host join all the same, not
        // ready and with why, as it stands when a later one cannot be.
        for lacking in [notify_frame.relay_notify_manifest().err(), notify_frame.relay_notify_limits().err()] {
            if let Some(lacking) = lacking {
                return Err(RelaySwitchError::Protocol(format!("new master '{id}': {lacking}")));
            }
        }
        let opening = Announcement::read(&notify_frame);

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
        // The opening has been read before it is taken, so no host that says
        // nothing holds it.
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
        //   flag: a slot whose host has not answered yet is not ready
        //   but attached, and reattaching over it would abort a live
        //   reader and strand the host on the other end. Surface it
        //   loudly so the wiring mistake is fixed instead of silently
        //   growing zombie slots. `slot_accepts_attach` answers the
        //   same question without consuming a socket.
        // - No existing slot with that id → append a fresh slot at
        //   `masters.len()`. The index is committed atomically at
        //   the bottom of the function once the I/O has succeeded.
        let existing_slot = self.slot_for(&id).await?;

        // Final slot index. For the append case this is the current
        // length under the add_master mutex (no concurrent appender
        // can intervene); for the reattach case it is the existing
        // slot index. The reader closure below captures this by
        // value so per-frame routing always carries the right index.
        let master_idx = match existing_slot {
            Some(idx) => idx,
            None => self.masters.read().await.len(),
        };

        // The current policy goes first, before anything asked or
        // routed. `set_policy` holds the add-master lock this call
        // holds, so a change cannot fall between this send and the slot
        // joining the list it broadcasts to.
        let policy = self.policy();
        socket_writer.write(&Frame::policy(&policy)).await.map_err(|e| {
            RelaySwitchError::Protocol(format!("new master {}: sending the policy failed: {}", master_idx, e))
        })?;

        // What the former connection of this slot left is ended before the new
        // one begins: its requests have nobody left to answer them.
        if let Some(slot_idx) = existing_slot {
            self.handle_master_death(slot_idx).await?;
        }

        // Spawn reader task, on this connection's own retirement mark: a
        // reattached slot starts a connection that is not retired.
        let connection = self.connections.fetch_add(1, Ordering::SeqCst) + 1;
        let retirement = MasterRetirement::default();
        let (opening_taken, opened) = tokio::sync::oneshot::channel();
        let reader_handle =
            spawn_master_reader(master_idx, connection, socket_reader, self.frame_tx.clone(), retirement.clone(), opened);
        let watch = HostWatch::opened(master_idx, connection);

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
                    seq_assigner: Mutex::new(SeqAssigner::new()),
                    manifest: RwLock::default(),
                    limits: RwLock::default(),
                    caps: RwLock::default(),
                    installed_cartridges: RwLock::default(),
                    host_protocol_stats: RwLock::default(),
                    watch: std::sync::Mutex::new(watch),
                    reader_handle: Mutex::new(Some(reader_handle)),
                    connected_at: std::sync::Mutex::new(Instant::now()),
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
                *slot.seq_assigner.lock().await = SeqAssigner::new();
                *slot.watch() = watch;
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

        // What it opened with is its first announcement, taken as every later
        // one is. Whether it answers is asked from here on, and joining does
        // not wait for it.
        if let Err(refused) = self.take_announcement(master_idx, opening).await {
            error!(master_idx, error = %refused, "[RelaySwitch] a host joined with an announcement that cannot be read");
        }
        let _ = opening_taken.send(());
        info!(master_idx, appending = existing_slot.is_none(), "[RelaySwitch] a host is connected");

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
            Inbound::Frame(master_idx, connection, arrived) => {
                let present = self.masters.read().await.get(master_idx).map(|master| master.watch().connection);
                if present != Some(connection) {
                    // Of a connection the slot has since replaced, whose end
                    // has been dealt with.
                    debug!(master_idx, connection, "[RelaySwitch] what came late of a former connection is dropped");
                    return Ok(None);
                }
                match arrived {
                    Ok(frame) => self.handle_master_frame(master_idx, frame).await,
                    Err(_) => {
                        self.handle_master_death(master_idx).await?;
                        Ok(None)
                    }
                }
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
                // The host announces what it holds, in place of what it
                // announced before.
                self.take_announcement(source_idx, Announcement::read(&frame)).await?;
                // Pass through to engine (for visibility)
                Ok(Some(frame))
            }

            _ => {
                // All other frames: pass through to engine
                Ok(Some(frame))
            }
        }
    }

    /// Take what a host announced, whole, in place of what it announced before,
    /// and ask it whether it answers when the model says to. An announcement
    /// that cannot be read changes nothing of what is known to be installed,
    /// and nothing goes to the host until it makes one that can; the error
    /// says what was wrong with it.
    async fn take_announcement(
        &self,
        master_idx: usize,
        announcement: Result<Announcement, RelaySwitchError>,
    ) -> Result<(), RelaySwitchError> {
        let refused = {
            let masters = self.masters.read().await;
            let Some(master) = masters.get(master_idx) else {
                return Ok(());
            };
            match announcement {
                Ok(Announcement { manifest, payload, limits, pools }) => {
                    self.configure_master_admission(master_idx, &pools);
                    *master.caps.write().await = cap_urns_of(&payload.installed_cartridges);
                    *master.manifest.write().await = manifest;
                    *master.limits.write().await = limits;
                    *master.host_protocol_stats.write().await = payload.host_protocol_stats;
                    *master.installed_cartridges.write().await = payload.installed_cartridges;
                    let question = master
                        .watch()
                        .announced(payload.discovered, pools.into_iter().map(|(cartridge, _)| cartridge).collect());
                    self.put_question(question);
                    None
                }
                Err(malformed) => {
                    let refused = notify_refused(&format!("master '{}'", master.id), malformed);
                    master.watch().malformed(refused.to_string());
                    error!(target: "relay_switch", master_idx, "{refused}");
                    Some(refused)
                }
            }
        };
        self.rebuild_derived().await;
        refused.map_or(Ok(()), Err)
    }

    /// Handle master death: ERR all pending requests, and rebuild the tables.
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

        // Its connection is ended here, once: what it served is gone from the
        // tables, whether or not the host was ready.
        let (was_connected, cap_count, connected_seconds, retired) = {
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
            let was_connected = {
                let mut watch = master.watch();
                let was_connected = watch.connected;
                if was_connected {
                    watch.ended(reason_owned.clone());
                }
                was_connected
            };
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
            (was_connected, cap_count, connected_seconds, retired)
        };

        // The slot is DETACHED from here on, whatever the health flag
        // said: the connection is declared dead, so its reader is
        // retired (it has usually exited already — EOF is what brought
        // us here — but a death declared from a probe failure or a
        // write error finds it alive) and the slot becomes reattachable
        // to `add_master` / `slot_accepts_attach`, which decide by the
        // reader's liveness. This runs BEFORE the already-handled
        // short-circuit below, so that the slot is detached however its
        // end was first seen.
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

        if !was_connected {
            return Ok(()); // Already handled
        }

        self.admission.disable_master(master_idx);

        if retired {
            debug!(
                master_idx = master_idx,
                cap_count = cap_count,
                connected_seconds = connected_seconds,
                "[RelaySwitch] Master retired by its owner - cleaning up"
            );
        } else {
            error!(
                master_idx = master_idx,
                cap_count = cap_count,
                connected_seconds = connected_seconds,
                reason = %reason_owned,
                "[RelaySwitch] Master died - cleaning up"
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
                    let is_connected = self.masters.read().await[src_master_idx].watch().connected;
                    if is_connected {
                        let _ = self
                            .write_to_master_idx_raw(src_master_idx, &mut err_frame)
                            .await;
                    }
                }
            }
        }

        // Rebuild tables
        self.rebuild_derived().await;

        // Log remaining healthy masters
        let (healthy_count, total_count) = {
            let masters = self.masters.read().await;
            let healthy = masters
                .iter()
                .filter(|master| master.ready())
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

    /// Build anew what follows from the hosts: where calls go, the capabilities
    /// and the inventory, and the limits.
    async fn rebuild_derived(&self) {
        let _one_at_a_time = self.deriving.lock().await;
        self.rebuild_cap_table().await;
        self.rebuild_capabilities().await;
        self.rebuild_limits().await;
    }

    /// Rebuild cap_table: one entry per cap of every cartridge calls go to
    /// (`hostRoutes`: what the last announcement of a ready host attaches), in the order the
    /// masters and their cartridges were attached. Each cap is the one its
    /// cartridge's definition holds, parsed when the master's RelayNotify was
    /// read: a RelayNotify naming a cap that is no cap URN is refused whole
    /// (`parse_relay_notify_payload`), so none reaches the table.
    async fn rebuild_cap_table(&self) {
        let mut new_cap_table = Vec::new();
        let masters = self.masters.read().await;
        for (idx, master) in masters.iter().enumerate() {
            let routes = master.watch().routes();
            if routes.is_empty() {
                continue;
            }
            let cartridges = master.installed_cartridges.read().await;
            for cartridge in attached(&cartridges) {
                if !routes.contains(&CartridgeAddress::of(cartridge).to_string()) {
                    continue;
                }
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
        let mut all_caps: Vec<String> = Vec::new();
        let mut inventory = Inventory::default();
        for master in self.masters.read().await.iter() {
            let cartridges = master.installed_cartridges.read().await.clone();
            let caps = master.caps.read().await;
            let watch = master.watch();
            if watch.ready() {
                all_caps.extend(caps.iter().cloned());
            }
            inventory.hosts.push(HostInventory {
                id: master.id.clone(),
                discovered: watch.connected && watch.discovered,
                ready: watch.ready(),
                waiting_reason: watch.why_not_ready(),
                cartridges,
            });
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
        // Log only if changed
        if changed {
            info!(
                total_caps = all_caps.len(),
                previous_caps = old_caps.len(),
                "[RelaySwitch] Capabilities changed"
            );

            self.live_cap_fab.request("capabilities_changed");
        }

        // The inventory is what is physically installed and known to any
        // master, whether or not its host is ready: a host that is asked
        // again, or is away for a moment, does not make its cartridges
        // disappear. It is published only when it changed, and after the
        // graph's rebuild was asked for, so that who waits for the graph on
        // hearing of it waits for this change.
        self.inventory_tx.send_if_modified(|published| {
            let differs = *published != inventory;
            if differs {
                *published = inventory;
            }
            differs
        });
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

    /// Rebuild negotiated limits: the minimum across the hosts that are connected.
    /// One that is not ready may still serve calls.
    async fn rebuild_limits(&self) {
        let mut min_max_frame = usize::MAX;
        let mut min_max_chunk = usize::MAX;
        let mut min_initial_credit = u64::MAX;

        let masters = self.masters.read().await;
        for master in masters.iter() {
            if master.watch().connected {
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

#[cfg(test)]
impl RelaySwitch {
    /// A switch the hosts of `sockets` have joined, once each has answered or
    /// turned out not to: what a test begins with that is about something else.
    /// Nothing reads the masters after it but the test.
    pub(crate) async fn joined_for_test(
        sockets: Vec<(String, UnixStream)>,
        fabric_registry: Arc<FabricRegistry>,
        policy: crate::bifaci::policy::HostPolicy,
    ) -> Result<Arc<Self>, RelaySwitchError> {
        let switch = Self::joined_unheard_for_test(sockets, fabric_registry, policy).await?;
        switch.hear_hosts_for_test().await;
        Ok(switch)
    }

    /// A switch the hosts of `sockets` have joined and that asks them whether
    /// they answer, with no answer waited for: what a test begins with whose
    /// host is slow to answer, or never does.
    async fn joined_unheard_for_test(
        sockets: Vec<(String, UnixStream)>,
        fabric_registry: Arc<FabricRegistry>,
        policy: crate::bifaci::policy::HostPolicy,
    ) -> Result<Arc<Self>, RelaySwitchError> {
        let switch = Arc::new(Self::new(sockets, fabric_registry, policy).await?);
        switch.spawn_host_question_driver().expect("the driver has not been started");
        Ok(switch)
    }

    /// Whether no host is being asked, and what follows from that is published:
    /// the tables are rebuilt right after a host is heard, and the inventory
    /// last.
    async fn heard_for_test(&self) -> bool {
        let masters = self.masters.read().await;
        let inventory = self.inventory_tx.borrow();
        masters.iter().zip(&inventory.hosts).all(|(master, published)| {
            let watch = master.watch();
            !watch.being_asked() && watch.ready() == published.ready && watch.why_not_ready() == published.waiting_reason
        })
    }

    /// Read the masters until no host is being asked whether it answers.
    pub(crate) async fn hear_hosts_for_test(&self) {
        let give_up = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while !self.heard_for_test().await {
            assert!(tokio::time::Instant::now() < give_up, "a host was neither heard nor given up on");
            let _ = self.read_from_masters_timeout(std::time::Duration::from_millis(5)).await;
        }
    }
}

impl Drop for RelaySwitch {
    fn drop(&mut self) {
        // Signal both background tasks (the frame pump and the
        // questions to the hosts) to exit on their next iteration. The tasks hold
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
            let switch = RelaySwitch::joined_for_test(wrap_with_test_ids(vec![]), registry, test_policy())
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
                let switch = RelaySwitch::joined_for_test(wrap_with_test_ids(vec![]), registry, test_policy())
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
        let switch = RelaySwitch::joined_for_test(wrap_with_test_ids(vec![]), registry.clone(), test_policy())
                .await
                .expect("empty relay switch must construct");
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

        let switch = RelaySwitch::joined_for_test(wrap_with_test_ids(vec![]), registry.clone(), test_policy())
                .await
                .expect("empty relay switch must construct");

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
        slave_notify_as(socket, caps_json, limits, "test-cartridge", &unique_test_sha256()).await
    }

    /// [`slave_notify_with_identity`], of a cartridge whose identity the test
    /// gives: a host that announces it again announces the same one.
    async fn slave_notify_as(
        socket: UnixStream,
        caps_json: &serde_json::Value,
        limits: &Limits,
        id: &str,
        sha256: &str,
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
            "discovered": true, "installed_cartridges": [
                {
                    "registry_url": null,
                    "channel": "release",
                    "id": id,
                    "version": "0.0.0",
                    "sha256": sha256,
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

        // Echo response: STREAM_START → CHUNK → STREAM_END → END, on the route
        // the question came by.
        let stream_id = "identity-echo".to_string();
        let checksum = Frame::compute_checksum(&payload);
        for mut frame in [
            Frame::stream_start(req.id.clone(), stream_id.clone(), "media:".to_string(), None),
            Frame::chunk(req.id.clone(), stream_id.clone(), 0, payload, 0, checksum),
            Frame::stream_end(req.id.clone(), stream_id, 1),
            Frame::end(req.id, None),
        ] {
            frame.routing_id = req.routing_id.clone();
            writer.write(&frame).await.unwrap();
        }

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
    // "Expected bytes chunk": to the switch it is no answer, and the host is not
    // ready.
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
                    "discovered": true, "installed_cartridges": [{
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
            let joined = RelaySwitch::joined_for_test(wrap_with_test_ids(vec![engine_sock]), test_fabric_registry(), test_policy()).await;
            let switch = joined.expect("the host joins, whatever its cartridge echoes");
            match (passes, switch.get_master_health().await.remove(0).last_error) {
                (true, None) => {}
                (false, Some(why)) => assert!(why.contains("Expected bytes chunk"), "{why}"),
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
        let switch = RelaySwitch::joined_for_test(wrap_with_test_ids(vec![engine_sock]), test_fabric_registry(), test_policy())
                .await
                .unwrap();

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
            let (mut reader, mut writer) = slave_notify_as(
                slave_sock0,
                &serde_json::json!(["cap:effect=none", SERVED]),
                &Limits::default(),
                "server-cartridge",
                &"0".repeat(64),
            )
            .await;
            let capacity_one = serde_json::json!({
                "discovered": true, "installed_cartridges": [{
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

        let switch = RelaySwitch::joined_for_test(
                wrap_with_test_ids(vec![engine_sock0, engine_sock1]),
                test_fabric_registry(),
                test_policy(),
            )
            .await
            .unwrap();
        // Consume the capacity update before the engine calls.
        while switch.admission_capacity_for_cap(SERVED).await.unwrap() != 1 {
            let _ = switch.read_from_masters_timeout(std::time::Duration::from_millis(5)).await;
        }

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
        let (heard, was_heard) = tokio::sync::oneshot::channel::<()>();
        let master = tokio::spawn({
            let roster = serde_json::json!({
                "discovered": true, "installed_cartridges": [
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
                was_heard.await.unwrap();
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

        let switch = RelaySwitch::joined_for_test(wrap_with_test_ids(vec![engine_sock]), test_fabric_registry(), test_policy())
                .await
                .unwrap();
        // The host has answered, so its next roster, of two other cartridges, asks it
        // nothing: what reaches it from here on is the engine's calls.
        heard.send(()).unwrap();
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

    // TEST25120: a host is asked through the cartridges it attaches, in the order
    // it announces them, past those it refuses; an answer that is none has the
    // next asked, and the first answer makes the host ready with all it attaches.
    #[tokio::test]
    async fn test25120_a_host_is_asked_through_its_attached_cartridges_in_turn() {
        let twin = json_refused("twin", "duplicate");
        let mut host = PlayedHost::joined(&[&twin, "first", "second", "third"], |id| match id {
            "first" => Plays::Error("PROTOCOL_VIOLATION"),
            _ => Plays::Echo,
        })
        .await;
        host.switch.hear_hosts_for_test().await;
        assert_eq!(host.asked(), ["first", "second"]);
        for id in ["first", "second", "third"] {
            assert!(serves(&host.switch, id).await, "{id}");
        }
        assert!(!serves(&host.switch, "twin").await);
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
            let (mut reader, mut writer) = slave_notify_as(
                slave_sock,
                &serde_json::json!(["cap:effect=none"]),
                &Limits::default(),
                "test-cartridge",
                &"7".repeat(64),
            )
            .await;

            let capacity_update = serde_json::json!({
                "discovered": true, "installed_cartridges": [{
                    "registry_url": null,
                    "channel": "release",
                    "id": "test-cartridge",
                    "version": "0.0.0",
                    "sha256": "7".repeat(64),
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

        let switch = RelaySwitch::joined_for_test(
                wrap_with_test_ids(vec![engine_sock]),
                test_fabric_registry(),
                test_policy(),
            )
            .await
            .unwrap();
        // Consume the capacity update before starting the two invocations.
        while switch.admission_capacity_for_cap("cap:effect=none").await.unwrap() != 1 {
            let _ = switch.read_from_masters_timeout(std::time::Duration::from_millis(5)).await;
        }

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
            "discovered": true, "installed_cartridges": [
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

        // 1. A host that has not looked yet at what is installed.
        let empty = serde_json::json!({ "discovered": false, "installed_cartridges": [] });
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
            let (mut reader, _writer) = slave_notify_with_identity(
                slave_sock1,
                &serde_json::json!(["cap:effect=none"]),
                &Limits::default(),
            )
            .await;
            hold_until_hangup(&mut reader).await;
        });

        // Spawn slave 2 (identity + double cap)
        tokio::spawn(async move {
            let (mut reader, _writer) = slave_notify_with_identity(
                slave_sock2,
                &serde_json::json!([
                    "cap:effect=none",
                    "cap:in=\"media:void\";double;out=\"media:void\""
                ]),
                &Limits::default(),
            )
            .await;
            hold_until_hangup(&mut reader).await;
        });

        // Constructor reads RelayNotify + verifies identity for both masters
        let switch = RelaySwitch::joined_for_test(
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

        let switch = RelaySwitch::joined_for_test(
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

        let switch = RelaySwitch::joined_for_test(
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
            let (mut reader, _writer) = slave_notify_with_identity(
                slave_sock,
                &serde_json::json!(["cap:effect=none"]),
                &Limits::default(),
            )
            .await;
            hold_until_hangup(&mut reader).await;
        });

        let switch = RelaySwitch::joined_for_test(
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

        let switch = RelaySwitch::joined_for_test(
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

        let switch = RelaySwitch::joined_for_test(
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
        let switch = RelaySwitch::joined_for_test(wrap_with_test_ids(vec![]), test_fabric_registry(), test_policy())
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
            let (mut reader, _writer) = slave_notify_with_identity(
                slave_sock1,
                &serde_json::json!([
                    "cap:effect=none",
                    "cap:in=\"media:void\";double;out=\"media:void\""
                ]),
                &Limits::default(),
            )
            .await;
            hold_until_hangup(&mut reader).await;
        });

        tokio::spawn(async move {
            let (mut reader, _writer) = slave_notify_with_identity(
                slave_sock2,
                &serde_json::json!([
                    "cap:effect=none",
                    "cap:in=\"media:void\";triple;out=\"media:void\""
                ]),
                &Limits::default(),
            )
            .await;
            hold_until_hangup(&mut reader).await;
        });

        let switch = RelaySwitch::joined_for_test(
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
            let (mut reader, _writer) = slave_notify_with_identity(
                slave_sock1,
                &serde_json::json!(["cap:effect=none"]),
                &Limits {
                    max_frame: 1_000_000,
                    max_chunk: 100_000,
                    ..Limits::default()
                },
            )
            .await;
            hold_until_hangup(&mut reader).await;
        });

        tokio::spawn(async move {
            let (mut reader, _writer) = slave_notify_with_identity(
                slave_sock2,
                &serde_json::json!(["cap:effect=none"]),
                &Limits {
                    max_frame: 2_000_000,
                    max_chunk: 50_000,
                    ..Limits::default()
                },
            )
            .await;
            hold_until_hangup(&mut reader).await;
        });

        let switch = RelaySwitch::joined_for_test(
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

        let switch = RelaySwitch::joined_for_test(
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
            let (mut reader, _writer) = slave_notify_with_identity(
                slave_sock0,
                &serde_json::json!(["cap:effect=none", generic_cap]),
                &Limits::default(),
            )
            .await;
            hold_until_hangup(&mut reader).await;
        });

        // Master 1: specific thumbnail handler (like pdfcartridge)
        let specific_cap =
            "cap:in=\"media:document;ext=pdf\";generate-thumbnail;out=\"media:ext=png;image;thumbnail\"";
        tokio::spawn(async move {
            let (mut reader, _writer) = slave_notify_with_identity(
                slave_sock1,
                &serde_json::json!(["cap:effect=none", specific_cap]),
                &Limits::default(),
            )
            .await;
            hold_until_hangup(&mut reader).await;
        });

        let switch = RelaySwitch::joined_for_test(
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
            let (mut reader, _writer) = slave_notify_with_identity(
                slave_sock,
                &serde_json::json!(["cap:effect=none", registered]),
                &Limits::default(),
            )
            .await;
            hold_until_hangup(&mut reader).await;
        });

        let switch = RelaySwitch::joined_for_test(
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
            let (mut reader, _writer) = slave_notify_with_identity(
                slave_sock,
                &serde_json::json!(["cap:effect=none", generic_cap]),
                &Limits::default(),
            )
            .await;
            hold_until_hangup(&mut reader).await;
        });

        let switch = RelaySwitch::joined_for_test(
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
                let (mut reader, _writer) = slave_notify_with_identity(slave, &serde_json::json!([CAP_IDENTITY, SHARED]), &Limits::default())
                    .await;
                hold_until_hangup(&mut reader).await;
            });
        }
        let switch = RelaySwitch::joined_for_test(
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
        assert!(!masters[0].ready(), "its host is not ready");
        assert!(
            masters[0].why_not_ready().contains("'not-a-cap'"),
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
            let (mut reader, _writer) = slave_notify_with_identity(
                slave_sock,
                &serde_json::json!([
                    "cap:effect=none",
                    "cap:in=\"media:void\";test;out=\"media:void\""
                ]),
                &Limits::default(),
            )
            .await;
            hold_until_hangup(&mut reader).await;
        });

        let switch = RelaySwitch::joined_for_test(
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
        let switch = RelaySwitch::joined_for_test(wrap_with_test_ids(vec![engine_sock]), test_fabric_registry(), test_policy())
            .await
            .unwrap();
        assert_eq!(switch.policy(), test_policy());

        switch.set_policy(test_policy()).await.unwrap();
        switch.set_policy(HostPolicy::new(NetworkPolicy::Offline)).await.unwrap();
        let next = tokio::time::timeout(std::time::Duration::from_secs(5), seen.recv()).await.unwrap().unwrap();
        assert_eq!(next.host_policy(), Some(Ok(HostPolicy::new(NetworkPolicy::Offline))), "the unchanged policy sent nothing");
        assert_eq!(switch.policy(), HostPolicy::new(NetworkPolicy::Offline));
    }

    // TEST488: a host whose only cartridge answers the switch's question with an
    // error that is no refusal of it has not answered: it is not ready and says
    // why, nothing is routed to it, and the cartridge stays as its host gave it,
    // since whether it may be used is the host's to say.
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
                "discovered": true, "installed_cartridges": [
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
            let mut err = Frame::err(
                req.id,
                crate::EngineCode::ProtocolViolation.as_str(),
                crate::AttributionClass::Internal,
                "identity verification broken",
                None,
            );
            err.routing_id = req.routing_id;
            writer.write(&err).await.unwrap();
            // The switch is still sending the rest of the request (stream,
            // chunk, end) when the ERR goes out.
            hold_until_hangup(&mut reader).await;
        });

        let switch = RelaySwitch::joined_for_test(
            wrap_with_test_ids(vec![engine_sock]),
            test_fabric_registry(),
            test_policy(),
        )
        .await
        .expect("the host joins, and is not ready");
        assert_eq!(switch.healthy_master_count().await, 0);
        let why = switch.get_master_health().await.remove(0).last_error.expect("it says why");
        assert!(why.contains("'broken-cartridge' answered wrongly: [PROTOCOL_VIOLATION] identity verification broken"), "{why}");
        assert!(failure_of(&switch, "broken-cartridge").await.is_none(), "the switch writes nothing down about a cartridge");
        assert_eq!(switch.find_master_for_cap(&test_cap("cap:effect=none"), None).await, None);
    }

    // TEST0131: a host that joined with nothing attached, and then attaches a
    // cartridge, is asked through it before anything is routed to it. When what
    // comes back is no answer, the host is not ready and says why, and the
    // cartridge's caps are routed nowhere.
    #[tokio::test]
    async fn test0131_runtime_identity_probe_required_on_empty_to_nonempty_transition() {
        let (engine_sock, slave_sock) = UnixStream::pair().unwrap();

        tokio::spawn(async move {
            let (read_half, write_half) = slave_sock.into_split();
            let mut reader = FrameReader::new(BufReader::new(read_half));
            let mut writer = FrameWriter::new(BufWriter::new(write_half));

            // Initial RelayNotify — empty installed_cartridges so
            // there is nobody to ask.
            let initial = serde_json::json!({ "discovered": true, "installed_cartridges": [] });
            writer
                .write(&Frame::relay_notify(
                    &serde_json::to_vec(&initial).unwrap(),
                    &Limits::default(),
                ))
                .await
                .unwrap();
            expect_policy(&mut reader).await;

            // Send a runtime RelayNotify update with a real cartridge
            // declaring CAP_IDENTITY plus another cap. The host is
            // asked through it.
            let updated = serde_json::json!({
                "discovered": true, "installed_cartridges": [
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
            // handler is broken. The switch must
            // see the ERR and take it as no answer of the host.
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

        let switch = RelaySwitch::joined_for_test(
                wrap_with_test_ids(vec![engine_sock]),
                test_fabric_registry(),
                test_policy(),
            )
            .await
            .expect("RelaySwitch construction must succeed for empty-cap initial notify");
        switch.start_background_pump();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        let why = loop {
            let health = switch.get_master_health().await.remove(0);
            if let Some(why) = health.last_error {
                assert!(!health.healthy);
                break why;
            }
            assert!(std::time::Instant::now() < deadline, "the host was never asked through its new cartridge");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        };
        assert!(why.contains("[BROKEN] test cartridge"), "it says why: {why}");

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
        serde_json::json!({ "discovered": true, "installed_cartridges": rows })
    }

    fn own_cap(id: &str) -> String {
        format!("cap:in=\"media:void\";test-{id};out=\"media:void\"")
    }

    /// Whether the switch reaches the cartridge `id`, by its own cap.
    async fn serves(switch: &RelaySwitch, id: &str) -> bool {
        switch.find_master_for_cap(&test_cap(&own_cap(id)), None).await.is_some()
    }

    async fn failure_of(switch: &RelaySwitch, id: &str) -> Option<CartridgeAttachmentError> {
        let rows = switch.masters.read().await[0].installed_cartridges.read().await.clone();
        rows.into_iter().find(|row| row.id == id).expect("the host lists it").attachment_error
    }

    /// What a played host does with the question put to one of its cartridges.
    #[derive(Clone, Copy)]
    enum Plays {
        Echo,
        EchoAfter(std::time::Duration),
        Error(&'static str),
        Silence,
    }

    /// A host a test plays: it announces what it is told to, and answers each
    /// question as the test says of the cartridge asked. It talks to the switch
    /// through memory and no socket: a paused clock runs on to the next timer
    /// whenever every task waits, and would do so while a socket carries a frame.
    struct PlayedHost {
        switch: Arc<RelaySwitch>,
        say: mpsc::UnboundedSender<serde_json::Value>,
        asked: mpsc::UnboundedReceiver<String>,
    }

    impl PlayedHost {
        /// Join a switch of its own, its background tasks running, and announce
        /// `held`: the ids of attached cartridges, or whole records as JSON.
        async fn joined(held: &[&str], plays: impl Fn(&str) -> Plays + Send + 'static) -> Self {
            let switch = Arc::new(RelaySwitch::new(vec![], test_fabric_registry(), test_policy()).await.unwrap());
            switch.start_background_pump();
            let (say, asked) = Self::connect(&switch, held, plays).await;
            Self { switch, say, asked }
        }

        async fn connect(
            switch: &Arc<RelaySwitch>,
            held: &[&str],
            plays: impl Fn(&str) -> Plays + Send + 'static,
        ) -> (mpsc::UnboundedSender<serde_json::Value>, mpsc::UnboundedReceiver<String>) {
            // A pipe for each direction: dropping the end written to ends the other.
            let (write, from_host) = tokio::io::duplex(64 * 1024);
            let (to_host, read) = tokio::io::duplex(64 * 1024);
            let (say, mut said) = mpsc::unbounded_channel::<serde_json::Value>();
            let (asked_tx, asked) = mpsc::unbounded_channel();
            say.send(announcement_of(held)).unwrap();
            let (out, mut going) = mpsc::unbounded_channel::<Frame>();
            tokio::spawn(async move {
                let mut writer = FrameWriter::new(BufWriter::new(write));
                loop {
                    let frame = tokio::select! {
                        said = said.recv() => match said {
                            Some(said) => Frame::relay_notify(&serde_json::to_vec(&said).unwrap(), &Limits::default()),
                            None => return, // the test hangs up
                        },
                        Some(frame) = going.recv() => frame,
                    };
                    if writer.write(&frame).await.is_err() {
                        return;
                    }
                }
            });
            tokio::spawn(async move {
                let mut reader = FrameReader::new(BufReader::new(read));
                // Several may be asked at once, each call's frames between another's.
                let mut calls: HashMap<MessageId, (Frame, Vec<u8>)> = HashMap::new();
                while let Ok(Some(frame)) = reader.read().await {
                    match frame.frame_type {
                        FrameType::Req => {
                            calls.insert(frame.id.clone(), (frame, Vec::new()));
                        }
                        FrameType::Chunk => {
                            let (_, value) = calls.get_mut(&frame.id).expect("a call has begun before its body");
                            value.extend(frame.payload.unwrap_or_default());
                        }
                        FrameType::End => {
                            let (call, echoed) = calls.remove(&frame.id).expect("a call ends after it began");
                            let named = &call.meta.as_ref().expect("a call is addressed")[TARGET_CARTRIDGE_META];
                            let id = CartridgeAddress::from_meta(named).unwrap().id;
                            let plays = plays(&id);
                            let _ = asked_tx.send(id);
                            let out = out.clone();
                            tokio::spawn(async move {
                                let echo = || {
                                    let checksum = Frame::compute_checksum(&echoed);
                                    vec![
                                        Frame::stream_start(call.id.clone(), "echo".to_string(), "media:".to_string(), Some(false)),
                                        Frame::chunk(call.id.clone(), "echo".to_string(), 0, echoed.clone(), 0, checksum),
                                        Frame::stream_end(call.id.clone(), "echo".to_string(), 1),
                                        Frame::end(call.id.clone(), None),
                                    ]
                                };
                                let frames = match plays {
                                    Plays::Echo => echo(),
                                    Plays::EchoAfter(time) => {
                                        tokio::time::sleep(time).await;
                                        echo()
                                    }
                                    Plays::Error(code) => {
                                        vec![Frame::err(call.id.clone(), code, crate::AttributionClass::Environment, "played", None)]
                                    }
                                    Plays::Silence => vec![],
                                };
                                let mut seq = SeqAssigner::new();
                                for mut frame in frames {
                                    frame.routing_id = call.routing_id.clone();
                                    seq.assign(&mut frame);
                                    let _ = out.send(frame);
                                }
                            });
                        }
                        _ => {}
                    }
                }
            });
            switch.join_host("host".to_string(), Box::new(from_host), Box::new(to_host)).await.expect("the host joins");
            (say, asked)
        }

        /// Announce `held` in place of what was announced before.
        fn announce(&self, held: &[&str]) {
            self.say.send(announcement_of(held)).expect("the host is connected");
        }

        /// The ids asked since this was last called, in order.
        fn asked(&mut self) -> Vec<String> {
            std::iter::from_fn(|| self.asked.try_recv().ok()).collect()
        }

        /// Wait, in the test's own time, until the host is ready or is not.
        async fn until_ready(&self, ready: bool, within: std::time::Duration) -> bool {
            tokio::time::timeout(within, async {
                while (self.switch.healthy_master_count().await == 1) != ready {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
            })
            .await
            .is_ok()
        }
    }

    /// The record of a cartridge its host refuses, as JSON.
    fn json_refused(id: &str, kind: &str) -> String {
        let mut record = notify_payload_of(&[id])["installed_cartridges"][0].take();
        let record = record.as_object_mut().unwrap();
        record.remove("cap_groups");
        record.insert("declared_caps".to_string(), serde_json::json!([CAP_IDENTITY, own_cap(id)]));
        record.insert(
            "attachment_error".to_string(),
            serde_json::json!({ "kind": kind, "message": format!("{id} is {kind}"), "detected_at_unix_seconds": 7 }),
        );
        serde_json::to_string(record).unwrap()
    }

    /// An announcement of `held`: ids of attached cartridges, each with one hash
    /// of its own, or whole records as JSON.
    fn announcement_of(held: &[&str]) -> serde_json::Value {
        let rows: Vec<serde_json::Value> = held
            .iter()
            .map(|one| match one.starts_with('{') {
                true => serde_json::from_str(one).unwrap(),
                false => {
                    let mut row = notify_payload_of(&[one])["installed_cartridges"][0].take();
                    row["sha256"] = serde_json::json!(format!("{:0>64}", hex::of(one)));
                    row
                }
            })
            .collect();
        serde_json::json!({ "discovered": true, "installed_cartridges": rows })
    }

    /// Text as hexadecimal digits.
    mod hex {
        pub fn of(text: &str) -> String {
            text.bytes().map(|byte| format!("{byte:02x}")).collect()
        }
    }

    const MINUTES: std::time::Duration = std::time::Duration::from_secs(600);

    // TEST25061: a host whose first cartridge is refused serves the others: the
    // question put through it ends with the host taking it from what it
    // attaches, and the next is asked. The refused one's record stands as the
    // host gave it.
    #[tokio::test(start_paused = true)]
    async fn test25061_a_refused_first_cartridge_keeps_the_others_of_its_host_from_nothing() {
        let mut host = PlayedHost::joined(&["one", "two", "three"], |id| match id {
            "one" => Plays::Silence,
            _ => Plays::Echo,
        })
        .await;
        host.announce(&[&json_refused("one", "handshake_failed"), "two", "three"]);
        assert!(host.until_ready(true, std::time::Duration::from_secs(5)).await, "nobody waited for the one refused");
        assert_eq!(host.asked(), ["one", "two"]);
        assert!(serves(&host.switch, "two").await && serves(&host.switch, "three").await);
        assert!(!serves(&host.switch, "one").await);
        let stands = failure_of(&host.switch, "one").await.expect("its host refuses it");
        assert_eq!(stands.kind, CartridgeAttachmentErrorKind::HandshakeFailed);
        assert_eq!((stands.message.as_str(), stands.detected_at_unix_seconds), ("one is handshake_failed", 7));
        match host.switch.wait_for_cap(&test_cap(&own_cap("one")), MINUTES).await {
            Err(NotReady::CartridgeFailed { cartridge, reason }) => {
                assert_eq!((cartridge.as_str(), reason.as_str()), ("one", "one is handshake_failed"));
            }
            other => panic!("a wait for its cap says what its host said of it, not {other:?}"),
        }
    }

    // TEST25062: a cartridge that could not be started when its host was asked
    // through it is called again as soon as its host attaches it again: the
    // switch keeps nothing of it, and does not ask a host it has heard.
    #[tokio::test(start_paused = true)]
    async fn test25062_a_cartridge_attached_again_is_routed_at_once() {
        let mut host = PlayedHost::joined(&["one"], |_| Plays::Error("CARTRIDGE_UNAVAILABLE")).await;
        assert!(host.until_ready(true, std::time::Duration::from_secs(5)).await, "the host has answered");
        host.announce(&[&json_refused("one", "handshake_failed")]);
        while failure_of(&host.switch, "one").await.is_none() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(!serves(&host.switch, "one").await);
        host.announce(&["one"]);
        while failure_of(&host.switch, "one").await.is_some() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(host.switch.wait_for_cap(&test_cap(&own_cap("one")), MINUTES).await, Ok(0), "the host's last word stands");
        assert_eq!(host.asked(), ["one"]);
    }

    // TEST25152: a host whose announcement cannot be read, its first or a later
    // one, is not ready and says why, and nothing is routed to it, until it makes
    // one that can: then it is asked when it has not been heard, and not when it
    // has.
    #[tokio::test(start_paused = true)]
    async fn test25152_a_malformed_announcement_holds_until_a_well_formed_one() {
        const MALFORMED: &str = r#"{"id":"one"}"#;
        let soon = std::time::Duration::from_secs(5);
        let mut host = PlayedHost::joined(&[MALFORMED], |_| Plays::Echo).await;
        let why = host.switch.get_master_health().await.remove(0).last_error.expect("it says why");
        assert!(why.contains("invalid RelayNotify payload"), "{why}");
        host.announce(&["one"]);
        assert!(host.until_ready(true, soon).await);
        assert!(serves(&host.switch, "one").await);
        host.announce(&[MALFORMED]);
        assert!(host.until_ready(false, soon).await);
        assert!(!serves(&host.switch, "one").await);
        assert_eq!(host.switch.installed_cartridges().await.len(), 1, "what was known to be installed stays known");
        host.announce(&["one"]);
        assert!(host.until_ready(true, soon).await);
        assert_eq!(host.asked(), ["one"]);
    }

    // TEST7424: a first cartridge that hangs holds nothing up past 10 s: the
    // next is asked as well, and the host is ready with its answer.
    #[tokio::test(start_paused = true)]
    async fn test7424_a_silent_first_cartridge_holds_nothing_up_past_ten_seconds() {
        let began = tokio::time::Instant::now();
        let mut host = PlayedHost::joined(&["hangs", "runs"], |id| match id {
            "hangs" => Plays::Silence,
            _ => Plays::Echo,
        })
        .await;
        assert!(host.until_ready(true, MINUTES).await);
        let took = began.elapsed();
        assert!((10..12).contains(&took.as_secs()), "ready after {took:?}");
        assert_eq!(host.asked(), ["hangs", "runs"]);
        assert!(serves(&host.switch, "hangs").await, "what its host attaches is called, whatever the switch heard of it");
    }

    // TEST25151: an echo that comes long after the next ones were asked still
    // counts: the question stays open for as long as a host gives a start.
    #[tokio::test(start_paused = true)]
    async fn test25151_a_late_echo_counts() {
        let began = tokio::time::Instant::now();
        let host = PlayedHost::joined(&["slow", "hangs"], |id| match id {
            "slow" => Plays::EchoAfter(std::time::Duration::from_secs(45)),
            _ => Plays::Silence,
        })
        .await;
        assert!(host.until_ready(true, MINUTES).await);
        assert_eq!(began.elapsed().as_secs(), 45);
    }

    // TEST25150: when every cartridge was asked and none answered, the host is not
    // ready and says so of each; and it is asked again, all from the first.
    #[tokio::test(start_paused = true)]
    async fn test25150_a_second_round_follows_a_silent_first() {
        let tries = Arc::new(AtomicU64::new(0));
        let counted = Arc::clone(&tries);
        let mut host = PlayedHost::joined(&["one", "two"], move |_| match counted.fetch_add(1, Ordering::SeqCst) {
            0 | 1 => Plays::Silence,
            _ => Plays::Echo,
        })
        .await;
        let silent = tokio::time::timeout(MINUTES, async {
            loop {
                let health = host.switch.get_master_health().await.remove(0);
                match health.last_error {
                    Some(why) if why.contains("'one'") && why.contains("'two'") => return why,
                    _ => tokio::time::sleep(std::time::Duration::from_millis(100)).await,
                }
            }
        })
        .await
        .expect("it says why it is not ready");
        assert_eq!(silent, "'one' did not answer within 70 s; 'two' did not answer within 70 s");
        assert!(matches!(
            host.switch.wait_for_cap(&test_cap(&own_cap("one")), MINUTES).await,
            Err(NotReady::HostFailed { reason, .. }) if reason == silent
        ));
        assert!(host.until_ready(true, std::time::Duration::from_secs(11)).await, "it is asked again within 10 s");
        assert_eq!(host.asked(), ["one", "two", "one"]);
    }

    // TEST25122: a host's refusal of the cartridge asked is its answer, by each of
    // the words a host has for it, and no other error is: such a host is not
    // ready.
    #[tokio::test(start_paused = true)]
    async fn test25122_a_refusal_of_the_cartridge_asked_is_an_answer_of_its_host() {
        for (code, answers) in [
            ("CARTRIDGE_UNAVAILABLE", true),
            ("CARTRIDGE_REFUSED", true),
            ("CARTRIDGE_DIED", true),
            ("CARTRIDGE_UNHEALTHY", true),
            ("OOM_KILLED", true),
            ("CARTRIDGE_NOT_FOUND", false),
            ("CARTRIDGE_RETIRED", false),
            ("PROTOCOL_VIOLATION", false),
        ] {
            let host = PlayedHost::joined(&["one"], move |_| Plays::Error(code)).await;
            assert_eq!(host.until_ready(true, std::time::Duration::from_secs(5)).await, answers, "{code}");
            if !answers {
                let why = host.switch.get_master_health().await.remove(0).last_error.expect("it says why");
                assert!(why.contains(code), "{why}");
            }
        }
    }

    // TEST25123: what comes late of a connection the slot has replaced is not
    // taken for the new one's: its end does not end the new one.
    #[tokio::test]
    async fn test25123_the_end_of_a_former_connection_does_not_end_the_present_one() {
        let switch = RelaySwitch::joined_for_test(vec![], test_fabric_registry(), test_policy()).await.unwrap();
        let (former, _asked) = PlayedHost::connect(&switch, &["one"], |_| Plays::Echo).await;
        switch.hear_hosts_for_test().await;
        // The host hangs up, and its end stands in the switch's queue, unread,
        // when the host has already connected again.
        drop(former);
        let gone = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while !switch.slot_accepts_attach("host").await {
            assert!(tokio::time::Instant::now() < gone, "the end of the connection was not seen");
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let (_present, _asked) = PlayedHost::connect(&switch, &["one"], |_| Plays::Echo).await;
        switch.hear_hosts_for_test().await;
        for _ in 0..20 {
            let _ = switch.read_from_masters_timeout(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(switch.healthy_master_count().await, 1);
        assert!(!switch.slot_accepts_attach("host").await, "the present connection is attached");
        assert!(serves(&switch, "one").await);
    }

    // TEST25133: of two announcements a host sends one behind the other as it
    // joins, the later one stands, in a slot of its own and in one it had before.
    // The join is held where it has read the opening and not yet taken the
    // connection in, which is when a switch that read on would lose the second.
    #[tokio::test(flavor = "multi_thread")]
    async fn test25133_the_last_word_of_a_joining_host_stands() {
        let switch = Arc::new(RelaySwitch::new(vec![], test_fabric_registry(), test_policy()).await.unwrap());
        switch.start_background_pump();
        let join = |id: &'static str| {
            let switch = switch.clone();
            async move {
                let (engine_sock, host_sock) = UnixStream::pair().unwrap();
                let (read, write) = host_sock.into_split();
                let mut writer = FrameWriter::new(BufWriter::new(write));
                for held in ["one", "two"] {
                    let said = serde_json::to_vec(&announcement_of(&[held])).unwrap();
                    writer.write(&Frame::relay_notify(&said, &Limits::default())).await.unwrap();
                }
                switch.add_master(id, engine_sock).await.expect("the host joins");
                (read, writer)
            }
        };
        let holds = |id: &'static str| {
            let switch = switch.clone();
            async move {
                let inventory = switch.subscribe_inventory().borrow().clone();
                let host = inventory.hosts.iter().find(|host| host.id == id).expect("it has joined");
                host.cartridges.iter().map(|record| record.id.clone()).collect::<Vec<_>>()
            }
        };
        let stands = |id: &'static str| {
            let holds = &holds;
            async move {
                let end = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
                while holds(id).await != ["two"] {
                    assert!(tokio::time::Instant::now() < end, "the first word stands: {:?}", holds(id).await);
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            }
        };
        let connection = join("host").await;
        stands("host").await;
        drop(connection);
        while !switch.slot_accepts_attach("host").await {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let again = {
            let masters = switch.masters.read().await;
            let _held = masters[0].socket_writer.lock().await;
            let again = tokio::spawn(join("host"));
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            again
        };
        let _connection = again.await.unwrap();
        stands("host").await;
    }

    // TEST25134: a host that connects and says nothing holds up neither a change
    // of the policy nor the join of another host.
    #[tokio::test]
    async fn test25134_a_host_that_says_nothing_holds_nothing_up() {
        let switch = Arc::new(RelaySwitch::new(vec![], test_fabric_registry(), test_policy()).await.unwrap());
        switch.start_background_pump();
        let (engine_sock, _silent) = UnixStream::pair().unwrap();
        let joining = tokio::spawn({
            let switch = switch.clone();
            async move { switch.add_master("silent", engine_sock).await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let others = async {
            switch.set_policy(crate::bifaci::policy::HostPolicy::new(crate::NetworkPolicy::Offline)).await.unwrap();
            PlayedHost::connect(&switch, &["one"], |_| Plays::Echo).await
        };
        let _sound = tokio::time::timeout(std::time::Duration::from_secs(5), others).await.expect("nothing waits for it");
        assert!(!joining.is_finished());
        joining.abort();
    }

    // TEST25124: the calls of a host that has become not ready are ended when its
    // connection ends, like those of a ready one.
    #[tokio::test]
    async fn test25124_the_calls_of_a_host_no_longer_ready_end_with_its_connection() {
        let switch = RelaySwitch::joined_for_test(vec![], test_fabric_registry(), test_policy()).await.unwrap();
        let (say, _asked) = PlayedHost::connect(&switch, &["one"], |_| Plays::Echo).await;
        switch.hear_hosts_for_test().await;
        let (_, mut answers) =
            switch.execute_cap(&own_cap("one"), vec![], "application/cbor").await.expect("the call is routed");
        switch.masters.read().await[0].watch().malformed("it can no longer be read".to_string());
        drop(say);
        let ended = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let _ = switch.read_from_masters_timeout(std::time::Duration::from_millis(5)).await;
                if let Ok(frame) = answers.try_recv() {
                    return frame;
                }
            }
        })
        .await
        .expect("the call is ended");
        assert_eq!(ended.error_code(), Some(crate::EngineCode::MasterDied.as_str()));
    }

    // TEST25125: an announcement has one shape for each standing, and says
    // whether the host has looked: one that names a lifecycle, leaves out
    // `discovered`, gives a cartridge both an error and cap groups, or an
    // attached one declared caps, is refused, naming what is wrong.
    #[test]
    fn test25125_an_announcement_of_another_shape_is_refused() {
        let sound = announcement_of(&["one", &json_refused("two", "disabled")]);
        let refused = |change: &dyn Fn(&mut serde_json::Value), names: &str| {
            let mut payload = sound.clone();
            change(&mut payload);
            let why = parse_relay_notify_payload(&serde_json::to_vec(&payload).unwrap()).expect_err(names).to_string();
            assert!(why.contains(names), "{why}");
        };
        let read = parse_relay_notify_payload(&serde_json::to_vec(&sound).unwrap()).expect("the sound one is read");
        assert_eq!(read.installed_cartridges[1].declared_caps.len(), 2);
        let again = parse_relay_notify_payload(&serde_json::to_vec(&read).unwrap()).expect("what is written is read");
        assert_eq!(again.installed_cartridges, read.installed_cartridges);
        refused(&|p| p["installed_cartridges"][0]["lifecycle"] = serde_json::json!("operational"), "lifecycle");
        refused(&|p| drop(p.as_object_mut().unwrap().remove("discovered")), "discovered");
        refused(&|p| p["installed_cartridges"][1]["cap_groups"] = serde_json::json!([]), "'attachment_error' and 'cap_groups'");
        refused(&|p| p["installed_cartridges"][0]["declared_caps"] = serde_json::json!([]), "'declared_caps' and no 'attachment_error'");
    }

    // TEST25153: the switch makes of every announcement, answer and passing of
    // time what the proved model does: whom it asks, whether the host is ready
    // or silent, and to whom it routes, at every step of every script.
    #[tokio::test]
    async fn test25153_the_switch_follows_the_models_announcements() {
        use crate::bifaci::conformance_tests::{conclude, rows};
        let switch = Arc::new(RelaySwitch::new(vec![], test_fabric_registry(), test_policy()).await.unwrap());
        let (_say, _asked) = PlayedHost::connect(&switch, &[], |_| Plays::Silence).await;
        // The test stands where the driver does: it takes the questions.
        let mut questions = switch.questions_rx.lock().unwrap().take().expect("no driver was started");
        let ids = ["a", "b", "c"];
        let named = |id: &str| {
            let record = serde_json::from_value(announcement_of(&[id])["installed_cartridges"][0].take()).unwrap();
            CartridgeAddress::of(&record)
        };
        let mut wrong = Vec::new();
        let mut scripts = 0;
        for row in rows("announce") {
            if row["kind"] == "proves" {
                let code = row["code"].as_str().unwrap();
                scripts += 1;
                if model::proves_host(code.to_string()) != row["proves"].as_bool().unwrap() {
                    wrong.push(format!("{code} is read otherwise"));
                }
                continue;
            }
            scripts += 1;
            let connection = switch.connections.fetch_add(1, Ordering::SeqCst) + 1;
            *switch.masters.read().await[0].watch() = HostWatch::opened(0, connection);
            switch.rebuild_derived().await;
            let mut asked: HashMap<String, HostQuestion> = HashMap::new();
            for (index, (op, step)) in
                row["ops"].as_array().unwrap().iter().zip(row["steps"].as_array().unwrap()).enumerate()
            {
                match op["op"].as_str().unwrap() {
                    "announce" => {
                        let held: Vec<&str> = op["attached"].as_array().unwrap().iter().map(|id| id.as_str().unwrap()).collect();
                        let notify =
                            Frame::relay_notify(&serde_json::to_vec(&announcement_of(&held)).unwrap(), &Limits::default());
                        switch.take_announcement(0, Announcement::read(&notify)).await.unwrap();
                    }
                    "malformed" => {
                        let notify = Frame::relay_notify(b"{}", &Limits::default());
                        switch.take_announcement(0, Announcement::read(&notify)).await.unwrap_err();
                    }
                    "answer" => {
                        let id = op["cartridge"].as_str().unwrap();
                        let question = asked.get(id).cloned().unwrap_or_else(|| HostQuestion {
                            master_idx: 0,
                            connection,
                            number: 0,
                            cartridge: named(id),
                        });
                        let answer = op["answered"].as_bool().unwrap().then_some(()).ok_or("played".to_string());
                        switch.host_answered(&question, answer).await;
                    }
                    "tick" => {
                        let masters = switch.masters.read().await;
                        let mut watch = masters[0].watch();
                        if watch.tick_at.is_some() {
                            watch.tick_at = Some(tokio::time::Instant::now());
                        }
                        drop(watch);
                        drop(masters);
                        switch.tick_hosts().await;
                    }
                    other => panic!("the model's table names an operation '{other}' nobody knows"),
                }
                let mut ask = None;
                while let Ok(question) = questions.try_recv() {
                    if let Some(question) = question {
                        assert!(ask.is_none(), "one step asks once");
                        ask = Some(question.cartridge.id.clone());
                        asked.insert(question.cartridge.id.clone(), question);
                    }
                }
                let (ready, silent, timed) = {
                    let masters = switch.masters.read().await;
                    let watch = masters[0].watch();
                    (watch.ready(), model::host_view::host_silent(watch.view.clone()), watch.tick_at.is_some())
                };
                let mut routes = Vec::new();
                for id in ids {
                    if serves(&switch, id).await {
                        routes.push(id);
                    }
                }
                let came = serde_json::json!({ "ask": ask, "ready": ready, "silent": silent, "timed": timed, "routes": routes });
                let mut should = step.clone();
                let mut sorted: Vec<String> = serde_json::from_value(should["routes"].take()).unwrap();
                sorted.sort();
                should["routes"] = serde_json::json!(sorted);
                if came != should {
                    wrong.push(format!("step {index} of {row}: {came}"));
                    break;
                }
            }
        }
        conclude("announcement", scripts, wrong);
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

        let switch = RelaySwitch::joined_for_test(
                wrap_with_test_ids(vec![engine_sock]),
                test_fabric_registry(),
                test_policy(),
            )
            .await
            .expect("RelaySwitch construction must succeed for empty-cap initial notify");
        switch.start_background_pump();

        // The cap that is announced after the join becomes routable only once
        // the host has answered.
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
            masters[0].ready(),
            "a host that has answered is ready"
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
        let switch = RelaySwitch::joined_for_test(wrap_with_test_ids(vec![engine_sock]), test_fabric_registry(), test_policy())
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
        let switch = RelaySwitch::joined_unheard_for_test(wrap_with_test_ids(vec![engine_sock]), test_fabric_registry(), test_policy())
                .await
                .expect("RelaySwitch construction must succeed for empty-cap initial notify");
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

        let switch = RelaySwitch::joined_for_test(wrap_with_test_ids(vec![engine_a, engine_b]), Arc::clone(&registry), test_policy())
                .await
                .expect("RelaySwitch construction must succeed for empty-cap initial notifies");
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
            assert!(masters.iter().all(|master| master.ready()), "both hosts are ready");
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
        let switch = RelaySwitch::joined_for_test(wrap_with_test_ids(vec![]), registry, test_policy())
                .await
                .expect("empty relay switch must construct");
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
        copied.as_object_mut().unwrap().remove("cap_groups");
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
        let switch = RelaySwitch::joined_for_test(wrap_with_test_ids(sockets), test_fabric_registry(), test_policy())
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

        let switch = RelaySwitch::joined_unheard_for_test(
                wrap_with_test_ids(vec![engine_sock]),
                test_fabric_registry(),
                test_policy(),
            )
            .await
            .expect("RelaySwitch construction must succeed for empty-cap initial notify");
        switch.start_background_pump();

        // The host's cartridges are published, and its probe is not answered.
        let mut published = switch.subscribe_inventory();
        tokio::time::timeout(
            std::time::Duration::from_secs(15),
            published.wait_for(|inventory| inventory.hosts.iter().any(|host| host.discovered)),
        )
        .await
        .expect("the host says what it holds")
        .expect("the switch publishes its inventory");
        assert!(
            switch.masters.read().await[0].watch().being_asked(),
            "a master is unhealthy until its probe is answered"
        );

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
            let (mut reader, _writer) = slave_notify_with_identity(
                slave_sock,
                &serde_json::json!([
                    "cap:effect=none",
                    "cap:in=\"media:void\";test;out=\"media:void\""
                ]),
                &Limits::default(),
            )
            .await;
            hold_until_hangup(&mut reader).await;
        });

        // Capabilities are rebuilt inside new() — before we subscribe.
        let switch = RelaySwitch::joined_for_test(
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

        let switch = RelaySwitch::joined_for_test(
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

    // TEST0132: a host joins a running switch. Joining waits for no answer of it:
    // what it offers is called once it has answered, and not before.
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
        let switch = RelaySwitch::joined_for_test(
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

        let caps_json: Vec<String> = serde_json::from_slice(&switch.capabilities().await).unwrap();
        assert!(caps_json.iter().any(|c| c.contains("alpha")));
        assert!(!caps_json.iter().any(|c| c.contains("beta")), "the host has not answered yet");

        // Verify both caps are in aggregate capabilities once it has
        switch.hear_hosts_for_test().await;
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
        let switch = RelaySwitch::joined_for_test(
                vec![("xpc-service".to_string(), engine_sock_1)],
                test_fabric_registry(),
                test_policy(),
            )
            .await
            .unwrap();
        assert_eq!(switch.masters.read().await.len(), 1);
        assert_eq!(switch.masters.read().await[0].id, "xpc-service");
        assert!(switch.masters.read().await[0].ready());

        // Phase 2: simulate master death. handle_master_death is
        // the same code path the frame pump invokes on EOF — using
        // it directly keeps the test focused on the reattach
        // contract. The slot stays in `masters` (size unchanged)
        // but its `healthy` flag flips to false.
        switch.handle_master_death(0).await.unwrap();
        assert!(
            !switch.masters.read().await[0].ready(),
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
        switch.hear_hosts_for_test().await;
        assert!(
            switch.masters.read().await[0].ready(),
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
        let switch = RelaySwitch::joined_for_test(
                vec![("xpc-service".to_string(), engine_sock)],
                test_fabric_registry(),
                test_policy(),
            )
            .await
            .unwrap();
        assert!(
            switch.masters.read().await[0].ready(),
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
            msg.contains("already attached to a ready slot"),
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
        let switch = RelaySwitch::joined_for_test(
                vec![("xpc-service".to_string(), engine_sock)],
                test_fabric_registry(),
                test_policy(),
            )
            .await
            .unwrap();
        assert!(
            !switch.slot_accepts_attach("xpc-service").await,
            "a healthy attached slot must not accept a second attach"
        );
        assert!(
            switch.slot_accepts_attach("never-seen").await,
            "an id with no slot is always attachable"
        );

        // Attached and not ready: readiness alone must not open the slot.
        switch.masters.read().await[0].watch().malformed("said nothing that can be read".to_string());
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
            format!("{err}").contains("attached, not yet ready"),
            "the refusal names the real state: {err}"
        );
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
            !switch.masters.read().await[0].ready(),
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

        let result = RelaySwitch::joined_for_test(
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

        let switch = RelaySwitch::joined_for_test(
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
        let payload = RelayNotifyCapabilitiesPayload::new(true, vec![]).with_host_protocol_stats(stats);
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
        let bare = RelayNotifyCapabilitiesPayload::new(true, vec![]);
        let bytes = serde_json::to_vec(&bare).unwrap();
        let parsed = parse_relay_notify_payload(&bytes).expect("bare payload parses");
        assert!(parsed.host_protocol_stats.is_none());
    }

    // TEST7199: Every RelayNotify carries all four limits as positive integers:
    // a master whose first RelayNotify says max_chunk 0 is not taken
    // (RelaySwitch::new fails naming max_chunk), and a later RelayNotify
    // missing initial_credit is a protocol error naming it, with which the host
    // is ready no more, keeping its limits, until its next one is well formed.
    #[tokio::test]
    async fn test7199_relay_notify_limits_required_every_time() {
        let with_limit = |key: &str, value: Option<ciborium::Value>| {
            let manifest = serde_json::to_vec(&RelayNotifyCapabilitiesPayload::new(true, vec![])).unwrap();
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
        match RelaySwitch::joined_for_test(wrap_with_test_ids(vec![engine_sock]), test_fabric_registry(), test_policy()).await {
            Err(RelaySwitchError::Protocol(msg)) => assert!(msg.contains("max_chunk"), "{msg}"),
            Err(other) => panic!("a zero max_chunk must be a protocol error, got {other:?}"),
            Ok(_) => panic!("a master announcing max_chunk 0 must not be taken"),
        }
        slave.await.unwrap();

        let (engine_sock, slave_sock) = UnixStream::pair().unwrap();
        let announced = Limits { max_frame: 2_000_000, ..Limits::default() };
        let update = with_limit("initial_credit", None);
        let sound = with_limit("max_frame", Some(ciborium::Value::Integer(1_900_000.into())));
        let (go, gone) = tokio::sync::oneshot::channel::<()>();
        let slave = tokio::spawn(async move {
            let (mut reader, mut writer) =
                slave_notify_with_identity(slave_sock, &serde_json::json!(["cap:effect=none"]), &announced)
                    .await;
            gone.await.unwrap();
            writer.write(&update).await.unwrap();
            writer.write(&sound).await.unwrap();
            hold_until_hangup(&mut reader).await;
        });
        let switch = RelaySwitch::joined_for_test(wrap_with_test_ids(vec![engine_sock]), test_fabric_registry(), test_policy())
            .await
            .expect("a master announcing every limit is taken");
        assert_eq!(switch.limits().await.max_frame, 2_000_000);
        go.send(()).unwrap();
        match switch.read_from_masters().await {
            Err(RelaySwitchError::Protocol(msg)) => assert!(msg.contains("initial_credit"), "{msg}"),
            other => panic!("a RelayNotify missing initial_credit must be a protocol error, got {other:?}"),
        }
        let why = switch.get_master_health().await.remove(0).last_error.expect("it says why");
        assert!(why.contains("initial_credit"), "{why}");
        let health = switch.get_master_health().await.remove(0);
        assert!(!health.healthy);
        let kept = switch.limits().await;
        assert_eq!(kept.max_frame, 2_000_000, "the limits last announced are kept");
        assert_eq!(kept.initial_credit, Limits::default().initial_credit);
        switch.read_from_masters().await.expect("the next one is well formed");
        assert_eq!(switch.healthy_master_count().await, 1, "the host is ready again");
        assert_eq!(switch.limits().await.max_frame, 1_900_000);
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
                declared_caps: Vec::new(),
            };
            serde_json::to_vec(&RelayNotifyCapabilitiesPayload::new(true, vec![record])).unwrap()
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

        let switch = RelaySwitch::joined_for_test(
                wrap_with_test_ids(vec![engine_sock]),
                test_fabric_registry(),
                test_policy(),
            )
            .await
            .unwrap();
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

        let (go, gone) = tokio::sync::oneshot::channel::<()>();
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
                "discovered": true, "installed_cartridges": [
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
            gone.await.unwrap();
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

        let switch = RelaySwitch::joined_for_test(
                wrap_with_test_ids(vec![engine_sock]),
                test_fabric_registry(),
                test_policy(),
            )
            .await
            .unwrap();

        // The initial advertisement carried no host stats: absent, not zeroed.
        assert!(
            switch.protocol_stats().await.hosts.is_empty(),
            "no host stats before a RelayNotify carries them"
        );

        go.send(()).unwrap();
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
        let switch = RelaySwitch::joined_for_test(wrap_with_test_ids(vec![]), registry, test_policy())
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
        let switch = RelaySwitch::joined_for_test(wrap_with_test_ids(vec![]), registry, test_policy())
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
        let switch = RelaySwitch::joined_for_test(wrap_with_test_ids(vec![]), registry, test_policy())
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

        let switch = RelaySwitch::joined_for_test(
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

        let switch = RelaySwitch::joined_for_test(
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

        let switch = RelaySwitch::joined_for_test(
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
        let switch = RelaySwitch::joined_for_test(
                wrap_with_test_ids(vec![engine_socket]),
                test_fabric_registry(),
                test_policy(),
            )
            .await
            .expect("switch with one master must construct");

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
        let switch = RelaySwitch::joined_for_test(wrap_with_test_ids(vec![engine_socket]), test_fabric_registry(), test_policy())
                .await
                .expect("switch with one master must construct");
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

        let switch = RelaySwitch::joined_for_test(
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
        let switch = RelaySwitch::joined_for_test(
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
        let switch = RelaySwitch::joined_for_test(wrap_with_test_ids(vec![]), registry, test_policy())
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
            declared_caps: Vec::new(),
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
            declared_caps: Vec::new(),
        };

        let read = |cartridges: Vec<InstalledCartridgeRecord>| {
            let payload = RelayNotifyCapabilitiesPayload::new(true, cartridges);
            Announcement::read(&Frame::relay_notify(&serde_json::to_vec(&payload).unwrap(), &Limits::default()))
        };
        let taken = read(vec![healthy.clone(), incompatible]).expect("a refused cartridge is inventory, not a fault of its host");
        assert_eq!(taken.pools.len(), 1, "only the attached one is admitted");
        switch.configure_master_admission(0, &taken.pools);

        // The mandatory-stats rule is untouched where it is meaningful: an
        // attached cartridge with no stats is a real protocol violation.
        let Err(err) = read(vec![InstalledCartridgeRecord { runtime_stats: None, ..healthy }]) else {
            panic!("an attached cartridge must carry runtime stats")
        };
        assert!(err.to_string().contains("runtime_stats"), "unexpected error: {err}");
    }

    #[tokio::test]
    async fn test8114_straggler_for_terminated_request_is_benign_not_a_drop() {
        let registry = test_fabric_registry();
        let switch = RelaySwitch::joined_for_test(wrap_with_test_ids(vec![]), registry, test_policy())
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
        let switch = RelaySwitch::joined_for_test(wrap_with_test_ids(vec![]), registry, test_policy())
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
        let switch = RelaySwitch::joined_for_test(wrap_with_test_ids(vec![]), test_fabric_registry(), test_policy())
                .await
                .expect("empty relay switch must construct");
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
