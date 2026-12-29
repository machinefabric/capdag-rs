//! Unified fabric registry: caps, media defs, aliases and dims.
//!
//! Four domain payload types:
//! - `Cap` (cap definitions) at `<base>/caps/<sha256-of-canonical-urn>`
//! - `StoredMediaDef` (media defs) at `<base>/media/<sha256-of-canonical-urn>`
//! - `StoredAlias` (aliases) at `<base>/aliases/<sha256-of-name>`
//! - `StoredDim` (dims) at `<base>/dims/<sha256-of-name>`
//!
//! On disk, under the folder of the manifest version the registry is pinned
//! at (`<os cache>/capdag/<charter slug>/v<N>/`), each at
//! `<kind>/<sha256>/<defver>.json`, beside `manifest.json`. Entries are
//! replaced whole and a corrupt one is an error naming its file: see the
//! `cache` module.
//!
//! Resolution policy (same for both domains):
//!   1. In-memory cache hit → return immediately.
//!   2. Synchronous fetch attempt with hard 500 ms deadline.
//!   3. Deadline miss / error → enqueue for background consumer, and return
//!      the error: a refusal, a timeout or the deadline running out is a
//!      `FetchFailed` naming the URL, the status and the manifest version;
//!      only the registry's own answer that it has no such definition is a
//!      `NotFound`.
//!
//! The cap fetch is **atomic**: if any media URN referenced by a cap fails
//! to fetch, the cap is NOT cached. This guarantees that any cap landing
//! in the cap cache has every one of its referenced media defs already in
//! the media cache.
//!
//! A cap or media def is likewise cached only once every dim it names
//! (`dims`) is cached, at the version the manifest pins, with the value it
//! names. So a reader holding a cached definition can always read the
//! documentation of the dims it was built from (`get_cached_dim`).

use crate::bifaci::trust::RegistryKind;
use crate::fabric::cache;
use mg_srel::{Charter, CharterTrust, VerifiedCharter};
use crate::fabric::alias::{classify_alias_target, normalize_alias_name, AliasTargetKind};
use crate::fabric::dim::{is_dim_name, DimRef, StoredDim};
use crate::media::spec::MediaDef;
use crate::Cap;
use crate::StoredAlias;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::sync::{mpsc, watch};

/// The anchor of MachineFabric's production fabric, used when nothing names
/// another. Only the anchor: where its objects are is read from its charter.
const DEFAULT_FABRIC_ANCHOR: &str = "https://fabric.capdag.com";

/// Hard wall-clock budget for the synchronous fetch attempt that
/// `get_cached_cap` and `get_cached_media_def` each make on a cache
/// miss. Anything that doesn't return inside this window times out and
/// falls through to the queue path; the next call hits warm cache.
const SYNC_FETCH_DEADLINE: Duration = Duration::from_millis(500);

// =============================================================================
// CONFIGURATION
// =============================================================================

/// What a fabric registry client is asked to use.
///
/// The ANCHOR names the registry and is all a client is told; where its
/// manifest and definitions are, and the folder its cache lives in, come from
/// the registry's charter ([`FabricLocations`]). Sources, in priority order:
/// the builder methods, then `CDG_FABRIC_REGISTRY_URL`, then MachineFabric's
/// production fabric.
#[derive(Debug, Clone)]
pub struct RegistryConfig {
    pub anchor: String,
    /// When true, the registry ignores every on-disk cache entry: the
    /// manifest is re-fetched from the network (rather than read from
    /// `manifests/<v>.json`) and the disk cap/media/alias bodies are NOT
    /// preloaded, so every lookup is served fresh from the registry. This
    /// is the correct mode against a mutable channel (e.g. staging, which
    /// re-publishes the SAME manifest version with new/changed caps): the
    /// version-keyed cache would otherwise return a stale snapshot. Fresh
    /// bytes still overwrite the cache as they arrive.
    pub bypass_cache: bool,
}

impl Default for RegistryConfig {
    fn default() -> Self {
        Self {
            anchor: env::var("CDG_FABRIC_REGISTRY_URL")
                .unwrap_or_else(|_| DEFAULT_FABRIC_ANCHOR.to_string()),
            bypass_cache: false,
        }
    }
}

impl RegistryConfig {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_anchor(mut self, anchor: impl Into<String>) -> Self {
        self.anchor = anchor.into();
        self
    }

    /// Enable cache-bypass mode (see [`RegistryConfig::bypass_cache`]).
    pub fn with_bypass_cache(mut self, bypass: bool) -> Self {
        self.bypass_cache = bypass;
        self
    }
}

/// Where a fabric registry's objects are, as its charter states them.
///
/// Built once from a verified charter, whose shape check guarantees each
/// template uses exactly the placeholders filled here — so filling one cannot
/// fail, and nothing in the client composes a fabric URL any other way.
#[derive(Debug, Clone)]
pub struct FabricLocations {
    manifest: String,
    definition: String,
}

impl FabricLocations {
    pub fn from_charter(charter: &Charter) -> Result<Self, FabricRegistryError> {
        if charter.kind != RegistryKind::Fabric.wire_name() {
            return Err(FabricRegistryError::Charter(format!(
                "{} is chartered as a {} registry, not a fabric",
                charter.anchor, charter.kind
            )));
        }
        let take = |name: &str| {
            charter.locations.get(name).cloned().ok_or_else(|| {
                FabricRegistryError::Charter(format!(
                    "the fabric charter of {} declares no '{name}' location",
                    charter.anchor
                ))
            })
        };
        Ok(Self { manifest: take("manifest")?, definition: take("definition")? })
    }

    /// The URL of manifest `version`.
    pub fn manifest(&self, version: u32) -> String {
        self.manifest.replace("{manifest_version}", &version.to_string())
    }

    /// The URL of one definition: `kind` is `caps`, `media`, `aliases` or `dims`.
    pub fn definition(&self, kind: &str, urn_hash: &str, version: u32) -> String {
        self.definition
            .replace("{kind}", kind)
            .replace("{urn_hash}", urn_hash)
            .replace("{version}", &version.to_string())
    }
}

// =============================================================================
// PAYLOAD TYPES
// =============================================================================

/// Stored media def format (matches registry API response)
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StoredMediaDef {
    pub urn: String,
    /// Per-definition version, ≥1 for every definition a registry serves; 0
    /// only for a definition no registry has published.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub version: u32,
    pub media_type: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile_uri: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub documentation: Option<String>,
    /// The dims this media def was built from (see `MediaDef::dims`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dims: Vec<crate::DimRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub validation: Option<crate::MediaValidation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extensions: Vec<String>,
}

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

impl StoredMediaDef {
    /// Whether a value of this media can begin or end a planned machine (a
    /// strand bookend): its definition lists a file extension, so it can be
    /// read from a file or saved as one. The one rule every planner graph
    /// marks its bookends by.
    pub fn is_bookend(&self) -> bool {
        !self.extensions.is_empty()
    }

    pub fn to_media_def_def(&self) -> MediaDef {
        MediaDef {
            urn: self.urn.clone(),
            media_type: self.media_type.clone(),
            title: self.title.clone(),
            profile_uri: self.profile_uri.clone(),
            schema: self.schema.clone(),
            description: self.description.clone(),
            documentation: self.documentation.clone(),
            dims: self.dims.clone(),
            validation: self.validation.clone(),
            metadata: self.metadata.clone(),
            extensions: self.extensions.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CapCacheEntry {
    definition: Cap,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct MediaCacheEntry {
    spec: StoredMediaDef,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AliasCacheEntry {
    alias: StoredAlias,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DimCacheEntry {
    dim: StoredDim,
}

// =============================================================================
// URN NORMALISATION
// =============================================================================

/// Pick the display alias from a set of alias names that all target the same
/// URN: the SHORTEST name, ties broken alphabetically. Returns `None` for an
/// empty set.
///
/// The ordering is total and deterministic: `(len, name)` lexicographic. So
/// `png` beats `png-image` (shorter), and between equal-length `a16` / `a09`
/// the alphabetical-smaller `a09` wins. Stable across processes for a given
/// alias set, which is what makes aliased UI/notation reproducible.
fn select_display_alias<'a>(names: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    names.min_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)))
}

/// Lock one of the registry's locks; a poisoned lock is
/// [`FabricRegistryError::LockPoisoned`] naming it (`what`). Every lock the
/// registry takes outside its tests is taken through this.
fn lock_cache<'a, T>(lock: &'a Mutex<T>, what: &str) -> Result<std::sync::MutexGuard<'a, T>, FabricRegistryError> {
    lock.lock().map_err(|_| FabricRegistryError::LockPoisoned(what.to_string()))
}

fn normalize_cap_urn(urn: &str) -> Result<String, FabricRegistryError> {
    crate::CapUrn::from_string(urn)
        .map(|parsed| parsed.to_string())
        .map_err(|e| FabricRegistryError::ParseError(format!("cap URN '{}' does not parse: {}", urn, e)))
}

/// The key the registry holds a media definition under: the canonical text of
/// the URN's [`reference_base`](crate::MediaUrn::reference_base). A published
/// definition writes no tag that lets its key be absent, so it is its own key.
/// A reference's base is what its shapes are cut from, not a definition: a
/// reference is looked up by each shape of its base
/// ([`splits`](crate::MediaUrn::splits)), each its own key, and a base naming
/// a set of values (`media:enc=utf8;text=prose|pip-requirements`) is the key of
/// no definition.
fn normalize_media_urn(urn: &str) -> Result<String, FabricRegistryError> {
    crate::MediaUrn::from_string(urn)
        .map(|parsed| parsed.reference_base().to_string())
        .map_err(|e| {
            FabricRegistryError::ParseError(format!("malformed media URN '{}': {}", urn, e))
        })
}

/// Distinguishes domain on the background-fetch queue. Pairs URN with
/// defver so the consumer always hits the right R2 path. Alias and dim keys
/// carry the (normalized) name instead of a URN. A dim is queued only by a
/// synchronous lookup of it (`get_dim_synchronously`); the dims a definition names
/// are fetched with it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum FetchKey {
    Cap { urn: String, defver: u32 },
    Media { urn: String, defver: u32 },
    Alias { name: String, defver: u32 },
    Dim { name: String, defver: u32 },
}

impl FetchKey {
    /// The URN or name of the definition this key fetches.
    fn name(&self) -> &str {
        match self {
            FetchKey::Cap { urn, .. } | FetchKey::Media { urn, .. } => urn,
            FetchKey::Alias { name, .. } | FetchKey::Dim { name, .. } => name,
        }
    }
}

/// A versioned registry snapshot (`fabric/manifest.schema.json`): every cap
/// and media URN, alias and dim it holds, each at the version (≥1) it is
/// pinned at.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Manifest {
    pub version: u32,
    pub previous: u32,
    #[serde(default)]
    pub caps: HashMap<String, u32>,
    #[serde(default)]
    pub media: HashMap<String, u32>,
    /// Map from normalized alias name to its per-definition version. Each
    /// alias resolves to exactly one cap or media URN; the body (the
    /// `name -> target` mapping) lives at `aliases/<sha256-of-name>/<defver>.json`.
    #[serde(default)]
    pub aliases: HashMap<String, u32>,
    /// Map from dim name to its per-definition version. The body (the dim's
    /// title, documentation and values) lives at
    /// `dims/<sha256-of-name>/<defver>.json`. Every dim a cap or media def of
    /// the snapshot names is here. Required: a manifest without it is not one
    /// this library reads.
    pub dims: HashMap<String, u32>,
}

impl Manifest {
    /// Build an empty manifest pinned at `version`. `previous` is set to
    /// `version - 1` so re-publishing the same content stays byte-stable.
    pub fn empty(version: u32) -> Self {
        Self {
            version,
            previous: version.saturating_sub(1),
            caps: HashMap::new(),
            media: HashMap::new(),
            aliases: HashMap::new(),
            dims: HashMap::new(),
        }
    }
}

// =============================================================================
// REGISTRY
// =============================================================================

/// Lower-case extension → the file media definitions that list it.
type FileMediaIndex = HashMap<String, Vec<StoredMediaDef>>;

/// How many file media definitions are fetched at once when the file media
/// index loads on a cold cache.
const FILE_MEDIA_FETCHES_AT_ONCE: usize = 16;

/// How many caps are fetched at once when the manifest's caps load on a cold
/// cache (`FabricRegistry::manifest_caps`).
const CAP_FETCHES_AT_ONCE: usize = 16;

#[derive(Debug)]
pub struct FabricRegistry {
    client: reqwest::Client,
    /// The cache folder of the manifest version this registry is pinned at,
    /// `<os cache>/capdag/<charter slug>/v<N>`. Definitions live at
    /// `<kind>/<sha>/<defver>.json` and the manifest at `manifest.json`
    /// (the `cache` module).
    cache_dir: PathBuf,
    cached_caps: Arc<Mutex<HashMap<String, Cap>>>,
    cached_media_defs: Arc<Mutex<HashMap<String, StoredMediaDef>>>,
    /// Normalized alias name → resolved `StoredAlias`. Populated from the
    /// `aliases/<sha>/<defver>.json` cache on disk and the background/sync
    /// fetch path, filtered to the pinned manifest's defvers.
    cached_aliases: Arc<Mutex<HashMap<String, StoredAlias>>>,
    /// Dim name → resolved `StoredDim`. Populated from the
    /// `dims/<sha>/<defver>.json` cache on disk and the fetch path, filtered
    /// to the pinned manifest's defvers.
    cached_dims: Arc<Mutex<HashMap<String, StoredDim>>>,
    /// Lower-case extension → the file media definitions that list it,
    /// loaded from the whole manifest when a file's type is first asked
    /// (`file_media_for_extension`).
    file_media: Arc<Mutex<Option<Arc<FileMediaIndex>>>>,
    /// Held while the file media index loads, so it loads once.
    file_media_loading: Arc<tokio::sync::Mutex<()>>,
    config: RegistryConfig,
    /// The registry's verified charter: its slug names `cache_dir`, and its
    /// locations are where everything is fetched from.
    charter: Arc<VerifiedCharter>,
    locations: FabricLocations,
    /// Fabric manifest version this registry is pinned to (>= 1). Set at
    /// construction from the caller (the engine bakes
    /// `capdag::FABRIC_MANIFEST_VERSION`).
    manifest_version: u32,
    /// Live snapshot of the registry pinned at `manifest_version`. Every URN
    /// lookup hits this map first to turn the URN into a `(urn, defver)` pair
    /// before fetching.
    /// Wrapped in Mutex because test helpers like `add_caps_to_cache`
    /// mutate it.
    manifest: Arc<Mutex<Manifest>>,
    /// The cached manifest file `manifest` was read from: its media index is
    /// kept beside it (`media_index_of`). `None` for a manifest made in
    /// memory, and once a test helper has changed `manifest`'s media.
    manifest_file: Mutex<Option<PathBuf>>,
    /// `manifest`'s media index ([`MediaIndex`]: its file types and its live
    /// feeds), once it has been read: it is read once for the manifest this
    /// registry is pinned at, and forgotten only when a test helper changes
    /// that manifest's media. Locked after `manifest` and `manifest_file`.
    media_index: Mutex<Option<Arc<MediaIndex>>>,
    /// How many times `media_index` was read from the manifest: what a test
    /// counts to tell that the manifest's media are read once.
    #[cfg(test)]
    media_index_reads: AtomicUsize,
    /// What the proved `endsOn` answered for each graph node asked about,
    /// against `manifest`'s published media ([`PublishedEnds`]), once it has
    /// been read: kept beside the manifest file (`published_ends_of`), and
    /// forgotten only when a test helper changes that manifest's media.
    /// Locked after `manifest` and `manifest_file`.
    published_ends: Mutex<Option<PublishedEnds>>,
    reach: Arc<NetworkReach>,
    fetch_queue_tx: Option<mpsc::UnboundedSender<FetchKey>>,
    fetch_in_queue: Arc<Mutex<HashSet<FetchKey>>>,
    /// Why the background fetcher ended, once it has: a poisoned lock it
    /// met. Every later request for a background fetch is refused with it.
    fetcher_ended: Arc<OnceLock<FabricRegistryError>>,
    /// What the last failed fetch of each definition came to, until a fetch
    /// of it succeeds or the cache is cleared. A lookup that cannot wait on
    /// the network says this rather than "not fetched yet" when the registry
    /// already answered. A `NotFound` here is the registry's word that it
    /// does not hold the definition at the defver the manifest pins, which
    /// stands while the registry is pinned: it is not asked for again
    /// ([`held_absence`]).
    fetch_failures: FetchFailures,
    cache_revision_tx: watch::Sender<u64>,
}

/// The last failure of each definition's fetch: see `FabricRegistry::fetch_failures`.
type FetchFailures = Arc<Mutex<HashMap<FetchKey, FabricRegistryError>>>;

/// Whether a registry's objects may be fetched: the network policy it was
/// given ([`FabricRegistry::set_offline`]), and what its fetches have learnt
/// of its host. Once a fetch spends its tries with no answer, the host is
/// unreachable, and no fetch from it is tried or retried again
/// ([`crate::net_retry::Reachability`]).
#[derive(Debug)]
pub(crate) struct NetworkReach {
    host: String,
    offline: AtomicBool,
    reachability: crate::net_retry::Reachability,
}

impl NetworkReach {
    fn new(anchor: &str) -> Self {
        Self {
            host: host_of(anchor).to_string(),
            offline: AtomicBool::new(false),
            reachability: crate::net_retry::Reachability::new(),
        }
    }

    fn set_offline(&self, offline: bool) {
        self.offline.store(offline, Ordering::Relaxed);
    }

    fn is_offline(&self) -> bool {
        self.offline.load(Ordering::Relaxed)
    }

    /// What the fetch that found the host unreachable came to, once one has.
    fn unreachable(&self) -> Option<&str> {
        self.reachability.unreachable()
    }

    /// The refusal of a fetch of `what` when none may be made: under the
    /// offline policy (`offline` says it as the caller does), or once the
    /// host is unreachable. `None` when the fetch may be made.
    fn refusal(&self, offline: impl FnOnce() -> String, what: &str) -> Option<FabricRegistryError> {
        if self.is_offline() {
            return Some(FabricRegistryError::NetworkBlocked(offline()));
        }
        self.unreachable().map(|why| {
            FabricRegistryError::Unreachable(format!("{} cannot be reached, so {what} cannot be fetched: {why}", self.host))
        })
    }

    /// Why nothing more can be fetched, said for a person, when nothing can.
    fn why_not(&self) -> Option<String> {
        if self.is_offline() {
            Some("--offline was given".to_string())
        } else {
            self.unreachable().map(|_| format!("{} cannot be reached", self.host))
        }
    }
}

/// A registry's host, as a person names it: its anchor without the scheme or
/// a trailing slash.
fn host_of(anchor: &str) -> &str {
    anchor.trim_start_matches("https://").trim_start_matches("http://").trim_end_matches('/')
}

/// The `NotFound` a fetch of `key` came to, if it came to one. A published
/// definition version is immutable and the registry is pinned to one
/// manifest, so the registry's word that it does not hold a definition there
/// stands: the definition is not fetched again, in the foreground or in the
/// background, until the cache is cleared. Any other failure says nothing
/// about whether the registry holds it, and the next lookup asks again. A
/// poisoned lock is the error naming the fetch failures: what the registry
/// answered is not known, so it is neither assumed absent nor asked again.
fn held_absence(failures: &FetchFailures, key: &FetchKey) -> Result<Option<FabricRegistryError>, FabricRegistryError> {
    let failures = lock_cache(failures, "fetch failures")?;
    Ok(match failures.get(key) {
        Some(absent @ FabricRegistryError::NotFound(_)) => Some(absent.clone()),
        _ => None,
    })
}

/// What the last failed fetch of `key` came to, if it failed. A poisoned lock
/// is the error naming the fetch failures.
fn last_failure(failures: &FetchFailures, key: &FetchKey) -> Result<Option<FabricRegistryError>, FabricRegistryError> {
    Ok(lock_cache(failures, "fetch failures")?.get(key).cloned())
}

/// Keep what a fetch of `key` came to: a failure is remembered, and a success
/// forgets the failure before it. A poisoned lock is the error naming the
/// fetch failures.
fn note_fetch<T>(
    failures: &FetchFailures,
    key: FetchKey,
    result: &Result<T, FabricRegistryError>,
) -> Result<(), FabricRegistryError> {
    let mut failures = lock_cache(failures, "fetch failures")?;
    match result {
        Ok(_) => {
            failures.remove(&key);
        }
        Err(e) => {
            failures.insert(key, e.clone());
        }
    }
    Ok(())
}


/// Whether an error means "somebody else is using this right now".
///
/// A shared cache is cleared by several processes at once. One of them
/// removing a directory another is writing into is answered differently by
/// each platform — `ENOTEMPTY` or `EBUSY` — and neither says the clear failed.
fn is_busy(error: &std::io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc_enotempty) if libc_enotempty == ENOTEMPTY || libc_enotempty == EBUSY
    )
}

/// `ENOTEMPTY` is 39 on Linux and 66 on macOS; `EBUSY` is 16 on both. These
/// are raw OS numbers, so Windows needs its own: there 39 is "the disk is
/// full" and the race below went unrecognised — `ERROR_DIR_NOT_EMPTY` (145)
/// and `ERROR_SHARING_VIOLATION` (32, a peer holding an entry open to
/// refresh it) are the same two faces.
#[cfg(target_os = "macos")]
const ENOTEMPTY: i32 = 66;
#[cfg(all(unix, not(target_os = "macos")))]
const ENOTEMPTY: i32 = 39;
#[cfg(unix)]
const EBUSY: i32 = 16;
#[cfg(windows)]
const ENOTEMPTY: i32 = 145;
#[cfg(windows)]
const EBUSY: i32 = 32;

/// Whether a removal refused with "access denied" was a PEER deleting the
/// same entry.
///
/// Windows answers every open of a file that is being deleted — a second
/// delete included — with `ERROR_ACCESS_DENIED` until the deleting process's
/// last handle closes; Unix reports the same race as "not found". Access
/// denied is also what a genuine permission problem says, so the entry is
/// asked for afterwards: gone within a short bound means a peer took it,
/// still there means it really cannot be removed and that is reported.
fn deleted_by_a_peer(path: &Path, error: &std::io::Error) -> bool {
    if !cfg!(windows) || error.kind() != std::io::ErrorKind::PermissionDenied {
        return false;
    }
    for _ in 0..50 {
        if fs::symlink_metadata(path).is_err() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    false
}

/// Empty the cache folder of one manifest version, `version_dir`, and remove
/// the folders the layout before per-version folders kept beside it.
///
/// The cache is SHARED, and the processes that clear it run at the same time:
/// a test run starts eight cartridge builds within milliseconds of each other
/// and every one of them refreshes this folder. Removing the tree and putting
/// it back is not safe between peers — one process deleting an ancestor while
/// another is creating into it is how a build fails with `No such file or
/// directory` on a path it had just made.
///
/// So a kind's folder is never removed, only its contents, and every step
/// tolerates a peer having done the same thing first. The end state is the
/// same — an empty cache — and no peer is ever left with the tree missing
/// underneath it. The manifest, and any temporary file a killed writer left,
/// are removed from the version's folder, and so is any refresh folder of
/// that version a killed refresh left beside it ([`StagedRefresh`]); other
/// versions' folders and the stored charter are left as they are.
pub(crate) fn clear_cache_folder(version_dir: &Path) -> Result<(), FabricRegistryError> {
    for kind in cache::KIND_FOLDERS {
        let directory = version_dir.join(kind);
        fs::create_dir_all(&directory).map_err(|e| {
            FabricRegistryError::CacheError(format!(
                "Failed to create cache directory {}: {e}",
                directory.display()
            ))
        })?;
        remove_contents(&directory)?;
    }
    // What is left at the top of the version's folder: the manifest, and
    // temporary files. The kinds' folders themselves stay.
    let top = match fs::read_dir(version_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(FabricRegistryError::CacheError(format!(
                "Failed to read cache directory {}: {error}",
                version_dir.display()
            )))
        }
    };
    for entry in top.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            remove_shared(&path)?;
        }
    }
    if let Some(registry_dir) = version_dir.parent() {
        remove_legacy_folders(registry_dir)?;
        if let Some(version) = version_dir.file_name().and_then(|n| n.to_str()) {
            let prefix = refresh_prefix(version);
            for entry in read_cache_folder(registry_dir)? {
                if entry.file_name().to_string_lossy().starts_with(&prefix) {
                    remove_shared(&entry.path())?;
                }
            }
        }
    }
    Ok(())
}

/// Remove the folders the layout before per-version folders kept in the
/// registry's folder `registry_dir`.
fn remove_legacy_folders(registry_dir: &Path) -> Result<(), FabricRegistryError> {
    for legacy in cache::LEGACY_FOLDERS {
        let path = registry_dir.join(legacy);
        if path.is_dir() {
            remove_shared(&path)?;
        }
    }
    Ok(())
}

/// Remove everything in `directory`, which peers are clearing and filling at
/// the same time ([`remove_shared`]).
fn remove_contents(directory: &Path) -> Result<(), FabricRegistryError> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        // A peer removed it between the create and the read. It is empty by
        // any reading, which is what was wanted.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(FabricRegistryError::CacheError(format!(
                "Failed to read cache directory {}: {error}",
                directory.display()
            )))
        }
    };
    for entry in entries.flatten() {
        remove_shared(&entry.path())?;
    }
    Ok(())
}

/// Remove one file or folder of the shared cache, which a peer may be
/// removing or refilling at the same moment.
fn remove_shared(path: &Path) -> Result<(), FabricRegistryError> {
    let removed = if path.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    };
    match removed {
        Ok(()) => Ok(()),
        // Already gone: a peer clearing the same cache got there first, which
        // is the outcome either way.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        // Refilled underneath us. macOS reports this as `Directory not empty`
        // where Linux reports the missing path — two faces of the same race,
        // and neither is a failure of this clear: the entries now there were
        // put there by a peer that has just refreshed them, so they are
        // exactly what a refresh was for.
        Err(error) if is_busy(&error) => Ok(()),
        Err(error) if deleted_by_a_peer(path, &error) => Ok(()),
        Err(error) => Err(FabricRegistryError::CacheError(format!(
            "Failed to remove {}: {error}",
            path.display()
        ))),
    }
}

impl FabricRegistry {
    /// Create a new fabric registry pinned at the workspace-baked
    /// `capdag::FABRIC_MANIFEST_VERSION`. Standard entry point — engine
    /// code that doesn't specifically need a different version uses this.
    pub async fn new() -> Result<Self, FabricRegistryError> {
        Self::with_config_and_manifest_version(
            RegistryConfig::default(),
            crate::FABRIC_MANIFEST_VERSION,
        )
        .await
    }

    /// Create a new fabric registry with custom configuration, pinned at
    /// the workspace-baked manifest version.
    pub async fn with_config(config: RegistryConfig) -> Result<Self, FabricRegistryError> {
        Self::with_config_and_manifest_version(config, crate::FABRIC_MANIFEST_VERSION).await
    }

    /// Full constructor: custom config + explicit pinned manifest version.
    ///
    /// The registry's charter is resolved first — the one stored in the cache
    /// when it still verifies, else fetched from the anchor — and everything
    /// after it is read from the charter: the cache folder is its slug, and
    /// the manifest is fetched from its location. The constructor **blocks**
    /// on the network when either is not cached. A version below 1 names no
    /// manifest and is refused.
    pub async fn with_config_and_manifest_version(
        config: RegistryConfig,
        manifest_version: u32,
    ) -> Result<Self, FabricRegistryError> {
        check_pinnable(manifest_version)?;
        let client = registry_client()?;
        let capdag_cache = Self::capdag_cache_root()?;
        let charter = resolve_charter(
            &client,
            &capdag_cache,
            &config.anchor,
            config.bypass_cache,
            &crate::bifaci::trust::charter_trust(),
            mg_srel::unix_now(),
        )
        .await?;
        let cache_dir =
            cache::version_dir(&capdag_cache.join(&charter.charter.slug), manifest_version);
        Self::open_in(config, manifest_version, client, Arc::new(charter), cache_dir).await
    }

    /// Open the registry `charter` describes, pinned at `manifest_version`,
    /// keeping its cache in `cache_dir`: the folder of that manifest version,
    /// or the folder a refresh fetches into before it replaces that one
    /// ([`StagedRefresh`]).
    async fn open_in(
        config: RegistryConfig,
        manifest_version: u32,
        client: reqwest::Client,
        charter: Arc<VerifiedCharter>,
        cache_dir: PathBuf,
    ) -> Result<Self, FabricRegistryError> {
        let locations = FabricLocations::from_charter(&charter.charter)?;
        for kind in cache::KIND_FOLDERS {
            let d = cache_dir.join(kind);
            fs::create_dir_all(&d).map_err(|e| {
                FabricRegistryError::CacheError(format!(
                    "Failed to create cache directory {}: {}",
                    d.display(),
                    e
                ))
            })?;
        }

        // Bootstrap the manifest before loading on-disk caches so the cache
        // loaders hydrate the in-memory map with entries matching the
        // manifest's pinned defvers, never bytes from another snapshot.
        let reach = Arc::new(NetworkReach::new(&config.anchor));
        let manifest = load_or_fetch_manifest(
            &cache_dir,
            &client,
            &locations,
            manifest_version,
            config.bypass_cache,
            &reach,
        )
        .await?;

        // In bypass-cache mode we do NOT hydrate from disk: every cap/media/
        // alias body is fetched fresh on demand against the (just re-fetched)
        // manifest, so a mutable channel can never serve a stale body under a
        // reused defver. The fresh bytes still write through to the cache.
        let PinnedEntries {
            caps: mut cached_caps_map,
            media: mut cached_specs_map,
            aliases: mut cached_aliases_map,
            dims: mut cached_dims_map,
        } = if config.bypass_cache {
            PinnedEntries::default()
        } else {
            load_pinned_entries(&cache_dir, &manifest)?
        };
        retain_pinned(
            &manifest,
            &mut cached_caps_map,
            &mut cached_specs_map,
            &mut cached_aliases_map,
            &mut cached_dims_map,
        );

        let cached_caps = Arc::new(Mutex::new(cached_caps_map));
        let cached_media_defs = Arc::new(Mutex::new(cached_specs_map));
        let cached_aliases = Arc::new(Mutex::new(cached_aliases_map));
        let cached_dims = Arc::new(Mutex::new(cached_dims_map));
        let manifest_arc = Arc::new(Mutex::new(manifest));
        let fetch_in_queue = Arc::new(Mutex::new(HashSet::new()));
        let fetch_failures: FetchFailures = Arc::new(Mutex::new(HashMap::new()));
        let (cache_revision_tx, _) = watch::channel(0u64);

        let fetcher_ended: Arc<OnceLock<FabricRegistryError>> = Arc::new(OnceLock::new());
        let fetch_queue_tx = match tokio::runtime::Handle::try_current() {
            Ok(_) => {
                let (tx, rx) = mpsc::unbounded_channel::<FetchKey>();
                let fetcher = BackgroundFetcher {
                    client: client.clone(),
                    cache_dir: cache_dir.clone(),
                    cached_caps: Arc::clone(&cached_caps),
                    cached_media_defs: Arc::clone(&cached_media_defs),
                    cached_aliases: Arc::clone(&cached_aliases),
                    cached_dims: Arc::clone(&cached_dims),
                    manifest: Arc::clone(&manifest_arc),
                    manifest_version,
                    fetch_in_queue: Arc::clone(&fetch_in_queue),
                    fetch_failures: Arc::clone(&fetch_failures),
                    reach: Arc::clone(&reach),
                    locations: locations.clone(),
                    cache_revision_tx: cache_revision_tx.clone(),
                    ended: Arc::clone(&fetcher_ended),
                };
                tokio::spawn(fetcher.run(rx));
                Some(tx)
            }
            Err(_) => None,
        };

        let manifest_file = cache_dir.join(cache::MANIFEST_FILE);
        let registry = Self {
            client,
            cache_dir,
            cached_caps,
            cached_media_defs,
            cached_aliases,
            cached_dims,
            file_media: Arc::new(Mutex::new(None)),
            file_media_loading: Arc::new(tokio::sync::Mutex::new(())),
            config,
            charter,
            locations,
            manifest_version,
            manifest: manifest_arc,
            manifest_file: Mutex::new(Some(manifest_file)),
            media_index: Mutex::new(None),
            #[cfg(test)]
            media_index_reads: AtomicUsize::new(0),
            published_ends: Mutex::new(None),
            reach,
            fetch_queue_tx,
            fetch_in_queue,
            fetcher_ended,
            fetch_failures,
            cache_revision_tx,
        };

        // The identity cap is the protocol-mandatory categorical
        // identity morphism — every capset must contain it. Seed it
        // into the in-memory cap cache directly (no network round-trip,
        // no disk write) so it is always available even on a fresh
        // install with no prior cache.
        registry.ensure_identity_cap()?;

        Ok(registry)
    }

    /// Returns the manifest version this registry is pinned to.
    pub fn manifest_version(&self) -> u32 {
        self.manifest_version
    }

    pub fn config(&self) -> &RegistryConfig {
        &self.config
    }

    /// The verified charter of the registry this client reads.
    pub fn charter(&self) -> &VerifiedCharter {
        &self.charter
    }

    pub fn set_offline(&self, offline: bool) {
        self.reach.set_offline(offline);
    }

    /// What the fetch that found this registry's host unreachable came to,
    /// once one has: no fetch from it is made again by this registry. A
    /// fetch with no answer marks it once its tries run out.
    pub fn unreachable(&self) -> Option<String> {
        self.reach.unreachable().map(str::to_string)
    }

    /// The host this registry's objects are fetched from, as a person names
    /// it.
    pub fn host(&self) -> &str {
        &self.reach.host
    }

    pub fn subscribe_cache_revisions(&self) -> watch::Receiver<u64> {
        self.cache_revision_tx.subscribe()
    }

    /// The directory every registry's cache folder lives under:
    /// `<os cache>/capdag`. A registry's own folder is its charter's slug,
    /// so two registries never share one, whatever their URLs look like.
    fn capdag_cache_root() -> Result<PathBuf, FabricRegistryError> {
        let mut cache_dir = dirs::cache_dir().ok_or_else(|| {
            FabricRegistryError::CacheError("Could not determine cache directory".to_string())
        })?;
        cache_dir.push("capdag");
        Ok(cache_dir)
    }

    /// Seed the identity cap at the version the pinned manifest holds it at.
    /// The identity is a fabric cap like any other, so its version is the
    /// manifest's; a manifest that does not hold it is no capability set this
    /// library reads, and is refused.
    fn ensure_identity_cap(&self) -> Result<(), FabricRegistryError> {
        use crate::standard::caps::identity_cap;
        let mut identity = identity_cap();
        let normalized_urn = normalize_cap_urn(&identity.urn_string())?;
        let defver = {
            let m = lock_cache(&self.manifest, "manifest")?;
            m.caps.get(&normalized_urn).copied()
        };
        let Some(defver) = defver else {
            return Err(FabricRegistryError::ValidationError(format!(
                "manifest v{} does not hold the identity cap '{}', which every capability set includes",
                self.manifest_version, normalized_urn
            )));
        };
        identity.version = defver;
        let mut cached_caps = lock_cache(&self.cached_caps, "cap cache")?;
        cached_caps.entry(normalized_urn).or_insert(identity);
        Ok(())
    }

    // -------------------------------------------------------------------------
    // CAP API
    // -------------------------------------------------------------------------

    /// Get a cap from in-memory cache or fetch from registry. Atomic with
    /// respect to referenced media defs: a cap whose media-def footprint
    /// can't be fully fetched is not cached and the call returns `Err`.
    ///
    /// `urn` may be a cap URN (`cap:...`) or an **alias** (a contiguous
    /// token with no `:`). An alias is resolved first; because this is the
    /// typed cap boundary, an alias whose target is not a cap URN is a hard
    /// error (`ValidationError`) — we never silently return a media def
    /// where a cap was demanded.
    pub async fn get_cap(&self, urn: &str) -> Result<Cap, FabricRegistryError> {
        if crate::is_alias_token(urn) {
            let target = self
                .resolve_alias_typed(urn, Some(AliasTargetKind::Cap))
                .await?;
            return Box::pin(self.get_cap(&target)).await;
        }
        let normalized_urn = normalize_cap_urn(urn)?;
        let held = lock_cache(&self.cached_caps, "cap cache")?.get(&normalized_urn).cloned();
        if let Some(cap) = held {
            return Ok(cap);
        }
        let defver = self.cap_defver(&normalized_urn)?;
        fetch_one_cap_atomic(
            &self.fetch_failures,
            &self.client,
            &self.cache_dir,
            &self.cached_caps,
            &self.cached_media_defs,
            &self.cached_dims,
            &self.manifest,
            &self.reach,
            &self.locations,
            self.manifest_version,
            &self.cache_revision_tx,
            &normalized_urn,
            defver,
        )
        .await
    }

    /// Resolve a normalized cap URN to its defver under the pinned
    /// manifest. The URN must be in the manifest's `caps` map; if absent
    /// the caller has asked for a URN that is not part of the snapshot and
    /// we surface that as `NotFound`.
    fn cap_defver(&self, normalized_urn: &str) -> Result<u32, FabricRegistryError> {
        let m = lock_cache(&self.manifest, "manifest")?;
        m.caps.get(normalized_urn).copied().ok_or_else(|| {
            FabricRegistryError::NotFound(format!(
                "cap '{}' is not part of manifest v{}",
                normalized_urn, self.manifest_version
            ))
        })
    }

    /// Resolve a normalized media URN to its defver under the pinned
    /// manifest. Same rules as `cap_defver`.
    fn media_defver(&self, normalized_urn: &str) -> Result<u32, FabricRegistryError> {
        let m = lock_cache(&self.manifest, "manifest")?;
        m.media.get(normalized_urn).copied().ok_or_else(|| {
            FabricRegistryError::NotFound(format!(
                "media def '{}' is not part of manifest v{}",
                normalized_urn, self.manifest_version
            ))
        })
    }

    // -------------------------------------------------------------------------
    // ALIAS API
    // -------------------------------------------------------------------------

    /// Resolve a normalized alias name to its defver under the pinned
    /// manifest. The name must be in the manifest's `aliases` map.
    fn alias_defver(&self, normalized_name: &str) -> Result<u32, FabricRegistryError> {
        let m = lock_cache(&self.manifest, "manifest")?;
        m.aliases.get(normalized_name).copied().ok_or_else(|| {
            FabricRegistryError::NotFound(format!(
                "alias '{}' is not part of manifest v{}",
                normalized_name, self.manifest_version
            ))
        })
    }

    /// Resolve an alias name to the cap or media URN it points at, fetching
    /// the alias body if it is not already cached. The input is normalized
    /// per the alias name rules; a malformed name is a hard error.
    ///
    /// This is the **untyped** entry point: it returns whatever the alias
    /// targets (cap or media URN). Callers that demand a specific type use
    /// the typed boundaries (`get_cap` / `get_media_def`) or
    /// [`resolve_alias_typed`].
    pub async fn resolve_alias(&self, name: &str) -> Result<String, FabricRegistryError> {
        let alias = self.get_alias(name).await?;
        Ok(alias.target)
    }

    /// Resolve an alias and assert its target kind. If `expected` is
    /// `Some(kind)` and the resolved target is a different kind, fail hard
    /// — this is what makes a typed lookup ("give me a media") reject an
    /// alias that points at the other kind. `None` accepts either kind.
    pub async fn resolve_alias_typed(
        &self,
        name: &str,
        expected: Option<AliasTargetKind>,
    ) -> Result<String, FabricRegistryError> {
        let alias = self.get_alias(name).await?;
        let actual = classify_alias_target(&alias.target).ok_or_else(|| {
            FabricRegistryError::ValidationError(format!(
                "alias '{}' target '{}' is neither a cap nor a media URN",
                alias.name, alias.target
            ))
        })?;
        if let Some(expected_kind) = expected {
            if actual != expected_kind {
                return Err(FabricRegistryError::ValidationError(format!(
                    "alias '{}' resolves to a {} URN ('{}') but a {} was required here",
                    alias.name,
                    actual.as_str(),
                    alias.target,
                    expected_kind.as_str()
                )));
            }
        }
        Ok(alias.target)
    }

    /// Fetch the full `StoredAlias` for a name (cache-first, then network).
    pub async fn get_alias(&self, name: &str) -> Result<StoredAlias, FabricRegistryError> {
        let normalized = normalize_alias_name(name).map_err(|e| {
            FabricRegistryError::ValidationError(format!("invalid alias name: {}", e))
        })?;
        let held = lock_cache(&self.cached_aliases, "alias cache")?.get(&normalized).cloned();
        if let Some(alias) = held {
            return Ok(alias);
        }
        let defver = self.alias_defver(&normalized)?;
        fetch_one_alias(
            &self.fetch_failures,
            &self.client,
            &self.cache_dir,
            &self.cached_aliases,
            &self.reach,
            &self.locations,
            &self.cache_revision_tx,
            self.manifest_version,
            &normalized,
            defver,
        )
        .await
    }

    /// Synchronous, in-memory-only alias resolution, for synchronous call
    /// sites (the machine-notation resolver) after an async pre-warm.
    ///
    /// `Some(target)` when the alias is in memory. `None` when the registry
    /// has no alias by this name: the pinned manifest does not name it, or
    /// the name is not one an alias can have. An alias the manifest names
    /// that is not in memory is an error: what its last fetch came to (a
    /// refusal is reported as itself), or `Pending` when it has not been
    /// fetched — it exists, so it is never reported as undefined.
    pub fn resolve_alias_cached(&self, name: &str) -> Result<Option<String>, FabricRegistryError> {
        let Ok(normalized) = normalize_alias_name(name) else {
            return Ok(None);
        };
        let held = lock_cache(&self.cached_aliases, "alias cache")?.get(&normalized).map(|a| a.target.clone());
        if let Some(target) = held {
            return Ok(Some(target));
        }
        let defver = match self.alias_defver(&normalized) {
            Ok(defver) => defver,
            Err(FabricRegistryError::NotFound(_)) => return Ok(None),
            Err(e) => return Err(e),
        };
        let key = FetchKey::Alias {
            name: normalized.clone(),
            defver,
        };
        let last_failure = last_failure(&self.fetch_failures, &key)?;
        let (url, _) = alias_url_and_cache_path(&self.cache_dir, &self.locations, &normalized, defver);
        Err(last_failure.unwrap_or_else(|| {
            FabricRegistryError::Pending(format!(
                "alias '{normalized}' (defver {defver}) is named by manifest v{} and has not been fetched from {url}",
                self.manifest_version
            ))
        }))
    }

    /// Reverse lookup: the display alias for a `cap:`/`media:` URN, or `None`
    /// if no cached alias points at it. This is the canonical primitive every
    /// UI surface and notation generator uses to render an aliased name in
    /// place of a raw URN.
    ///
    /// The query URN is canonicalised through its own parser (cap vs media by
    /// prefix) before matching, because alias targets are stored canonically —
    /// a non-canonical query (different tag order, redundant whitespace) would
    /// otherwise miss. A URN that is neither a cap nor a media URN, or that
    /// fails to parse, returns `None` (it cannot have an alias). A poisoned
    /// alias cache is the error naming it.
    ///
    /// When multiple aliases target the same URN, the winner is the SHORTEST
    /// name, ties broken alphabetically (see [`select_display_alias`]). This is
    /// deterministic and stable across processes for a given alias set.
    pub fn display_alias_for_urn(&self, urn: &str) -> Result<Option<String>, FabricRegistryError> {
        // Canonicalise by kind. classify_alias_target keys off the prefix and
        // is the same classifier the alias publisher uses for targets, so a
        // query and a stored target canonicalise identically.
        let canonical = match classify_alias_target(urn) {
            Some(AliasTargetKind::Cap) => normalize_cap_urn(urn),
            Some(AliasTargetKind::Media) => normalize_media_urn(urn),
            None => return Ok(None),
        };
        let Ok(canonical) = canonical else {
            return Ok(None);
        };
        let guard = lock_cache(&self.cached_aliases, "alias cache")?;
        let names = guard
            .values()
            .filter(|a| a.target == canonical)
            .map(|a| a.name.as_str());
        Ok(select_display_alias(names).map(str::to_string))
    }

    /// All cached aliases whose target is a CAP URN, as `(name, cap_urn)`
    /// pairs. Used by the notation editor to offer registered cap aliases as
    /// wiring completions. Order is unspecified (the caller sorts/filters).
    /// Synchronous, cache-only — relies on the startup alias prefetch having
    /// warmed the cache. A poisoned alias cache is the error naming it.
    pub fn cached_cap_aliases(&self) -> Result<Vec<(String, String)>, FabricRegistryError> {
        Ok(lock_cache(&self.cached_aliases, "alias cache")?
            .values()
            .filter(|a| classify_alias_target(&a.target) == Some(AliasTargetKind::Cap))
            .map(|a| (a.name.clone(), a.target.clone()))
            .collect())
    }

    /// Every cached alias — of a cap or a media type — by name. Cache-only:
    /// after [`Self::prefetch_manifest_aliases`], every alias the manifest
    /// names that could be fetched.
    pub fn cached_aliases(&self) -> Result<Vec<StoredAlias>, FabricRegistryError> {
        let guard = lock_cache(&self.cached_aliases, "alias cache")?;
        let mut aliases: Vec<StoredAlias> = guard.values().cloned().collect();
        aliases.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(aliases)
    }

    /// Request that the background fetcher hydrate an alias into the cache.
    /// Non-blocking; the alias becomes available to `resolve_alias_cached`
    /// once the fetch completes. A malformed name or an alias the manifest
    /// does not name is a no-op (nothing is enqueued). A poisoned lock of the
    /// manifest, the fetch failures or the fetch queue is the error naming it.
    pub fn request_alias_cache_hydration(&self, name: &str) -> Result<(), FabricRegistryError> {
        let Ok(normalized) = normalize_alias_name(name) else {
            return Ok(());
        };
        let defver = match self.alias_defver(&normalized) {
            Ok(defver) => defver,
            Err(FabricRegistryError::NotFound(_)) => return Ok(()),
            Err(e) => return Err(e),
        };
        self.enqueue_for_background_fetch(FetchKey::Alias {
            name: normalized,
            defver,
        })
    }

    /// Look up an alias name's pinned defver under this registry's manifest
    /// without fetching the body. Public so external callers can pre-check
    /// alias membership.
    pub fn alias_defver_for(&self, name: &str) -> Result<u32, FabricRegistryError> {
        let normalized = normalize_alias_name(name).map_err(|e| {
            FabricRegistryError::ValidationError(format!("invalid alias name: {}", e))
        })?;
        self.alias_defver(&normalized)
    }

    /// Test-only: insert an alias directly into the in-memory cache, held and
    /// keyed under its normalized name, and register its defver in the manifest,
    /// bypassing the network. Mirrors [`add_aliases_to_cache`](Self::add_aliases_to_cache):
    /// an alias whose name is not a valid alias name is refused, naming it,
    /// and a poisoned manifest or alias cache lock is refused, naming it.
    pub fn insert_cached_alias_for_test(&self, alias: StoredAlias) -> Result<(), FabricRegistryError> {
        let name = normalize_alias_name(&alias.name)
            .map_err(|e| FabricRegistryError::ValidationError(format!("invalid alias name: {}", e)))?;
        let mut manifest = lock_cache(&self.manifest, "manifest")?;
        let mut cache = lock_cache(&self.cached_aliases, "alias cache")?;
        manifest.aliases.insert(name.clone(), alias.version);
        cache.insert(name.clone(), StoredAlias { name, ..alias });
        Ok(())
    }

    // -------------------------------------------------------------------------
    // DIM API
    // -------------------------------------------------------------------------

    /// Resolve a dim name to its defver under the pinned manifest. The name
    /// must be in the manifest's `dims` map.
    fn dim_defver(&self, name: &str) -> Result<u32, FabricRegistryError> {
        let m = lock_cache(&self.manifest, "manifest")?;
        m.dims.get(name).copied().ok_or_else(|| {
            FabricRegistryError::NotFound(format!(
                "dim '{}' is not part of manifest v{}",
                name, self.manifest_version
            ))
        })
    }

    /// Fetch a dim's definition — its title, documentation and values, each
    /// value with its own — by name (cache-first, then network), at the
    /// version the pinned manifest names.
    pub async fn get_dim(&self, name: &str) -> Result<StoredDim, FabricRegistryError> {
        if !is_dim_name(name) {
            return Err(FabricRegistryError::ValidationError(format!(
                "'{}' is not a dim name",
                name
            )));
        }
        if let Some(dim) = self.get_cached_dim(name)? {
            return Ok(dim);
        }
        let defver = self.dim_defver(name)?;
        fetch_one_dim(
            &self.fetch_failures,
            &self.client,
            &self.cache_dir,
            &self.cached_dims,
            &self.reach,
            &self.locations,
            &self.cache_revision_tx,
            self.manifest_version,
            name,
            defver,
        )
        .await
    }

    /// Synchronous, in-memory-only dim lookup. Every dim a cached cap or
    /// media def names is cached with it, so a reader holding a definition
    /// from this registry finds its dims here. A poisoned dim cache is the
    /// error naming it.
    pub fn get_cached_dim(&self, name: &str) -> Result<Option<StoredDim>, FabricRegistryError> {
        Ok(lock_cache(&self.cached_dims, "dim cache")?.get(name).cloned())
    }

    /// Synchronous dim lookup that warms the cache: the dim, or why it is not
    /// at hand, as `get_cached_cap` says.
    pub fn get_dim_synchronously(&self, name: &str) -> Result<StoredDim, FabricRegistryError> {
        if !is_dim_name(name) {
            return Err(FabricRegistryError::ValidationError(format!(
                "'{}' is not a dim name",
                name
            )));
        }
        if let Some(dim) = self.get_cached_dim(name)? {
            return Ok(dim);
        }
        let defver = self.dim_defver(name)?;
        let key = FetchKey::Dim {
            name: name.to_string(),
            defver,
        };
        let (url, _) = dim_url_and_cache_path(&self.cache_dir, &self.locations, name, defver);
        self.fetch_synchronously(key, url, format!("dim '{name}' (defver {defver})"), || {
            fetch_one_dim(
                &self.fetch_failures,
                &self.client,
                &self.cache_dir,
                &self.cached_dims,
                &self.reach,
                &self.locations,
                &self.cache_revision_tx,
                self.manifest_version,
                name,
                defver,
            )
        })
    }

    /// The dim whose values contribute a tag with key `key`, or `None` when no
    /// dim of the pinned manifest publishes one. Every dim the manifest names
    /// is read for it, through `get_dim_synchronously`: one that cannot be had is the
    /// answer's error, and so are two dims publishing the same key, since the
    /// key then belongs to neither.
    pub fn dim_publishing_tag(&self, key: &str) -> Result<Option<StoredDim>, FabricRegistryError> {
        let mut names: Vec<String> = lock_cache(&self.manifest, "manifest")?
            .dims
            .keys()
            .cloned()
            .collect();
        names.sort();
        let mut publishing: Option<StoredDim> = None;
        for name in names {
            let dim = self.get_dim_synchronously(&name)?;
            if !dim.values.iter().any(|value| value.tags.iter().any(|tag| tag.key == key)) {
                continue;
            }
            if let Some(first) = &publishing {
                return Err(FabricRegistryError::ValidationError(format!(
                    "tag key '{}' is published by dims '{}' and '{}' of manifest v{}",
                    key, first.name, dim.name, self.manifest_version
                )));
            }
            publishing = Some(dim);
        }
        Ok(publishing)
    }

    /// Look up a dim name's pinned defver under this registry's manifest
    /// without fetching the body.
    pub fn dim_defver_for(&self, name: &str) -> Result<u32, FabricRegistryError> {
        self.dim_defver(name)
    }

    /// Test-only: poison the alias cache's lock, as a thread that panics
    /// while holding it does.
    #[cfg(test)]
    pub(crate) fn poison_alias_cache_for_test(&self) {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _held = self.cached_aliases.lock().unwrap();
            panic!("poisoning the alias cache");
        }));
        assert!(self.cached_aliases.is_poisoned());
    }

    /// Test-only: name a media def in the pinned manifest at `defver` without
    /// caching it, so a lookup of it goes to the registry.
    #[cfg(test)]
    pub(crate) fn pin_media_def_for_test(&self, urn: &str, defver: u32) {
        let normalized = normalize_media_urn(urn).expect("a test media URN parses");
        let mut manifest = self.manifest.lock().unwrap();
        let mut file = self.manifest_file.lock().unwrap();
        manifest.media.insert(normalized, defver);
        self.manifest_media_changed(&mut file).expect("the media index locks are not poisoned");
    }

    /// Test-only: name a dim in the pinned manifest at `defver` without
    /// caching it, so a lookup of it goes to the registry.
    #[cfg(test)]
    pub(crate) fn pin_dim_for_test(&self, name: &str, defver: u32) {
        self.manifest.lock().unwrap().dims.insert(name.to_string(), defver);
        // The manifest is no longer the file it was read from.
        if let Ok(mut file) = self.manifest_file.lock() {
            *file = None;
        }
    }

    /// Test-only: insert a dim directly into the in-memory cache and register
    /// its defver in the manifest, bypassing the network. Mirrors
    /// `insert_cached_alias_for_test`: a dim whose name is not a dim name is
    /// refused, naming it, and a poisoned manifest or dim cache lock is
    /// refused, naming it.
    pub fn insert_cached_dim_for_test(&self, dim: StoredDim) -> Result<(), FabricRegistryError> {
        if !is_dim_name(&dim.name) {
            return Err(FabricRegistryError::ValidationError(format!(
                "invalid dim name '{}': a dim name is a lowercase letter followed by lowercase letters, digits and '-'",
                dim.name
            )));
        }
        let mut manifest = lock_cache(&self.manifest, "manifest")?;
        let mut cache = lock_cache(&self.cached_dims, "dim cache")?;
        manifest.dims.insert(dim.name.clone(), dim.version);
        cache.insert(dim.name.clone(), dim);
        drop(cache);
        drop(manifest);
        publish_cache_revision(&self.cache_revision_tx);
        Ok(())
    }

    /// Get multiple caps at once - fails if any cap is not available.
    pub async fn get_caps(&self, urns: &[&str]) -> Result<Vec<Cap>, FabricRegistryError> {
        let mut caps = Vec::new();
        for urn in urns {
            caps.push(self.get_cap(urn).await?);
        }
        Ok(caps)
    }

    /// Fetch, and keep in this manifest version's cache, everything a command
    /// asks of the fabric as a whole that is not cached: every cap the pinned
    /// manifest names (each with the media definitions and dims it names), its
    /// file types and live feeds ([`MediaIndex`]), its aliases and its dims.
    /// Every later question of the whole fabric — what the fabric's caps are,
    /// what a file's extension names, which live feeds there are, what an
    /// alias resolves to — is then answered from the cache, in this process
    /// and in every later one reading it, with no network. The manifest's
    /// other media definitions, which only a cap names, came with their caps;
    /// the rest of them are fetched when asked for. Answers how many
    /// definitions were not cached: none once the cache is whole.
    ///
    /// When a fetch finds the registry's host unreachable, the fetches stop
    /// at once and the error is [`FabricRegistryError::Unreachable`], saying
    /// what the failed fetch came to; what was fetched before is kept. A
    /// registry that answered but did not give every definition is
    /// [`FabricRegistryError::Incomplete`], naming each and why. Under the
    /// offline policy nothing can be fetched, and that is the error.
    pub async fn cache_for_offline(&self) -> Result<usize, FabricRegistryError> {
        if self.reach.is_offline() {
            return Err(FabricRegistryError::NetworkBlocked(format!(
                "offline: the definitions of manifest v{} that are not cached cannot be fetched",
                self.manifest_version
            )));
        }
        let index = self.media_index()?;
        let (caps, media, aliases, dims) = {
            let manifest = lock_cache(&self.manifest, "manifest")?;
            let not_in = |names: Vec<(String, u32)>, held: Vec<String>| -> Vec<(String, u32)> {
                let held: HashSet<String> = held.into_iter().collect();
                let mut missing: Vec<(String, u32)> = names.into_iter().filter(|(name, _)| !held.contains(name)).collect();
                missing.sort();
                missing
            };
            let listed = |names: &HashMap<String, u32>| -> Vec<(String, u32)> {
                names.iter().map(|(name, defver)| (name.clone(), *defver)).collect()
            };
            let caps =
                not_in(listed(&manifest.caps), lock_cache(&self.cached_caps, "cap cache")?.keys().cloned().collect());
            let media = not_in(
                index.file_types.iter().chain(index.live_feeds.iter()).cloned().collect(),
                lock_cache(&self.cached_media_defs, "media cache")?.keys().cloned().collect(),
            );
            let aliases = not_in(
                listed(&manifest.aliases),
                lock_cache(&self.cached_aliases, "alias cache")?.keys().cloned().collect(),
            );
            let dims =
                not_in(listed(&manifest.dims), lock_cache(&self.cached_dims, "dim cache")?.keys().cloned().collect());
            (caps, media, aliases, dims)
        };
        let wanted = caps.len() + media.len() + aliases.len() + dims.len();
        if wanted == 0 {
            return Ok(0);
        }
        tracing::info!(
            caps = caps.len(),
            media = media.len(),
            aliases = aliases.len(),
            dims = dims.len(),
            manifest_version = self.manifest_version,
            "caching what commands read of the whole fabric"
        );
        // Caps first: each brings the media definitions and dims it names, so
        // the lists after it are mostly cached by the time they are reached.
        let mut failures = self.fetch_manifest_caps().await?;
        let mut set: tokio::task::JoinSet<(String, Result<(), FabricRegistryError>)> = tokio::task::JoinSet::new();
        let mut queue: std::collections::VecDeque<FetchKey> = std::collections::VecDeque::new();
        queue.extend(media.into_iter().map(|(urn, defver)| FetchKey::Media { urn, defver }));
        queue.extend(aliases.into_iter().map(|(name, defver)| FetchKey::Alias { name, defver }));
        queue.extend(dims.into_iter().map(|(name, defver)| FetchKey::Dim { name, defver }));
        for _ in 0..CAP_FETCHES_AT_ONCE {
            self.spawn_next_definition_fetch(&mut set, &mut queue)?;
        }
        while let Some(joined) = set.join_next().await {
            match joined {
                Ok((_, Ok(()))) => {}
                Ok((_, Err(poisoned @ FabricRegistryError::LockPoisoned(_)))) => return Err(poisoned),
                Ok((name, Err(e))) => failures.push((name, e)),
                Err(e) => failures.push((
                    "a definition fetch".to_string(),
                    FabricRegistryError::CacheError(format!("the fetch did not finish: {e}")),
                )),
            }
            self.spawn_next_definition_fetch(&mut set, &mut queue)?;
        }
        if let Some(why) = self.reach.unreachable() {
            return Err(FabricRegistryError::Unreachable(format!(
                "{} cannot be reached: {why}",
                self.reach.host
            )));
        }
        if !failures.is_empty() {
            let mut named: Vec<String> = failures.iter().map(|(name, error)| format!("{name}: {error}")).collect();
            named.sort();
            return Err(FabricRegistryError::Incomplete(format!(
                "{} of the {wanted} definitions of manifest v{} that were to be cached could not be fetched: {}",
                named.len(),
                self.manifest_version,
                named.join("; ")
            )));
        }
        Ok(wanted)
    }

    /// Spawn the fetch of the next definition of `queue` that is not cached:
    /// a cap fetched before it may have brought it. Nothing is spawned when
    /// every one left is cached.
    fn spawn_next_definition_fetch(
        &self,
        set: &mut tokio::task::JoinSet<(String, Result<(), FabricRegistryError>)>,
        queue: &mut std::collections::VecDeque<FetchKey>,
    ) -> Result<(), FabricRegistryError> {
        while let Some(key) = queue.pop_front() {
            let cached = match &key {
                FetchKey::Media { urn, .. } => lock_cache(&self.cached_media_defs, "media cache")?.contains_key(urn),
                FetchKey::Alias { name, .. } => lock_cache(&self.cached_aliases, "alias cache")?.contains_key(name),
                FetchKey::Dim { name, .. } => lock_cache(&self.cached_dims, "dim cache")?.contains_key(name),
                FetchKey::Cap { urn, .. } => lock_cache(&self.cached_caps, "cap cache")?.contains_key(urn),
            };
            if !cached {
                self.spawn_definition_fetch(set, key);
                return Ok(());
            }
        }
        Ok(())
    }

    /// Spawn the fetch of one media definition, alias or dim onto `set`,
    /// through the fetcher a lookup of it uses, which caches it. A cap is
    /// fetched by [`Self::spawn_cap_warm`].
    fn spawn_definition_fetch(
        &self,
        set: &mut tokio::task::JoinSet<(String, Result<(), FabricRegistryError>)>,
        key: FetchKey,
    ) {
        let fetch_failures = Arc::clone(&self.fetch_failures);
        let client = self.client.clone();
        let cache_dir = self.cache_dir.clone();
        let cached_media_defs = Arc::clone(&self.cached_media_defs);
        let cached_aliases = Arc::clone(&self.cached_aliases);
        let cached_dims = Arc::clone(&self.cached_dims);
        let manifest = Arc::clone(&self.manifest);
        let manifest_version = self.manifest_version;
        let reach = Arc::clone(&self.reach);
        let locations = self.locations.clone();
        let cache_revision_tx = self.cache_revision_tx.clone();
        set.spawn(async move {
            match key {
                FetchKey::Media { urn, defver } => {
                    let result = fetch_one_media_def(
                        &fetch_failures,
                        &client,
                        &cache_dir,
                        &cached_media_defs,
                        &cached_dims,
                        &manifest,
                        manifest_version,
                        &reach,
                        &locations,
                        &cache_revision_tx,
                        &urn,
                        defver,
                    )
                    .await;
                    (urn, result.map(|_| ()))
                }
                FetchKey::Alias { name, defver } => {
                    let result = fetch_one_alias(
                        &fetch_failures,
                        &client,
                        &cache_dir,
                        &cached_aliases,
                        &reach,
                        &locations,
                        &cache_revision_tx,
                        manifest_version,
                        &name,
                        defver,
                    )
                    .await;
                    (name, result.map(|_| ()))
                }
                FetchKey::Dim { name, defver } => {
                    let result = fetch_one_dim(
                        &fetch_failures,
                        &client,
                        &cache_dir,
                        &cached_dims,
                        &reach,
                        &locations,
                        &cache_revision_tx,
                        manifest_version,
                        &name,
                        defver,
                    )
                    .await;
                    (name, result.map(|_| ()))
                }
                FetchKey::Cap { urn, .. } => (
                    urn,
                    Err(FabricRegistryError::CacheError(
                        "a cap is fetched with the media and dims it names, not here".to_string(),
                    )),
                ),
            }
        });
    }

    /// Warm the in-memory cap cache for every cap in the pinned manifest
    /// that is not already cached, fetching concurrently.
    ///
    /// The manifest IS the authoritative list of cap definitions the
    /// snapshot contains, so this is the complete set of caps any attached
    /// cartridge could legitimately advertise. Running this once during
    /// engine startup — before cartridges attach and the first
    /// `LiveCapFab` pass runs — means the synchronous `is_equivalent`
    /// lookup in `LiveCapFab` finds every cap already resident, instead of
    /// dropping it (with a warning) and deferring to the background
    /// fetcher. On a fresh install or after a manifest bump this collapses
    /// thousands of "no equivalent in the registry yet" warnings and the
    /// staggered graph rebuilds that follow into one upfront warm-up.
    ///
    /// This is a warm-up for a host that rebuilds its graph whenever a cap
    /// lands: a cap that cannot be fetched is logged and left to the
    /// on-demand background fetcher, which retries it. A caller that needs
    /// every cap of the fabric now, and must not go on without one, asks
    /// [`manifest_caps`](Self::manifest_caps) instead. A poisoned lock of the
    /// registry is not a cap that could not be fetched: it ends the warm-up,
    /// and is the error naming it.
    pub async fn prefetch_manifest_caps(&self) -> Result<(), FabricRegistryError> {
        let failures = self.fetch_manifest_caps().await?;
        for (urn, error) in &failures {
            tracing::warn!(
                cap_urn = %urn,
                error = %error,
                "[prefetch] failed to warm cap; on-demand background fetch will retry later"
            );
        }
        Ok(())
    }

    /// Every media URN the pinned manifest publishes a definition for, in no
    /// particular order. Nothing is fetched: the definitions themselves
    /// are had with [`get_media_def`](Self::get_media_def).
    pub fn manifest_media_urns(&self) -> Result<Vec<crate::MediaUrn>, FabricRegistryError> {
        let manifest = lock_cache(&self.manifest, "manifest")?;
        manifest
            .media
            .keys()
            .map(|urn| {
                crate::MediaUrn::from_string(urn).map_err(|e| {
                    FabricRegistryError::ParseError(format!(
                        "the manifest publishes media '{}', which is not a media URN: {}",
                        urn, e
                    ))
                })
            })
            .collect()
    }

    /// Every cap the pinned manifest names — the whole capability graph of
    /// the fabric — in URN order.
    ///
    /// The caps not in memory yet are fetched, [`CAP_FETCHES_AT_ONCE`] at a
    /// time, each with the media definitions and dims it names, and kept in
    /// this manifest version's cache; a later call, and a later command
    /// reading the same cache, fetches nothing. What it answers never
    /// depends on what earlier commands happened to fetch.
    ///
    /// A cap that cannot be had fails the call, naming each one and why (a
    /// refused or unanswered fetch, a definition the registry does not hold,
    /// a fetch blocked offline): an answer from part of the fabric's caps
    /// would be a wrong answer. A poisoned lock of the registry is the error
    /// naming it.
    pub async fn manifest_caps(&self) -> Result<Vec<Cap>, FabricRegistryError> {
        let mut failures = self.fetch_manifest_caps().await?;
        let named: Vec<String> = {
            let manifest = lock_cache(&self.manifest, "manifest")?;
            manifest.caps.keys().cloned().collect()
        };
        let mut caps: Vec<Cap> = Vec::with_capacity(named.len());
        {
            let cached = lock_cache(&self.cached_caps, "cap cache")?;
            for urn in &named {
                match cached.get(urn) {
                    Some(cap) => caps.push(cap.clone()),
                    None if failures.iter().any(|(failed, _)| failed == urn) => {}
                    None => failures.push((
                        urn.clone(),
                        FabricRegistryError::CacheError(
                            "it was fetched and is not in the cap cache".to_string(),
                        ),
                    )),
                }
            }
        }
        if !failures.is_empty() {
            if let Some(why) = self.reach.why_not() {
                return Err(FabricRegistryError::NotCached(format!(
                    "the fabric's capabilities are not all cached on this machine ({} of the {} of \
                     manifest v{} are not), and {why}",
                    failures.len(),
                    named.len(),
                    self.manifest_version
                )));
            }
            let mut named_failures: Vec<String> =
                failures.iter().map(|(urn, error)| format!("{urn}: {error}")).collect();
            named_failures.sort();
            return Err(FabricRegistryError::Caps(format!(
                "{} of the {} caps of manifest v{} could not be loaded, so the fabric's \
                 capabilities are not all known: {}",
                named_failures.len(),
                named.len(),
                self.manifest_version,
                named_failures.join("; ")
            )));
        }
        caps.sort_by_key(|cap| cap.urn.to_string());
        Ok(caps)
    }

    /// Fetch every cap the pinned manifest names that is not in memory,
    /// [`CAP_FETCHES_AT_ONCE`] at a time, through the atomic fetcher `get_cap`
    /// uses (a cap is cached with the media definitions and dims it names, or
    /// not at all). Answers each cap that could not be had, with why. A
    /// poisoned lock, met by this or by any fetch, is the error naming it, and
    /// the fetches still running are dropped.
    async fn fetch_manifest_caps(&self) -> Result<Vec<(String, FabricRegistryError)>, FabricRegistryError> {
        // Snapshot the manifest URNs and the already-cached set under their
        // locks, then release before doing any network work.
        let to_fetch: Vec<String> = {
            let manifest = lock_cache(&self.manifest, "manifest")?;
            let cached = lock_cache(&self.cached_caps, "cap cache")?;
            manifest.caps.keys().filter(|urn| !cached.contains_key(*urn)).cloned().collect()
        };
        if to_fetch.is_empty() {
            return Ok(Vec::new());
        }
        tracing::info!(
            count = to_fetch.len(),
            manifest_version = self.manifest_version,
            "fetching the manifest's caps that are not cached"
        );

        let mut failures: Vec<(String, FabricRegistryError)> = Vec::new();
        let mut set: tokio::task::JoinSet<(String, Result<Cap, FabricRegistryError>)> =
            tokio::task::JoinSet::new();
        let mut iter = to_fetch.into_iter();
        // Prime up to CAP_FETCHES_AT_ONCE tasks, then refill one-for-one as
        // each completes, so at most that many fetches are ever in flight.
        for _ in 0..CAP_FETCHES_AT_ONCE {
            if let Some(urn) = iter.next() {
                self.spawn_cap_warm(&mut set, urn);
            }
        }
        while let Some(joined) = set.join_next().await {
            match joined {
                Ok((_, Ok(_))) => {}
                Ok((_, Err(poisoned @ FabricRegistryError::LockPoisoned(_)))) => return Err(poisoned),
                Ok((urn, Err(e))) => failures.push((urn, e)),
                Err(e) => failures.push((
                    "a cap fetch".to_string(),
                    FabricRegistryError::CacheError(format!("the fetch did not finish: {e}")),
                )),
            }
            if let Some(urn) = iter.next() {
                self.spawn_cap_warm(&mut set, urn);
            }
        }
        Ok(failures)
    }

    /// The name of every alias the pinned manifest lists, and of every alias
    /// the cache holds: what a name can be checked against for a typo without
    /// fetching a definition. Sorted, each once.
    pub fn alias_names(&self) -> Result<Vec<String>, FabricRegistryError> {
        let manifest = lock_cache(&self.manifest, "manifest")?;
        let cached = lock_cache(&self.cached_aliases, "alias cache")?;
        let mut names: Vec<String> = manifest.aliases.keys().chain(cached.keys()).cloned().collect();
        names.sort();
        names.dedup();
        Ok(names)
    }

    /// Warm the alias cache from the pinned manifest so the SYNCHRONOUS
    /// alias resolver (`resolve_alias_cached`, used by the machine-notation
    /// parser) finds every registered alias without a per-lookup network
    /// round-trip. Without this, the first parse of a machine that references
    /// a cap-position alias (e.g. `identity`) reports a spurious
    /// "undefined alias" because the cache hasn't been hydrated yet.
    ///
    /// Mirrors `prefetch_manifest_caps`: it fetches every manifest alias the
    /// in-memory cache is missing. `get_alias` caches on success, so this is
    /// the alias analogue of the cap warm-up. Failures are logged and left for
    /// the on-demand background fetcher to retry — a single unreachable alias
    /// must not abort startup. A poisoned lock of the registry is not an
    /// alias that could not be fetched: it ends the warm-up, and is the error
    /// naming it.
    pub async fn prefetch_manifest_aliases(&self) -> Result<(), FabricRegistryError> {
        let to_fetch: Vec<String> = {
            let manifest = lock_cache(&self.manifest, "manifest")?;
            let cached = lock_cache(&self.cached_aliases, "alias cache")?;
            manifest.aliases.keys().filter(|name| !cached.contains_key(*name)).cloned().collect()
        };

        if to_fetch.is_empty() {
            return Ok(());
        }

        let total = to_fetch.len();
        tracing::info!(
            count = total,
            manifest_version = self.manifest_version,
            "[prefetch] warming alias cache from manifest"
        );

        // Bounded concurrency, same shape as the cap warm above. A SERIAL
        // loop here was a real startup failure: with a COLD disk cache
        // (fresh workdir, cleared cache, bumped manifest) every alias is a
        // network round-trip, and ~280 sequential GETs can exceed the
        // app-side 30s port deadline — the engine never opens gRPC because
        // this warm runs before the server starts, and the splash dies with
        // "did not reach its configuring state". Intermittent by nature:
        // network jitter decides which side of the deadline a cold start
        // lands on. Warm in parallel; per-alias failures stay soft (the
        // on-demand background fetcher retries later).
        const MAX_IN_FLIGHT: usize = 16;
        let mut warmed = 0usize;
        let mut failed = 0usize;
        let mut set: tokio::task::JoinSet<(String, Result<StoredAlias, FabricRegistryError>)> =
            tokio::task::JoinSet::new();
        let mut iter = to_fetch.into_iter();
        for _ in 0..MAX_IN_FLIGHT {
            if let Some(name) = iter.next() {
                self.spawn_alias_warm(&mut set, name);
            }
        }
        while let Some(joined) = set.join_next().await {
            match joined {
                Ok((_, Ok(_))) => warmed += 1,
                Ok((_, Err(poisoned @ FabricRegistryError::LockPoisoned(_)))) => return Err(poisoned),
                Ok((name, Err(e))) => {
                    failed += 1;
                    tracing::warn!(
                        alias = %name,
                        error = %e,
                        "[prefetch] failed to warm alias; on-demand background fetch will retry later"
                    );
                }
                Err(e) => {
                    failed += 1;
                    tracing::warn!(error = %e, "[prefetch] alias warm task panicked");
                }
            }
            if let Some(name) = iter.next() {
                self.spawn_alias_warm(&mut set, name);
            }
        }

        tracing::info!(
            warmed,
            failed,
            total,
            "[prefetch] alias cache warm-up complete"
        );
        Ok(())
    }

    /// Spawn a single alias warm-up task onto `set`, cloning the `Arc`
    /// handles the atomic fetcher needs so it can run independently of
    /// `&self` — the alias twin of `spawn_cap_warm`.
    fn spawn_alias_warm(
        &self,
        set: &mut tokio::task::JoinSet<(String, Result<StoredAlias, FabricRegistryError>)>,
        name: String,
    ) {
        let client = self.client.clone();
        let cache_dir = self.cache_dir.clone();
        let cached_aliases = Arc::clone(&self.cached_aliases);
        let reach = Arc::clone(&self.reach);
        let locations = self.locations.clone();
        let cache_revision_tx = self.cache_revision_tx.clone();
        let manifest_version = self.manifest_version;
        let fetch_failures = Arc::clone(&self.fetch_failures);
        // Resolve the defver under the manifest lock BEFORE spawning — the
        // task then owns everything it needs.
        let normalized = match normalize_alias_name(&name) {
            Ok(n) => n,
            Err(e) => {
                set.spawn(async move {
                    (
                        name,
                        Err(FabricRegistryError::ValidationError(format!(
                            "invalid alias name: {}",
                            e
                        ))),
                    )
                });
                return;
            }
        };
        let defver = match self.alias_defver(&normalized) {
            Ok(d) => d,
            Err(e) => {
                set.spawn(async move { (name, Err(e)) });
                return;
            }
        };
        set.spawn(async move {
            let result = fetch_one_alias(
                &fetch_failures,
                &client,
                &cache_dir,
                &cached_aliases,
                &reach,
                &locations,
                &cache_revision_tx,
                manifest_version,
                &normalized,
                defver,
            )
            .await;
            (name, result)
        });
    }

    /// Spawn a single cap warm-up task onto `set`, cloning the `Arc` handles
    /// the atomic fetcher needs so it can run independently of `&self`.
    fn spawn_cap_warm(
        &self,
        set: &mut tokio::task::JoinSet<(String, Result<Cap, FabricRegistryError>)>,
        urn: String,
    ) {
        let client = self.client.clone();
        let cache_dir = self.cache_dir.clone();
        let cached_caps = Arc::clone(&self.cached_caps);
        let cached_media_defs = Arc::clone(&self.cached_media_defs);
        let cached_dims = Arc::clone(&self.cached_dims);
        let manifest = Arc::clone(&self.manifest);
        let reach = Arc::clone(&self.reach);
        let locations = self.locations.clone();
        let manifest_version = self.manifest_version;
        let cache_revision_tx = self.cache_revision_tx.clone();
        let fetch_failures = Arc::clone(&self.fetch_failures);
        set.spawn(async move {
            let normalized_urn = match normalize_cap_urn(&urn) {
                Ok(n) => n,
                Err(e) => return (urn, Err(e)),
            };
            let held = match lock_cache(&manifest, "manifest") {
                Ok(m) => m.caps.get(&normalized_urn).copied(),
                Err(poisoned) => return (urn, Err(poisoned)),
            };
            let defver = match held {
                Some(d) => d,
                None => {
                    return (
                        urn,
                        Err(FabricRegistryError::NotFound(format!(
                            "cap '{}' is not part of manifest v{}",
                            normalized_urn, manifest_version
                        ))),
                    )
                }
            };
            let result = fetch_one_cap_atomic(
                &fetch_failures,
                &client,
                &cache_dir,
                &cached_caps,
                &cached_media_defs,
                &cached_dims,
                &manifest,
                &reach,
                &locations,
                manifest_version,
                &cache_revision_tx,
                &normalized_urn,
                defver,
            )
            .await;
            (urn, result)
        });
    }

    /// The caps in memory now: what this process has fetched or read from
    /// the cache so far, which is not the fabric's caps. A question about
    /// every cap of the fabric asks [`manifest_caps`](Self::manifest_caps).
    pub async fn get_cached_caps(&self) -> Result<Vec<Cap>, FabricRegistryError> {
        let cached_caps = lock_cache(&self.cached_caps, "cap cache")?;
        Ok(cached_caps.values().cloned().collect())
    }

    /// Synchronous cap lookup that warms its own cache. See module docs.
    ///
    /// The cap, or why it is not at hand: `NotFound` when the registry's
    /// answer is that it has no such cap (the pinned manifest does not name
    /// it, or the registry answered 404); `FetchFailed` when a fetch was
    /// refused or got no answer — the registry's status, or the synchronous
    /// deadline running out, with the URL and the manifest version;
    /// `Pending` when the fetch has been handed to the background fetcher
    /// and nothing has failed yet; and the URN's own error when it does not
    /// parse.
    pub fn get_cached_cap(&self, urn: &str) -> Result<Cap, FabricRegistryError> {
        let normalized_urn = normalize_cap_urn(urn)?;
        let held = lock_cache(&self.cached_caps, "cap cache")?.get(&normalized_urn).cloned();
        if let Some(cap) = held {
            return Ok(cap);
        }
        let defver = self.cap_defver(&normalized_urn)?;
        let key = FetchKey::Cap {
            urn: normalized_urn.clone(),
            defver,
        };
        let (url, _) = cap_url_and_cache_path(&self.cache_dir, &self.locations, &normalized_urn, defver);
        self.fetch_synchronously(key, url, format!("cap '{normalized_urn}' (defver {defver})"), || {
            fetch_one_cap_atomic(
                &self.fetch_failures,
                &self.client,
                &self.cache_dir,
                &self.cached_caps,
                &self.cached_media_defs,
                &self.cached_dims,
                &self.manifest,
                &self.reach,
                &self.locations,
                self.manifest_version,
                &self.cache_revision_tx,
                &normalized_urn,
                defver,
            )
        })
    }

    /// The synchronous half of `get_cached_cap` and `get_cached_media_def`,
    /// for a definition the manifest names and memory does not hold.
    ///
    /// On a multi-threaded runtime the fetch is made here, bounded by
    /// `SYNC_FETCH_DEADLINE`: its result is returned as it is, and a fetch
    /// that runs out of time is a `FetchFailed` saying so (and goes on in the
    /// background). Where the fetch cannot be waited on — no runtime, or a
    /// current-thread one — it is handed to the background fetcher, and what
    /// the last fetch of it came to is returned, or `Pending` when none has
    /// failed.
    fn fetch_synchronously<T, F, Fut>(
        &self,
        key: FetchKey,
        url: String,
        what: String,
        fetch: F,
    ) -> Result<T, FabricRegistryError>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<T, FabricRegistryError>>,
    {
        let runtime = tokio::runtime::Handle::try_current()
            .ok()
            .filter(|r| matches!(r.runtime_flavor(), tokio::runtime::RuntimeFlavor::MultiThread));
        let Some(runtime) = runtime else {
            self.enqueue_for_background_fetch(key.clone())?;
            let last_failure = last_failure(&self.fetch_failures, &key)?;
            return Err(last_failure.unwrap_or_else(|| {
                FabricRegistryError::Pending(format!(
                    "{what} is named by manifest v{} and is being fetched from {url} in the background",
                    self.manifest_version
                ))
            }));
        };
        let attempt = tokio::task::block_in_place(|| {
            runtime.block_on(async { tokio::time::timeout(SYNC_FETCH_DEADLINE, fetch()).await })
        });
        // The fetcher keeps what a fetch it finished came to; a fetch cut
        // off by the deadline did not finish, so its failure is kept here.
        let result = match attempt {
            Ok(result) => result,
            Err(_elapsed) => {
                let elapsed = Err(FabricRegistryError::FetchFailed(FetchFailure {
                    what,
                    url,
                    manifest_version: self.manifest_version,
                    cause: FetchCause::DeadlineElapsed(SYNC_FETCH_DEADLINE),
                }));
                note_fetch(&self.fetch_failures, key.clone(), &elapsed)?;
                elapsed
            }
        };
        if result.is_err() {
            self.enqueue_for_background_fetch(key)?;
        }
        result
    }

    /// In-memory-only cap lookup for latency-critical planner sync.
    ///
    /// This never performs the bounded synchronous network fetch used by
    /// `get_cached_cap`. If the cap is missing, the caller can enqueue it
    /// for asynchronous cache hydration and rely on cache revision events to
    /// retry graph admission. `None` when the cap is not held; a URN that does
    /// not parse is the error naming it, and so is a poisoned cap cache.
    pub fn get_cached_cap_in_memory(&self, urn: &str) -> Result<Option<Cap>, FabricRegistryError> {
        let normalized_urn = normalize_cap_urn(urn)?;
        Ok(lock_cache(&self.cached_caps, "cap cache")?.get(&normalized_urn).cloned())
    }

    /// Request asynchronous hydration of a cap definition without waiting.
    /// A cap the manifest does not name is a no-op (nothing is enqueued). A
    /// poisoned lock of the manifest, the fetch failures or the fetch queue is
    /// the error naming it.
    pub fn request_cap_cache_hydration(&self, urn: &str) -> Result<(), FabricRegistryError> {
        // A malformed URN cannot be hydrated — there is nothing to enqueue, so
        // this is a graceful no-op (with a warning). Never panic: hydration is
        // a best-effort background request and a bad URN must not crash the app.
        let normalized_urn = match normalize_cap_urn(urn) {
            Ok(n) => n,
            Err(e) => {
                tracing::warn!(
                    target: "capdag::fabric::registry",
                    urn = %urn, error = %e,
                    "request_cap_cache_hydration received a malformed URN; nothing to hydrate"
                );
                return Ok(());
            }
        };
        let defver = match self.cap_defver(&normalized_urn) {
            Ok(defver) => defver,
            Err(FabricRegistryError::NotFound(_)) => return Ok(()),
            Err(e) => return Err(e),
        };
        self.enqueue_for_background_fetch(FetchKey::Cap {
            urn: normalized_urn,
            defver,
        })
    }

    /// Validate a local cap against its canonical definition.
    pub async fn validate_cap(&self, cap: &Cap) -> Result<(), FabricRegistryError> {
        let canonical_cap = self.get_cap(&cap.urn_string()).await?;
        // A cartridge responds to a SUBSET of the fabric cap's canonical alias
        // names (it may implement fewer names, never invent one the fabric does
        // not define). The fabric registry owns the full alias set; each alias a
        // cartridge declares must be one of the canonical aliases.
        let canonical_aliases: std::collections::BTreeSet<&String> =
            canonical_cap.get_aliases().iter().collect();
        let unknown: Vec<&String> = cap
            .get_aliases()
            .iter()
            .filter(|a| !canonical_aliases.contains(a))
            .collect();
        if !unknown.is_empty() {
            return Err(FabricRegistryError::ValidationError(format!(
                "Alias mismatch: {:?} not among the fabric cap's aliases {:?}",
                unknown,
                canonical_cap.get_aliases()
            )));
        }
        if cap.is_abstract() != canonical_cap.is_abstract() {
            return Err(FabricRegistryError::ValidationError(format!(
                "Abstract-flag mismatch. Local: {}, Canonical: {}",
                cap.is_abstract(),
                canonical_cap.is_abstract()
            )));
        }
        let local_stdin = cap.get_stdin_media_urn();
        let canonical_stdin = canonical_cap.get_stdin_media_urn();
        if local_stdin != canonical_stdin {
            return Err(FabricRegistryError::ValidationError(format!(
                "stdin mismatch. Local: {:?}, Canonical: {:?}",
                local_stdin, canonical_stdin
            )));
        }
        Ok(())
    }

    /// Whether the registry holds the cap (cached or online): `false` only
    /// when its answer is that it has none, and the error when it could not
    /// be asked — a refused fetch says nothing about whether the cap exists.
    pub async fn cap_exists(&self, urn: &str) -> Result<bool, FabricRegistryError> {
        match self.get_cap(urn).await {
            Ok(_) => Ok(true),
            Err(FabricRegistryError::NotFound(_)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Seed the warm alias cache directly, parallel to [`add_caps_to_cache`]
    /// for the alias registry: the given aliases then resolve via
    /// [`get_alias`](Self::get_alias) / [`resolve_alias`](Self::resolve_alias)
    /// without a network round-trip. The dev-cap conflict guard and tests use
    /// this to stage known `alias → target` mappings.
    ///
    /// Each alias is held, and keyed, under its normalized name. An alias whose name is not
    /// a valid alias name is refused, naming it, and nothing of the batch is
    /// cached; a poisoned cache lock is refused, naming the cache.
    pub fn add_aliases_to_cache(&self, aliases: Vec<StoredAlias>) -> Result<(), FabricRegistryError> {
        let keyed = aliases
            .into_iter()
            .map(|alias| {
                normalize_alias_name(&alias.name)
                    .map(|name| (name.clone(), StoredAlias { name, ..alias }))
                    .map_err(|e| FabricRegistryError::ValidationError(format!("invalid alias name: {}", e)))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let mut cache = lock_cache(&self.cached_aliases, "alias cache")?;
        cache.extend(keyed);
        Ok(())
    }

    /// Add caps to the in-memory cache, each keyed by its URN's canonical
    /// text and recorded in the manifest.
    ///
    /// A cap at version 0 is one no registry has published (a dev
    /// cartridge's, or a test fixture's); it is recorded at the registry's
    /// pinned manifest version, the snapshot it now belongs to. A non-zero
    /// version is honored as-is — test fixtures can simulate cross-snapshot
    /// scenarios when they need to. A poisoned manifest or cap cache lock is
    /// refused, naming it, and nothing of the batch is cached.
    pub fn add_caps_to_cache(&self, caps: Vec<Cap>) -> Result<(), FabricRegistryError> {
        if caps.is_empty() {
            return Ok(());
        }
        let pin = self.manifest_version;
        let mut manifest = lock_cache(&self.manifest, "manifest")?;
        let mut cached_caps = lock_cache(&self.cached_caps, "cap cache")?;
        for mut cap in caps {
            let urn = cap.urn.to_string();
            if cap.version == 0 {
                cap.version = pin;
            }
            manifest.caps.insert(urn.clone(), cap.version);
            cached_caps.insert(urn, cap);
        }
        drop(cached_caps);
        drop(manifest);
        publish_cache_revision(&self.cache_revision_tx);
        Ok(())
    }

    // -------------------------------------------------------------------------
    // MEDIA-DEF API
    // -------------------------------------------------------------------------

    /// Get a media def from cache or fetch from registry.
    ///
    /// `urn` may be a media URN (`media:...`) or an **alias** (no `:`). An
    /// alias is resolved first; because this is the typed media boundary,
    /// an alias whose target is not a media URN is a hard error.
    pub async fn get_media_def(&self, urn: &str) -> Result<StoredMediaDef, FabricRegistryError> {
        if crate::is_alias_token(urn) {
            let target = self
                .resolve_alias_typed(urn, Some(AliasTargetKind::Media))
                .await?;
            return Box::pin(self.get_media_def(&target)).await;
        }
        let normalized = normalize_media_urn(urn)?;
        let held = lock_cache(&self.cached_media_defs, "media cache")?.get(&normalized).cloned();
        if let Some(spec) = held {
            return Ok(spec);
        }
        let defver = self.media_defver(&normalized)?;
        fetch_one_media_def(
            &self.fetch_failures,
            &self.client,
            &self.cache_dir,
            &self.cached_media_defs,
            &self.cached_dims,
            &self.manifest,
            self.manifest_version,
            &self.reach,
            &self.locations,
            &self.cache_revision_tx,
            &normalized,
            defver,
        )
        .await
    }

    /// Get multiple media defs at once.
    pub async fn get_media_defs(
        &self,
        urns: &[&str],
    ) -> Result<Vec<StoredMediaDef>, FabricRegistryError> {
        let mut specs = Vec::new();
        for urn in urns {
            specs.push(self.get_media_def(urn).await?);
        }
        Ok(specs)
    }

    /// Get all currently cached media defs.
    pub async fn get_cached_media_defs(&self) -> Result<Vec<StoredMediaDef>, FabricRegistryError> {
        let cached_specs = lock_cache(&self.cached_media_defs, "media cache")?;
        Ok(cached_specs.values().cloned().collect())
    }

    /// The cached definitions a media URN resolves to: the definition of each
    /// shape of its base, in the shapes' order. A URN naming one kind gives
    /// one; `media:enc=utf8;text=prose|pip-requirements;!ext` gives the prose
    /// definition and the pip requirements definition. A shape not at hand is
    /// what [`get_cached_media_def`](Self::get_cached_media_def) says of it.
    pub fn get_cached_shape_defs(&self, urn: &str) -> Result<Vec<StoredMediaDef>, FabricRegistryError> {
        let parsed = crate::MediaUrn::from_string(urn).map_err(|e| {
            FabricRegistryError::ParseError(format!("malformed media URN '{}': {}", urn, e))
        })?;
        parsed
            .reference_base()
            .splits()
            .into_iter()
            .map(|shape| self.get_cached_media_def(&shape.to_string()))
            .collect()
    }

    /// The title of a media URN, as a cap side is titled: the title of each
    /// definition it resolves to ([`get_cached_shape_defs`](Self::get_cached_shape_defs)),
    /// joined by " or ".
    pub fn get_cached_media_title(&self, urn: &str) -> Result<String, FabricRegistryError> {
        Ok(self
            .get_cached_shape_defs(urn)?
            .into_iter()
            .map(|def| def.title)
            .collect::<Vec<_>>()
            .join(" or "))
    }

    /// The published definitions `cap` is held with, from the cache: the
    /// definition of each shape of every media URN it names (its sides, every
    /// argument and what it accepts, every output), each once. A cap [`get_cap`](Self::get_cap)
    /// gave holds every one of them; a shape the cache does not hold is what
    /// [`get_cached_media_def`](Self::get_cached_media_def) says of it.
    pub fn media_defs_held_with(&self, cap: &Cap) -> Result<Vec<StoredMediaDef>, FabricRegistryError> {
        referenced_media_urns(cap)?
            .into_iter()
            .map(|referenced| self.get_cached_media_def(&referenced.shape))
            .collect()
    }

    /// Why `cap` cannot be held under the pinned manifest: one line for each
    /// shape of a media URN it names that the manifest holds no definition
    /// of, "cap '<c>' references media URN '<m>', whose shape '<s>' is not in
    /// manifest v<N>", as fetching the cap from the registry refuses it. Empty
    /// when every shape is published. A cap a cartridge declares itself (a
    /// development cartridge's) names the fabric's types, so it is held to
    /// this before it is used.
    pub fn unpublished_shapes(&self, cap: &Cap) -> Result<Vec<String>, FabricRegistryError> {
        let cap_urn = cap.urn.to_string();
        let mut lines = Vec::new();
        for ReferencedShape { reference, shape } in referenced_media_urns(cap)? {
            if lock_cache(&self.cached_media_defs, "media cache")?.contains_key(&shape) {
                continue;
            }
            if lock_cache(&self.manifest, "manifest")?.media.contains_key(&shape) {
                continue;
            }
            lines.push(format!(
                "cap '{}' references media URN '{}', whose shape '{}' is not in manifest v{}",
                cap_urn, reference, shape, self.manifest_version
            ));
        }
        Ok(lines)
    }

    /// Synchronous media-def lookup that warms its own cache: the media
    /// def, or why it is not at hand, as `get_cached_cap` says.
    pub fn get_cached_media_def(&self, urn: &str) -> Result<StoredMediaDef, FabricRegistryError> {
        let normalized = normalize_media_urn(urn)?;
        let held = lock_cache(&self.cached_media_defs, "media cache")?.get(&normalized).cloned();
        if let Some(spec) = held {
            return Ok(spec);
        }
        let defver = self.media_defver(&normalized)?;
        let key = FetchKey::Media {
            urn: normalized.clone(),
            defver,
        };
        let (url, _) = media_url_and_cache_path(&self.cache_dir, &self.locations, &normalized, defver);
        self.fetch_synchronously(key, url, format!("media def '{normalized}' (defver {defver})"), || {
            fetch_one_media_def(
                &self.fetch_failures,
                &self.client,
                &self.cache_dir,
                &self.cached_media_defs,
                &self.cached_dims,
                &self.manifest,
                self.manifest_version,
                &self.reach,
                &self.locations,
                &self.cache_revision_tx,
                &normalized,
                defver,
            )
        })
    }

    /// Every LIVE definition the pinned MANIFEST declares: media defs in the
    /// live reference family (`is_live_feed`), each with the CONTENT its
    /// feed carries (`metadata.content`) and the way it runs
    /// (`metadata.direction`): a live source delivers its content, a live
    /// output takes it (decision 24). Enumerated from the manifest's media
    /// listing (never the warm cache alone: live reference defs are
    /// referenced by NO cap, so cap-driven cache warming never loads them),
    /// through its media index (`media_index`), each def fetched through
    /// `get_media_def`, which caches. Returns `(reference_urn, content_urn,
    /// title, direction)` sorted by reference urn. A live def with no content
    /// pairing, or that says no direction or another than `in` or `out`, is a
    /// fabric defect and an error naming it, and so is a manifest entry that
    /// is no media URN.
    async fn live_defs(&self) -> Result<Vec<(String, String, String, LiveDirection)>, FabricRegistryError> {
        let live_urns: Vec<String> =
            self.media_index()?.live_feeds.iter().map(|(urn, _)| urn.clone()).collect();
        let mut out = Vec::new();
        for urn in live_urns {
            let spec = self.get_media_def(&urn).await?;
            let metadata = spec.metadata.as_ref();
            let content = metadata
                .and_then(|m| m.get("content"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| {
                    FabricRegistryError::CacheError(format!(
                        "live media def '{}' declares no metadata.content pairing — a live \
                         reference is unusable without the content urn its feed carries; fix \
                         the fabric definition",
                        spec.urn
                    ))
                })?;
            crate::MediaUrn::from_string(content).map_err(|e| {
                FabricRegistryError::CacheError(format!(
                    "live media def '{}' has an unparseable metadata.content '{}': {e}",
                    spec.urn, content
                ))
            })?;
            let direction = match metadata.and_then(|m| m.get("direction")) {
                Some(serde_json::Value::String(direction)) if direction == "in" => LiveDirection::In,
                Some(serde_json::Value::String(direction)) if direction == "out" => LiveDirection::Out,
                said => {
                    return Err(FabricRegistryError::CacheError(format!(
                        "live media def '{}' says no direction its feed runs: metadata.direction is \
                         {}, where it is 'in' or 'out'",
                        spec.urn,
                        match said {
                            None => "absent".to_string(),
                            Some(value) => value.to_string(),
                        }
                    )))
                }
            };
            out.push((spec.urn.clone(), content.to_string(), spec.title.clone(), direction));
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(out)
    }

    /// Every LIVE-SOURCE definition the pinned MANIFEST declares ([`live_defs`](Self::live_defs)
    /// whose direction is `in`): `(reference_urn, content_urn, title)`, the
    /// content being what a resolved feed of the reference delivers and the
    /// urn PLANNING anchors at (`is_sequence=true`), sorted by reference urn.
    /// A device family this release withholds ([`crate::capture::withheld`])
    /// is not among them, whatever the manifest declares: this is what the
    /// planner, the command and the engine offer live sources from.
    pub async fn live_source_defs(
        &self,
    ) -> Result<Vec<(String, String, String)>, FabricRegistryError> {
        let mut sources = Vec::new();
        for (reference, content, title, direction) in self.live_defs().await? {
            if direction != LiveDirection::In {
                continue;
            }
            let urn = crate::MediaUrn::from_string(&reference)
                .map_err(|e| FabricRegistryError::ParseError(format!("live source '{reference}': {e}")))?;
            if crate::capture::withheld(&urn).is_none() {
                sources.push((reference, content, title));
            }
        }
        Ok(sources)
    }

    /// Every LIVE-OUTPUT definition the pinned MANIFEST declares ([`live_defs`](Self::live_defs)
    /// whose direction is `out`): `(reference_urn, content_urn, title)`, the
    /// content being what the output takes — a route that gives it, as a
    /// sequence, ends there — sorted by reference urn.
    pub async fn live_output_defs(
        &self,
    ) -> Result<Vec<(String, String, String)>, FabricRegistryError> {
        Ok(self
            .live_defs()
            .await?
            .into_iter()
            .filter(|(_, _, _, direction)| *direction == LiveDirection::Out)
            .map(|(reference, content, title, _)| (reference, content, title))
            .collect())
    }

    /// The cap that opens the live output `reference_urn` (`metadata.opened_by`
    /// on the matching live output definition, by urn equivalence): it takes
    /// the output's content as a stream on its main input and the reference
    /// as another argument, and gives `media:void`. `Ok(None)` when no live
    /// output matches the reference. An output that names no opener, or one
    /// that is no cap of this fabric, is a fabric defect and an error.
    pub async fn live_output_opened_by(
        &self,
        reference_urn: &crate::MediaUrn,
    ) -> Result<Option<crate::Cap>, FabricRegistryError> {
        for (def_urn, _, _) in self.live_output_defs().await? {
            if !crate::MediaUrn::from_string(&def_urn)
                .map_err(|e| FabricRegistryError::ParseError(format!("live output '{def_urn}': {e}")))?
                .is_equivalent(reference_urn)
            {
                continue;
            }
            return match self.named_cap(&def_urn, "opened_by").await? {
                Some(cap) => Ok(Some(cap)),
                None => Err(FabricRegistryError::CacheError(format!(
                    "live output '{def_urn}' names no cap that opens it (metadata.opened_by)"
                ))),
            };
        }
        Ok(None)
    }

    /// The cap the live definition `def_urn` names in `metadata.<key>`
    /// (`opened_by`, `listed_by`), `None` when it names none. One that is no
    /// cap URN string, or no cap of this fabric, is a fabric defect and an
    /// error.
    async fn named_cap(&self, def_urn: &str, key: &str) -> Result<Option<crate::Cap>, FabricRegistryError> {
        let spec = self.get_media_def(def_urn).await?;
        let Some(named) = spec.metadata.as_ref().and_then(|m| m.get(key)) else {
            return Ok(None);
        };
        let named = named.as_str().ok_or_else(|| {
            FabricRegistryError::CacheError(format!(
                "live media def '{}' has a metadata.{key} that is not a cap URN string: {named}",
                spec.urn
            ))
        })?;
        let cap = self.get_cap(named).await.map_err(|e| {
            FabricRegistryError::CacheError(format!(
                "live media def '{}' names '{named}' in metadata.{key}, and the fabric has no \
                 such cap: {e}",
                spec.urn
            ))
        })?;
        Ok(Some(cap))
    }

    /// The CONTENT urn paired with a live reference (`metadata.content` on
    /// the matching live media def, by urn equivalence). `Ok(None)` when no
    /// live def matches the reference; a device family this release withholds
    /// is an error saying so ([`FabricRegistryError::Withheld`]).
    pub async fn live_source_content_urn(
        &self,
        reference_urn: &crate::MediaUrn,
    ) -> Result<Option<String>, FabricRegistryError> {
        if let Some(why) = crate::capture::withheld(reference_urn) {
            return Err(FabricRegistryError::Withheld(why));
        }
        for (def_urn, content, _) in self.live_source_defs().await? {
            if let Ok(u) = crate::MediaUrn::from_string(&def_urn) {
                if u.is_equivalent(reference_urn) {
                    return Ok(Some(content));
                }
            }
        }
        Ok(None)
    }

    /// The cap a host asks to open a live reference of a CARTRIDGE's family
    /// (`metadata.opened_by` on the matching live media def, by urn
    /// equivalence; 13.2 §Reference Media, host resolution). `Ok(None)` when
    /// no live def matches the reference or the def names no opener — a
    /// device family is opened by the host itself. A named opener that is no
    /// cap URN, or no cap of this fabric, is a fabric defect and an error.
    pub async fn live_source_opened_by(
        &self,
        reference_urn: &crate::MediaUrn,
    ) -> Result<Option<crate::Cap>, FabricRegistryError> {
        for (def_urn, _, _) in self.live_source_defs().await? {
            let matches = crate::MediaUrn::from_string(&def_urn)
                .map_err(|e| FabricRegistryError::ParseError(format!("live source '{def_urn}': {e}")))?
                .is_equivalent(reference_urn);
            if !matches {
                continue;
            }
            return self.named_cap(&def_urn, "opened_by").await;
        }
        Ok(None)
    }

    /// The cap a host asks for the choices of a CARTRIDGE's live family — its
    /// instruments, streams, sources — that a selector's `device` names
    /// (`metadata.listed_by` on the matching live source def, by urn
    /// equivalence). It takes no input (`media:void`) and answers a
    /// [`LiveDeviceList`](crate::capture::LiveDeviceList) record. `Ok(None)`
    /// when no live source matches the reference or the def names no lister —
    /// a device family is listed by the host's own capture backends. A named
    /// lister that is no cap URN, no cap of this fabric, or a cap that takes an
    /// input, is a fabric defect and an error.
    pub async fn live_source_listed_by(
        &self,
        reference_urn: &crate::MediaUrn,
    ) -> Result<Option<crate::Cap>, FabricRegistryError> {
        for (def_urn, _, _) in self.live_source_defs().await? {
            let matches = crate::MediaUrn::from_string(&def_urn)
                .map_err(|e| FabricRegistryError::ParseError(format!("live source '{def_urn}': {e}")))?
                .is_equivalent(reference_urn);
            if !matches {
                continue;
            }
            let Some(cap) = self.named_cap(&def_urn, "listed_by").await? else {
                return Ok(None);
            };
            let void = crate::MediaUrn::from_string(crate::urn::media_urn::MEDIA_VOID)
                .expect("MEDIA_VOID is a valid MediaUrn");
            let takes_nothing = cap
                .urn
                .in_media_urn()
                .map_err(|e| FabricRegistryError::ParseError(format!("cap '{}': {e}", cap.urn)))?
                .is_equivalent(&void);
            if !takes_nothing {
                return Err(FabricRegistryError::CacheError(format!(
                    "live media def '{def_urn}' names '{}' in metadata.listed_by, and that cap \
                     takes an input: a lister takes none (in=media:void)",
                    cap.urn
                )));
            }
            return Ok(Some(cap));
        }
        Ok(None)
    }

    /// The file media types a file with this extension can be: every
    /// definition in the pinned manifest whose URN carries the `ext=`
    /// file-type tag and whose `extensions` list the extension (any case),
    /// in the structural order of their URNs ([`MediaUrn::structural_cmp`]),
    /// each once up to equivalence. Empty when the fabric declares no file
    /// type for it.
    ///
    /// The first call loads every file media definition the manifest names
    /// (those not cached yet are fetched at once, and kept in this manifest
    /// version's cache); later calls answer from memory. A definition that
    /// cannot be had fails the call, naming each one and why: an answer
    /// from part of the fabric's file types would be a wrong answer.
    pub async fn file_media_for_extension(
        &self,
        extension: &str,
    ) -> Result<Vec<StoredMediaDef>, FabricRegistryError> {
        let index = self.file_media_index().await?;
        Ok(index.get(&extension.to_lowercase()).cloned().unwrap_or_default())
    }

    /// The fabric's file types that are bookends: every media definition the
    /// pinned manifest publishes with an `ext` tag that lists file extensions
    /// ([`StoredMediaDef::is_bookend`]), the types a file is detected as. In
    /// structural order. They are loaded as
    /// [`file_media_for_extension`](Self::file_media_for_extension) loads
    /// them, so a definition that cannot be had fails the call, naming each
    /// one and why. Every definition that lists extensions carries an `ext`
    /// value (a definition's extensions are its file-type value's), so these
    /// are all the bookends.
    pub async fn file_type_bookends(&self) -> Result<Vec<crate::MediaUrn>, FabricRegistryError> {
        let index = self.file_media_index().await?;
        let mut bookends: Vec<crate::MediaUrn> = Vec::new();
        for def in index.values().flatten() {
            let urn = crate::MediaUrn::from_string(&def.urn).map_err(|e| {
                FabricRegistryError::ParseError(format!(
                    "the media definition '{}' is not a media URN: {}",
                    def.urn, e
                ))
            })?;
            bookends.push(urn);
        }
        bookends.sort_by(|a, b| a.structural_cmp(b));
        bookends.dedup_by(|a, b| a.is_equivalent(b));
        Ok(bookends)
    }

    /// The endings files have, those of one kind together: what each of the
    /// fabric's file types lists, and its own `ext` value. They are loaded as
    /// [`file_media_for_extension`](Self::file_media_for_extension) loads
    /// them.
    pub async fn file_endings(&self) -> Result<Vec<Vec<String>>, FabricRegistryError> {
        let index = self.file_media_index().await?;
        index
            .values()
            .flatten()
            .map(|def| {
                let urn = crate::MediaUrn::from_string(&def.urn).map_err(|e| {
                    FabricRegistryError::ParseError(format!("the media definition '{}' is not a media URN: {e}", def.urn))
                })?;
                let mut endings = def.extensions.clone();
                endings.extend(urn.exact_value("ext").map(str::to_string));
                Ok(endings)
            })
            .collect()
    }

    async fn file_media_index(&self) -> Result<Arc<FileMediaIndex>, FabricRegistryError> {
        if let Some(index) = self.loaded_file_media()? {
            return Ok(index);
        }
        let _loading = self.file_media_loading.lock().await;
        if let Some(index) = self.loaded_file_media()? {
            return Ok(index);
        }
        let file_urns: Vec<(String, u32)> = self.media_index()?.file_types.clone();
        let mut defs: Vec<StoredMediaDef> = Vec::with_capacity(file_urns.len());
        let mut missing: Vec<(String, u32)> = Vec::new();
        {
            let cached = lock_cache(&self.cached_media_defs, "media cache")?;
            for (urn, defver) in file_urns {
                match cached.get(&urn) {
                    Some(def) => defs.push(def.clone()),
                    None => missing.push((urn, defver)),
                }
            }
        }
        let mut failures: Vec<String> = Vec::new();
        let mut fetches = tokio::task::JoinSet::new();
        let gate = Arc::new(tokio::sync::Semaphore::new(FILE_MEDIA_FETCHES_AT_ONCE));
        for (urn, defver) in missing {
            let gate = Arc::clone(&gate);
            let fetch_failures = Arc::clone(&self.fetch_failures);
            let client = self.client.clone();
            let cache_dir = self.cache_dir.clone();
            let cached_media_defs = Arc::clone(&self.cached_media_defs);
            let cached_dims = Arc::clone(&self.cached_dims);
            let manifest = Arc::clone(&self.manifest);
            let manifest_version = self.manifest_version;
            let reach = Arc::clone(&self.reach);
            let locations = self.locations.clone();
            let cache_revision_tx = self.cache_revision_tx.clone();
            fetches.spawn(async move {
                let _turn = gate.acquire_owned().await.expect("the fetch gate is never closed");
                let result = fetch_one_media_def(
                    &fetch_failures,
                    &client,
                    &cache_dir,
                    &cached_media_defs,
                    &cached_dims,
                    &manifest,
                    manifest_version,
                    &reach,
                    &locations,
                    &cache_revision_tx,
                    &urn,
                    defver,
                )
                .await;
                (urn, result)
            });
        }
        while let Some(joined) = fetches.join_next().await {
            match joined {
                Ok((_, Ok(def))) => defs.push(def),
                Ok((_, Err(poisoned @ FabricRegistryError::LockPoisoned(_)))) => return Err(poisoned),
                Ok((urn, Err(e))) => failures.push(format!("{urn}: {e}")),
                Err(e) => failures.push(format!("a fetch did not finish: {e}")),
            }
        }
        if !failures.is_empty() {
            if let Some(why) = self.reach.why_not() {
                return Err(FabricRegistryError::NotCached(format!(
                    "the fabric's file types are not all cached on this machine ({} of the {} of manifest v{} \
                     are not), and {why}",
                    failures.len(),
                    failures.len() + defs.len(),
                    self.manifest_version
                )));
            }
            failures.sort();
            return Err(FabricRegistryError::FileTypes(format!(
                "{} of the {} file media types of manifest v{} could not be loaded, so no file's \
                 type can be told from its extension: {}",
                failures.len(),
                failures.len() + defs.len(),
                self.manifest_version,
                failures.join("; ")
            )));
        }
        let mut index = FileMediaIndex::new();
        for def in defs {
            for ext in &def.extensions {
                index.entry(ext.to_lowercase()).or_default().push(def.clone());
            }
        }
        for defs in index.values_mut() {
            *defs = in_structural_order(std::mem::take(defs))?;
        }
        let index = Arc::new(index);
        *lock_cache(&self.file_media, "file media index")? = Some(Arc::clone(&index));
        Ok(index)
    }

    fn loaded_file_media(&self) -> Result<Option<Arc<FileMediaIndex>>, FabricRegistryError> {
        Ok(lock_cache(&self.file_media, "file media index")?.clone())
    }

    /// The pinned manifest's media index ([`MediaIndex`]): read from it the
    /// first time it is asked for (`media_index_of`, which keeps it beside
    /// the manifest file), and from memory after, so the manifest's media URNs
    /// are not parsed again however often the file types or live feeds are
    /// asked for. A manifest entry that is no media URN, and a kept index that
    /// cannot be read, are the errors naming them.
    fn media_index(&self) -> Result<Arc<MediaIndex>, FabricRegistryError> {
        let manifest = lock_cache(&self.manifest, "manifest")?;
        let manifest_file = lock_cache(&self.manifest_file, "manifest file")?;
        let mut held = lock_cache(&self.media_index, "media index")?;
        if let Some(index) = held.as_ref() {
            return Ok(Arc::clone(index));
        }
        #[cfg(test)]
        self.media_index_reads.fetch_add(1, Ordering::SeqCst);
        let index = Arc::new(media_index_of(&self.cache_dir, manifest_file.as_deref(), &manifest)?);
        *held = Some(Arc::clone(&index));
        Ok(index)
    }

    /// How many times the manifest's media index was read from the manifest.
    #[cfg(test)]
    pub(crate) fn media_index_reads_for_test(&self) -> usize {
        self.media_index_reads.load(Ordering::SeqCst)
    }

    /// After a test helper changed the pinned manifest's media, while it
    /// holds `manifest` and `manifest_file`: the manifest is no longer the
    /// file it was read from, and what was read from its media (the media
    /// index, the file media loaded by it, and the ends-on answers) is no
    /// longer its own.
    fn manifest_media_changed(&self, manifest_file: &mut Option<PathBuf>) -> Result<(), FabricRegistryError> {
        *manifest_file = None;
        *lock_cache(&self.media_index, "media index")? = None;
        *lock_cache(&self.file_media, "file media index")? = None;
        *lock_cache(&self.published_ends, "ends-on answers")? = None;
        Ok(())
    }

    /// Each of `nodes` that ends on the media the pinned manifest publishes,
    /// with what the proved model's `endsOn` answers for it: for each of its
    /// parts, the first published definition the same as it, read complete,
    /// in structural order. `media:` takes anything and names no definition,
    /// so it is not among them.
    ///
    /// The answers are worked out once per node for the manifest this
    /// registry is pinned at, and kept beside its manifest file
    /// (`published_ends_of`): a node asked about before, by this command or
    /// an earlier one, is answered without reading the manifest's media at
    /// all. A manifest entry that is no media URN, and kept answers that
    /// cannot be read, are the errors naming them.
    pub fn nodes_ending_on_published(
        &self,
        nodes: &HashSet<crate::MediaUrn>,
    ) -> Result<HashMap<crate::MediaUrn, Vec<crate::MediaUrn>>, FabricRegistryError> {
        let manifest = lock_cache(&self.manifest, "manifest")?;
        let manifest_file = lock_cache(&self.manifest_file, "manifest file")?;
        let mut held = lock_cache(&self.published_ends, "ends-on answers")?;
        published_ends_of(&self.cache_dir, manifest_file.as_deref(), &manifest, &mut held, nodes)
    }

    /// Name a media definition in the manifest without caching it: a test
    /// registry then fetches it from the registry's location when it is
    /// first needed. Test helper. A URN that does not parse is refused, and
    /// so is a poisoned manifest lock, each naming what is wrong.
    pub fn list_media_in_manifest_for_test(&self, urn: &str, defver: u32) -> Result<(), FabricRegistryError> {
        let normalized = normalize_media_urn(urn)?;
        let mut manifest = lock_cache(&self.manifest, "manifest")?;
        let mut file = lock_cache(&self.manifest_file, "manifest file")?;
        manifest.media.insert(normalized, defver);
        self.manifest_media_changed(&mut file)
    }

    /// Name a cap in the manifest without caching it: a test registry then
    /// fetches it from the registry's location when it is first needed. Test
    /// helper. A URN that does not parse is refused, and so is a poisoned
    /// manifest lock, each naming what is wrong.
    pub fn list_cap_in_manifest_for_test(&self, urn: &str, defver: u32) -> Result<(), FabricRegistryError> {
        let normalized = normalize_cap_urn(urn)?;
        lock_cache(&self.manifest, "manifest")?.caps.insert(normalized, defver);
        Ok(())
    }

    /// Insert a media def into the in-memory cache, keyed by its URN's
    /// canonical text. Test helper.
    ///
    /// Records the media def in the manifest. If the spec's own
    /// `version` is 0 (a definition no registry has published), it is
    /// recorded at the registry's pinned manifest version, as
    /// `add_caps_to_cache` records a cap. A media def whose URN does not
    /// parse is refused, naming it, and so is a poisoned manifest or media
    /// cache lock.
    pub fn insert_cached_media_def_for_test(&self, mut spec: StoredMediaDef) -> Result<(), FabricRegistryError> {
        let normalized = normalize_media_urn(&spec.urn)?;
        if spec.version == 0 {
            spec.version = self.manifest_version;
        }
        let mut manifest = lock_cache(&self.manifest, "manifest")?;
        let mut file = lock_cache(&self.manifest_file, "manifest file")?;
        let mut cache = lock_cache(&self.cached_media_defs, "media cache")?;
        manifest.media.insert(normalized.clone(), spec.version);
        cache.insert(normalized, spec);
        drop(cache);
        self.manifest_media_changed(&mut file)?;
        drop(file);
        drop(manifest);
        publish_cache_revision(&self.cache_revision_tx);
        Ok(())
    }

    /// Whether the registry holds the media def (cached or online), as
    /// `cap_exists` answers it.
    pub async fn media_def_exists(&self, urn: &str) -> Result<bool, FabricRegistryError> {
        match self.get_media_def(urn).await {
            Ok(_) => Ok(true),
            Err(FabricRegistryError::NotFound(_)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    // -------------------------------------------------------------------------
    // SHARED ADMIN API
    // -------------------------------------------------------------------------

    /// The cache folder of the manifest version this registry is pinned at,
    /// `<os cache>/capdag/<charter slug>/v<N>`. Exposed so admin surfaces can
    /// report the folder they purge or renew.
    pub fn cache_dir(&self) -> &Path {
        &self.cache_dir
    }

    /// Invalidate every cache of this registry's manifest version: the
    /// in-memory maps, what its fetches came to (a definition the registry
    /// said it does not hold is asked for again), and its whole folder on
    /// disk, INCLUDING the manifest.
    /// After this the next lookup (or a freshly constructed `FabricRegistry`)
    /// re-fetches the manifest and all bodies from the network, so this is
    /// the way to force a full renewal against a mutated channel. The folders
    /// of the layout before per-version folders are removed with it
    /// ([`clear_cache_folder`]). A poisoned lock of any of them is the error
    /// naming it, and nothing is cleared, in memory or on disk.
    pub fn clear_cache(&self) -> Result<(), FabricRegistryError> {
        let mut fetch_failures = lock_cache(&self.fetch_failures, "fetch failures")?;
        let mut cached_caps = lock_cache(&self.cached_caps, "cap cache")?;
        let mut cached_media_defs = lock_cache(&self.cached_media_defs, "media cache")?;
        let mut cached_aliases = lock_cache(&self.cached_aliases, "alias cache")?;
        let mut cached_dims = lock_cache(&self.cached_dims, "dim cache")?;
        let mut file_media = lock_cache(&self.file_media, "file media index")?;
        fetch_failures.clear();
        cached_caps.clear();
        cached_media_defs.clear();
        cached_aliases.clear();
        cached_dims.clear();
        *file_media = None;
        clear_cache_folder(&self.cache_dir)
    }

    /// Whether the fabric `config` anchors is cached on this machine at
    /// `manifest_version`: its charter is stored and verifies, and its pinned
    /// manifest is in the cache. Nothing is fetched: this is what a command
    /// that may use no network reads before it opens the fabric.
    pub fn is_cached(config: &RegistryConfig, manifest_version: u32) -> Result<bool, FabricRegistryError> {
        let capdag_cache = Self::capdag_cache_root()?;
        let Some(charter) =
            stored_charter(&capdag_cache, &config.anchor, &crate::bifaci::trust::charter_trust(), mg_srel::unix_now())
        else {
            return Ok(false);
        };
        let cache_dir = cache::version_dir(&capdag_cache.join(&charter.charter.slug), manifest_version);
        Ok(cache_dir.join(cache::MANIFEST_FILE).is_file())
    }

    /// Clear the disk cache of manifest `manifest_version` of the registry
    /// `config` names, without opening a registry on it — so a cache holding a
    /// corrupt entry, which a registry refuses to open, can still be cleared.
    /// The registry's charter is the stored one when it still verifies, else
    /// fetched, as a registry finds it. Answers the folder cleared.
    pub async fn clear_cache_of(
        config: &RegistryConfig,
        manifest_version: u32,
    ) -> Result<PathBuf, FabricRegistryError> {
        let client = registry_client()?;
        let capdag_cache = Self::capdag_cache_root()?;
        let charter = resolve_charter(
            &client,
            &capdag_cache,
            &config.anchor,
            false,
            &crate::bifaci::trust::charter_trust(),
            mg_srel::unix_now(),
        )
        .await?;
        let cache_dir =
            cache::version_dir(&capdag_cache.join(&charter.charter.slug), manifest_version);
        clear_cache_folder(&cache_dir)?;
        Ok(cache_dir)
    }

    /// Renew the disk cache of manifest `manifest_version` of the registry
    /// `config` names from the registry: its charter, its manifest, and every
    /// definition of it [`Self::cache_for_offline`] keeps, fetched afresh into
    /// a folder of the refresh's own beside the cache, and put in place of the
    /// cache only once all of it has been fetched ([`StagedRefresh`]). A
    /// refresh that fails — the registry unreachable, the network lost part
    /// way, a definition refused — is that error, and the cache and the stored
    /// charter are left as they were. The cache is not read first, so a cache
    /// holding a corrupt entry is renewed too. Answers the folder renewed.
    pub async fn refresh_cache_of(
        config: &RegistryConfig,
        manifest_version: u32,
    ) -> Result<PathBuf, FabricRegistryError> {
        check_pinnable(manifest_version)?;
        let client = registry_client()?;
        let capdag_cache = Self::capdag_cache_root()?;
        let charter = fetch_charter(
            &client,
            &config.anchor,
            &crate::bifaci::trust::charter_trust(),
            mg_srel::unix_now(),
        )
        .await?;
        let registry_dir = capdag_cache.join(&charter.charter.slug);
        let cache_dir = cache::version_dir(&registry_dir, manifest_version);
        let staged =
            StagedRefresh::fetch(config.clone(), manifest_version, client, charter, &cache_dir).await?;
        store_charter(staged.charter(), &registry_dir, &config.anchor)?;
        staged.replace()
    }

    // -------------------------------------------------------------------------
    // QUEUE
    // -------------------------------------------------------------------------

    /// Look up an arbitrary URN's pinned defver under this registry's
    /// manifest. Public so external callers (e.g. fetchcartridge) can
    /// resolve URN → (urn, defver) before issuing a network request.
    pub fn cap_defver_for(&self, urn: &str) -> Result<u32, FabricRegistryError> {
        let normalized = normalize_cap_urn(urn)?;
        self.cap_defver(&normalized)
    }

    /// As `cap_defver_for` but for media URNs.
    pub fn media_defver_for(&self, urn: &str) -> Result<u32, FabricRegistryError> {
        let normalized = normalize_media_urn(urn)?;
        self.media_defver(&normalized)
    }

    /// Hand `key` to the background fetcher, unless it is queued already or
    /// the registry has said it does not hold it ([`held_absence`]). A
    /// poisoned lock of the fetch failures or of the fetch queue is the error
    /// naming it, and so is the one that ended the background fetcher, if a
    /// poisoned lock ended it ([`BackgroundFetcher`]); a fetcher whose task is
    /// gone otherwise (its runtime ended) is
    /// [`FabricRegistryError::FetcherEnded`]. Nothing is queued.
    fn enqueue_for_background_fetch(&self, key: FetchKey) -> Result<(), FabricRegistryError> {
        let Some(tx) = self.fetch_queue_tx.as_ref() else {
            return Ok(());
        };
        if let Some(ended) = self.fetcher_ended.get() {
            return Err(ended.clone());
        }
        if held_absence(&self.fetch_failures, &key)?.is_some() {
            return Ok(());
        }
        let mut in_queue = lock_cache(&self.fetch_in_queue, "fetch queue")?;
        if !in_queue.insert(key.clone()) {
            return Ok(());
        }
        if let Err(e) = tx.send(key.clone()) {
            in_queue.remove(&key);
            if let Some(ended) = self.fetcher_ended.get() {
                return Err(ended.clone());
            }
            return Err(FabricRegistryError::FetcherEnded(e.0.name().to_string()));
        }
        Ok(())
    }


    // -------------------------------------------------------------------------
    // TEST HELPERS
    // -------------------------------------------------------------------------

    /// Synchronous test constructor with a fresh empty cache. Pins the
    /// registry at v1 with an empty manifest, so test helpers like
    /// `add_caps_to_cache` flow caps into the manifest at their declared
    /// version. Spawns a fetch consumer when called inside a tokio
    /// runtime; otherwise leaves the queue inert.
    pub fn new_for_test() -> Self {
        Self::new_for_test_with_config(RegistryConfig::default())
    }

    /// Test constructor with custom config; pins at v1.
    pub fn new_for_test_with_config(config: RegistryConfig) -> Self {
        Self::new_for_test_with_config_and_version(config, 1)
    }

    /// Full test constructor: custom config + explicit pinned manifest
    /// version. Builds a manifest at that version holding only the identity
    /// cap, at defver 1; no network.
    pub fn new_for_test_with_config_and_version(
        config: RegistryConfig,
        manifest_version: u32,
    ) -> Self {
        assert!(manifest_version >= 1, "a registry is pinned at manifest 1 or later");
        // The charter a published fabric at this anchor carries. It is not
        // signed: nothing is fetched from it, and a test registry is the one
        // registry that is not resolved through `resolve_charter`.
        let charter = VerifiedCharter {
            charter: publisher_layout_charter(&config.anchor),
            body: Vec::new(),
            envelope: Vec::new(),
        };
        let locations = FabricLocations::from_charter(&charter.charter)
            .expect("the test charter is a fabric charter with both locations");
        let cache_dir = cache::version_dir(Path::new("/tmp/capdag-test-cache"), manifest_version);
        for kind in cache::KIND_FOLDERS {
            let _ = fs::create_dir_all(cache_dir.join(kind));
        }
        let cached_caps = Arc::new(Mutex::new(HashMap::new()));
        let cached_media_defs = Arc::new(Mutex::new(HashMap::new()));
        let cached_aliases = Arc::new(Mutex::new(HashMap::new()));
        let cached_dims = Arc::new(Mutex::new(HashMap::new()));
        let mut manifest = Manifest::empty(manifest_version);
        manifest.caps.insert(
            normalize_cap_urn(&crate::standard::caps::identity_cap().urn_string())
                .expect("the identity cap URN parses"),
            1,
        );
        let manifest_arc = Arc::new(Mutex::new(manifest));
        let fetch_in_queue = Arc::new(Mutex::new(HashSet::new()));
        let fetch_failures: FetchFailures = Arc::new(Mutex::new(HashMap::new()));
        let reach = Arc::new(NetworkReach::new(&config.anchor));
        let client = reqwest::Client::new();
        let (cache_revision_tx, _) = watch::channel(0u64);

        let fetcher_ended: Arc<OnceLock<FabricRegistryError>> = Arc::new(OnceLock::new());
        let fetch_queue_tx = match tokio::runtime::Handle::try_current() {
            Ok(_) => {
                let (tx, rx) = mpsc::unbounded_channel::<FetchKey>();
                let fetcher = BackgroundFetcher {
                    client: client.clone(),
                    cache_dir: cache_dir.clone(),
                    cached_caps: Arc::clone(&cached_caps),
                    cached_media_defs: Arc::clone(&cached_media_defs),
                    cached_aliases: Arc::clone(&cached_aliases),
                    cached_dims: Arc::clone(&cached_dims),
                    manifest: Arc::clone(&manifest_arc),
                    manifest_version,
                    fetch_in_queue: Arc::clone(&fetch_in_queue),
                    fetch_failures: Arc::clone(&fetch_failures),
                    reach: Arc::clone(&reach),
                    locations: locations.clone(),
                    cache_revision_tx: cache_revision_tx.clone(),
                    ended: Arc::clone(&fetcher_ended),
                };
                tokio::spawn(fetcher.run(rx));
                Some(tx)
            }
            Err(_) => None,
        };

        let registry = Self {
            client,
            cache_dir,
            cached_caps,
            cached_media_defs,
            cached_aliases,
            cached_dims,
            file_media: Arc::new(Mutex::new(None)),
            file_media_loading: Arc::new(tokio::sync::Mutex::new(())),
            config,
            charter: Arc::new(charter),
            locations,
            manifest_version,
            manifest: manifest_arc,
            manifest_file: Mutex::new(None),
            media_index: Mutex::new(None),
            #[cfg(test)]
            media_index_reads: AtomicUsize::new(0),
            published_ends: Mutex::new(None),
            reach,
            fetch_queue_tx,
            fetch_in_queue,
            fetcher_ended,
            fetch_failures,
            cache_revision_tx,
        };
        registry
            .ensure_identity_cap()
            .expect("the test manifest holds the identity cap");
        registry
    }
}

// =============================================================================
// DISK LOAD
// =============================================================================

/// The definitions a manifest version's cache folder holds at the versions
/// its manifest pins, keyed as the registry keys them in memory.
#[derive(Debug, Default)]
pub(crate) struct PinnedEntries {
    pub(crate) caps: HashMap<String, Cap>,
    pub(crate) media: HashMap<String, StoredMediaDef>,
    pub(crate) aliases: HashMap<String, StoredAlias>,
    pub(crate) dims: HashMap<String, StoredDim>,
}

/// Read, from the cache folder `cache_dir` of manifest `manifest`, every
/// definition the manifest pins that is cached: each from the one file its
/// key and pinned defver name, so nothing at another defver, and nothing
/// another manifest version cached, is ever read. Each kind's folder is
/// listed once, and only the pins it holds an entry for are opened: a
/// manifest pins far more definitions than a cache holds.
///
/// An entry that is not there is not cached. One that is there and cannot be
/// read, does not parse, or is not the definition and defver its path names
/// is corrupt, and an error naming the file. A cap or dim that breaks the
/// definition rules was written by a capdag with other rules
/// (`capdag/docs/10-validation-rules.md`): it is dropped and left to be
/// fetched anew, naming its file in the log.
pub(crate) fn load_pinned_entries(
    cache_dir: &Path,
    manifest: &Manifest,
) -> Result<PinnedEntries, FabricRegistryError> {
    let mut entries = PinnedEntries::default();
    let held = cache::HeldEntries::list(cache_dir, "caps")?;
    for (urn, &defver) in &manifest.caps {
        let Some(path) = held.entry_path(urn, defver) else {
            continue;
        };
        let Some(entry) = cache::read_entry::<CapCacheEntry>(&path, "cap")? else {
            continue;
        };
        let cached_urn = normalize_cap_urn(&entry.definition.urn_string())
            .map_err(|e| cache::corrupt(&path, "cap", &e.to_string()))?;
        if &cached_urn != urn || entry.definition.version != defver {
            return Err(cache::corrupt(
                &path,
                "cap",
                &format!(
                    "it holds '{}' at defver {}, where '{}' at defver {} belongs",
                    cached_urn, entry.definition.version, urn, defver
                ),
            ));
        }
        if let Err(e) = crate::cap::validation::validate_cap_definition(&entry.definition) {
            tracing::warn!("dropping the cached cap {}: {}", path.display(), e);
            let _ = fs::remove_file(&path);
            continue;
        }
        entries.caps.insert(cached_urn, entry.definition);
    }
    let held = cache::HeldEntries::list(cache_dir, "media")?;
    for (urn, &defver) in &manifest.media {
        let Some(path) = held.entry_path(urn, defver) else {
            continue;
        };
        let Some(entry) = cache::read_entry::<MediaCacheEntry>(&path, "media def")? else {
            continue;
        };
        let cached_urn = normalize_media_urn(&entry.spec.urn)
            .map_err(|e| cache::corrupt(&path, "media def", &e.to_string()))?;
        if &cached_urn != urn || entry.spec.version != defver {
            return Err(cache::corrupt(
                &path,
                "media def",
                &format!(
                    "it holds '{}' at defver {}, where '{}' at defver {} belongs",
                    cached_urn, entry.spec.version, urn, defver
                ),
            ));
        }
        entries.media.insert(cached_urn, entry.spec);
    }
    let held = cache::HeldEntries::list(cache_dir, "aliases")?;
    for (name, &defver) in &manifest.aliases {
        let Some(path) = held.entry_path(name, defver) else {
            continue;
        };
        let Some(entry) = cache::read_entry::<AliasCacheEntry>(&path, "alias")? else {
            continue;
        };
        validate_fetched_alias(&entry.alias, name, defver)
            .map_err(|e| cache::corrupt(&path, "alias", &e.to_string()))?;
        entries.aliases.insert(entry.alias.name.clone(), entry.alias);
    }
    let held = cache::HeldEntries::list(cache_dir, "dims")?;
    for (name, &defver) in &manifest.dims {
        let Some(path) = held.entry_path(name, defver) else {
            continue;
        };
        let Some(entry) = cache::read_entry::<DimCacheEntry>(&path, "dim")? else {
            continue;
        };
        if &entry.dim.name != name || entry.dim.version != defver {
            return Err(cache::corrupt(
                &path,
                "dim",
                &format!(
                    "it holds '{}' at defver {}, where '{}' at defver {} belongs",
                    entry.dim.name, entry.dim.version, name, defver
                ),
            ));
        }
        if let Err(e) = entry.dim.validate() {
            tracing::warn!("dropping the cached dim {}: {}", path.display(), e);
            let _ = fs::remove_file(&path);
            continue;
        }
        entries.dims.insert(entry.dim.name.clone(), entry.dim);
    }
    Ok(entries)
}

// =============================================================================
// ATOMIC FETCH HELPERS (free functions)
// =============================================================================

/// The URL of a cap at the given defver, from the charter's `definition`
/// location, and the cache file it is kept in.
fn cap_url_and_cache_path(
    cache_dir: &Path,
    locations: &FabricLocations,
    normalized_urn: &str,
    defver: u32,
) -> (String, PathBuf) {
    (
        locations.definition("caps", &cache::key_hash(normalized_urn), defver),
        cache::entry_path(cache_dir, "caps", normalized_urn, defver),
    )
}

/// The URL of a media definition at the given defver, from the charter's
/// `definition` location, and the cache file it is kept in.
fn media_url_and_cache_path(
    cache_dir: &Path,
    locations: &FabricLocations,
    normalized_urn: &str,
    defver: u32,
) -> (String, PathBuf) {
    (
        locations.definition("media", &cache::key_hash(normalized_urn), defver),
        cache::entry_path(cache_dir, "media", normalized_urn, defver),
    )
}

/// One registry object's whole body and its status, the request repeated
/// when it fails on the way (`net_retry::retry_body`): a connection refused,
/// a timeout, a 503, or a body that broke off part-way — which a test guest's
/// manifest fetch did, failing the cartridge build it was for.
async fn fetch_body(
    client: &reqwest::Client,
    url: &str,
    label: &str,
    reach: &NetworkReach,
) -> reqwest::Result<(reqwest::StatusCode, Vec<u8>)> {
    crate::net_retry::retry_body(&crate::net_retry::RetryPolicy::default(), label, &reach.reachability, || {
        client.get(url).send()
    })
    .await
}

/// The body of one registry object — `what` at `url`, fetched for fabric
/// manifest `manifest_version`.
///
/// A success is the body. 404 or 410 is the registry's answer that it does
/// not hold the object, and only that is `NotFound`. Any other status, and a
/// fetch that got no answer, is `FetchFailed`, saying the URL, the status or
/// what happened on the connection, and the manifest version: a refused fetch
/// is never reported as a missing definition.
async fn fetch_object(
    client: &reqwest::Client,
    url: &str,
    what: &str,
    manifest_version: u32,
    reach: &NetworkReach,
) -> Result<Vec<u8>, FabricRegistryError> {
    let (status, body) = fetch_body(client, url, &format!("fetch {what}"), reach)
        .await
        .map_err(|e| {
            FabricRegistryError::FetchFailed(FetchFailure::transport(what, url, manifest_version, &e))
        })?;
    if status.is_success() {
        return Ok(body);
    }
    if matches!(status, reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::GONE) {
        return Err(FabricRegistryError::NotFound(format!(
            "the registry has no {what} for fabric manifest v{manifest_version} (HTTP {status} from {url})"
        )));
    }
    Err(FabricRegistryError::FetchFailed(FetchFailure {
        what: what.to_string(),
        url: url.to_string(),
        manifest_version,
        cause: FetchCause::Status(status.as_u16()),
    }))
}

/// A cap definition as a registry served it, for the cap `normalized_urn` at
/// `defver`: parsed, the cap and version that were asked for, then held to
/// the definition rules (`capdag/docs/10-validation-rules.md`).
///
/// The publisher holds a definition to the rules before it is served; a
/// registry is still another program's word, so it is checked on arrival and
/// never cached or returned unchecked. A registry that serves another cap,
/// or the cap at another version, is a hard error.
fn checked_cap_definition(
    body: &[u8],
    normalized_urn: &str,
    defver: u32,
) -> Result<Cap, FabricRegistryError> {
    let cap: Cap = serde_json::from_slice(body).map_err(|e| {
        FabricRegistryError::ParseError(format!("Failed to parse cap '{}': {}", normalized_urn, e))
    })?;
    if normalize_cap_urn(&cap.urn_string())? != normalized_urn {
        return Err(FabricRegistryError::ParseError(format!(
            "cap object URN '{}' does not match requested URN '{}'",
            cap.urn_string(),
            normalized_urn
        )));
    }
    if cap.version != defver {
        return Err(FabricRegistryError::ParseError(format!(
            "cap '{}' object reports version {} but manifest pins defver {}",
            normalized_urn, cap.version, defver
        )));
    }
    crate::cap::validation::validate_cap_definition(&cap)
        .map_err(|e| FabricRegistryError::ValidationError(e.to_string()))?;
    Ok(cap)
}

/// A media definition as a registry served it, for the media URN
/// `normalized_urn` at `defver`: parsed, and the definition and version that
/// were asked for. A registry that serves another definition, or this one at
/// another version, is a hard error.
fn checked_media_def(
    body: &[u8],
    normalized_urn: &str,
    defver: u32,
) -> Result<StoredMediaDef, FabricRegistryError> {
    let spec: StoredMediaDef = serde_json::from_slice(body).map_err(|e| {
        FabricRegistryError::ParseError(format!(
            "Failed to parse media def '{}': {}",
            normalized_urn, e
        ))
    })?;
    if normalize_media_urn(&spec.urn)? != normalized_urn {
        return Err(FabricRegistryError::ParseError(format!(
            "media def object URN '{}' does not match requested URN '{}'",
            spec.urn, normalized_urn
        )));
    }
    if spec.version != defver {
        return Err(FabricRegistryError::ParseError(format!(
            "media def '{}' object reports version {} but manifest pins defver {}",
            normalized_urn, spec.version, defver
        )));
    }
    Ok(spec)
}

/// Build the R2 URL for a per-alias object at the given defver. Aliases
/// are keyed by `sha256(normalized_name)`.
fn alias_url_and_cache_path(
    cache_dir: &Path,
    locations: &FabricLocations,
    normalized_name: &str,
    defver: u32,
) -> (String, PathBuf) {
    (
        locations.definition("aliases", &cache::key_hash(normalized_name), defver),
        cache::entry_path(cache_dir, "aliases", normalized_name, defver),
    )
}

/// Fetch a single alias body at its pinned defver, validate it, and cache
/// it in memory + on disk. The fetched body's `name` and `version` must
/// match what was requested (a registry that serves a mismatched object
/// is a hard error, never silently accepted), and the `target` must parse
/// as a cap or media URN.
///
/// What the fetch came to is kept in `fetch_failures`, and an alias the
/// registry has said it does not hold is answered from there
/// ([`held_absence`]).
#[allow(clippy::too_many_arguments)]
async fn fetch_one_alias(
    fetch_failures: &FetchFailures,
    client: &reqwest::Client,
    cache_dir: &Path,
    cached_aliases: &Arc<Mutex<HashMap<String, StoredAlias>>>,
    reach: &Arc<NetworkReach>,
    locations: &FabricLocations,
    cache_revision_tx: &watch::Sender<u64>,
    manifest_version: u32,
    normalized_name: &str,
    defver: u32,
) -> Result<StoredAlias, FabricRegistryError> {
    let key = FetchKey::Alias { name: normalized_name.to_string(), defver };
    if let Some(absent) = held_absence(fetch_failures, &key)? {
        return Err(absent);
    }
    let result = fetch_alias_from_registry(
        client,
        cache_dir,
        cached_aliases,
        reach,
        locations,
        cache_revision_tx,
        manifest_version,
        normalized_name,
        defver,
    )
    .await;
    note_fetch(fetch_failures, key, &result)?;
    result
}

#[allow(clippy::too_many_arguments)]
async fn fetch_alias_from_registry(
    client: &reqwest::Client,
    cache_dir: &Path,
    cached_aliases: &Arc<Mutex<HashMap<String, StoredAlias>>>,
    reach: &Arc<NetworkReach>,
    locations: &FabricLocations,
    cache_revision_tx: &watch::Sender<u64>,
    manifest_version: u32,
    normalized_name: &str,
    defver: u32,
) -> Result<StoredAlias, FabricRegistryError> {
    if let Some(refused) = reach.refusal(
        || format!("offline: cannot fetch alias '{normalized_name}'"),
        &format!("alias '{normalized_name}'"),
    ) {
        return Err(refused);
    }
    if defver < 1 {
        return Err(FabricRegistryError::NotFound(format!(
            "alias '{}' has non-positive defver {}; aliases are versioned-only",
            normalized_name, defver
        )));
    }
    let (url, cache_path) = alias_url_and_cache_path(cache_dir, locations, normalized_name, defver);
    let body = fetch_object(
        client,
        &url,
        &format!("alias '{normalized_name}' (defver {defver})"),
        manifest_version,
        reach,
    )
    .await?;
    let alias: StoredAlias = serde_json::from_slice(&body).map_err(|e| {
        FabricRegistryError::ParseError(format!(
            "Failed to parse alias '{}': {}",
            normalized_name, e
        ))
    })?;
    validate_fetched_alias(&alias, normalized_name, defver)?;
    cache_alias_entry(&alias, &cache_path, cached_aliases, cache_revision_tx)?;
    Ok(alias)
}

/// Shared validation for an alias body fetched from the registry or
/// hydrated from cache: name and version must match the request, and the
/// target must classify as a cap or media URN.
fn validate_fetched_alias(
    alias: &StoredAlias,
    expected_name: &str,
    expected_defver: u32,
) -> Result<(), FabricRegistryError> {
    if alias.name != expected_name {
        return Err(FabricRegistryError::ParseError(format!(
            "alias object name '{}' does not match requested name '{}'",
            alias.name, expected_name
        )));
    }
    if alias.version != expected_defver {
        return Err(FabricRegistryError::ParseError(format!(
            "alias '{}' object reports version {} but manifest pins defver {}",
            alias.name, alias.version, expected_defver
        )));
    }
    if classify_alias_target(&alias.target).is_none() {
        return Err(FabricRegistryError::ValidationError(format!(
            "alias '{}' target '{}' is neither a cap nor a media URN",
            alias.name, alias.target
        )));
    }
    Ok(())
}

/// Write an alias entry to the in-memory cache and the on-disk cache,
/// publishing a cache-revision bump.
fn cache_alias_entry(
    alias: &StoredAlias,
    cache_path: &Path,
    cached_aliases: &Arc<Mutex<HashMap<String, StoredAlias>>>,
    cache_revision_tx: &watch::Sender<u64>,
) -> Result<(), FabricRegistryError> {
    let mut cached_aliases = lock_cache(cached_aliases, "alias cache")?;
    let entry = AliasCacheEntry { alias: alias.clone() };
    cache::store_entry(cache_path, &entry, "alias")?;
    cached_aliases.insert(alias.name.clone(), alias.clone());
    drop(cached_aliases);
    publish_cache_revision(cache_revision_tx);
    Ok(())
}

/// Build the R2 URL for a per-dim object at the given defver. Dims are keyed
/// by `sha256(name)` and are versioned-only (defver >= 1).
fn dim_url_and_cache_path(
    cache_dir: &Path,
    locations: &FabricLocations,
    name: &str,
    defver: u32,
) -> (String, PathBuf) {
    (
        locations.definition("dims", &cache::key_hash(name), defver),
        cache::entry_path(cache_dir, "dims", name, defver),
    )
}

/// Fetch a single dim body at its pinned defver, as `fetch_dim_from_registry`
/// does, keeping what the fetch came to in `fetch_failures`: a dim the
/// registry has said it does not hold is answered from there
/// ([`held_absence`]).
#[allow(clippy::too_many_arguments)]
async fn fetch_one_dim(
    fetch_failures: &FetchFailures,
    client: &reqwest::Client,
    cache_dir: &Path,
    cached_dims: &Arc<Mutex<HashMap<String, StoredDim>>>,
    reach: &Arc<NetworkReach>,
    locations: &FabricLocations,
    cache_revision_tx: &watch::Sender<u64>,
    manifest_version: u32,
    name: &str,
    defver: u32,
) -> Result<StoredDim, FabricRegistryError> {
    let key = FetchKey::Dim { name: name.to_string(), defver };
    if let Some(absent) = held_absence(fetch_failures, &key)? {
        return Err(absent);
    }
    let result = fetch_dim_from_registry(
        client,
        cache_dir,
        cached_dims,
        reach,
        locations,
        cache_revision_tx,
        manifest_version,
        name,
        defver,
    )
    .await;
    note_fetch(fetch_failures, key, &result)?;
    result
}

/// Fetch a single dim body at its pinned defver, check it, and cache it in
/// memory and on disk. The fetched body's `name` and `version` must match
/// what was requested — a registry that serves another object is a hard
/// error, never silently accepted — and the body must hold
/// ([`StoredDim::validate`]).
#[allow(clippy::too_many_arguments)]
async fn fetch_dim_from_registry(
    client: &reqwest::Client,
    cache_dir: &Path,
    cached_dims: &Arc<Mutex<HashMap<String, StoredDim>>>,
    reach: &Arc<NetworkReach>,
    locations: &FabricLocations,
    cache_revision_tx: &watch::Sender<u64>,
    manifest_version: u32,
    name: &str,
    defver: u32,
) -> Result<StoredDim, FabricRegistryError> {
    if let Some(refused) = reach.refusal(|| format!("offline: cannot fetch dim '{name}'"), &format!("dim '{name}'")) {
        return Err(refused);
    }
    if defver < 1 {
        return Err(FabricRegistryError::NotFound(format!(
            "dim '{}' has non-positive defver {}; dims are versioned-only",
            name, defver
        )));
    }
    let (url, cache_path) = dim_url_and_cache_path(cache_dir, locations, name, defver);
    let body = fetch_object(
        client,
        &url,
        &format!("dim '{name}' (defver {defver})"),
        manifest_version,
        reach,
    )
    .await?;
    let dim = checked_dim(&body, name, defver)?;
    let mut cached_dims = lock_cache(cached_dims, "dim cache")?;
    let entry = DimCacheEntry { dim: dim.clone() };
    cache::store_entry(&cache_path, &entry, "dim")?;
    cached_dims.insert(dim.name.clone(), dim.clone());
    drop(cached_dims);
    publish_cache_revision(cache_revision_tx);
    Ok(dim)
}

/// A dim body as a registry served it, for the dim `name` at `defver`:
/// parsed (unknown fields refused), named and versioned as requested, and
/// holding ([`StoredDim::validate`]).
fn checked_dim(body: &[u8], name: &str, defver: u32) -> Result<StoredDim, FabricRegistryError> {
    let dim: StoredDim = serde_json::from_slice(body).map_err(|e| {
        FabricRegistryError::ParseError(format!("Failed to parse dim '{}': {}", name, e))
    })?;
    if dim.name != name {
        return Err(FabricRegistryError::ParseError(format!(
            "dim object name '{}' does not match requested name '{}'",
            dim.name, name
        )));
    }
    if dim.version != defver {
        return Err(FabricRegistryError::ParseError(format!(
            "dim '{}' object reports version {} but manifest pins defver {}",
            dim.name, dim.version, defver
        )));
    }
    dim.validate()
        .map_err(|e| FabricRegistryError::ValidationError(e.to_string()))?;
    Ok(dim)
}

/// Keep, of what was loaded from the disk cache, only what the pinned
/// manifest names at the version it names, and only definitions whose dims
/// all survive with them.
///
/// A definition whose dims did not survive is dropped here and fetched again,
/// with its dims, when it is next asked for — so a cached definition always
/// has its dims cached.
fn retain_pinned(
    manifest: &Manifest,
    caps: &mut HashMap<String, Cap>,
    specs: &mut HashMap<String, StoredMediaDef>,
    aliases: &mut HashMap<String, StoredAlias>,
    dims: &mut HashMap<String, StoredDim>,
) {
    caps.retain(|urn, cap| manifest.caps.get(urn).copied().unwrap_or(0) == cap.version);
    specs.retain(|urn, spec| manifest.media.get(urn).copied().unwrap_or(0) == spec.version);
    aliases.retain(|name, alias| manifest.aliases.get(name).copied().unwrap_or(0) == alias.version);
    dims.retain(|name, dim| manifest.dims.get(name).copied().unwrap_or(0) == dim.version);
    caps.retain(|_, cap| dims_resolve_in(&cap.dims, dims));
    specs.retain(|_, spec| dims_resolve_in(&spec.dims, dims));
}

/// Whether every dim `dims` names is in `cached` with the value it names.
fn dims_resolve_in(dims: &[DimRef], cached: &HashMap<String, StoredDim>) -> bool {
    dims.iter().all(|r| {
        cached
            .get(&r.dim)
            .map(|d| d.value(&r.value).is_some())
            .unwrap_or(false)
    })
}

/// Make sure every dim a definition names is cached, fetching the ones that
/// are not at the defver the manifest pins, and that each names a value the
/// dim declares. `owner` names the definition in errors. Nothing about the
/// definition itself is cached here: its fetcher caches it only once this
/// succeeds.
#[allow(clippy::too_many_arguments)]
async fn ensure_dims_cached(
    owner: &str,
    dims: &[DimRef],
    client: &reqwest::Client,
    cache_dir: &Path,
    cached_dims: &Arc<Mutex<HashMap<String, StoredDim>>>,
    manifest: &Arc<Mutex<Manifest>>,
    manifest_version: u32,
    reach: &Arc<NetworkReach>,
    locations: &FabricLocations,
    cache_revision_tx: &watch::Sender<u64>,
) -> Result<(), FabricRegistryError> {
    crate::fabric::dim::check_dim_refs(dims)
        .map_err(|e| FabricRegistryError::ValidationError(format!("{} dims: {}", owner, e)))?;
    for r in dims {
        let cached = lock_cache(cached_dims, "dim cache")?.get(&r.dim).cloned();
        let dim = match cached {
            Some(dim) => dim,
            None => {
                let defver = lock_cache(manifest, "manifest")?.dims.get(&r.dim).copied();
                let defver = defver.ok_or_else(|| {
                    FabricRegistryError::NotFound(format!(
                        "{} names dim '{}', which is not in manifest v{}",
                        owner, r.dim, manifest_version
                    ))
                })?;
                // The dim's own failure, as it is (see the media footprint
                // in `fetch_one_cap_atomic`).
                fetch_dim_from_registry(
                    client,
                    cache_dir,
                    cached_dims,
                    reach,
                    locations,
                    cache_revision_tx,
                    manifest_version,
                    &r.dim,
                    defver,
                )
                .await?
            }
        };
        if dim.value(&r.value).is_none() {
            return Err(FabricRegistryError::ValidationError(format!(
                "{} names value '{}' of dim '{}', which the dim does not declare",
                owner, r.value, r.dim
            )));
        }
    }
    Ok(())
}

/// A published media definition a cap is held with: a shape of the base of a
/// media URN the cap references.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ReferencedShape {
    /// The reference as the cap writes it, in canonical form.
    reference: String,
    /// The canonical text of the shape: the key the manifest pins and the
    /// registry serves the definition under.
    shape: String,
}

/// Every published media definition a cap definition is held with, each once:
/// the shapes of the media URNs it references — its `in=` and `out=`, every
/// arg's URN and the type it accepts (its stdin source's, or its `accepts`),
/// and every output's URN, the main one and the others alike, since each is
/// the type of a node a machine can hold. The universal type `media:` is
/// among them: the fabric defines it like any other media URN, and a node of
/// that type is drawn with its title.
///
/// A reference resolves to the definition of each shape of its
/// [`reference_base`](crate::MediaUrn::reference_base), cut by
/// [`splits`](crate::MediaUrn::splits): a cap that names
/// `media:enc=utf8;fmt=json;!ext` refines the published
/// `media:enc=utf8;fmt=json` by an absence, and one that names
/// `media:enc=utf8;text=prose|pip-requirements;!ext` names one kind for each
/// value, the prose definition and the pip requirements definition. Those are
/// the definitions the manifest pins and the registry serves. The cap keeps
/// its own URN as written.
///
/// A malformed URN means the definition is corrupt: it is an error, never a
/// URN quietly skipped.
fn referenced_media_urns(cap: &Cap) -> Result<Vec<ReferencedShape>, FabricRegistryError> {
    let mut referenced: Vec<ReferencedShape> = Vec::new();
    let mut push = |urn: &str| -> Result<(), FabricRegistryError> {
        let parsed = crate::MediaUrn::from_string(urn).map_err(|e| {
            FabricRegistryError::ParseError(format!("malformed media URN '{}': {}", urn, e))
        })?;
        for shape in parsed.reference_base().splits() {
            let shape = shape.to_string();
            if !referenced.iter().any(|r| r.shape == shape) {
                referenced.push(ReferencedShape { reference: parsed.to_string(), shape });
            }
        }
        Ok(())
    };
    push(cap.urn.in_spec())?;
    push(cap.urn.out_spec())?;
    for arg in &cap.args {
        push(&arg.media_urn)?;
        push(arg.accepted_urn())?;
    }
    for output in cap.get_outputs() {
        push(&output.media_urn)?;
    }
    Ok(referenced)
}

/// The canonical shapes of the published media definitions `cap` is held
/// with, each once, by the rule of [`referenced_media_urns`]: the keys a
/// manifest must pin for the cap to be held, abstract caps and concrete alike.
pub fn held_with_shapes(cap: &Cap) -> Result<Vec<String>, FabricRegistryError> {
    Ok(referenced_media_urns(cap)?.into_iter().map(|referenced| referenced.shape).collect())
}

/// Atomic cap fetcher. Fetches the cap body, then ensures every media URN
/// it references is in the media cache. Caches the cap only on full
/// success; otherwise returns `Err` and writes nothing.
///
/// At pin >= 1 the referenced media URN footprint is resolved against
/// the manifest so each referenced URN is fetched at its pinned defver.
/// If a referenced URN is absent from the manifest the fetch fails —
/// snapshots are required to be self-consistent.
///
/// What the fetch came to is kept in `fetch_failures`, and a cap the registry
/// has said it does not hold is answered from there ([`held_absence`]).
#[allow(clippy::too_many_arguments)]
async fn fetch_one_cap_atomic(
    fetch_failures: &FetchFailures,
    client: &reqwest::Client,
    cache_dir: &Path,
    cached_caps: &Arc<Mutex<HashMap<String, Cap>>>,
    cached_media_defs: &Arc<Mutex<HashMap<String, StoredMediaDef>>>,
    cached_dims: &Arc<Mutex<HashMap<String, StoredDim>>>,
    manifest: &Arc<Mutex<Manifest>>,
    reach: &Arc<NetworkReach>,
    locations: &FabricLocations,
    manifest_version: u32,
    cache_revision_tx: &watch::Sender<u64>,
    normalized_urn: &str,
    defver: u32,
) -> Result<Cap, FabricRegistryError> {
    let key = FetchKey::Cap { urn: normalized_urn.to_string(), defver };
    if let Some(absent) = held_absence(fetch_failures, &key)? {
        return Err(absent);
    }
    let result = fetch_cap_from_registry(
        fetch_failures,
        client,
        cache_dir,
        cached_caps,
        cached_media_defs,
        cached_dims,
        manifest,
        reach,
        locations,
        manifest_version,
        cache_revision_tx,
        normalized_urn,
        defver,
    )
    .await;
    note_fetch(fetch_failures, key, &result)?;
    result
}

#[allow(clippy::too_many_arguments)]
async fn fetch_cap_from_registry(
    fetch_failures: &FetchFailures,
    client: &reqwest::Client,
    cache_dir: &Path,
    cached_caps: &Arc<Mutex<HashMap<String, Cap>>>,
    cached_media_defs: &Arc<Mutex<HashMap<String, StoredMediaDef>>>,
    cached_dims: &Arc<Mutex<HashMap<String, StoredDim>>>,
    manifest: &Arc<Mutex<Manifest>>,
    reach: &Arc<NetworkReach>,
    locations: &FabricLocations,
    manifest_version: u32,
    cache_revision_tx: &watch::Sender<u64>,
    normalized_urn: &str,
    defver: u32,
) -> Result<Cap, FabricRegistryError> {
    if let Some(refused) = reach.refusal(
        || format!("Network access blocked by policy — cannot fetch cap '{normalized_urn}'"),
        &format!("cap '{normalized_urn}'"),
    ) {
        return Err(refused);
    }

    let (url, cache_file) = cap_url_and_cache_path(cache_dir, locations, normalized_urn, defver);

    let body = fetch_object(
        client,
        &url,
        &format!("cap '{normalized_urn}' (defver {defver})"),
        manifest_version,
        reach,
    )
    .await?;
    let cap = checked_cap_definition(&body, normalized_urn, defver)?;

    let referenced = referenced_media_urns(&cap)?;

    for ReferencedShape { reference, shape: media_urn } in &referenced {
        if lock_cache(cached_media_defs, "media cache")?.contains_key(media_urn) {
            continue;
        }
        // Resolve the referenced media URN's defver under the manifest.
        let held = lock_cache(manifest, "manifest")?.media.get(media_urn).copied();
        let Some(media_defver) = held else {
            return Err(FabricRegistryError::NotFound(format!(
                "cap '{}' references media URN '{}', whose shape '{}' is not in manifest v{}",
                normalized_urn, reference, media_urn, manifest_version
            )));
        };
        if let Err(e) = fetch_one_media_def(
            fetch_failures,
            client,
            cache_dir,
            cached_media_defs,
            cached_dims,
            manifest,
            manifest_version,
            reach,
            locations,
            cache_revision_tx,
            media_urn,
            media_defver,
        )
        .await
        {
            tracing::warn!(
                target: "capdag::fabric::registry",
                cap_urn = %normalized_urn,
                missing_media_urn = %media_urn,
                error = %e,
                "Aborting cap cache write: a referenced media def could not be fetched. \
                 The cap is NOT cached so the next attempt re-tries cleanly."
            );
            // The media def's own failure, as it is: a refused fetch stays a
            // refused fetch, and only the registry's 404 is a NotFound.
            return Err(e);
        }
    }

    // Every dim the cap names, at its pinned version, with the value named.
    ensure_dims_cached(
        &format!("cap '{}'", normalized_urn),
        &cap.dims,
        client,
        cache_dir,
        cached_dims,
        manifest,
        manifest_version,
        reach,
        locations,
        cache_revision_tx,
    )
    .await?;

    // All referenced media defs and dims in cache. Write the cap.
    let mut cached_caps = lock_cache(cached_caps, "cap cache")?;
    let cache_entry = CapCacheEntry { definition: cap.clone() };
    cache::store_entry(&cache_file, &cache_entry, "cap")?;
    cached_caps.insert(normalized_urn.to_string(), cap.clone());
    drop(cached_caps);
    publish_cache_revision(cache_revision_tx);

    Ok(cap)
}

/// Atomic media-def fetcher: the media def is cached only once every dim it
/// names is cached (see `ensure_dims_cached`).
///
/// What the fetch came to is kept in `fetch_failures`, and a media def the
/// registry has said it does not hold is answered from there
/// ([`held_absence`]).
#[allow(clippy::too_many_arguments)]
async fn fetch_one_media_def(
    fetch_failures: &FetchFailures,
    client: &reqwest::Client,
    cache_dir: &Path,
    cached_media_defs: &Arc<Mutex<HashMap<String, StoredMediaDef>>>,
    cached_dims: &Arc<Mutex<HashMap<String, StoredDim>>>,
    manifest: &Arc<Mutex<Manifest>>,
    manifest_version: u32,
    reach: &Arc<NetworkReach>,
    locations: &FabricLocations,
    cache_revision_tx: &watch::Sender<u64>,
    normalized_urn: &str,
    defver: u32,
) -> Result<StoredMediaDef, FabricRegistryError> {
    let key = FetchKey::Media { urn: normalized_urn.to_string(), defver };
    if let Some(absent) = held_absence(fetch_failures, &key)? {
        return Err(absent);
    }
    let result = fetch_media_def_from_registry(
        client,
        cache_dir,
        cached_media_defs,
        cached_dims,
        manifest,
        manifest_version,
        reach,
        locations,
        cache_revision_tx,
        normalized_urn,
        defver,
    )
    .await;
    note_fetch(fetch_failures, key, &result)?;
    result
}

#[allow(clippy::too_many_arguments)]
async fn fetch_media_def_from_registry(
    client: &reqwest::Client,
    cache_dir: &Path,
    cached_media_defs: &Arc<Mutex<HashMap<String, StoredMediaDef>>>,
    cached_dims: &Arc<Mutex<HashMap<String, StoredDim>>>,
    manifest: &Arc<Mutex<Manifest>>,
    manifest_version: u32,
    reach: &Arc<NetworkReach>,
    locations: &FabricLocations,
    cache_revision_tx: &watch::Sender<u64>,
    normalized_urn: &str,
    defver: u32,
) -> Result<StoredMediaDef, FabricRegistryError> {
    if let Some(refused) = reach.refusal(
        || format!("Network access blocked by policy — cannot fetch media def '{normalized_urn}'"),
        &format!("media def '{normalized_urn}'"),
    ) {
        return Err(refused);
    }

    let (url, cache_file) = media_url_and_cache_path(cache_dir, locations, normalized_urn, defver);

    let body = fetch_object(
        client,
        &url,
        &format!("media def '{normalized_urn}' (defver {defver})"),
        manifest_version,
        reach,
    )
    .await?;
    let spec = checked_media_def(&body, normalized_urn, defver)?;

    ensure_dims_cached(
        &format!("media def '{}'", normalized_urn),
        &spec.dims,
        client,
        cache_dir,
        cached_dims,
        manifest,
        manifest_version,
        reach,
        locations,
        cache_revision_tx,
    )
    .await?;

    let mut cached_media_defs = lock_cache(cached_media_defs, "media cache")?;
    let cache_entry = MediaCacheEntry { spec: spec.clone() };
    cache::store_entry(&cache_file, &cache_entry, "media def")?;
    cached_media_defs.insert(normalized_urn.to_string(), spec.clone());
    drop(cached_media_defs);
    publish_cache_revision(cache_revision_tx);
    Ok(spec)
}

/// What the media definitions of a manifest are, worked out from their URNs:
/// its file types and its live feeds, each a definition's URN with its pinned
/// defver, in URN order.
///
/// - `file_types` are the definitions whose URN carries the `ext=` file-type
///   tag. A definition is a file type when it lists extensions, and every
///   definition that lists extensions carries an `ext` value (a definition's
///   extensions are its file-type value's), so reading only these drops none.
/// - `live_feeds` are the definitions in the live reference family, whose URN
///   carries the `live` marker ([`crate::MediaUrn::is_live_feed`]). No cap
///   names them, so only the manifest can say which they are.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct MediaIndex {
    pub(crate) file_types: Vec<(String, u32)>,
    pub(crate) live_feeds: Vec<(String, u32)>,
}

/// The [`MediaIndex`] of `manifest`, worked out by parsing every media URN it
/// names, once each. A manifest entry that is no media URN is an error naming
/// it: neither list could be told without it.
fn derive_media_index(manifest: &Manifest) -> Result<MediaIndex, FabricRegistryError> {
    let mut file_types = Vec::new();
    let mut live_feeds = Vec::new();
    for (urn, defver) in manifest.media.iter() {
        let parsed = crate::MediaUrn::from_string(urn).map_err(|e| {
            FabricRegistryError::ParseError(format!(
                "manifest v{} names '{urn}' as a media definition, and it is no media URN: {e}",
                manifest.version
            ))
        })?;
        if parsed.get_tag("ext").is_some() {
            file_types.push((urn.clone(), *defver));
        }
        if parsed.is_live_feed() {
            live_feeds.push((urn.clone(), *defver));
        }
    }
    file_types.sort();
    live_feeds.sort();
    Ok(MediaIndex { file_types, live_feeds })
}

/// The media index of a manifest, as it is kept beside it
/// ([`cache::MEDIA_INDEX_FILE`]): worked out from the manifest file whose
/// bytes hash to `manifest_sha256`.
#[derive(Debug, Serialize, Deserialize)]
struct KeptMediaIndex {
    manifest_sha256: String,
    file_types: Vec<(String, u32)>,
    live_feeds: Vec<(String, u32)>,
}

/// An extension's file media definitions in the structural order of their
/// URNs ([`crate::MediaUrn::structural_cmp`]), each kept once up to
/// equivalence: the order a file's candidates are judged in, so which of two
/// equally specific types a host that cannot ask takes is decided by what
/// their URNs say, never by how they are spelled. A definition whose URN does
/// not parse is the error naming it.
fn in_structural_order(defs: Vec<StoredMediaDef>) -> Result<Vec<StoredMediaDef>, FabricRegistryError> {
    let mut parsed: Vec<(crate::MediaUrn, StoredMediaDef)> = Vec::with_capacity(defs.len());
    for def in defs {
        let urn = crate::MediaUrn::from_string(&def.urn).map_err(|e| {
            FabricRegistryError::ParseError(format!(
                "the media definition '{}' is not a media URN: {}",
                def.urn, e
            ))
        })?;
        parsed.push((urn, def));
    }
    parsed.sort_by(|a, b| a.0.structural_cmp(&b.0));
    parsed.dedup_by(|a, b| a.0.is_equivalent(&b.0));
    Ok(parsed.into_iter().map(|(_, def)| def).collect())
}

/// The media index of `manifest` ([`MediaIndex`]), in the cache folder
/// `cache_dir` of its version. `manifest_file` is the cached manifest file
/// `manifest` was read from, `None` for a manifest made in memory.
///
/// Working it out parses every media URN the manifest names (32,933 in
/// manifest 19), which a command that reads a file or plans from a live feed
/// would otherwise pay on every run. So it is kept beside the manifest file,
/// with the hash of its bytes, and read back while that file is unchanged; a
/// manifest fetched again has other bytes and its index is worked out afresh.
/// A kept index that cannot be read is an error naming its file. A manifest
/// with no file keeps nothing.
fn media_index_of(
    cache_dir: &Path,
    manifest_file: Option<&Path>,
    manifest: &Manifest,
) -> Result<MediaIndex, FabricRegistryError> {
    let Some(manifest_file) = manifest_file else {
        return derive_media_index(manifest);
    };
    let manifest_sha256 = manifest_file_sha256(manifest_file)?;
    let kept_file = cache_dir.join(cache::MEDIA_INDEX_FILE);
    if let Some(kept) = cache::read_entry::<KeptMediaIndex>(&kept_file, "media index")? {
        if kept.manifest_sha256 == manifest_sha256 {
            return Ok(MediaIndex { file_types: kept.file_types, live_feeds: kept.live_feeds });
        }
    }
    let index = derive_media_index(manifest)?;
    cache::store_entry(
        &kept_file,
        &KeptMediaIndex {
            manifest_sha256,
            file_types: index.file_types.clone(),
            live_feeds: index.live_feeds.clone(),
        },
        "media index",
    )?;
    Ok(index)
}

/// The hash a manifest file's bytes are kept under: what the media index and
/// the ends-on answers kept beside it were worked out from.
fn manifest_file_sha256(manifest_file: &Path) -> Result<String, FabricRegistryError> {
    use sha2::{Digest, Sha256};
    let bytes = fs::read(manifest_file).map_err(|e| {
        FabricRegistryError::CacheError(format!(
            "the cached manifest {} cannot be read: {e}",
            manifest_file.display()
        ))
    })?;
    Ok(format!("{:x}", Sha256::digest(&bytes)))
}

#[cfg(test)]
thread_local! {
    /// How many times [`published_media`] has parsed a manifest's media on
    /// this thread.
    static PUBLISHED_MEDIA_PARSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// How many times a manifest's published media were parsed on this thread:
/// what a test of the kept ends-on answers counts.
#[cfg(test)]
pub(crate) fn published_media_parses() -> usize {
    PUBLISHED_MEDIA_PARSES.with(|parses| parses.get())
}

/// The media `manifest` publishes that a node may end on: every one it names
/// but `media:`, which takes anything and names no definition, in structural
/// order, the order the proved `endsOn` takes the first match in. A manifest
/// entry that is no media URN is an error naming it.
fn published_media(manifest: &Manifest) -> Result<Vec<crate::MediaUrn>, FabricRegistryError> {
    #[cfg(test)]
    PUBLISHED_MEDIA_PARSES.with(|parses| parses.set(parses.get() + 1));
    let mut published = Vec::with_capacity(manifest.media.len());
    for urn in manifest.media.keys() {
        let parsed = crate::MediaUrn::from_string(urn).map_err(|e| {
            FabricRegistryError::ParseError(format!(
                "manifest v{} names '{urn}' as a media definition, and it is no media URN: {e}",
                manifest.version
            ))
        })?;
        if !parsed.is_top() {
            published.push(parsed);
        }
    }
    published.sort();
    Ok(published)
}

/// What the proved `endsOn` answered for the graph nodes asked about, against
/// the media a manifest publishes ([`published_media`]): for each node, the
/// published definition it ends on for each of its parts, or `None` when one
/// of its parts is no published definition. One registry holds them for the
/// manifest it is pinned at.
#[derive(Debug)]
pub(crate) struct PublishedEnds {
    /// The file the answers are kept in and the hash of the manifest file
    /// they are worked out from; `None` for a manifest made in memory, whose
    /// answers are kept nowhere.
    kept: Option<(PathBuf, String)>,
    answers: HashMap<crate::MediaUrn, Option<Vec<crate::MediaUrn>>>,
    /// The manifest's published media, once a node not answered yet needed
    /// them.
    published: Option<Vec<crate::MediaUrn>>,
}

/// The ends-on answers of a manifest, as they are kept beside it
/// ([`cache::ENDS_ON_FILE`]): worked out from the manifest file whose bytes
/// hash to `manifest_sha256`, each node and definition by its URN. A node
/// that ends on nothing is `null`.
#[derive(Debug, Serialize, Deserialize)]
struct KeptEndsOn {
    manifest_sha256: String,
    ends_on: std::collections::BTreeMap<String, Option<Vec<String>>>,
}

/// The ends-on answers kept for the manifest file `manifest_file`, in the
/// cache folder `cache_dir` of its version: those kept for its bytes, or
/// none when nothing is kept for them (none kept yet, or kept for a manifest
/// fetched before). Kept answers that cannot be read, or that name what is no
/// media URN, are an error naming their file. A manifest with no file keeps
/// nothing.
fn kept_published_ends(
    cache_dir: &Path,
    manifest_file: Option<&Path>,
) -> Result<PublishedEnds, FabricRegistryError> {
    let mut held = PublishedEnds { kept: None, answers: HashMap::new(), published: None };
    let Some(manifest_file) = manifest_file else {
        return Ok(held);
    };
    let manifest_sha256 = manifest_file_sha256(manifest_file)?;
    let kept_file = cache_dir.join(cache::ENDS_ON_FILE);
    if let Some(kept) = cache::read_entry::<KeptEndsOn>(&kept_file, "ends-on answers")? {
        if kept.manifest_sha256 == manifest_sha256 {
            let parse = |urn: &str| {
                crate::MediaUrn::from_string(urn).map_err(|e| {
                    cache::corrupt(&kept_file, "ends-on answers", &format!("'{urn}' is no media URN: {e}"))
                })
            };
            for (node, ends) in &kept.ends_on {
                let ends = match ends {
                    Some(ends) => Some(ends.iter().map(|end| parse(end)).collect::<Result<Vec<_>, _>>()?),
                    None => None,
                };
                held.answers.insert(parse(node)?, ends);
            }
        }
    }
    held.kept = Some((kept_file, manifest_sha256));
    Ok(held)
}

/// Each of `nodes` that ends on the media `manifest` publishes, with what
/// the proved `endsOn` answers for it, as [`FabricRegistry::nodes_ending_on_published`]
/// gives them. `held` is what the registry holds of the answers, read from
/// the cache folder `cache_dir` the first time ([`kept_published_ends`]);
/// `manifest_file` is the cached manifest file `manifest` was read from.
///
/// A node with no answer yet (none was asked about before, or a cartridge
/// installed since brings it) is answered by the model against the
/// manifest's published media, parsed once, and every answer is then kept
/// beside the manifest file, replacing the file whole: a reader sees the
/// answers before or after, never part of them. Two commands keeping answers
/// at once may each keep only their own: a node whose answer is lost is
/// worked out again when it is next asked about. Working answers out parses
/// every media URN the manifest names (32,874 in manifest 21) and matches
/// each node's parts against them, which a command that builds a graph would
/// otherwise pay on every run.
fn published_ends_of(
    cache_dir: &Path,
    manifest_file: Option<&Path>,
    manifest: &Manifest,
    held: &mut Option<PublishedEnds>,
    nodes: &HashSet<crate::MediaUrn>,
) -> Result<HashMap<crate::MediaUrn, Vec<crate::MediaUrn>>, FabricRegistryError> {
    if held.is_none() {
        *held = Some(kept_published_ends(cache_dir, manifest_file)?);
    }
    let held = held.as_mut().expect("the answers were just read");
    let mut answered_now = false;
    for node in nodes {
        if held.answers.contains_key(node) {
            continue;
        }
        if held.published.is_none() {
            held.published = Some(published_media(manifest)?);
        }
        let published = held.published.as_deref().expect("the published media were just parsed");
        held.answers.insert(node.clone(), node.ends_on(published));
        answered_now = true;
    }
    if answered_now {
        if let Some((kept_file, manifest_sha256)) = &held.kept {
            let kept = KeptEndsOn {
                manifest_sha256: manifest_sha256.clone(),
                ends_on: held
                    .answers
                    .iter()
                    .map(|(node, ends)| {
                        (node.to_string(), ends.as_ref().map(|ends| ends.iter().map(|end| end.to_string()).collect()))
                    })
                    .collect(),
            };
            cache::store_entry(kept_file, &kept, "ends-on answers")?;
        }
    }
    Ok(nodes
        .iter()
        .filter_map(|node| {
            let ends = held.answers.get(node).cloned().flatten()?;
            Some((node.clone(), ends))
        })
        .collect())
}

/// Refuse a manifest that pins a cap, media def, alias or dim at defver 0:
/// every definition a registry serves is at version 1 or later, so a 0 names
/// nothing a reader could fetch.
fn check_manifest_defvers(manifest: &Manifest) -> Result<(), FabricRegistryError> {
    let pins = manifest
        .caps
        .iter()
        .chain(manifest.media.iter())
        .chain(manifest.aliases.iter())
        .chain(manifest.dims.iter());
    for (name, &defver) in pins {
        if defver == 0 {
            return Err(FabricRegistryError::ParseError(format!(
                "manifest v{} pins '{}' at 0, which is no definition version",
                manifest.version, name
            )));
        }
    }
    Ok(())
}

/// Manifest bootstrap, in the cache folder `cache_dir` of manifest
/// `version`. Tries the cached manifest first; falls back to a blocking
/// network GET; if neither produces a manifest, returns an error. A cached
/// manifest that does not parse, or is another version's, is corrupt: an
/// error naming its file. A manifest, cached or fetched, that pins anything
/// at defver 0 is refused (`check_manifest_defvers`).
async fn load_or_fetch_manifest(
    cache_dir: &Path,
    client: &reqwest::Client,
    locations: &FabricLocations,
    version: u32,
    bypass_cache: bool,
    reach: &NetworkReach,
) -> Result<Manifest, FabricRegistryError> {
    let cache_file = cache_dir.join(cache::MANIFEST_FILE);
    // In bypass mode skip the cached manifest entirely and fetch fresh — the
    // fresh copy still writes through below so later cached reads are current.
    if !bypass_cache {
        if let Some(m) = cache::read_entry::<Manifest>(&cache_file, "manifest")? {
            if m.version != version {
                return Err(cache::corrupt(
                    &cache_file,
                    "manifest",
                    &format!("it is manifest {}, in the folder of manifest {}", m.version, version),
                ));
            }
            check_manifest_defvers(&m)?;
            return Ok(m);
        }
    }

    let url = locations.manifest(version);
    let body = fetch_object(client, &url, &format!("manifest v{version}"), version, reach).await?;
    let manifest: Manifest = serde_json::from_slice(&body).map_err(|e| {
        FabricRegistryError::ParseError(format!("Failed to parse manifest v{}: {}", version, e))
    })?;
    if manifest.version != version {
        return Err(FabricRegistryError::ParseError(format!(
            "Manifest fetched as v{} reports version {}",
            version, manifest.version
        )));
    }
    check_manifest_defvers(&manifest)?;
    cache::write_atomically(&cache_file, &body)?;
    Ok(manifest)
}

/// The charter of a fabric published at `anchor` the way the publisher lays a
/// fabric out (`fabric/src/fabric.js`). For a registry that is never fetched:
/// the test constructors, and tests of where things are.
pub(crate) fn publisher_layout_charter(anchor: &str) -> Charter {
    Charter {
        format: crate::bifaci::trust::CHARTER_FORMAT.to_string(),
        anchor: anchor.to_string(),
        kind: RegistryKind::Fabric.wire_name().to_string(),
        slug: "test-fabric".to_string(),
        environment: "prod".to_string(),
        experiment: None,
        locations: [
            ("manifest", format!("{anchor}/manifest/{{manifest_version}}.json")),
            ("latest", format!("{anchor}/manifest/latest.json")),
            ("definition", format!("{anchor}/{{kind}}/{{urn_hash}}/{{version}}.json")),
        ]
        .into_iter()
        .map(|(name, url)| (name.to_string(), url))
        .collect(),
        fields: [(crate::bifaci::trust::FABRIC_FIELD.to_string(), None)].into_iter().collect(),
        issued_at: 0,
        not_after: None,
    }
}

/// The locations of a fabric published at `anchor` in the publisher's layout.
#[cfg(test)]
pub(crate) fn layout_locations(anchor: &str) -> FabricLocations {
    FabricLocations::from_charter(&publisher_layout_charter(anchor)).expect("a fabric charter")
}

/// The charter of the fabric `anchor` names stored in the cache, when one is
/// and it verifies. Nothing is fetched.
fn stored_charter(capdag_cache: &Path, anchor: &str, trust: &CharterTrust, now: u64) -> Option<VerifiedCharter> {
    let entries = fs::read_dir(capdag_cache).ok()?;
    for entry in entries.flatten() {
        let folder = entry.path();
        if !folder.join(mg_srel::CHARTER_FILE).is_file() {
            continue;
        }
        match crate::bifaci::charter::verify_stored(&folder, trust, RegistryKind::Fabric, None, now) {
            Ok(verified) if verified.charter.anchor == anchor => return Some(verified),
            Ok(_) => {}
            Err(e) => tracing::warn!("the charter stored in {:?} is not used: {}", folder, e),
        }
    }
    None
}

/// The verified charter of the fabric registry at `anchor`.
///
/// A fabric's contents carry no signature, so no content environment is
/// expected of its charter: any chartered fabric can be resolved against
/// (`capdag --fabric`), and what keeps one client's registries on one fabric is
/// each cartridge registry's charter naming it.
///
/// The cached one, when a folder under `capdag_cache` holds a charter for this
/// anchor that still verifies — so an offline client keeps its fabric. Else,
/// or when the cache is bypassed, the charter is fetched from the anchor and
/// stored in the folder its slug names. A stored charter that no longer
/// verifies (its certificate expired at a key rotation, say) is not used; the
/// registry's current one is fetched in its place.
async fn resolve_charter(
    client: &reqwest::Client,
    capdag_cache: &Path,
    anchor: &str,
    bypass_cache: bool,
    trust: &CharterTrust,
    now: u64,
) -> Result<VerifiedCharter, FabricRegistryError> {
    if !bypass_cache {
        if let Some(verified) = stored_charter(capdag_cache, anchor, trust, now) {
            return Ok(verified);
        }
    }
    let verified = fetch_charter(client, anchor, trust, now).await?;
    store_charter(&verified, &capdag_cache.join(&verified.charter.slug), anchor)?;
    Ok(verified)
}

/// The charter of the fabric registry at `anchor`, fetched and verified, and
/// not stored.
async fn fetch_charter(
    client: &reqwest::Client,
    anchor: &str,
    trust: &CharterTrust,
    now: u64,
) -> Result<VerifiedCharter, FabricRegistryError> {
    crate::bifaci::charter::fetch(client, anchor, trust, RegistryKind::Fabric, None, now)
        .await
        .map_err(|e| FabricRegistryError::Charter(e.to_string()))
}

/// Keep `verified`, the charter of the fabric registry at `anchor`, in its
/// registry's folder `folder`.
fn store_charter(verified: &VerifiedCharter, folder: &Path, anchor: &str) -> Result<(), FabricRegistryError> {
    mg_srel::store(verified, folder).map_err(|e| {
        FabricRegistryError::CacheError(format!(
            "Failed to store the charter of {} in {:?}: {}",
            anchor, folder, e
        ))
    })
}

/// A registry is pinned at manifest 1 or later: version 0 names no manifest.
fn check_pinnable(manifest_version: u32) -> Result<(), FabricRegistryError> {
    if manifest_version == 0 {
        return Err(FabricRegistryError::ValidationError(
            "fabric manifest version 0 names no manifest; a registry is pinned at 1 or later".to_string(),
        ));
    }
    Ok(())
}

/// The HTTP client a registry fetches its charter, manifest and definitions
/// through.
fn registry_client() -> Result<reqwest::Client, FabricRegistryError> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| FabricRegistryError::HttpError(format!("Failed to create HTTP client: {}", e)))
}

/// A refresh of one manifest version's cache folder, `target`, fetched whole
/// into a folder of its own beside it, `staging` (`.v<N>.refresh-<pid>-<n>`,
/// on the same file system, so it is moved in place by renames alone).
///
/// [`StagedRefresh::fetch`] opens a registry on the empty staging folder and
/// fetches into it what [`FabricRegistry::cache_for_offline`] keeps: the
/// manifest and every cap, file type, live feed, alias and dim, with what each
/// cap names. Nothing of `target` is touched until that has all come;
/// [`StagedRefresh::replace`] then moves it over the cache. A refresh that
/// does not reach `replace` (it failed, or the caller stopped) removes its
/// staging folder when dropped, and the cache stays as it was. One a killed
/// process left is never read; `capdag cache clear` removes it.
pub(crate) struct StagedRefresh {
    staging: PathBuf,
    target: PathBuf,
    charter: Arc<VerifiedCharter>,
}

/// Tells apart the refreshes one process stages at once.
static STAGED_REFRESHES: AtomicUsize = AtomicUsize::new(0);

/// The prefix of the staging folders of manifest version folder `version`
/// (`v<N>`), in its registry's folder.
fn refresh_prefix(version: &str) -> String {
    format!(".{version}.refresh-")
}

impl StagedRefresh {
    /// Fetch the registry `charter` describes, at `manifest_version`, whole
    /// into a staging folder beside `target`. The error is the first thing
    /// that kept the fetch from being whole; the staging folder is removed
    /// with it.
    pub(crate) async fn fetch(
        config: RegistryConfig,
        manifest_version: u32,
        client: reqwest::Client,
        charter: VerifiedCharter,
        target: &Path,
    ) -> Result<Self, FabricRegistryError> {
        let (Some(registry_dir), Some(version)) = (target.parent(), target.file_name().and_then(|n| n.to_str()))
        else {
            return Err(FabricRegistryError::CacheError(format!(
                "the cache folder {} has no registry folder to stage a refresh in",
                target.display()
            )));
        };
        let staging = registry_dir.join(format!(
            "{}{}-{}",
            refresh_prefix(version),
            std::process::id(),
            STAGED_REFRESHES.fetch_add(1, Ordering::Relaxed)
        ));
        // A folder of this name is one a killed process with the same id
        // left: nothing is reading it.
        remove_shared(&staging)?;
        fs::create_dir_all(&staging).map_err(|e| {
            FabricRegistryError::CacheError(format!(
                "Failed to create the refresh folder {}: {e}",
                staging.display()
            ))
        })?;
        let staged = Self { staging, target: target.to_path_buf(), charter: Arc::new(charter) };
        let registry = FabricRegistry::open_in(
            config.with_bypass_cache(true),
            manifest_version,
            client,
            Arc::clone(&staged.charter),
            staged.staging.clone(),
        )
        .await?;
        registry.cache_for_offline().await?;
        Ok(staged)
    }

    /// The charter the refresh was fetched under.
    pub(crate) fn charter(&self) -> &VerifiedCharter {
        &self.charter
    }

    /// Put what was fetched in place of the cache, in three steps, each of
    /// which leaves a cache that reads a whole fabric if the process is killed
    /// after it:
    ///
    /// 1. [`Self::move_entries`]: every file but the manifest is moved over the
    ///    one of its name. The manifest in place is still the one the cache
    ///    had, and every entry it pins is still there: an entry is filed under
    ///    its definition version, so a pin the new manifest moved to another
    ///    version is a file beside the old one, and an entry replaced under
    ///    the same version is that definition as the registry now serves it.
    ///    The media index carries the hash of the manifest it was worked out
    ///    from, so beside the old manifest it is worked out again.
    /// 2. [`Self::move_manifest`]: the new manifest, whose every entry is
    ///    now in place.
    /// 3. Every file of the cache the refresh did not bring is removed —
    ///    except temporary files, which a peer may be writing at that moment —
    ///    with the hash folders left empty, and the older shared layout's
    ///    folders; then the refresh's own folder.
    ///
    /// A reader meanwhile finds each entry old or new, never missing or part
    /// of one. Answers the cache folder.
    pub(crate) fn replace(self) -> Result<PathBuf, FabricRegistryError> {
        let mut staged: HashSet<PathBuf> = self.move_entries()?.into_iter().collect();
        self.move_manifest()?;
        staged.insert(PathBuf::from(cache::MANIFEST_FILE));
        prune_unstaged(&self.target, &staged)?;
        if let Some(registry_dir) = self.target.parent() {
            remove_legacy_folders(registry_dir)?;
        }
        fs::remove_dir_all(&self.staging).map_err(|e| {
            FabricRegistryError::CacheError(format!(
                "Failed to remove the refresh folder {}: {e}",
                self.staging.display()
            ))
        })?;
        Ok(self.target.clone())
    }

    /// Move every file the refresh fetched but its manifest over the one of
    /// its name in the cache. A refresh folder that holds no manifest is no
    /// whole fetch, and nothing is moved. Answers the files moved, by their
    /// paths in the cache folder.
    pub(crate) fn move_entries(&self) -> Result<Vec<PathBuf>, FabricRegistryError> {
        let manifest = Path::new(cache::MANIFEST_FILE);
        let mut staged = Vec::new();
        files_under(&self.staging, Path::new(""), &mut staged)?;
        if !staged.iter().any(|file| file == manifest) {
            return Err(FabricRegistryError::CacheError(format!(
                "the refresh folder {} holds no manifest",
                self.staging.display()
            )));
        }
        staged.retain(|file| file != manifest);
        for file in &staged {
            self.move_over(file)?;
        }
        Ok(staged)
    }

    /// Move the refresh's manifest over the cache's.
    pub(crate) fn move_manifest(&self) -> Result<(), FabricRegistryError> {
        self.move_over(Path::new(cache::MANIFEST_FILE))
    }

    /// Move the file at `file` in the refresh folder over the file at `file`
    /// in the cache folder.
    fn move_over(&self, file: &Path) -> Result<(), FabricRegistryError> {
        let (from, to) = (self.staging.join(file), self.target.join(file));
        if let Some(folder) = to.parent() {
            fs::create_dir_all(folder).map_err(|e| {
                FabricRegistryError::CacheError(format!("Failed to create cache directory {}: {e}", folder.display()))
            })?;
        }
        crate::cache_file::rename_over(&from, &to).map_err(|e| {
            FabricRegistryError::CacheError(format!("Failed to move {} over {}: {e}", from.display(), to.display()))
        })
    }
}

impl Drop for StagedRefresh {
    fn drop(&mut self) {
        match fs::remove_dir_all(&self.staging) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => tracing::warn!(
                "the refresh folder {} could not be removed: {error}; `capdag cache clear` removes it",
                self.staging.display()
            ),
        }
    }
}

/// Every file in the folder `relative` names under `root`, and in the
/// folders in it, by its path relative to `root`.
fn files_under(root: &Path, relative: &Path, files: &mut Vec<PathBuf>) -> Result<(), FabricRegistryError> {
    let folder = root.join(relative);
    let entries = fs::read_dir(&folder).map_err(|e| {
        FabricRegistryError::CacheError(format!("Failed to read cache directory {}: {e}", folder.display()))
    })?;
    for entry in entries {
        let entry = entry.map_err(|e| {
            FabricRegistryError::CacheError(format!("Failed to read cache directory {}: {e}", folder.display()))
        })?;
        let path = relative.join(entry.file_name());
        if entry.path().is_dir() {
            files_under(root, &path, files)?;
        } else {
            files.push(path);
        }
    }
    Ok(())
}

/// Whether `name` is a temporary file a writer puts an entry in before it
/// renames it in place ([`crate::cache_file::write_atomically`]).
fn is_temporary(name: &str) -> bool {
    name.starts_with('.') && name.ends_with(".tmp")
}

/// Remove from the cache folder `version_dir` every file a refresh did not
/// bring (`staged`, relative to it) — the ones of the manifest it replaced,
/// and the answers worked out from that manifest — leaving temporary files,
/// and every hash folder left empty.
fn prune_unstaged(version_dir: &Path, staged: &HashSet<PathBuf>) -> Result<(), FabricRegistryError> {
    let unstaged = |relative: &Path| !staged.contains(relative);
    for entry in read_cache_folder(version_dir)? {
        let name = entry.file_name();
        if !entry.path().is_dir() && !is_temporary(&name.to_string_lossy()) && unstaged(Path::new(&name)) {
            remove_shared(&entry.path())?;
        }
    }
    for kind in cache::KIND_FOLDERS {
        for hash in read_cache_folder(&version_dir.join(kind))? {
            if !hash.path().is_dir() {
                continue;
            }
            for file in read_cache_folder(&hash.path())? {
                let name = file.file_name();
                let relative = Path::new(kind).join(hash.file_name()).join(&name);
                if !is_temporary(&name.to_string_lossy()) && unstaged(&relative) {
                    remove_shared(&file.path())?;
                }
            }
            // Left as it is when a peer has just put an entry in it.
            match fs::remove_dir(hash.path()) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) if is_busy(&error) => {}
                Err(error) => {
                    return Err(FabricRegistryError::CacheError(format!(
                        "Failed to remove {}: {error}",
                        hash.path().display()
                    )))
                }
            }
        }
    }
    Ok(())
}

/// The entries of a cache folder; none when it is not there.
fn read_cache_folder(folder: &Path) -> Result<Vec<fs::DirEntry>, FabricRegistryError> {
    let entries = match fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(FabricRegistryError::CacheError(format!(
                "Failed to read cache directory {}: {error}",
                folder.display()
            )))
        }
    };
    entries
        .map(|entry| {
            entry.map_err(|e| {
                FabricRegistryError::CacheError(format!("Failed to read cache directory {}: {e}", folder.display()))
            })
        })
        .collect()
}

fn publish_cache_revision(tx: &watch::Sender<u64>) {
    let next = {
        let current = *tx.borrow();
        current.wrapping_add(1)
    };
    let _ = tx.send(next);
}

/// The registry's single background fetcher, for caps, media definitions,
/// aliases and dims, with the handles it fetches through. It drains the
/// queue serially: each definition not cached yet is fetched, and a fetch
/// that fails is logged and dropped (the fetch keeps what it came to in the
/// fetch failures, as a foreground fetch does). A poisoned lock, met by the
/// fetcher or by a fetch, ends it: the error naming the lock is kept in
/// `ended`, and every later request for a background fetch is refused with
/// it ([`FabricRegistry::enqueue_for_background_fetch`]). The queue keys
/// carry both URN and defver, so the fetcher never re-resolves through the
/// manifest.
struct BackgroundFetcher {
    client: reqwest::Client,
    cache_dir: PathBuf,
    cached_caps: Arc<Mutex<HashMap<String, Cap>>>,
    cached_media_defs: Arc<Mutex<HashMap<String, StoredMediaDef>>>,
    cached_aliases: Arc<Mutex<HashMap<String, StoredAlias>>>,
    cached_dims: Arc<Mutex<HashMap<String, StoredDim>>>,
    manifest: Arc<Mutex<Manifest>>,
    manifest_version: u32,
    fetch_in_queue: Arc<Mutex<HashSet<FetchKey>>>,
    fetch_failures: FetchFailures,
    reach: Arc<NetworkReach>,
    locations: FabricLocations,
    cache_revision_tx: watch::Sender<u64>,
    ended: Arc<OnceLock<FabricRegistryError>>,
}

impl BackgroundFetcher {
    async fn run(self, mut rx: mpsc::UnboundedReceiver<FetchKey>) {
        while let Some(key) = rx.recv().await {
            let outcome = match self.fetch(&key).await {
                Ok(()) => lock_cache(&self.fetch_in_queue, "fetch queue").map(|mut in_queue| {
                    in_queue.remove(&key);
                }),
                Err(poisoned) => Err(poisoned),
            };
            if let Err(poisoned) = outcome {
                tracing::error!(
                    target: "capdag::fabric::registry::fetch_consumer",
                    key = ?key, error = %poisoned,
                    "The background fetcher has ended; every later background fetch is refused with this error."
                );
                self.ended.get_or_init(|| poisoned);
                return;
            }
        }
    }

    /// Fetch `key` unless it is cached already. The error is a poisoned
    /// lock, met here or by the fetch; any other failure of the fetch is
    /// logged and dropped ([`settle_background_fetch`]).
    async fn fetch(&self, key: &FetchKey) -> Result<(), FabricRegistryError> {
        match key {
            FetchKey::Cap { urn, defver } => {
                if lock_cache(&self.cached_caps, "cap cache")?.contains_key(urn) {
                    return Ok(());
                }
                let result = fetch_one_cap_atomic(
                    &self.fetch_failures,
                    &self.client,
                    &self.cache_dir,
                    &self.cached_caps,
                    &self.cached_media_defs,
                    &self.cached_dims,
                    &self.manifest,
                    &self.reach,
                    &self.locations,
                    self.manifest_version,
                    &self.cache_revision_tx,
                    urn,
                    *defver,
                )
                .await;
                settle_background_fetch("cap", urn, *defver, result)
            }
            FetchKey::Media { urn, defver } => {
                if lock_cache(&self.cached_media_defs, "media cache")?.contains_key(urn) {
                    return Ok(());
                }
                let result = fetch_one_media_def(
                    &self.fetch_failures,
                    &self.client,
                    &self.cache_dir,
                    &self.cached_media_defs,
                    &self.cached_dims,
                    &self.manifest,
                    self.manifest_version,
                    &self.reach,
                    &self.locations,
                    &self.cache_revision_tx,
                    urn,
                    *defver,
                )
                .await;
                settle_background_fetch("media def", urn, *defver, result)
            }
            FetchKey::Alias { name, defver } => {
                if lock_cache(&self.cached_aliases, "alias cache")?.contains_key(name) {
                    return Ok(());
                }
                let result = fetch_one_alias(
                    &self.fetch_failures,
                    &self.client,
                    &self.cache_dir,
                    &self.cached_aliases,
                    &self.reach,
                    &self.locations,
                    &self.cache_revision_tx,
                    self.manifest_version,
                    name,
                    *defver,
                )
                .await;
                settle_background_fetch("alias", name, *defver, result)
            }
            FetchKey::Dim { name, defver } => {
                if lock_cache(&self.cached_dims, "dim cache")?.contains_key(name) {
                    return Ok(());
                }
                let result = fetch_one_dim(
                    &self.fetch_failures,
                    &self.client,
                    &self.cache_dir,
                    &self.cached_dims,
                    &self.reach,
                    &self.locations,
                    &self.cache_revision_tx,
                    self.manifest_version,
                    name,
                    *defver,
                )
                .await;
                settle_background_fetch("dim", name, *defver, result)
            }
        }
    }
}

/// What a background fetch of the `kind` named `name` at `defver` came to,
/// for the fetcher: a poisoned lock is its error, which ends it; any other
/// failure is logged and the definition dropped from the queue (it is not
/// retried in the background). A fetch not made because the registry is
/// offline or its host unreachable is noted at debug level only.
fn settle_background_fetch<T>(
    kind: &str,
    name: &str,
    defver: u32,
    result: Result<T, FabricRegistryError>,
) -> Result<(), FabricRegistryError> {
    match result {
        Ok(_) => {
            tracing::debug!(
                target: "capdag::fabric::registry::fetch_consumer",
                kind, name = %name, defver,
                "Background-fetched; the cache is now warm."
            );
            Ok(())
        }
        Err(poisoned @ FabricRegistryError::LockPoisoned(_)) => Err(poisoned),
        // Offline, or with the host found unreachable, no fetch is made: what
        // that comes to is said once, by whoever reads the registry's reach,
        // not once for every definition the queue held.
        Err(e @ (FabricRegistryError::NetworkBlocked(_) | FabricRegistryError::Unreachable(_))) => {
            tracing::debug!(
                target: "capdag::fabric::registry::fetch_consumer",
                kind, name = %name, defver, error = %e,
                "Background fetch not made; dropped from the queue."
            );
            Ok(())
        }
        Err(e) => {
            tracing::warn!(
                target: "capdag::fabric::registry::fetch_consumer",
                kind, name = %name, defver, error = %e,
                "Background fetch failed; dropped from the queue (no retry)."
            );
            Ok(())
        }
    }
}

/// Which way a live feed runs (decision 24): a live source delivers its
/// content into a run; a live output takes what a run gives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveDirection {
    /// A live source (`metadata.direction = "in"`).
    In,
    /// A live output (`metadata.direction = "out"`).
    Out,
}

// =============================================================================
// ERROR
// =============================================================================

#[derive(Debug, Clone, thiserror::Error)]
pub enum FabricRegistryError {
    /// The HTTP client could not be made.
    #[error("HTTP error: {0}")]
    HttpError(String),

    /// The registry's answer is that it does not hold the definition: the
    /// pinned manifest does not name it, or the registry answered 404 (or 410)
    /// for it. Nothing else is reported as a missing definition.
    #[error("Not found in registry: {0}")]
    NotFound(String),

    /// A fetch from the registry brought back no body: the registry refused
    /// it, or did not answer. The definition may well exist; what is known
    /// is only that this fetch failed, and the failure says where and why.
    #[error("{0}")]
    FetchFailed(FetchFailure),

    /// The pinned manifest names the definition, it is not in memory, and its
    /// fetch has been handed to the background fetcher: it is not at hand
    /// yet. Only a synchronous lookup that cannot wait on the network says
    /// this.
    #[error("Not fetched yet: {0}")]
    Pending(String),

    #[error("Failed to parse registry response: {0}")]
    ParseError(String),

    #[error("Cache error: {0}")]
    CacheError(String),

    #[error("Validation error: {0}")]
    ValidationError(String),

    #[error("Network access blocked: {0}")]
    NetworkBlocked(String),

    /// The registry's host gave no answer to a fetch, once its tries ran out,
    /// so no fetch from it is made again: this one was not tried.
    #[error("{0}")]
    Unreachable(String),

    /// The definitions the pinned manifest names could not all be fetched,
    /// though the registry was reached: each that could not, and why.
    #[error("{0}")]
    Incomplete(String),

    /// What a question needs is not all cached, and nothing can be fetched:
    /// the registry is offline, or its host cannot be reached. Says what is
    /// missing and why it cannot be fetched.
    #[error("{0}")]
    NotCached(String),

    /// The registry's charter could not be had, or was refused. Nothing the
    /// registry serves is used without one.
    #[error("Charter: {0}")]
    Charter(String),

    /// The fabric's file media types could not all be loaded.
    #[error("{0}")]
    FileTypes(String),

    /// The caps the pinned manifest names could not all be loaded.
    #[error("{0}")]
    Caps(String),

    /// One of the registry's own locks, named here, is poisoned: a thread
    /// panicked while holding it, so what it guards is not known. Nothing it
    /// guards is read as empty or written past it, and a background task of
    /// the registry that meets one ends.
    #[error("Failed to lock {0}: it is poisoned, a thread panicked while holding it")]
    LockPoisoned(String),

    /// The background fetch of the definition named here could not be
    /// queued: the registry's background fetcher has ended, its task gone
    /// with the runtime that ran it.
    #[error("the background fetch of '{0}' cannot be queued: its fetcher has ended")]
    FetcherEnded(String),

    /// The live source asked for is of a device family this release withholds
    /// ([`crate::capture::withheld`]), and this is why.
    #[error("{0}")]
    Withheld(&'static str),
}

/// One fetch from the registry that brought back no body: what was being
/// fetched, from where, for which fabric manifest, and why it failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchFailure {
    /// What was being fetched, e.g. `media def 'media:pdf' (defver 3)` or
    /// `manifest v10`.
    pub what: String,
    /// The URL that was fetched.
    pub url: String,
    /// The fabric manifest version the fetch was made for.
    pub manifest_version: u32,
    pub cause: FetchCause,
}

/// Why a fetch from the registry brought back no body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchCause {
    /// The registry answered with this HTTP status, which is neither a
    /// success nor an answer that the object is absent (404, 410). Statuses
    /// worth repeating (429, 5xx) were repeated before this was concluded.
    Status(u16),
    /// The registry did not answer before the HTTP client's timeout, on any
    /// attempt.
    TimedOut,
    /// A synchronous lookup stopped waiting for the fetch after this long;
    /// the fetch goes on in the background.
    DeadlineElapsed(Duration),
    /// The request could not be made or its answer could not be read: the
    /// connection was refused or broke off.
    Transport(String),
}

impl FetchFailure {
    fn transport(what: &str, url: &str, manifest_version: u32, error: &reqwest::Error) -> Self {
        let cause = if error.is_timeout() {
            FetchCause::TimedOut
        } else {
            // reqwest's own text names the URL; the source chain says what
            // actually happened on the connection.
            let mut detail = error.to_string();
            let mut source = std::error::Error::source(error);
            while let Some(inner) = source {
                detail.push_str(": ");
                detail.push_str(&inner.to_string());
                source = inner.source();
            }
            FetchCause::Transport(detail)
        };
        Self {
            what: what.to_string(),
            url: url.to_string(),
            manifest_version,
            cause,
        }
    }
}

impl std::fmt::Display for FetchFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { what, url, manifest_version, cause } = self;
        match cause {
            FetchCause::Status(code) => {
                let reason = reqwest::StatusCode::from_u16(*code)
                    .ok()
                    .and_then(|s| s.canonical_reason())
                    .map(|r| format!(" {r}"))
                    .unwrap_or_default();
                write!(
                    f,
                    "the registry refused the fetch of {what} for fabric manifest v{manifest_version}: \
                     HTTP {code}{reason} from {url}"
                )
            }
            FetchCause::TimedOut => write!(
                f,
                "the registry did not answer the fetch of {what} for fabric manifest v{manifest_version}: \
                 the request to {url} timed out"
            ),
            FetchCause::DeadlineElapsed(after) => write!(
                f,
                "the fetch of {what} for fabric manifest v{manifest_version} did not finish within \
                 {} ms: no answer yet from {url}",
                after.as_millis()
            ),
            FetchCause::Transport(detail) => write!(
                f,
                "the fetch of {what} for fabric manifest v{manifest_version} from {url} failed: {detail}"
            ),
        }
    }
}

// =============================================================================
// ALIAS TESTS
// =============================================================================

#[cfg(test)]
mod alias_tests {
    use super::*;
    use crate::cap::definition::ArgSource;
    use crate::cap::definition::{Cap, CapArg, CapOutput};
    use crate::CapUrn;

    fn cap_with_urn(urn_str: &str) -> Cap {
        let urn = CapUrn::from_string(urn_str).expect("valid cap urn");
        Cap {
            dims: Vec::new(),
            urn,
            version: 1,
            title: "T".to_string(),
            cap_description: None,
            documentation: None,
            metadata: std::collections::HashMap::new(),
            aliases: vec!["test://cap".to_string()],
            is_abstract: false,
            args: vec![CapArg::new(
                "media:document;ext=pdf".to_string(), "input",
                true,
                vec![ArgSource::Stdin {
                    stdin: "media:document;ext=pdf".to_string(),
                }],
            )],
            outputs: vec![CapOutput::new(
                "media:enc=utf8".to_string(), "output",
                "out".to_string(),
            )],
            metadata_json: None,
            registered_by: None,
            supported_model_types: Vec::new(),
        }
    }

    // TEST12816: fetching a cap requires the definition of every media URN a
    // machine can meet through it: its in= and out=, every arg's own URN and
    // the type it accepts, and every output's URN — not the main output's
    // alone. Each once, the universal type `media:` among them (it is a
    // definition like any other); a URN that does not parse fails the
    // footprint rather than being left out of it.
    #[test]
    fn test12816_a_caps_media_footprint_covers_every_output_and_accepted_type() {
        let mut cap = cap_with_urn(r#"cap:in="media:document;ext=pdf";footprint;out="media:enc=utf8""#);
        cap.args.push(
            CapArg::new(
                "media:enc=utf8;second".to_string(),
                "second",
                false,
                vec![ArgSource::CliFlag { cli_flag: "--second".to_string() }],
            )
            .accepting("media:enc=utf8;accepted"),
        );
        cap.args.push(CapArg::new(
            "media:".to_string(),
            "anything",
            false,
            vec![ArgSource::CliFlag { cli_flag: "--anything".to_string() }],
        ));
        cap.outputs.push(CapOutput::new("media:enc=utf8;rest".to_string(), "rest", "rest".to_string()));
        let normalized = |urn: &str| normalize_media_urn(urn).unwrap();
        let mut expected: Vec<String> = [
            "media:document;ext=pdf",
            "media:enc=utf8",
            "media:enc=utf8;second",
            "media:enc=utf8;accepted",
            "media:enc=utf8;rest",
            "media:",
        ]
        .iter()
        .map(|urn| normalized(urn))
        .collect();
        expected.sort();
        let mut got: Vec<String> = referenced_media_urns(&cap).unwrap().into_iter().map(|r| r.shape).collect();
        got.sort();
        assert_eq!(got, expected);

        cap.outputs.push(CapOutput::new("not a urn".to_string(), "broken", "broken".to_string()));
        assert!(matches!(referenced_media_urns(&cap), Err(FabricRegistryError::ParseError(_))));
    }

    fn media_spec(urn: &str) -> StoredMediaDef {
        StoredMediaDef {
            dims: Vec::new(),
            version: 1,
            urn: urn.to_string(),
            media_type: "application/json".to_string(),
            title: format!("title:{urn}"),
            profile_uri: None,
            schema: None,
            description: None,
            documentation: None,
            validation: None,
            metadata: None,
            extensions: Vec::new(),
        }
    }

    // TEST1887: the Manifest type round-trips an `aliases` map through serde.
    // The wire shape (name -> defver) must deserialize into Manifest.aliases
    // and serialize back identically. A regression here would silently drop
    // the alias section from a fetched manifest.
    #[test]
    fn test1887_manifest_serde_round_trips_aliases() {
        let json = r#"{"version":1,"previous":0,"caps":{},"media":{},"aliases":{"pdf2text":3,"jsondoc":1},"dims":{}}"#;
        let m: Manifest = serde_json::from_str(json).expect("manifest parses");
        assert_eq!(m.aliases.get("pdf2text").copied(), Some(3));
        assert_eq!(m.aliases.get("jsondoc").copied(), Some(1));
        let back = serde_json::to_value(&m).expect("serializes");
        assert_eq!(back["aliases"]["pdf2text"], 3);
        assert_eq!(back["aliases"]["jsondoc"], 1);
    }

    // TEST1888: resolve_alias returns the alias target untyped. Seeding a
    // media alias and resolving it yields the media URN; a malformed alias
    // name is rejected before any lookup.
    #[tokio::test]
    async fn test1888_resolve_alias_returns_target() {
        let registry = FabricRegistry::new_for_test();
        registry.insert_cached_alias_for_test(StoredAlias {
            name: "jsondoc".to_string(),
            target: "media:enc=utf8;fmt=json;record".to_string(),
            version: 1,
        }).expect("the registry cache holds the test alias");
        let target = registry.resolve_alias("jsondoc").await.expect("resolves");
        assert_eq!(target, "media:enc=utf8;fmt=json;record");
        // Case-insensitive: the same alias resolves regardless of input case.
        let upper = registry.resolve_alias("JSONDoc").await.expect("resolves");
        assert_eq!(upper, "media:enc=utf8;fmt=json;record");
        // Malformed name fails hard (not silently None).
        assert!(registry.resolve_alias("bad:name").await.is_err());
    }

    // TEST1889: resolve_alias_typed enforces the expected kind. A media
    // alias requested as a cap fails hard; requested as media (or untyped)
    // succeeds. This is the typed-boundary contract.
    #[tokio::test]
    async fn test1889_resolve_alias_typed_enforces_kind() {
        let registry = FabricRegistry::new_for_test();
        registry.insert_cached_alias_for_test(StoredAlias {
            name: "jsondoc".to_string(),
            target: "media:enc=utf8;fmt=json;record".to_string(),
            version: 1,
        }).expect("the registry cache holds the test alias");
        // Correct kind: ok.
        assert!(registry
            .resolve_alias_typed("jsondoc", Some(AliasTargetKind::Media))
            .await
            .is_ok());
        // Untyped: ok.
        assert!(registry.resolve_alias_typed("jsondoc", None).await.is_ok());
        // Wrong kind: hard error.
        let err = registry
            .resolve_alias_typed("jsondoc", Some(AliasTargetKind::Cap))
            .await
            .unwrap_err();
        assert!(
            matches!(err, FabricRegistryError::ValidationError(_)),
            "a media alias demanded as a cap must be a ValidationError, got {err:?}"
        );
    }

    // TEST1890: get_cap accepts a cap alias and returns the aliased cap; a
    // media alias passed to get_cap fails hard (typed boundary). This proves
    // alias substitution AND type enforcement at the registry's cap surface.
    #[tokio::test]
    async fn test1890_get_cap_via_alias_and_type_mismatch() {
        let registry = FabricRegistry::new_for_test();
        let cap_urn = "cap:extract;in=\"media:document;ext=pdf\";out=\"media:enc=utf8\"";
        let cap = cap_with_urn(cap_urn);
        let canonical = cap.urn_string();
        registry.add_caps_to_cache(vec![cap]).expect("the registry cache holds the test caps");
        registry.insert_cached_alias_for_test(StoredAlias {
            name: "pdf2text".to_string(),
            target: canonical.clone(),
            version: 1,
        }).expect("the registry cache holds the test alias");
        // Cap alias → the aliased cap.
        let got = registry
            .get_cap("pdf2text")
            .await
            .expect("cap alias resolves");
        assert_eq!(got.urn_string(), canonical);

        // Media alias passed to the cap boundary → hard error.
        registry.insert_cached_alias_for_test(StoredAlias {
            name: "jsondoc".to_string(),
            target: "media:enc=utf8;fmt=json;record".to_string(),
            version: 1,
        }).expect("the registry cache holds the test alias");
        let err = registry.get_cap("jsondoc").await.unwrap_err();
        assert!(
            matches!(err, FabricRegistryError::ValidationError(_)),
            "a media alias at get_cap must be a ValidationError, got {err:?}"
        );
    }

    // TEST1891: get_media_def accepts a media alias and returns the aliased
    // spec; a cap alias passed to get_media_def fails hard.
    #[tokio::test]
    async fn test1891_get_media_def_via_alias_and_type_mismatch() {
        let registry = FabricRegistry::new_for_test();
        registry.insert_cached_media_def_for_test(media_spec("media:enc=utf8;fmt=json;record")).expect("the registry cache holds the test media def");
        registry.insert_cached_alias_for_test(StoredAlias {
            name: "jsondoc".to_string(),
            target: "media:enc=utf8;fmt=json;record".to_string(),
            version: 1,
        }).expect("the registry cache holds the test alias");
        let spec = registry
            .get_media_def("jsondoc")
            .await
            .expect("media alias resolves");
        assert_eq!(spec.urn, "media:enc=utf8;fmt=json;record");

        // A cap alias at the media boundary → hard error.
        let cap_urn = "cap:extract;in=\"media:document;ext=pdf\";out=\"media:enc=utf8\"";
        let cap = cap_with_urn(cap_urn);
        let canonical = cap.urn_string();
        registry.add_caps_to_cache(vec![cap]).expect("the registry cache holds the test caps");
        registry.insert_cached_alias_for_test(StoredAlias {
            name: "pdf2text".to_string(),
            target: canonical,
            version: 1,
        }).expect("the registry cache holds the test alias");
        let err = registry.get_media_def("pdf2text").await.unwrap_err();
        assert!(
            matches!(err, FabricRegistryError::ValidationError(_)),
            "a cap alias at get_media_def must be a ValidationError, got {err:?}"
        );
    }

    // TEST1892: an unknown alias name is a hard not-found, never a silent empty;
    // unknown and malformed names are treated the same. This is the "expose
    // issues, no fallback" contract.
    #[tokio::test]
    async fn test1892_unknown_alias_is_not_found() {
        let registry = FabricRegistry::new_for_test();
        let err = registry.get_alias("nosuchalias").await.unwrap_err();
        assert!(
            matches!(err, FabricRegistryError::NotFound(_)),
            "unknown alias must be NotFound, got {err:?}"
        );
        assert!(registry.alias_defver_for("nosuchalias").is_err());
        // resolve_alias_cached answers no alias for an unknown name (and for a
        // malformed one): the manifest names neither.
        assert_eq!(registry.resolve_alias_cached("nosuchalias").unwrap(), None);
        assert_eq!(registry.resolve_alias_cached("bad:name").unwrap(), None);
    }
}

// =============================================================================
// PARITY PORTS — shared tests that existed in the mirrors but were missing
// from the Rust reference. Same number, same behavior, same method.
// =============================================================================

#[cfg(test)]
mod parity_port_tests {
    use super::*;
    use sha2::{Digest, Sha256};

    fn spec(urn: &str, title: &str) -> StoredMediaDef {
        StoredMediaDef {
            dims: Vec::new(),
            urn: urn.to_string(),
            version: 0,
            media_type: "application/octet-stream".to_string(),
            title: title.to_string(),
            profile_uri: None,
            schema: None,
            description: None,
            documentation: None,
            validation: None,
            metadata: None,
            extensions: Vec::new(),
        }
    }

    fn spec_with_ext(urn: &str, title: &str, media_type: &str, exts: &[&str]) -> StoredMediaDef {
        let mut s = spec(urn, title);
        s.media_type = media_type.to_string();
        s.extensions = exts.iter().map(|e| e.to_string()).collect();
        s
    }

    // TEST1894: select_display_alias picks the SHORTEST name, ties broken
    // alphabetically. This is the deterministic ordering every aliased-display
    // surface relies on; a regression here silently changes which alias the
    // whole UI renders.
    #[test]
    fn test1894_select_display_alias_ordering() {
        // Shorter wins over longer regardless of alphabetical order.
        assert_eq!(
            select_display_alias(["png-image", "png", "image-png"].into_iter()),
            Some("png")
        );
        // Equal length → alphabetical (a09 < a16).
        assert_eq!(
            select_display_alias(["a16", "a09", "a12"].into_iter()),
            Some("a09")
        );
        // Single candidate returns itself.
        assert_eq!(select_display_alias(["solo"].into_iter()), Some("solo"));
        // Empty set → None.
        assert_eq!(select_display_alias(std::iter::empty()), None);
    }

    // TEST1895: display_alias_for_urn reverse-resolves a URN to its display
    // alias. Proves: (1) the shortest-then-alphabetical winner among multiple
    // aliases on the same target, (2) a NON-canonical query URN (different tag
    // order) still resolves because the query is canonicalised before matching,
    // (3) a URN with no alias returns None, (4) a non-URN string returns None.
    #[test]
    fn test1895_display_alias_for_urn() {
        let registry = FabricRegistry::new_for_test();
        // Two aliases on the same cap target; "i2s" is shorter than "int2str".
        registry.insert_cached_alias_for_test(StoredAlias {
            name: "int2str".to_string(),
            target: "cap:coerce;in=\"media:integer;numeric\";out=\"media:enc=utf8\"".to_string(),
            version: 1,
        }).expect("the registry cache holds the test alias");
        registry.insert_cached_alias_for_test(StoredAlias {
            name: "i2s".to_string(),
            target: "cap:coerce;in=\"media:integer;numeric\";out=\"media:enc=utf8\"".to_string(),
            version: 1,
        }).expect("the registry cache holds the test alias");
        // A media alias too.
        registry.insert_cached_alias_for_test(StoredAlias {
            name: "json".to_string(),
            target: "media:enc=utf8;fmt=json;record".to_string(),
            version: 1,
        }).expect("the registry cache holds the test alias");

        // Canonical query → shortest alias wins.
        assert_eq!(
            registry
                .display_alias_for_urn(
                    "cap:coerce;in=\"media:integer;numeric\";out=\"media:enc=utf8\""
                )
                .unwrap()
                .as_deref(),
            Some("i2s")
        );
        // NON-canonical query (media tags reordered, cap arg order swapped):
        // must still resolve via canonicalisation. `media:record;fmt=json;enc=utf8`
        // canonicalises to `media:enc=utf8;fmt=json;record`.
        assert_eq!(
            registry
                .display_alias_for_urn("media:record;fmt=json;enc=utf8")
                .unwrap()
                .as_deref(),
            Some("json")
        );
        // A real URN with no alias → None.
        assert_eq!(
            registry.display_alias_for_urn("media:document;enc=utf8;ext=pdf").unwrap(),
            None
        );
        // A non-URN (no cap:/media: prefix) → None, never a panic.
        assert_eq!(registry.display_alias_for_urn("int2str").unwrap(), None);
        // The bare wildcard `cap:` parses but has no alias → None.
        assert_eq!(registry.display_alias_for_urn("cap:").unwrap(), None);
    }

    // TEST1896: cached_cap_aliases returns only CAP-targeted aliases as
    // (name, target) pairs — media aliases are excluded. Drives the notation
    // editor's registered-alias completions.
    #[test]
    fn test1896_cached_cap_aliases_filters_to_cap_targets() {
        let registry = FabricRegistry::new_for_test();
        registry.insert_cached_alias_for_test(StoredAlias {
            name: "int2str".to_string(),
            target: "cap:coerce;in=\"media:integer;numeric\";out=\"media:enc=utf8\"".to_string(),
            version: 1,
        }).expect("the registry cache holds the test alias");
        registry.insert_cached_alias_for_test(StoredAlias {
            name: "json".to_string(),
            target: "media:enc=utf8;fmt=json;record".to_string(),
            version: 1,
        }).expect("the registry cache holds the test alias");
        let cap_aliases = registry.cached_cap_aliases().unwrap();
        // Only the cap alias is returned; the media alias is filtered out.
        assert_eq!(cap_aliases.len(), 1, "got: {cap_aliases:?}");
        assert_eq!(cap_aliases[0].0, "int2str");
        assert_eq!(
            cap_aliases[0].1,
            "cap:coerce;in=\"media:integer;numeric\";out=\"media:enc=utf8\""
        );
    }

    // TEST147: Test registry for test with custom config creates registry with specified URLs
    #[test]
    fn test147_registry_for_test_with_custom_config() {
        let config = RegistryConfig::new().with_anchor("https://example.test/registry");
        let registry = FabricRegistry::new_for_test_with_config(config);
        assert_eq!(registry.config().anchor, "https://example.test/registry");
        assert_eq!(registry.charter().charter.anchor, "https://example.test/registry");
    }


    // TEST1899: a media def resolves to the charter's `definition` location at
    // the defver its manifest pins — `/media/<sha>/<defver>.json` in the
    // publisher's layout. There is no other path: the pre-manifest flat
    // layout is gone, and a client that composed one would 404 every lookup.
    // This pins both the URL rule and the manifest-driven defver resolution.
    #[test]
    fn test1899_media_def_resolves_to_versioned_object_path_under_manifest() {
        // 1. Object-path rule: the charter's definition location, at the defver.
        let locations = layout_locations("https://fabric.example.test");
        let cache = std::path::Path::new("/tmp/capdag-test-cache-0144");
        let urn = "media:enc=utf8;ext=md;text=prose";
        let mut hasher = Sha256::new();
        hasher.update(urn.as_bytes());
        let hash = format!("{:x}", hasher.finalize());

        let (versioned, _) = media_url_and_cache_path(cache, &locations, urn, 1);
        assert_eq!(
            versioned,
            format!("https://fabric.example.test/media/{}/1.json", hash),
            "a def at manifest defver 1 must resolve to the versioned object path"
        );

        // 2. Manifest-driven defver: a registry pinned at v>=1 resolves a
        // published media def to its pinned defver (versioned), never 0.
        let registry = FabricRegistry::new_for_test(); // pinned at manifest v1
        assert!(
            registry.manifest_version() >= 1,
            "a registry is pinned at manifest 1 or later"
        );
        registry.insert_cached_media_def_for_test(spec_with_ext(
            urn,
            "Markdown",
            "text/markdown",
            &["md"],
        )).expect("the registry cache holds the test media def");
        assert_eq!(
            registry.media_defver_for(urn).unwrap(),
            registry.manifest_version(),
            "a published media def under a v>=1 manifest must resolve to the pinned defver, not 0"
        );
    }

    // (Media documentation propagation/round-trip is already covered by the
    // Rust reference's test1131/test1132/test1133 in media/spec.rs; the
    // mirrors' test288/test289 are the same behavior under a different number
    // and are reconciled by number-alignment, not duplicated here.)

    // TEST607: file_media_for_extension answers no file type for an
    // extension no definition of the manifest declares
    #[tokio::test]
    async fn test607_file_media_for_an_unknown_extension_is_none() {
        let registry = FabricRegistry::new_for_test();
        registry.insert_cached_media_def_for_test(spec_with_ext(
            "media:document;ext=pdf",
            "PDF Document",
            "application/pdf",
            &["pdf"],
        )).expect("the registry cache holds the test media def");
        let defs = registry.file_media_for_extension("zzzzunknown").await.unwrap();
        assert!(defs.is_empty(), "no definition declares .zzzzunknown, got {defs:?}");
    }

    // TEST608: file_media_for_extension answers the file media definitions
    // that list the extension, whatever its case
    #[tokio::test]
    async fn test608_file_media_for_extension_lists_the_declaring_definitions() {
        let registry = FabricRegistry::new_for_test();
        registry.insert_cached_media_def_for_test(spec_with_ext(
            "media:document;ext=pdf",
            "PDF Document",
            "application/pdf",
            &["pdf"],
        )).expect("the registry cache holds the test media def");
        let urns = |defs: Vec<StoredMediaDef>| defs.into_iter().map(|d| d.urn).collect::<Vec<_>>();
        let lower = urns(registry.file_media_for_extension("pdf").await.unwrap());
        assert_eq!(lower, vec!["media:document;ext=pdf".to_string()]);
        let upper = urns(registry.file_media_for_extension("PDF").await.unwrap());
        assert_eq!(lower, upper);
    }

    // TEST7331: an extension's file types are listed in the structural order
    // of their URNs, never by their text: of two equally specific types whose
    // URNs' text sorts the other way (`file-path` before `file;` as text, `file`
    // before `file-path` as a key), the one whose tags say less first comes
    // first, and a host that cannot ask takes it
    #[tokio::test]
    async fn test7331_file_types_of_an_extension_are_in_structural_order() {
        let registry = FabricRegistry::new_for_test();
        for (urn, title) in [
            ("media:ext=foo;file-path;sample", "Sample Path"),
            ("media:ext=foo;file;sample", "Sample File"),
        ] {
            registry
                .insert_cached_media_def_for_test(spec_with_ext(urn, title, "text/plain", &["foo"]))
                .expect("the registry cache holds the test media def");
        }
        let urns: Vec<String> = registry
            .file_media_for_extension("foo")
            .await
            .unwrap()
            .into_iter()
            .map(|d| d.urn)
            .collect();
        let structural_first = crate::MediaUrn::from_string("media:ext=foo;file;sample").unwrap().to_string();
        let structural_second = crate::MediaUrn::from_string("media:ext=foo;file-path;sample").unwrap().to_string();
        assert!(structural_second < structural_first, "the URNs' text sorts the other way");
        assert_eq!(urns, vec![structural_first.clone(), structural_second]);
        assert_eq!(
            crate::input_resolver::detection::primary_media(&urns).unwrap(),
            Some(structural_first.as_str()),
            "of two equally specific types, the structurally first is the primary"
        );
    }

    // TEST609: a definition that lists an extension but carries no `ext=`
    // file-type tag is content, not a file type: it is never a file type of
    // the extension, even when it is cached
    #[tokio::test]
    async fn test609_content_types_that_list_an_extension_are_no_file_types() {
        let registry = FabricRegistry::new_for_test();
        registry.insert_cached_media_def_for_test(spec_with_ext(
            "media:download-result;enc=utf8;fmt=json;record",
            "Model Download Result",
            "application/json",
            &["json"],
        )).expect("the registry cache holds the test media def");
        registry.insert_cached_media_def_for_test(spec_with_ext(
            "media:enc=utf8;ext=json;fmt=json",
            "JSON File",
            "application/json",
            &["json"],
        )).expect("the registry cache holds the test media def");
        let urns: Vec<String> = registry
            .file_media_for_extension("json")
            .await
            .unwrap()
            .into_iter()
            .map(|d| d.urn)
            .collect();
        assert_eq!(urns, vec!["media:enc=utf8;ext=json;fmt=json".to_string()]);
    }

    // TEST610: get_cached_media_def answers NotFound for a media def the
    // manifest does not name, and the def for a known one
    #[test]
    fn test610_get_cached_media_def() {
        let registry = FabricRegistry::new_for_test();
        assert!(matches!(
            registry.get_cached_media_def("media:nonexistent;xyzzy"),
            Err(FabricRegistryError::NotFound(_))
        ));
        registry.insert_cached_media_def_for_test(spec("media:enc=utf8;test;spec", "Test Spec")).expect("the registry cache holds the test media def");
        let got = registry
            .get_cached_media_def("media:enc=utf8;test;spec")
            .unwrap();
        assert_eq!(got.title, "Test Spec");
    }

    // TEST614: Verify registry creation succeeds and cache directory exists
    #[test]
    fn test614_registry_creation() {
        let _registry = FabricRegistry::new_for_test();
    }

    // TEST616: Verify StoredMediaDef converts to MediaDef preserving all fields
    #[test]
    fn test616_stored_media_def_to_def() {
        let mut s = spec_with_ext("media:document;ext=pdf", "PDF Document", "application/pdf", &["pdf"]);
        s.profile_uri = Some("https://capdag.com/schema/pdf".to_string());
        s.description = Some("PDF document data".to_string());
        let def = s.to_media_def_def();
        assert_eq!(def.urn, "media:document;ext=pdf");
        assert_eq!(def.media_type, "application/pdf");
        assert_eq!(def.title, "PDF Document");
        assert_eq!(def.description.as_deref(), Some("PDF document data"));
        assert_eq!(def.extensions, vec!["pdf".to_string()]);
    }

    // TEST617: Verify normalize_media_urn produces consistent non-empty results
    #[test]
    fn test617_normalize_media_urn() {
        let u1 = normalize_media_urn("media:string").expect("valid media URN normalizes");
        let u2 = normalize_media_urn("media:string").expect("valid media URN normalizes");
        assert!(!u1.is_empty());
        assert_eq!(u1, u2);
    }

    // TEST6396: A malformed cap URN must FAIL HARD with a ParseError, not be
    // passed through raw (the old fallback) and surface later as a misleading
    // NotFound. The `out` value below contains an unquoted `=`, which the cap
    // grammar rejects. Against the old `Err(_) => urn.to_string()` fallback,
    // `normalize_cap_urn` returned the raw string and `cap_defver` then reported
    // "not part of manifest" (a NotFound); this test asserts the truthful error.
    #[tokio::test]
    async fn test6396_malformed_cap_urn_fails_hard() {
        let malformed = "cap:coerce;in=\"media:integer;numeric\";out=media:enc=utf8";

        // Direct normalization path.
        let direct = normalize_cap_urn(malformed);
        assert!(
            matches!(direct, Err(FabricRegistryError::ParseError(_))),
            "normalize_cap_urn on malformed URN must be ParseError, got {direct:?}"
        );

        // Public path (get_cap) must surface ParseError, NOT NotFound.
        let registry = FabricRegistry::new_for_test();
        let err = registry
            .get_cap(malformed)
            .await
            .expect_err("malformed cap URN must not resolve");
        assert!(
            matches!(err, FabricRegistryError::ParseError(_)),
            "get_cap on malformed URN must be ParseError (not NotFound), got {err:?}"
        );
    }

    // TEST908: cached caps remain accessible while offline.
    #[tokio::test]
    async fn test908_cached_caps_accessible_when_offline() {
        use crate::cap::definition::{Cap, CapArg, CapOutput};
        let registry = FabricRegistry::new_for_test();
        let urn =
            crate::CapUrn::from_string("cap:in=media:void;test-offline;out=media:void").unwrap();
        let cap = Cap {
            dims: Vec::new(),
            urn,
            version: 0,
            title: "Test Cap".to_string(),
            cap_description: None,
            documentation: None,
            metadata: std::collections::HashMap::new(),
            aliases: vec!["test".to_string()],
            is_abstract: false,
            args: Vec::<CapArg>::new(),
            outputs: vec![CapOutput::new("media:void".to_string(), "output", "void".to_string())],
            metadata_json: None,
            registered_by: None,
            supported_model_types: Vec::new(),
        };
        registry.add_caps_to_cache(vec![cap]).expect("the registry cache holds the test caps");
        registry.set_offline(true);
        let got = registry
            .get_cap("cap:in=media:void;test-offline;out=media:void")
            .await
            .expect("cached cap accessible offline");
        assert_eq!(got.title, "Test Cap");
    }

    // ---- RegistryConfig + per-cap URL parity ports ----

    // The per-cap registry URL at defver 1, through `cap_url_and_cache_path`
    // and the publisher's layout: the SHA-256 hex of the canonical cap URN is
    // the `{urn_hash}` of the `definition` location.
    fn cap_registry_url(cap_urn: &str) -> String {
        let normalized = normalize_cap_urn(cap_urn).expect("test passes a valid cap URN");
        let locations = layout_locations("https://fabric.capdag.com");
        cap_url_and_cache_path(Path::new("/tmp/capdag-test-cache-caps"), &locations, &normalized, 1).0
    }

    /// The `{urn_hash}` segment of a per-cap URL.
    fn urn_hash_of(url: &str) -> &str {
        url.split("/caps/").nth(1).and_then(|rest| rest.split('/').next()).expect("URL has /caps/<hash>/")
    }

    // TEST138: Test parsing registry JSON with stdin args verifies stdin media URN extraction
    #[test]
    fn test138_parse_registry_json_with_stdin() {
        let json = r#"{"urn":"cap:in=\"media:document;ext=pdf\";disbind;out=\"media:enc=utf8;page\"","aliases": ["disbind"],"title":"Disbind PDF","args":[{"media_urn":"media:document;ext=pdf","name":"input","required":true,"sources":[{"stdin":"media:document;ext=pdf"}]}]}"#;
        let cap: Cap = serde_json::from_str(json).expect("cap parses");
        assert_eq!(cap.title, "Disbind PDF");
        assert!(cap.accepts_stdin());
        assert_eq!(cap.get_stdin_media_urn(), Some("media:document;ext=pdf"));
    }

    // TEST12714: a definition a registry serves is held to the definition rules
    // before it is cached or returned. One that does not parse is a parse
    // error; one that parses and breaks a rule is a validation error naming
    // the cap and the rule.
    #[test]
    fn test12714_a_served_definition_is_held_to_the_definition_rules() {
        let urn = r#"cap:in="media:document;ext=pdf";disbind;out="media:enc=utf8;page""#;
        let key = normalize_cap_urn(urn).unwrap();
        let key = key.as_str();
        let definition = |args: serde_json::Value, outputs: serde_json::Value| {
            serde_json::json!({
                "urn": urn, "version": 1, "aliases": ["disbind"], "title": "Disbind PDF",
                "args": args, "outputs": outputs,
            })
            .to_string()
        };
        let main = serde_json::json!({
            "media_urn": "media:enc=utf8;file-path", "name": "document", "required": true,
            "sources": [{"stdin": "media:document;ext=pdf"}],
        });
        let page = serde_json::json!({"media_urn": "media:enc=utf8;page", "name": "pages", "output_description": "Pages"});

        let good = definition(serde_json::json!([main]), serde_json::json!([page]));
        let cap = checked_cap_definition(good.as_bytes(), key, 1).expect("a valid definition");
        assert_eq!(cap.main_output().map(|o| o.get_name()), Some("pages"));

        let err = checked_cap_definition(b"{not json", key, 1).unwrap_err();
        assert!(matches!(err, FabricRegistryError::ParseError(_)), "{err:?}");

        // The cap URN says it produces pages, and the definition declares no such output.
        let no_output = definition(serde_json::json!([main]), serde_json::json!([]));
        let err = checked_cap_definition(no_output.as_bytes(), key, 1).unwrap_err();
        assert!(matches!(err, FabricRegistryError::ValidationError(_)), "{err:?}");
        let text = err.to_string();
        assert!(text.contains("RULE21") && text.contains("disbind"), "{text}");

        // The main input is declared under a type that is not the cap's `in=`.
        let mut wrong = main.clone();
        wrong["sources"] = serde_json::json!([{"stdin": "media:document"}]);
        let wrong_input = definition(serde_json::json!([wrong]), serde_json::json!([page]));
        let err = checked_cap_definition(wrong_input.as_bytes(), key, 1).unwrap_err();
        assert!(matches!(err, FabricRegistryError::ValidationError(_)), "{err:?}");
        assert!(err.to_string().contains("RULE15"), "{err}");
    }

    // TEST1976: a cap a registry serves is the cap that was asked for, at the
    // version the manifest pins: another cap's body, or this cap at another
    // version, is refused before it is cached.
    #[test]
    fn test1976_a_served_cap_is_the_one_asked_for_at_its_pinned_version() {
        let urn = r#"cap:in="media:document;ext=pdf";disbind;out="media:enc=utf8;page""#;
        let key = normalize_cap_urn(urn).unwrap();
        let body = |urn: &str, version: u32| {
            serde_json::json!({
                "urn": urn, "version": version, "aliases": ["disbind"], "title": "Disbind PDF",
                "args": [{
                    "media_urn": "media:document;ext=pdf", "name": "document", "required": true,
                    "sources": [{"stdin": "media:document;ext=pdf"}],
                }],
                "outputs": [{"media_urn": "media:enc=utf8;page", "name": "pages", "output_description": "Pages"}],
            })
            .to_string()
        };

        let cap = checked_cap_definition(body(urn, 3).as_bytes(), &key, 3).expect("the matching body");
        assert_eq!(cap.version, 3);

        let other = r#"cap:in="media:document;ext=pdf";bind;out="media:enc=utf8;page""#;
        let err = checked_cap_definition(body(other, 3).as_bytes(), &key, 3).unwrap_err();
        assert!(matches!(err, FabricRegistryError::ParseError(_)), "{err:?}");
        assert!(err.to_string().contains("does not match requested URN"), "{err}");

        let err = checked_cap_definition(body(urn, 2).as_bytes(), &key, 3).unwrap_err();
        assert!(err.to_string().contains("reports version 2 but manifest pins defver 3"), "{err}");
    }

    // TEST1977: a media definition a registry serves is the one that was asked
    // for, at the version the manifest pins.
    #[test]
    fn test1977_a_served_media_def_is_the_one_asked_for_at_its_pinned_version() {
        let key = normalize_media_urn("media:document;ext=pdf").unwrap();
        let body = |urn: &str, version: u32| {
            serde_json::json!({"urn": urn, "version": version, "media_type": "application/pdf", "title": "PDF"})
                .to_string()
        };

        let spec = checked_media_def(body("media:ext=pdf;document", 3).as_bytes(), &key, 3)
            .expect("the matching body, its tags in another order");
        assert_eq!(spec.version, 3);

        let err = checked_media_def(body("media:ext=png;image", 3).as_bytes(), &key, 3).unwrap_err();
        assert!(matches!(err, FabricRegistryError::ParseError(_)), "{err:?}");
        assert!(err.to_string().contains("does not match requested URN"), "{err}");

        let err = checked_media_def(body("media:document;ext=pdf", 2).as_bytes(), &key, 3).unwrap_err();
        assert!(err.to_string().contains("reports version 2 but manifest pins defver 3"), "{err}");
    }

    // TEST1978: every definition a manifest pins is at version 1 or later; a
    // manifest pinning one at 0 is refused, and no registry is pinned at
    // manifest 0.
    #[test]
    fn test1978_a_manifest_pinning_a_definition_at_zero_is_refused() {
        let mut manifest = Manifest::empty(14);
        manifest.caps.insert("cap:effect=none".to_string(), 13);
        assert!(check_manifest_defvers(&manifest).is_ok());

        manifest.media.insert("media:".to_string(), 0);
        let err = check_manifest_defvers(&manifest).unwrap_err();
        assert!(
            err.to_string().contains("manifest v14 pins 'media:' at 0, which is no definition version"),
            "{err}"
        );

        let pinned_at_zero = std::panic::catch_unwind(|| {
            FabricRegistry::new_for_test_with_config_and_version(RegistryConfig::default(), 0)
        });
        assert!(pinned_at_zero.is_err(), "a registry is pinned at manifest 1 or later");
    }

    // TEST1979: the identity cap is held at the version the pinned manifest
    // holds it at, and the manifest is not rewritten; a manifest without the
    // identity cap is refused, naming it.
    #[test]
    fn test1979_the_identity_cap_is_held_at_the_version_its_manifest_pins() {
        let registry = FabricRegistry::new_for_test_with_config_and_version(RegistryConfig::default(), 14);
        let identity = normalize_cap_urn(&crate::standard::caps::identity_cap().urn_string()).unwrap();
        registry.manifest.lock().unwrap().caps.insert(identity.clone(), 13);
        registry.cached_caps.lock().unwrap().clear();

        registry.ensure_identity_cap().expect("the manifest holds the identity cap");
        assert_eq!(registry.cached_caps.lock().unwrap()[&identity].version, 13);
        assert_eq!(registry.manifest.lock().unwrap().caps[&identity], 13, "the manifest still pins 13");

        registry.manifest.lock().unwrap().caps.remove(&identity);
        registry.cached_caps.lock().unwrap().clear();
        let err = registry.ensure_identity_cap().unwrap_err();
        assert!(
            err.to_string().contains("does not hold the identity cap 'cap:effect=none'"),
            "{err}"
        );
    }

    // TEST12715: the cache holds only checked definitions, so one on disk that
    // breaks a rule was written under other rules: loading drops its file and
    // keeps the rest, and the definition is fetched anew when next asked for.
    #[test]
    fn test12715_a_cached_definition_that_breaks_a_rule_is_dropped() {
        let scratch = tempfile::tempdir().unwrap();
        let cache_dir = scratch.path();
        let urn = |op: &str| {
            crate::CapUrn::from_string(&format!(r#"cap:in="media:void";{op};out="media:record""#)).unwrap()
        };
        let mut kept = Cap::new(urn("kept"), "Kept".to_string(), vec!["kept".to_string()]);
        kept.version = 3;
        kept.add_output(crate::cap::definition::CapOutput::new("media:record", "record", "The record"));
        // The same shape without the output its URN states (RULE21).
        let mut stale = Cap::new(urn("stale"), "Stale".to_string(), vec!["stale".to_string()]);
        stale.version = 3;

        let mut manifest = Manifest::empty(11);
        let mut files = Vec::new();
        for cap in [&kept, &stale] {
            let key = normalize_cap_urn(&cap.urn_string()).unwrap();
            manifest.caps.insert(key.clone(), 3);
            let file = cache::entry_path(cache_dir, "caps", &key, 3);
            let entry = CapCacheEntry { definition: cap.clone() };
            cache::store_entry(&file, &entry, "cap").unwrap();
            files.push(file);
        }

        let loaded = load_pinned_entries(cache_dir, &manifest).unwrap().caps;
        let urns: Vec<&String> = loaded.keys().collect();
        assert_eq!(loaded.len(), 1, "only the valid definition is loaded: {urns:?}");
        assert!(loaded.values().all(|cap| cap.title == "Kept"));
        assert!(files[0].is_file());
        assert!(!files[1].exists(), "the stale entry's file is removed");
    }

    // TEST6382: Test parsing registry JSON without stdin args verifies cap structure
    #[test]
    fn test6382_parse_registry_json_no_stdin() {
        let json = r#"{"urn":"cap:in=\"media:listing-id\";use-grinder;out=\"media:id;task\"","aliases": ["grinder_task"],"title":"Create Grinder Tool Task","args":[{"media_urn":"media:listing-id","name":"opt1","required":true,"sources":[{"cli_flag":"--listing-id"}]}]}"#;
        let cap: Cap = serde_json::from_str(json).expect("cap parses");
        assert_eq!(cap.title, "Create Grinder Tool Task");
        assert_eq!(cap.primary_alias(), "grinder_task");
        assert!(
            cap.get_stdin_media_urn().is_none(),
            "no stdin source means no stdin support"
        );
    }

    // TEST141: URL has the right shape — protocol, host, /caps/ prefix, 64 hex chars, no extension.
    #[test]
    fn test141_per_cap_url_shape() {
        let url = cap_registry_url(
            "cap:in=\"media:listing-id\";use-grinder;out=\"media:id;task\"",
        );
        let hash = urn_hash_of(&url);
        assert_eq!(hash.len(), 64, "SHA-256 hex digest is 64 characters");
        assert!(hash.chars().all(|c| c.is_ascii_hexdigit()));
        assert!(url.ends_with("/1.json"), "the defver is the last segment: {url}");
    }

    // TEST142: Different tag orders normalise to the same URL — the canonicaliser strips the variation before hashing.
    #[test]
    fn test142_normalize_handles_different_tag_orders() {
        let a = cap_registry_url(
            "cap:test;in=\"media:enc=utf8\";out=\"media:record\"",
        );
        let b = cap_registry_url(
            "cap:in=\"media:enc=utf8\";out=\"media:record\";test",
        );
        assert_eq!(a, b, "different tag orders produce the same URL");
    }

    // TEST143: Default config points at https://fabric.capdag.com/ unless overridden by CDG_FABRIC_REGISTRY_URL.
    #[test]
    fn test143_default_config() {
        let config = RegistryConfig::default();
        match std::env::var("CDG_FABRIC_REGISTRY_URL") {
            Ok(url) if !url.is_empty() => assert_eq!(config.anchor, url),
            _ => assert_eq!(config.anchor, "https://fabric.capdag.com"),
        }
    }

    // TEST144: Test custom registry URL updates the anchor, which is all a client is told
    #[test]
    fn test144_custom_registry_url() {
        let config = RegistryConfig::default().with_anchor("https://localhost:8888");
        assert_eq!(config.anchor, "https://localhost:8888");
    }

    // TEST1893: a fabric's cache folder is its CHARTER's slug, and a charter
    // stored there is what an offline client finds its fabric by — matched by
    // anchor, never by folder name. A prod-populated cache can therefore
    // never satisfy a staging lookup: two registries have two charters and
    // two slugs, whatever their URLs look like. The charter used is a real
    // signed fixture, checked against its own roots.
    #[tokio::test]
    async fn test1893_cache_folder_is_the_charters_slug_and_found_by_anchor() {
        const ROOT_A: &str = include_str!("../../tests/fixtures/nocommit/signing/root_a.pubkey");
        const ROOT_B: &str = include_str!("../../tests/fixtures/nocommit/signing/root_b.pubkey");
        const ROOT_C: &str = include_str!("../../tests/fixtures/nocommit/signing/root_c.pubkey");
        const META: &str = include_str!("../../tests/fixtures/nocommit/signing/meta.json");
        const FABRIC: &[u8] = include_bytes!("../../tests/fixtures/nocommit/signing/charter-fabric.json");
        const FABRIC_SIG: &[u8] = include_bytes!("../../tests/fixtures/nocommit/signing/charter-fabric.json.sig");
        let trust = crate::bifaci::trust::charter_trust_from(&[ROOT_A, ROOT_B, ROOT_C]).unwrap();
        let meta: serde_json::Value = serde_json::from_str(META).unwrap();
        let now = meta["issued_at"].as_u64().unwrap() + 86_400;
        let anchor = "https://registry.example/fabric";
        let verified = crate::bifaci::charter::verify(
            FABRIC,
            FABRIC_SIG,
            &trust,
            &mg_srel::CharterExpectation { anchor: Some(anchor), kind: RegistryKind::Fabric.wire_name(), environment: None },
            now,
        )
        .expect("the fixture fabric charter verifies");

        let cache = tempfile::tempdir().unwrap();
        // Another registry's folder is beside it, and is not taken for it.
        std::fs::create_dir_all(cache.path().join("fabric.capdag.com")).unwrap();
        mg_srel::store(&verified, &cache.path().join("example-fabric")).unwrap();

        let client = reqwest::Client::new();
        let found = resolve_charter(&client, cache.path(), anchor, false, &trust, now)
            .await
            .expect("the stored charter is found offline, by its anchor");
        assert_eq!(found.charter.slug, "example-fabric");
        let locations = FabricLocations::from_charter(&found.charter).unwrap();
        assert_eq!(
            locations.manifest(11),
            "https://registry.example/fabric/manifest/11.json",
            "the manifest is where the charter says, not where a URL convention would put it"
        );
    }

    // TEST8139: live-source enumeration is MANIFEST-backed with the
    // metadata.content pairing — a live def the cap-driven cache warm never
    // touches (live references are referenced by NO cap) still enumerates,
    // and content lookup matches by urn EQUIVALENCE, not spelling. A silent
    // empty catalog here is the bug that shipped a dead microphone button.
    #[tokio::test]
    async fn test8139_live_source_defs_manifest_backed_with_pairing() {
        let registry = FabricRegistry::new_for_test();
        registry.insert_cached_media_def_for_test(StoredMediaDef {
            urn: "media:audio;live;microphone".to_string(),
            version: 1,
            media_type: "application/x-live-feed-reference".to_string(),
            title: "Microphone Feed Reference".to_string(),
            metadata: Some(serde_json::json!({ "direction": "in", "content": "media:audio;audio-frames;pcm" })),
            ..Default::default()
        }).expect("the registry cache holds the test media def");
        registry.insert_cached_media_def_for_test(StoredMediaDef {
            urn: "media:audio;audio-frames;pcm".to_string(),
            version: 1,
            media_type: "audio/x-raw".to_string(),
            title: "PCM Audio Frames".to_string(),
            ..Default::default()
        }).expect("the registry cache holds the test media def");

        let defs = registry.live_source_defs().await.expect("enumeration succeeds");
        assert_eq!(
            defs,
            vec![(
                "media:audio;live;microphone".to_string(),
                "media:audio;audio-frames;pcm".to_string(),
                "Microphone Feed Reference".to_string()
            )],
            "exactly the live def, with its pairing — content defs are not live sources"
        );

        // Content lookup by EQUIVALENCE: a reordered spelling of the same
        // reference resolves the same pairing.
        let reordered = crate::MediaUrn::from_string("media:microphone;live;audio")
            .expect("reordered reference parses");
        assert_eq!(
            registry
                .live_source_content_urn(&reordered)
                .await
                .expect("lookup succeeds"),
            Some("media:audio;audio-frames;pcm".to_string())
        );
    }

    // TEST24739: the camera is not in this release, whatever the manifest
    // declares: beside a microphone and a cartridge's own feed, a webcam the
    // manifest defines is no live source and its frames begin no plan, and
    // asking for it by name is refused in the one text, however it is spelt.
    #[tokio::test]
    async fn test24739_a_webcam_the_manifest_declares_is_not_offered() {
        let registry = FabricRegistry::new_for_test();
        for (urn, content) in [
            ("media:audio;live;microphone", "media:audio;audio-frames;pcm"),
            ("media:image;live;webcam", "media:image;video-frame"),
            ("media:live;market-quotes", "media:market-quote"),
        ] {
            registry
                .insert_cached_media_def_for_test(StoredMediaDef {
                    urn: urn.to_string(),
                    version: 1,
                    media_type: "application/x-live-feed-reference".to_string(),
                    title: urn.to_string(),
                    metadata: Some(serde_json::json!({ "direction": "in", "content": content })),
                    ..Default::default()
                })
                .unwrap();
        }
        let sources: Vec<String> = registry.live_source_defs().await.unwrap().into_iter().map(|(urn, _, _)| urn).collect();
        assert_eq!(sources, ["media:audio;live;microphone", "media:live;market-quotes"]);
        let frames = crate::MediaUrn::from_string("media:image;video-frame").unwrap();
        let contents = crate::planner::live_cap_fab::LiveCapFab::live_contents_of(&registry).await.unwrap();
        assert_eq!(contents.len(), 2);
        assert!(!contents.iter().any(|content| content.is_equivalent(&frames)), "{contents:?}");
        for spelt in ["media:image;live;webcam", "media:webcam;live;image"] {
            let refused = registry
                .live_source_content_urn(&crate::MediaUrn::from_string(spelt).unwrap())
                .await
                .expect_err("a camera is refused");
            assert_eq!(refused.to_string(), crate::capture::NO_CAMERA, "{spelt}");
        }
        let microphone = crate::MediaUrn::from_string("media:audio;live;microphone").unwrap();
        assert!(registry.live_source_content_urn(&microphone).await.unwrap().is_some());
    }

    // TEST7404: the media of the pinned manifest are read once to tell its
    // live feeds and its file types: asking for the live feeds and the file
    // types again, any number of times, reads none of them again. A manifest
    // whose media changed is read again, once, and answers with its new feed.
    #[tokio::test]
    async fn test7404_the_live_feeds_of_a_manifest_are_read_from_it_once() {
        let registry = FabricRegistry::new_for_test();
        let feed = |urn: &str, content: &str| StoredMediaDef {
            urn: urn.to_string(),
            version: 1,
            media_type: "application/x-live-feed-reference".to_string(),
            title: format!("{urn} feed"),
            metadata: Some(serde_json::json!({ "direction": "in", "content": content })),
            ..Default::default()
        };
        let content = |urn: &str| StoredMediaDef {
            urn: urn.to_string(),
            version: 1,
            media_type: "audio/x-raw".to_string(),
            title: urn.to_string(),
            ..Default::default()
        };
        registry.insert_cached_media_def_for_test(feed("media:audio;live;microphone", "media:audio;audio-frames;pcm")).unwrap();
        registry.insert_cached_media_def_for_test(content("media:audio;audio-frames;pcm")).unwrap();
        registry.insert_cached_media_def_for_test(StoredMediaDef {
            extensions: vec!["csv".to_string()],
            ..content("media:enc=utf8;ext=csv;fmt=csv;list;record")
        }).unwrap();
        assert_eq!(registry.media_index_reads_for_test(), 0, "nothing has asked yet");

        for _ in 0..5 {
            assert_eq!(registry.live_source_defs().await.unwrap().len(), 1);
            assert_eq!(crate::planner::live_cap_fab::LiveCapFab::live_contents_of(&registry).await.unwrap().len(), 1);
            assert_eq!(registry.file_type_bookends().await.unwrap().len(), 1);
        }
        assert_eq!(registry.media_index_reads_for_test(), 1, "the manifest's media are read once");

        registry.insert_cached_media_def_for_test(feed("media:live;market-quotes", "media:audio;audio-frames;pcm")).unwrap();
        for _ in 0..5 {
            assert_eq!(registry.live_source_defs().await.unwrap().len(), 2, "the new feed is the manifest's");
        }
        assert_eq!(registry.media_index_reads_for_test(), 2, "a manifest whose media changed is read again, once");
    }

    // TEST7436: every live definition says which way its feed runs: one with
    // no direction, or another than in or out, is an error naming it; a live
    // source is listed by live_source_defs and not by live_output_defs, a
    // live output the other way round, and a live output's opener is the
    // fabric cap it names.
    #[tokio::test]
    async fn test7436_a_live_definition_says_which_way_its_feed_runs() {
        const RECORD: &str = "media:enc=utf8;fmt=json;record";
        let opener_urn = format!(r#"cap:in="{RECORD}";send-to-socket;out="media:void""#);
        let live = |urn: &str, metadata: serde_json::Value| StoredMediaDef {
            urn: urn.to_string(),
            version: 1,
            media_type: "application/x-live-feed-reference".to_string(),
            title: format!("{urn} feed"),
            metadata: Some(metadata),
            ..Default::default()
        };

        let registry = FabricRegistry::new_for_test();
        registry
            .insert_cached_media_def_for_test(live("media:live;quiet", serde_json::json!({ "content": RECORD })))
            .unwrap();
        let refused = registry.live_source_defs().await.expect_err("a live definition with no direction is refused");
        assert!(
            refused.to_string().contains("live media def 'media:live;quiet' says no direction its feed runs: metadata.direction is absent"),
            "{refused}"
        );
        let registry = FabricRegistry::new_for_test();
        registry
            .insert_cached_media_def_for_test(live("media:live;sideways", serde_json::json!({ "direction": "both", "content": RECORD })))
            .unwrap();
        let refused = registry.live_output_defs().await.expect_err("another direction is refused");
        assert!(refused.to_string().contains("metadata.direction is \"both\""), "{refused}");

        let registry = FabricRegistry::new_for_test();
        let mut opener = crate::Cap::new(
            crate::CapUrn::from_string(&opener_urn).unwrap(),
            "Send to a socket".to_string(),
            vec!["send-to-socket".to_string()],
        );
        opener.version = 1;
        registry.add_caps_to_cache(vec![opener]).unwrap();
        registry
            .insert_cached_media_def_for_test(live("media:audio;live;microphone", serde_json::json!({ "direction": "in", "content": "media:audio;audio-frames;pcm" })))
            .unwrap();
        registry
            .insert_cached_media_def_for_test(live("media:live;socket", serde_json::json!({ "direction": "out", "content": RECORD, "opened_by": opener_urn })))
            .unwrap();
        let sources: Vec<String> = registry.live_source_defs().await.unwrap().into_iter().map(|(urn, _, _)| urn).collect();
        let outputs: Vec<(String, String)> =
            registry.live_output_defs().await.unwrap().into_iter().map(|(urn, content, _)| (urn, content)).collect();
        assert_eq!(sources, vec!["media:audio;live;microphone".to_string()], "a live output is no source");
        assert_eq!(outputs, vec![("media:live;socket".to_string(), RECORD.to_string())], "a live source is no output");
        let socket = crate::MediaUrn::from_string("media:live;socket").unwrap();
        let named = registry.live_output_opened_by(&socket).await.unwrap().expect("the output names its opener");
        assert!(named.urn.is_equivalent(&crate::CapUrn::from_string(&opener_urn).unwrap()));
        assert!(
            registry.live_source_opened_by(&socket).await.unwrap().is_none(),
            "a live output is not opened as a source"
        );
    }

    // TEST23710: a cartridge's live family names the cap that lists its
    // choices in metadata.listed_by; a device family names none (the host's
    // capture lists it); a lister that takes an input is a fabric defect,
    // refused naming the definition and the cap.
    #[tokio::test]
    async fn test23710_a_live_source_names_the_cap_that_lists_its_choices() {
        const LIST: &str = "media:enc=utf8;fmt=json;live-device-list;record";
        const QUOTE: &str = "media:enc=utf8;fmt=json;market-quote;record";
        let lister_urn = format!(r#"cap:in="media:void";list-market-quote-feeds;out="{LIST}""#);
        let wrong_urn = format!(r#"cap:in="{QUOTE}";list-from-quote;out="{LIST}""#);
        let live = |urn: &str, metadata: serde_json::Value| StoredMediaDef {
            urn: urn.to_string(),
            version: 1,
            media_type: "application/x-live-feed-reference".to_string(),
            title: format!("{urn} feed"),
            metadata: Some(metadata),
            ..Default::default()
        };
        let cap = |urn: &str, alias: &str| {
            let mut cap = crate::Cap::new(crate::CapUrn::from_string(urn).unwrap(), alias.to_string(), vec![alias.to_string()]);
            cap.version = 1;
            cap
        };
        let registry = FabricRegistry::new_for_test();
        registry
            .add_caps_to_cache(vec![cap(&lister_urn, "list-market-quote-feeds"), cap(&wrong_urn, "list-from-quote")])
            .unwrap();
        registry
            .insert_cached_media_def_for_test(live("media:audio;live;microphone", serde_json::json!({ "direction": "in", "content": "media:audio;audio-frames;pcm" })))
            .unwrap();
        registry
            .insert_cached_media_def_for_test(live("media:live;market-quotes", serde_json::json!({ "direction": "in", "content": QUOTE, "listed_by": lister_urn })))
            .unwrap();
        registry
            .insert_cached_media_def_for_test(live("media:live;wrong-lister", serde_json::json!({ "direction": "in", "content": QUOTE, "listed_by": wrong_urn })))
            .unwrap();

        let quotes = crate::MediaUrn::from_string("media:live;market-quotes").unwrap();
        let named = registry.live_source_listed_by(&quotes).await.unwrap().expect("the family names its lister");
        assert!(named.urn.is_equivalent(&crate::CapUrn::from_string(&lister_urn).unwrap()));
        let microphone = crate::MediaUrn::from_string("media:audio;live;microphone").unwrap();
        assert!(registry.live_source_listed_by(&microphone).await.unwrap().is_none(), "a device family names no lister");
        let wrong = crate::MediaUrn::from_string("media:live;wrong-lister").unwrap();
        let refused = registry.live_source_listed_by(&wrong).await.expect_err("a lister that takes an input is refused");
        assert!(
            refused.to_string().contains("media:live;wrong-lister") && refused.to_string().contains("takes an input"),
            "{refused}"
        );
    }

    // TEST8140: a live def WITHOUT its metadata.content pairing is a fabric
    // defect reported as a HARD error — never silently skipped (a skipped
    // def is an invisible dead device family).
    #[tokio::test]
    async fn test8140_live_def_without_pairing_is_a_hard_error() {
        let registry = FabricRegistry::new_for_test();
        registry.insert_cached_media_def_for_test(StoredMediaDef {
            urn: "media:image;live;webcam".to_string(),
            version: 1,
            media_type: "application/x-live-feed-reference".to_string(),
            title: "Webcam Feed Reference".to_string(),
            metadata: None,
            ..Default::default()
        }).expect("the registry cache holds the test media def");
        let err = registry
            .live_source_defs()
            .await
            .expect_err("a pairing-less live def must fail loudly");
        assert!(
            err.to_string().contains("metadata.content"),
            "the error names the missing pairing: {err}"
        );
    }

    // TEST6388: Per-cap URL is /caps/<sha256-hex> — no URN-grammar characters in the path, no percent-encoding gymnastics.
    #[test]
    fn test6388_per_cap_url_uses_sha256() {
        let url = cap_registry_url(
            "cap:in=\"media:enc=utf8\";test;out=\"media:record\"",
        );
        assert!(url.contains("/caps/"));
        assert!(
            !url.contains("cap:"),
            "URL must not contain raw cap: URN syntax"
        );
        assert!(
            !url.contains("%3A") && !url.contains("%3D") && !url.contains("%3B"),
            "URL must not contain percent-encoded URN characters"
        );
    }

    // TEST6391: Equivalent URNs (different tag order, etc.) hash to the same key.
    #[test]
    fn test6391_same_cap_different_spellings_same_url() {
        let a = cap_registry_url(
            "cap:in=\"media:listing-id\";use-grinder;out=\"media:id;task\"",
        );
        let b = cap_registry_url(
            "cap:out=\"media:id;task\";in=\"media:listing-id\";use-grinder",
        );
        assert_eq!(a, b, "equivalent URNs must hash to the same registry key");
    }
}

/// The disk cache shared by processes that run at once, and by capdag
/// releases pinned at different fabric manifests.
#[cfg(test)]
mod concurrent_cache_tests {
    use super::*;

    /// A registry whose cache is a directory of this test's own.
    fn registry_at(cache_dir: PathBuf) -> FabricRegistry {
        let mut registry = FabricRegistry::new_for_test();
        registry.cache_dir = cache_dir;
        registry
    }

    const URN: &str = r#"cap:in="media:void";shared-entry;out="media:record""#;

    /// The cap `URN` at defver 3, titled `title`, with a documentation large
    /// enough that writing it takes more than one step.
    fn variant(title: &str) -> Cap {
        let mut cap = Cap::new(
            crate::CapUrn::from_string(URN).unwrap(),
            title.to_string(),
            vec!["shared-entry".to_string()],
        );
        cap.version = 3;
        cap.add_output(crate::cap::definition::CapOutput::new("media:record", "record", "The record"));
        cap.documentation = Some(format!("{title}\n").repeat(2_000));
        cap
    }

    fn pinned(version: u32) -> Manifest {
        let mut manifest = Manifest::empty(version);
        manifest.caps.insert(normalize_cap_urn(URN).unwrap(), 3);
        manifest
    }

    fn store(cache_dir: &Path, cap: &Cap) {
        let file = cache::entry_path(cache_dir, "caps", &normalize_cap_urn(URN).unwrap(), 3);
        let entry = CapCacheEntry { definition: cap.clone() };
        cache::store_entry(&file, &entry, "cap").expect("the entry is written");
    }

    // TEST1990: many readers and writers on one cache entry at once: every
    // read finds no entry or one whole entry a writer wrote, never part of one
    // and never an error, and no temporary file is left behind. The readers
    // read for as long as any writer writes, so every write overlaps reads.
    #[test]
    fn test1990_concurrent_readers_and_writers_never_see_a_torn_entry() {
        use std::sync::atomic::{AtomicBool, AtomicUsize};
        let dir = tempfile::TempDir::new().expect("temp dir");
        let cache_dir = cache::version_dir(dir.path(), 11);
        let manifest = pinned(11);
        let variants: Vec<Cap> = (0..4).map(|n| variant(&format!("written by writer {n}"))).collect();
        let writing = AtomicUsize::new(variants.len());
        let reads = AtomicUsize::new(0);
        let done = AtomicBool::new(false);

        let failures: Vec<String> = std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for cap in &variants {
                let (cache_dir, writing, done) = (&cache_dir, &writing, &done);
                handles.push(scope.spawn(move || {
                    for _ in 0..400 {
                        store(cache_dir, cap);
                    }
                    if writing.fetch_sub(1, Ordering::SeqCst) == 1 {
                        done.store(true, Ordering::SeqCst);
                    }
                    Vec::new()
                }));
            }
            for _ in 0..4 {
                let (cache_dir, manifest, variants, done, reads) = (&cache_dir, &manifest, &variants, &done, &reads);
                handles.push(scope.spawn(move || {
                    let mut failures = Vec::new();
                    while !done.load(Ordering::SeqCst) {
                        reads.fetch_add(1, Ordering::Relaxed);
                        match load_pinned_entries(cache_dir, manifest) {
                            Ok(entries) => {
                                if let Some(cap) = entries.caps.values().next() {
                                    if !variants.iter().any(|v| {
                                        v.title == cap.title && v.documentation == cap.documentation
                                    }) {
                                        failures.push(format!("read a cap no writer wrote: {}", cap.title));
                                    }
                                }
                            }
                            Err(error) => failures.push(error.to_string()),
                        }
                    }
                    failures
                }));
            }
            handles.into_iter().flat_map(|h| h.join().expect("no panic")).collect()
        });

        assert!(reads.load(Ordering::Relaxed) > 0, "the readers read while the writers wrote");
        assert!(failures.is_empty(), "{} torn or failed reads, first: {:?}", failures.len(), failures.first());
        let loaded = load_pinned_entries(&cache_dir, &manifest).unwrap().caps;
        assert_eq!(loaded.len(), 1, "the entry is there at the end");
        let folder = cache::entry_path(&cache_dir, "caps", &normalize_cap_urn(URN).unwrap(), 3);
        let left: Vec<_> = fs::read_dir(folder.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(left, vec!["3.json".to_string()], "no temporary file is left behind");
    }

    // TEST1991: two fabric manifest versions share one registry folder: each
    // keeps its entries in a folder of its own, and reads only what was cached
    // for it, even where both manifests pin the same definition at the same
    // defver.
    #[test]
    fn test1991_two_manifest_versions_read_only_their_own_entries() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let v10 = cache::version_dir(dir.path(), 10);
        let v13 = cache::version_dir(dir.path(), 13);
        assert_ne!(v10, v13, "each manifest version has a folder of its own");

        store(&v10, &variant("cached for manifest 10"));
        assert!(
            load_pinned_entries(&v13, &pinned(13)).unwrap().caps.is_empty(),
            "manifest 13 does not read what was cached for manifest 10"
        );

        store(&v13, &variant("cached for manifest 13"));
        let title = |dir: &Path, version: u32| {
            load_pinned_entries(dir, &pinned(version)).unwrap().caps.values().next().unwrap().title.clone()
        };
        assert_eq!(title(&v10, 10), "cached for manifest 10");
        assert_eq!(title(&v13, 13), "cached for manifest 13");

        let a = FabricRegistry::new_for_test_with_config_and_version(RegistryConfig::default(), 10);
        let b = FabricRegistry::new_for_test_with_config_and_version(RegistryConfig::default(), 13);
        assert_ne!(a.cache_dir(), b.cache_dir(), "registries at two manifests cache in two folders");
        assert_eq!(a.cache_dir().parent(), b.cache_dir().parent(), "under one registry folder");
    }

    /// The manifest file every capdag library's media index fixtures were
    /// written for (`tests/fixtures/media_index/`): manifest 13, naming a file
    /// type, two live feeds and a content-only JSON record.
    const MEDIA_INDEX_MANIFEST: &[u8] = include_bytes!("../../tests/fixtures/media_index/manifest.json");

    /// The media index each capdag library wrote for `MEDIA_INDEX_MANIFEST`,
    /// by the library's name.
    const MEDIA_INDEX_WRITTEN: [(&str, &[u8]); 4] = [
        ("rs", include_bytes!("../../tests/fixtures/media_index/rs.json")),
        ("go", include_bytes!("../../tests/fixtures/media_index/go.json")),
        ("py", include_bytes!("../../tests/fixtures/media_index/py.json")),
        ("objc", include_bytes!("../../tests/fixtures/media_index/objc.json")),
    ];

    /// `MEDIA_INDEX_MANIFEST`, kept in `cache_dir` as a fetched manifest is,
    /// and as read from there.
    fn kept_manifest(cache_dir: &Path) -> (Manifest, PathBuf) {
        fs::create_dir_all(cache_dir).unwrap();
        let file = cache_dir.join(cache::MANIFEST_FILE);
        fs::write(&file, MEDIA_INDEX_MANIFEST).unwrap();
        (serde_json::from_slice(MEDIA_INDEX_MANIFEST).unwrap(), file)
    }

    /// The media index of `MEDIA_INDEX_MANIFEST`.
    fn kept_manifest_index() -> MediaIndex {
        MediaIndex {
            file_types: vec![("media:enc=utf8;ext=csv;fmt=csv;list;record".to_string(), 2)],
            live_feeds: vec![
                ("media:audio;live;microphone".to_string(), 1),
                ("media:live;market-quotes".to_string(), 3),
            ],
        }
    }

    // TEST7186: the media index of a manifest (its file types and its live
    // feeds) is worked out once and kept beside it, in its version's folder;
    // read back while that manifest file is unchanged, its media URNs are not
    // parsed again; a manifest file that changed (fetched again) is read
    // afresh and its index replaced; a manifest made in memory, with no file,
    // leaves nothing behind; the file types an older release kept are neither
    // read nor removed
    #[test]
    fn test7186_the_media_index_is_kept_beside_the_manifest_it_was_read_from() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let cache_dir = cache::version_dir(dir.path(), 13);
        let (manifest, manifest_file) = kept_manifest(&cache_dir);
        let index_file = cache_dir.join(cache::MEDIA_INDEX_FILE);
        let older = cache_dir.join("file_types.json");
        fs::write(&older, "an older release's file types").unwrap();
        let index = kept_manifest_index();

        assert_eq!(media_index_of(&cache_dir, Some(&manifest_file), &manifest).unwrap(), index);
        assert!(index_file.is_file(), "the media index is kept beside the manifest");

        // The same manifest file, with an entry that is no media URN in the
        // manifest held in memory: the kept answer is given, so no URN of the
        // manifest was parsed.
        let mut unparsable = manifest.clone();
        unparsable.media.insert("not a media urn".to_string(), 1);
        assert_eq!(media_index_of(&cache_dir, Some(&manifest_file), &unparsable).unwrap(), index);

        // The manifest file changed: the kept index is not its own, and is
        // worked out again and replaced.
        let mut more = manifest.clone();
        more.media.insert("media:live;random-numbers".to_string(), 4);
        fs::write(&manifest_file, serde_json::to_vec(&more).unwrap()).unwrap();
        let again = media_index_of(&cache_dir, Some(&manifest_file), &more).expect("read afresh");
        assert_eq!(again.live_feeds.len(), 3, "{again:?}");
        let kept: serde_json::Value = serde_json::from_slice(&fs::read(&index_file).unwrap()).unwrap();
        assert_eq!(kept["live_feeds"].as_array().unwrap().len(), 3, "the kept index is replaced: {kept}");
        fs::write(&manifest_file, serde_json::to_vec(&unparsable).unwrap()).unwrap();
        let error = media_index_of(&cache_dir, Some(&manifest_file), &unparsable)
            .expect_err("a manifest file that changed is read afresh");
        assert!(error.to_string().contains("'not a media urn'"), "{error}");
        assert_eq!(fs::read_to_string(&older).unwrap(), "an older release's file types", "left alone");

        let memory = tempfile::TempDir::new().expect("temp dir");
        let memory_dir = cache::version_dir(memory.path(), 13);
        fs::create_dir_all(&memory_dir).unwrap();
        assert_eq!(media_index_of(&memory_dir, None, &manifest).unwrap(), index);
        assert!(!memory_dir.join(cache::MEDIA_INDEX_FILE).exists(), "nothing is kept for a manifest with no file");
    }

    // TEST7187: a kept media index that cannot be read is an error naming its
    // file, never worked out again in silence: one that does not parse, and
    // one that lacks a field (as the file types an older release kept do)
    #[test]
    fn test7187_a_corrupt_kept_media_index_is_an_error_naming_the_file() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let cache_dir = cache::version_dir(dir.path(), 13);
        let (manifest, manifest_file) = kept_manifest(&cache_dir);
        let index_file = cache_dir.join(cache::MEDIA_INDEX_FILE);
        let sha = serde_json::from_slice::<serde_json::Value>(MEDIA_INDEX_WRITTEN[0].1).unwrap()["manifest_sha256"].clone();
        for corrupt in [
            "{\"manifest_sha256\": \"ab".to_string(),
            serde_json::json!({ "manifest_sha256": sha, "file_types": [] }).to_string(),
        ] {
            fs::write(&index_file, &corrupt).unwrap();
            let error = media_index_of(&cache_dir, Some(&manifest_file), &manifest)
                .expect_err("a corrupt file is an error");
            let message = error.to_string();
            assert!(matches!(error, FabricRegistryError::CacheError(_)), "{error:?}");
            assert!(message.contains(&index_file.display().to_string()), "names the file: {message}");
            assert!(message.contains("corrupt"), "{message}");
            assert_eq!(fs::read_to_string(&index_file).unwrap(), corrupt, "the file is left for whoever reads the error");
        }
    }

    // TEST7405: every capdag library reads the media index any of them wrote:
    // each one's index of the fixture manifest is read back, not worked out
    // again, and gives the same file types and live feeds; and the index this
    // library writes is the one its fixture holds, byte for byte
    #[test]
    fn test7405_every_library_reads_the_media_index_any_of_them_wrote() {
        for (library, written) in MEDIA_INDEX_WRITTEN {
            let dir = tempfile::TempDir::new().expect("temp dir");
            let cache_dir = cache::version_dir(dir.path(), 13);
            let (manifest, manifest_file) = kept_manifest(&cache_dir);
            fs::write(cache_dir.join(cache::MEDIA_INDEX_FILE), written).unwrap();
            // An entry that is no media URN in the manifest held in memory:
            // only an index read back answers.
            let mut unparsable = manifest.clone();
            unparsable.media.insert("not a media urn".to_string(), 1);
            assert_eq!(
                media_index_of(&cache_dir, Some(&manifest_file), &unparsable)
                    .unwrap_or_else(|e| panic!("the index {library} wrote is read: {e}")),
                kept_manifest_index(),
                "the index {library} wrote"
            );
        }

        let dir = tempfile::TempDir::new().expect("temp dir");
        let cache_dir = cache::version_dir(dir.path(), 13);
        let (manifest, manifest_file) = kept_manifest(&cache_dir);
        media_index_of(&cache_dir, Some(&manifest_file), &manifest).unwrap();
        let mine = fs::read(cache_dir.join(cache::MEDIA_INDEX_FILE)).unwrap();
        assert_eq!(
            String::from_utf8(mine).unwrap(),
            String::from_utf8(MEDIA_INDEX_WRITTEN[0].1.to_vec()).unwrap(),
            "the Rust library writes the index its fixture holds"
        );
    }

    /// The manifest file every capdag library's ends-on fixtures were worked
    /// out for (`tests/fixtures/ends_on/`): manifest 13, naming a CSV record
    /// with and without `list`, a PDF, a PNG and `media:`.
    const ENDS_ON_MANIFEST: &[u8] = include_bytes!("../../tests/fixtures/ends_on/manifest.json");

    /// The ends-on answers each capdag library kept for `ENDS_ON_NODES`
    /// against `ENDS_ON_MANIFEST`, by the library's name.
    const ENDS_ON_WRITTEN: [(&str, &[u8]); 4] = [
        ("rs", include_bytes!("../../tests/fixtures/ends_on/rs.json")),
        ("go", include_bytes!("../../tests/fixtures/ends_on/go.json")),
        ("py", include_bytes!("../../tests/fixtures/ends_on/py.json")),
        ("objc", include_bytes!("../../tests/fixtures/ends_on/objc.json")),
    ];

    /// The nodes the ends-on fixtures answer: one whose two parts end on two
    /// definitions, one that ends on itself, one with a part no definition is
    /// (`jpeg`), and `media:`, which is no published definition.
    const ENDS_ON_NODES: [&str; 4] = [
        "media:enc=utf8;ext=csv;fmt=csv;?list;record",
        "media:ext=pdf;pdf",
        "media:ext=jpeg|png;image",
        "media:",
    ];

    fn media_urns(urns: &[&str]) -> Vec<crate::MediaUrn> {
        urns.iter().map(|urn| crate::MediaUrn::from_string(urn).unwrap()).collect()
    }

    fn ends_on_nodes(more: &[&str]) -> HashSet<crate::MediaUrn> {
        media_urns(&ENDS_ON_NODES).into_iter().chain(media_urns(more)).collect()
    }

    /// `ENDS_ON_MANIFEST`, kept in `cache_dir` as a fetched manifest is, and
    /// as read from there.
    fn kept_ends_on_manifest(cache_dir: &Path) -> (Manifest, PathBuf) {
        fs::create_dir_all(cache_dir).unwrap();
        let file = cache_dir.join(cache::MANIFEST_FILE);
        fs::write(&file, ENDS_ON_MANIFEST).unwrap();
        (serde_json::from_slice(ENDS_ON_MANIFEST).unwrap(), file)
    }

    /// What the proved `endsOn` answers for `ENDS_ON_NODES` against the
    /// fixture manifest's published media, each node that ends on them.
    fn ends_on_answers() -> HashMap<crate::MediaUrn, Vec<crate::MediaUrn>> {
        HashMap::from([
            (
                crate::MediaUrn::from_string("media:enc=utf8;ext=csv;fmt=csv;?list;record").unwrap(),
                media_urns(&["media:enc=utf8;ext=csv;fmt=csv;record", "media:enc=utf8;ext=csv;fmt=csv;list;record"]),
            ),
            (crate::MediaUrn::from_string("media:ext=pdf;pdf").unwrap(), media_urns(&["media:ext=pdf;pdf"])),
        ])
    }

    /// The node URNs the ends-on answers kept at `file` hold, in order.
    fn kept_ends_on_nodes(file: &Path) -> Vec<String> {
        let kept: serde_json::Value = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
        kept["ends_on"].as_object().unwrap().keys().cloned().collect()
    }

    // TEST7443: the proved endsOn's answers for a graph's nodes are worked out
    // once per node and kept beside the manifest they were worked out from:
    // the same nodes are answered alike with the kept file and without it,
    // and with it the manifest's media are not read at all; a node the file
    // does not hold yet is worked out and added, the others kept; a manifest
    // file that changed has its answers worked out afresh and replaced; a
    // manifest made in memory keeps nothing
    #[test]
    fn test7443_ends_on_answers_are_kept_beside_the_manifest() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let cache_dir = cache::version_dir(dir.path(), 13);
        let (manifest, manifest_file) = kept_ends_on_manifest(&cache_dir);
        let kept_file = cache_dir.join(cache::ENDS_ON_FILE);
        let nodes = ends_on_nodes(&[]);

        // Without the file: worked out by the model, and the same as the
        // model answers each node itself.
        let published = published_media(&manifest).unwrap();
        let by_the_model: HashMap<crate::MediaUrn, Vec<crate::MediaUrn>> =
            nodes.iter().filter_map(|node| Some((node.clone(), node.ends_on(&published)?))).collect();
        assert_eq!(by_the_model, ends_on_answers());
        let parses = published_media_parses();
        let mut held = None;
        let ending = published_ends_of(&cache_dir, Some(&manifest_file), &manifest, &mut held, &nodes).unwrap();
        assert_eq!(ending, ends_on_answers());
        assert_eq!(published_media_parses(), parses + 1, "the manifest's media are parsed once");
        assert!(kept_file.is_file(), "the answers are kept beside the manifest");

        // With the file, in a registry that holds nothing yet, and an entry
        // that is no media URN in the manifest held in memory: the same
        // answers, and no URN of the manifest was parsed.
        let mut unparsable = manifest.clone();
        unparsable.media.insert("not a media urn".to_string(), 1);
        let mut held = None;
        let ending = published_ends_of(&cache_dir, Some(&manifest_file), &unparsable, &mut held, &nodes).unwrap();
        assert_eq!(ending, ends_on_answers());
        assert_eq!(published_media_parses(), parses + 1, "the kept answers are read, the manifest's media are not");

        // A node the file does not hold yet: worked out and added, the
        // others kept.
        let png = crate::MediaUrn::from_string("media:ext=png;image;png").unwrap();
        let with_png = ends_on_nodes(&["media:ext=png;image;png"]);
        let ending = published_ends_of(&cache_dir, Some(&manifest_file), &manifest, &mut held, &with_png).unwrap();
        assert_eq!(ending[&png], vec![png.clone()]);
        assert_eq!(published_media_parses(), parses + 2, "a node not answered yet is worked out");
        let kept: serde_json::Value = serde_json::from_slice(&fs::read(&kept_file).unwrap()).unwrap();
        assert_eq!(kept_ends_on_nodes(&kept_file).len(), ENDS_ON_NODES.len() + 1, "every node asked about is kept: {kept}");
        assert!(kept["ends_on"]["media:ext=jpeg|png;image"].is_null(), "a node that ends on nothing is kept as such: {kept}");
        published_ends_of(&cache_dir, Some(&manifest_file), &unparsable, &mut None, &with_png).unwrap();
        assert_eq!(published_media_parses(), parses + 2, "every one of them is read back");

        // The manifest file changed, and now publishes both shapes of the
        // image node: the kept answers are not its own, and are worked out
        // again and replaced.
        let mut more = manifest.clone();
        more.media.insert("media:ext=jpeg;image".to_string(), 1);
        more.media.insert("media:ext=png;image".to_string(), 1);
        fs::write(&manifest_file, serde_json::to_vec(&more).unwrap()).unwrap();
        let ending = published_ends_of(&cache_dir, Some(&manifest_file), &more, &mut None, &nodes).unwrap();
        assert_eq!(
            ending[&crate::MediaUrn::from_string("media:ext=jpeg|png;image").unwrap()],
            media_urns(&["media:ext=jpeg;image", "media:ext=png;image"])
        );
        assert_eq!(published_media_parses(), parses + 3, "a manifest file that changed is read afresh");
        assert_eq!(kept_ends_on_nodes(&kept_file).len(), ENDS_ON_NODES.len(), "the kept answers are replaced");

        let memory = tempfile::TempDir::new().expect("temp dir");
        let memory_dir = cache::version_dir(memory.path(), 13);
        fs::create_dir_all(&memory_dir).unwrap();
        let ending = published_ends_of(&memory_dir, None, &manifest, &mut None, &nodes).unwrap();
        assert_eq!(ending, ends_on_answers());
        assert!(!memory_dir.join(cache::ENDS_ON_FILE).exists(), "nothing is kept for a manifest with no file");
    }

    // TEST7444: kept ends-on answers that cannot be read are an error naming
    // their file and saying how to have them worked out again, never taken
    // for answers or worked out again in silence: a file that does not parse,
    // one that lacks a field, and one naming what is no media URN
    #[test]
    fn test7444_corrupt_kept_ends_on_answers_are_an_error_naming_the_file() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let cache_dir = cache::version_dir(dir.path(), 13);
        let (manifest, manifest_file) = kept_ends_on_manifest(&cache_dir);
        let kept_file = cache_dir.join(cache::ENDS_ON_FILE);
        let sha = serde_json::from_slice::<serde_json::Value>(ENDS_ON_WRITTEN[0].1).unwrap()["manifest_sha256"].clone();
        for corrupt in [
            "{\"manifest_sha256\": \"ab".to_string(),
            serde_json::json!({ "manifest_sha256": sha }).to_string(),
            serde_json::json!({ "manifest_sha256": sha, "ends_on": { "media:ext=pdf;pdf": ["not a media urn"] } }).to_string(),
        ] {
            fs::write(&kept_file, &corrupt).unwrap();
            let error = published_ends_of(&cache_dir, Some(&manifest_file), &manifest, &mut None, &ends_on_nodes(&[]))
                .expect_err("corrupt answers are an error");
            let message = error.to_string();
            assert!(matches!(error, FabricRegistryError::CacheError(_)), "{error:?}");
            assert!(message.contains(&kept_file.display().to_string()), "names the file: {message}");
            assert!(message.contains("corrupt"), "{message}");
            assert!(message.contains("remove the file, or run `capdag cache clear`"), "{message}");
            assert_eq!(fs::read_to_string(&kept_file).unwrap(), corrupt, "the file is left for whoever reads the error");
        }
    }

    // TEST7445: every capdag library reads the ends-on answers any of them
    // kept: each one's answers for the fixture nodes are read back, not
    // worked out again, and are the same; and the answers this library keeps
    // are the ones its fixture holds, byte for byte
    #[test]
    fn test7445_every_library_reads_the_ends_on_answers_any_of_them_kept() {
        let parses = published_media_parses();
        for (library, written) in ENDS_ON_WRITTEN {
            let dir = tempfile::TempDir::new().expect("temp dir");
            let cache_dir = cache::version_dir(dir.path(), 13);
            let (manifest, manifest_file) = kept_ends_on_manifest(&cache_dir);
            fs::write(cache_dir.join(cache::ENDS_ON_FILE), written).unwrap();
            let mut unparsable = manifest.clone();
            unparsable.media.insert("not a media urn".to_string(), 1);
            assert_eq!(
                published_ends_of(&cache_dir, Some(&manifest_file), &unparsable, &mut None, &ends_on_nodes(&[]))
                    .unwrap_or_else(|e| panic!("the answers {library} kept are read: {e}")),
                ends_on_answers(),
                "the answers {library} kept"
            );
        }
        assert_eq!(published_media_parses(), parses, "every library's answers are read back");

        let dir = tempfile::TempDir::new().expect("temp dir");
        let cache_dir = cache::version_dir(dir.path(), 13);
        let (manifest, manifest_file) = kept_ends_on_manifest(&cache_dir);
        published_ends_of(&cache_dir, Some(&manifest_file), &manifest, &mut None, &ends_on_nodes(&[])).unwrap();
        assert_eq!(
            String::from_utf8(fs::read(cache_dir.join(cache::ENDS_ON_FILE)).unwrap()).unwrap(),
            String::from_utf8(ENDS_ON_WRITTEN[0].1.to_vec()).unwrap(),
            "the Rust library keeps the answers its fixture holds"
        );
    }

    // TEST1992: an entry that is there and is not what its path names is
    // reported naming its file, and left where it is; it is never taken for
    // a missing entry. That covers a body that does not parse, one holding
    // another definition or defver, and a cached manifest that does not parse.
    #[tokio::test]
    async fn test1992_a_corrupt_entry_is_reported_naming_its_file() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let cache_dir = cache::version_dir(dir.path(), 11);
        let manifest = pinned(11);
        let file = cache::entry_path(&cache_dir, "caps", &normalize_cap_urn(URN).unwrap(), 3);
        fs::create_dir_all(file.parent().unwrap()).unwrap();

        fs::write(&file, r#"{"definition": {"urn": "cap:in="#).unwrap();
        let error = load_pinned_entries(&cache_dir, &manifest).expect_err("a truncated entry is an error");
        let message = error.to_string();
        assert!(matches!(error, FabricRegistryError::CacheError(_)), "{error:?}");
        assert!(message.contains(&file.display().to_string()), "names the file: {message}");
        assert!(message.contains("corrupt"), "{message}");
        assert!(file.is_file(), "the file is left for whoever reads the error");

        let mut other = variant("another defver");
        other.version = 4;
        let entry = CapCacheEntry { definition: other };
        cache::store_entry(&file, &entry, "cap").unwrap();
        let error = load_pinned_entries(&cache_dir, &manifest).expect_err("another defver is an error");
        assert!(error.to_string().contains(&file.display().to_string()), "{error}");
        assert!(error.to_string().contains("defver 4"), "{error}");

        let manifest_file = cache_dir.join(cache::MANIFEST_FILE);
        fs::write(&manifest_file, "{\"version\": 11, \"prev").unwrap();
        let locations = layout_locations("http://127.0.0.1:9");
        let error = load_or_fetch_manifest(&cache_dir, &reqwest::Client::new(), &locations, 11, false, &NetworkReach::new("https://fabric.example"))
            .await
            .expect_err("a corrupt manifest is an error, not a fetch");
        assert!(error.to_string().contains(&manifest_file.display().to_string()), "{error}");
        assert!(manifest_file.is_file());
    }

    // TEST7442: opening a cache reads only the entries it holds. A manifest
    // pins far more definitions than a cache holds (fabric manifest 21 pins
    // some 33,000 media, a machine caches a few hundred), and each pin must
    // not cost an attempt to open a file that is not there. What is held is
    // checked as before: an entry that is not what its path names is refused,
    // naming its file.
    #[test]
    fn test7442_opening_a_cache_reads_only_the_entries_it_holds() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let cache_dir = cache::version_dir(dir.path(), 21);
        let mut manifest = Manifest::empty(21);
        for n in 0..10_000 {
            manifest.media.insert(normalize_media_urn(&format!("media:pinned;n={n}")).unwrap(), 1);
        }
        let held = [normalize_media_urn("media:pinned;n=7").unwrap(), normalize_media_urn("media:pinned;n=9001").unwrap()];
        for urn in &held {
            let spec = StoredMediaDef { urn: urn.clone(), version: 1, title: urn.clone(), ..StoredMediaDef::default() };
            cache::store_entry(&cache::entry_path(&cache_dir, "media", urn, 1), &MediaCacheEntry { spec }, "media def")
                .expect("the entry is written");
        }

        let before = cache::entries_opened();
        let loaded = load_pinned_entries(&cache_dir, &manifest).expect("the cache opens");
        assert_eq!(cache::entries_opened() - before, held.len(), "only the held entries are opened");
        let mut found: Vec<&String> = loaded.media.keys().collect();
        found.sort();
        let mut expected: Vec<&String> = held.iter().collect();
        expected.sort();
        assert_eq!(found, expected, "every held entry is loaded");

        let file = cache::entry_path(&cache_dir, "media", &held[0], 1);
        let other = StoredMediaDef { urn: held[0].clone(), version: 2, ..StoredMediaDef::default() };
        cache::store_entry(&file, &MediaCacheEntry { spec: other }, "media def").unwrap();
        let error = load_pinned_entries(&cache_dir, &manifest).expect_err("a held entry at another defver is an error");
        assert!(error.to_string().contains(&file.display().to_string()), "names the file: {error}");
        assert!(error.to_string().contains("defver 2"), "{error}");
    }

    // TEST1993: clearing a manifest version's cache empties its folder and
    // removes the folders the shared layout before it kept in the registry's
    // folder; other manifest versions' folders and the stored charter stay.
    #[test]
    fn test1993_clearing_empties_one_version_and_removes_the_old_shared_folders() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let registry_dir = dir.path().join("example-fabric");
        let v11 = cache::version_dir(&registry_dir, 11);
        let v10 = cache::version_dir(&registry_dir, 10);
        store(&v11, &variant("eleven"));
        store(&v10, &variant("ten"));
        fs::write(v11.join(cache::MANIFEST_FILE), "{}").unwrap();
        fs::write(v11.join(".manifest.json.1-0.tmp"), "half").unwrap();
        fs::write(registry_dir.join("charter.json"), "{}").unwrap();
        for legacy in cache::LEGACY_FOLDERS {
            fs::create_dir_all(registry_dir.join(legacy).join("ab")).unwrap();
            fs::write(registry_dir.join(legacy).join("ab").join("1.json"), "{}").unwrap();
        }

        clear_cache_folder(&v11).expect("clears");

        for kind in cache::KIND_FOLDERS {
            let folder = v11.join(kind);
            assert!(folder.is_dir(), "{kind} stays");
            assert_eq!(fs::read_dir(&folder).unwrap().count(), 0, "{kind} is empty");
        }
        assert_eq!(fs::read_dir(&v11).unwrap().count(), cache::KIND_FOLDERS.len(), "only the kinds' folders are left");
        for legacy in cache::LEGACY_FOLDERS {
            assert!(!registry_dir.join(legacy).exists(), "the old shared {legacy} folder is removed");
        }
        assert_eq!(load_pinned_entries(&v10, &pinned(10)).unwrap().caps.len(), 1, "manifest 10's cache stays");
        assert!(registry_dir.join("charter.json").is_file(), "the charter stays");
    }

    #[test]
    fn test11158_clearing_leaves_the_cache_present_and_empty() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let cache = cache::version_dir(&dir.path().join("fabric.example.com"), 1);
        let registry = registry_at(cache.clone());

        std::fs::create_dir_all(cache.join("caps")).expect("caps");
        std::fs::write(cache.join("caps/stale.json"), "{}").expect("stale entry");

        registry.clear_cache().expect("clears");

        assert!(cache.join("caps").is_dir(), "the directory survives");
        assert!(!cache.join("caps/stale.json").exists(), "its contents do not");
    }

    #[test]
    fn test11159_a_cache_that_does_not_exist_yet_is_created() {
        // The first build on a machine finds nothing here. That is not a
        // failure to report, and the old code silently did nothing at all.
        let dir = tempfile::TempDir::new().expect("temp dir");
        let cache = cache::version_dir(&dir.path().join("never-existed"), 1);
        registry_at(cache.clone()).clear_cache().expect("clears");
        for sub in cache::KIND_FOLDERS {
            assert!(cache.join(sub).is_dir(), "{sub} exists after clearing");
        }
    }

    #[test]
    fn test11160_several_processes_clearing_at_once_all_succeed() {
        // The real failure: a test run starts eight cartridge builds within
        // milliseconds of each other and every one refreshes this same shared
        // directory. Removing the tree and putting it back races — one peer
        // deleting an ancestor while another creates into it is exactly the
        // `No such file or directory` a build died on.
        let dir = tempfile::TempDir::new().expect("temp dir");
        let cache = cache::version_dir(&dir.path().join("shared.example.com"), 1);
        std::fs::create_dir_all(cache.join("caps")).expect("caps");
        for n in 0..200 {
            std::fs::write(cache.join(format!("caps/entry-{n}.json")), "{}").expect("entry");
        }

        let failures: Vec<String> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    let cache = cache.clone();
                    scope.spawn(move || {
                        // Each peer clears repeatedly, so they genuinely
                        // interleave rather than finishing one after another.
                        let mut errors = Vec::new();
                        for _ in 0..20 {
                            if let Err(error) = registry_at(cache.clone()).clear_cache() {
                                errors.push(error.to_string());
                            }
                        }
                        errors
                    })
                })
                .collect();
            handles
                .into_iter()
                .flat_map(|h| h.join().expect("no panic"))
                .collect()
        });

        assert!(
            failures.is_empty(),
            "clearing must tolerate a peer doing the same thing: {failures:?}"
        );
        // The two faces of this race are platform-specific — Linux reports the
        // missing path, macOS reports `Directory not empty` — and a fix for
        // one that leaves the other is half a fix.
        assert!(
            !failures.iter().any(|f| f.contains("not empty") || f.contains("No such file")),
            "neither platform's symptom may survive: {failures:?}"
        );
        for sub in cache::KIND_FOLDERS {
            assert!(cache.join(sub).is_dir(), "{sub} is present at the end");
        }
    }
}

// =============================================================================
// DIM TESTS
// =============================================================================

#[cfg(test)]
mod dim_tests {
    use super::*;
    use sha2::{Digest, Sha256};
    use crate::fabric::dim::{DimTag, StoredDimValue};

    fn dim(name: &str, version: u32, values: &[&str]) -> StoredDim {
        StoredDim {
            name: name.to_string(),
            version,
            title: format!("Title of {name}"),
            documentation: format!("## {name}\nWhat {name} is."),
            values: values
                .iter()
                .map(|v| StoredDimValue {
                    name: v.to_string(),
                    title: v.to_uppercase(),
                    tags: vec![DimTag {
                        key: name.to_string(),
                        value: v.to_string(),
                    }],
                    documentation: Some(format!("The {v} value.")),
                    media_type: None,
                    extensions: Vec::new(),
                })
                .collect(),
        }
    }

    // TEST1966: the Manifest type round-trips a `dims` map (name -> defver)
    // through serde, and a manifest without one is refused: every manifest
    // this library reads names the dims of its snapshot.
    #[test]
    fn test1966_manifest_carries_a_dims_map_and_requires_it() {
        let json = r#"{"version":11,"previous":10,"caps":{},"media":{},"aliases":{},"dims":{"language":1,"file-type":2}}"#;
        let m: Manifest = serde_json::from_str(json).expect("manifest parses");
        assert_eq!(m.dims.get("language").copied(), Some(1));
        assert_eq!(m.dims.get("file-type").copied(), Some(2));
        let back = serde_json::to_value(&m).expect("serializes");
        assert_eq!(back["dims"]["file-type"], 2);

        let without = r#"{"version":11,"previous":10,"caps":{},"media":{},"aliases":{}}"#;
        let err = serde_json::from_str::<Manifest>(without).expect_err("a manifest without dims is refused");
        assert!(err.to_string().contains("dims"), "{err}");
    }

    // TEST1967: get_dim returns a dim the registry holds; a name the pinned
    // manifest does not list is NotFound naming the manifest version, decided
    // before any fetch (the registry is offline, and the error is not the
    // offline one); a string that is no dim name is refused as such.
    #[tokio::test]
    async fn test1967_get_dim_resolves_through_the_manifest() {
        let registry = FabricRegistry::new_for_test();
        registry.insert_cached_dim_for_test(dim("language", 1, &["en", "es"])).expect("the registry cache holds the test dim");
        let got = registry.get_dim("language").await.expect("a held dim resolves");
        assert_eq!(got.value("es").map(|v| v.title.as_str()), Some("ES"));
        assert_eq!(registry.dim_defver_for("language").unwrap(), 1);

        registry.set_offline(true);
        let err = registry.get_dim("tone").await.expect_err("an unlisted dim is not found");
        assert!(
            matches!(&err, FabricRegistryError::NotFound(m) if m.contains("dim 'tone' is not part of manifest v1")),
            "{err}"
        );
        assert!(matches!(
            registry.get_dim("Tone").await,
            Err(FabricRegistryError::ValidationError(_))
        ));
    }

    // TEST1968: a dim is addressed at dims/<sha256-of-name>/<defver>.json, on
    // the registry and in the cache; a body served for it must be that dim at
    // that version, with no field this library does not know, and must hold
    // (values present, names unique).
    #[test]
    fn test1968_a_dim_object_is_the_dim_and_version_asked_for() {
        let locations = layout_locations("https://fabric.example.test");
        let cache = Path::new("/tmp/capdag-test-cache-1968");
        let mut hasher = Sha256::new();
        hasher.update("language".as_bytes());
        let hash = format!("{:x}", hasher.finalize());
        let (url, path) = dim_url_and_cache_path(cache, &locations, "language", 3);
        assert_eq!(url, format!("https://fabric.example.test/dims/{hash}/3.json"));
        assert_eq!(path, cache.join("dims").join(&hash).join("3.json"));

        let good = serde_json::to_vec(&dim("language", 3, &["en"])).unwrap();
        assert_eq!(checked_dim(&good, "language", 3).unwrap().name, "language");
        assert!(matches!(checked_dim(&good, "file-type", 3), Err(FabricRegistryError::ParseError(m)) if m.contains("does not match requested name")));
        assert!(matches!(checked_dim(&good, "language", 2), Err(FabricRegistryError::ParseError(m)) if m.contains("manifest pins defver 2")));

        let mut extra: serde_json::Value = serde_json::from_slice(&good).unwrap();
        extra["predicates"] = serde_json::json!([]);
        assert!(matches!(
            checked_dim(&serde_json::to_vec(&extra).unwrap(), "language", 3),
            Err(FabricRegistryError::ParseError(m)) if m.contains("predicates")
        ));
        let twice = serde_json::to_vec(&dim("language", 3, &["en", "en"])).unwrap();
        assert!(matches!(
            checked_dim(&twice, "language", 3),
            Err(FabricRegistryError::ValidationError(m)) if m.contains("declares value 'en' more than once")
        ));
        let none = serde_json::to_vec(&dim("language", 3, &[])).unwrap();
        assert!(matches!(checked_dim(&none, "language", 3), Err(FabricRegistryError::ValidationError(_))));
    }

    fn cap_with_dims(urn: &str, dims: &[(&str, &str)]) -> Cap {
        let mut cap = Cap::new(CapUrn::from_string(urn).unwrap(), "t".into(), vec!["t".into()]);
        cap.version = 1;
        cap.dims = dims.iter().map(|(d, v)| DimRef::new(*d, *v)).collect();
        cap
    }

    fn spec_with_dims(urn: &str, dims: &[(&str, &str)]) -> StoredMediaDef {
        StoredMediaDef {
            urn: urn.to_string(),
            version: 1,
            media_type: "text/plain".into(),
            title: "t".into(),
            dims: dims.iter().map(|(d, v)| DimRef::new(*d, *v)).collect(),
            ..Default::default()
        }
    }

    use crate::CapUrn;

    // TEST1971: what is loaded from the disk cache is kept only as the pinned
    // manifest names it — a dim at another version is dropped — and a
    // definition is kept only when every dim it names survives with the value
    // it names.
    #[test]
    fn test1971_the_disk_cache_keeps_definitions_only_with_their_pinned_dims() {
        let mut manifest = Manifest::empty(11);
        manifest.dims.insert("language".into(), 2);
        manifest.dims.insert("medium".into(), 1);
        let caps_urns = ["cap:a;in=media:;out=media:", "cap:b;in=media:;out=media:", "cap:c;in=media:;out=media:"];
        for u in caps_urns {
            manifest.caps.insert(normalize_cap_urn(u).unwrap(), 1);
        }
        manifest.media.insert("media:x".into(), 1);
        manifest.media.insert("media:y".into(), 1);

        let mut caps: HashMap<String, Cap> = HashMap::new();
        caps.insert(normalize_cap_urn(caps_urns[0]).unwrap(), cap_with_dims(caps_urns[0], &[("medium", "text")]));
        caps.insert(normalize_cap_urn(caps_urns[1]).unwrap(), cap_with_dims(caps_urns[1], &[("language", "en")]));
        caps.insert(normalize_cap_urn(caps_urns[2]).unwrap(), cap_with_dims(caps_urns[2], &[]));
        let mut specs: HashMap<String, StoredMediaDef> = HashMap::new();
        specs.insert("media:x".into(), spec_with_dims("media:x", &[("medium", "text")]));
        specs.insert("media:y".into(), spec_with_dims("media:y", &[("medium", "audio")]));
        let mut aliases = HashMap::new();
        let mut dims: HashMap<String, StoredDim> = HashMap::new();
        dims.insert("language".into(), dim("language", 1, &["en"])); // the manifest pins 2
        dims.insert("medium".into(), dim("medium", 1, &["text"]));

        retain_pinned(&manifest, &mut caps, &mut specs, &mut aliases, &mut dims);
        assert_eq!(dims.keys().collect::<Vec<_>>(), vec!["medium"], "a dim at another version is dropped");
        let mut kept: Vec<_> = caps.values().map(|c| c.urn_string()).collect();
        kept.sort();
        assert_eq!(
            kept,
            vec![normalize_cap_urn(caps_urns[0]).unwrap(), normalize_cap_urn(caps_urns[2]).unwrap()],
            "the cap naming the dropped dim is dropped with it"
        );
        assert_eq!(specs.keys().collect::<Vec<_>>(), vec!["media:x"], "a value the dim lacks drops the definition");
    }

    // TEST1972: a definition is cached only once every dim it names is held,
    // with the value it names. A dim the manifest does not list is refused
    // naming the definition, the dim and the manifest version, before any
    // fetch; a value the dim does not declare is refused naming all three;
    // one dim named twice is refused.
    #[tokio::test]
    async fn test1972_a_definition_needs_every_dim_it_names() {
        let registry = FabricRegistry::new_for_test();
        registry.insert_cached_dim_for_test(dim("language", 1, &["en"])).expect("the registry cache holds the test dim");
        registry.set_offline(true);
        let ensure = |refs: Vec<DimRef>| {
            let r = &registry;
            async move {
                ensure_dims_cached(
                    "cap 'cap:probe'",
                    &refs,
                    &r.client,
                    &r.cache_dir,
                    &r.cached_dims,
                    &r.manifest,
                    r.manifest_version,
                    &r.reach,
                    &r.locations,
                    &r.cache_revision_tx,
                )
                .await
            }
        };
        ensure(vec![DimRef::new("language", "en")]).await.expect("a held dim and value pass");

        let err = ensure(vec![DimRef::new("language", "fr")]).await.unwrap_err();
        assert!(
            matches!(&err, FabricRegistryError::ValidationError(m) if m == "cap 'cap:probe' names value 'fr' of dim 'language', which the dim does not declare"),
            "{err}"
        );
        let err = ensure(vec![DimRef::new("tone", "formal")]).await.unwrap_err();
        assert!(
            matches!(&err, FabricRegistryError::NotFound(m) if m == "cap 'cap:probe' names dim 'tone', which is not in manifest v1"),
            "{err}"
        );
        let err = ensure(vec![DimRef::new("language", "en"), DimRef::new("language", "en")]).await.unwrap_err();
        assert!(matches!(&err, FabricRegistryError::ValidationError(m) if m.contains("named more than once")), "{err}");
    }

    // TEST13147: the dim that publishes a tag key is found among every dim the
    // pinned manifest names, by the keys its values' tags carry; a key no dim
    // publishes has none, a key two dims publish belongs to neither and says
    // so, and a dim the manifest names that cannot be had is the lookup's
    // error, not a dim passed over.
    #[test]
    fn test13147_the_dim_publishing_a_tag_key_is_found_among_the_manifests_dims() {
        let registry = FabricRegistry::new_for_test();
        registry.insert_cached_dim_for_test(dim("language", 1, &["en", "fr"])).expect("the registry cache holds the test dim");
        registry.insert_cached_dim_for_test(dim("tone", 1, &["formal"])).expect("the registry cache holds the test dim");
        let found = registry.dim_publishing_tag("language").expect("every dim is at hand");
        assert_eq!(found.map(|d| d.name), Some("language".to_string()));
        assert_eq!(registry.dim_publishing_tag("list").expect("every dim is at hand"), None);

        let mut twice = dim("register", 1, &["formal"]);
        twice.values[0].tags[0].key = "tone".to_string();
        registry.insert_cached_dim_for_test(twice).expect("the registry cache holds the test dim");
        let err = registry.dim_publishing_tag("tone").unwrap_err();
        assert!(
            matches!(&err, FabricRegistryError::ValidationError(m) if m.contains("'register'") && m.contains("'tone'")),
            "{err}"
        );

        registry.pin_dim_for_test("file-type", 1);
        assert!(registry.get_cached_dim("file-type").unwrap().is_none());
        let err = registry.dim_publishing_tag("language").unwrap_err();
        assert!(err.to_string().contains("file-type"), "the dim that could not be had is named: {err}");
    }
}

// =============================================================================
// FETCH FAILURE TESTS
// =============================================================================

/// A fetch the registry refused, or did not answer, is reported as itself —
/// the URL, the status and the manifest version — and never as a definition
/// the registry does not have. Run against a stub registry on a local socket.
#[cfg(test)]
mod fetch_failure_tests {
    use super::*;
    use crate::fabric::stub_registry::{Answer, StubRegistry};

    const MANIFEST_VERSION: u32 = 10;
    const MEDIA: &str = "media:refusal-probe;enc=utf8";
    const CAP: &str = r#"cap:in="media:refusal-probe;enc=utf8";refusal-probe;out="media:refusal-probe;enc=utf8""#;
    const ALIAS: &str = "measure-returns";
    const DIM: &str = "refusal-probe";

    /// A registry pinned at manifest v10 against `stub`: its manifest names
    /// one cap, media def, alias and dim, and none of them is in memory.
    fn registry_at(stub: &StubRegistry) -> FabricRegistry {
        let registry = FabricRegistry::new_for_test_with_config_and_version(
            RegistryConfig::new().with_anchor(stub.anchor.clone()),
            MANIFEST_VERSION,
        );
        {
            let mut manifest = registry.manifest.lock().unwrap();
            manifest.caps.insert(normalize_cap_urn(CAP).unwrap(), 1);
            manifest.media.insert(normalize_media_urn(MEDIA).unwrap(), 1);
            manifest.aliases.insert(ALIAS.to_string(), 2);
            manifest.dims.insert(DIM.to_string(), 1);
        }
        registry
    }

    fn failure(error: FabricRegistryError) -> FetchFailure {
        match error {
            FabricRegistryError::FetchFailed(failure) => failure,
            other => panic!("expected a failed fetch, got {other:?}"),
        }
    }

    fn cap_what() -> String {
        format!("cap '{}' (defver 1)", normalize_cap_urn(CAP).unwrap())
    }

    fn media_what() -> String {
        format!("media def '{}' (defver 1)", normalize_media_urn(MEDIA).unwrap())
    }

    // TEST7167: a manifest fetch the registry refuses (403) is reported as
    // the refusal — the URL, the status and the manifest version — and not as
    // a manifest that is not found. A 403 is not repeated.
    #[tokio::test]
    async fn test7167_a_refused_manifest_fetch_is_reported_as_the_refusal() {
        let stub = StubRegistry::start(|_| Answer::Status(403)).await;
        let cache = tempfile::tempdir().unwrap();
        let locations = layout_locations(&stub.anchor);
        let error = load_or_fetch_manifest(cache.path(), &reqwest::Client::new(), &locations, 10, false, &NetworkReach::new("https://fabric.example"))
            .await
            .unwrap_err();
        let text = error.to_string();
        let refusal = failure(error);
        assert_eq!(
            refusal,
            FetchFailure {
                what: "manifest v10".to_string(),
                url: locations.manifest(10),
                manifest_version: 10,
                cause: FetchCause::Status(403),
            }
        );
        for part in ["refused", "HTTP 403 Forbidden", refusal.url.as_str(), "fabric manifest v10"] {
            assert!(text.contains(part), "'{part}' is missing from: {text}");
        }
        assert!(!text.to_lowercase().contains("not found"), "{text}");
        assert_eq!(stub.requests_for("/manifest/10.json"), 1, "a 403 is not repeated");
    }

    // TEST7168: a manifest the registry answers 404 for is the registry's
    // word that it has no such manifest: NotFound, naming the URL and the
    // status.
    #[tokio::test]
    async fn test7168_a_manifest_the_registry_does_not_have_is_not_found() {
        let stub = StubRegistry::start(|_| Answer::Status(404)).await;
        let cache = tempfile::tempdir().unwrap();
        let locations = layout_locations(&stub.anchor);
        let error = load_or_fetch_manifest(cache.path(), &reqwest::Client::new(), &locations, 10, false, &NetworkReach::new("https://fabric.example"))
            .await
            .unwrap_err();
        match &error {
            FabricRegistryError::NotFound(detail) => {
                assert!(detail.contains("HTTP 404"), "{detail}");
                assert!(detail.contains(&locations.manifest(10)), "{detail}");
            }
            other => panic!("expected NotFound, got {other:?}"),
        }
    }

    // TEST7169: a refused fetch of a cap, a media def, an alias or a dim is
    // reported as the refusal, each with its own URL, the status and the
    // manifest version it was fetched for.
    #[tokio::test]
    async fn test7169_a_refused_definition_fetch_is_reported_as_the_refusal() {
        let stub = StubRegistry::start(|_| Answer::Status(403)).await;
        let registry = registry_at(&stub);
        let refused = [
            (registry.get_cap(CAP).await.unwrap_err(), cap_what()),
            (registry.get_media_def(MEDIA).await.unwrap_err(), media_what()),
            (registry.get_alias(ALIAS).await.unwrap_err(), format!("alias '{ALIAS}' (defver 2)")),
            (registry.get_dim(DIM).await.unwrap_err(), format!("dim '{DIM}' (defver 1)")),
        ];
        for (error, what) in refused {
            let text = error.to_string();
            let refusal = failure(error);
            assert_eq!(refusal.what, what);
            assert_eq!(refusal.cause, FetchCause::Status(403), "{text}");
            assert_eq!(refusal.manifest_version, MANIFEST_VERSION);
            assert_eq!(stub.requests_for(stub.path_of(&refusal.url)), 1, "{what} was fetched from {}", refusal.url);
            assert!(text.contains(&refusal.url) && text.contains("403"), "{text}");
        }
    }

    // TEST7170: a registry that answers 503 is asked again, and when it never
    // answers otherwise the fetch is reported with the 503 — never as a
    // missing definition.
    #[tokio::test]
    async fn test7170_a_registry_that_keeps_failing_is_reported_with_its_status() {
        let stub = StubRegistry::start(|_| Answer::Status(503)).await;
        let registry = registry_at(&stub);
        let refusal = failure(registry.get_media_def(MEDIA).await.unwrap_err());
        assert_eq!(refusal.what, media_what());
        assert_eq!(refusal.cause, FetchCause::Status(503));
        assert_eq!(
            stub.requests_for(stub.path_of(&refusal.url)),
            crate::net_retry::RetryPolicy::default().max_attempts as usize,
            "a 503 is asked again before it is reported"
        );
    }

    // TEST7171: a registry that does not answer is reported as a fetch that
    // timed out, with the URL and the manifest version; a synchronous lookup
    // that stops waiting says how long it waited.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test7171_a_registry_that_does_not_answer_is_reported_as_a_timeout() {
        let stub = StubRegistry::start(|_| Answer::Silence).await;
        let mut registry = registry_at(&stub);
        registry.client = reqwest::Client::builder()
            .timeout(Duration::from_millis(200))
            .build()
            .unwrap();
        let error = registry.get_media_def(MEDIA).await.unwrap_err();
        let text = error.to_string();
        let timeout = failure(error);
        assert_eq!(timeout.what, media_what());
        assert_eq!(timeout.cause, FetchCause::TimedOut);
        assert_eq!(timeout.manifest_version, MANIFEST_VERSION);
        assert!(text.contains("timed out") && text.contains(&timeout.url), "{text}");

        // That registry has found the host unreachable and asks it nothing
        // more; a lookup that waits on a fetch still under way is a new one's.
        let registry = registry_at(&stub);
        let deadline = failure(registry.get_cached_cap(CAP).unwrap_err());
        assert_eq!(deadline.what, cap_what());
        assert_eq!(deadline.cause, FetchCause::DeadlineElapsed(SYNC_FETCH_DEADLINE));
        assert!(deadline.to_string().contains(&deadline.url), "{deadline}");
    }

    // TEST7172: a definition the registry answers 404 for is the registry's
    // word that it does not have it, and only that is NotFound.
    #[tokio::test]
    async fn test7172_a_definition_the_registry_does_not_have_is_not_found() {
        let stub = StubRegistry::start(|_| Answer::Status(404)).await;
        let registry = registry_at(&stub);
        for error in [
            registry.get_cap(CAP).await.unwrap_err(),
            registry.get_media_def(MEDIA).await.unwrap_err(),
            registry.get_alias(ALIAS).await.unwrap_err(),
        ] {
            match &error {
                FabricRegistryError::NotFound(detail) => {
                    assert!(detail.contains("HTTP 404") && detail.contains(&stub.anchor), "{detail}");
                }
                other => panic!("expected NotFound, got {other:?}"),
            }
        }
    }

    // TEST7173: the synchronous lookups report a refused fetch as the refusal,
    // where they used to come back empty — and report a definition the
    // manifest does not name as not found.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test7173_a_synchronous_lookup_reports_a_refused_fetch() {
        let stub = StubRegistry::start(|_| Answer::Status(403)).await;
        let registry = registry_at(&stub);
        let media = failure(registry.get_cached_media_def(MEDIA).unwrap_err());
        assert_eq!((media.what, media.cause), (media_what(), FetchCause::Status(403)));
        let cap = failure(registry.get_cached_cap(CAP).unwrap_err());
        assert_eq!((cap.what, cap.cause), (cap_what(), FetchCause::Status(403)));
        assert!(matches!(
            registry.get_cached_media_def("media:named-by-no-manifest"),
            Err(FabricRegistryError::NotFound(_))
        ));
    }

    // TEST7174: a machine whose cap alias the registry refused to serve fails
    // with the refusal, never as an undefined alias; an alias the registry
    // does not have is still undefined.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test7174_a_refused_alias_is_reported_as_the_refusal_not_as_undefined() {
        let stub = StubRegistry::start(|_| Answer::Status(403)).await;
        let registry = registry_at(&stub);
        let error = crate::machine::parse_machine_async(&format!("[doc -> {ALIAS} -> text]"), &registry)
            .await
            .unwrap_err();
        let text = error.to_string();
        match error {
            crate::machine::MachineParseError::Resolution(
                crate::machine::MachineAbstractionError::DefinitionUnavailable { urn, error },
            ) => {
                assert_eq!(urn, ALIAS);
                let refusal = failure(error);
                assert_eq!(refusal.what, format!("alias '{ALIAS}' (defver 2)"));
                assert_eq!(refusal.cause, FetchCause::Status(403));
            }
            other => panic!("expected the alias to be unavailable, got {other:?}"),
        }
        for part in ["refused", "403", ALIAS, "fabric manifest v10", stub.anchor.as_str()] {
            assert!(text.contains(part), "'{part}' is missing from: {text}");
        }

        let undefined = crate::machine::parse_machine_async("[doc -> named-by-no-manifest -> text]", &registry)
            .await
            .unwrap_err();
        assert!(
            matches!(
                undefined,
                crate::machine::MachineParseError::Syntax(crate::machine::MachineSyntaxError::UndefinedAlias { .. })
            ),
            "{undefined}"
        );
    }

    // TEST7175: what a background fetch came to is kept: a lookup that cannot
    // wait on the network reports the refusal the prefetch got, says a
    // definition it has not fetched yet is pending, and finds an alias the
    // manifest does not name to be no alias.
    #[tokio::test]
    async fn test7175_a_refused_prefetch_is_remembered_by_lookups_that_cannot_wait() {
        let stub = StubRegistry::start(|_| Answer::Status(403)).await;
        let registry = registry_at(&stub);
        assert!(matches!(
            registry.resolve_alias_cached(ALIAS),
            Err(FabricRegistryError::Pending(_))
        ));
        assert!(matches!(
            registry.get_cached_media_def(MEDIA),
            Err(FabricRegistryError::Pending(_))
        ));

        registry.prefetch_manifest_aliases().await.unwrap();
        registry.prefetch_manifest_caps().await.unwrap();
        let alias = failure(registry.resolve_alias_cached(ALIAS).unwrap_err());
        assert_eq!(alias.what, format!("alias '{ALIAS}' (defver 2)"));
        assert_eq!(alias.cause, FetchCause::Status(403));
        let cap = failure(registry.get_cached_cap(CAP).unwrap_err());
        assert_eq!((cap.what, cap.cause), (cap_what(), FetchCause::Status(403)));
        assert_eq!(registry.resolve_alias_cached("named-by-no-manifest").unwrap(), None);
    }

    /// Wait until the background fetch queue is empty.
    async fn drained(registry: &FabricRegistry) {
        for _ in 0..500 {
            if registry.fetch_in_queue.lock().unwrap().is_empty() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the background fetch queue did not drain");
    }

    // TEST8044: a definition the registry answers 404 for is asked for once:
    // the lookup that met the 404 and every later one, synchronous or not,
    // say it is not there from what the registry answered, and nothing is
    // queued to fetch it in the background. Clearing the cache forgets the
    // answer, and the next lookup asks again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test8044_a_definition_the_registry_does_not_hold_is_asked_for_once() {
        let stub = StubRegistry::start(|_| Answer::Status(404)).await;
        let cache = tempfile::tempdir().unwrap();
        let mut registry = registry_at(&stub);
        registry.cache_dir = cache.path().to_path_buf();
        let normalized = normalize_media_urn(MEDIA).unwrap();
        let (url, _) = media_url_and_cache_path(&registry.cache_dir, &registry.locations, &normalized, 1);
        let path = stub.path_of(&url).to_string();

        for _ in 0..5 {
            assert!(matches!(registry.get_cached_media_def(MEDIA), Err(FabricRegistryError::NotFound(_))));
            drained(&registry).await;
        }
        assert!(matches!(registry.get_media_def(MEDIA).await, Err(FabricRegistryError::NotFound(_))));
        assert_eq!(stub.requests_for(&path), 1, "the 404 is asked for once");

        registry.clear_cache().unwrap();
        assert!(matches!(registry.get_media_def(MEDIA).await, Err(FabricRegistryError::NotFound(_))));
        assert_eq!(stub.requests_for(&path), 2, "a cleared cache asks again");
    }

    // TEST8047: only the registry's word that it does not hold a definition
    // is kept for good. A registry that fails to answer (a 503 that outlasts
    // the retries) is a failed fetch, and the next lookup asks again.
    #[tokio::test]
    async fn test8047_a_failed_answer_is_asked_again() {
        let stub = StubRegistry::start(|_| Answer::Status(503)).await;
        let registry = registry_at(&stub);
        let first = failure(registry.get_media_def(MEDIA).await.unwrap_err());
        assert_eq!(first.cause, FetchCause::Status(503));
        let asked = stub.requests_for(stub.path_of(&first.url));
        let second = failure(registry.get_media_def(MEDIA).await.unwrap_err());
        assert_eq!(second.cause, FetchCause::Status(503));
        assert_eq!(stub.requests_for(stub.path_of(&second.url)), 2 * asked, "the second lookup asks again");
    }
}

// =============================================================================
// UNIVERSAL TYPE TESTS
// =============================================================================

/// The universal type `media:` is a definition the fabric publishes like any
/// other ("Any Media"), and a node of that type is drawn with its title.
#[cfg(test)]
mod universal_type_tests {
    use super::*;
    use crate::fabric::stub_registry::{Answer, StubRegistry};

    /// The body the fabric publishes for `media:`.
    const ANY_MEDIA_BODY: &str = r#"{"urn":"media:","version":2,"title":"Any Media","media_type":"application/octet-stream","description":"Identity URN; matches any media value"}"#;

    /// A registry pinned at manifest v12 whose manifest holds `media`, with an
    /// empty cache of its own: a fresh profile.
    fn fresh_registry(anchor: &str, media: &[(&str, u32)], cache: &Path) -> FabricRegistry {
        let mut registry = FabricRegistry::new_for_test_with_config_and_version(
            RegistryConfig::new().with_anchor(anchor.to_string()),
            12,
        );
        registry.cache_dir = cache.to_path_buf();
        {
            let mut manifest = registry.manifest.lock().unwrap();
            for (urn, defver) in media {
                manifest.media.insert(normalize_media_urn(urn).unwrap(), *defver);
            }
        }
        registry
    }

    // TEST1974: the universal type `media:` is a definition like any other:
    // under a versioned manifest it resolves at the definition version the
    // manifest pins, and a manifest that does not hold it does not resolve it.
    #[test]
    fn test1974_the_universal_type_resolves_at_its_pinned_defver() {
        let cache = tempfile::tempdir().unwrap();
        let registry = fresh_registry("https://fabric.invalid", &[("media:", 2)], cache.path());
        assert_eq!(registry.media_defver_for("media:").unwrap(), 2);

        let without = fresh_registry("https://fabric.invalid", &[], cache.path());
        let err = without.media_defver_for("media:").unwrap_err();
        assert!(
            matches!(&err, FabricRegistryError::NotFound(m) if m == "media def 'media:' is not part of manifest v12"),
            "{err}"
        );
    }

    // TEST8054: a blank machine — the identity cap between two nodes of the
    // universal type — is drawn on a fresh profile: with nothing cached, the
    // registry fetches `media:` at the defver the manifest pins, once, and
    // each node carries the title the fabric gives it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test8054_a_blank_machine_is_drawn_with_nothing_cached() {
        let published = format!("/{}/2.json", cache::key_hash("media:"));
        let stub = StubRegistry::start(move |path| {
            if path.ends_with(&published) {
                Answer::Body(ANY_MEDIA_BODY.as_bytes().to_vec())
            } else {
                Answer::Status(404)
            }
        })
        .await;
        let cache = tempfile::tempdir().unwrap();
        let registry = fresh_registry(&stub.anchor, &[("media:", 2)], cache.path());
        let (url, _) = media_url_and_cache_path(&registry.cache_dir, &registry.locations, "media:", 2);

        let machine =
            crate::machine::parse_machine("identity cap:effect=none\nn0 -> identity -> n1", &registry).unwrap();
        let payload: serde_json::Value =
            serde_json::from_str(&machine.to_render_payload_json(&registry).unwrap()).unwrap();
        let nodes = payload["strands"][0]["nodes"].as_array().unwrap();
        assert_eq!(nodes.len(), 2);
        for node in nodes {
            assert_eq!(node["urn"], "media:");
            assert_eq!(node["title"], "Any Media");
        }
        assert_eq!(stub.requests_for(stub.path_of(&url)), 1);
    }
}

/// A cap may name a published media type refined by an absence (`!k`) or
/// leaving a key open (`?k`): the registry holds the published definition the
/// reference resolves to, and the cap keeps its own URN.
#[cfg(test)]
mod reference_base_tests {
    use super::*;
    use crate::cap::definition::{ArgSource, CapArg, CapOutput};
    use crate::fabric::stub_registry::{Answer, StubRegistry};
    use crate::{CapUrn, MediaUrn};

    const JSON: &str = "media:enc=utf8;fmt=json";
    const JSON_BODY: &str = r#"{"urn":"media:enc=utf8;fmt=json","version":1,"title":"JSON","media_type":"application/json"}"#;
    const CONTENT: &str = "media:enc=utf8;fmt=json;!ext";
    const ANY_SHAPE: &str = "media:enc=utf8;fmt=json;?list;?record";

    fn save_probe() -> Cap {
        let urn = CapUrn::from_string(&format!(r#"cap:in="{CONTENT}";out="{ANY_SHAPE}";reference-probe"#))
            .unwrap();
        Cap {
            dims: Vec::new(),
            urn,
            version: 1,
            title: "Reference probe".to_string(),
            cap_description: None,
            documentation: None,
            metadata: std::collections::HashMap::new(),
            aliases: vec!["reference-probe".to_string()],
            is_abstract: false,
            args: vec![CapArg::new(
                CONTENT.to_string(),
                "input",
                true,
                vec![ArgSource::Stdin { stdin: CONTENT.to_string() }],
            )],
            outputs: vec![CapOutput::new(ANY_SHAPE.to_string(), "output", "out".to_string())],
            metadata_json: None,
            registered_by: None,
            supported_model_types: Vec::new(),
        }
    }

    // TEST7211: a cap whose sides name the published media:enc=utf8;fmt=json
    // refined by an absence (!ext) and by open keys (?list;?record) is held: its
    // media footprint is that one definition, fetched at the version the
    // manifest pins for it, and the cap keeps its URN as written.
    #[tokio::test]
    async fn test7211_a_cap_naming_a_published_type_refined_by_absence_is_held() {
        let cap = save_probe();
        let cap_urn = normalize_cap_urn(&cap.urn.to_string()).unwrap();
        assert_eq!(
            referenced_media_urns(&cap).unwrap().into_iter().map(|r| r.shape).collect::<Vec<_>>(),
            vec![normalize_media_urn(JSON).unwrap()]
        );

        let cap_body = serde_json::to_vec(&cap).unwrap();
        let cap_path = layout_locations("http://stub")
            .definition("caps", &cache::key_hash(&cap_urn), 1)
            .strip_prefix("http://stub")
            .unwrap()
            .to_string();
        let media_path = layout_locations("http://stub")
            .definition("media", &cache::key_hash(&normalize_media_urn(JSON).unwrap()), 1)
            .strip_prefix("http://stub")
            .unwrap()
            .to_string();
        let (served_cap, served_media) = (cap_path.clone(), media_path.clone());
        let stub = StubRegistry::start(move |path| {
            if path == served_cap {
                Answer::Body(cap_body.clone())
            } else if path == served_media {
                Answer::Body(JSON_BODY.as_bytes().to_vec())
            } else {
                Answer::Status(404)
            }
        })
        .await;
        let cache = tempfile::tempdir().unwrap();
        let mut registry = FabricRegistry::new_for_test_with_config_and_version(
            RegistryConfig::new().with_anchor(stub.anchor.clone()),
            12,
        );
        registry.cache_dir = cache.path().to_path_buf();
        for kind in cache::KIND_FOLDERS {
            fs::create_dir_all(registry.cache_dir.join(kind)).unwrap();
        }
        {
            let mut manifest = registry.manifest.lock().unwrap();
            manifest.caps.insert(cap_urn.clone(), 1);
            manifest.media.insert(normalize_media_urn(JSON).unwrap(), 1);
        }

        let held = registry.get_cap(&cap_urn).await.unwrap();
        assert_eq!(held.urn.in_spec(), MediaUrn::from_string(CONTENT).unwrap().to_string());
        assert_eq!(held.urn.out_spec(), MediaUrn::from_string(ANY_SHAPE).unwrap().to_string());
        assert_eq!(stub.requests_for(&media_path), 1, "the base definition is fetched once");
        assert_eq!(stub.total_requests(), 2, "the cap and its one media definition");
        // Each side's type is drawn with the title of the definition it resolves to.
        for side in [CONTENT, ANY_SHAPE] {
            assert_eq!(registry.get_cached_media_def(side).unwrap().title, "JSON", "{side}");
        }
        assert_eq!(stub.total_requests(), 2, "already held: nothing more is fetched");
    }

    const PROSE: &str = "media:enc=utf8;text=prose";
    const PROSE_BODY: &str = r#"{"urn":"media:enc=utf8;text=prose","version":1,"title":"Prose","media_type":"text/plain"}"#;
    const PIP_REQUIREMENTS: &str = "media:enc=utf8;text=pip-requirements";
    const PIP_REQUIREMENTS_BODY: &str = r#"{"urn":"media:enc=utf8;text=pip-requirements","version":1,"title":"Pip Requirements","media_type":"text/plain"}"#;
    const TEXT_CONTENT: &str = "media:enc=utf8;text=prose|pip-requirements;!ext";

    /// A cap taking prose or pip requirements content and giving JSON.
    fn set_probe() -> Cap {
        let mut cap = save_probe();
        cap.urn = CapUrn::from_string(&format!(r#"cap:in="{TEXT_CONTENT}";out="{JSON}";set-probe"#)).unwrap();
        cap.args = vec![CapArg::new(
            TEXT_CONTENT.to_string(),
            "input",
            true,
            vec![ArgSource::Stdin { stdin: TEXT_CONTENT.to_string() }],
        )];
        cap.outputs = vec![CapOutput::new(JSON.to_string(), "output", "out".to_string())];
        cap
    }

    /// A registry serving `set_probe` and the media definitions `served`,
    /// whose manifest names the cap and the definitions `listed`.
    async fn set_probe_registry(
        served: &[(&'static str, &'static str)],
        listed: &[&str],
    ) -> (StubRegistry, FabricRegistry, tempfile::TempDir, String) {
        let cap = set_probe();
        let cap_urn = normalize_cap_urn(&cap.urn.to_string()).unwrap();
        let cap_body = serde_json::to_vec(&cap).unwrap();
        let path_of = |kind: &str, key: &str| {
            layout_locations("http://stub")
                .definition(kind, &cache::key_hash(key), 1)
                .strip_prefix("http://stub")
                .unwrap()
                .to_string()
        };
        let mut bodies: HashMap<String, Vec<u8>> = HashMap::new();
        bodies.insert(path_of("caps", &cap_urn), cap_body);
        for (urn, body) in served {
            bodies.insert(path_of("media", &normalize_media_urn(urn).unwrap()), body.as_bytes().to_vec());
        }
        let stub = StubRegistry::start(move |path| match bodies.get(path) {
            Some(body) => Answer::Body(body.clone()),
            None => Answer::Status(404),
        })
        .await;
        let cache = tempfile::tempdir().unwrap();
        let mut registry = FabricRegistry::new_for_test_with_config_and_version(
            RegistryConfig::new().with_anchor(stub.anchor.clone()),
            12,
        );
        registry.cache_dir = cache.path().to_path_buf();
        for kind in cache::KIND_FOLDERS {
            fs::create_dir_all(registry.cache_dir.join(kind)).unwrap();
        }
        {
            let mut manifest = registry.manifest.lock().unwrap();
            manifest.caps.insert(cap_urn.clone(), 1);
            for urn in listed {
                manifest.media.insert(normalize_media_urn(urn).unwrap(), 1);
            }
        }
        (stub, registry, cache, cap_urn)
    }

    // TEST7350: a cap naming a set of values (prose or pip requirements
    // content) is held with the definition of each shape of its base: the
    // registry fetches the prose and the pip requirements definitions, each
    // once, and the cap keeps its URN as written.
    #[tokio::test]
    async fn test7350_a_cap_naming_a_set_of_values_is_held_with_each_shape() {
        let mut referenced: Vec<String> =
            referenced_media_urns(&set_probe()).unwrap().into_iter().map(|r| r.shape).collect();
        referenced.sort();
        let mut expected = vec![
            normalize_media_urn(PIP_REQUIREMENTS).unwrap(),
            normalize_media_urn(PROSE).unwrap(),
            normalize_media_urn(JSON).unwrap(),
        ];
        expected.sort();
        assert_eq!(referenced, expected);

        let (stub, registry, _cache, cap_urn) = set_probe_registry(
            &[(PROSE, PROSE_BODY), (PIP_REQUIREMENTS, PIP_REQUIREMENTS_BODY), (JSON, JSON_BODY)],
            &[PROSE, PIP_REQUIREMENTS, JSON],
        )
        .await;
        let held = registry.get_cap(&cap_urn).await.unwrap();
        assert_eq!(held.urn.in_spec(), MediaUrn::from_string(TEXT_CONTENT).unwrap().to_string());
        assert_eq!(registry.get_cached_media_def(PROSE).unwrap().title, "Prose");
        assert_eq!(registry.get_cached_media_def(PIP_REQUIREMENTS).unwrap().title, "Pip Requirements");
        let mut held_with: Vec<String> =
            registry.media_defs_held_with(&held).unwrap().into_iter().map(|def| def.title).collect();
        held_with.sort();
        assert_eq!(held_with, ["JSON", "Pip Requirements", "Prose"], "the cap is held with each shape's definition");
        assert_eq!(stub.total_requests(), 4, "the cap and its three media definitions, each once");
    }

    // TEST8486: a media URN naming a set of values resolves, from the cache,
    // to the definition of each shape of its base, in the shapes' order, and is
    // titled by each joined with " or ", as the publisher titles a cap side; a
    // URN naming one kind is titled by its one definition.
    #[tokio::test]
    async fn test8486_a_set_of_values_is_titled_by_each_shape() {
        let (_stub, registry, _cache, cap_urn) = set_probe_registry(
            &[(PROSE, PROSE_BODY), (PIP_REQUIREMENTS, PIP_REQUIREMENTS_BODY), (JSON, JSON_BODY)],
            &[PROSE, PIP_REQUIREMENTS, JSON],
        )
        .await;
        registry.get_cap(&cap_urn).await.unwrap();
        let defs: Vec<String> =
            registry.get_cached_shape_defs(TEXT_CONTENT).unwrap().into_iter().map(|def| def.urn).collect();
        assert_eq!(defs, [PIP_REQUIREMENTS, PROSE]);
        assert_eq!(registry.get_cached_media_title(TEXT_CONTENT).unwrap(), "Pip Requirements or Prose");
        assert_eq!(registry.get_cached_media_title(PROSE).unwrap(), "Prose");
        assert!(registry.get_cached_media_title("media:enc=utf8;text=prose|absent-kind").is_err());
    }

    // TEST7351: a manifest holding the prose definition and not the pip
    // requirements one refuses a cap naming both, naming the shape it lacks.
    #[tokio::test]
    async fn test7351_a_shape_the_manifest_lacks_is_refused_by_name() {
        let (_stub, registry, _cache, cap_urn) = set_probe_registry(
            &[(PROSE, PROSE_BODY), (JSON, JSON_BODY)],
            &[PROSE, JSON],
        )
        .await;
        let err = registry.get_cap(&cap_urn).await.unwrap_err();
        let reference = MediaUrn::from_string(TEXT_CONTENT).unwrap().to_string();
        let expected = format!(
            "cap '{cap_urn}' references media URN '{reference}', whose shape '{PIP_REQUIREMENTS}' is not in manifest v12"
        );
        assert!(
            matches!(&err, FabricRegistryError::NotFound(m) if *m == expected),
            "{err:?}"
        );
        assert!(registry.get_cached_cap(&cap_urn).is_err(), "the cap is not held");
    }
}

#[cfg(test)]
#[path = "manifest_caps_tests.rs"]
mod manifest_caps_tests;

#[cfg(test)]
mod cached_aliases_tests {
    use super::*;

    // TEST22284: the cached aliases are every alias the registry holds, of a
    // cap and of a media type alike, by name.
    #[tokio::test]
    async fn test22284_cached_aliases_are_every_alias_by_name() {
        let registry = FabricRegistry::new_for_test();
        for (name, target) in [("txt", "media:enc=utf8;ext=txt"), ("shout", "cap:in=\"media:enc=utf8\";shout;out=\"media:enc=utf8\"")] {
            registry.insert_cached_alias_for_test(StoredAlias { name: name.to_string(), target: target.to_string(), version: 1 }).expect("the registry cache holds the test alias");
        }
        let names: Vec<String> = registry.cached_aliases().unwrap().into_iter().map(|alias| alias.name).collect();
        assert_eq!(names, ["shout", "txt"]);
        assert_eq!(registry.cached_cap_aliases().unwrap().len(), 1, "only one of them names a cap");
    }
}

#[cfg(test)]
mod cache_seeding_tests {
    use super::*;
    use crate::fabric::dim::{DimTag, StoredDimValue};
    use crate::fabric::stub_registry::{Answer, StubRegistry};
    use crate::CapUrn;
    use std::sync::OnceLock;

    fn alias(name: &str) -> StoredAlias {
        StoredAlias { name: name.to_string(), target: "media:enc=utf8;ext=txt".to_string(), version: 3 }
    }

    fn media_def(urn: &str) -> StoredMediaDef {
        StoredMediaDef {
            dims: Vec::new(),
            version: 0,
            urn: urn.to_string(),
            media_type: "text/plain".to_string(),
            title: "Text".to_string(),
            profile_uri: None,
            schema: None,
            description: None,
            documentation: None,
            validation: None,
            metadata: None,
            extensions: Vec::new(),
        }
    }

    fn dim(name: &str) -> StoredDim {
        StoredDim {
            name: name.to_string(),
            version: 2,
            title: "Language".to_string(),
            documentation: "## Language".to_string(),
            values: vec![StoredDimValue {
                name: "en".to_string(),
                title: "EN".to_string(),
                tags: vec![DimTag { key: "language".to_string(), value: "en".to_string() }],
                documentation: None,
                media_type: None,
                extensions: Vec::new(),
            }],
        }
    }

    fn held_alias_names(registry: &FabricRegistry) -> Vec<String> {
        registry.cached_aliases().unwrap().into_iter().map(|alias| alias.name).collect()
    }

    /// Poison `lock` the way a panic while holding it does.
    fn poison<T>(lock: &Mutex<T>) {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = lock.lock().unwrap();
            panic!("poisoning the lock");
        }));
        assert!(lock.is_poisoned());
    }

    fn assert_names(err: FabricRegistryError, what: &str) {
        let text = err.to_string();
        assert!(text.contains(what), "the error names '{what}': {text}");
    }

    // TEST7300: a batch of aliases holding one whose name is not an alias name
    // is refused, naming it, and nothing of the batch is cached; a valid name
    // is held under its normalized (lower-case) name.
    #[test]
    fn test7300_add_aliases_refuses_an_invalid_name_and_caches_nothing() {
        let registry = FabricRegistry::new_for_test();
        for bad in ["a:b", "a b"] {
            let err = registry.add_aliases_to_cache(vec![alias("Pdf2Text"), alias(bad)]).unwrap_err();
            assert!(matches!(err, FabricRegistryError::ValidationError(_)), "{err:?}");
            assert_names(err, &format!("'{bad}'"));
            assert!(held_alias_names(&registry).is_empty(), "nothing of a refused batch is cached");
        }
        registry.add_aliases_to_cache(vec![alias("Pdf2Text")]).unwrap();
        assert_eq!(held_alias_names(&registry), ["pdf2text"], "the alias is held under its normalized name");
        assert_eq!(registry.resolve_alias_cached("pdf2text").unwrap().as_deref(), Some("media:enc=utf8;ext=txt"));
        assert_eq!(registry.resolve_alias_cached("PDF2TEXT").unwrap().as_deref(), Some("media:enc=utf8;ext=txt"));
    }

    // TEST7301: inserting one alias whose name is not an alias name is
    // refused, naming it, with nothing cached or listed; a valid name is held,
    // and listed in the manifest at its version, under its normalized name.
    #[test]
    fn test7301_insert_alias_refuses_an_invalid_name_and_keys_the_normalized_name() {
        let registry = FabricRegistry::new_for_test();
        let err = registry.insert_cached_alias_for_test(alias("a:b")).unwrap_err();
        assert!(matches!(err, FabricRegistryError::ValidationError(_)), "{err:?}");
        assert_names(err, "'a:b'");
        assert!(held_alias_names(&registry).is_empty());
        assert!(registry.alias_defver_for("a").is_err(), "nothing is listed in the manifest");

        registry.insert_cached_alias_for_test(alias("Shout")).unwrap();
        assert_eq!(held_alias_names(&registry), ["shout"]);
        assert_eq!(registry.alias_defver_for("shout").unwrap(), 3);
    }

    // TEST7302: a cap added to the cache is held, and listed in the manifest
    // at the pinned version, under its URN's canonical text, however the URN
    // was written.
    #[test]
    fn test7302_a_cap_is_keyed_by_its_urns_canonical_text() {
        let registry = FabricRegistry::new_for_test();
        let written = "cap:shout;out=\"media:enc=utf8\";in=\"media:enc=utf8\"";
        let urn = CapUrn::from_string(written).unwrap();
        let canonical = urn.to_string();
        assert_ne!(canonical, written, "the URN is written non-canonically");
        registry.add_caps_to_cache(vec![Cap::new(urn, "Shout".to_string(), vec![])]).unwrap();
        let held = registry.get_cached_cap_in_memory(&canonical).unwrap().expect("the cap is held under its canonical text");
        assert_eq!(held.version, registry.manifest_version());
        assert_eq!(registry.cap_defver_for(written).unwrap(), registry.manifest_version());
    }

    // TEST7303: a media definition whose URN does not parse is refused,
    // naming it, and nothing is cached.
    #[test]
    fn test7303_insert_media_def_refuses_an_unparseable_urn() {
        let registry = FabricRegistry::new_for_test();
        let err = registry.insert_cached_media_def_for_test(media_def("not a urn")).unwrap_err();
        assert!(matches!(err, FabricRegistryError::ParseError(_)), "{err:?}");
        assert_names(err, "'not a urn'");
        let urn = "media:enc=utf8;ext=txt;seeded";
        registry.insert_cached_media_def_for_test(media_def(urn)).unwrap();
        assert_eq!(registry.get_cached_media_def(urn).unwrap().version, registry.manifest_version());
    }

    // TEST7304: a dim whose name is not a dim name is refused, naming it, and
    // nothing is cached or listed.
    #[test]
    fn test7304_insert_dim_refuses_an_invalid_name() {
        let registry = FabricRegistry::new_for_test();
        for bad in ["Language", "lang uage", "1language"] {
            let err = registry.insert_cached_dim_for_test(dim(bad)).unwrap_err();
            assert!(matches!(err, FabricRegistryError::ValidationError(_)), "{err:?}");
            assert_names(err, &format!("'{bad}'"));
            assert!(registry.get_cached_dim(bad).unwrap().is_none());
        }
        registry.insert_cached_dim_for_test(dim("language")).unwrap();
        assert_eq!(registry.get_cached_dim("language").unwrap().unwrap().version, 2);
        assert_eq!(registry.dim_defver_for("language").unwrap(), 2);
    }

    /// A registry against a stub that serves one cap, one media definition,
    /// one alias and one dim at the versions its manifest pins, with a cache
    /// folder of its own (`cache`) and nothing in memory. The stub calls
    /// `on_request` before it answers.
    async fn registry_serving(
        cache: &Path,
        on_request: impl Fn() + Send + Sync + 'static,
    ) -> (FabricRegistry, StubRegistry) {
        let media = normalize_media_urn(SERVED_MEDIA).unwrap();
        let cap_urn = CapUrn::from_string(SERVED_CAP).unwrap();
        let cap_key = normalize_cap_urn(SERVED_CAP).unwrap();
        let mut cap = Cap::new(cap_urn, "Probe".to_string(), vec!["poison-probe".to_string()]);
        cap.version = 1;
        cap.args = vec![crate::cap::definition::CapArg::new(
            SERVED_MEDIA.to_string(),
            "input",
            true,
            vec![crate::cap::definition::ArgSource::Stdin { stdin: SERVED_MEDIA.to_string() }],
        )];
        cap.add_output(crate::cap::definition::CapOutput::new(SERVED_MEDIA, "output", "The output"));
        let mut media_body = media_def(&media);
        media_body.version = 1;
        let paths = layout_locations("http://stub");
        let path = |kind: &str, key: &str, defver: u32| {
            paths.definition(kind, &cache::key_hash(key), defver).strip_prefix("http://stub").unwrap().to_string()
        };
        let served: HashMap<String, Vec<u8>> = [
            (path("caps", &cap_key, 1), serde_json::to_vec(&cap).unwrap()),
            (path("media", &media, 1), serde_json::to_vec(&media_body).unwrap()),
            (path("aliases", "shout", 3), serde_json::to_vec(&alias("shout")).unwrap()),
            (path("dims", "language", 2), serde_json::to_vec(&dim("language")).unwrap()),
        ]
        .into_iter()
        .collect();
        let stub = StubRegistry::start(move |path| {
            on_request();
            match served.get(path) {
                Some(body) => Answer::Body(body.clone()),
                None => Answer::Status(404),
            }
        })
        .await;
        let mut registry = FabricRegistry::new_for_test_with_config_and_version(
            RegistryConfig::new().with_anchor(stub.anchor.clone()),
            10,
        );
        registry.cache_dir = cache.to_path_buf();
        for kind in cache::KIND_FOLDERS {
            fs::create_dir_all(registry.cache_dir.join(kind)).unwrap();
        }
        {
            let mut manifest = registry.manifest.lock().unwrap();
            manifest.caps.insert(cap_key, 1);
            manifest.media.insert(media, 1);
            manifest.aliases.insert("shout".to_string(), 3);
            manifest.dims.insert("language".to_string(), 2);
        }
        (registry, stub)
    }

    const SERVED_MEDIA: &str = "media:poison-probe;enc=utf8";
    const SERVED_CAP: &str = r#"cap:in="media:poison-probe;enc=utf8";poison-probe;out="media:poison-probe;enc=utf8""#;

    /// The files of `kind` in the cache folder `cache`.
    fn entries(cache: &Path, kind: &str) -> usize {
        fs::read_dir(cache.join(kind)).unwrap().count()
    }

    // TEST8440: clearing the cache with a poisoned lock is refused, naming
    // the first lock it cannot take, and clears nothing: neither what memory
    // holds nor the cache folder.
    #[tokio::test]
    async fn test8440_clearing_the_cache_behind_a_poisoned_lock_clears_nothing() {
        let locks: [(&str, fn(&FabricRegistry)); 6] = [
            ("fetch failures", |r| poison(&*r.fetch_failures)),
            ("cap cache", |r| poison(&*r.cached_caps)),
            ("media cache", |r| poison(&*r.cached_media_defs)),
            ("alias cache", |r| poison(&*r.cached_aliases)),
            ("dim cache", |r| poison(&*r.cached_dims)),
            ("file media index", |r| poison(&*r.file_media)),
        ];
        for (what, poison_it) in locks {
            let cache = tempfile::tempdir().unwrap();
            let mut registry = FabricRegistry::new_for_test();
            registry.cache_dir = cache.path().join("v1");
            fs::create_dir_all(&registry.cache_dir).unwrap();
            registry.add_aliases_to_cache(vec![alias("kept")]).unwrap();
            poison_it(&registry);
            assert_names(registry.clear_cache().unwrap_err(), what);
            assert!(registry.cache_dir.is_dir(), "{what}: the cache folder is not removed");
            if what != "alias cache" {
                assert_eq!(held_alias_names(&registry), ["kept"], "{what}: nothing in memory is cleared");
            }
        }
    }

    // TEST8441: a definition fetched for a cache whose lock is poisoned is
    // refused, naming the cache, before it is written to disk: an alias, a
    // dim, a cap and a media definition.
    #[tokio::test]
    async fn test8441_a_fetched_definition_behind_a_poisoned_cache_is_not_written() {
        let cache = tempfile::tempdir().unwrap();
        let (registry, _stub) = registry_serving(cache.path(), || {}).await;
        poison(&*registry.cached_aliases);
        assert_names(registry.get_alias("shout").await.unwrap_err(), "alias cache");
        assert_eq!(entries(cache.path(), "aliases"), 0, "the alias is not written to disk");
        poison(&*registry.cached_dims);
        assert_names(registry.get_dim("language").await.unwrap_err(), "dim cache");
        assert_eq!(entries(cache.path(), "dims"), 0, "the dim is not written to disk");

        let cache = tempfile::tempdir().unwrap();
        let (registry, _stub) = registry_serving(cache.path(), || {}).await;
        poison(&*registry.cached_caps);
        assert_names(registry.get_cap(SERVED_CAP).await.unwrap_err(), "cap cache");
        assert_eq!(entries(cache.path(), "caps"), 0, "the cap is not written to disk");

        let cache = tempfile::tempdir().unwrap();
        let (registry, _stub) = registry_serving(cache.path(), || {}).await;
        poison(&*registry.cached_media_defs);
        assert_names(registry.get_media_def(SERVED_MEDIA).await.unwrap_err(), "media cache");
        assert_eq!(entries(cache.path(), "media"), 0, "the media definition is not written to disk");
    }

    // TEST8442: a lookup that cannot read what fetches came to, its lock
    // poisoned, is refused naming it, rather than taken to have no failure
    // behind it: nothing is asked of the registry, and a lookup that cannot
    // wait on the network (a current-thread runtime) says so rather than
    // that the definition is pending.
    #[tokio::test]
    async fn test8442_a_lookup_behind_poisoned_fetch_failures_is_refused() {
        let cache = tempfile::tempdir().unwrap();
        let (registry, stub) = registry_serving(cache.path(), || {}).await;
        poison(&*registry.fetch_failures);
        assert_names(registry.get_media_def(SERVED_MEDIA).await.unwrap_err(), "fetch failures");
        assert_names(registry.get_alias("shout").await.unwrap_err(), "fetch failures");
        assert_names(registry.get_dim("language").await.unwrap_err(), "fetch failures");
        assert_names(registry.get_cap(SERVED_CAP).await.unwrap_err(), "fetch failures");
        assert_eq!(stub.total_requests(), 0, "nothing is asked of the registry");
        assert_names(registry.get_cached_media_def(SERVED_MEDIA).unwrap_err(), "fetch failures");
        assert_names(registry.get_cached_cap(SERVED_CAP).unwrap_err(), "fetch failures");
        assert_names(registry.resolve_alias_cached("shout").unwrap_err(), "fetch failures");
        assert!(registry.fetch_in_queue.lock().unwrap().is_empty(), "nothing is queued");
    }

    // TEST8443: what a fetch came to cannot be kept, the failures' lock
    // poisoned while the registry answers: the lookup is refused naming it
    // rather than forgetting it.
    #[tokio::test]
    async fn test8443_a_fetch_whose_outcome_cannot_be_kept_is_refused() {
        let cache = tempfile::tempdir().unwrap();
        let failures: Arc<OnceLock<FetchFailures>> = Arc::new(OnceLock::new());
        let poisoning = Arc::clone(&failures);
        let (registry, stub) = registry_serving(cache.path(), move || {
            let failures = poisoning.get().expect("the registry is made before it is asked");
            if !failures.is_poisoned() {
                poison(&**failures);
            }
        })
        .await;
        failures.set(Arc::clone(&registry.fetch_failures)).unwrap();
        assert_names(registry.get_media_def(SERVED_MEDIA).await.unwrap_err(), "fetch failures");
        assert_eq!(stub.total_requests(), 1, "the registry was asked");
    }

    // TEST8444: asking for a definition to be fetched in the background, with
    // the fetch failures' or the fetch queue's lock poisoned, is refused
    // naming the lock, and nothing is queued.
    #[tokio::test]
    async fn test8444_a_background_fetch_behind_a_poisoned_lock_is_refused() {
        let cache = tempfile::tempdir().unwrap();
        let (registry, _stub) = registry_serving(cache.path(), || {}).await;
        poison(&*registry.fetch_failures);
        assert_names(registry.request_cap_cache_hydration(SERVED_CAP).unwrap_err(), "fetch failures");
        assert_names(registry.request_alias_cache_hydration("shout").unwrap_err(), "fetch failures");
        assert!(registry.fetch_in_queue.lock().unwrap().is_empty(), "nothing is queued");

        let cache = tempfile::tempdir().unwrap();
        let (registry, _stub) = registry_serving(cache.path(), || {}).await;
        poison(&*registry.fetch_in_queue);
        assert_names(registry.request_cap_cache_hydration(SERVED_CAP).unwrap_err(), "fetch queue");
        assert_names(registry.request_alias_cache_hydration("shout").unwrap_err(), "fetch queue");
        assert_names(registry.get_cached_media_def(SERVED_MEDIA).unwrap_err(), "fetch queue");
    }

    /// `err` is the poisoned lock `what`.
    fn assert_poisoned(err: FabricRegistryError, what: &str) {
        match &err {
            FabricRegistryError::LockPoisoned(named) => assert_eq!(named, what, "the error names '{what}': {err}"),
            other => panic!("expected the poisoned lock '{what}', got {other:?}"),
        }
    }

    /// Whether the dim `language` (value `en`) is cached, as a definition
    /// naming it has it checked.
    async fn ensure_language(registry: &FabricRegistry) -> Result<(), FabricRegistryError> {
        let refs = [crate::DimRef { dim: "language".to_string(), value: "en".to_string() }];
        ensure_dims_cached(
            "cap 'cap:probe'",
            &refs,
            &registry.client,
            &registry.cache_dir,
            &registry.cached_dims,
            &registry.manifest,
            registry.manifest_version,
            &registry.reach,
            &registry.locations,
            &registry.cache_revision_tx,
        )
        .await
    }

    // TEST8500: what the registry holds in memory, read behind a poisoned
    // lock, is refused naming it, never read as nothing held: a display
    // alias, the cap aliases, the aliases, a dim, a cap, and the file media
    // index.
    #[tokio::test]
    async fn test8500_an_in_memory_read_behind_a_poisoned_lock_is_refused() {
        let registry = FabricRegistry::new_for_test();
        registry.insert_cached_alias_for_test(alias("shout")).unwrap();
        poison(&*registry.cached_aliases);
        assert_poisoned(registry.display_alias_for_urn("media:enc=utf8;ext=txt").unwrap_err(), "alias cache");
        assert_poisoned(registry.cached_cap_aliases().unwrap_err(), "alias cache");
        assert_poisoned(registry.cached_aliases().unwrap_err(), "alias cache");

        let registry = FabricRegistry::new_for_test();
        registry.insert_cached_dim_for_test(dim("language")).unwrap();
        poison(&*registry.cached_dims);
        assert_poisoned(registry.get_cached_dim("language").unwrap_err(), "dim cache");

        let registry = FabricRegistry::new_for_test();
        poison(&*registry.cached_caps);
        assert_poisoned(
            registry.get_cached_cap_in_memory(crate::standard::caps::CAP_IDENTITY).unwrap_err(),
            "cap cache",
        );

        let registry = FabricRegistry::new_for_test();
        poison(&*registry.file_media);
        assert_poisoned(registry.file_media_for_extension("txt").await.unwrap_err(), "file media index");
    }

    // TEST8501: a lookup that reads the cache before it fetches, the cache's
    // lock poisoned, is refused naming it: nothing is asked of the registry
    // and nothing is queued.
    #[tokio::test]
    async fn test8501_a_lookup_behind_a_poisoned_cache_is_refused_before_it_fetches() {
        let cache = tempfile::tempdir().unwrap();
        let (registry, stub) = registry_serving(cache.path(), || {}).await;
        poison(&*registry.cached_caps);
        assert_poisoned(registry.get_cap(SERVED_CAP).await.unwrap_err(), "cap cache");
        assert_poisoned(registry.get_cached_cap(SERVED_CAP).unwrap_err(), "cap cache");
        poison(&*registry.cached_media_defs);
        assert_poisoned(registry.get_media_def(SERVED_MEDIA).await.unwrap_err(), "media cache");
        assert_poisoned(registry.get_cached_media_def(SERVED_MEDIA).unwrap_err(), "media cache");
        poison(&*registry.cached_aliases);
        assert_poisoned(registry.get_alias("shout").await.unwrap_err(), "alias cache");
        assert_poisoned(registry.resolve_alias_cached("shout").unwrap_err(), "alias cache");
        poison(&*registry.cached_dims);
        assert_poisoned(registry.get_dim("language").await.unwrap_err(), "dim cache");
        assert_poisoned(registry.get_dim_synchronously("language").unwrap_err(), "dim cache");
        assert_eq!(stub.total_requests(), 0, "nothing is asked of the registry");
        assert!(registry.fetch_in_queue.lock().unwrap().is_empty(), "nothing is queued");
    }

    // TEST8502: asking for a cap or an alias to be fetched in the background,
    // the manifest's lock poisoned, is refused naming it rather than taken to
    // be a definition the manifest does not name, and nothing is queued; one
    // the manifest does not name is still no request at all.
    #[tokio::test]
    async fn test8502_a_hydration_request_behind_a_poisoned_manifest_is_refused() {
        let cache = tempfile::tempdir().unwrap();
        let (registry, _stub) = registry_serving(cache.path(), || {}).await;
        registry.request_cap_cache_hydration(r#"cap:in="media:enc=utf8";unnamed;out="media:enc=utf8""#).unwrap();
        registry.request_alias_cache_hydration("unnamed").unwrap();
        assert!(registry.fetch_in_queue.lock().unwrap().is_empty(), "what the manifest does not name is not queued");
        poison(&*registry.manifest);
        assert_poisoned(registry.request_cap_cache_hydration(SERVED_CAP).unwrap_err(), "manifest");
        assert_poisoned(registry.request_alias_cache_hydration("shout").unwrap_err(), "manifest");
        assert!(registry.fetch_in_queue.lock().unwrap().is_empty(), "nothing is queued");
    }

    // TEST8503: the warm-ups and the manifest's caps, behind a poisoned lock,
    // are refused naming it: before they fetch (the manifest), and when a
    // fetch meets one (the media cache a cap's fetch reads, the fetch failures
    // an alias's fetch reads), which is no failed fetch to log and go past.
    #[tokio::test]
    async fn test8503_a_warm_up_behind_a_poisoned_lock_is_refused() {
        let cache = tempfile::tempdir().unwrap();
        let (registry, stub) = registry_serving(cache.path(), || {}).await;
        poison(&*registry.manifest);
        assert_poisoned(registry.prefetch_manifest_caps().await.unwrap_err(), "manifest");
        assert_poisoned(registry.prefetch_manifest_aliases().await.unwrap_err(), "manifest");
        assert_poisoned(registry.manifest_caps().await.unwrap_err(), "manifest");
        assert_eq!(stub.total_requests(), 0, "nothing is asked of the registry");

        let cache = tempfile::tempdir().unwrap();
        let (registry, _stub) = registry_serving(cache.path(), || {}).await;
        poison(&*registry.cached_media_defs);
        assert_poisoned(registry.prefetch_manifest_caps().await.unwrap_err(), "media cache");
        assert_poisoned(registry.manifest_caps().await.unwrap_err(), "media cache");

        let cache = tempfile::tempdir().unwrap();
        let (registry, _stub) = registry_serving(cache.path(), || {}).await;
        poison(&*registry.fetch_failures);
        assert_poisoned(registry.prefetch_manifest_aliases().await.unwrap_err(), "fetch failures");
    }

    // TEST8504: the dims a definition names, and the media a fetched cap
    // names, read behind a poisoned lock, are refused naming it rather than
    // taken to be uncached and fetched.
    #[tokio::test]
    async fn test8504_a_definitions_dims_and_media_behind_a_poisoned_lock_are_refused() {
        let cache = tempfile::tempdir().unwrap();
        let (registry, stub) = registry_serving(cache.path(), || {}).await;
        poison(&*registry.cached_dims);
        assert_poisoned(ensure_language(&registry).await.unwrap_err(), "dim cache");
        assert_eq!(stub.total_requests(), 0, "the dim is not fetched");

        let cache = tempfile::tempdir().unwrap();
        let (registry, stub) = registry_serving(cache.path(), || {}).await;
        poison(&*registry.manifest);
        assert_poisoned(ensure_language(&registry).await.unwrap_err(), "manifest");
        assert_eq!(stub.total_requests(), 0, "the dim is not fetched");

        let cache = tempfile::tempdir().unwrap();
        let (registry, stub) = registry_serving(cache.path(), || {}).await;
        poison(&*registry.cached_media_defs);
        assert_poisoned(registry.get_cap(SERVED_CAP).await.unwrap_err(), "media cache");
        assert_eq!(stub.total_requests(), 1, "the cap is fetched, and the media it names is not");
        assert_eq!(entries(cache.path(), "caps"), 0, "the cap is not written to disk");
    }

    // TEST8505: the background fetcher, meeting a poisoned lock, ends, and
    // every later request for a background fetch is refused with what ended
    // it rather than queued for a fetcher that is gone.
    #[tokio::test]
    async fn test8505_the_background_fetcher_ends_on_a_poisoned_lock() {
        let cache = tempfile::tempdir().unwrap();
        let (registry, _stub) = registry_serving(cache.path(), || {}).await;
        poison(&*registry.cached_media_defs);
        registry.request_cap_cache_hydration(SERVED_CAP).unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while registry.fetcher_ended.get().is_none() {
            assert!(tokio::time::Instant::now() < deadline, "the background fetcher ends");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_poisoned(registry.fetcher_ended.get().unwrap().clone(), "media cache");
        assert_poisoned(registry.request_alias_cache_hydration("shout").unwrap_err(), "media cache");
        assert_poisoned(registry.get_cached_cap(SERVED_CAP).unwrap_err(), "media cache");
    }

    // TEST8507: an in-memory cap lookup of a URN that does not parse is
    // refused, naming it, rather than read as a cap not held; a URN that
    // parses and is not held is none.
    #[test]
    fn test8507_an_in_memory_lookup_of_a_malformed_urn_is_refused() {
        let registry = FabricRegistry::new_for_test();
        for malformed in ["not a urn", "cap:in="] {
            let err = registry.get_cached_cap_in_memory(malformed).unwrap_err();
            assert!(matches!(err, FabricRegistryError::ParseError(_)), "{err:?}");
            assert_names(err, &format!("cap URN '{malformed}' does not parse: "));
        }
        let unheld = r#"cap:in="media:enc=utf8";unheld;out="media:enc=utf8""#;
        assert!(registry.get_cached_cap_in_memory(unheld).unwrap().is_none());
    }

    // TEST8508: asking for a background fetch once the registry's fetcher
    // has ended (its runtime gone) is refused, naming the definition, rather
    // than dropped with a warning, and nothing is queued.
    #[test]
    fn test8508_a_background_fetch_with_no_fetcher_left_is_refused() {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let registry = runtime.block_on(async { FabricRegistry::new_for_test() });
        drop(runtime);
        let identity = normalize_cap_urn(crate::standard::caps::CAP_IDENTITY).unwrap();
        match registry.request_cap_cache_hydration(&identity).unwrap_err() {
            FabricRegistryError::FetcherEnded(named) => assert_eq!(named, identity),
            other => panic!("expected the fetch to be refused for want of a fetcher, got {other:?}"),
        }
        assert!(registry.fetch_in_queue.lock().unwrap().is_empty(), "nothing is queued");
    }

    // TEST8436: every seeder of the registry's caches refuses a poisoned lock,
    // naming the cache, rather than doing nothing.
    #[test]
    fn test8436_seeding_a_cache_behind_a_poisoned_lock_is_refused() {
        let cap = || Cap::new(CapUrn::from_string("cap:in=\"media:enc=utf8\";shout;out=\"media:enc=utf8\"").unwrap(), "Shout".to_string(), vec![]);

        let registry = FabricRegistry::new_for_test();
        poison(&*registry.cached_aliases);
        assert_names(registry.add_aliases_to_cache(vec![alias("shout")]).unwrap_err(), "alias cache");
        assert_names(registry.insert_cached_alias_for_test(alias("shout")).unwrap_err(), "alias cache");

        let registry = FabricRegistry::new_for_test();
        poison(&*registry.cached_caps);
        assert_names(registry.add_caps_to_cache(vec![cap()]).unwrap_err(), "cap cache");

        let registry = FabricRegistry::new_for_test();
        poison(&*registry.cached_dims);
        assert_names(registry.insert_cached_dim_for_test(dim("language")).unwrap_err(), "dim cache");

        let registry = FabricRegistry::new_for_test();
        poison(&*registry.cached_media_defs);
        assert_names(
            registry.insert_cached_media_def_for_test(media_def("media:enc=utf8;ext=txt;seeded")).unwrap_err(),
            "media cache",
        );

        let registry = FabricRegistry::new_for_test();
        poison(&registry.manifest_file);
        assert_names(
            registry.list_media_in_manifest_for_test("media:enc=utf8;ext=txt;seeded", 1).unwrap_err(),
            "manifest file",
        );

        let registry = FabricRegistry::new_for_test();
        poison(&*registry.manifest);
        assert_names(registry.add_caps_to_cache(vec![cap()]).unwrap_err(), "manifest");
        assert_names(registry.insert_cached_alias_for_test(alias("shout")).unwrap_err(), "manifest");
        assert_names(registry.insert_cached_dim_for_test(dim("language")).unwrap_err(), "manifest");
        assert_names(
            registry.insert_cached_media_def_for_test(media_def("media:enc=utf8;ext=txt;seeded")).unwrap_err(),
            "manifest",
        );
    }
}
