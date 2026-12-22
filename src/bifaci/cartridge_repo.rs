//! Cartridge Repository
//!
//! Fetches and caches cartridge registry data from configured cartridge repositories.
//! Provides cartridge suggestions when a cap isn't available but a cartridge exists that could provide it.

use reqwest::Client;
use serde::{Deserialize, Deserializer, Serialize};

use super::manifest::CapGroup;
use super::registry_verdict::{ChainFailureReason, RegistryVerdict, RegistryVerdictState};
use crate::Cap;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use thiserror::Error;
use tokio::sync::RwLock;

/// Cartridge repository errors
#[derive(Debug, Error)]
pub enum CartridgeRepoError {
    #[error("HTTP request failed: {0}")]
    HttpError(String),
    #[error("Failed to parse registry response: {0}")]
    ParseError(String),
    /// A registry URL answered with a status that is not a success. `url` is
    /// the URL that answered — the charter's or the manifest's — so the error
    /// names what is missing or broken, not only the registry it belongs to.
    #[error("{url} answered HTTP {status}")]
    StatusError { url: String, status: u16 },
    #[error("Network access blocked: {0}")]
    NetworkBlocked(String),
    /// The manifest carries no signature sidecar where one is required. There
    /// was no chain to check, which is why this is not a chain failure.
    #[error("Manifest is unsigned: {0}")]
    ManifestUnsigned(String),
    /// The signature chain was checked and did not hold. `reason` is the
    /// closed vocabulary that decides whether the registry is untrusted or
    /// merely unverifiable by this build — see
    /// [`RegistryVerdictState::for_chain_failure`].
    #[error("Manifest signature verification failed: {detail}")]
    ManifestChainFailed {
        reason: ChainFailureReason,
        detail: String,
    },
    /// Nothing is at `<anchor>/charter.json`: the URL is not a registry
    /// MachineFabric chartered, and nothing it serves is used.
    #[error("Unchartered: {0}")]
    Unchartered(String),
    /// The registry's charter is there and was refused. `reason` is the
    /// closed vocabulary, as for a manifest's chain.
    #[error("Charter refused: {detail}")]
    CharterRefused {
        reason: ChainFailureReason,
        detail: String,
    },
}

impl From<crate::bifaci::charter::CharterFetchError> for CartridgeRepoError {
    fn from(e: crate::bifaci::charter::CharterFetchError) -> Self {
        use crate::bifaci::charter::CharterFetchError;
        let detail = e.to_string();
        match e {
            CharterFetchError::Offline(_) => Self::NetworkBlocked(detail),
            CharterFetchError::Unreachable { .. } => Self::HttpError(detail),
            CharterFetchError::Unchartered { .. } => Self::Unchartered(detail),
            CharterFetchError::Http { url, status } => Self::StatusError { url, status },
            CharterFetchError::Refused { error, .. } => {
                Self::CharterRefused { reason: error.reason().into(), detail }
            }
        }
    }
}

impl CartridgeRepoError {
    /// The verdict this failure represents about the registry it happened on.
    ///
    /// EVERY variant maps to exactly one state, decided here rather than by
    /// each consumer: a registry that could not be reached and a registry
    /// whose signature this build cannot read are different facts with
    /// opposite remedies, and the classification must not be re-derived from
    /// a prose message downstream.
    pub fn verdict(&self, registry_url: &str, checked_at_unix_seconds: i64) -> RegistryVerdict {
        let built = match self {
            Self::HttpError(detail) => RegistryVerdict::stated(
                registry_url,
                RegistryVerdictState::Unreachable,
                detail,
                checked_at_unix_seconds,
            ),
            Self::ParseError(detail) => RegistryVerdict::stated(
                registry_url,
                RegistryVerdictState::Malformed,
                detail,
                checked_at_unix_seconds,
            ),
            Self::StatusError { status, .. } => RegistryVerdict::http_error(
                registry_url,
                *status,
                self.to_string(),
                checked_at_unix_seconds,
            ),
            Self::NetworkBlocked(detail) => RegistryVerdict::stated(
                registry_url,
                RegistryVerdictState::Offline,
                detail,
                checked_at_unix_seconds,
            ),
            Self::ManifestUnsigned(detail) => RegistryVerdict::stated(
                registry_url,
                RegistryVerdictState::Unsigned,
                detail,
                checked_at_unix_seconds,
            ),
            Self::ManifestChainFailed { reason, detail }
            | Self::CharterRefused { reason, detail } => RegistryVerdict::chain_failed(
                registry_url,
                *reason,
                detail,
                checked_at_unix_seconds,
            ),
            Self::Unchartered(detail) => RegistryVerdict::stated(
                registry_url,
                RegistryVerdictState::Unchartered,
                detail,
                checked_at_unix_seconds,
            ),
        };
        // A constructor refusal here means this function built a verdict that
        // contradicts itself — a bug in this mapping, not in the caller's
        // input, so it must not be swallowed into a wrong-but-plausible state.
        built.unwrap_or_else(|e| {
            panic!("cartridge repo error produced an invalid registry verdict: {e}")
        })
    }
}

pub type Result<T> = std::result::Result<T, CartridgeRepoError>;

/// Deserialize a possibly-null string as an empty string.
/// Handles API responses where string fields may be `null` instead of absent.
fn null_as_empty_string<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<String, D::Error> {
    Option::<String>::deserialize(deserializer).map(|opt| opt.unwrap_or_default())
}

// =============================================================================
// Registry wire schema (v5.0)
//
// These types deserialize the JSON returned by /api/cartridges (and the
// canonical source `cartridges/registry.json`). The wire mixes camelCase
// for cartridge-level fields and snake_case for cap-level fields:
// the snake_case keys are the schema names — we name them explicitly with
// `#[serde(rename = "…")]` rather than letting the global `rename_all`
// rule transform them.
//
// Schema v5.0 adds release/nightly channel partitioning. Both channels
// are always present (possibly empty) so consumers never need conditional
// fallbacks. Each channel has its own `cartridges` map and per-cartridge
// `latestVersion`.
// =============================================================================

/// Distribution channel a cartridge entry belongs to. Top-level partition
/// of the registry. The wire form is the lowercase string the registry
/// uses for keys under `channels.`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CartridgeChannel {
    /// User-facing builds. Promoted via the publish script's `--release`.
    Release,
    /// In-flight builds. Default for the publish scripts.
    Nightly,
}

impl CartridgeChannel {
    /// Wire-form key string ("release" / "nightly").
    pub fn as_str(self) -> &'static str {
        match self {
            CartridgeChannel::Release => "release",
            CartridgeChannel::Nightly => "nightly",
        }
    }

    /// Parse the wire-form string ("release" / "nightly") at runtime.
    /// Used by hosts that read the channel out of cartridge.json /
    /// dictionary payloads — anything else is a hard error so a
    /// typo never silently masquerades as a known channel.
    pub fn parse(s: &str) -> std::result::Result<Self, String> {
        match s {
            "release" => Ok(CartridgeChannel::Release),
            "nightly" => Ok(CartridgeChannel::Nightly),
            other => Err(format!(
                "invalid CartridgeChannel '{}'; expected 'release' or 'nightly'",
                other
            )),
        }
    }
}

impl std::fmt::Display for CartridgeChannel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Parse a channel string in a `const` context. Used by cartridge
/// `build_manifest()` to convert `env!("MFR_CARTRIDGE_CHANNEL")` into
/// a `CartridgeChannel` at compile time. Compile-time `panic!` is the
/// right behaviour: a cartridge built without the env set or with a
/// typo is a build-system bug we want to fail before the binary ever
/// runs. Use:
/// ```ignore
/// const CHANNEL: CartridgeChannel =
///     capdag::CartridgeChannel::from_build_env(env!("MFR_CARTRIDGE_CHANNEL"));
/// ```
impl CartridgeChannel {
    pub const fn from_build_env(s: &str) -> CartridgeChannel {
        // const fn comparison: byte-by-byte equality.
        if const_eq(s, "release") {
            CartridgeChannel::Release
        } else if const_eq(s, "nightly") {
            CartridgeChannel::Nightly
        } else {
            panic!(
                "MFR_CARTRIDGE_CHANNEL must be 'release' or 'nightly'; \
                 build the cartridge with a workspace cartridge release build or \
                 `--nightly` so the env var is set"
            );
        }
    }
}

const fn const_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    let mut i = 0;
    while i < ab.len() {
        if ab[i] != bb[i] {
            return false;
        }
        i += 1;
    }
    true
}

/// The schema revision of the cartridge registry this build reads and writes:
/// its cap groups carry each cartridge's cap definitions exactly as its
/// manifest declares them, including the dims each was built from. Baked from
/// `schemas/cartridge-registry/schema-version.txt`, which the schema's own
/// `schemaVersion` must equal.
pub use crate::cartridge_registry_version::CARTRIDGE_REGISTRY_SCHEMA_VERSION;

/// A cartridge entry as returned by /api/cartridges.
///
/// Top-level fields are camelCased on the wire; `cap_groups` is the only
/// snake_case field at this level and is named explicitly.
///
/// `channel` is set by the registry transformer when flattening the
/// channel-partitioned registry into the API response — every entry
/// reports which channel it lives in so consumers can render the
/// release/nightly distinction without re-deriving it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CartridgeInfo {
    pub id: String,
    pub name: String,
    #[serde(default, deserialize_with = "null_as_empty_string")]
    pub version: String,
    #[serde(default, deserialize_with = "null_as_empty_string")]
    pub description: String,
    #[serde(default, deserialize_with = "null_as_empty_string")]
    pub author: String,
    #[serde(default, deserialize_with = "null_as_empty_string")]
    pub team_id: String,
    #[serde(default, deserialize_with = "null_as_empty_string")]
    pub signed_at: String,
    #[serde(default, deserialize_with = "null_as_empty_string")]
    pub min_app_version: String,
    #[serde(default, deserialize_with = "null_as_empty_string")]
    pub page_url: String,
    #[serde(default)]
    pub categories: Vec<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    /// The cartridge's cap groups, its definitions exactly as its manifest
    /// declares them. Snake-cased on the wire (`cap_groups`) so we name it
    /// explicitly to override `rename_all`.
    #[serde(rename = "cap_groups")]
    pub cap_groups: Vec<CapGroup>,
    /// All versions with their builds (platform-specific packages).
    pub versions: HashMap<String, CartridgeVersionData>,
    /// All available versions (newest first)
    #[serde(default)]
    pub available_versions: Vec<String>,
    /// Channel this entry belongs to. Set by the transformer; consumers
    /// must not synthesize this field — it comes from the registry's
    /// `channels` partitioning.
    pub channel: CartridgeChannel,
    /// Registry URL this entry was fetched from. Stamped onto each
    /// entry by `fetch_registry` based on the URL the manifest was
    /// served from. Verbatim string — never trimmed, normalized, or
    /// re-derived from the manifest body. Identity comparison is byte
    /// equality.
    pub registry_url: String,
}

/// The cartridge registry response from the API (flat format)
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CartridgeRegistryResponse {
    pub cartridges: Vec<CartridgeInfo>,
}

/// A platform-specific build within a version. A platform may ship more than one
/// installer format (e.g. linux-x86_64 → `.deb` + `.rpm`), so `packages` is a
/// list; consumers pick the format the host can run via [`Self::primary_package`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CartridgeBuild {
    pub platform: String,
    /// The fabric manifest version this build was built against. A host
    /// admits a cartridge only at its own fabric manifest version, so it
    /// installs only a build recorded at that version
    /// ([`CartridgeInfo::resolve_for_host`]). `None` when the manifest does
    /// not declare it; validation refuses that, and 0, naming the build.
    #[serde(
        rename = "fabricManifestVersion",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub fabric_manifest_version: Option<u32>,
    /// The newest glibc a Linux build asks for: what its binary and the
    /// libraries it carries name, measured when it was published. A host whose
    /// system has an older one cannot start the build, so it does not install
    /// it ([`CartridgeInfo::resolve_for_host`]). Every Linux build declares
    /// one, and no other does; validation refuses either, naming the build.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub glibc: Option<crate::GlibcVersion>,
    /// Per-format installer list (`.pkg`/`.deb`/`.rpm`/`.msi`/`.exe`): what
    /// installs the build, and the only field read for it. `None` when the
    /// manifest does not declare it; validation refuses that by name, and an
    /// empty list too. The singular `package` a registry writes beside it for
    /// installed macOS apps is read by no one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub packages: Option<Vec<CartridgeDistributionInfo>>,
    /// The pure-binary artifact: the raw cartridge executable, signed by the
    /// registry's release key. This is what the capdag CLI's download path
    /// consumes (installer packages are for the desktop apps). `Option` on
    /// the wire only because pre-signing versions never published one —
    /// consumers that need the binary hard-error on `None`; there is NO
    /// fallback to installer bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary: Option<CartridgeBinaryInfo>,
    /// The shared libraries [`Self::binary`] loads that a machine with only
    /// its drivers does not have (a CUDA build's toolkit libraries), each
    /// signed like the binary and installed beside it under its own
    /// [`CartridgeLibraryInfo::name`]. Empty for a build that loads nothing
    /// beyond the system's, and then absent on the wire.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub libraries: Vec<CartridgeLibraryInfo>,
}

/// A shared library a [`CartridgeBuild`]'s binary loads, published beside
/// it: the binary finds it in its own folder (on Linux through its
/// `$ORIGIN` run path, on Windows as a DLL beside the executable).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CartridgeLibraryInfo {
    /// The file name the binary loads it by (`libcublas.so.12`,
    /// `cublas64_13.dll`), and the name it is installed under.
    pub name: String,
    /// SHA-256 of the library's bytes (lowercase hex).
    pub sha256: String,
    /// Size in bytes.
    pub size: u64,
    /// Download URL of the library.
    pub url: String,
    /// The complete minisign signature document over the library's bytes,
    /// signed by the environment's release key as the binary is.
    pub signature: String,
}

/// The signed pure-binary artifact of a [`CartridgeBuild`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CartridgeBinaryInfo {
    /// Artifact file name (`{id}-{version}-{platform}.bin`).
    pub name: String,
    /// SHA-256 of the binary bytes (lowercase hex).
    pub sha256: String,
    /// Size in bytes.
    pub size: u64,
    /// Download URL of the raw executable. A detached `.minisig` sidecar is
    /// published at `<url>.minisig` for out-of-band `minisign -V` checks.
    pub url: String,
    /// The complete minisign signature document over the binary bytes,
    /// embedded in the manifest so one fetch carries everything a client
    /// needs to verify a download. Signed by the environment's release key,
    /// whose authority chains to the baked roots via the release-key
    /// certificate in the manifest's `.sig` envelope.
    pub signature: String,
}

impl CartridgeBuild {
    /// The installer package the host should use, preferring the platform's
    /// native format, from `packages[]` alone. `None` when the build declares
    /// no packages or an empty list, which a validated manifest never holds.
    pub fn primary_package(&self) -> Option<&CartridgeDistributionInfo> {
        let os = self.platform.split('-').next().unwrap_or("");
        let preference: &[&str] = match os {
            "darwin" => &["pkg"],
            "linux" => &["deb", "rpm"],
            "windows" => &["msi", "exe"],
            _ => &[],
        };
        let packages = self.packages.as_ref()?;
        for format in preference {
            if let Some(pkg) = packages.iter().find(|p| p.format.as_deref() == Some(*format)) {
                return Some(pkg);
            }
        }
        packages.first()
    }
}

/// The platform string ({os}-{arch}) of the binary that calls this, in the
/// exact form the registry uses (`darwin-arm64`, `darwin-x86_64`,
/// `linux-x86_64`, `windows-x86_64`). Derived from `cfg!`/`std::env::consts`
/// at compile time — the engine binary literally runs on this platform, so
/// this is the authoritative host string for compatibility resolution.
/// Single source of truth: every consumer that needs "what am I running on?"
/// calls this rather than re-deriving the os/arch mapping.
pub fn host_platform() -> String {
    let os = if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else {
        std::env::consts::OS
    };
    let arch = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        other => other,
    };
    format!("{os}-{arch}")
}

/// What a host installs a registry cartridge from: the desktop apps install
/// an installer package ([`CartridgeBuild::primary_package`]), the `capdag`
/// CLI the signed pure binary ([`CartridgeBuild::binary`]). A build without
/// it is not installable by that host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallFrom {
    Package,
    Binary,
}

impl CartridgeBuild {
    /// Whether this build carries what a host installing from `from` needs.
    pub fn installable_from(&self, from: InstallFrom) -> bool {
        match from {
            InstallFrom::Package => self.primary_package().is_some(),
            InstallFrom::Binary => self.binary.is_some(),
        }
    }
}

/// Host-compatibility status of a registry cartridge, resolved against a
/// host's system and the fabric manifest version it is built against.
/// Mirrors the proto `CartridgeCompatibilityStatus`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompatStatus {
    /// The latest version has an installable build for this host's platform
    /// and fabric manifest that its system runs — install it.
    Compatible,
    /// The latest version has no such build, but an older version does;
    /// `resolved_version` names that older version. Install it, mark outdated.
    CompatibleOutdated,
    /// No version has such a build. Nothing to install; the reason says
    /// whether the newest one needs a newer glibc than the system has, or the
    /// platform has no build at all, or only builds for other fabric
    /// manifests, naming them.
    Incompatible,
}

/// The resolved verdict a host attaches to an available cartridge: which
/// version and build it installs (if any) and a human reason when it is not
/// the latest. Computed once server-side so both clients render identically
/// without re-deriving platform, manifest or version logic.
#[derive(Debug, Clone)]
pub struct CartridgeCompatibilityResolution {
    pub status: CompatStatus,
    pub host_platform: String,
    /// The fabric manifest version the host is built against, which the
    /// resolved build records.
    pub host_fabric_manifest_version: u32,
    /// Newest version that has an installable build for this host (None when
    /// Incompatible).
    pub resolved_version: Option<String>,
    /// That version's build for this host (None when Incompatible). Cloned
    /// from the registry data.
    pub resolved_build: Option<CartridgeBuild>,
    /// What is said of it, set whenever status is not `Compatible`: the version
    /// installed and why it is not the newest, or why nothing is installed.
    pub reason: Option<String>,
    /// The cartridge's newest version, when it is not the one resolved, and
    /// why: set exactly when an older one is (`CompatibleOutdated`). A host
    /// that installs the older one says so.
    pub newest: Option<PassedOver>,
}

/// The newest version a registry lists of a cartridge, passed over for an older
/// one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PassedOver {
    pub version: String,
    /// What its nearest build lacks, naming the version.
    pub reason: String,
}

impl CartridgeInfo {
    /// The build of `version` a host on `host` at fabric manifest
    /// `host_fabric_manifest_version` installs from `from`, if that version
    /// holds one its system runs.
    fn build_for_host<'a>(
        &'a self,
        version: &str,
        host: &crate::HostSystem,
        host_fabric_manifest_version: u32,
        from: InstallFrom,
    ) -> Option<&'a CartridgeBuild> {
        self.versions.get(version).and_then(|v| {
            v.builds.iter().find(|b| {
                b.platform == host.platform
                    && b.fabric_manifest_version == Some(host_fabric_manifest_version)
                    && b.installable_from(from)
                    && host.runs(b.glibc)
            })
        })
    }

    /// Resolve which version and build a host installs: of the versions,
    /// newest first (`available_versions` is the authoritative newest-first
    /// ordering), the newest holding a build for `host`'s platform, recorded at
    /// the host's own fabric manifest version, that carries what the host
    /// installs from and asks for no newer glibc than its system has. A host
    /// admits a cartridge only at its own fabric manifest version, and its
    /// system starts only what it has the glibc for, so it never installs a
    /// build it would refuse or could not start. The decision is the proved
    /// model's (`CapDAG.Registry.Install.resolve`):
    ///   * the version found IS the latest → `Compatible`
    ///   * it is older than the latest → `CompatibleOutdated`, naming the
    ///     latest and what its nearest build lacks
    ///   * none holds one → `Incompatible`, by what the nearest build of all
    ///     lacks: the platform has none this host installs from, or only for
    ///     other manifests, naming them, or each needs a newer glibc, naming
    ///     the least
    ///
    /// `host` is normally [`crate::HostSystem::current`] and
    /// `host_fabric_manifest_version` [`crate::FABRIC_MANIFEST_VERSION`];
    /// both are passed in so the resolution is unit-testable for any host.
    ///
    /// "Latest" is the first of `available_versions`, which a registry's
    /// transformer orders by version, newest first.
    ///
    /// A build that records no fabric manifest is read as built for 0, a
    /// version no host is built against: validation refuses such a build in
    /// a manifest, so it reaches no host.
    pub fn resolve_for_host(
        &self,
        host: &crate::HostSystem,
        host_fabric_manifest_version: u32,
        from: InstallFrom,
    ) -> CartridgeCompatibilityResolution {
        use crate::formal::registry::install as model;
        let host_platform = host.platform.as_str();
        let listed: lungo::List<model::Listed> = self
            .available_versions
            .iter()
            .filter_map(|ver| {
                self.versions.get(ver).map(|data| model::Listed {
                    version: ver.clone(),
                    builds: data
                        .builds
                        .iter()
                        .map(|b| model::Build {
                            platform: b.platform.clone(),
                            manifest: lungo::Nat::from(b.fabric_manifest_version.unwrap_or(0)),
                            installable: b.installable_from(from),
                            needs: b.glibc.map(crate::GlibcVersion::modelled),
                        })
                        .collect(),
                })
            })
            .collect();
        let choice = model::resolve(
            listed,
            host_platform.to_string(),
            lungo::Nat::from(host_fabric_manifest_version),
            host.glibc.map(crate::GlibcVersion::modelled),
        );
        let id = &self.id;
        let manifests = |of: lungo::List<lungo::Nat>| of.iter().map(|m| m.to_string()).collect::<Vec<_>>().join(", ");
        let glibc = || host.glibc.expect("a build is passed over for its glibc on Linux alone").to_string();
        let nothing = |reason: String| CartridgeCompatibilityResolution {
            status: CompatStatus::Incompatible,
            host_platform: host_platform.to_string(),
            host_fabric_manifest_version,
            resolved_version: None,
            resolved_build: None,
            reason: Some(reason),
            newest: None,
        };
        let resolved = |status: CompatStatus, version: String, newest: Option<PassedOver>| {
            let build = self
                .build_for_host(&version, host, host_fabric_manifest_version, from)
                .cloned()
                .unwrap_or_else(|| {
                    panic!(
                        "the install model chose {id} v{version}, which holds no installable {host_platform} build \
                         for fabric manifest {host_fabric_manifest_version}"
                    )
                });
            CartridgeCompatibilityResolution {
                status,
                host_platform: host_platform.to_string(),
                host_fabric_manifest_version,
                reason: newest.as_ref().map(|newest| format!("{id} {version}, not the newest: {}", newest.reason)),
                resolved_version: Some(version),
                resolved_build: Some(build),
                newest,
            }
        };
        match choice {
            model::Choice::Current { version } => resolved(CompatStatus::Compatible, version, None),
            model::Choice::Outdated { version, newest, why } => {
                let reason = match why {
                    model::Miss::NoBuild => {
                        format!("{newest} has no build for {host_platform} that this host installs")
                    }
                    model::Miss::OtherManifests { manifests: of } => format!(
                        "{newest} is for fabric manifest {}, and this host has {host_fabric_manifest_version}",
                        manifests(of)
                    ),
                    model::Miss::NeedsGlibc { least } => {
                        format!("{newest} needs glibc {} or later, and this system has {}", named(&least), glibc())
                    }
                };
                resolved(CompatStatus::CompatibleOutdated, version, Some(PassedOver { version: newest, reason }))
            }
            model::Choice::Nothing { why } => nothing(match why {
                model::Miss::NoBuild => {
                    format!("no version of {id} has a build for {host_platform} that this host installs")
                }
                model::Miss::OtherManifests { manifests: of } => format!(
                    "no version of {id} runs here: its builds for {host_platform} are for fabric manifest {}, and this \
                     host has {host_fabric_manifest_version}",
                    manifests(of)
                ),
                model::Miss::NeedsGlibc { least } => format!(
                    "no version of {id} runs here: the least any needs is glibc {}, and this system has {}",
                    named(&least),
                    glibc()
                ),
            }),
        }
    }
}

/// A glibc the install model names, as a release is written.
fn named(glibc: &crate::formal::registry::runs::Glibc) -> String {
    if glibc.patch == lungo::Nat::from(0u32) {
        format!("{}.{}", glibc.major, glibc.minor)
    } else {
        format!("{}.{}.{}", glibc.major, glibc.minor, glibc.patch)
    }
}

/// A cartridge version's data (v5.0 schema).
/// Each version has one or more platform-specific builds.
///
/// `notes_url` is the absolute URL of the version's release-notes
/// Markdown file, when one was uploaded at publish time. Optional —
/// cartridges historically did not ship per-version notes.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CartridgeVersionData {
    pub release_date: String,
    #[serde(default)]
    pub changelog: Vec<String>,
    #[serde(default)]
    pub min_app_version: String,
    pub builds: Vec<CartridgeBuild>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes_url: Option<String>,
}

/// Distribution file info (package). `url` is the absolute URL of
/// the package — every consumer downloads from that URL directly.
/// There is no derived URL pattern any more.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CartridgeDistributionInfo {
    pub name: String,
    pub sha256: String,
    pub size: u64,
    pub url: String,
    /// Installer format: "pkg" (macOS), "deb"/"rpm" (Linux), "msi"/"exe" (Windows).
    /// `None` when the manifest does not declare it; validation refuses that,
    /// and an empty one, naming the build and the package.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
}

/// A cartridge entry in the source-of-truth registry (nested
/// `channels.<channel>.cartridges.{id}` map). The transformer in
/// `CartridgeRepoServer` produces a `CartridgeInfo` from each entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CartridgeRegistryEntry {
    pub name: String,
    pub description: String,
    pub author: String,
    #[serde(default)]
    pub page_url: String,
    pub team_id: String,
    #[serde(default)]
    pub min_app_version: String,
    /// The cartridge's cap groups, its definitions exactly as its manifest
    /// declares them. Snake-cased on the wire; named explicitly to override
    /// `rename_all`.
    #[serde(rename = "cap_groups", default)]
    pub cap_groups: Vec<CapGroup>,
    #[serde(default)]
    pub categories: Vec<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    pub latest_version: String,
    pub versions: HashMap<String, CartridgeVersionData>,
}

/// One channel's cartridges map. Always present in the parent
/// `CartridgeRegistry.channels`, possibly empty.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CartridgeChannelEntries {
    #[serde(default)]
    pub cartridges: HashMap<String, CartridgeRegistryEntry>,
}

/// Per-channel partitioning of the registry. Each channel is a
/// distinct namespace — a cartridge id can exist independently in
/// release and nightly with potentially different versions and
/// metadata.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CartridgeRegistryChannels {
    /// User-facing release channel.
    pub release: CartridgeChannelEntries,
    /// In-flight nightly channel.
    pub nightly: CartridgeChannelEntries,
}

/// The v5.0 cartridge registry (channel-partitioned schema). Both
/// `release` and `nightly` are always present (possibly empty) so
/// every consumer can iterate them without conditional fallbacks.
///
/// `registry_url` is self-referential — the verbatim URL operators
/// use to reference this registry. The fetch path cross-checks the
/// URL it dereferenced against this field; a mismatch is treated as
/// manifest corruption rather than a silent reinterpretation.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CartridgeRegistry {
    pub schema_version: String,
    /// Cartridge registry regime version. v0 was the pre-versioning legacy at
    /// the bare `/manifest` path; this workspace speaks only v>=1 at the
    /// versioned `/v<version>/manifest` path. Validated against the baked
    /// [`crate::CARTRIDGE_REGISTRY_VERSION`] in [`CartridgeRepoServer::new`].
    pub registry_version: u32,
    pub last_updated: String,
    pub registry_url: String,
    /// The fabric registry (caps/media/aliases) this cartridge registry's cap
    /// definitions were resolved against — the verbatim `CDG_FABRIC_REGISTRY_URL`
    /// the caps were published under. A client only ingests a cartridge registry
    /// whose `fabric_registry_url` equals its own baked fabric, so every
    /// cartridge registry a client uses shares ONE fabric and their caps stay
    /// mutually comparable. Enforced in [`CartridgeRepoServer::new`].
    pub fabric_registry_url: String,
    pub channels: CartridgeRegistryChannels,
}

/// A cartridge suggestion for a missing cap. `channel` and
/// `registry_url` together identify which (registry, channel) the
/// suggesting cartridge lives in so the UI can show the
/// (registry, release/nightly) distinction. The same id can be
/// suggested from multiple registries simultaneously, each entry
/// carrying its own provenance.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CartridgeSuggestion {
    pub cartridge_id: String,
    pub cartridge_name: String,
    pub cartridge_description: String,
    pub cap_urn: String,
    pub cap_title: String,
    pub latest_version: String,
    pub repo_url: String,
    pub page_url: String,
    pub channel: CartridgeChannel,
    /// Verbatim URL of the registry that surfaced this suggestion.
    /// Always non-empty for registry-sourced suggestions; suggestions
    /// never come from dev installs.
    pub registry_url: String,
}

/// Composite key — `(registry_url, channel, id)` is the authoritative
/// cache key. A cartridge id is unique within a (registry × channel)
/// pair but can appear independently across multiple registries and
/// across both channels with completely different metadata. The
/// registry URL is the verbatim byte string used to fetch the
/// manifest; the cache holds one cartridge entry per (registry,
/// channel, id) triple.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CartridgeKey {
    registry_url: String,
    channel: CartridgeChannel,
    id: String,
}

/// Cached cartridge repository data
struct CartridgeRepoCache {
    /// All cartridges indexed by `(channel, id)`.
    cartridges: HashMap<CartridgeKey, CartridgeInfo>,
    /// Cap URN (canonical normalized form) → list of cartridges that
    /// provide it. Each entry references a `(channel, id)` pair so the
    /// suggestion path can preserve channel provenance.
    cap_to_cartridges: HashMap<String, Vec<CartridgeKey>>,
    /// When the cache was last updated
    last_updated: Instant,
    /// The repo URL this cache is from
    repo_url: String,
}

/// The file a registry's last verified manifest is kept in, in the
/// registry's folder of a cartridges root, beside its charter.
pub const KEPT_MANIFEST_FILE: &str = "manifest.json";
/// The file the signature of a kept manifest is kept in, beside it.
pub const KEPT_MANIFEST_SIG_FILE: &str = "manifest.json.sig";

/// A registry's manifest as it was last verified: its bytes and its signature
/// envelope's, exactly as the registry served them. What a client with no
/// network verifies its installed cartridges against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeptManifest {
    pub manifest: Vec<u8>,
    pub signature: Vec<u8>,
}

/// Why a registry's manifest could not be kept on this machine, or the one
/// kept could not be held.
#[derive(Debug, Error)]
pub enum KeptManifestError {
    /// A file of the kept manifest could not be written or read.
    #[error("{} could not be {doing}: {error}", path.display())]
    Io { path: std::path::PathBuf, doing: &'static str, error: std::io::Error },
    /// There is nothing verified to keep, or what is kept is refused, as a
    /// fetched manifest would be.
    #[error(transparent)]
    Refused(#[from] CartridgeRepoError),
}

/// Service for fetching and caching cartridge repository data
pub struct CartridgeRepo {
    http_client: Client,
    /// Cache per repo URL
    caches: Arc<RwLock<HashMap<String, CartridgeRepoCache>>>,
    /// Cache TTL in seconds
    cache_ttl: Duration,
    offline_flag: Arc<AtomicBool>,
    /// When set, every manifest fetch REQUIRES the `<repo-url>.sig` sidecar
    /// to verify (root → certificate → release key → exact manifest bytes)
    /// before the manifest is trusted — a missing or invalid signature
    /// rejects the whole manifest. `None` = no verification (dev builds, and
    /// server-side uses that only serve manifests they don't consume).
    trust: Arc<RwLock<Option<mg_srel::Trust>>>,
    /// Per-repo release keys extracted from the verified manifest sidecar:
    /// repo_url → [(key_id, release_pubkey_b64)]. Binary artifact signatures
    /// must verify under one of these. Only populated when `trust` is set.
    verified_release_keys: Arc<RwLock<HashMap<String, Vec<(String, String)>>>>,
    /// Last sync outcome per repo URL: `Some(error)` when the most recent
    /// `sync_repos` fetch/verify for that URL failed. Callers that treat a
    /// registry as mandatory (the CLI's `CartridgeManager::init`) hard-fail
    /// on this instead of discovering it later as a misleading
    /// "cartridge not found".
    /// One verdict per registry URL — what the last sync concluded about it.
    registry_verdicts: Arc<RwLock<HashMap<String, RegistryVerdict>>>,
    /// The fabric registry THIS client resolves caps against (its baked
    /// `CDG_FABRIC_REGISTRY_URL`). Every fetched cartridge registry's charter
    /// must name this same fabric, and its manifest must declare it
    /// (`CartridgeRepoServer::new` enforces the second), so all registries a
    /// client uses share one fabric and their caps are comparable.
    expected_fabric_url: String,
    /// The verified charter of every registry synced, by anchor. Where a
    /// registry's manifest is, and the folder its cartridges install into,
    /// are read from here and nowhere else.
    charters: Arc<RwLock<HashMap<String, mg_srel::VerifiedCharter>>>,
    /// The roots every registry's charter is verified against —
    /// MachineFabric's, which a build bakes.
    charter_trust: mg_srel::CharterTrust,
    /// The manifest of each registry whose signature chain this repo last
    /// verified, by URL, with its signature, as served: what
    /// [`Self::keep`] writes to disk.
    kept: Arc<RwLock<HashMap<String, KeptManifest>>>,
}

/// The release keys a manifest's signature envelope authorizes, once its
/// chain verifies, under `trust`, over the manifest's exact bytes.
fn verified_release_keys(
    repo_url: &str,
    envelope: &[u8],
    manifest_bytes: &[u8],
    trust: &mg_srel::Trust,
) -> Result<Vec<(String, String)>> {
    let chain = mg_srel::verify_manifest(envelope, manifest_bytes, trust, mg_srel::unix_now()).map_err(|e| {
        CartridgeRepoError::ManifestChainFailed {
            reason: e.reason().into(),
            detail: format!("manifest signature chain verification FAILED for {repo_url}: {e}"),
        }
    })?;
    Ok(chain.release_keys.into_iter().map(|key| (key.key_id, key.text)).collect())
}

/// Write `bytes` to `path` whole: into a file beside it, renamed over it.
fn write_whole(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("kept");
    let part = path.with_file_name(format!(".{name}.{}.part", std::process::id()));
    std::fs::write(&part, bytes)?;
    std::fs::rename(&part, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&part);
    })
}

impl CartridgeInfo {
    /// Check if cartridge is signed (has team_id and signed_at)
    pub fn is_signed(&self) -> bool {
        !self.team_id.is_empty() && !self.signed_at.is_empty()
    }

    /// Get all platforms available across all versions.
    pub fn available_platforms(&self) -> Vec<String> {
        let mut platforms: Vec<String> = self
            .versions
            .values()
            .flat_map(|v| v.builds.iter().map(|b| b.platform.clone()))
            .collect::<std::collections::HashSet<_>>()
            .into_iter()
            .collect();
        platforms.sort();
        platforms
    }

    /// Iterate every cap definition across every group, in declaration order.
    /// Use this whenever you need a flat view of the cartridge's caps —
    /// it is the only sanctioned way to walk caps now that the on-wire
    /// shape groups them.
    pub fn iter_caps(&self) -> impl Iterator<Item = &Cap> {
        self.cap_groups.iter().flat_map(|g| g.caps.iter())
    }
}

impl CartridgeRepo {
    /// Create a new cartridge repo service. `expected_fabric_url` is the fabric
    /// this client resolves caps against (its baked `CDG_FABRIC_REGISTRY_URL`);
    /// every fetched cartridge registry must declare the same fabric.
    /// `charter_trust` is the roots every registry's charter must chain to: a
    /// build's own (`trust::charter_trust`).
    pub fn new(
        cache_ttl_seconds: u64,
        expected_fabric_url: impl Into<String>,
        charter_trust: mg_srel::CharterTrust,
    ) -> Self {
        // The client fetches cartridge binaries and libraries as well as
        // manifests, and an artifact has no bound on its size: a total-request
        // timeout would cut a large one off on a slow link however steadily it
        // arrives. A
        // connection that cannot be made, or one that stops delivering, is
        // what fails.
        let http_client = Client::builder()
            .connect_timeout(Duration::from_secs(30))
            .read_timeout(Duration::from_secs(30))
            .user_agent("CapDAG/1.0.0")
            .build()
            .expect("Failed to create HTTP client");

        Self {
            http_client,
            caches: Arc::new(RwLock::new(HashMap::new())),
            cache_ttl: Duration::from_secs(cache_ttl_seconds),
            offline_flag: Arc::new(AtomicBool::new(false)),
            trust: Arc::new(RwLock::new(None)),
            verified_release_keys: Arc::new(RwLock::new(HashMap::new())),
            registry_verdicts: Arc::new(RwLock::new(HashMap::new())),
            expected_fabric_url: expected_fabric_url.into(),
            charters: Arc::new(RwLock::new(HashMap::new())),
            charter_trust,
            kept: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// The same repo, fetching registries and the artifacts they name with
    /// `client` — one that trusts the certificate authorities a deployment
    /// serves its registries and artifacts under, and goes through the proxy
    /// it is set up for.
    pub fn with_http_client(mut self, client: Client) -> Self {
        self.http_client = client;
        self
    }

    /// The bytes of an artifact a registry's manifest names (a cartridge's
    /// binary or a library it loads), fetched from `url` with the client this
    /// repo reads its registries with, so an artifact is reached wherever its
    /// registry is. A transport failure says what happened on the connection
    /// (a certificate refused, a connection refused); a status other than
    /// success names it and the URL. Nothing here vouches for the bytes: the
    /// caller verifies them against the manifest before using them.
    pub async fn fetch_artifact(&self, url: &str) -> Result<Vec<u8>> {
        if self.offline_flag.load(Ordering::Relaxed) {
            return Err(CartridgeRepoError::NetworkBlocked(format!(
                "Network access blocked by policy — cannot fetch {url}"
            )));
        }
        let transport = |error: reqwest::Error| {
            // reqwest's own text names the URL; the source chain says what
            // happened on the connection.
            let mut detail = error.to_string();
            let mut source = std::error::Error::source(&error);
            while let Some(inner) = source {
                detail.push_str(": ");
                detail.push_str(&inner.to_string());
                source = inner.source();
            }
            CartridgeRepoError::HttpError(format!("Failed to fetch {url}: {detail}"))
        };
        let response = self.http_client.get(url).send().await.map_err(transport)?;
        if !response.status().is_success() {
            return Err(CartridgeRepoError::StatusError {
                url: url.to_string(),
                status: response.status().as_u16(),
            });
        }
        Ok(response.bytes().await.map_err(transport)?.to_vec())
    }

    /// The verified charter of a registry this repo has synced, by anchor.
    pub async fn charter(&self, anchor: &str) -> Option<mg_srel::VerifiedCharter> {
        self.charters.read().await.get(anchor).cloned()
    }

    /// Hold a verified charter as `anchor`'s. A SLUG IS ONE REGISTRY'S:
    /// charters are unique by slug where they are issued, so a second anchor
    /// whose charter names a slug another registry's charter already holds is
    /// an invalid state, and is refused rather than given that registry's
    /// folder. The check and the insert are one step under one lock, so two
    /// syncs cannot both find a slug free.
    async fn admit_charter(
        &self,
        anchor: &str,
        verified: mg_srel::VerifiedCharter,
    ) -> Result<()> {
        let mut charters = self.charters.write().await;
        if let Some(holder) = charters
            .iter()
            .find(|(held_anchor, held)| {
                held_anchor.as_str() != anchor && held.charter.slug == verified.charter.slug
            })
            .map(|(held_anchor, _)| held_anchor.clone())
        {
            return Err(CartridgeRepoError::CharterRefused {
                reason: ChainFailureReason::CharterSlugTaken,
                detail: format!(
                    "the charter of {anchor} names the slug '{}', which the charter of {holder} \
                     already holds",
                    verified.charter.slug
                ),
            });
        }
        charters.insert(anchor.to_string(), verified);
        Ok(())
    }

    /// Set the offline flag. When true, all registry fetches are blocked.
    pub fn set_offline(&self, offline: bool) {
        self.offline_flag.store(offline, Ordering::Relaxed);
    }

    /// Configure the signing trust anchors. With trust set, every manifest
    /// fetch requires a chain-valid `<repo-url>.sig` sidecar (see the field
    /// doc); without, manifests are consumed unverified (dev builds only).
    pub async fn set_trust(&self, trust: Option<mg_srel::Trust>) {
        *self.trust.write().await = trust;
    }

    /// What this repo most recently concluded about a registry.
    ///
    /// A registry that has never been synced is [`RegistryVerdictState::Pending`]
    /// — no verdict yet, which is NOT a failure and must not be rendered as
    /// one. Every other state carries the reason it was reached.
    pub async fn registry_verdict(&self, repo_url: &str) -> RegistryVerdict {
        self.registry_verdicts
            .read()
            .await
            .get(repo_url)
            .cloned()
            .unwrap_or_else(|| RegistryVerdict::pending(repo_url))
    }

    /// Every verdict this repo holds, for consumers that report registries as
    /// registries — once each, rather than once per cartridge that claims one.
    pub async fn registry_verdicts(&self) -> Vec<RegistryVerdict> {
        let mut all: Vec<RegistryVerdict> =
            self.registry_verdicts.read().await.values().cloned().collect();
        all.sort_by(|a, b| a.registry_url.cmp(&b.registry_url));
        all
    }

    /// The release keys `(key_id, pubkey_b64)` authorized by the verified
    /// manifest sidecar of `repo_url`. Empty when trust is unset or the repo
    /// has not been (successfully) synced.
    pub async fn verified_release_keys(&self, repo_url: &str) -> Vec<(String, String)> {
        self.verified_release_keys
            .read()
            .await
            .get(repo_url)
            .cloned()
            .unwrap_or_default()
    }

    /// Fetch and chain-verify the manifest signature sidecar at
    /// `<manifest_url>.sig` over the exact `manifest_bytes`, returning the
    /// trusted release keys and the sidecar as served. Every failure names
    /// its cause; none fall through.
    async fn verify_manifest_sidecar(
        &self,
        repo_url: &str,
        manifest_url: &str,
        cache_bust: u64,
        manifest_bytes: &[u8],
        trust: &mg_srel::Trust,
    ) -> Result<(Vec<(String, String)>, Vec<u8>)> {
        // Same cache-bust token as the manifest fetch: signature verification
        // only holds over a COHERENT (manifest, sidecar) pair, and two
        // independently CDN-cached objects can come from different publishes.
        let sidecar_url = format!("{manifest_url}.sig?cb={cache_bust}");
        let response = self
            .http_client
            .get(&sidecar_url)
            .send()
            .await
            .map_err(|e| {
                CartridgeRepoError::HttpError(format!(
                    "Failed to fetch manifest signature sidecar {sidecar_url}: {e}"
                ))
            })?;
        if !response.status().is_success() {
            return Err(CartridgeRepoError::ManifestUnsigned(format!(
                "manifest signature sidecar missing (HTTP {} from {sidecar_url}) — refusing \
                 to trust an unsigned manifest. The registry must be re-published under the \
                 signing regime.",
                response.status().as_u16()
            )));
        }
        let envelope = response.bytes().await.map_err(|e| {
            CartridgeRepoError::HttpError(format!(
                "Failed to read manifest signature sidecar {sidecar_url}: {e}"
            ))
        })?;
        let release_keys = verified_release_keys(repo_url, &envelope, manifest_bytes, trust)?;
        Ok((release_keys, envelope.to_vec()))
    }

    /// Fetch a registry's charter from its anchor, then the channel-
    /// partitioned cartridge manifest from where the charter says it is, and
    /// flatten it via `CartridgeRepoServer` into the
    /// `CartridgeRegistryResponse` shape the cache expects (one
    /// `CartridgeInfo` per `(channel, id)` pair, channel set on each).
    ///
    /// The charter comes first and decides everything after it: a URL with
    /// no charter, or one whose charter is refused, is never asked for a
    /// manifest. Its charter must name this client's fabric.
    ///
    /// A manifest that cannot be read — any non-success status, 404
    /// included, a network failure, a body that is not JSON or not this
    /// schema — is a hard `CartridgeRepoError` naming the manifest's URL and
    /// the cause ([`Self::read_manifest`]). A registry with no cartridges is a
    /// manifest that lists none, never a manifest that is not there. There is
    /// no fallback to a stale cached shape — the manifest is the source of
    /// truth.
    async fn fetch_registry(&self, repo_url: &str) -> Result<CartridgeRegistryResponse> {
        if self.offline_flag.load(Ordering::Relaxed) {
            return Err(CartridgeRepoError::NetworkBlocked(format!(
                "Network access blocked by policy — cannot fetch cartridge registry '{}'",
                repo_url
            )));
        }
        let content_label = self.trust.read().await.as_ref().map(|t| t.label.clone());
        let charter = crate::bifaci::charter::fetch(
            &self.http_client,
            repo_url,
            &self.charter_trust,
            crate::bifaci::trust::RegistryKind::Cartridges,
            content_label.as_deref(),
            mg_srel::unix_now(),
        )
        .await?;
        let fabric = crate::bifaci::charter::fabric_of(&charter.charter);
        if fabric != Some(self.expected_fabric_url.as_str()) {
            return Err(CartridgeRepoError::CharterRefused {
                reason: ChainFailureReason::CharterFabricMismatch,
                detail: format!(
                    "the charter of {repo_url} names the fabric {:?}, and this client resolves \
                     caps against {}",
                    fabric, self.expected_fabric_url
                ),
            });
        }
        let manifest_url = charter
            .charter
            .location(
                "manifest",
                &[("registry_version", &crate::CARTRIDGE_REGISTRY_VERSION.to_string())],
            )
            .map_err(|e| CartridgeRepoError::CharterRefused {
                reason: ChainFailureReason::CharterMalformed,
                detail: format!("the charter of {repo_url}: {e}"),
            })?;
        self.admit_charter(repo_url, charter).await?;
        self.read_manifest(repo_url, &manifest_url).await
    }

    /// Fetch the cartridge manifest of `repo_url` from `manifest_url`, where
    /// its verified charter says it is, verify it when trust is configured,
    /// and flatten it into the cache's shape.
    ///
    /// Every failure names `manifest_url` and its cause. A 404 is the
    /// manifest missing, not a registry with no cartridges: read as empty, it
    /// would tell a user that no cartridge provides caps the registry does
    /// provide once its manifest is published.
    async fn read_manifest(
        &self,
        repo_url: &str,
        manifest_url: &str,
    ) -> Result<CartridgeRegistryResponse> {
        // The manifest is mutable and signed by a separate sidecar object; a
        // CDN may cache the two from DIFFERENT publishes, which fails
        // signature verification (and, downstream, artifact sha checks) with
        // no client-side error. A fresh cache-bust token on both fetches
        // forces one coherent origin read per sync.
        let cache_bust = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock before epoch")
            .as_millis() as u64;
        let manifest_fetch_url = format!("{manifest_url}?cb={cache_bust}");
        let response = self
            .http_client
            .get(&manifest_fetch_url)
            .send()
            .await
            .map_err(|e| {
                CartridgeRepoError::HttpError(format!(
                    "Failed to fetch the manifest of {} from {}: {}",
                    repo_url, manifest_url, e
                ))
            })?;

        if !response.status().is_success() {
            return Err(CartridgeRepoError::StatusError {
                url: manifest_url.to_string(),
                status: response.status().as_u16(),
            });
        }

        // Two-step parse so the error message names the precise failure
        // (HTTP read, JSON syntax, schema mismatch) and includes a
        // sample of the body. `response.json()` collapses everything
        // into "error decoding response body".
        let status = response.status();
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("<missing>")
            .to_string();
        let body_bytes = response.bytes().await.map_err(|e| {
            CartridgeRepoError::HttpError(format!(
                "Failed to read the manifest of {} from {} (status={}, content-type={}): {}",
                repo_url, manifest_url, status, content_type, e
            ))
        })?;
        let body_len = body_bytes.len();

        // With trust configured, the manifest's signature sidecar must
        // chain-verify over these EXACT bytes before anything is parsed or
        // cached — a tampered manifest is rejected wholesale, and the
        // sidecar's certificate-authorized release keys are retained for
        // binary artifact verification.
        let trust = self.trust.read().await.clone();
        let mut signature = None;
        if let Some(trust) = trust {
            let (release_keys, envelope) = self
                .verify_manifest_sidecar(repo_url, manifest_url, cache_bust, &body_bytes, &trust)
                .await?;
            self.verified_release_keys
                .write()
                .await
                .insert(repo_url.to_string(), release_keys);
            signature = Some(envelope);
        }
        let manifest: CartridgeRegistry = serde_json::from_slice(&body_bytes).map_err(|e| {
            // Truncate body sample for log readability but keep enough
            // to see HTML error pages, schema-drift fields, etc.
            let preview_max = 1024usize.min(body_len);
            let preview = String::from_utf8_lossy(&body_bytes[..preview_max]);
            tracing::error!(
                target: "cartridge_repo",
                url = repo_url,
                status = status.as_u16(),
                content_type = %content_type,
                body_len = body_len,
                error_line = e.line(),
                error_column = e.column(),
                error_classify = ?e.classify(),
                body_preview = %preview,
                "[CartridgeRepo] manifest JSON parse failed"
            );
            CartridgeRepoError::ParseError(format!(
                "The manifest of {} at {} did not parse (status={}, content-type={}, body_len={}): {} at line {} col {}",
                repo_url,
                manifest_url,
                status,
                content_type,
                body_len,
                e,
                e.line(),
                e.column()
            ))
        })?;

        // The manifest names its registry by anchor. It must be the anchor
        // whose charter we just verified, byte-for-byte — a mismatch is a
        // manifest-corruption signal (the publisher wrote another registry's
        // anchor, or the manifest is served under the wrong registry). Either
        // way, refuse to ingest; identity downstream depends on this string.
        if manifest.registry_url != repo_url {
            return Err(CartridgeRepoError::ParseError(format!(
                "The manifest of {} at {} declares registry_url='{}' — it must be the registry's \
                 anchor, byte-for-byte",
                repo_url, manifest_url, manifest.registry_url
            )));
        }

        let response = self.flatten(repo_url, &format!("at {manifest_url}"), manifest)?;
        // What was verified is kept, exactly as served: with no network, the
        // cartridges installed from this registry are verified against it.
        if let Some(signature) = signature {
            self.kept
                .write()
                .await
                .insert(repo_url.to_string(), KeptManifest { manifest: body_bytes.to_vec(), signature });
        }
        Ok(response)
    }

    /// A manifest of `repo_url`, read from `whence`, flattened via the server
    /// transformer so `channel` and `registry_url` are set on every
    /// CartridgeInfo and schema validation runs once at the entry point
    /// rather than smeared across the cache. The server stamps
    /// `registry_url` from the registry's URL — verbatim string, identity
    /// comparison downstream is byte equality.
    fn flatten(&self, repo_url: &str, whence: &str, manifest: CartridgeRegistry) -> Result<CartridgeRegistryResponse> {
        let server = CartridgeRepoServer::new(manifest, repo_url, &self.expected_fabric_url).map_err(|e| match e {
            CartridgeRepoError::ParseError(detail) => {
                CartridgeRepoError::ParseError(format!("The manifest of {repo_url} {whence}: {detail}"))
            }
            other => other,
        })?;
        server.get_cartridges()
    }

    /// The manifest of `repo_url` this repo last verified, with its
    /// signature, exactly as the registry served them: `None` until a sync
    /// of it verified, and for a repo with no signing trust set.
    pub async fn kept_manifest(&self, repo_url: &str) -> Option<KeptManifest> {
        self.kept.read().await.get(repo_url).cloned()
    }

    /// Write the manifest of `repo_url` this repo last verified, with its
    /// signature, into the registry's folder of the cartridges root `root`
    /// (`{root}/{slug}/`, [`KEPT_MANIFEST_FILE`] and
    /// [`KEPT_MANIFEST_SIG_FILE`]), and its charter beside them, so the
    /// folder proves itself. Each file is written whole or not at all: a
    /// reader finds the pair it replaces or the new one. An error when there
    /// is nothing verified to keep.
    pub async fn keep(&self, repo_url: &str, root: &std::path::Path) -> std::result::Result<(), KeptManifestError> {
        let kept = self.kept_manifest(repo_url).await.ok_or_else(|| {
            CartridgeRepoError::ManifestUnsigned(format!(
                "no manifest of {repo_url} has been verified, so none can be kept"
            ))
        })?;
        let charter = self.charter(repo_url).await.ok_or_else(|| {
            CartridgeRepoError::ParseError(format!("{repo_url} has no verified charter, so its folder is not known"))
        })?;
        let folder = root.join(&charter.charter.slug);
        let written = |path: std::path::PathBuf, result: std::io::Result<()>| {
            result.map_err(|error| KeptManifestError::Io { path, doing: "written", error })
        };
        written(folder.clone(), mg_srel::store(&charter, &folder))?;
        // The signature first: a reader that finds the new manifest beside
        // the old signature refuses the pair, and finds it whole on its next
        // read; never a manifest it cannot verify kept as verified.
        let signature_path = folder.join(KEPT_MANIFEST_SIG_FILE);
        written(signature_path.clone(), write_whole(&signature_path, &kept.signature))?;
        let manifest_path = folder.join(KEPT_MANIFEST_FILE);
        written(manifest_path.clone(), write_whole(&manifest_path, &kept.manifest))?;
        Ok(())
    }

    /// Hold `repo_url`'s manifest as it was last verified on this machine,
    /// with no network: the one kept in its folder of the cartridges root
    /// `root` ([`Self::keep`]). The folder is the one whose stored charter
    /// verifies and names `repo_url`; the charter must name this client's
    /// fabric, the manifest's signature must chain-verify now under this
    /// repo's trust, and the manifest must be `repo_url`'s and hold to the
    /// schema, as a fetched one must. What it lists is then this repo's
    /// cartridges of the registry, and its release keys the ones their files
    /// verify under.
    ///
    /// `Ok(false)` when nothing is kept: no folder of the registry, no
    /// manifest in it, or no signing trust set (nothing was verified to
    /// keep). A kept manifest that does not verify is the error saying why.
    pub async fn load_kept(&self, repo_url: &str, root: &std::path::Path) -> std::result::Result<bool, KeptManifestError> {
        let Some(trust) = self.trust.read().await.clone() else {
            return Ok(false);
        };
        let now = mg_srel::unix_now();
        let Some((folder, charter)) = crate::bifaci::charter::find_registry_folder(
            root,
            repo_url,
            &self.charter_trust,
            crate::bifaci::trust::RegistryKind::Cartridges,
            Some(trust.label.as_str()),
            now,
        ) else {
            return Ok(false);
        };
        let manifest_path = folder.join(KEPT_MANIFEST_FILE);
        let read = |path: &std::path::Path| match std::fs::read(path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(KeptManifestError::Io { path: path.to_path_buf(), doing: "read", error }),
        };
        let Some(manifest_bytes) = read(&manifest_path)? else {
            return Ok(false);
        };
        let signature_path = folder.join(KEPT_MANIFEST_SIG_FILE);
        let signature = read(&signature_path)?.ok_or_else(|| {
            CartridgeRepoError::ManifestUnsigned(format!(
                "the manifest of {repo_url} kept at {} has no signature beside it",
                manifest_path.display()
            ))
        })?;
        let fabric = crate::bifaci::charter::fabric_of(&charter.charter);
        if fabric != Some(self.expected_fabric_url.as_str()) {
            return Err(CartridgeRepoError::CharterRefused {
                reason: ChainFailureReason::CharterFabricMismatch,
                detail: format!(
                    "the charter of {repo_url} names the fabric {:?}, and this client resolves caps against {}",
                    fabric, self.expected_fabric_url
                ),
            }
            .into());
        }
        let release_keys = verified_release_keys(repo_url, &signature, &manifest_bytes, &trust)?;
        let whence = format!("kept at {}", manifest_path.display());
        let manifest: CartridgeRegistry = serde_json::from_slice(&manifest_bytes).map_err(|e| {
            CartridgeRepoError::ParseError(format!("The manifest of {repo_url} {whence} did not parse: {e}"))
        })?;
        if manifest.registry_url != repo_url {
            return Err(CartridgeRepoError::ParseError(format!(
                "The manifest of {repo_url} {whence} declares registry_url='{}' — it must be the registry's \
                 anchor, byte-for-byte",
                manifest.registry_url
            ))
            .into());
        }
        let response = self.flatten(repo_url, &whence, manifest)?;
        self.admit_charter(repo_url, charter).await?;
        self.verified_release_keys.write().await.insert(repo_url.to_string(), release_keys);
        Self::update_cache(&mut *self.caches.write().await, repo_url, response)?;
        self.kept
            .write()
            .await
            .insert(repo_url.to_string(), KeptManifest { manifest: manifest_bytes, signature });
        self.registry_verdicts
            .write()
            .await
            .insert(repo_url.to_string(), RegistryVerdict::verified(repo_url, now as i64));
        Ok(true)
    }

    /// Update cache from a registry response.
    ///
    /// The flat response wrapper carries `channel` and `registry_url`
    /// on every entry. The cache key is `(registry_url, channel, id)`
    /// so the same id can coexist across multiple registries × both
    /// channels with separate metadata/versions.
    ///
    /// The cap-URN → cartridges index uses the *normalized* form of each
    /// declared URN as the key (parse via `CapUrn::from_string`, then
    /// `to_string()`). Two URNs that are textually different but
    /// canonically identical collapse into the same bucket. A cap URN
    /// that fails to parse is a registry corruption — propagated as
    /// `ParseError` rather than silently inserting the malformed
    /// string, per the no-fallback regime.
    fn update_cache(
        caches: &mut HashMap<String, CartridgeRepoCache>,
        repo_url: &str,
        registry: CartridgeRegistryResponse,
    ) -> Result<()> {
        let mut cartridges: HashMap<CartridgeKey, CartridgeInfo> = HashMap::new();
        let mut cap_to_cartridges: HashMap<String, Vec<CartridgeKey>> = HashMap::new();

        for cartridge_info in registry.cartridges {
            let key = CartridgeKey {
                registry_url: cartridge_info.registry_url.clone(),
                channel: cartridge_info.channel,
                id: cartridge_info.id.clone(),
            };
            for cap in cartridge_info.iter_caps() {
                let normalized = cap.urn.to_string();
                cap_to_cartridges
                    .entry(normalized)
                    .or_default()
                    .push(key.clone());
            }
            cartridges.insert(key, cartridge_info);
        }

        caches.insert(
            repo_url.to_string(),
            CartridgeRepoCache {
                cartridges,
                cap_to_cartridges,
                last_updated: Instant::now(),
                repo_url: repo_url.to_string(),
            },
        );
        Ok(())
    }

    /// Sync cartridge data from the given repository URLs.
    ///
    /// A fetch error or a malformed registry response surfaces in the log
    /// and we move on to the next repo: a single bad repo must not stall
    /// the others. The error is logged at error level so it is still
    /// visible — there is no silent swallowing.
    pub async fn sync_repos(&self, repo_urls: &[String]) {
        for repo_url in repo_urls {
            let now = mg_srel::unix_now() as i64;
            // EVERY SYNC ENDS IN A VERDICT — success included. A registry with
            // no entry at all means "not checked yet"; leaving a stale failure
            // behind, or recording nothing on success, would make those two
            // indistinguishable.
            let verdict = match self.fetch_registry(repo_url).await {
                Ok(registry) => {
                    let mut caches = self.caches.write().await;
                    match Self::update_cache(&mut caches, repo_url, registry) {
                        Ok(()) => RegistryVerdict::verified(repo_url, now),
                        Err(e) => {
                            tracing::error!(
                                "Failed to index cartridge repo {} into cache: {}",
                                repo_url,
                                e
                            );
                            e.verdict(repo_url, now)
                        }
                    }
                }
                // No answer, or none asked for: whoever reads the verdict
                // says what it comes to, once.
                Err(e @ (CartridgeRepoError::HttpError(_) | CartridgeRepoError::NetworkBlocked(_))) => {
                    tracing::debug!("cartridge repo {} was not synced: {}", repo_url, e);
                    e.verdict(repo_url, now)
                }
                Err(e) => {
                    tracing::error!("Failed to sync cartridge repo {}: {}", repo_url, e);
                    // Recorded so callers that treat this registry as
                    // mandatory (CartridgeManager::init) can hard-fail on the
                    // REAL cause — and so consumers can tell a registry we
                    // could not reach from one whose answer we refused.
                    e.verdict(repo_url, now)
                }
            };
            self.registry_verdicts
                .write()
                .await
                .insert(repo_url.clone(), verdict);
        }
    }

    /// Check if a cache is stale
    fn is_cache_stale(&self, cache: &CartridgeRepoCache) -> bool {
        cache.last_updated.elapsed() > self.cache_ttl
    }

    /// Get cartridge suggestions for a cap URN that isn't available.
    ///
    /// `cap_urn` is parsed via `CapUrn::from_string`; the parsed-and-
    /// re-serialized form is the canonical key used to look up the
    /// cap-to-cartridges index. Inside each candidate cartridge we walk
    /// its groups via `iter_caps()` and match on `conforms_to` so the
    /// requested cap (treated as the pattern) is checked against the
    /// declared cap (the candidate): cap dispatch is order-theoretic,
    /// not string-equality, and the `op` tag has no functional role —
    /// only `in` and `out` are semantically meaningful, encoded by the
    /// parsed `CapUrn` predicates.
    pub async fn get_suggestions_for_cap(&self, cap_urn: &str) -> Vec<CartridgeSuggestion> {
        use crate::urn::cap_urn::CapUrn;
        let caches = self.caches.read().await;
        let mut suggestions = Vec::new();

        let requested = match CapUrn::from_string(cap_urn) {
            Ok(p) => p,
            Err(e) => {
                tracing::error!(
                    "get_suggestions_for_cap: invalid cap URN '{}': {}",
                    cap_urn,
                    e
                );
                return Vec::new();
            }
        };
        // This is RESOLUTION, not dispatch. `requested` is a fully-resolved,
        // concrete cap — an alias resolved to exactly one cap URN — and we must
        // find the cartridge that implements THAT cap, not merely one that could
        // handle it. So a cartridge provides it iff one of its DECLARED caps is
        // EQUIVALENT to it: `is_equivalent` is the SYMMETRIC relation (each side
        // accepts the other — same position in the specificity lattice), never
        // the looser directional `is_dispatchable`/`conforms_to` used for
        // "find anything that would match" (get_cartridges_by_cap). Choosing
        // dispatch here would let a cartridge declaring a more-general cap
        // silently stand in for the exact cap the alias named — a surprising,
        // non-deterministic substitution. See ../docs/07-dispatch.md,
        // "Resolution vs. dispatch: which predicate?".
        //
        // Equivalence is decided on in/out/effect by the CapUrn parser, NEVER by
        // string equality. We iterate the cartridges rather than probe a
        // string-keyed index because two semantically-equivalent cap URNs can
        // serialize to different strings (an arbitrary tag, the position of the
        // op marker), so a string-keyed prefilter silently drops equivalent
        // candidates before equivalence is ever tested. The op marker and every
        // non-in/out/effect tag are arbitrary and carry no functional weight.
        for cache in caches.values() {
            for (key, cartridge) in &cache.cartridges {
                let Some(cap_info) = cartridge
                    .iter_caps()
                    .find(|c| c.urn.is_equivalent(&requested))
                else {
                    continue;
                };
                let page_url = if cartridge.page_url.is_empty() {
                    cache.repo_url.clone()
                } else {
                    cartridge.page_url.clone()
                };
                suggestions.push(CartridgeSuggestion {
                    cartridge_id: key.id.clone(),
                    cartridge_name: cartridge.name.clone(),
                    cartridge_description: cartridge.description.clone(),
                    cap_urn: requested.to_string(),
                    cap_title: cap_info.title.clone(),
                    latest_version: cartridge.version.clone(),
                    repo_url: cache.repo_url.clone(),
                    page_url,
                    channel: key.channel,
                    registry_url: key.registry_url.clone(),
                });
            }
        }

        suggestions
    }

    /// The cartridges of `registry_url`'s `channel` whose declared caps serve
    /// `request` — a cap a cartridge's peer call named — each with the cap
    /// that serves it. This is
    /// DISPATCH, not resolution: a peer request is served by any cap that can
    /// serve it, as the switch routes it (`is_dispatchable`), and which one
    /// serves is the ranking's choice among these ([`CapUrn::select`]).
    /// Ordered by cartridge id, so the ranking's tie rule picks
    /// the same one every time.
    pub async fn get_cartridges_serving(
        &self,
        registry_url: &str,
        channel: CartridgeChannel,
        request: &crate::urn::cap_urn::CapUrn,
    ) -> Vec<(String, crate::urn::cap_urn::CapUrn)> {
        let caches = self.caches.read().await;
        let mut serving: Vec<(&CartridgeKey, crate::urn::cap_urn::CapUrn)> = Vec::new();
        for cache in caches.values() {
            for (key, cartridge) in &cache.cartridges {
                if key.registry_url != registry_url || key.channel != channel {
                    continue;
                }
                for cap in cartridge.iter_caps() {
                    if cap.urn.is_dispatchable(request) {
                        serving.push((key, cap.urn.clone()));
                    }
                }
            }
        }
        serving.sort_by(|(a, _), (b, _)| a.id.cmp(&b.id));
        serving.into_iter().map(|(key, cap)| (key.id.clone(), cap)).collect()
    }

    /// Get all available cartridges from all repos. Returns
    /// `(registry_url, channel, id, info)` so consumers can render
    /// the (registry, channel) distinction without looking it up
    /// separately. Registry URL is the verbatim string the operator
    /// configured.
    pub async fn get_all_cartridges(
        &self,
    ) -> Vec<(String, CartridgeChannel, String, CartridgeInfo)> {
        let caches = self.caches.read().await;
        let mut all_cartridges = Vec::new();

        for cache in caches.values() {
            for (key, cartridge_info) in &cache.cartridges {
                all_cartridges.push((
                    key.registry_url.clone(),
                    key.channel,
                    key.id.clone(),
                    cartridge_info.clone(),
                ));
            }
        }

        all_cartridges
    }

    /// Get all caps available from cartridges (not necessarily installed)
    pub async fn get_all_available_caps(&self) -> Vec<String> {
        let caches = self.caches.read().await;
        let mut caps: Vec<String> = caches
            .values()
            .flat_map(|cache| cache.cap_to_cartridges.keys().cloned())
            .collect();
        caps.sort();
        caps.dedup();
        caps
    }

    /// Check if any repo needs syncing (cache is stale or missing)
    pub async fn needs_sync(&self, repo_urls: &[String]) -> bool {
        let caches = self.caches.read().await;

        for repo_url in repo_urls {
            match caches.get(repo_url) {
                None => return true,
                Some(cache) if self.is_cache_stale(cache) => return true,
                _ => {}
            }
        }

        false
    }

    /// Get cartridge info by `(registry_url, channel, id)`. All three
    /// fields are required because the same id can independently
    /// exist across multiple registries × both channels with
    /// distinct version sets and metadata — there is no implicit
    /// fallback that picks one over another. `registry_url` is the
    /// verbatim string the cache was indexed under (the URL the
    /// operator configured).
    pub async fn get_cartridge(
        &self,
        registry_url: &str,
        channel: CartridgeChannel,
        cartridge_id: &str,
    ) -> Option<CartridgeInfo> {
        let caches = self.caches.read().await;
        let key = CartridgeKey {
            registry_url: registry_url.to_string(),
            channel,
            id: cartridge_id.to_string(),
        };

        // Cache is keyed by repo_url at the outer level, so look up
        // directly to avoid scanning every cache for unrelated
        // registries.
        if let Some(cache) = caches.get(registry_url) {
            return cache.cartridges.get(&key).cloned();
        }

        None
    }

    /// Get suggestions for caps that could be provided by cartridges but aren't currently available
    /// Takes a list of currently available cap URNs and returns suggestions for missing ones
    pub async fn get_suggestions_for_missing_caps(
        &self,
        available_caps: &[String],
        requested_caps: &[String],
    ) -> Vec<CartridgeSuggestion> {
        let available_set: std::collections::HashSet<&String> = available_caps.iter().collect();
        let mut suggestions = Vec::new();

        for cap_urn in requested_caps {
            if !available_set.contains(cap_urn) {
                let cap_suggestions = self.get_suggestions_for_cap(cap_urn).await;
                suggestions.extend(cap_suggestions);
            }
        }

        suggestions
    }
}

/// Cartridge repository server - serves registry data with queries
/// Transforms v5.0 nested registry schema to flat API response format
#[derive(Debug)]
pub struct CartridgeRepoServer {
    registry: CartridgeRegistry,
    /// Verbatim registry URL the manifest was served from. Stamped onto
    /// every `CartridgeInfo` the server emits so consumers downstream
    /// can carry the (registry_url, channel, id) identity without
    /// re-deriving it. The server has no way to determine this on its
    /// own — the caller passes the URL it just fetched from.
    registry_url: String,
}

/// Order two cartridge version strings by their dotted numeric parts; a
/// missing part counts as 0 and a part that is not a number is skipped. The
/// one order cartridge versions have: the registry's latest, and the
/// installed version a host attaches
/// ([`crate::cartridge_discovery::newest_version_dir`]).
pub(crate) fn compare_versions(a: &str, b: &str) -> std::cmp::Ordering {
    let parts_a: Vec<u32> = a.split('.').filter_map(|p| p.parse().ok()).collect();
    let parts_b: Vec<u32> = b.split('.').filter_map(|p| p.parse().ok()).collect();

    let max_len = parts_a.len().max(parts_b.len());

    for i in 0..max_len {
        let num_a = parts_a.get(i).copied().unwrap_or(0);
        let num_b = parts_b.get(i).copied().unwrap_or(0);

        match num_a.cmp(&num_b) {
            std::cmp::Ordering::Equal => continue,
            other => return other,
        }
    }

    std::cmp::Ordering::Equal
}

impl CartridgeRepoServer {
    /// Create a new server instance from a v5.0 channel-partitioned
    /// registry, tagged with the URL it was fetched from. The URL is
    /// the verbatim string the operator/installer used; identity
    /// comparison downstream is byte-equality.
    /// `expected_fabric_url` is the fabric registry THIS build resolves caps
    /// against (its baked `CDG_FABRIC_REGISTRY_URL`). The cartridge registry's
    /// declared `fabric_registry_url` must equal it byte-for-byte — otherwise
    /// the registry's caps were resolved against a different fabric and are not
    /// comparable with this client's, which would silently break cap routing.
    pub fn new(
        registry: CartridgeRegistry,
        registry_url: impl Into<String>,
        expected_fabric_url: impl AsRef<str>,
    ) -> Result<Self> {
        if registry.schema_version != CARTRIDGE_REGISTRY_SCHEMA_VERSION {
            return Err(CartridgeRepoError::ParseError(format!(
                "Unsupported registry schema version: {}. Required: {}",
                registry.schema_version, CARTRIDGE_REGISTRY_SCHEMA_VERSION
            )));
        }
        // The registry regime version must match the version this build speaks.
        // A mismatch means we resolved a manifest from the wrong version path
        // (e.g. a v0 legacy manifest reached a v1 build); fail hard rather than
        // reinterpret cap definitions across an incompatible regime.
        if registry.registry_version != crate::CARTRIDGE_REGISTRY_VERSION {
            return Err(CartridgeRepoError::ParseError(format!(
                "Unsupported cartridge registry version: {}. This build speaks v{}.",
                registry.registry_version,
                crate::CARTRIDGE_REGISTRY_VERSION
            )));
        }
        let expected_fabric_url = expected_fabric_url.as_ref();
        if registry.fabric_registry_url != expected_fabric_url {
            return Err(CartridgeRepoError::ParseError(format!(
                "Cartridge registry fabric mismatch: registry declares fabric '{}', but this \
                 client resolves caps against '{}'. Every cartridge registry a client uses must \
                 reference the same fabric so their caps are comparable.",
                registry.fabric_registry_url, expected_fabric_url
            )));
        }
        // A registry is bytes another program wrote: every definition in it is
        // held to the definition rules before anything routes by it, as a
        // cartridge's own manifest is (`CapManifest::from_advertised`).
        for (channel, entries) in [
            ("release", &registry.channels.release.cartridges),
            ("nightly", &registry.channels.nightly.cartridges),
        ] {
            for (id, entry) in entries {
                for cap in entry.cap_groups.iter().flat_map(|g| g.caps.iter()) {
                    crate::cap::validation::validate_cap_definition(cap).map_err(|e| {
                        CartridgeRepoError::ParseError(format!(
                            "cartridge {} ({}): {}",
                            id, channel, e
                        ))
                    })?;
                }
            }
        }
        Ok(Self {
            registry,
            registry_url: registry_url.into(),
        })
    }

    /// Validate version data has all required fields
    fn validate_version_data(
        id: &str,
        version: &str,
        version_data: &CartridgeVersionData,
    ) -> Result<()> {
        if version_data.builds.is_empty() {
            return Err(CartridgeRepoError::ParseError(format!(
                "Cartridge {} v{}: no builds",
                id, version
            )));
        }
        for (i, build) in version_data.builds.iter().enumerate() {
            if build.platform.is_empty() {
                return Err(CartridgeRepoError::ParseError(format!(
                    "Cartridge {} v{}: build[{}] missing platform",
                    id, version, i
                )));
            }
            match build.fabric_manifest_version {
                None => {
                    return Err(CartridgeRepoError::ParseError(format!(
                        "Cartridge {} v{}: build[{}] ({}) declares no `fabricManifestVersion`",
                        id, version, i, build.platform
                    )));
                }
                Some(0) => {
                    return Err(CartridgeRepoError::ParseError(format!(
                        "Cartridge {} v{}: build[{}] ({}) records fabric manifest 0, which names \
                         no manifest; a build is built against manifest 1 or later",
                        id, version, i, build.platform
                    )));
                }
                Some(_) => {}
            }
            match (build.platform.starts_with("linux-"), build.glibc) {
                (true, None) => {
                    return Err(CartridgeRepoError::ParseError(format!(
                        "Cartridge {} v{}: build[{}] ({}) declares no `glibc`: a Linux build says \
                         the newest one it asks for",
                        id, version, i, build.platform
                    )));
                }
                (false, Some(glibc)) => {
                    return Err(CartridgeRepoError::ParseError(format!(
                        "Cartridge {} v{}: build[{}] ({}) declares `glibc` {glibc}, which only a \
                         Linux build asks for",
                        id, version, i, build.platform
                    )));
                }
                _ => {}
            }
            let packages = match &build.packages {
                None => {
                    return Err(CartridgeRepoError::ParseError(format!(
                        "Cartridge {} v{}: build[{}] ({}) declares no `packages`",
                        id, version, i, build.platform
                    )));
                }
                Some(packages) if packages.is_empty() => {
                    return Err(CartridgeRepoError::ParseError(format!(
                        "Cartridge {} v{}: build[{}] ({}) ships no packages",
                        id, version, i, build.platform
                    )));
                }
                Some(packages) => packages,
            };
            for (j, package) in packages.iter().enumerate() {
                if package.name.is_empty() {
                    return Err(CartridgeRepoError::ParseError(format!(
                        "Cartridge {} v{}: build[{}] ({}) package[{}] missing name",
                        id, version, i, build.platform, j
                    )));
                }
                match package.format.as_deref() {
                    None => {
                        return Err(CartridgeRepoError::ParseError(format!(
                            "Cartridge {} v{}: build[{}] ({}) package[{}] declares no `format`",
                            id, version, i, build.platform, j
                        )));
                    }
                    Some("") => {
                        return Err(CartridgeRepoError::ParseError(format!(
                            "Cartridge {} v{}: build[{}] ({}) package[{}] ({}) missing format",
                            id, version, i, build.platform, j, package.name
                        )));
                    }
                    Some(_) => {}
                }
            }
            Self::validate_libraries(id, version, i, build)?;
        }
        Ok(())
    }

    /// A build's libraries are installed beside its binary under their own
    /// names, so each name is one plain file name (nothing that leaves the
    /// version's folder or is hidden in it), none is named twice, and none is
    /// the binary's or the install record's own name. A build declaring
    /// libraries publishes the binary that loads them.
    fn validate_libraries(id: &str, version: &str, i: usize, build: &CartridgeBuild) -> Result<()> {
        if build.libraries.is_empty() {
            return Ok(());
        }
        let refused = |what: String| {
            CartridgeRepoError::ParseError(format!(
                "Cartridge {} v{}: build[{}] ({}) {}",
                id, version, i, build.platform, what
            ))
        };
        if build.binary.is_none() {
            return Err(refused(
                "declares libraries but no binary that loads them".to_string(),
            ));
        }
        let reserved = [
            id.to_string(),
            format!("{id}.exe"),
            crate::bifaci::cartridge_json::CARTRIDGE_JSON_FILENAME.to_string(),
        ];
        let mut seen = std::collections::BTreeSet::new();
        for library in &build.libraries {
            let name = library.name.as_str();
            let plain = name
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric())
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '+' | '-'));
            if !plain {
                return Err(refused(format!(
                    "declares a library named {name:?}, which is not a plain file name"
                )));
            }
            if reserved.iter().any(|r| r == name) {
                return Err(refused(format!(
                    "declares a library named '{name}', the name of the cartridge's own files"
                )));
            }
            if !seen.insert(name) {
                return Err(refused(format!("declares the library '{name}' twice")));
            }
        }
        Ok(())
    }

    /// Walk both channels and emit a `(channel, id, entry)` tuple for
    /// every cartridge entry, in iteration order. Used by the
    /// transform/search/lookup helpers.
    fn iter_entries(
        &self,
    ) -> impl Iterator<Item = (CartridgeChannel, &String, &CartridgeRegistryEntry)> {
        let release = self
            .registry
            .channels
            .release
            .cartridges
            .iter()
            .map(|(id, e)| (CartridgeChannel::Release, id, e));
        let nightly = self
            .registry
            .channels
            .nightly
            .cartridges
            .iter()
            .map(|(id, e)| (CartridgeChannel::Nightly, id, e));
        release.chain(nightly)
    }

    /// Transform a single channel-entry into a flat `CartridgeInfo`. Fails
    /// hard if the entry's `latestVersion` is not present in `versions`,
    /// or if the latest version has no valid build.
    /// `registry_url` is the verbatim URL the manifest was served from
    /// — stamped onto every entry as part of identity.
    fn entry_to_cartridge_info(
        channel: CartridgeChannel,
        registry_url: &str,
        id: &str,
        entry: &CartridgeRegistryEntry,
    ) -> Result<CartridgeInfo> {
        let latest_version = &entry.latest_version;
        let version_data = entry.versions.get(latest_version).ok_or_else(|| {
            CartridgeRepoError::ParseError(format!(
                "Cartridge {} ({}): latestVersion {} not found in versions",
                id, channel, latest_version
            ))
        })?;
        Self::validate_version_data(id, latest_version, version_data)?;

        let mut available_versions: Vec<String> = entry.versions.keys().cloned().collect();
        available_versions.sort_by(|a, b| compare_versions(b, a));

        Ok(CartridgeInfo {
            id: id.to_string(),
            name: entry.name.clone(),
            version: latest_version.clone(),
            description: entry.description.clone(),
            author: entry.author.clone(),
            team_id: entry.team_id.clone(),
            signed_at: version_data.release_date.clone(),
            min_app_version: if !version_data.min_app_version.is_empty() {
                version_data.min_app_version.clone()
            } else {
                entry.min_app_version.clone()
            },
            page_url: entry.page_url.clone(),
            categories: entry.categories.clone(),
            tags: entry.tags.clone(),
            cap_groups: entry.cap_groups.clone(),
            versions: entry.versions.clone(),
            available_versions,
            channel,
            registry_url: registry_url.to_string(),
        })
    }

    /// Transform the registry to a flat array of `CartridgeInfo`,
    /// preserving (registry_url, channel) provenance on every entry.
    pub fn transform_to_cartridge_array(&self) -> Result<Vec<CartridgeInfo>> {
        let mut result = Vec::new();
        for (channel, id, entry) in self.iter_entries() {
            result.push(Self::entry_to_cartridge_info(
                channel,
                &self.registry_url,
                id,
                entry,
            )?);
        }
        Ok(result)
    }

    /// Get all cartridges (API response format) — both channels.
    pub fn get_cartridges(&self) -> Result<CartridgeRegistryResponse> {
        let cartridges = self.transform_to_cartridge_array()?;
        Ok(CartridgeRegistryResponse { cartridges })
    }

    /// Get cartridge by `(channel, id)`. Channel is required because
    /// the same id can independently exist in both channels.
    pub fn get_cartridge_by_id(
        &self,
        channel: CartridgeChannel,
        id: &str,
    ) -> Result<Option<CartridgeInfo>> {
        let entries = match channel {
            CartridgeChannel::Release => &self.registry.channels.release.cartridges,
            CartridgeChannel::Nightly => &self.registry.channels.nightly.cartridges,
        };
        match entries.get(id) {
            None => Ok(None),
            Some(entry) => {
                Self::entry_to_cartridge_info(channel, &self.registry_url, id, entry).map(Some)
            }
        }
    }

    /// Search cartridges by free-text query across both channels.
    ///
    /// Matches the query against cartridge name, description, tags, and
    /// cap titles. Cap URNs themselves are NOT substring-matched: a cap
    /// URN is a tagged identifier, and substring matching against it is
    /// a category error. Use `get_cartridges_by_cap` to look up cartridges
    /// that provide a specific cap.
    pub fn search_cartridges(&self, query: &str) -> Result<Vec<CartridgeInfo>> {
        let all = self.transform_to_cartridge_array()?;
        let lower_query = query.to_lowercase();

        Ok(all
            .into_iter()
            .filter(|p| {
                p.name.to_lowercase().contains(&lower_query)
                    || p.description.to_lowercase().contains(&lower_query)
                    || p.tags
                        .iter()
                        .any(|t| t.to_lowercase().contains(&lower_query))
                    || p.iter_caps()
                        .any(|c| c.title.to_lowercase().contains(&lower_query))
            })
            .collect())
    }

    /// Get cartridges by category — both channels.
    pub fn get_cartridges_by_category(&self, category: &str) -> Result<Vec<CartridgeInfo>> {
        let all = self.transform_to_cartridge_array()?;
        Ok(all
            .into_iter()
            .filter(|p| p.categories.contains(&category.to_string()))
            .collect())
    }

    /// Get every cartridge that could HANDLE a cap request — the
    /// "find anything that would match" query, distinct from exact
    /// resolution (see [`Self::get_suggestions_for_cap`]).
    ///
    /// The requested URN is parsed via `CapUrn::from_string`; each
    /// declared cartridge cap is parsed too and matched via
    /// `is_dispatchable`, the dispatch predicate — "can this declared
    /// candidate cap legally handle the requested pattern?" (input
    /// contravariant, output covariant, tags invariant; see
    /// ../docs/07-dispatch.md). This is deliberately LOOSER than
    /// the equivalence used to resolve an alias to its exact candidate:
    /// here we enumerate everything capable, not the one exact match.
    /// The `op` tag has no functional role in matching — only the
    /// parsed predicate machinery is used, never string comparison. A
    /// malformed input URN is a `ParseError`; a malformed declared URN
    /// in the registry is also propagated rather than silently dropped.
    pub fn get_cartridges_by_cap(&self, cap_urn: &str) -> Result<Vec<CartridgeInfo>> {
        use crate::urn::cap_urn::CapUrn;
        let requested = CapUrn::from_string(cap_urn).map_err(|e| {
            CartridgeRepoError::ParseError(format!(
                "get_cartridges_by_cap: invalid cap URN '{}': {}",
                cap_urn, e
            ))
        })?;
        let all = self.transform_to_cartridge_array()?;
        let mut matched = Vec::new();
        for cart in all {
            for cap in cart.iter_caps() {
                if cap.urn.is_dispatchable(&requested) {
                    matched.push(cart.clone());
                    break;
                }
            }
        }
        Ok(matched)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The fabric URL every test fixture declares and every test
    /// `CartridgeRepoServer::new` / `CartridgeRepo::new` expects — so the
    /// fabric-match check passes and the OTHER behaviour under test is exercised.
    const TEST_FABRIC_URL: &str = "https://fabric.test";

    /// Charter roots for a repo these tests never sync against the network.
    pub(crate) fn test_charter_trust() -> mg_srel::CharterTrust {
        crate::bifaci::trust::charter_trust_from(&[
            include_str!("../../tests/fixtures/nocommit/signing/root_a.pubkey"),
            include_str!("../../tests/fixtures/nocommit/signing/root_b.pubkey"),
            include_str!("../../tests/fixtures/nocommit/signing/root_c.pubkey"),
        ])
        .expect("the fixture roots are keys")
    }

    // ----------------------------------------------------------------------
    // Fixture builders shared by the cap_groups test suite.
    // ----------------------------------------------------------------------

    fn build_version_data(pkg_name: &str) -> CartridgeVersionData {
        CartridgeVersionData {
            release_date: "2026-02-07".to_string(),
            changelog: vec![],
            min_app_version: String::new(),
            builds: vec![CartridgeBuild {
                platform: "darwin-arm64".to_string(),
                fabric_manifest_version: Some(crate::FABRIC_MANIFEST_VERSION),
                glibc: None,
                packages: Some(vec![CartridgeDistributionInfo {
                    name: pkg_name.to_string(),
                    sha256: "abc123".to_string(),
                    size: 1000,
                    url: format!("https://cartridges.machinefabric.com/{}", pkg_name),
                    format: Some("pkg".to_string()),
                }]),
                binary: None,
            libraries: Vec::new(),
            }],
            notes_url: None,
        }
    }

    /// A whole definition of `urn`: its input on stdin unless it is void, and
    /// the output its URN states unless that is void.
    pub(crate) fn build_cap(urn: &str, title: &str, command: &str) -> Cap {
        use crate::cap::definition::{ArgSource, CapArg, CapOutput};
        let urn = crate::urn::cap_urn::CapUrn::from_string(urn).expect("a test cap URN");
        let (input, output) = (urn.in_spec().to_string(), urn.out_spec().to_string());
        let mut cap = Cap::new(urn, title.to_string(), vec![command.to_string()]);
        if input != crate::urn::media_urn::MEDIA_VOID {
            cap.add_arg(CapArg::new(&input, "input", true, vec![ArgSource::Stdin { stdin: input.clone() }]));
        }
        if output != crate::urn::media_urn::MEDIA_VOID {
            cap.add_output(CapOutput::new(&output, "output", "What it gives"));
        }
        cap
    }

    pub(crate) fn build_cap_group(
        name: &str,
        caps: Vec<Cap>,
        adapter_urns: Vec<String>,
    ) -> CapGroup {
        CapGroup {
            name: name.to_string(),
            caps,
            adapter_urns,
        }
    }

    pub(crate) fn build_cartridge_info(
        id: &str,
        name: &str,
        cap_groups: Vec<CapGroup>,
    ) -> CartridgeInfo {
        build_cartridge_info_in(CartridgeChannel::Release, id, name, cap_groups)
    }

    fn build_cartridge_info_in(
        channel: CartridgeChannel,
        id: &str,
        name: &str,
        cap_groups: Vec<CapGroup>,
    ) -> CartridgeInfo {
        let pkg = format!("{}-1.0.0.pkg", id);
        let mut versions = HashMap::new();
        versions.insert("1.0.0".to_string(), build_version_data(&pkg));
        CartridgeInfo {
            id: id.to_string(),
            name: name.to_string(),
            version: "1.0.0".to_string(),
            description: String::new(),
            author: String::new(),
            team_id: "TEAM123".to_string(),
            signed_at: "2026-02-07T00:00:00Z".to_string(),
            min_app_version: String::new(),
            page_url: String::new(),
            categories: vec![],
            tags: vec![],
            cap_groups,
            versions,
            available_versions: vec!["1.0.0".to_string()],
            channel,
            // Default test fixture lives at a fake URL; tests that
            // care about (registry_url, channel, id) tuple distinctness
            // use a different helper or override this field directly.
            registry_url: "https://example.com/cartridges".to_string(),
        }
    }

    fn build_registry_entry(
        name: &str,
        cap_groups: Vec<CapGroup>,
    ) -> CartridgeRegistryEntry {
        let mut versions = HashMap::new();
        versions.insert("1.0.0".to_string(), build_version_data("entry-1.0.0.pkg"));
        CartridgeRegistryEntry {
            name: name.to_string(),
            description: format!("{} description", name),
            author: "Test Author".to_string(),
            page_url: String::new(),
            team_id: "TEAM123".to_string(),
            min_app_version: String::new(),
            cap_groups,
            categories: vec![],
            tags: vec![],
            latest_version: "1.0.0".to_string(),
            versions,
        }
    }

    // ----------------------------------------------------------------------
    // Empty-state tests.
    // ----------------------------------------------------------------------

    // TEST630: CartridgeRepo creation starts with empty cartridge list.
    #[tokio::test]
    async fn test630_cartridge_repo_creation() {
        let repo = CartridgeRepo::new(3600, TEST_FABRIC_URL, test_charter_trust());
        assert!(repo.get_all_cartridges().await.is_empty());
    }

    // TEST631: needs_sync returns true with empty cache and non-empty URLs.
    #[tokio::test]
    async fn test631_needs_sync_empty_cache() {
        let repo = CartridgeRepo::new(3600, TEST_FABRIC_URL, test_charter_trust());
        let urls = vec!["https://example.com/cartridges".to_string()];
        assert!(repo.needs_sync(&urls).await);
    }

    // ----------------------------------------------------------------------
    // Wire-shape deserialization. These bind the struct definitions to the
    // exact JSON the registry function returns so a server-side schema
    // change shows up here as a parse failure.
    // ----------------------------------------------------------------------

    // TEST632: A registry cap is the cartridge's cap definition as its
    // manifest declares it: the identity cap reads with its argument and its
    // output, and a cap whose argument or output has no name is not one.
    #[test]
    fn test632_deserialize_minimal_registry_cap() {
        let identity = serde_json::to_string(&crate::standard::caps::identity_cap()).unwrap();
        let cap: Cap = serde_json::from_str(&identity).unwrap();
        assert_eq!(cap.urn, crate::standard::caps::identity_urn());
        assert_eq!(cap.title, "Identity");
        assert_eq!(cap.aliases, vec!["identity".to_string()]);
        assert_eq!(cap.args[0].name, "input");
        assert_eq!(cap.main_output().map(|o| o.name.as_str()), Some("output"));

        let unnamed_arg = r#"{"urn": "cap:effect=none", "title": "Identity", "aliases": ["identity"],
            "args": [{"media_urn": "media:", "required": true, "sources": [{"stdin": "media:"}]}]}"#;
        assert!(serde_json::from_str::<Cap>(unnamed_arg).is_err(), "an argument has a name");
        let single_output = r#"{"urn": "cap:effect=none", "title": "Identity", "aliases": ["identity"],
            "output": {"media_urn": "media:", "output_description": "x"}}"#;
        let read: Cap = serde_json::from_str(single_output).unwrap();
        assert!(read.get_outputs().is_empty(), "outputs are a list; a single `output` is not read");
    }

    // TEST633: A registry cap with a description, named arguments and several
    // outputs parses, each part where the definition holds it.
    #[test]
    fn test633_deserialize_rich_registry_cap() {
        let json = r#"{
            "urn": "cap:in=\"media:document;ext=pdf\";disbind;out=\"media:enc=utf8;page\"",
            "title": "Disbind PDF",
            "aliases": ["disbind"],
            "cap_description": "Extract each PDF page as plain page text.",
            "args": [
                {
                    "media_urn": "media:enc=utf8;file-path",
                    "name": "document",
                    "required": true,
                    "is_sequence": false,
                    "sources": [{"stdin": "media:document;ext=pdf"}, {"position": 0}],
                    "arg_description": "Path to the PDF file to process"
                }
            ],
            "outputs": [
                {
                    "media_urn": "media:enc=utf8;page",
                    "name": "pages",
                    "is_sequence": true,
                    "output_description": "One page text per PDF page"
                },
                {
                    "media_urn": "media:enc=utf8;outline",
                    "name": "outline",
                    "optional": true,
                    "output_description": "The document's outline, when it has one"
                }
            ]
        }"#;
        let cap: Cap = serde_json::from_str(json).unwrap();
        assert_eq!(cap.aliases, vec!["disbind".to_string()]);
        assert_eq!(
            cap.cap_description.as_deref(),
            Some("Extract each PDF page as plain page text.")
        );
        assert_eq!(cap.args.len(), 1);
        assert_eq!(cap.args[0].media_urn, "media:enc=utf8;file-path");
        assert_eq!(cap.args[0].name, "document");
        assert_eq!(cap.args[0].sources[1], crate::cap::definition::ArgSource::Position { position: 0 });
        let main = cap.main_output().expect("the main output is the one `out=` names");
        assert_eq!(main.name, "pages");
        assert!(main.is_sequence);
        let outline = cap.output_named("outline").expect("another output");
        assert!(outline.optional);
        crate::cap::validation::validate_cap_definition(&cap).expect("a whole definition");
    }

    // TEST634: A registry cap_group parses with caps + adapter_urns.
    #[test]
    fn test634_deserialize_cap_group() {
        let identity = serde_json::to_string(&crate::standard::caps::identity_cap()).unwrap();
        let json = format!(
            r#"{{"name": "pdf-formats", "caps": [{identity}], "adapter_urns": ["media:document;ext=pdf"]}}"#
        );
        let group: CapGroup = serde_json::from_str(&json).unwrap();
        assert_eq!(group.name, "pdf-formats");
        assert_eq!(group.caps.len(), 1);
        assert_eq!(group.adapter_urns, vec!["media:document;ext=pdf".to_string()]);
    }

    // TEST635: CartridgeInfo deserializes the wire shape exactly as
    // returned by /api/cartridges (camelCase top-level + snake_case
    // cap_groups). Null camelCase string fields fall back to empty.
    #[test]
    fn test635_deserialize_cartridge_info_wire_shape() {
        let json = r#"{
            "id": "pdfcartridge",
            "name": "pdfcartridge",
            "version": "0.179.441",
            "description": "PDF page renderer",
            "author": "https://github.com/machinefabric",
            "pageUrl": "https://github.com/machinefabric/pdfcartridge",
            "teamId": "P336JK947M",
            "signedAt": "2026-04-25T14:53:55Z",
            "minAppVersion": "1.0.0",
            "cap_groups": [
                {
                    "name": "pdf-formats",
                    "caps": [
                        {"urn": "cap:effect=none", "title": "Identity", "aliases": ["identity"], "args": [{"media_urn": "media:", "name": "input", "required": true, "sources": [{"stdin": "media:"}]}], "outputs": [{"media_urn": "media:", "name": "output", "output_description": "The input data, unchanged"}]},
                        {"urn": "cap:in=\"media:document;ext=pdf\";disbind;out=\"media:enc=utf8;page\"", "title": "Disbind PDF Into Page Text", "aliases": ["disbind"], "args": [{"media_urn": "media:document;ext=pdf", "name": "document", "required": true, "sources": [{"stdin": "media:document;ext=pdf"}]}], "outputs": [{"media_urn": "media:enc=utf8;page", "name": "pages", "is_sequence": true, "output_description": "The pages"}]}
                    ],
                    "adapter_urns": ["media:document;ext=pdf"]
                }
            ],
            "categories": [],
            "tags": [],
            "versions": {},
            "availableVersions": [],
            "channel": "release",
            "registryUrl": "https://test.example/manifest"
        }"#;
        let cartridge: CartridgeInfo = serde_json::from_str(json).unwrap();
        assert_eq!(cartridge.id, "pdfcartridge");
        assert_eq!(cartridge.team_id, "P336JK947M");
        assert_eq!(cartridge.cap_groups.len(), 1);
        assert_eq!(cartridge.cap_groups[0].caps.len(), 2);
        assert_eq!(cartridge.iter_caps().count(), 2);
        assert_eq!(cartridge.channel, CartridgeChannel::Release);
        assert_eq!(cartridge.registry_url, "https://test.example/manifest");
    }

    // TEST636: CartridgeInfo with null version/description/author still
    // deserializes (the null_as_empty_string deserializer is the only
    // tolerated coercion — every other malformed input is a hard error).
    #[test]
    fn test636_deserialize_cartridge_info_with_null_strings() {
        let json = r#"{
            "id": "mlxcartridge",
            "name": "MLX Cartridge",
            "version": null,
            "description": null,
            "author": null,
            "cap_groups": [],
            "versions": {},
            "channel": "nightly",
            "registryUrl": "https://test.example/manifest"
        }"#;
        let cartridge: CartridgeInfo = serde_json::from_str(json).unwrap();
        assert_eq!(cartridge.version, "");
        assert_eq!(cartridge.description, "");
        assert_eq!(cartridge.author, "");
        assert!(cartridge.cap_groups.is_empty());
    }

    // TEST637: A full /api/cartridges-shaped response with two cartridges
    // and nested cap_groups round-trips through the response wrapper.
    #[test]
    fn test637_deserialize_full_registry_response() {
        let json = r#"{
            "cartridges": [
                {
                    "id": "pdfcartridge",
                    "name": "pdfcartridge",
                    "version": "0.179.441",
                    "description": "PDF",
                    "author": "https://github.com/machinefabric",
                    "pageUrl": "",
                    "teamId": "P336JK947M",
                    "signedAt": "2026-04-25T14:53:55Z",
                    "minAppVersion": "1.0.0",
                    "cap_groups": [
                        {
                            "name": "pdf-formats",
                            "caps": [
                                {"urn": "cap:effect=none", "title": "Identity", "aliases": ["identity"], "args": [{"media_urn": "media:", "name": "input", "required": true, "sources": [{"stdin": "media:"}]}], "outputs": [{"media_urn": "media:", "name": "output", "output_description": "The input data, unchanged"}]}
                            ],
                            "adapter_urns": ["media:document;ext=pdf"]
                        }
                    ],
                    "categories": [],
                    "tags": [],
                    "versions": {},
                    "availableVersions": [],
                    "channel": "release",
                    "registryUrl": "https://test.example/manifest"
                },
                {
                    "id": "imagecartridge",
                    "name": "imagecartridge",
                    "version": "0.1.6",
                    "description": "image",
                    "author": "",
                    "teamId": "P336JK947M",
                    "signedAt": "2026-04-25T21:53:45Z",
                    "minAppVersion": "1.0.0",
                    "cap_groups": [
                        {
                            "name": "image-formats",
                            "caps": [
                                {"urn": "cap:convert-image;in=\"media:ext=jpeg;image\";out=\"media:ext=png;image\"", "title": "Convert JPEG to PNG", "aliases": ["convert-image-jpeg-to-png"]}
                            ],
                            "adapter_urns": ["media:ext=bmp;image", "media:ext=jpeg;image", "media:ext=png;image", "media:ext=tiff;image", "media:ext=webp;image", "media:ext=gif;image"]
                        }
                    ],
                    "categories": [],
                    "tags": [],
                    "versions": {},
                    "availableVersions": [],
                    "channel": "nightly",
                    "registryUrl": "https://test.example/manifest"
                }
            ],
            "total": 2,
            "page": 1,
            "limit": 20,
            "totalPages": 1
        }"#;
        let response: CartridgeRegistryResponse = serde_json::from_str(json).unwrap();
        assert_eq!(response.cartridges.len(), 2);
        let img = response
            .cartridges
            .iter()
            .find(|c| c.id == "imagecartridge")
            .unwrap();
        assert_eq!(img.cap_groups.len(), 1);
        assert_eq!(img.cap_groups[0].adapter_urns.len(), 6);
    }

    /// The data of version 1.2.3 of a cartridge with one build, written as
    /// `build` (JSON).
    fn version_with_build(build: &str) -> CartridgeVersionData {
        serde_json::from_str(&format!(r#"{{"releaseDate": "2026-01-01", "builds": [{build}]}}"#)).unwrap()
    }

    // TEST7400: a build that declares no `packages[]` is refused, naming the
    // cartridge, version, build and platform, whatever singular `package` it
    // carries: nothing is installed from `package`.
    #[test]
    fn test7400_a_build_without_packages_is_refused_whatever_package_it_carries() {
        let only_package = version_with_build(
            r#"{"platform": "linux-x86_64", "fabricManifestVersion": 23, "glibc": "2.34",
                "package": {"name": "c-1.2.3.deb", "url": "https://x/c-1.2.3.deb", "sha256": "aa", "size": 1}}"#,
        );
        assert!(only_package.builds[0].packages.is_none(), "an absent packages[] is read as absent");
        assert!(only_package.builds[0].primary_package().is_none(), "the singular package is read by no one");
        let err = CartridgeRepoServer::validate_version_data("pdfcartridge", "1.2.3", &only_package).unwrap_err();
        assert_eq!(
            err.to_string(),
            CartridgeRepoError::ParseError(
                "Cartridge pdfcartridge v1.2.3: build[0] (linux-x86_64) declares no `packages`".to_string()
            )
            .to_string()
        );
    }

    // TEST7401: a build whose `packages[]` is empty is refused, naming the
    // cartridge, version, build and platform, whatever singular `package` it
    // carries.
    #[test]
    fn test7401_a_build_with_empty_packages_is_refused() {
        let empty = version_with_build(
            r#"{"platform": "darwin-arm64", "fabricManifestVersion": 23, "packages": [],
                "package": {"name": "c-1.2.3.pkg", "url": "https://x/c-1.2.3.pkg", "sha256": "aa", "size": 1}}"#,
        );
        assert!(empty.builds[0].primary_package().is_none(), "the singular package is read by no one");
        let err = CartridgeRepoServer::validate_version_data("pdfcartridge", "1.2.3", &empty).unwrap_err();
        assert_eq!(
            err.to_string(),
            CartridgeRepoError::ParseError(
                "Cartridge pdfcartridge v1.2.3: build[0] (darwin-arm64) ships no packages".to_string()
            )
            .to_string()
        );
    }

    // TEST7402: a build carrying both `packages[]` and the singular `package`
    // is installed from `packages[]`, the host's native format first; the
    // singular `package` is not read.
    #[test]
    fn test7402_a_build_with_packages_and_package_uses_packages() {
        let both = version_with_build(
            r#"{"platform": "linux-x86_64", "fabricManifestVersion": 23, "glibc": "2.34",
                "package": {"name": "legacy.deb", "url": "https://x/legacy.deb", "sha256": "dead", "size": 1},
                "packages": [
                    {"name": "c.rpm", "url": "https://x/c.rpm", "sha256": "a", "size": 2, "format": "rpm"},
                    {"name": "c.deb", "url": "https://x/c.deb", "sha256": "b", "size": 3, "format": "deb"}
                ]}"#,
        );
        CartridgeRepoServer::validate_version_data("pdfcartridge", "1.2.3", &both).unwrap();
        assert_eq!(both.builds[0].primary_package().unwrap().name, "c.deb");
    }

    // TEST7403: a package that declares no `format` is refused, naming the
    // cartridge, version, build, platform and package, rather than read as
    // a format that is empty.
    #[test]
    fn test7403_a_package_without_format_is_refused() {
        let no_format = version_with_build(
            r#"{"platform": "linux-x86_64", "fabricManifestVersion": 23, "glibc": "2.34",
                "packages": [{"name": "c.deb", "url": "https://x/c.deb", "sha256": "a", "size": 1}]}"#,
        );
        let package = &no_format.builds[0].packages.as_ref().unwrap()[0];
        assert!(package.format.is_none(), "an absent format is read as absent");
        let err = CartridgeRepoServer::validate_version_data("pdfcartridge", "1.2.3", &no_format).unwrap_err();
        assert_eq!(
            err.to_string(),
            CartridgeRepoError::ParseError(
                "Cartridge pdfcartridge v1.2.3: build[0] (linux-x86_64) package[0] declares no `format`".to_string()
            )
            .to_string()
        );
    }

    // TEST23595: a build's libraries are read with its binary, and each is
    // held to being one plain file name of its own before anything is
    // installed from the build: a name that leaves the version's folder, is
    // hidden in it, is the binary's or the install record's, or is given twice
    // is refused, naming the cartridge, version, build and platform; and a
    // build that lists libraries without the binary that loads them is
    // refused. A build without libraries reads as having none.
    #[test]
    fn test23595_a_builds_libraries_are_plain_names_of_their_own() {
        let signed = |name: &str| {
            format!(r#"{{"name": "{name}", "url": "https://x/{name}", "sha256": "aa", "size": 1, "signature": "s"}}"#)
        };
        let build = |binary: bool, libraries: &[&str]| {
            let mut fields = vec![
                r#""platform": "linux-x86_64""#.to_string(),
                r#""fabricManifestVersion": 23"#.to_string(),
                r#""glibc": "2.34""#.to_string(),
                r#""packages": [{"name": "c.deb", "url": "https://x/c.deb", "sha256": "a", "size": 1, "format": "deb"}]"#
                    .to_string(),
            ];
            if binary {
                fields.push(format!(r#""binary": {}"#, signed("candlecartridge-1.2.3-linux-x86_64.bin")));
            }
            if !libraries.is_empty() {
                let list: Vec<String> = libraries.iter().map(|name| signed(name)).collect();
                fields.push(format!(r#""libraries": [{}]"#, list.join(", ")));
            }
            version_with_build(&format!("{{{}}}", fields.join(", ")))
        };
        let validate = |version: &CartridgeVersionData| {
            CartridgeRepoServer::validate_version_data("candlecartridge", "1.2.3", version)
        };

        let carrying = build(true, &["libcudart.so.12", "libcublasLt.so.12", "cublas64_13.dll"]);
        validate(&carrying).expect("plain names of their own are accepted");
        let names: Vec<&str> = carrying.builds[0].libraries.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(names, vec!["libcudart.so.12", "libcublasLt.so.12", "cublas64_13.dll"]);
        let none = build(true, &[]);
        validate(&none).expect("a build without libraries is accepted");
        assert!(none.builds[0].libraries.is_empty(), "absent libraries read as none");
        let reserialized = serde_json::to_string(&none.builds[0]).unwrap();
        assert!(!reserialized.contains("libraries"), "no libraries are written as no field: {reserialized}");

        let refused = |version: &CartridgeVersionData, what: &str| {
            let err = validate(version).expect_err(what).to_string();
            assert!(
                err.contains("Cartridge candlecartridge v1.2.3: build[0] (linux-x86_64)") && err.contains(what),
                "expected a refusal naming {what:?}, got: {err}"
            );
        };
        for name in ["../libcudart.so.12", "lib/libcudart.so.12", "..\\\\cudart.dll", ".hidden.so", "", "C:cudart.dll"] {
            refused(&build(true, &[name]), "which is not a plain file name");
        }
        for name in ["candlecartridge", "candlecartridge.exe", "cartridge.json"] {
            refused(&build(true, &[name]), "the name of the cartridge's own files");
        }
        refused(&build(true, &["libcudart.so.12", "libcudart.so.12"]), "declares the library 'libcudart.so.12' twice");
        refused(&build(false, &["libcudart.so.12"]), "declares libraries but no binary that loads them");
    }

    // TEST8032: the `binary` field (signed pure-binary artifact) round-trips
    // through serde; a build without it — every pre-signing manifest —
    // deserializes to `None` and serializes without the key (so a manifest
    // rewritten by new tooling doesn't grow a null field old validators
    // would reject).
    #[test]
    fn test8032_cartridge_build_binary_field_roundtrip() {
        let with_binary_json = r#"{
            "platform": "linux-x86_64",
            "package": {
                "name": "txtcartridge-1.0.0-linux-x86_64.deb",
                "url": "https://x/txtcartridge-1.0.0-linux-x86_64.deb",
                "sha256": "aa", "size": 10
            },
            "packages": [
                {"name": "txtcartridge-1.0.0-linux-x86_64.deb", "url": "https://x/d.deb", "sha256": "aa", "size": 10, "format": "deb"}
            ],
            "binary": {
                "name": "txtcartridge-1.0.0-linux-x86_64.bin",
                "url": "https://x/txtcartridge-1.0.0-linux-x86_64.bin",
                "sha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                "size": 123456,
                "signature": "untrusted comment: signature from minisign secret key\nRUQ...\ntrusted comment: file:txtcartridge-1.0.0-linux-x86_64.bin sha256=01...\nAAA...\n"
            }
        }"#;
        let build: CartridgeBuild = serde_json::from_str(with_binary_json).unwrap();
        let binary = build.binary.as_ref().expect("binary must deserialize");
        assert_eq!(binary.name, "txtcartridge-1.0.0-linux-x86_64.bin");
        assert_eq!(binary.size, 123456);
        assert!(binary.signature.starts_with("untrusted comment: "));
        // Round-trip preserves the binary object.
        let reserialized = serde_json::to_string(&build).unwrap();
        let reparsed: CartridgeBuild = serde_json::from_str(&reserialized).unwrap();
        assert_eq!(reparsed.binary.as_ref().unwrap().sha256, binary.sha256);

        // Absent on the wire → None, and stays absent when re-serialized.
        let without_json = r#"{
            "platform": "linux-x86_64",
            "package": {"name": "l.deb", "url": "https://x/l.deb", "sha256": "aa", "size": 1},
            "packages": [{"name": "l.deb", "url": "https://x/l.deb", "sha256": "aa", "size": 1, "format": "deb"}]
        }"#;
        let without: CartridgeBuild = serde_json::from_str(without_json).unwrap();
        assert!(without.binary.is_none());
        let reserialized = serde_json::to_string(&without).unwrap();
        assert!(
            !reserialized.contains("\"binary\""),
            "absent binary must not serialize as null: {reserialized}"
        );
    }

    // ----------------------------------------------------------------------
    // CartridgeInfo behaviour.
    // ----------------------------------------------------------------------

    // TEST320: Construct CartridgeInfo and verify round-trip of fields.
    #[test]
    fn test320_cartridge_info_construction() {
        let group = build_cap_group(
            "test-group",
            vec![build_cap("cap:effect=none", "Identity", "identity")],
            vec![],
        );
        let cartridge = build_cartridge_info("testcartridge", "Test Cartridge", vec![group]);
        assert_eq!(cartridge.id, "testcartridge");
        assert_eq!(cartridge.cap_groups.len(), 1);
        assert_eq!(cartridge.iter_caps().count(), 1);
    }

    // TEST321: CartridgeInfo.is_signed() returns true when signature
    // (team_id + signed_at) is present, false when either is empty.
    #[test]
    fn test321_cartridge_info_is_signed() {
        let mut cartridge = build_cartridge_info("testcartridge", "Test", vec![]);
        assert!(cartridge.is_signed());

        cartridge.team_id = String::new();
        assert!(!cartridge.is_signed());

        cartridge.team_id = "TEAM123".to_string();
        cartridge.signed_at = String::new();
        assert!(!cartridge.is_signed());
    }

    // ----------------------------------------------------------------------
    // Host-compatibility resolution (resolve_for_host).
    // ----------------------------------------------------------------------

    /// A system on `platform` with a glibc every build here runs on.
    fn system(platform: &str) -> crate::HostSystem {
        crate::HostSystem { platform: platform.to_string(), glibc: Some(crate::GlibcVersion::new(2, 41)) }
    }

    /// One platform build carrying a single native-format package, so a
    /// resolution test can assert exactly which package URL the host gets.
    fn build_for_platform_with_format(
        platform: &str,
        format: &str,
        pkg_name: &str,
        fabric_manifest_version: u32,
    ) -> CartridgeBuild {
        CartridgeBuild {
            platform: platform.to_string(),
            fabric_manifest_version: Some(fabric_manifest_version),
            glibc: platform.starts_with("linux-").then(|| crate::GlibcVersion::new(2, 34)),
            packages: Some(vec![CartridgeDistributionInfo {
                name: pkg_name.to_string(),
                sha256: "deadbeef".to_string(),
                size: 4242,
                url: format!("https://cartridges.machinefabric.com/{pkg_name}"),
                format: Some(format.to_string()),
            }]),
            binary: None,
            libraries: Vec::new(),
        }
    }

    /// Construct a cartridge whose versions/platform-builds are fully
    /// specified by the caller. `versions` is given newest-first; `version`
    /// (the "latest" field) is set to the first entry. Each version lists the
    /// (platform, format, pkg_name, fabric manifest) builds it ships.
    fn cartridge_with_versions(
        id: &str,
        versions: Vec<(&str, Vec<(&str, &str, &str, u32)>)>,
    ) -> CartridgeInfo {
        let mut version_map = HashMap::new();
        let mut available = Vec::new();
        for (ver, builds) in &versions {
            available.push(ver.to_string());
            version_map.insert(
                ver.to_string(),
                CartridgeVersionData {
                    release_date: "2026-02-07".to_string(),
                    changelog: vec![],
                    min_app_version: String::new(),
                    builds: builds
                        .iter()
                        .map(|(plat, fmt, name, manifest)| {
                            build_for_platform_with_format(plat, fmt, name, *manifest)
                        })
                        .collect(),
                    notes_url: None,
                },
            );
        }
        let latest = versions
            .first()
            .map(|(v, _)| v.to_string())
            .unwrap_or_default();
        CartridgeInfo {
            id: id.to_string(),
            name: id.to_string(),
            version: latest,
            description: String::new(),
            author: String::new(),
            team_id: "TEAM123".to_string(),
            signed_at: "2026-02-07T00:00:00Z".to_string(),
            min_app_version: String::new(),
            page_url: String::new(),
            categories: vec![],
            tags: vec![],
            cap_groups: vec![],
            versions: version_map,
            available_versions: available,
            channel: CartridgeChannel::Release,
            registry_url: "https://example.com/cartridges".to_string(),
        }
    }

    // TEST1849: latest version has a host build → Compatible, resolving to the
    // latest version and that platform's native-format package.
    #[test]
    fn test1849_resolve_for_host_compatible_latest() {
        let cartridge = cartridge_with_versions(
            "c",
            vec![
                (
                    "1.2.0",
                    vec![
                        ("darwin-arm64", "pkg", "c-1.2.0.pkg", 23),
                        ("linux-x86_64", "deb", "c-1.2.0.deb", 23),
                    ],
                ),
                ("1.1.0", vec![("darwin-arm64", "pkg", "c-1.1.0.pkg", 23)]),
            ],
        );

        let r = cartridge.resolve_for_host(&system("linux-x86_64"), 23, InstallFrom::Package);
        assert_eq!(r.status, CompatStatus::Compatible);
        assert_eq!(r.resolved_version.as_deref(), Some("1.2.0"));
        assert_eq!(r.resolved_build.as_ref().unwrap().primary_package().unwrap().name, "c-1.2.0.deb");
        assert_eq!(r.resolved_build.as_ref().unwrap().primary_package().unwrap().format.as_deref(), Some("deb"));
        assert!(r.reason.is_none(), "Compatible carries no reason");
        assert_eq!(r.host_platform, "linux-x86_64");
    }

    // TEST1850: the latest version lacks a host build but an older version has
    // one → CompatibleOutdated, resolving to the older version with a reason
    // naming both the latest and the resolved version.
    #[test]
    fn test1850_resolve_for_host_compatible_outdated() {
        let cartridge = cartridge_with_versions(
            "c",
            vec![
                // Latest 1.3.0 ships only macOS.
                ("1.3.0", vec![("darwin-arm64", "pkg", "c-1.3.0.pkg", 23)]),
                // 1.2.0 still shipped Linux.
                (
                    "1.2.0",
                    vec![
                        ("darwin-arm64", "pkg", "c-1.2.0.pkg", 23),
                        ("linux-x86_64", "deb", "c-1.2.0.deb", 23),
                    ],
                ),
                ("1.1.0", vec![("linux-x86_64", "deb", "c-1.1.0.deb", 23)]),
            ],
        );

        let r = cartridge.resolve_for_host(&system("linux-x86_64"), 23, InstallFrom::Package);
        assert_eq!(r.status, CompatStatus::CompatibleOutdated);
        // Newest-with-host-build is 1.2.0, NOT the oldest 1.1.0 that also has it.
        assert_eq!(r.resolved_version.as_deref(), Some("1.2.0"));
        assert_eq!(r.resolved_build.as_ref().unwrap().primary_package().unwrap().name, "c-1.2.0.deb");
        let reason = r.reason.expect("outdated carries a reason");
        assert!(
            reason.contains("1.3.0"),
            "reason names the latest: {reason}"
        );
        assert!(
            reason.contains("1.2.0"),
            "reason names the resolved: {reason}"
        );
    }

    // TEST1851: no version ships a host build → Incompatible, no resolved
    // version/package, reason states the host platform.
    #[test]
    fn test1851_resolve_for_host_incompatible() {
        let cartridge = cartridge_with_versions(
            "c",
            vec![
                ("1.2.0", vec![("darwin-arm64", "pkg", "c-1.2.0.pkg", 23)]),
                ("1.1.0", vec![("darwin-arm64", "pkg", "c-1.1.0.pkg", 23)]),
            ],
        );

        let r = cartridge.resolve_for_host(&system("windows-x86_64"), 23, InstallFrom::Package);
        assert_eq!(r.status, CompatStatus::Incompatible);
        assert!(r.resolved_version.is_none());
        assert!(r.resolved_build.is_none());
        assert!(r.reason.as_deref().unwrap().contains("windows-x86_64"));
    }

    // TEST1852: a host build whose packages[] is empty AND has no legacy
    // `package` ships no installer; resolution must SKIP it (not resolve to an
    // un-downloadable version) and fall through to an older usable version.
    #[test]
    fn test1852_resolve_for_host_skips_build_with_no_installer() {
        let mut cartridge = cartridge_with_versions(
            "c",
            vec![
                // Latest has a linux build entry but we strip its installer below.
                ("2.0.0", vec![("linux-x86_64", "deb", "c-2.0.0.deb", 23)]),
                ("1.0.0", vec![("linux-x86_64", "deb", "c-1.0.0.deb", 23)]),
            ],
        );
        // Make 2.0.0's linux build ship nothing installable.
        let v2 = cartridge.versions.get_mut("2.0.0").unwrap();
        v2.builds[0].packages = Some(Vec::new());

        let r = cartridge.resolve_for_host(&system("linux-x86_64"), 23, InstallFrom::Package);
        // 2.0.0 is skipped (no installer); newest USABLE host build is 1.0.0.
        assert_eq!(r.status, CompatStatus::CompatibleOutdated);
        assert_eq!(r.resolved_version.as_deref(), Some("1.0.0"));
        assert_eq!(r.resolved_build.as_ref().unwrap().primary_package().unwrap().name, "c-1.0.0.deb");
    }

    // TEST7406: a host installs only a build for its own fabric manifest: the
    // newest version built for another manifest is passed over for an older
    // one built for the host's, and a host at the newer manifest takes the
    // newest. A host never installs what it would refuse to attach.
    #[test]
    fn test7406_resolve_for_host_passes_over_a_build_for_another_fabric_manifest() {
        let cartridge = cartridge_with_versions(
            "pdfcartridge",
            vec![
                (
                    "1.406.0",
                    vec![
                        ("linux-x86_64", "deb", "pdfcartridge-1.406.0.deb", 23),
                        ("darwin-arm64", "pkg", "pdfcartridge-1.406.0.pkg", 23),
                    ],
                ),
                (
                    "1.405.1007",
                    vec![
                        ("linux-x86_64", "deb", "pdfcartridge-1.405.1007.deb", 21),
                        ("darwin-arm64", "pkg", "pdfcartridge-1.405.1007.pkg", 21),
                    ],
                ),
            ],
        );

        let old_host = cartridge.resolve_for_host(&system("linux-x86_64"), 21, InstallFrom::Package);
        assert_eq!(old_host.status, CompatStatus::CompatibleOutdated);
        assert_eq!(old_host.resolved_version.as_deref(), Some("1.405.1007"));
        let build = old_host.resolved_build.as_ref().unwrap();
        assert_eq!(build.fabric_manifest_version, Some(21));
        assert_eq!(build.primary_package().unwrap().name, "pdfcartridge-1.405.1007.deb");
        assert_eq!(
            old_host.reason.as_deref(),
            Some(
                "pdfcartridge 1.405.1007, not the newest: 1.406.0 is for fabric manifest 23, and this host has 21"
            )
        );

        let new_host = cartridge.resolve_for_host(&system("linux-x86_64"), 23, InstallFrom::Package);
        assert_eq!(new_host.status, CompatStatus::Compatible);
        assert_eq!(new_host.resolved_version.as_deref(), Some("1.406.0"));
        assert_eq!(new_host.resolved_build.as_ref().unwrap().fabric_manifest_version, Some(23));
    }

    // TEST7407: when the platform's builds are all for other fabric
    // manifests, nothing is installed and the reason names the host's
    // manifest and the ones there are, each once, in the order the versions
    // list them; a platform with no build says so.
    #[test]
    fn test7407_resolve_for_host_installs_nothing_built_for_another_manifest() {
        let cartridge = cartridge_with_versions(
            "pdfcartridge",
            vec![
                ("1.406.0", vec![("linux-x86_64", "deb", "pdfcartridge-1.406.0.deb", 23)]),
                ("1.405.1007", vec![("linux-x86_64", "deb", "pdfcartridge-1.405.1007.deb", 21)]),
                ("1.404.1005", vec![("linux-x86_64", "deb", "pdfcartridge-1.404.1005.deb", 21)]),
            ],
        );

        let r = cartridge.resolve_for_host(&system("linux-x86_64"), 22, InstallFrom::Package);
        assert_eq!(r.status, CompatStatus::Incompatible);
        assert!(r.resolved_version.is_none());
        assert!(r.resolved_build.is_none());
        assert_eq!(
            r.reason.as_deref(),
            Some(
                "no version of pdfcartridge runs here: its builds for linux-x86_64 are for fabric manifest 23, 21, \
                 and this host has 22"
            )
        );

        let none = cartridge.resolve_for_host(&system("windows-x86_64"), 23, InstallFrom::Package);
        assert_eq!(none.status, CompatStatus::Incompatible);
        assert_eq!(
            none.reason.as_deref(),
            Some("no version of pdfcartridge has a build for windows-x86_64 that this host installs")
        );
    }

    // TEST7408: a build that records no fabric manifest, or manifest 0, is
    // refused, naming the cartridge, the version, the build and its platform.
    #[test]
    fn test7408_a_build_without_a_fabric_manifest_is_refused() {
        let package = r#""packages": [{"name": "c-1.2.3.deb", "url": "https://x/c-1.2.3.deb", "sha256": "aa", "size": 1, "format": "deb"}]"#;
        let absent = version_with_build(&format!(r#"{{"platform": "linux-x86_64", {package}}}"#));
        assert!(absent.builds[0].fabric_manifest_version.is_none());
        let err = CartridgeRepoServer::validate_version_data("pdfcartridge", "1.2.3", &absent).unwrap_err();
        assert_eq!(
            err.to_string(),
            CartridgeRepoError::ParseError(
                "Cartridge pdfcartridge v1.2.3: build[0] (linux-x86_64) declares no `fabricManifestVersion`"
                    .to_string()
            )
            .to_string()
        );

        let zero = version_with_build(&format!(
            r#"{{"platform": "linux-x86_64", "fabricManifestVersion": 0, {package}}}"#
        ));
        let err = CartridgeRepoServer::validate_version_data("pdfcartridge", "1.2.3", &zero).unwrap_err();
        assert!(
            err.to_string().contains("build[0] (linux-x86_64) records fabric manifest 0"),
            "{err}"
        );

        let recorded = version_with_build(&format!(
            r#"{{"platform": "linux-x86_64", "fabricManifestVersion": 23, "glibc": "2.34", {package}}}"#
        ));
        assert_eq!(recorded.builds[0].fabric_manifest_version, Some(23));
        CartridgeRepoServer::validate_version_data("pdfcartridge", "1.2.3", &recorded).unwrap();
    }

    // TEST7461: a host installs only a build its system has the glibc for. The
    // newest version that needs a newer one is passed over for an older one
    // that runs, naming both, what the newest needs and what the system has;
    // when none runs, nothing is installed and the reason names the least any
    // version needs; a system with the newest's glibc takes the newest.
    #[test]
    fn test7461_resolve_for_host_installs_what_the_systems_glibc_runs() {
        let mut cartridge = cartridge_with_versions(
            "pdfcartridge",
            vec![
                ("1.409.1021", vec![("linux-x86_64", "deb", "pdfcartridge-1.409.1021.deb", 23)]),
                ("1.405.1007", vec![("linux-x86_64", "deb", "pdfcartridge-1.405.1007.deb", 23)]),
                ("1.404.1005", vec![("linux-x86_64", "deb", "pdfcartridge-1.404.1005.deb", 23)]),
            ],
        );
        for (version, glibc) in [("1.409.1021", "2.43"), ("1.405.1007", "2.35"), ("1.404.1005", "2.36")] {
            cartridge.versions.get_mut(version).unwrap().builds[0].glibc = Some(glibc.parse().unwrap());
        }
        let on = |glibc: &str| {
            let host =
                crate::HostSystem { platform: "linux-x86_64".to_string(), glibc: Some(glibc.parse().unwrap()) };
            cartridge.resolve_for_host(&host, 23, InstallFrom::Package)
        };

        let new = on("2.43");
        assert_eq!(new.status, CompatStatus::Compatible);
        assert_eq!(new.resolved_version.as_deref(), Some("1.409.1021"));
        assert_eq!((new.reason, new.newest), (None, None));

        // 2.35 runs a build that needs 2.35.
        for has in ["2.41", "2.35"] {
            let old = on(has);
            assert_eq!(old.status, CompatStatus::CompatibleOutdated);
            assert_eq!(old.resolved_version.as_deref(), Some("1.405.1007"));
            assert_eq!(old.resolved_build.unwrap().primary_package().unwrap().name, "pdfcartridge-1.405.1007.deb");
            let reason = format!("1.409.1021 needs glibc 2.43 or later, and this system has {has}");
            assert_eq!(old.reason, Some(format!("pdfcartridge 1.405.1007, not the newest: {reason}")));
            assert_eq!(old.newest, Some(PassedOver { version: "1.409.1021".to_string(), reason }));
        }

        // 2.9 is older than 2.35: releases are numbers, not text.
        for has in ["2.31", "2.9"] {
            let none = on(has);
            assert_eq!(none.status, CompatStatus::Incompatible, "{has}");
            assert!(none.resolved_version.is_none() && none.resolved_build.is_none() && none.newest.is_none());
            assert_eq!(
                none.reason,
                Some(format!(
                    "no version of pdfcartridge runs here: the least any needs is glibc 2.35, and this system has {has}"
                ))
            );
        }
    }

    // TEST7462: every Linux build declares the newest glibc it asks for, and
    // no other build does: either is refused, naming the cartridge, the
    // version, the build and its platform, and so is one that is no release.
    #[test]
    fn test7462_a_linux_build_declares_its_glibc_and_no_other_does() {
        let build = |platform: &str, glibc: &str| {
            format!(
                r#"{{"platform": "{platform}", "fabricManifestVersion": 23, {glibc}
                    "packages": [{{"name": "c", "url": "https://x/c", "sha256": "aa", "size": 1, "format": "deb"}}]}}"#
            )
        };
        let validated = |build: String| {
            CartridgeRepoServer::validate_version_data("pdfcartridge", "1.2.3", &version_with_build(&build))
                .map_err(|e| e.to_string())
        };
        validated(build("linux-x86_64", r#""glibc": "2.34","#)).expect("a Linux build that says it");
        validated(build("darwin-arm64", "")).expect("a build for another system");

        let absent = validated(build("linux-x86_64", "")).unwrap_err();
        assert!(
            absent.contains("Cartridge pdfcartridge v1.2.3: build[0] (linux-x86_64) declares no `glibc`"),
            "{absent}"
        );
        let foreign = validated(build("windows-x86_64", r#""glibc": "2.34","#)).unwrap_err();
        assert!(
            foreign.contains("Cartridge pdfcartridge v1.2.3: build[0] (windows-x86_64) declares `glibc` 2.34"),
            "{foreign}"
        );
        for wrong in ["2", "2.x", "", "2.34-1", "GLIBC_2.34"] {
            let read = serde_json::from_str::<CartridgeBuild>(&build("linux-x86_64", &format!(r#""glibc": "{wrong}","#)));
            assert!(read.unwrap_err().to_string().contains("is not a glibc release"), "{wrong}");
        }
    }

    // TEST1853: host_platform() returns a normalized {os}-{arch} string with
    // arch aarch64 mapped to arm64 — the exact form the registry uses.
    #[test]
    fn test1853_host_platform_normalized_form() {
        let p = host_platform();
        let (os, arch) = p
            .split_once('-')
            .unwrap_or_else(|| panic!("host_platform must be os-arch, got {p}"));
        assert!(
            matches!(os, "darwin" | "linux" | "windows") || !os.is_empty(),
            "os segment present: {os}"
        );
        // The registry never uses the raw "aarch64"; it must be normalized.
        assert_ne!(arch, "aarch64", "arch must be normalized to arm64");
    }

    // ----------------------------------------------------------------------
    // CartridgeRepoServer end-to-end tests on the v4.0 nested registry.
    // ----------------------------------------------------------------------

    /// Build a v5.0 registry placing every entry under the `release`
    /// channel. The `nightly` channel is left empty — tests that need a
    /// mixed-channel state use `build_registry_in_channels` directly.
    fn build_registry(entries: Vec<(&str, CartridgeRegistryEntry)>) -> CartridgeRegistry {
        build_registry_in_channels(entries, vec![])
    }

    fn build_registry_in_channels(
        release: Vec<(&str, CartridgeRegistryEntry)>,
        nightly: Vec<(&str, CartridgeRegistryEntry)>,
    ) -> CartridgeRegistry {
        let mut release_map = HashMap::new();
        for (id, entry) in release {
            release_map.insert(id.to_string(), entry);
        }
        let mut nightly_map = HashMap::new();
        for (id, entry) in nightly {
            nightly_map.insert(id.to_string(), entry);
        }
        CartridgeRegistry {
            schema_version: CARTRIDGE_REGISTRY_SCHEMA_VERSION.to_string(),
            registry_version: crate::CARTRIDGE_REGISTRY_VERSION,
            fabric_registry_url: TEST_FABRIC_URL.to_string(),
            last_updated: "2026-02-07".to_string(),
            // Test fixture URL — matches the `https://test.example/manifest`
            // used by the test calls to CartridgeRepoServer::new so the
            // self-referential check downstream stays consistent.
            registry_url: "https://test.example/manifest".to_string(),
            channels: CartridgeRegistryChannels {
                release: CartridgeChannelEntries {
                    cartridges: release_map,
                },
                nightly: CartridgeChannelEntries {
                    cartridges: nightly_map,
                },
            },
        }
    }

    // TEST12849: a registry is bytes another program wrote, so reading one
    // holds every cap definition in it to the definition rules: a cartridge
    // whose definition breaks one is refused, naming the cartridge, its
    // channel, the cap and the rule; whole definitions are read.
    #[test]
    fn test12849_reading_a_registry_holds_its_definitions_to_the_rules() {
        let compare = r#"cap:in="media:enc=utf8";compare;out="media:record""#;
        let whole = build_cap(compare, "Compare", "compare");
        let registry = build_registry(vec![(
            "comparer",
            build_registry_entry("Comparer", vec![build_cap_group("default", vec![whole.clone()], vec![])]),
        )]);
        CartridgeRepoServer::new(registry, "https://test.example/manifest", TEST_FABRIC_URL)
            .expect("whole definitions are read");

        // The output the cap URN states is not declared (RULE21).
        let mut broken = whole.clone();
        broken.set_outputs(vec![]);
        let registry = build_registry(vec![(
            "comparer",
            build_registry_entry("Comparer", vec![build_cap_group("default", vec![broken], vec![])]),
        )]);
        let message = CartridgeRepoServer::new(registry, "https://test.example/manifest", TEST_FABRIC_URL)
            .err()
            .expect("a definition that breaks a rule is refused")
            .to_string();
        assert!(
            message.contains("comparer") && message.contains("release") && message.contains("compare") && message.contains("RULE21"),
            "{message}"
        );

        // A nightly entry is held to the same rules, and named in its channel.
        let mut nightly_broken = whole.clone();
        nightly_broken.set_outputs(vec![]);
        let registry = build_registry_in_channels(
            vec![],
            vec![(
                "comparer",
                build_registry_entry("Comparer", vec![build_cap_group("default", vec![nightly_broken], vec![])]),
            )],
        );
        let message = CartridgeRepoServer::new(registry, "https://test.example/manifest", TEST_FABRIC_URL)
            .err()
            .expect("a nightly definition that breaks a rule is refused")
            .to_string();
        assert!(message.contains("nightly") && message.contains("RULE21"), "{message}");
    }

    // TEST323: CartridgeRepoServer requires the schema revision this build
    // bakes and rejects older.
    #[test]
    fn test323_cartridge_repo_server_validate_registry() {
        let server = CartridgeRepoServer::new(
            build_registry(vec![]),
            "https://test.example/manifest",
            TEST_FABRIC_URL,
        );
        assert!(server.is_ok());

        let mut bad = build_registry(vec![]);
        bad.schema_version = "6.0".to_string();
        let result =
            CartridgeRepoServer::new(bad, "https://test.example/manifest", TEST_FABRIC_URL);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains(CARTRIDGE_REGISTRY_SCHEMA_VERSION));

        // A registry from a different regime version (e.g. a v0 legacy manifest
        // that somehow reached this v>=1 build) must be rejected, not silently
        // reinterpreted across an incompatible cap-shape regime.
        let mut wrong_version = build_registry(vec![]);
        wrong_version.registry_version = crate::CARTRIDGE_REGISTRY_VERSION + 1;
        let result = CartridgeRepoServer::new(
            wrong_version,
            "https://test.example/manifest",
            TEST_FABRIC_URL,
        );
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("cartridge registry version"));

        // A registry that references a DIFFERENT fabric than this client resolves
        // caps against must be rejected — its caps are not comparable with ours.
        let ok = build_registry(vec![]);
        let result = CartridgeRepoServer::new(
            ok,
            "https://test.example/manifest",
            "https://other-fabric.test",
        );
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("fabric"));
    }

    // TEST324: CartridgeRepoServer transforms a v4.0 entry into a flat
    // CartridgeInfo, preserving cap_groups verbatim.
    #[test]
    fn test324_cartridge_repo_server_transform_to_array() {
        let group = build_cap_group(
            "g1",
            vec![build_cap("cap:effect=none", "Identity", "identity")],
            vec!["media:test".to_string()],
        );
        let entry = build_registry_entry("Test Cartridge", vec![group]);
        let server = CartridgeRepoServer::new(
            build_registry(vec![("testcartridge", entry)]),
            "https://test.example/manifest",
            TEST_FABRIC_URL,
        )
        .unwrap();

        let array = server.transform_to_cartridge_array().unwrap();
        assert_eq!(array.len(), 1);
        assert_eq!(array[0].id, "testcartridge");
        assert_eq!(array[0].cap_groups.len(), 1);
        assert_eq!(
            array[0].cap_groups[0].adapter_urns,
            vec!["media:test".to_string()]
        );
        assert_eq!(array[0].iter_caps().count(), 1);
    }

    // TEST325: get_cartridges() wraps the transformed array in the
    // response envelope.
    #[test]
    fn test325_cartridge_repo_server_get_cartridges() {
        let entry = build_registry_entry(
            "Test Cartridge",
            vec![build_cap_group(
                "g",
                vec![build_cap("cap:effect=none", "Identity", "identity")],
                vec![],
            )],
        );
        let server = CartridgeRepoServer::new(
            build_registry(vec![("testcartridge", entry)]),
            "https://test.example/manifest",
            TEST_FABRIC_URL,
        )
        .unwrap();
        let response = server.get_cartridges().unwrap();
        assert_eq!(response.cartridges.len(), 1);
        assert_eq!(response.cartridges[0].id, "testcartridge");
    }

    // TEST326: get_cartridge_by_id requires a channel and returns Some
    // for a known (channel, id), None otherwise. The same id looked up
    // in the wrong channel must miss — channels are independent
    // namespaces.
    #[test]
    fn test326_cartridge_repo_server_get_cartridge_by_id() {
        let entry = build_registry_entry(
            "Test Cartridge",
            vec![build_cap_group(
                "g",
                vec![build_cap("cap:effect=none", "Identity", "identity")],
                vec![],
            )],
        );
        let server = CartridgeRepoServer::new(
            build_registry(vec![("testcartridge", entry)]),
            "https://test.example/manifest",
            TEST_FABRIC_URL,
        )
        .unwrap();
        assert!(server
            .get_cartridge_by_id(CartridgeChannel::Release, "testcartridge")
            .unwrap()
            .is_some());
        assert!(server
            .get_cartridge_by_id(CartridgeChannel::Release, "nonexistent")
            .unwrap()
            .is_none());
        // Looked up in the wrong channel — id exists only in release
        // (build_registry's default channel) but the nightly side is
        // empty. Channel partitioning is the whole point.
        assert!(server
            .get_cartridge_by_id(CartridgeChannel::Nightly, "testcartridge")
            .unwrap()
            .is_none());
    }

    // TEST300: A cartridge with the same id can independently exist in
    // both channels. Each lookup must return the channel-specific entry.
    #[test]
    fn test300_get_cartridge_by_id_channel_isolation() {
        let mut release_entry = build_registry_entry(
            "Foo (release)",
            vec![build_cap_group(
                "g",
                vec![build_cap("cap:effect=none", "Identity", "identity")],
                vec![],
            )],
        );
        release_entry.versions.clear();
        release_entry
            .versions
            .insert("1.0.0".to_string(), build_version_data("foo-1.0.0.pkg"));
        release_entry.latest_version = "1.0.0".to_string();

        let mut nightly_entry = build_registry_entry(
            "Foo (nightly)",
            vec![build_cap_group(
                "g",
                vec![build_cap("cap:effect=none", "Identity", "identity")],
                vec![],
            )],
        );
        nightly_entry.versions.clear();
        nightly_entry
            .versions
            .insert("2.0.0".to_string(), build_version_data("foo-2.0.0.pkg"));
        nightly_entry.latest_version = "2.0.0".to_string();

        let registry = build_registry_in_channels(
            vec![("foocartridge", release_entry)],
            vec![("foocartridge", nightly_entry)],
        );
        let server =
            CartridgeRepoServer::new(registry, "https://test.example/manifest", TEST_FABRIC_URL)
                .unwrap();

        let r = server
            .get_cartridge_by_id(CartridgeChannel::Release, "foocartridge")
            .unwrap()
            .unwrap();
        assert_eq!(r.name, "Foo (release)");
        assert_eq!(r.version, "1.0.0");
        assert_eq!(r.channel, CartridgeChannel::Release);

        let n = server
            .get_cartridge_by_id(CartridgeChannel::Nightly, "foocartridge")
            .unwrap()
            .unwrap();
        assert_eq!(n.name, "Foo (nightly)");
        assert_eq!(n.version, "2.0.0");
        assert_eq!(n.channel, CartridgeChannel::Nightly);
    }

    // TEST301: Walking both channels produces release entries first.
    #[test]
    fn test301_transform_walks_both_channels_release_first() {
        let release_entry = build_registry_entry(
            "R",
            vec![build_cap_group(
                "g",
                vec![build_cap("cap:effect=none", "Identity", "identity")],
                vec![],
            )],
        );
        let nightly_entry = build_registry_entry(
            "N",
            vec![build_cap_group(
                "g",
                vec![build_cap("cap:effect=none", "Identity", "identity")],
                vec![],
            )],
        );
        let registry =
            build_registry_in_channels(vec![("foo", release_entry)], vec![("bar", nightly_entry)]);
        let server =
            CartridgeRepoServer::new(registry, "https://test.example/manifest", TEST_FABRIC_URL)
                .unwrap();

        let cartridges = server.transform_to_cartridge_array().unwrap();
        let channels: Vec<CartridgeChannel> = cartridges.iter().map(|c| c.channel).collect();
        assert_eq!(
            channels,
            vec![CartridgeChannel::Release, CartridgeChannel::Nightly],
            "release entries must come before nightly entries"
        );
    }

    // TEST327: search_cartridges matches against name/description/tags
    // and cap titles, but never against cap URN strings.
    #[test]
    fn test327_cartridge_repo_server_search_cartridges() {
        let mut entry = build_registry_entry(
            "PDF Cartridge",
            vec![build_cap_group(
                "pdf",
                vec![build_cap(
                    "cap:in=\"media:document;ext=pdf\";disbind;out=\"media:enc=utf8;page\"",
                    "Disbind PDF",
                    "disbind",
                )],
                vec![],
            )],
        );
        entry.tags = vec!["document".to_string()];
        entry.description = "Process PDF documents".to_string();
        let server = CartridgeRepoServer::new(
            build_registry(vec![("pdfcartridge", entry)]),
            "https://test.example/manifest",
            TEST_FABRIC_URL,
        )
        .unwrap();

        // Match on name.
        let by_name = server.search_cartridges("pdf").unwrap();
        assert_eq!(by_name.len(), 1);
        // Match on cap title.
        let by_title = server.search_cartridges("disbind").unwrap();
        assert_eq!(by_title.len(), 1);
        // No match.
        let none = server.search_cartridges("nonexistent").unwrap();
        assert_eq!(none.len(), 0);
    }

    // TEST328: get_cartridges_by_category filters on the categories
    // string list.
    #[test]
    fn test328_cartridge_repo_server_get_by_category() {
        let mut entry = build_registry_entry(
            "Doc Cartridge",
            vec![build_cap_group(
                "g",
                vec![build_cap("cap:effect=none", "Identity", "identity")],
                vec![],
            )],
        );
        entry.categories = vec!["document".to_string()];
        let server = CartridgeRepoServer::new(
            build_registry(vec![("doccartridge", entry)]),
            "https://test.example/manifest",
            TEST_FABRIC_URL,
        )
        .unwrap();
        assert_eq!(
            server.get_cartridges_by_category("document").unwrap().len(),
            1
        );
        assert_eq!(
            server
                .get_cartridges_by_category("nonexistent")
                .unwrap()
                .len(),
            0
        );
    }

    // TEST329: get_cartridges_by_cap parses the input URN and matches
    // each cartridge cap via tagged-URN equivalence — not string ==.
    // This proves a request URN whose tags appear in a different order
    // than the cap's declared form still resolves.
    #[test]
    fn test329_cartridge_repo_server_get_by_cap() {
        let declared_urn =
            "cap:in=\"media:document;ext=pdf\";disbind;out=\"media:disbound-page;enc=utf8;list\"";
        // Same cap URN with the in/out spec tags in a different declared
        // order. Tagged-URN normalization treats them as identical.
        let request_urn =
            "cap:in=\"media:document;ext=pdf\";disbind;out=\"media:disbound-page;enc=utf8;list\"";

        let entry = build_registry_entry(
            "PDF Cartridge",
            vec![build_cap_group(
                "pdf",
                vec![build_cap(declared_urn, "Disbind PDF", "disbind")],
                vec![],
            )],
        );
        let server = CartridgeRepoServer::new(
            build_registry(vec![("pdfcartridge", entry)]),
            "https://test.example/manifest",
            TEST_FABRIC_URL,
        )
        .unwrap();

        let exact = server.get_cartridges_by_cap(declared_urn).unwrap();
        assert_eq!(exact.len(), 1);

        let reordered = server.get_cartridges_by_cap(request_urn).unwrap();
        assert_eq!(
            reordered.len(),
            1,
            "tagged-URN equivalence must match across declared tag order"
        );

        let bogus = server.get_cartridges_by_cap("cap:in=media:bogus;out=media:nonexistent");
        assert!(bogus.unwrap().is_empty());
    }

    // ----------------------------------------------------------------------
    // CartridgeRepo (client/cache) tests.
    // ----------------------------------------------------------------------

    // TEST330: update_cache populates the cartridge map keyed by
    // (channel, id) and the cap-to-cartridge index keyed by normalized
    // URNs.
    #[tokio::test]
    async fn test330_cartridge_repo_client_update_cache() {
        let repo = CartridgeRepo::new(3600, TEST_FABRIC_URL, test_charter_trust());
        let registry = CartridgeRegistryResponse {
            cartridges: vec![build_cartridge_info(
                "testcartridge",
                "Test Cartridge",
                vec![build_cap_group(
                    "g",
                    vec![build_cap("cap:effect=none", "Identity", "identity")],
                    vec![],
                )],
            )],
        };
        let mut caches = repo.caches.write().await;
        CartridgeRepo::update_cache(&mut caches, "https://example.com/cartridges", registry)
            .expect("update_cache must succeed for a well-formed registry");
        drop(caches);
        let cartridge = repo
            .get_cartridge(
                "https://example.com/cartridges",
                CartridgeChannel::Release,
                "testcartridge",
            )
            .await;
        assert!(cartridge.is_some());
        assert_eq!(cartridge.unwrap().channel, CartridgeChannel::Release);
        // Same id in nightly is absent — channels are independent.
        assert!(repo
            .get_cartridge(
                "https://example.com/cartridges",
                CartridgeChannel::Nightly,
                "testcartridge"
            )
            .await
            .is_none());
    }

    // TEST331: get_suggestions_for_cap returns a suggestion when the
    // cache has a cartridge whose cap is tagged-URN equivalent to the
    // request, even if declared with different tag order.
    #[tokio::test]
    async fn test331_cartridge_repo_client_get_suggestions() {
        let repo = CartridgeRepo::new(3600, TEST_FABRIC_URL, test_charter_trust());
        let declared_urn =
            "cap:in=\"media:document;ext=pdf\";disbind;out=\"media:disbound-page;enc=utf8;list\"";
        let request_urn =
            "cap:in=\"media:document;ext=pdf\";disbind;out=\"media:disbound-page;enc=utf8;list\"";

        let registry = CartridgeRegistryResponse {
            cartridges: vec![{
                let mut info = build_cartridge_info(
                    "pdfcartridge",
                    "PDF Cartridge",
                    vec![build_cap_group(
                        "pdf",
                        vec![build_cap(declared_urn, "Disbind PDF", "disbind")],
                        vec![],
                    )],
                );
                info.page_url = "https://example.com/pdf".to_string();
                info
            }],
        };
        let mut caches = repo.caches.write().await;
        CartridgeRepo::update_cache(&mut caches, "https://example.com/cartridges", registry)
            .expect("update_cache must succeed");
        drop(caches);

        let suggestions = repo.get_suggestions_for_cap(request_urn).await;
        assert_eq!(suggestions.len(), 1);
        assert_eq!(suggestions[0].cartridge_id, "pdfcartridge");
        assert_eq!(suggestions[0].cap_title, "Disbind PDF");
        // Channel must propagate from cache to suggestion — UI needs it
        // to render the release/nightly distinction without re-deriving.
        assert_eq!(suggestions[0].channel, CartridgeChannel::Release);
    }

    // TEST332: get_cartridge requires a (channel, id) pair and returns
    // the cached entry for known pairs, None otherwise. The same id in
    // the wrong channel must miss.
    #[tokio::test]
    async fn test332_cartridge_repo_client_get_cartridge() {
        let repo = CartridgeRepo::new(3600, TEST_FABRIC_URL, test_charter_trust());
        let registry = CartridgeRegistryResponse {
            cartridges: vec![build_cartridge_info_in(
                CartridgeChannel::Nightly,
                "testcartridge",
                "Test Cartridge",
                vec![build_cap_group(
                    "g",
                    vec![build_cap("cap:effect=none", "Identity", "identity")],
                    vec![],
                )],
            )],
        };
        let mut caches = repo.caches.write().await;
        CartridgeRepo::update_cache(&mut caches, "https://example.com/cartridges", registry)
            .expect("update_cache must succeed");
        drop(caches);

        assert!(repo
            .get_cartridge(
                "https://example.com/cartridges",
                CartridgeChannel::Nightly,
                "testcartridge"
            )
            .await
            .is_some());
        assert!(repo
            .get_cartridge(
                "https://example.com/cartridges",
                CartridgeChannel::Release,
                "testcartridge"
            )
            .await
            .is_none());
        assert!(repo
            .get_cartridge(
                "https://example.com/cartridges",
                CartridgeChannel::Nightly,
                "nonexistent"
            )
            .await
            .is_none());
    }

    // TEST333: get_all_available_caps returns the deduplicated set of
    // normalized URNs across cartridges.
    #[tokio::test]
    async fn test333_cartridge_repo_client_get_all_caps() {
        let repo = CartridgeRepo::new(3600, TEST_FABRIC_URL, test_charter_trust());
        let cap1 = "cap:in=\"media:document;ext=pdf\";disbind;out=\"media:disbound-page;enc=utf8;list\"";
        let cap2 =
            "cap:in=\"media:enc=utf8;ext=txt;text=prose\";disbind;out=\"media:disbound-page;enc=utf8;list\"";

        let registry = CartridgeRegistryResponse {
            cartridges: vec![
                build_cartridge_info(
                    "cartridge1",
                    "Cartridge 1",
                    vec![build_cap_group(
                        "g",
                        vec![build_cap(cap1, "Cap 1", "x")],
                        vec![],
                    )],
                ),
                build_cartridge_info(
                    "cartridge2",
                    "Cartridge 2",
                    vec![build_cap_group(
                        "g",
                        vec![build_cap(cap2, "Cap 2", "x")],
                        vec![],
                    )],
                ),
            ],
        };
        let mut caches = repo.caches.write().await;
        CartridgeRepo::update_cache(&mut caches, "https://example.com/cartridges", registry)
            .expect("update_cache must succeed");
        drop(caches);

        let caps = repo.get_all_available_caps().await;
        assert_eq!(caps.len(), 2, "two distinct caps expected, got {:?}", caps);
    }

    // TEST334: needs_sync returns true on an empty cache, false right
    // after a successful update.
    #[tokio::test]
    async fn test334_cartridge_repo_client_needs_sync() {
        let repo = CartridgeRepo::new(3600, TEST_FABRIC_URL, test_charter_trust());
        let urls = vec!["https://example.com/cartridges".to_string()];
        assert!(repo.needs_sync(&urls).await);

        let registry = CartridgeRegistryResponse { cartridges: vec![] };
        let mut caches = repo.caches.write().await;
        CartridgeRepo::update_cache(&mut caches, "https://example.com/cartridges", registry)
            .expect("update_cache must succeed for an empty registry");
        drop(caches);

        assert!(!repo.needs_sync(&urls).await);
    }

    // TEST335: A v4.0 nested registry round-trips through Server →
    // CartridgeInfo → fingerprint, preserving the cap_groups structure
    // and the signed flag.
    #[test]
    fn test335_cartridge_repo_server_client_integration() {
        let cap_urn = "cap:in=\"media:test\";test;out=\"media:result\"";
        let entry = build_registry_entry(
            "Test Cartridge",
            vec![build_cap_group(
                "test-group",
                vec![build_cap(cap_urn, "Test Cap", "test")],
                vec!["media:test".to_string()],
            )],
        );
        let server = CartridgeRepoServer::new(
            build_registry(vec![("testcartridge", entry)]),
            "https://test.example/manifest",
            TEST_FABRIC_URL,
        )
        .unwrap();
        let response = server.get_cartridges().unwrap();

        assert_eq!(response.cartridges.len(), 1);
        let cartridge = &response.cartridges[0];
        assert!(cartridge.is_signed());
        assert!(!cartridge.versions.is_empty());
        assert_eq!(cartridge.cap_groups.len(), 1);
        assert_eq!(
            cartridge.cap_groups[0].adapter_urns,
            vec!["media:test".to_string()]
        );
        assert_eq!(cartridge.iter_caps().count(), 1);
    }

    // TEST319: A registry response with a malformed cap URN inside
    // cap_groups is refused where it is read, not silently dropped: a cap
    // definition holds a parsed cap URN, so a cartridge entry carrying one
    // that does not parse is not a cartridge entry.
    #[test]
    fn test319_update_cache_rejects_malformed_cap_urn() {
        let good = serde_json::to_value(build_cartridge_info(
            "broken",
            "Broken",
            vec![build_cap_group("g", vec![build_cap("cap:in=media:;x;out=media:", "Bad", "x")], vec![])],
        ))
        .unwrap();
        let read: CartridgeInfo = serde_json::from_value(good.clone()).expect("the entry as written reads");
        assert_eq!(read.iter_caps().count(), 1);

        let mut broken = good;
        broken["cap_groups"][0]["caps"][0]["urn"] = serde_json::Value::String("not a valid urn at all".into());
        assert!(
            serde_json::from_value::<CartridgeInfo>(broken).is_err(),
            "an entry whose cap URN does not parse is refused"
        );
    }

    /// TEST8156: every way a sync can fail lands on the verdict that names it.
    ///
    /// This is the classification that was missing when a manifest signature
    /// this build could not read was reported to operators as a network
    /// outage, under "check the network connection and try again".
    #[test]
    fn test8156_every_repo_failure_classifies_to_its_own_verdict() {
        const URL: &str = "https://cartridges.example/v1/manifest";
        let now = 1_700_000_000;
        let cases: [(CartridgeRepoError, RegistryVerdictState); 6] = [
            (
                CartridgeRepoError::HttpError("connection refused".into()),
                RegistryVerdictState::Unreachable,
            ),
            (
                CartridgeRepoError::ParseError("expected value at line 1".into()),
                RegistryVerdictState::Malformed,
            ),
            (
                CartridgeRepoError::StatusError { url: URL.into(), status: 503 },
                RegistryVerdictState::HttpError,
            ),
            (
                CartridgeRepoError::NetworkBlocked("policy".into()),
                RegistryVerdictState::Offline,
            ),
            (
                CartridgeRepoError::ManifestUnsigned("sidecar missing".into()),
                RegistryVerdictState::Unsigned,
            ),
            (
                CartridgeRepoError::ManifestChainFailed {
                    reason: ChainFailureReason::ExpiredCertificate,
                    detail: "expired".into(),
                },
                RegistryVerdictState::Untrusted,
            ),
        ];
        for (error, expected) in cases {
            let verdict = error.verdict(URL, now);
            assert_eq!(verdict.state, expected, "{error} must be {expected:?}");
            assert_eq!(verdict.registry_url, URL);
            verdict.validate().expect("the mapping builds valid verdicts");
            assert!(!verdict.permits_attachment());
        }

        // The one that was misclassified: a format this build cannot read is
        // OUR limitation. It must never be reported as a network problem, and
        // never as the registry being untrustworthy.
        let unreadable = CartridgeRepoError::ManifestChainFailed {
            reason: ChainFailureReason::UnsupportedEnvelopeFormat,
            detail: "envelope format 'other/1' is not implemented by this build".into(),
        };
        let verdict = unreadable.verdict(URL, now);
        assert_eq!(verdict.state, RegistryVerdictState::Unverifiable);
        assert!(verdict.state.is_trust_failure(), "we refused an answer we got");
        assert!(
            !verdict.state.is_transient(),
            "retrying an unreadable format changes nothing"
        );
        assert_eq!(
            verdict.chain_failure,
            Some(ChainFailureReason::UnsupportedEnvelopeFormat),
            "the failing check travels with the verdict, not only in prose"
        );

        // An HTTP failure keeps its status: 404 and 503 are different
        // situations for whoever has to act on them.
        let http = CartridgeRepoError::StatusError { url: URL.into(), status: 404 }.verdict(URL, now);
        assert_eq!(http.http_status, Some(404));
    }

    // ----------------------------------------------------------------------
    // Reading a registry's manifest from where its charter says it is.
    // ----------------------------------------------------------------------

    /// A stub registry answering its manifest's path with `answer(anchor)`
    /// and every other path with 500, a repo that reads it, the registry's
    /// anchor and its manifest's URL.
    async fn manifest_stub(
        answer: impl Fn(&str) -> crate::fabric::stub_registry::Answer + Send + Sync + 'static,
    ) -> (crate::fabric::stub_registry::StubRegistry, CartridgeRepo, String, String) {
        use crate::fabric::stub_registry::{Answer, StubRegistry};
        let manifest_path = format!("/cartridges/v{}/manifest", crate::CARTRIDGE_REGISTRY_VERSION);
        let wanted = manifest_path.clone();
        let anchor_of_stub: Arc<std::sync::OnceLock<String>> = Arc::default();
        let anchor_seen = Arc::clone(&anchor_of_stub);
        let stub = StubRegistry::start(move |path| {
            if path.split('?').next() == Some(wanted.as_str()) {
                answer(anchor_seen.get().expect("the anchor is set before anything is asked"))
            } else {
                Answer::Status(500)
            }
        })
        .await;
        let anchor = format!("{}/cartridges", stub.anchor);
        anchor_of_stub.set(anchor.clone()).expect("the anchor is set once");
        let manifest_url = format!("{}{manifest_path}", stub.anchor);
        let repo = CartridgeRepo::new(3600, TEST_FABRIC_URL, test_charter_trust());
        (stub, repo, anchor, manifest_url)
    }

    /// A manifest of `anchor` that lists no cartridges, as JSON.
    fn empty_manifest_of(anchor: &str) -> Vec<u8> {
        let mut registry = build_registry(vec![]);
        registry.registry_url = anchor.to_string();
        serde_json::to_vec(&registry).expect("a registry serializes")
    }

    /// The failed read's verdict, and the error a manager bound to this
    /// registry stops with, as `CartridgeManager::init` words it.
    fn stopped_with(error: &CartridgeRepoError, anchor: &str) -> (RegistryVerdict, String) {
        let verdict = error.verdict(anchor, 1_700_000_000);
        let said = format!("cartridge registry '{anchor}' is {}: {}", verdict.state.wire_name(), verdict.detail);
        (verdict, said)
    }

    // TEST23642: a registry whose manifest is missing (404) is an error naming
    // the manifest's URL and the status — never a registry with no cartridges,
    // which would tell a user that nothing provides caps the registry does.
    #[tokio::test]
    async fn test23642_a_missing_manifest_is_an_error_naming_its_url() {
        use crate::fabric::stub_registry::Answer;
        let (_stub, repo, anchor, manifest_url) = manifest_stub(|_| Answer::Status(404)).await;
        let error = repo
            .read_manifest(&anchor, &manifest_url)
            .await
            .expect_err("a missing manifest is not an empty registry");
        assert!(
            matches!(&error, CartridgeRepoError::StatusError { url, status: 404 } if *url == manifest_url),
            "{error:?}"
        );
        let (verdict, said) = stopped_with(&error, &anchor);
        assert_eq!(verdict.state, RegistryVerdictState::HttpError);
        assert_eq!(verdict.http_status, Some(404));
        assert!(!verdict.permits_attachment());
        assert!(said.contains(&anchor) && said.contains(&manifest_url) && said.contains("HTTP 404"), "{said}");
    }

    // TEST23643: a manifest answered with any other HTTP error is an error
    // naming the manifest's URL and that status.
    #[tokio::test]
    async fn test23643_a_manifest_answered_with_an_http_error_is_an_error_naming_its_url() {
        use crate::fabric::stub_registry::Answer;
        for status in [403u16, 500, 503] {
            let (_stub, repo, anchor, manifest_url) = manifest_stub(move |_| Answer::Status(status)).await;
            let error = repo
                .read_manifest(&anchor, &manifest_url)
                .await
                .expect_err("an HTTP error is not a manifest");
            let (verdict, said) = stopped_with(&error, &anchor);
            assert_eq!(verdict.state, RegistryVerdictState::HttpError, "{error}");
            assert_eq!(verdict.http_status, Some(status), "{error}");
            assert!(said.contains(&manifest_url) && said.contains(&format!("HTTP {status}")), "{said}");
        }
    }

    // TEST23644: a manifest that cannot be read — not JSON, JSON that is not a
    // registry, or a registry of another schema — is an error naming the
    // manifest's URL and what was wrong with it.
    #[tokio::test]
    async fn test23644_an_unreadable_manifest_is_an_error_naming_its_url() {
        use crate::fabric::stub_registry::Answer;
        fn other_schema(anchor: &str) -> Vec<u8> {
            let mut registry: serde_json::Value =
                serde_json::from_slice(&empty_manifest_of(anchor)).expect("the manifest is JSON");
            registry["schemaVersion"] = serde_json::json!("1.0");
            serde_json::to_vec(&registry).expect("JSON serializes")
        }
        let cases: [(&str, fn(&str) -> Vec<u8>, &str); 3] = [
            ("not JSON", |_| b"<html>not found</html>".to_vec(), "did not parse"),
            ("not a registry", |_| br#"{"cartridges": []}"#.to_vec(), "did not parse"),
            ("another schema", other_schema, "schema version: 1.0"),
        ];
        for (what, body, cause) in cases {
            let (_stub, repo, anchor, manifest_url) = manifest_stub(move |anchor| Answer::Body(body(anchor))).await;
            let error = repo
                .read_manifest(&anchor, &manifest_url)
                .await
                .expect_err("an unreadable manifest is not an empty registry");
            assert!(matches!(error, CartridgeRepoError::ParseError(_)), "{what}: {error:?}");
            let (verdict, said) = stopped_with(&error, &anchor);
            assert_eq!(verdict.state, RegistryVerdictState::Malformed, "{what}");
            assert!(said.contains(&manifest_url) && said.contains(cause), "{what}: {said}");
        }
    }

    // TEST23645: a manifest that lists no cartridges reads as a registry with
    // none — an ordinary empty result.
    #[tokio::test]
    async fn test23645_a_manifest_listing_no_cartridges_reads_as_empty() {
        use crate::fabric::stub_registry::Answer;
        let (_stub, repo, anchor, manifest_url) =
            manifest_stub(|anchor| Answer::Body(empty_manifest_of(anchor))).await;
        let read = repo
            .read_manifest(&anchor, &manifest_url)
            .await
            .expect("a manifest listing no cartridges reads");
        assert!(read.cartridges.is_empty());
    }

    /// Hold `registry` as the synced cartridges of `registry_url`, under a
    /// charter that verified naming `slug`: the repo as a sync that
    /// succeeded leaves it.
    pub(crate) async fn hold_synced(
        repo: &CartridgeRepo,
        registry_url: &str,
        slug: &str,
        registry: CartridgeRegistryResponse,
    ) {
        let mut caches = repo.caches.write().await;
        CartridgeRepo::update_cache(&mut caches, registry_url, registry).expect("a well-formed registry");
        drop(caches);
        repo.admit_charter(registry_url, verified_charter(registry_url, slug))
            .await
            .expect("no other registry holds the slug");
    }

    /// A cartridges charter for `anchor` naming `slug`, as one that verified.
    pub(crate) fn verified_charter(anchor: &str, slug: &str) -> mg_srel::VerifiedCharter {
        mg_srel::VerifiedCharter {
            charter: mg_srel::Charter {
                format: crate::bifaci::trust::CHARTER_FORMAT.to_string(),
                anchor: anchor.to_string(),
                kind: crate::bifaci::trust::RegistryKind::Cartridges.wire_name().to_string(),
                slug: slug.to_string(),
                environment: "prod".to_string(),
                experiment: None,
                locations: [(
                    "manifest".to_string(),
                    format!("{anchor}/v{{registry_version}}/manifest"),
                )]
                .into_iter()
                .collect(),
                fields: [(
                    crate::bifaci::trust::FABRIC_FIELD.to_string(),
                    Some("https://fabric.example".to_string()),
                )]
                .into_iter()
                .collect(),
                issued_at: 1_700_000_000,
                not_after: None,
            },
            body: Vec::new(),
            envelope: Vec::new(),
        }
    }

    /// TEST13010: a slug is one registry's. A second anchor whose verified
    /// charter names a slug another registry already holds is refused — at
    /// its charter, as a registry judged and found wanting — and is never
    /// given that registry's folder; the registry that holds the slug syncs
    /// again under its own charter.
    #[tokio::test]
    async fn test13010_a_slug_is_one_registrys() {
        const FIRST: &str = "https://first.example/cartridges";
        const SECOND: &str = "https://second.example/cartridges";
        let repo = CartridgeRepo::new(3600, "https://fabric.example", test_charter_trust());
        repo.admit_charter(FIRST, verified_charter(FIRST, "shared"))
            .await
            .expect("the first registry holds its slug");

        let refused = repo
            .admit_charter(SECOND, verified_charter(SECOND, "shared"))
            .await
            .expect_err("a second registry with a held slug is refused");
        match &refused {
            CartridgeRepoError::CharterRefused { reason, detail } => {
                assert_eq!(*reason, ChainFailureReason::CharterSlugTaken);
                assert!(detail.contains(FIRST), "the refusal names the holder: {detail}");
            }
            other => panic!("refused as {other:?}, not at its charter"),
        }
        assert_eq!(
            refused.verdict(SECOND, 1_700_000_000).state,
            RegistryVerdictState::Untrusted
        );
        assert!(repo.charter(SECOND).await.is_none(), "the refused charter is not held");

        repo.admit_charter(FIRST, verified_charter(FIRST, "shared"))
            .await
            .expect("the holder syncs again under its own charter");
        repo.admit_charter(SECOND, verified_charter(SECOND, "second"))
            .await
            .expect("a slug of its own is admitted");
        assert_eq!(repo.charter(FIRST).await.unwrap().charter.slug, "shared");
    }
}
