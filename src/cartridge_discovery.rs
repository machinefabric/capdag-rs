//! Shared cartridge discovery.
//!
//! The on-disk scan, the identity checks, what the host's policy says
//! ([`DiscoveryPolicy`]) and what it said when it greeted
//! ([`Greetings`]), that classify each installed cartridge version directory as
//! attachable (`Directory`) or `Incompatible`.
//!
//! A look ([`look`]) reads the folder and starts nothing. A cartridge that
//! nothing else refuses or holds back, and that has never greeted, is started
//! once to say what it can do, beside the looks ([`Greeter`]): it holds back
//! itself alone, and is decided as soon as it has greeted or has not
//! ([`Picture::decide`]). A bundled cartridge is not greeted: its build's signed
//! bundle manifest records what it would say, and its bytes are held to that
//! manifest when a host starts it. This is the single source of truth used by
//! BOTH:
//!
//! - the engine, for the bundled `bundled-cartridges/` tree next to its binary, and
//! - `unifloom-daemon`, for the user-installed cartridge tree.
//!
//! Keeping one implementation guarantees the two hosts accept exactly the same
//! cartridges and reject the rest with byte-identical verdicts. The host's
//! identity (channel / registry URL / fabric manifest version) is passed in via
//! [`DiscoveryIdentity`] rather than read from a compile-time constant, so the
//! same code serves a host built for any channel/registry.
//!
//! Managed layout (relative to the root passed to [`discover_cartridges`]):
//! `{root}/{slug}/v{cartridge_registry_version}/{channel}/{name}/{version}/cartridge.json`,
//! where `{slug}` is `dev` or a folder holding its registry's charter
//! (`charter.json` + `.sig`), named for the charter's slug.

use crate::bifaci::cartridge_json::CartridgeJson;
use crate::bifaci::cartridge_repo::CartridgeChannel;
use crate::bifaci::charter::RegistryFolder;
use mg_srel::CharterTrust;
use crate::bifaci::manifest::CapManifest;
use crate::bifaci::host_runtime::CARTRIDGE_START_TIMEOUT;
use crate::cartridge_greetings::{cap_urns, Greeted, GreetingKey, Greetings};
use crate::cartridge_versions::{held_version, with_record, HeldVersion};
use crate::bifaci::relay_switch::{CartridgeAttachmentError, CartridgeAttachmentErrorKind};
use crate::bifaci::relay_switch::CartridgeAddress;
use crate::formal::registry::standing as model;
use crate::CapGroup;
use std::path::{Path, PathBuf};
use tracing::{error, info};

/// The identity a host accepts cartridges for. A cartridge whose `cartridge.json`
/// diverges from this on channel, registry URL, registry scheme, or fabric
/// manifest version is surfaced as `Incompatible` — never hosted.
#[derive(Debug, Clone)]
pub struct DiscoveryIdentity {
    pub channel: CartridgeChannel,
    /// `Some(anchor)` for release/nightly hosts, `None` for dev hosts
    /// (cartridges then live under the reserved dev folder and any registry
    /// scheme is allowed).
    pub registry_url: Option<String>,
    /// The content label this host verifies registries under — the build's
    /// `MFR_SIGNING_ENVIRONMENT`. A registry folder whose charter states
    /// another environment is not this host's. `None` for a dev host.
    pub signing_environment: Option<String>,
    /// The roots registry folders' charters are verified against — the
    /// build's charter trust.
    pub charter_trust: CharterTrust,
    /// The moment charters are judged at, unix seconds: the caller's clock,
    /// carried rather than read here, as the bundle's proof is.
    pub now_unix: u64,
    pub fabric_manifest_version: u32,
    /// Cartridge registry regime version this host speaks (the baked
    /// [`crate::CARTRIDGE_REGISTRY_VERSION`]). It is an on-disk PATH level —
    /// cartridges live under `{slug}/v{cartridge_registry_version}/{channel}/…`
    /// — pinned like the channel, so a v1 host never scans a v2 cartridge tree.
    pub cartridge_registry_version: u32,
    /// What proves the bundled cartridges under the root being scanned.
    ///
    /// Carried rather than looked up, because verification is one act per
    /// discovery and because the caller is the only thing that knows what this
    /// root IS. A build's own `bundled-cartridges/` tree carries
    /// [`BundleProof::load`]'s answer; the operator's installed-cartridges
    /// directory carries [`BundleProof::none`], so a cartridge claiming to be
    /// bundled while sitting there is refused for exactly that reason instead
    /// of being hosted because nobody asked.
    pub bundle: crate::bifaci::bundle_manifest::BundleProof,
}

/// A discovered cartridge version directory, classified.
///
/// - `Directory` — passed every identity check, and its caps are known: from
///   its greeting, or, for a bundled cartridge, from its build's signed
///   bundle manifest. Its caps will be registered for dispatch.
/// - `Incompatible` — found on disk, and refused or held back. Caps never
///   enter the dispatch graph; surfaced with a structured `attachment_error` so
///   the UI can render the reason. This is the uniform surface for every
///   discovery-time rejection — no silent log-and-skip.
#[derive(Debug, Clone)]
pub enum DiscoveredCartridge {
    Directory {
        entry_point: PathBuf,
        /// The interpreter a script entry is started under, as its install
        /// recorded it ([`crate::CartridgeJson::interpreter`]); `None` for a
        /// program.
        interpreter: Option<PathBuf>,
        version_dir: PathBuf,
        id: String,
        channel: CartridgeChannel,
        registry_url: Option<String>,
        version: String,
        cap_groups: Vec<CapGroup>,
        /// The SHA-256 of its directory, part of its identity. Of a bundled
        /// cartridge, the one its build's signed bundle manifest records:
        /// discovery reads none of its bytes.
        sha256: String,
        /// It is a bundled cartridge: a host holds its directory to `sha256`
        /// each time it starts it
        /// ([`crate::bifaci::bundle_manifest::verify_content`]), and refuses to
        /// start one that was changed.
        bundled: bool,
        /// Its folder no longer holds these bytes: an update is taking its
        /// place. It serves for as long as its process runs, and is not started
        /// again.
        replaced: bool,
    },
    Incompatible {
        version_dir: PathBuf,
        id: String,
        channel: CartridgeChannel,
        registry_url: Option<String>,
        version: String,
        /// The SHA-256 of its directory; empty when the directory cannot be
        /// read.
        sha256: String,
        /// The caps the host knows it declares: those it said when these same
        /// bytes last greeted this host, or its build's record of them. Nothing
        /// is routed by them; they name the cartridge that would have served.
        declared_caps: Vec<crate::CapUrn>,
        error: CartridgeAttachmentError,
    },
}

/// An installed cartridge, as a policy is asked about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoundCartridge {
    pub version_dir: PathBuf,
    pub id: String,
    pub channel: CartridgeChannel,
    /// `None` for a dev cartridge, and for one whose registry cannot be told.
    pub registry_url: Option<String>,
    pub version: String,
    /// The SHA-256 of its directory; empty when the directory cannot be read.
    pub sha256: String,
    /// When its version directory came to be as it is on this machine, in Unix
    /// seconds, by the file system and not by what the package says; `None`
    /// when the file system does not tell. What a registry said before then
    /// says nothing of it ([`Listing::NotListed`]).
    pub arrived_unix_seconds: Option<i64>,
}

/// [`FoundCartridge::arrived_unix_seconds`] of `version_dir`. Unix keeps when a
/// directory last changed, which no installer can set; Windows when it was
/// made.
pub fn arrived(version_dir: &Path) -> Option<i64> {
    let held = std::fs::metadata(version_dir).ok()?;
    #[cfg(unix)]
    return Some(std::os::unix::fs::MetadataExt::ctime(&held));
    #[cfg(not(unix))]
    {
        let made = held.created().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?;
        i64::try_from(made.as_secs()).ok()
    }
}

/// What a cartridge's registry has said of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Listing {
    /// It lists this version. A dev cartridge has no registry to ask, and is
    /// listed.
    Listed,
    /// It has answered since the cartridge was installed, and does not list this
    /// version: why, as a person reads it.
    NotListed(String),
    /// No answer of it is held, or only one from before the cartridge was
    /// installed that does not list it: the cartridge is held back, not failed.
    NoAnswer(String),
}

/// What a host's owner knows of the cartridges installed that their folders do
/// not say. It is asked before a cartridge is started, in the order of these
/// methods, with what is on disk looked at between the first and the second;
/// the first that refuses decides. Each refusal is its message.
pub trait DiscoveryPolicy: Send + Sync {
    /// It is a copy of a cartridge the app itself brings.
    fn copy_of_own(&self, cartridge: &FoundCartridge) -> Option<String>;
    /// It is quarantined. `entry_point` is the program it starts.
    fn quarantined(&self, cartridge: &FoundCartridge, entry_point: &Path) -> Option<String>;
    /// The operator disabled it.
    fn disabled(&self, cartridge: &FoundCartridge) -> Option<String>;
    /// What its registry has said of it.
    fn listing(&self, cartridge: &FoundCartridge) -> Listing;
}

/// The policy of a tree nobody decides about: what is on disk, and the
/// greeting, decide alone. A build's own bundle has it, and the command's
/// installed cartridges, which the command asks a registry about when a run
/// needs one.
#[derive(Debug, Clone, Copy, Default)]
pub struct OpenPolicy;

impl DiscoveryPolicy for OpenPolicy {
    fn copy_of_own(&self, _: &FoundCartridge) -> Option<String> {
        None
    }
    fn quarantined(&self, _: &FoundCartridge, _: &Path) -> Option<String> {
        None
    }
    fn disabled(&self, _: &FoundCartridge) -> Option<String> {
        None
    }
    fn listing(&self, _: &FoundCartridge) -> Listing {
        Listing::Listed
    }
}

/// What a host holds a cartridge to before it attaches it, from what the
/// cartridge's `cartridge.json` says: the part of a host's identity that
/// [`admission`] reads.
#[derive(Debug, Clone, Copy)]
pub struct AttachTerms<'a> {
    pub channel: CartridgeChannel,
    pub fabric_manifest_version: u32,
    /// What proves a cartridge that says it was bundled; see
    /// [`DiscoveryIdentity::bundle`].
    pub bundle: &'a crate::bifaci::bundle_manifest::BundleProof,
}

impl DiscoveryIdentity {
    /// The identity a host looks at the cartridges installed for its user by. No
    /// build put any of them there, so one that says it came with a build is refused
    /// for that.
    pub fn of_installs(
        channel: CartridgeChannel,
        registry_url: Option<String>,
        fabric_manifest_version: u32,
        signing_environment: Option<String>,
        charter_trust: CharterTrust,
    ) -> Self {
        Self {
            channel,
            registry_url,
            fabric_manifest_version,
            cartridge_registry_version: crate::CARTRIDGE_REGISTRY_VERSION,
            signing_environment,
            charter_trust,
            now_unix: mg_srel::unix_now(),
            bundle: crate::bifaci::bundle_manifest::BundleProof::none(
                "the installed-cartridges directory is not a build's bundle, so nothing here \
                 can vouch for a cartridge that says it was bundled",
            ),
        }
    }

    /// The terms this host attaches cartridges on.
    pub fn attach_terms(&self) -> AttachTerms<'_> {
        AttachTerms {
            channel: self.channel,
            fabric_manifest_version: self.fabric_manifest_version,
            bundle: &self.bundle,
        }
    }
}

/// Why a host does not attach a cartridge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub kind: CartridgeAttachmentErrorKind,
    pub message: String,
}

impl Refusal {
    /// The refusal as the attachment error a roster carries.
    pub fn at(self, detected_at_unix_seconds: i64) -> CartridgeAttachmentError {
        CartridgeAttachmentError {
            kind: self.kind,
            message: self.message,
            detected_at_unix_seconds,
        }
    }
}

/// How a host attaches a cartridge it does not refuse.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Admission<'a> {
    /// Nothing vouches for its caps: the host learns them by starting it.
    Probe,
    /// A bundled cartridge, attached as its build's signed bundle manifest
    /// records it: its caps are the recorded ones, and a host holds its
    /// directory to the recorded hash each time it starts it
    /// ([`crate::bifaci::bundle_manifest::verify_content`]).
    Bundled(&'a crate::bifaci::bundle_manifest::BundledCartridge),
}

/// Whether, and how, a cartridge whose `cartridge.json` reads as `cj` is
/// attached under `terms`; the refusal when it is not.
///
/// The one rule every host decides by: discovery's roster (what
/// `capdag cartridge list`, the engine and the daemon show) and the command
/// line's run, which attaches the installed cartridge a cap needs, both call
/// it, so a cartridge one of them refuses is never run by the other.
///
/// It reads nothing on disk. A bundled cartridge is held to its build's
/// signed bundle manifest by what the manifest records about it, and its
/// bytes are held to the recorded hash when a host starts it.
pub fn admission<'a>(cj: &CartridgeJson, terms: &AttachTerms<'a>) -> Result<Admission<'a>, Refusal> {
    if cj.channel != terms.channel {
        return Err(Refusal {
            kind: CartridgeAttachmentErrorKind::Misplaced,
            message: format!(
                "Channel mismatch: cartridge declares '{}' but host is pinned to '{}'. Release and nightly artefacts must not mix.",
                cj.channel, terms.channel
            ),
        });
    }

    // NO registry pin: the host's baked registry does NOT restrict which
    // registries' cartridges are attached. A cartridge that records its
    // folder's anchor (checked when its cartridge.json was read, against a
    // charter that verified — and so an https anchor MachineFabric
    // chartered) from any registry present on disk is accepted; whether its
    // version is actually LISTED upstream is the verdict layer's call.

    if cj.fabric_manifest_version != terms.fabric_manifest_version {
        let ours = terms.fabric_manifest_version;
        // What to do differs by where the cartridge came from, told as every
        // host tells it: `installed_from: bundle` is the one provenance with
        // meaning, and otherwise a registry_url is a registry install and
        // none a dev cartridge. A bundled one means the build that bundled it
        // is wrong; a registry install is replaced from its registry, which a
        // host reading this manifest installs for it; a dev cartridge is
        // rebuilt.
        let bundled = cj.installed_from == Some(crate::bifaci::cartridge_json::CartridgeInstallSource::Bundle);
        let remedy = if bundled {
            "The build that bundled it is inconsistent: its bundle holds a cartridge for another fabric manifest.".to_string()
        } else if cj.registry_url.is_some() {
            "It needs an update from its registry.".to_string()
        } else {
            format!("Rebuild it with MFR_FABRIC_MANIFEST_VERSION={ours} and install it again.")
        };
        return Err(Refusal {
            kind: CartridgeAttachmentErrorKind::FabricManifestVersionMismatch,
            message: format!(
                "{} {} was installed for fabric manifest {}, and this host reads fabric manifest {ours}. {remedy}",
                cj.name, cj.version, cj.fabric_manifest_version
            ),
        });
    }

    // A bundled cartridge. A cartridge marked `installed_from: bundle` is
    // shipped INSIDE this build (the engine/daemon/capdag-CLI's own
    // bundled-cartridges/ tree), not user-installed, and has no upstream
    // registry to verify against — so it needs its own proof.
    //
    // ONE mechanism, on every platform: the build's signed bundle manifest,
    // verified against the roots this build bakes, by the same chain
    // verifier a registry manifest goes through. The proof was established
    // once when this host started (see `BundleProof`); here it is applied to
    // the cartridge in hand. Apple's signature still matters, and it is what
    // stops the operating system warning a user; it is not what decides
    // whether code runs here.
    //
    // The manifest records what a probe would learn — the caps the cartridge
    // advertises, and the fabric manifest version it was built for — so the
    // cartridge is attached from that record without being started or hashed.
    if cj.installed_from == Some(crate::bifaci::cartridge_json::CartridgeInstallSource::Bundle) {
        let recorded = terms.bundle.admit(&cj.name, &cj.version, cj.channel.as_str()).map_err(|reason| Refusal {
            kind: CartridgeAttachmentErrorKind::Misplaced,
            message: format!("bundled cartridge integrity check failed: {reason}"),
        })?;
        // cartridge.json is outside the hash, so what it says of the fabric
        // was checked above only as far as it goes: the signed record is
        // what is believed.
        if recorded.fabric_manifest_version != terms.fabric_manifest_version {
            return Err(Refusal {
                kind: CartridgeAttachmentErrorKind::FabricManifestVersionMismatch,
                message: format!(
                    "{} {} was built for fabric manifest {}, as its build's signed bundle manifest records, and this host reads fabric manifest {}. The build that bundled it is inconsistent: its bundle holds a cartridge for another fabric manifest.",
                    cj.name, cj.version, recorded.fabric_manifest_version, terms.fabric_manifest_version
                ),
            });
        }
        return Ok(Admission::Bundled(recorded));
    }

    Ok(Admission::Probe)
}

/// Whether the cartridge in `version_dir` stands where its `cartridge.json` says
/// it does, `{name}/{version}/`, its name read without regard to case; the
/// refusal when it does not. Discovery and a run both hold a cartridge to it.
pub fn placed(version_dir: &Path, cj: &CartridgeJson) -> Result<(), Refusal> {
    let named = |folder: Option<&std::ffi::OsStr>| folder.unwrap_or_default().to_string_lossy().into_owned();
    let (name, version) = (named(version_dir.parent().and_then(Path::file_name)), named(version_dir.file_name()));
    if in_its_own_folder(version_dir, &cj.name) && version == cj.version {
        return Ok(());
    }
    Err(Refusal {
        kind: CartridgeAttachmentErrorKind::Misplaced,
        message: format!(
            "its cartridge.json says it is {} {}, and its folder is that of {name} {version}. Install it again.",
            cj.name, cj.version
        ),
    })
}

/// Why a cartridge whose `cartridge.json` could not be read in the registry
/// folder `folder_slug` is not attached. A slug mismatch (its declared
/// `registry_url` is not this folder's anchor — a registry-defined url placed
/// under `dev/`, or a cartridge hand-copied between registry folders) is a
/// bad install context, distinct from an unreadable or garbage
/// `cartridge.json`.
pub fn unreadable(error: &crate::bifaci::cartridge_json::CartridgeJsonError, folder_slug: &str) -> Refusal {
    let kind = match error {
        crate::bifaci::cartridge_json::CartridgeJsonError::RegistryFolderMismatch { .. } => {
            CartridgeAttachmentErrorKind::Misplaced
        }
        _ => CartridgeAttachmentErrorKind::ManifestInvalid,
    };
    Refusal {
        kind,
        message: format!("cartridge.json failed to load in the registry folder '{folder_slug}': {error}"),
    }
}

/// The newest of a cartridge's installed version directories, by their
/// names, in the order the registry gives versions
/// ([`crate::bifaci::cartridge_repo::compare_versions`]: dotted numbers
/// compared as numbers, so `1.174.0` is newer than `1.99.0`). A host attaches
/// this one of a dev cartridge's versions, whatever it was built for: what a
/// developer installed last is what runs, or is refused by name.
pub fn newest_version_dir(version_dirs: &[PathBuf]) -> Option<&PathBuf> {
    fn name(dir: &Path) -> String {
        dir.file_name().unwrap_or_default().to_string_lossy().into_owned()
    }
    version_dirs
        .iter()
        .max_by(|a, b| crate::bifaci::cartridge_repo::compare_versions(&name(a), &name(b)))
}

/// The one of a cartridge's version directories a host shows, and runs when it
/// is admitted: in a registry's folder, the one [`held_version`] gives; in the
/// dev folder, or one whose charter does not verify, the newest.
fn shown_version_dir(version_dirs: &[PathBuf], folder: Option<&RegistryFolder>, pin: u32) -> Option<PathBuf> {
    match folder {
        Some(folder @ RegistryFolder::Chartered(_)) => held_version(version_dirs, folder, pin).map(|held| match held {
            HeldVersion::Runs(dir) | HeldVersion::Unreadable(dir) => dir,
            HeldVersion::OtherManifest { version_dir, .. } => version_dir,
        }),
        Some(RegistryFolder::Dev) | None => newest_version_dir(&with_record(version_dirs)).cloned(),
    }
}

impl DiscoveredCartridge {
    /// Its full identity.
    pub fn address(&self) -> CartridgeAddress {
        let (DiscoveredCartridge::Directory { registry_url, channel, id, version, sha256, .. }
        | DiscoveredCartridge::Incompatible { registry_url, channel, id, version, sha256, .. }) = self;
        CartridgeAddress {
            registry_url: registry_url.clone(),
            channel: *channel,
            id: id.clone(),
            version: version.clone(),
            sha256: sha256.clone(),
        }
    }

    pub fn version_dir(&self) -> &Path {
        let (DiscoveredCartridge::Directory { version_dir, .. } | DiscoveredCartridge::Incompatible { version_dir, .. }) = self;
        version_dir
    }

    /// It has greeted, or has not, and its folder has the hash `now` since: it is known
    /// by that, and a refused one by what it said.
    fn was_greeted(&mut self, now: String, greetings: &Greetings) {
        match self {
            Self::Directory { sha256, .. } => *sha256 = now,
            Self::Incompatible { sha256, declared_caps, .. } => {
                *declared_caps = greetings.declared(&now);
                *sha256 = now;
            }
        }
    }

    fn sha256(&self) -> &str {
        let (DiscoveredCartridge::Directory { sha256, .. } | DiscoveredCartridge::Incompatible { sha256, .. }) = self;
        sha256
    }

    /// The cartridge it is a version of.
    pub(crate) fn install(&self) -> (Option<String>, CartridgeChannel, String) {
        let CartridgeAddress { registry_url, channel, id, .. } = self.address();
        (registry_url, channel, id.to_lowercase())
    }

    /// Where it stands, as the model names it. Which of the other refusals it is
    /// decides nothing of what stays.
    fn standing(&self) -> model::Standing {
        let refused = |why| model::Standing::Refused { why };
        match self {
            DiscoveredCartridge::Directory { .. } => model::Standing::Attached,
            DiscoveredCartridge::Incompatible { error, .. } => match error.kind {
                CartridgeAttachmentErrorKind::AwaitsGreeting => model::Standing::HeldBack { awaits: model::HeldFor::Greeting },
                CartridgeAttachmentErrorKind::RegistryUnverified => model::Standing::HeldBack { awaits: model::HeldFor::Registry },
                CartridgeAttachmentErrorKind::HandshakeFailed => refused(model::RefusedFor::NoGreeting),
                CartridgeAttachmentErrorKind::Duplicate => refused(model::RefusedFor::Copy),
                CartridgeAttachmentErrorKind::Quarantined => refused(model::RefusedFor::Quarantined),
                CartridgeAttachmentErrorKind::Disabled => refused(model::RefusedFor::Disabled),
                CartridgeAttachmentErrorKind::NotListed => refused(model::RefusedFor::NotListed),
                CartridgeAttachmentErrorKind::Incompatible
                | CartridgeAttachmentErrorKind::ManifestInvalid
                | CartridgeAttachmentErrorKind::IdentityRejected
                | CartridgeAttachmentErrorKind::EntryPointMissing
                | CartridgeAttachmentErrorKind::Misplaced
                | CartridgeAttachmentErrorKind::FabricManifestVersionMismatch => refused(model::RefusedFor::Faulty),
            },
        }
    }

    /// Refuse it, when it is attached, keeping the names of what it can do.
    fn refuse(&mut self, error: CartridgeAttachmentError) {
        let DiscoveredCartridge::Directory { cap_groups, version_dir, .. } = &*self else { return };
        let (declared_caps, version_dir) = (cap_urns(cap_groups), version_dir.clone());
        let CartridgeAddress { registry_url, channel, id, version, sha256 } = self.address();
        *self = DiscoveredCartridge::Incompatible { version_dir, id, channel, registry_url, version, sha256, declared_caps, error };
    }

    /// Whether this is a registry's cartridge that was built for another
    /// fabric manifest than this host reads, and nothing else is wrong with
    /// it: it is installed, and needs an update for this host. A dev cartridge
    /// is its author's to build again, and a bundled one its build's fault.
    pub fn needs_update(&self) -> bool {
        match self {
            DiscoveredCartridge::Incompatible { error, registry_url, version_dir, .. } => {
                only_needs_update(error.kind, registry_url.as_deref(), version_dir)
            }
            DiscoveredCartridge::Directory { .. } => false,
        }
    }
}

/// [`DiscoveredCartridge::needs_update`], of a cartridge refused with `kind`.
fn only_needs_update(kind: CartridgeAttachmentErrorKind, registry_url: Option<&str>, version_dir: &Path) -> bool {
    kind == CartridgeAttachmentErrorKind::FabricManifestVersionMismatch
        && registry_url.is_some()
        && CartridgeJson::installed_from_in(version_dir)
            != Some(crate::bifaci::cartridge_json::CartridgeInstallSource::Bundle)
}

/// Where a copy of a cartridge came from, as one host sees it: what decides
/// which copy serves when a cartridge is on a machine several times.
pub use crate::formal::registry::serve::Source as CartridgeSource;

/// Where an installed cartridge came from, for a host whose own registry is
/// `ours`: `registry_url` is what its `cartridge.json` records, none for a dev
/// cartridge.
pub fn installed_source(registry_url: Option<&str>, ours: Option<&str>) -> CartridgeSource {
    match registry_url {
        None => CartridgeSource::Dev,
        Some(url) if Some(url) == ours => CartridgeSource::Registry,
        Some(_) => CartridgeSource::OtherRegistry,
    }
}

/// The copies a host uses, by their places in `sources`, the first to serve
/// first: dev cartridges, then the bundle's, then its own registry's, and
/// never another registry's. Copies from one source keep their order.
///
/// The one rule a run, a file's inspection and `capdag info` take a copy by,
/// decided by the proved model (`CapDAG.Registry.Serve.order`).
pub fn serving_order(sources: &[CartridgeSource]) -> Vec<usize> {
    crate::formal::registry::serve::order(sources.iter().cloned().collect()).iter().map(place).collect()
}

/// The copy that serves, by its place in `sources`; none when the host uses
/// none of them (`CapDAG.Registry.Serve.serves`).
pub fn serving(sources: &[CartridgeSource]) -> Option<usize> {
    crate::formal::registry::serve::serves(sources.iter().cloned().collect()).as_ref().map(place)
}

/// A place the model gave back, as an index into what it was given.
fn place(n: &lungo::Nat) -> usize {
    n.to_u64()
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or_else(|| panic!("the model gave back a place {n:?} that no list holds"))
}

/// Current wall-clock time as Unix seconds, for stamping
/// `CartridgeAttachmentError.detected_at_unix_seconds`. A pre-epoch clock
/// returns 0 (display-ordering only).
fn unix_seconds_now() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Probe a cartridge binary for its capability surface.
///
/// Spawns the binary, performs the bifaci HELLO handshake, parses the manifest,
/// returns its full `cap_groups` (caps + adapter_urns), then kills the process.
/// A binary that fails to spawn, fails HELLO, or returns an unparseable manifest
/// is an error — the caller surfaces it as `HandshakeFailed`. So is one that is
/// alive and has not greeted within the time a host gives a start
/// (`CARTRIDGE_START_TIMEOUT`): it is stopped.
///
/// A script entry is started under `interpreter`, the one its install
/// recorded ([`crate::CartridgeJson::interpreter`]).
pub async fn probe_cartridge_cap_groups(
    path: &Path,
    interpreter: Option<&Path>,
) -> anyhow::Result<Vec<CapGroup>> {
    let manifest = crate::bifaci::launch::greeted_manifest(path, interpreter, CARTRIDGE_START_TIMEOUT)
        .await
        .map_err(|e| anyhow::anyhow!("cartridge {path:?}: {e}"))?;
    advertised(&manifest).map_err(|e| anyhow::anyhow!("cartridge {path:?}: {e}"))
}

/// The caps of the manifest a cartridge greeted with.
fn advertised(manifest: &[u8]) -> anyhow::Result<Vec<CapGroup>> {
    let manifest = CapManifest::from_advertised(manifest).map_err(|e| {
        let preview = String::from_utf8_lossy(&manifest[..manifest.len().min(500)]);
        anyhow::anyhow!("invalid manifest ({e}): {preview}")
    })?;
    Ok(manifest.cap_groups)
}

/// Discover every cartridge under `{cartridges_root}/{slug}/{channel}/`, where
/// slug+channel come from `identity`, for one who wants one whole answer: a
/// [`look`], and then a wait for those that have never greeted, each of which is
/// started once. They are started together, and have [`CARTRIDGE_START_TIMEOUT`]
/// in all; one whose turn has not come by then is still held back for its
/// greeting. An empty/absent scan root is not an error — it yields an empty
/// roster. A real IO failure reading an existing scan root IS an error (it would
/// otherwise masquerade as "no cartridges installed").
pub async fn discover_cartridges(
    cartridges_root: &Path,
    identity: &DiscoveryIdentity,
    policy: &dyn DiscoveryPolicy,
    greetings: &Greetings,
) -> anyhow::Result<Vec<DiscoveredCartridge>> {
    discover_within(cartridges_root, identity, policy, greetings, CARTRIDGE_START_TIMEOUT).await
}

/// [`discover_cartridges`], giving the cartridges it starts `limit` in all.
async fn discover_within(
    cartridges_root: &Path,
    identity: &DiscoveryIdentity,
    policy: &dyn DiscoveryPolicy,
    greetings: &Greetings,
    limit: std::time::Duration,
) -> anyhow::Result<Vec<DiscoveredCartridge>> {
    let deadline = tokio::time::Instant::now() + limit;
    let mut from_the_start = true;
    'look: loop {
        let mut look = look(cartridges_root, identity, policy, greetings).await?;
        look.read_passed_over(greetings, &[]).await?;
        let mut picture = look.picture(&[], |_| false, greetings);
        loop {
            let to_greet = picture.to_greet();
            if to_greet.is_empty() || tokio::time::Instant::now() >= deadline {
                return Ok(picture.into_cartridges());
            }
            let mut replaced = false;
            for ended in greet_by(deadline, from_the_start, to_greet, greetings).await? {
                replaced |= ended.replaced();
                picture.greeted(&ended, greetings);
            }
            from_the_start = false;
            picture.decide(policy, greetings);
            if replaced {
                continue 'look;
            }
        }
    }
}

/// Start these, [`TOGETHER`] at a time, and wait for them until `deadline`. Gives
/// back how each ended that has greeted or has not: one that had less than its
/// time, since others had to end first or it is not `from_the_start`, and said
/// nothing in it, has not failed to greet.
async fn greet_by(
    deadline: tokio::time::Instant,
    from_the_start: bool,
    to_greet: Vec<Awaited>,
    greetings: &Greetings,
) -> anyhow::Result<Vec<Ended>> {
    let places = std::sync::Arc::new(tokio::sync::Semaphore::new(TOGETHER));
    let mut going = tokio::task::JoinSet::new();
    for awaited in to_greet {
        let places = places.clone();
        going.spawn(async move {
            let (_place, at_once) = match places.clone().try_acquire_owned() {
                Ok(place) => (Ok(place), from_the_start),
                Err(_) => (tokio::time::timeout_at(deadline, places.acquire_owned()).await.ok()?, false),
            };
            let came = awaited.greet(deadline.saturating_duration_since(tokio::time::Instant::now())).await;
            (at_once || !came.late).then_some((awaited, came.greeted))
        });
    }
    let mut ended = Vec::new();
    while let Some(came) = going.join_next().await {
        if let Some((awaited, greeted)) = came.map_err(|e| anyhow::anyhow!("greeting a cartridge did not finish: {e}"))? {
            ended.push(awaited.keep(greeted, greetings).await);
        }
    }
    Ok(ended)
}

/// What a look at the folder found: everything installed, each with where it
/// stands, those that have to greet first held back for it.
#[derive(Debug, Clone)]
pub struct Look {
    stands: Vec<Stands>,
    /// The version folders a newer one beside them is taken before.
    passed_over: Vec<PathBuf>,
    /// How many greetings had ended when it began: of one that ended since, it may
    /// have read other bytes than were there at the end.
    began: u64,
    /// The hashes of those passed over, where something that is kept of a greeting may
    /// have to be forgotten ([`Look::read_passed_over`]).
    passed: Option<std::collections::HashSet<String>>,
    /// The hashes the folders have now of those that keep the one they were decided
    /// under.
    written_in: Vec<String>,
}

/// What a host holds of what is installed: the last look, with what stood before
/// of a cartridge whose new artifact has not greeted yet, and what the greetings
/// since have decided.
#[derive(Debug, Clone, Default)]
pub struct Picture(Vec<Stands>);

/// Where one installed cartridge stands.
#[derive(Debug, Clone)]
struct Stands {
    now: DiscoveredCartridge,
    /// The install that was looked at, which `now` is unless what stood before goes on
    /// standing; `None` for a bundled one, and for one with a fault.
    install: Option<InstallMark>,
    /// What is decided of anew once it has greeted, while it has not.
    awaited: Option<Awaited>,
}

/// A look that found these, none of which has to greet.
impl From<Vec<DiscoveredCartridge>> for Look {
    fn from(found: Vec<DiscoveredCartridge>) -> Self {
        Self { stands: found.into_iter().map(|now| Stands { now, install: None, awaited: None }).collect(), passed_over: Vec::new(), began: 0, passed: None, written_in: Vec::new() }
    }
}

/// An installed cartridge that is to be started once, to say what it can do.
#[derive(Debug, Clone)]
pub struct Awaited {
    key: GreetingKey,
    found: FoundCartridge,
    cartridge: CartridgeJson,
    install: InstallMark,
}

/// What tells one install from every other: its version folder, and the
/// `cartridge.json` there and the program it is started as, as the file system has
/// them. What a cartridge writes beside itself, as it starts or as it serves, changes
/// its folder's hash, and is no other install.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct InstallMark {
    version_dir: PathBuf,
    /// `None` when there is none to read, which is no install.
    record: Option<FileMark>,
    entry_point: PathBuf,
    program: Option<FileMark>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct FileMark {
    /// The file's device and number there.
    file: (u64, u64),
    size: u64,
    modified: std::time::SystemTime,
}

impl FileMark {
    /// `None` when it cannot be read.
    fn of(path: &Path) -> Option<Self> {
        let read = || -> std::io::Result<Self> {
            let opened = std::fs::File::open(path)?;
            let held = opened.metadata()?;
            #[cfg(unix)]
            let file = {
                use std::os::unix::fs::MetadataExt;
                (held.dev(), held.ino())
            };
            #[cfg(windows)]
            let file = {
                use std::os::windows::io::AsRawHandle;
                use windows_sys::Win32::Storage::FileSystem::{GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION};
                // SAFETY: a zeroed structure is valid, and the handle is open.
                let mut said: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
                if unsafe { GetFileInformationByHandle(opened.as_raw_handle() as _, &mut said) } == 0 {
                    return Err(std::io::Error::last_os_error());
                }
                let number = u64::from(said.nFileIndexHigh) << 32 | u64::from(said.nFileIndexLow);
                (u64::from(said.dwVolumeSerialNumber), number)
            };
            Ok(Self { file, size: held.len(), modified: held.modified()? })
        };
        read().ok()
    }
}

impl InstallMark {
    fn record_in(version_dir: &Path) -> Option<FileMark> {
        FileMark::of(&version_dir.join("cartridge.json"))
    }

    /// The install in `version_dir` whose program is `entry_point`, its record being
    /// `record`.
    fn new(version_dir: &Path, record: Option<FileMark>, entry_point: PathBuf) -> Self {
        Self { version_dir: version_dir.to_path_buf(), record, program: FileMark::of(&entry_point), entry_point }
    }

    /// The one that is in `version_dir` now.
    fn of(version_dir: &Path, entry_point: &Path) -> Self {
        Self::new(version_dir, Self::record_in(version_dir), entry_point.to_path_buf())
    }

    /// Whether it is the one that is there now.
    fn still_there(&self) -> bool {
        self.record.is_some() && self.program.is_some() && *self == Self::of(&self.version_dir, &self.entry_point)
    }
}

/// How the greeting of a cartridge ended for its folder.
#[derive(Debug, Clone)]
pub struct Ended {
    install: InstallMark,
    /// The hash its folder has now, under which what came of it is kept; `None`
    /// where another install has landed there, of which it says nothing.
    now: Option<String>,
}

impl Ended {
    /// Nothing is kept: another install has landed in the folder, and its host
    /// has to look again.
    pub fn replaced(&self) -> bool {
        self.now.is_none()
    }
}

/// What came of starting one.
struct Came {
    greeted: Greeted,
    /// It did not greet in the time it was given.
    late: bool,
}

/// What stood before of a cartridge, for a look to keep: what it was, and whether
/// its folder still holds its bytes.
pub struct Former {
    was: DiscoveredCartridge,
    there: bool,
}

/// Look at every cartridge under `{cartridges_root}/{slug}/{channel}/`. Of each
/// the version the host takes is validated against `identity` and asked of
/// `policy`; `greetings` says what it can do. Nothing is started, so this waits
/// for no cartridge.
pub async fn look(
    cartridges_root: &Path,
    identity: &DiscoveryIdentity,
    policy: &dyn DiscoveryPolicy,
    greetings: &Greetings,
) -> anyhow::Result<Look> {
    if !cartridges_root.is_dir() {
        return Ok(Look::from(Vec::new()));
    }
    let began = greetings.ended();
    let mut scanned: Vec<Scanned> = Vec::new();
    let mut passed_over: Vec<PathBuf> = Vec::new();

    // Scan EVERY registry folder present on disk — full macOS parity. The
    // host's baked `identity.registry_url` does NOT restrict which folders are
    // scanned; each folder is opened through the charter stored in it, and
    // each cartridge is validated in place against that folder (the charter
    // rule in `read_from_dir`), so a registry-
    // installed cartridge (under its registry's slug), the reserved `dev/` slot
    // (unpublished user cartridges, null registry_url), and the engine's bundled
    // cartridges (under the build's registry slug, `installed_from: "bundle"`,
    // proven against this build's signed bundle manifest) all coexist and load
    // together. The
    // channel folder IS still pinned to the host's channel — release and nightly
    // artefacts never mix. Registry-listing validation (is this version listed
    // upstream?) is the verdict layer's job, applied after discovery.
    let slug_entries = std::fs::read_dir(cartridges_root)
        .map_err(|e| anyhow::anyhow!("{} cannot be read: {}", cartridges_root.display(), e))?;

    for slug_entry in slug_entries {
        let slug_entry = slug_entry.map_err(|e| {
            anyhow::anyhow!("{} cannot be read: {}", cartridges_root.display(), e)
        })?;
        let slug_dir = slug_entry.path();
        if !slug_dir.is_dir() {
            let file_name = slug_dir.file_name().unwrap_or_default().to_string_lossy();
            // The bundle manifest and its signature live here by design; a
            // warning about them on every startup would train an operator to
            // ignore the one that means something.
            if file_name != ".DS_Store"
                && !crate::bifaci::bundle_manifest::is_manifest_file(&file_name)
            {
                error!(path = %slug_dir.display(), "Unmanaged file in cartridges root — only registry-slug / dev directories belong here");
            }
            continue;
        }
        // The folder is what its stored charter proves, never what its name
        // says. A folder whose charter is missing or refused still has its
        // cartridges surfaced — each as misplaced, with the charter's reason —
        // so the operator sees what is there and why none of it runs.
        let folder = RegistryFolder::open(
            &slug_dir,
            &identity.charter_trust,
            identity.signing_environment.as_deref(),
            identity.now_unix,
        )
        .map_err(|e| e.to_string());
        // `{slug}/v{cartridge_registry_version}/{channel}/…` — the registry
        // regime version is an on-disk level pinned to the host's version (like
        // the channel), so a v1 host never scans a v2 cartridge tree.
        let scan_root = slug_dir
            .join(format!("v{}", identity.cartridge_registry_version))
            .join(identity.channel.as_str());
        if !scan_root.is_dir() {
            // This slug has no subtree for the host's (version, channel) — skip.
            continue;
        }
        scan_channel_root(&scan_root, &folder, identity, &mut scanned, &mut passed_over)?;
    }
    // In the order of their folders, which a file system lists in any: a host
    // announces them in the order they are found, and is asked in that order.
    scanned.sort_by(|left, right| left.version_dir.cmp(&right.version_dir));

    // Each one's hash, which is part of what it is. A bundled cartridge's is the
    // one its build recorded.
    let dirs = scanned
        .iter()
        .map(|found| match &found.on_disk {
            Ok(OnDisk { recorded: Some(recorded), .. }) => Err(recorded.sha256.clone()),
            _ => Ok(found.version_dir.clone()),
        })
        .collect();
    let mut hashes = together(dirs, "hashing a cartridge", |dir: Result<PathBuf, String>| async move {
        match dir {
            Err(recorded) => Ok(recorded),
            Ok(dir) => tokio::task::spawn_blocking(move || {
                crate::bifaci::cartridge_json::hash_cartridge_directory(&dir).map_err(|e| e.to_string())
            })
            .await
            .unwrap_or_else(|e| Err(e.to_string())),
        }
    })
    .await?;

    // An install that was decided by what it said stays what it is, whatever it has
    // written beside itself since: it keeps its hash. What it said is known by the one
    // its folder has now as well, for a host that starts after this one.
    // A copy of it is one of the bytes it is known by, those or these.
    let as_they_are = originals(&scanned, &hashes);
    let mut written_in = Vec::new();
    for (found, hash) in scanned.iter().zip(&mut hashes) {
        let (Ok(OnDisk { cartridge, recorded: None, install }), Ok(now)) = (&found.on_disk, &mut *hash) else { continue };
        let Some(decided) = greetings.decided_under(install).filter(|decided| decided != now) else { continue };
        let key = |sha256: &str| GreetingKey {
            sha256: sha256.to_string(),
            entry: cartridge.entry.clone(),
            interpreter: cartridge.interpreter.clone(),
        };
        if let Some(said @ Greeted::Said(_)) = greetings.of(&key(&decided)) {
            greetings.keep(key(now), said);
            written_in.push(std::mem::replace(now, decided));
        }
    }

    // Decided, in the scan's order.
    let originals = originals(&scanned, &hashes).into_iter().zip(as_they_are).map(|(one, other)| one.or(other));
    let mut stands: Vec<Stands> = scanned
        .into_iter()
        .zip(hashes)
        .zip(originals)
        .map(|((found, sha256), original)| {
            let (found, on_disk) = found.asked(sha256);
            decide(found, on_disk, original, policy, greetings)
        })
        .collect();
    refuse_twins(&mut stands);
    Ok(Look { stands, passed_over, began, passed: None, written_in })
}

impl Look {
    /// Read which bytes the versions have that are passed over for a newer beside them,
    /// so that [`Look::picture`] can have `greetings` forget the cartridges that no
    /// installed version is of, and none of `formers`. They are read only when something
    /// is held that none of the others is.
    pub async fn read_passed_over(&mut self, greetings: &Greetings, formers: &[Former]) -> anyhow::Result<()> {
        self.passed = None;
        if greetings.hashes().is_subset(&self.hashes(formers)) {
            return Ok(());
        }
        let passed_over = together(self.passed_over.clone(), "hashing a cartridge", |dir: PathBuf| async move {
            tokio::task::spawn_blocking(move || crate::bifaci::cartridge_json::hash_cartridge_directory(&dir).ok()).await.ok().flatten()
        });
        self.passed = Some(passed_over.await?.into_iter().flatten().collect());
        Ok(())
    }

    /// The hashes of what it took, and of `formers`.
    fn hashes(&self, formers: &[Former]) -> std::collections::HashSet<String> {
        let stood = formers.iter().map(|former| &former.was);
        let taken = self.stands.iter().map(|stands| &stands.now).chain(stood).map(|cartridge| cartridge.sha256().to_string());
        taken.chain(self.written_in.iter().cloned()).collect()
    }

    /// What `picture` held of the cartridges that have to greet first, of whatever
    /// version, each with whether its folder still holds it: the install it was decided
    /// as, or its bytes.
    pub async fn formers(&self, picture: &Picture, greetings: &Greetings) -> anyhow::Result<Vec<Former>> {
        let awaited: Vec<_> = self.stands.iter().filter(|stands| stands.awaited.is_some()).map(|stands| stands.now.install()).collect();
        let formers: Vec<DiscoveredCartridge> =
            picture.0.iter().map(|stands| stands.now.clone()).filter(|was| awaited.contains(&was.install())).collect();
        let with_marks = formers
            .into_iter()
            .map(|was: DiscoveredCartridge| {
                let same_install = match &was {
                    DiscoveredCartridge::Directory { entry_point, version_dir, sha256, .. } => {
                        greetings.decided_under(&InstallMark::of(version_dir, entry_point)).as_ref() == Some(sha256)
                    }
                    DiscoveredCartridge::Incompatible { .. } => false,
                };
                (was, same_install)
            })
            .collect();
        together(with_marks, "hashing a cartridge", |(was, same_install): (DiscoveredCartridge, bool)| async move {
            if same_install {
                return Former { was, there: true };
            }
            let (dir, sha256) = (was.version_dir().to_path_buf(), was.sha256().to_string());
            let held = tokio::task::spawn_blocking(move || crate::bifaci::cartridge_json::hash_cartridge_directory(&dir));
            let there = held.await.is_ok_and(|held| held.is_ok_and(|held| held == sha256));
            Former { was, there }
        })
        .await
    }

    /// The picture after this look. What stood before of a cartridge goes on
    /// standing while its new artifact has not greeted, where the model says so
    /// (`CapDAG.Registry.Standing.formerStays`); `runs` says whether a cartridge's
    /// process runs. An install whose greeting has ended since the look began is known
    /// by the hash its folder had then; what `greetings` holds of no installed cartridge
    /// is forgotten in the same step, so that nothing that has just been kept is.
    pub fn picture(mut self, formers: &[Former], runs: impl Fn(&CartridgeAddress) -> bool, greetings: &Greetings) -> Picture {
        for stands in &mut self.stands {
            let Some(install) = &stands.install else { continue };
            if let Some(now) = greetings.ended_since(install, self.began) {
                if let Some(awaited) = &mut stands.awaited {
                    awaited.now_hashes(&now);
                }
                stands.now.was_greeted(now, greetings);
            }
        }
        if let Some(passed) = self.passed.take() {
            greetings.retain(&self.hashes(formers).into_iter().chain(passed).collect());
        }
        let stays = |stands: Stands| {
            // Each that stood is asked about: a refused copy of it, in another
            // folder, is one of them.
            let stays = |former: &&Former| {
                let same = former.was.address() == stands.now.address();
                let callable = former.there || runs(&former.was.address());
                former.was.install() == stands.now.install()
                    && model::former_stays(Some(former.was.standing()), same, callable, stands.now.standing())
            };
            let Some(former) = formers.iter().find(stays) else {
                return stands;
            };
            let mut now = former.was.clone();
            if let DiscoveredCartridge::Directory { replaced, .. } = &mut now {
                *replaced = !former.there;
            }
            Stands { now, install: stands.install, awaited: stands.awaited }
        };
        Picture(self.stands.into_iter().map(stays).collect())
    }
}

impl Picture {
    /// Everything installed, each with where it stands.
    pub fn cartridges(&self) -> Vec<DiscoveredCartridge> {
        self.0.iter().map(|stands| stands.now.clone()).collect()
    }

    /// The cartridges that are to be started once, to say what they can do.
    pub fn to_greet(&self) -> Vec<Awaited> {
        // The same bytes, in two folders, are greeted once.
        let mut keys = std::collections::HashSet::new();
        self.0.iter().filter_map(|stands| stands.awaited.clone()).filter(|awaited| keys.insert(awaited.key.clone())).collect()
    }

    /// Know the folder of a cartridge that was greeted by the hash it has now,
    /// whichever it had when this looked at it. One that was refused or held back
    /// meanwhile is named for what it said, by `greetings`. Returns whether there was
    /// one such, which is not decided anew.
    pub fn greeted(&mut self, ended: &Ended, greetings: &Greetings) -> bool {
        let Some(now) = &ended.now else { return false };
        let mut named = false;
        for stands in self.0.iter_mut().filter(|stands| stands.install.as_ref() == Some(&ended.install)) {
            match &mut stands.awaited {
                Some(awaited) => awaited.now_hashes(now),
                None => {
                    stands.now.was_greeted(now.clone(), greetings);
                    named = true;
                }
            }
        }
        named
    }

    fn into_cartridges(self) -> Vec<DiscoveredCartridge> {
        self.0.into_iter().map(|stands| stands.now).collect()
    }

    /// Decide of those whose greeting has come since: by what it came to, and by
    /// what `policy` says now. Nothing on disk is read again. Returns whether any
    /// was decided.
    pub fn decide(&mut self, policy: &dyn DiscoveryPolicy, greetings: &Greetings) -> bool {
        let mut decided = false;
        for stands in &mut self.0 {
            let Some(awaited) = stands.awaited.take_if(|awaited| greetings.of(&awaited.key).is_some()) else {
                continue;
            };
            let on_disk = Ok(OnDisk { cartridge: awaited.cartridge, recorded: None, install: awaited.install });
            *stands = decide(awaited.found, on_disk, None, policy, greetings);
            decided = true;
        }
        if decided {
            refuse_twins(&mut self.0);
        }
        decided
    }

    /// Refuse the attached cartridges that `which` picks, for `why`. Returns
    /// whether there was one.
    pub fn refuse(&mut self, which: impl Fn(&DiscoveredCartridge) -> bool, why: &CartridgeAttachmentError) -> bool {
        let mut refused = false;
        for stands in &mut self.0 {
            if matches!(stands.now, DiscoveredCartridge::Directory { .. }) && which(&stands.now) {
                stands.now.refuse(why.clone());
                refused = true;
            }
        }
        refused
    }
}

impl Awaited {
    /// Start it, and hear what it can do, or why it does not say, within `limit`.
    async fn greet(&self, limit: std::time::Duration) -> Came {
        use crate::bifaci::launch::{greeted_manifest, NotGreeted};
        let entry_point = self.entry_point();
        let interpreter = self.cartridge.interpreter_path();
        let said = greeted_manifest(&entry_point, interpreter.as_deref(), limit).await;
        let late = matches!(said, Err(NotGreeted::Late(_)));
        let greeted = match said.map_err(Into::into).and_then(|manifest| advertised(&manifest)) {
            Ok(cap_groups) => Greeted::Said(cap_groups),
            Err(e) => {
                // Whoever shows what is installed says so, and why.
                info!(cartridge = %self.found.version_dir.display(), error = %e, "an installed cartridge did not greet");
                Greeted::Failed { message: e.to_string(), at_unix_seconds: unix_seconds_now() }
            }
        };
        Came { greeted, late }
    }

    /// Its folder has this hash now.
    fn now_hashes(&mut self, sha256: &str) {
        self.key.sha256 = sha256.to_string();
        self.found.sha256 = sha256.to_string();
    }

    /// The program it is started as.
    fn entry_point(&self) -> PathBuf {
        self.cartridge.resolve_entry_point(&self.found.version_dir)
    }

    /// Keep what came of its greeting, for the bytes its folder has by now: it may
    /// have written beside itself as it started, a cache or a log, and would
    /// otherwise be another one to the next look, and be started again. Of an
    /// install that has landed there meanwhile it says nothing, and nothing is kept.
    async fn keep(&self, greeted: Greeted, greetings: &Greetings) -> Ended {
        let install = self.install.clone();
        let now = tokio::task::spawn_blocking(move || {
            let now = crate::bifaci::cartridge_json::hash_cartridge_directory(&install.version_dir).ok()?;
            // The record is looked at after the bytes, so that an install that lands
            // while they are read is seen.
            install.still_there().then_some(now)
        })
        .await
        .expect("hashing a cartridge does not panic");
        if let Some(now) = &now {
            greetings.keep_of(self.install.clone(), GreetingKey { sha256: now.clone(), ..self.key.clone() }, greeted);
        }
        Ended { install: self.install.clone(), now }
    }
}

/// Who is told of each start a [`Greeter`] makes, by the program it starts: for a
/// host that a cartridge it greets may bring down, and that has to be able to say
/// which did. Nobody is, by default.
pub trait GreetingWatch: Send + Sync {
    /// Whether it is to be started while no other is.
    fn greets_alone(&self, _entry_point: &Path) -> bool {
        false
    }
    /// It is about to be started.
    fn greets(&self, _entry_point: &Path) {}
    /// It has greeted, or has been given up.
    fn greeted(&self, _entry_point: &Path) {}
}

/// Nobody is told of a start.
pub struct Unwatched;

impl GreetingWatch for Unwatched {}

/// Starts cartridges that have never greeted, beside everything else: up to
/// eight at the same time, each with [`CARTRIDGE_START_TIMEOUT`] to say what it
/// can do. Nothing ends one under way or waits for it, and it is not started a
/// second time meanwhile, whatever it writes in its folder. An install that lands
/// there is another one, and waits for nothing.
#[derive(Clone)]
pub struct Greeter {
    watch: std::sync::Arc<dyn GreetingWatch>,
    turns: std::sync::Arc<std::sync::Mutex<Turns>>,
    limit: std::time::Duration,
}

#[derive(Default)]
struct Turns {
    waiting: Vec<Waiting>,
    under_way: Vec<UnderWay>,
    /// The one under way is started while no other is.
    one_alone: bool,
}

/// One that has been started, and the bytes it was started as.
#[derive(PartialEq)]
struct UnderWay {
    install: InstallMark,
    key: GreetingKey,
}

impl Turns {
    /// Whether `awaited` is being started: that install, whatever bytes its folder has
    /// by now, or the same bytes in another folder, which are greeted once.
    fn starts(&self, awaited: &Awaited) -> bool {
        self.under_way.iter().any(|one| {
            one.install == awaited.install
                || one.key == awaited.key && one.install.version_dir != awaited.install.version_dir
        })
    }
}

/// One that waits for its turn.
struct Waiting {
    awaited: Awaited,
    alone: bool,
    greetings: std::sync::Arc<Greetings>,
    ended: std::sync::Arc<dyn Fn(Ended) + Send + Sync>,
}

impl Default for Greeter {
    fn default() -> Self {
        Self::watched_by(std::sync::Arc::new(Unwatched))
    }
}

impl Greeter {
    /// One that tells `watch` of each start.
    pub fn watched_by(watch: std::sync::Arc<dyn GreetingWatch>) -> Self {
        Self { watch, turns: Default::default(), limit: CARTRIDGE_START_TIMEOUT }
    }

    /// Start those of `awaited` that `greetings` does not hold, and no others: one
    /// that waits for its turn and is not among them, since it was disabled or
    /// taken away, is not started. What each comes to is kept in `greetings`, and
    /// then `ended` is called.
    pub fn greet(
        &self,
        awaited: Vec<Awaited>,
        greetings: &std::sync::Arc<Greetings>,
        ended: impl Fn(Ended) + Send + Sync + 'static,
    ) {
        let ended: std::sync::Arc<dyn Fn(Ended) + Send + Sync> = std::sync::Arc::new(ended);
        let waiting: Vec<Waiting> = awaited
            .into_iter()
            .map(|awaited| {
                let alone = self.watch.greets_alone(&awaited.entry_point());
                Waiting { awaited, alone, greetings: greetings.clone(), ended: ended.clone() }
            })
            .collect();
        self.turns().waiting = waiting;
        self.start_waiting();
    }

    /// Start as many as may be: those to be started alone first, each while no
    /// other is.
    fn start_waiting(&self) {
        let mut turns = self.turns();
        // One under way may have ended since these were asked for.
        let waiting = std::mem::take(&mut turns.waiting);
        turns.waiting =
            waiting.into_iter().filter(|one| !turns.starts(&one.awaited) && one.greetings.of(&one.awaited.key).is_none()).collect();
        while !turns.waiting.is_empty() && !turns.one_alone && turns.under_way.len() < TOGETHER {
            let alone = turns.waiting.iter().position(|one| one.alone);
            if alone.is_some() && !turns.under_way.is_empty() {
                return;
            }
            turns.one_alone = alone.is_some();
            let one = turns.waiting.remove(alone.unwrap_or(0));
            turns.under_way.push(UnderWay { install: one.awaited.install.clone(), key: one.awaited.key.clone() });
            tokio::spawn(self.clone().start(one));
        }
    }

    async fn start(self, one: Waiting) {
        let entry_point = one.awaited.entry_point();
        self.watch.greets(&entry_point);
        let came = one.awaited.greet(self.limit).await;
        self.watch.greeted(&entry_point);
        let ended = one.awaited.keep(came.greeted, &one.greetings).await;
        {
            let mut turns = self.turns();
            let this = UnderWay { install: one.awaited.install.clone(), key: one.awaited.key.clone() };
            turns.under_way.retain(|other| *other != this);
            turns.one_alone = false;
        }
        (one.ended)(ended);
        self.start_waiting();
    }

    fn turns(&self) -> std::sync::MutexGuard<'_, Turns> {
        self.turns.lock().expect("the turns of the greetings are never poisoned")
    }
}

/// How many cartridges are hashed, and how many greeted, at the same time.
const TOGETHER: usize = 8;

/// A cartridge the scan came to, with what its folder says of it.
struct Scanned {
    version_dir: PathBuf,
    id: String,
    channel: CartridgeChannel,
    registry_url: Option<String>,
    version: String,
    on_disk: Result<OnDisk, CartridgeAttachmentError>,
}

impl Scanned {
    /// Its full identity, its directory's hash being `sha256`.
    fn address(&self, sha256: &str) -> CartridgeAddress {
        CartridgeAddress {
            registry_url: self.registry_url.clone(),
            channel: self.channel,
            id: self.id.clone(),
            version: self.version.clone(),
            sha256: sha256.to_string(),
        }
    }
}

impl Scanned {
    /// The cartridge as a policy is asked of it, and what is on disk, with its
    /// directory's hash or why it has none.
    fn asked(self, hashed: Result<String, String>) -> (FoundCartridge, Result<OnDisk, CartridgeAttachmentError>) {
        let Scanned { version_dir, id, channel, registry_url, version, on_disk } = self;
        let on_disk = match (&hashed, on_disk) {
            (Err(why), Ok(_)) => {
                info!(dir = %version_dir.display(), error = %why, "cartridge directory cannot be hashed — surfacing as incompatible");
                let message = format!("Cartridge directory not hashable at '{}': {why}", version_dir.display());
                Err(because(CartridgeAttachmentErrorKind::EntryPointMissing, message))
            }
            (_, on_disk) => on_disk,
        };
        let found = FoundCartridge {
            arrived_unix_seconds: arrived(&version_dir),
            version_dir,
            id,
            channel,
            registry_url,
            version,
            sha256: hashed.unwrap_or_default(),
        };
        (found, on_disk)
    }
}

/// A cartridge with no fault on disk.
#[derive(Debug)]
struct OnDisk {
    cartridge: CartridgeJson,
    /// A bundled one's record in its build's signed bundle manifest.
    recorded: Option<crate::bifaci::bundle_manifest::BundledCartridge>,
    /// Its install, as it was before it was read.
    install: InstallMark,
}

/// Run `work` over `items` on tasks of their own, [`TOGETHER`] at a time, and
/// give back what each came to, in their order.
async fn together<T, R, F, W>(items: Vec<T>, what: &str, work: W) -> anyhow::Result<Vec<R>>
where
    T: Send + 'static,
    R: Send + 'static,
    F: std::future::Future<Output = R> + Send + 'static,
    W: Fn(T) -> F,
{
    let places = std::sync::Arc::new(tokio::sync::Semaphore::new(TOGETHER));
    let mut going = Vec::with_capacity(items.len());
    for item in items {
        let (places, work) = (places.clone(), work(item));
        going.push(tokio::spawn(async move {
            let _place = places.acquire_owned().await.expect("the places are never closed");
            work.await
        }));
    }
    let mut came_to = Vec::with_capacity(going.len());
    for task in going {
        came_to.push(task.await.map_err(|e| anyhow::anyhow!("{what} did not finish: {e}"))?);
    }
    Ok(came_to)
}

/// What a person is told of a cartridge that is being started for the first time.
const AWAITS_GREETING: &str = "It is being started for the first time, to see what it can do.";

/// Where a cartridge stands, by the proved model (`CapDAG.Registry.Standing.standingOf`),
/// from what is on disk, what `policy` says and what `greetings` holds of it.
/// `original` is the installed one it is a copy of.
fn decide(
    asked: FoundCartridge,
    on_disk: Result<OnDisk, CartridgeAttachmentError>,
    original: Option<PathBuf>,
    policy: &dyn DiscoveryPolicy,
    greetings: &Greetings,
) -> Stands {
    // Everything asked is asked here, and the model says what decides.
    let copy = policy.copy_of_own(&asked).or_else(|| original.map(|original| copied(&asked, &original)));
    let (sound, fault) = match on_disk {
        Ok(sound) => (Some(sound), None),
        Err(fault) => (None, Some(fault)),
    };
    let entry_point = sound.as_ref().map(|sound| sound.cartridge.resolve_entry_point(&asked.version_dir));
    let quarantined = entry_point.as_ref().and_then(|entry_point| policy.quarantined(&asked, entry_point));
    let disabled = policy.disabled(&asked);
    let listing = policy.listing(&asked);
    let key = sound.as_ref().map(|sound| GreetingKey {
        sha256: asked.sha256.clone(),
        entry: sound.cartridge.entry.clone(),
        interpreter: sound.cartridge.interpreter.clone(),
    });
    let greeted = match &sound {
        Some(OnDisk { recorded: Some(recorded), .. }) => Some(Greeted::Said(recorded.cap_groups.clone())),
        Some(OnDisk { recorded: None, .. }) => key.as_ref().and_then(|key| greetings.of(key)),
        None => None,
    };
    let standing = model::standing_of(model::CartridgeFacts {
        copy: copy.is_some(),
        faulty: fault.is_some(),
        quarantined: quarantined.is_some(),
        disabled: disabled.is_some(),
        voucher: match &listing {
            Listing::Listed => model::CartridgeVoucher::Registry { held: Some(model::RegistryListing::Listed) },
            Listing::NotListed(_) => model::CartridgeVoucher::Registry { held: Some(model::RegistryListing::NotListed) },
            Listing::NoAnswer(_) => model::CartridgeVoucher::Registry { held: None },
        },
        greeting: match &greeted {
            Some(Greeted::Said(_)) => model::CartridgeGreeting::Greeted,
            Some(Greeted::Failed { .. }) => model::CartridgeGreeting::Failed,
            None => model::CartridgeGreeting::NotYet,
        },
    });

    if let (Some(OnDisk { recorded: None, install, .. }), Some(Greeted::Said(_))) = (&sound, &greeted) {
        greetings.decided(install.clone(), &asked.sha256);
    }

    let install = sound.as_ref().filter(|sound| sound.recorded.is_none()).map(|sound| sound.install.clone());
    const SAID: &str = "the model refuses for what it was told";
    let declared_caps = match &greeted {
        Some(Greeted::Said(cap_groups)) => cap_urns(cap_groups),
        _ => greetings.declared(&asked.sha256),
    };
    let mut awaited = None;
    let error = match standing {
        model::Standing::Attached => {
            let OnDisk { cartridge, recorded, .. } = sound.expect("a cartridge with a fault is never attached");
            let Some(Greeted::Said(cap_groups)) = greeted else { unreachable!("one that is attached has said what it can do") };
            let now = DiscoveredCartridge::Directory {
                entry_point: entry_point.expect("one with no fault names its entry"),
                interpreter: cartridge.interpreter_path(),
                version_dir: asked.version_dir,
                id: asked.id,
                channel: asked.channel,
                registry_url: asked.registry_url,
                version: asked.version,
                cap_groups,
                sha256: asked.sha256,
                bundled: recorded.is_some(),
                replaced: false,
            };
            return Stands { now, install, awaited: None };
        }
        model::Standing::HeldBack { awaits: model::HeldFor::Registry } => match listing {
            Listing::NoAnswer(message) => because(CartridgeAttachmentErrorKind::RegistryUnverified, message),
            Listing::Listed | Listing::NotListed(_) => unreachable!("held back only for want of an answer"),
        },
        model::Standing::HeldBack { awaits: model::HeldFor::Greeting } => {
            let OnDisk { cartridge, install, .. } = sound.expect("a cartridge with a fault is never greeted");
            let key = key.expect("a cartridge with a fault is never greeted");
            awaited = Some(Awaited { key, found: asked.clone(), cartridge, install });
            because(CartridgeAttachmentErrorKind::AwaitsGreeting, AWAITS_GREETING.to_string())
        }
        model::Standing::Refused { why } => match why {
            model::RefusedFor::Copy => because(CartridgeAttachmentErrorKind::Duplicate, copy.expect(SAID)),
            model::RefusedFor::Faulty => fault.expect(SAID),
            model::RefusedFor::Quarantined => because(CartridgeAttachmentErrorKind::Quarantined, quarantined.expect(SAID)),
            model::RefusedFor::Disabled => because(CartridgeAttachmentErrorKind::Disabled, disabled.expect(SAID)),
            model::RefusedFor::NotListed => match listing {
                Listing::NotListed(message) => because(CartridgeAttachmentErrorKind::NotListed, message),
                Listing::Listed | Listing::NoAnswer(_) => unreachable!("{SAID}"),
            },
            model::RefusedFor::NoGreeting => match greeted {
                Some(Greeted::Failed { message, at_unix_seconds }) => CartridgeAttachmentError {
                    kind: CartridgeAttachmentErrorKind::HandshakeFailed,
                    message,
                    detected_at_unix_seconds: at_unix_seconds,
                },
                Some(Greeted::Said(_)) | None => unreachable!("{SAID}"),
            },
        },
    };
    let now = DiscoveredCartridge::Incompatible {
        version_dir: asked.version_dir,
        id: asked.id,
        channel: asked.channel,
        registry_url: asked.registry_url,
        version: asked.version,
        sha256: asked.sha256,
        declared_caps,
        error,
    };
    Stands { now, install, awaited }
}

/// An attachment error of now.
fn because(kind: CartridgeAttachmentErrorKind, message: String) -> CartridgeAttachmentError {
    CartridgeAttachmentError { kind, message, detected_at_unix_seconds: unix_seconds_now() }
}

/// What a copy of an installed cartridge is told.
fn copied(copy: &FoundCartridge, original: &Path) -> String {
    format!(
        "{} {} is installed in {}, and there is a copy of it in {}. Remove the copy.",
        copy.id,
        copy.version,
        original.display(),
        copy.version_dir.display()
    )
}

/// Whether `version_dir` is under the folder a cartridge `id` is installed in,
/// `{id}/{version}/`.
pub(crate) fn in_its_own_folder(version_dir: &Path, id: &str) -> bool {
    version_dir.parent().and_then(Path::file_name).is_some_and(|folder| folder.to_string_lossy().eq_ignore_ascii_case(id))
}

/// For each cartridge the scan came to, the folder of the installed one it is a
/// copy of: one of the same full identity, which stands in the folder of its
/// name where this one does not.
fn originals(scanned: &[Scanned], hashes: &[Result<String, String>]) -> Vec<Option<PathBuf>> {
    let identities: Vec<Option<CartridgeAddress>> =
        scanned.iter().zip(hashes).map(|(found, sha256)| Some(found.address(sha256.as_ref().ok()?))).collect();
    let mut placed = std::collections::HashMap::new();
    for (found, identity) in scanned.iter().zip(&identities) {
        if let Some(identity) = identity.as_ref().filter(|_| in_its_own_folder(&found.version_dir, &found.id)) {
            placed.entry(identity).or_insert(&found.version_dir);
        }
    }
    scanned
        .iter()
        .zip(&identities)
        .map(|(found, identity)| {
            if in_its_own_folder(&found.version_dir, &found.id) {
                return None;
            }
            placed.get(identity.as_ref()?).map(|original| (*original).clone())
        })
        .collect()
}

/// Of `cartridges`, by their full identities, those that share theirs with
/// another (`CapDAG.Registry.Standing.twinsOf`), each with what it is refused
/// with. `place` says where the one at an index is.
///
/// A call is addressed to a cartridge by its identity, so two of one identity
/// cannot be addressed apart, and neither is attached.
pub(crate) fn twins(cartridges: &[CartridgeAddress], place: impl Fn(usize) -> String) -> Vec<(usize, String)> {
    let twins: Vec<usize> =
        model::twins_of(cartridges.iter().map(|cartridge| cartridge.to_string()).collect()).iter().map(self::place).collect();
    twins
        .iter()
        .map(|&at| {
            let places: Vec<String> =
                twins.iter().filter(|&&other| cartridges[other] == cartridges[at]).map(|&other| place(other)).collect();
            let message = format!(
                "cartridge {} is on this host {} times ({}): a call is addressed to a cartridge \
                 by its identity, so none of them is attached; remove all but one",
                cartridges[at],
                places.len(),
                places.join(", ")
            );
            (at, message)
        })
        .collect()
}

/// Refuse the twins among what is attached.
fn refuse_twins(stands: &mut [Stands]) {
    let attached: Vec<usize> = stands
        .iter()
        .enumerate()
        .filter(|(_, stands)| matches!(stands.now, DiscoveredCartridge::Directory { .. }))
        .map(|(at, _)| at)
        .collect();
    let addresses: Vec<CartridgeAddress> = attached.iter().map(|&at| stands[at].now.address()).collect();
    for (twin, message) in twins(&addresses, |at| stands[attached[at]].now.version_dir().display().to_string()) {
        stands[attached[twin]].now.refuse(because(CartridgeAttachmentErrorKind::Duplicate, message));
    }
}

/// Scan one `{slug}/{channel}/` root: classify each cartridge name directory's
/// newest version against the host identity and the registry folder it sits
/// under. `folder` is that folder, opened through its charter — or why it
/// could not be — passed to `read_from_dir` so the charter rule (folder's
/// anchor ⇔ `registry_url`) is enforced per cartridge. Appends results to
/// `scanned`, and the other versions of each to `passed_over`.
fn scan_channel_root(
    scan_root: &Path,
    folder: &Result<RegistryFolder, String>,
    identity: &DiscoveryIdentity,
    scanned: &mut Vec<Scanned>,
    passed_over: &mut Vec<PathBuf>,
) -> anyhow::Result<()> {
    let name_entries = std::fs::read_dir(scan_root)
        .map_err(|e| anyhow::anyhow!("{} cannot be read: {}", scan_root.display(), e))?;

    for entry in name_entries {
        let entry = entry
            .map_err(|e| anyhow::anyhow!("{} cannot be read: {}", scan_root.display(), e))?;
        let name_dir = entry.path();

        if !name_dir.is_dir() {
            let file_name = name_dir.file_name().unwrap_or_default().to_string_lossy();
            if file_name != ".DS_Store" {
                error!(path = %name_dir.display(), "Unmanaged file in {{slug}}/{{channel}}/ — only cartridge name directories belong here");
            }
            continue;
        }

        let sub_entries = match std::fs::read_dir(&name_dir) {
            Ok(e) => e,
            Err(e) => {
                error!(dir = %name_dir.display(), error = %e, "Cannot read cartridge name directory");
                continue;
            }
        };

        let mut version_dirs: Vec<PathBuf> = Vec::new();
        for sub_entry in sub_entries.flatten() {
            let sub_path = sub_entry.path();
            if sub_path.is_dir() {
                version_dirs.push(sub_path);
            } else {
                let file_name = sub_path.file_name().unwrap_or_default().to_string_lossy();
                if file_name != ".DS_Store" {
                    error!(path = %sub_path.display(), "Unmanaged file inside cartridge name directory — only version directories belong here");
                }
            }
        }

        if version_dirs.is_empty() {
            error!(dir = %name_dir.display(), "Cartridge name directory contains no version subdirectories");
            continue;
        }

        // Of a registry's cartridge, the newest version built for this host's
        // own fabric manifest, as a run takes it.
        let version_dir = &shown_version_dir(&version_dirs, folder.as_ref().ok(), identity.fabric_manifest_version)
            .expect("checked non-empty above");
        passed_over.extend(version_dirs.iter().filter(|dir| *dir != version_dir).cloned());

        let path_derived_name = name_dir
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "unknown".to_string());
        let path_derived_version = version_dir
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "unknown".to_string());

        let detected_at = unix_seconds_now();

        // `read_from_dir` enforces the charter rule against the folder the
        // cartridge ACTUALLY sits in: its declared `registry_url` must be the
        // folder's anchor. A non-null registry_url under `dev/`, or another
        // registry's anchor, fails here as misplaced — surfaced incompatible
        // and logged, never hosted. A null registry_url is valid only under
        // the reserved `dev/` folder. A folder with no charter that verifies
        // makes every cartridge in it misplaced, for the charter's reason.
        let opened = match folder {
            Ok(opened) => opened,
            Err(reason) => {
                info!(dir = %version_dir.display(), reason = %reason, "registry folder has no charter that verifies — surfacing as incompatible");
                scanned.push(Scanned {
                    version_dir: version_dir.clone(),
                    id: path_derived_name.clone(),
                    channel: identity.channel,
                    registry_url: None,
                    version: path_derived_version.clone(),
                    on_disk: Err(CartridgeAttachmentError {
                        kind: CartridgeAttachmentErrorKind::Misplaced,
                        message: format!(
                            "the registry folder {} has no charter that verifies: {reason}",
                            scan_root.parent().and_then(Path::parent).unwrap_or(scan_root).display()
                        ),
                        detected_at_unix_seconds: detected_at,
                    }),
                });
                continue;
            }
        };
        // Before it is read, so that an install that lands meanwhile is seen.
        let record = InstallMark::record_in(version_dir);
        let cj = match CartridgeJson::read_from_dir(version_dir, opened) {
            Ok(cj) => cj,
            Err(e) => {
                info!(dir = %version_dir.display(), folder = %opened.slug(), error = %e, "cartridge.json invalid or mis-placed — surfacing as incompatible");
                scanned.push(Scanned {
                    version_dir: version_dir.clone(),
                    id: path_derived_name.clone(),
                    channel: identity.channel,
                    // Its record does not say; the folder it is in does.
                    registry_url: opened.anchor().map(str::to_string),
                    version: path_derived_version.clone(),
                    on_disk: Err(unreadable(&e, opened.slug()).at(detected_at)),
                });
                continue;
            }
        };

        let install = InstallMark::new(version_dir, record, cj.resolve_entry_point(version_dir));
        let on_disk = match placed(version_dir, &cj).and_then(|()| admission(&cj, &identity.attach_terms())) {
            Err(refused) => {
                // Whoever shows the cartridges says so.
                info!(cartridge = %version_dir.display(), name = %cj.name, version = %cj.version, reason = %refused.message, "cartridge refused — surfacing as incompatible");
                Err(refused.at(detected_at))
            }
            // A bundled cartridge is neither started nor hashed here: its
            // build's signed bundle manifest records the caps a probe would
            // learn, and a host holds its bytes to the recorded hash when it
            // starts it, which is when they are about to run.
            Ok(Admission::Bundled(recorded)) => {
                Ok(OnDisk { cartridge: cj.clone(), recorded: Some(recorded.clone()), install })
            }
            Ok(Admission::Probe) => Ok(OnDisk { cartridge: cj.clone(), recorded: None, install }),
        };
        scanned.push(Scanned {
            version_dir: version_dir.clone(),
            id: cj.name,
            channel: cj.channel,
            registry_url: cj.registry_url,
            version: cj.version,
            on_disk,
        });
    }

    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::bifaci::stand_in::{self, Step, PACE};
    use std::fs;
    use tempfile::tempdir;

    // Real charters, signed by the workspace's test preparation
    // (`capdag-signing-fixtures`): a registry
    // folder is only what its stored charter proves, so these tests store
    // real ones rather than naming folders.
    const ROOT_A: &str = include_str!("../tests/fixtures/nocommit/signing/root_a.pubkey");
    const ROOT_B: &str = include_str!("../tests/fixtures/nocommit/signing/root_b.pubkey");
    const ROOT_C: &str = include_str!("../tests/fixtures/nocommit/signing/root_c.pubkey");
    const META: &str = include_str!("../tests/fixtures/nocommit/signing/meta.json");
    const CHARTER: &[u8] = include_bytes!("../tests/fixtures/nocommit/signing/charter-cartridges.json");
    const CHARTER_SIG: &[u8] =
        include_bytes!("../tests/fixtures/nocommit/signing/charter-cartridges.json.sig");
    /// The anchor and slug the fixture charter states.
    const ANCHOR: &str = "https://registry.example/cartridges";
    const SLUG: &str = "example-cartridges";

    /// What a host with no policy of its own, that none has greeted yet, finds.
    async fn discovered(root: &Path, identity: &DiscoveryIdentity) -> anyhow::Result<Vec<DiscoveredCartridge>> {
        discover_cartridges(root, identity, &OpenPolicy, &Greetings::default()).await
    }

    pub(crate) fn fixture_trust() -> CharterTrust {
        crate::bifaci::trust::charter_trust_from(&[ROOT_A, ROOT_B, ROOT_C]).expect("the fixture roots are keys")
    }

    /// A moment inside the fixtures' validity.
    fn fixture_now() -> u64 {
        let meta: serde_json::Value = serde_json::from_str(META).unwrap();
        meta["issued_at"].as_u64().unwrap() + 86_400
    }

    /// Store the fixture charter in `{root}/{folder}`, as an installer does.
    fn store_charter(root: &Path, folder: &str) {
        let verified = crate::bifaci::charter::verify(
            CHARTER,
            CHARTER_SIG,
            &fixture_trust(),
            &mg_srel::CharterExpectation {
                anchor: Some(ANCHOR),
                kind: crate::bifaci::trust::RegistryKind::Cartridges.wire_name(),
                environment: Some("prod"),
            },
            fixture_now(),
        )
        .expect("the fixture charter verifies");
        mg_srel::store(&verified, &root.join(folder)).unwrap();
    }

    fn nightly_dev_identity() -> DiscoveryIdentity {
        DiscoveryIdentity {
            channel: CartridgeChannel::Nightly,
            registry_url: None,
            fabric_manifest_version: 1,
            cartridge_registry_version: crate::CARTRIDGE_REGISTRY_VERSION,
            signing_environment: Some("prod".to_string()),
            charter_trust: fixture_trust(),
            now_unix: fixture_now(),
            // A root that ships no bundle. Every test below that is not ABOUT
            // the bundle scans a tree nothing built, so a cartridge claiming to
            // be bundled there is in the wrong place — which is what this says.
            bundle: crate::bifaci::bundle_manifest::BundleProof::none(
                "this directory is not a build's bundle",
            ),
        }
    }

    /// An identity whose bundled cartridges are proven by `manifest`.
    ///
    /// The manifest is built in memory rather than signed, because what is
    /// under test here is what discovery DOES with a proof. That the proof is
    /// only ever obtained by verifying a real signature is
    /// `bundle_manifest`'s own tests' business, against a real committed chain
    /// — splitting it that way is what keeps either half from being tested
    /// against a stub of the other.
    fn bundled_identity(
        manifest: crate::bifaci::bundle_manifest::BundleManifest,
    ) -> DiscoveryIdentity {
        DiscoveryIdentity {
            bundle: crate::bifaci::bundle_manifest::BundleProof::Verified(Box::new(manifest)),
            ..nightly_dev_identity()
        }
    }

    /// Lay down `{root}/{slug}/v{CARTRIDGE_REGISTRY_VERSION}/{channel_folder}/{name}/{version}/`
    /// — the version level pins to the host build's registry version, exactly
    /// where `discover_cartridges` scans. When `cartridge_json` is `Some`, also
    /// write it plus an executable `entry` binary so `read_from_dir` accepts the
    /// directory and discovery reaches its own identity checks.
    fn install_fixture(
        root: &Path,
        slug: &str,
        channel_folder: &str,
        name: &str,
        version: &str,
        cartridge_json: Option<&str>,
        entry: &str,
    ) {
        let dir = root
            .join(slug)
            .join(format!("v{}", crate::CARTRIDGE_REGISTRY_VERSION))
            .join(channel_folder)
            .join(name)
            .join(version);
        fs::create_dir_all(&dir).unwrap();
        if let Some(json) = cartridge_json {
            fs::write(dir.join("cartridge.json"), json).unwrap();
            let entry_path = dir.join(entry);
            fs::write(&entry_path, b"#!/bin/sh\nexit 0\n").unwrap();
            // The execute bit is POSIX's, and `std::os::unix` does not exist on
            // Windows — a module-level `use` of it failed the whole crate's
            // test build there with `cannot find 'unix' in 'os'`, so a guest
            // could not compile capdag at all. Gated the way the sibling case
            // at the bottom of this file already gates it.
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&entry_path, fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
    }

    fn dev_cartridge_json(channel: &str, fabric_manifest_version: u32) -> String {
        format!(
            r#"{{"name":"cart","version":"1.0.0","channel":"{channel}","registry_url":null,"entry":"cart","installed_at":"2024-01-01T00:00:00Z","fabric_manifest_version":{fabric_manifest_version}}}"#
        )
    }

    fn expect_incompatible(out: &[DiscoveredCartridge], kind: CartridgeAttachmentErrorKind) {
        assert_eq!(out.len(), 1, "expected exactly one discovered entry");
        match &out[0] {
            DiscoveredCartridge::Incompatible { error, .. } => {
                assert_eq!(
                    error.kind, kind,
                    "wrong attachment-error kind: {}",
                    error.message
                );
            }
            other => panic!("expected Incompatible({kind:?}), got {other:?}"),
        }
    }

    // TEST0090: Absent scan root yields empty roster
    #[tokio::test]
    async fn test0090_absent_scan_root_yields_empty_roster() {
        let root = tempdir().unwrap();
        let out = discovered(root.path(), &nightly_dev_identity())
            .await
            .unwrap();
        assert!(
            out.is_empty(),
            "no install tree must be an empty roster, not an error"
        );
    }

    // TEST0091: Missing cartridge json is manifest invalid
    #[tokio::test]
    async fn test0091_missing_cartridge_json_is_manifest_invalid() {
        let root = tempdir().unwrap();
        install_fixture(root.path(), "dev", "nightly", "cart", "1.0.0", None, "cart");
        let out = discovered(root.path(), &nightly_dev_identity())
            .await
            .unwrap();
        expect_incompatible(&out, CartridgeAttachmentErrorKind::ManifestInvalid);
    }

    // TEST0092: Channel mismatch is bad installation
    #[tokio::test]
    async fn test0092_channel_mismatch_is_misplaced() {
        let root = tempdir().unwrap();
        // Declares release but lives under nightly/ — host is nightly.
        let json = dev_cartridge_json("release", 1);
        install_fixture(
            root.path(),
            "dev",
            "nightly",
            "cart",
            "1.0.0",
            Some(&json),
            "cart",
        );
        let out = discovered(root.path(), &nightly_dev_identity())
            .await
            .unwrap();
        expect_incompatible(&out, CartridgeAttachmentErrorKind::Misplaced);
    }

    // TEST0094: Fabric manifest mismatch is flagged
    #[tokio::test]
    async fn test0094_fabric_manifest_mismatch_is_flagged() {
        let root = tempdir().unwrap();
        let json = dev_cartridge_json("nightly", 999);
        install_fixture(
            root.path(),
            "dev",
            "nightly",
            "cart",
            "1.0.0",
            Some(&json),
            "cart",
        );
        let out = discovered(root.path(), &nightly_dev_identity())
            .await
            .unwrap();
        expect_incompatible(
            &out,
            CartridgeAttachmentErrorKind::FabricManifestVersionMismatch,
        );
    }

    // TEST1907: a cartridge's installed version is its newest, dotted numbers
    // compared as numbers: 1.174.414 is newer than 1.99.0, though it sorts
    // before it as text. Discovery shows that version, and a run uses it.
    #[tokio::test]
    async fn test1907_the_newest_version_is_chosen_by_number_not_text() {
        let dirs: Vec<PathBuf> = ["1.99.0", "1.174.414", "1.9.12", "1.174.9"]
            .iter()
            .map(|v| PathBuf::from("cart").join(v))
            .collect();
        assert_eq!(
            newest_version_dir(&dirs),
            Some(&PathBuf::from("cart").join("1.174.414"))
        );
        assert_eq!(newest_version_dir(&[]), None);

        let root = tempdir().unwrap();
        for (version, manifest) in [("1.99.0", 1), ("1.174.414", 999)] {
            let json = format!(
                r#"{{"name":"cart","version":"{version}","channel":"nightly","registry_url":null,"entry":"cart","installed_at":"2024-01-01T00:00:00Z","fabric_manifest_version":{manifest}}}"#
            );
            install_fixture(root.path(), "dev", "nightly", "cart", version, Some(&json), "cart");
        }
        let out = discovered(root.path(), &nightly_dev_identity())
            .await
            .unwrap();
        // 1.174.414 is the one shown, and it is stamped for another manifest,
        // so the cartridge is refused rather than 1.99.0 being probed.
        let [DiscoveredCartridge::Incompatible { version, error, .. }] = out.as_slice() else {
            panic!("expected the newest version, refused; got {out:?}");
        };
        assert_eq!(version, "1.174.414");
        assert_eq!(error.kind, CartridgeAttachmentErrorKind::FabricManifestVersionMismatch);
    }

    // TEST7501: of a registry cartridge's versions a host takes the newest built for
    // its own fabric manifest, whatever lies beside it, so hosts of two manifests
    // share a folder; where all are for other manifests it shows the newest, as in
    // need of an update.
    #[tokio::test]
    async fn test7501_a_host_takes_the_newest_version_of_its_own_manifest() {
        async fn shown(manifests: &[(&str, u32)]) -> DiscoveredCartridge {
            let root = tempdir().unwrap();
            store_charter(root.path(), SLUG);
            for (version, manifest) in manifests {
                let json = registry_cartridge_json(ANCHOR, "nightly", *manifest)
                    .replace(r#""version":"1.0.0""#, &format!(r#""version":"{version}""#));
                install_fixture(root.path(), SLUG, "nightly", "cart", version, Some(&json), "cart");
            }
            let mut out = discovered(root.path(), &nightly_dev_identity()).await.unwrap();
            assert_eq!(out.len(), 1, "{out:?}");
            out.remove(0)
        }
        // The fixture is no cartridge that answers, so one that is taken gets as
        // far as its probe.
        let own = shown(&[("1.98.0", 1), ("1.99.0", 1), ("1.174.414", 2)]).await;
        let DiscoveredCartridge::Incompatible { version, error, .. } = &own else { panic!("{own:?}") };
        assert_eq!((version.as_str(), error.kind), ("1.99.0", CartridgeAttachmentErrorKind::HandshakeFailed));
        assert!(!own.needs_update(), "a cartridge that fails is not one to update");
        let other = shown(&[("1.99.0", 2), ("1.174.414", 3)]).await;
        let DiscoveredCartridge::Incompatible { version, error, .. } = &other else { panic!("{other:?}") };
        assert_eq!(
            (version.as_str(), error.kind),
            ("1.174.414", CartridgeAttachmentErrorKind::FabricManifestVersionMismatch)
        );
        assert!(error.message.ends_with("It needs an update from its registry."), "{}", error.message);
        assert!(other.needs_update());
    }

    // TEST20286: only a registry's cartridge is said to need an update: a dev
    // cartridge for another fabric manifest is its author's to build again, and one
    // that says it was bundled is its build's fault.
    #[tokio::test]
    async fn test20286_only_a_registrys_cartridge_needs_an_update() {
        let root = tempdir().unwrap();
        store_charter(root.path(), SLUG);
        let dev = r#"{"name":"cart","version":"1.0.0","channel":"nightly","registry_url":null,"entry":"cart","installed_at":"2024-01-01T00:00:00Z","fabric_manifest_version":2}"#;
        install_fixture(root.path(), "dev", "nightly", "cart", "1.0.0", Some(dev), "cart");
        let bundled = registry_cartridge_json(ANCHOR, "nightly", 2)
            .replace(r#""entry":"#, r#""installed_from":"bundle","entry":"#);
        install_fixture(root.path(), SLUG, "nightly", "cart", "1.0.0", Some(&bundled), "cart");
        let out = discovered(root.path(), &nightly_dev_identity()).await.unwrap();
        assert_eq!(out.len(), 2, "{out:?}");
        for found in &out {
            let DiscoveredCartridge::Incompatible { registry_url, error, .. } = found else { panic!("{found:?}") };
            assert_eq!(error.kind, CartridgeAttachmentErrorKind::FabricManifestVersionMismatch);
            assert!(!found.needs_update(), "{found:?}");
            let own = match registry_url {
                None => "Rebuild it with MFR_FABRIC_MANIFEST_VERSION=1 and install it again.",
                Some(_) => "its bundle holds a cartridge for another fabric manifest.",
            };
            assert!(error.message.ends_with(own), "{}", error.message);
        }
    }

    // TEST20309: a cartridge that needs an update, or is refused for anything else, is
    // not logged as an error: a command shows warnings and errors to the person, and
    // whoever shows the cartridges says it. What nobody else says is: a folder with no
    // version in it.
    #[tokio::test]
    async fn test20309_a_cartridge_that_is_not_used_is_not_logged_as_an_error() {
        async fn worst(slug: &str, json: String) -> Vec<(tracing::Level, String)> {
            let root = tempdir().unwrap();
            store_charter(root.path(), SLUG);
            install_fixture(root.path(), slug, "nightly", "cart", "1.0.0", Some(&json), "cart");
            let (_collecting, logged) = crate::bifaci::logged::collect();
            discovered(root.path(), &nightly_dev_identity()).await.unwrap();
            let logged = logged.lock().unwrap();
            logged.iter().filter(|(level, _)| *level <= tracing::Level::WARN).cloned().collect()
        }
        assert_eq!(worst(SLUG, registry_cartridge_json(ANCHOR, "nightly", 2)).await, []);
        let dev = registry_cartridge_json(ANCHOR, "nightly", 2).replace(&format!("\"{ANCHOR}\""), "null");
        assert_eq!(worst("dev", dev).await, []);
        assert_eq!(worst("dev", "{".to_string()).await, []);
        let root = tempdir().unwrap();
        fs::create_dir_all(root.path().join("dev").join(format!("v{}", crate::CARTRIDGE_REGISTRY_VERSION)).join("nightly/empty")).unwrap();
        let (_collecting, logged) = crate::bifaci::logged::collect();
        discovered(root.path(), &nightly_dev_identity()).await.unwrap();
        assert!(matches!(logged.lock().unwrap().as_slice(), [(tracing::Level::ERROR, _)]));
    }

    // TEST25303: a cartridge whose record cannot be read is known by the folder it is
    // in, and not as one of its host's registry: by the anchor that folder's charter
    // states, and by none in `dev` or where the charter does not open.
    #[tokio::test]
    async fn test25303_an_unreadable_record_is_of_its_folders_registry() {
        let root = tempdir().unwrap();
        store_charter(root.path(), SLUG);
        for folder in [SLUG, "dev", "unproven.example"] {
            install_fixture(root.path(), folder, "nightly", "cart", "1.0.0", Some("{"), "cart");
        }
        let identity = DiscoveryIdentity { registry_url: Some("https://ours.example/manifest".to_string()), ..nightly_dev_identity() };
        let found = discovered(root.path(), &identity).await.unwrap();
        let mut registries: Vec<(String, Option<String>)> = found
            .iter()
            .map(|one| (one.version_dir().strip_prefix(root.path()).unwrap().iter().next().unwrap().to_string_lossy().into(), one.address().registry_url))
            .collect();
        registries.sort();
        let mut each = vec![(SLUG.to_string(), Some(ANCHOR.to_string())), ("dev".to_string(), None), ("unproven.example".to_string(), None)];
        each.sort();
        assert_eq!(registries, each);
    }

    // TEST1908: a cartridge stamped for another fabric manifest is refused
    // naming it, its version, its manifest and the host's, with the remedy
    // that fits where it came from: a registry install needs an update, a
    // dev cartridge rebuilt, and a bundled one means the build is wrong.
    #[test]
    fn test1908_a_manifest_refusal_names_both_manifests_and_the_remedy() {
        use crate::bifaci::cartridge_json::CartridgeInstallSource;
        let not_a_bundle = crate::bifaci::bundle_manifest::BundleProof::none("no bundle here");
        let terms = AttachTerms {
            channel: CartridgeChannel::Release,
            fabric_manifest_version: 13,
            bundle: &not_a_bundle,
        };
        let stamped = |from: Option<CartridgeInstallSource>, registry: Option<&str>, manifest: u32| CartridgeJson {
            name: "imagecartridge".to_string(),
            version: "1.174.414".to_string(),
            channel: CartridgeChannel::Release,
            registry_url: registry.map(str::to_string),
            entry: "imagecartridge".to_string(),
            installed_at: "2024-01-01T00:00:00Z".to_string(),
            installed_from: from,
            source_url: String::new(),
            package_sha256: String::new(),
            package_size: 0,
            fabric_manifest_version: manifest,
            interpreter: None,
        };
        let registry = Some(ANCHOR);

        assert_eq!(
            admission(&stamped(Some(CartridgeInstallSource::Registry), registry, 13), &terms),
            Ok(Admission::Probe)
        );

        let refused = |from, registry| {
            admission(&stamped(from, registry, 12), &terms).expect_err("stamped for 12, refused by a host at 13")
        };
        let installed = refused(Some(CartridgeInstallSource::Registry), registry);
        assert_eq!(installed.kind, CartridgeAttachmentErrorKind::FabricManifestVersionMismatch);
        assert_eq!(
            installed.message,
            "imagecartridge 1.174.414 was installed for fabric manifest 12, and this host reads \
             fabric manifest 13. It needs an update from its registry."
        );
        // Provenance other than `bundle` carries no meaning: a registry_url
        // is what makes it a registry install.
        assert_eq!(refused(None, registry), installed);
        let rebuild = "Rebuild it with MFR_FABRIC_MANIFEST_VERSION=13 and install it again.";
        assert!(refused(Some(CartridgeInstallSource::Dev), None).message.ends_with(rebuild));
        assert!(refused(None, None).message.ends_with(rebuild));
        assert!(refused(Some(CartridgeInstallSource::Bundle), registry)
            .message
            .ends_with("its bundle holds a cartridge for another fabric manifest."));
    }

    // TEST0120: Registry url under dev slug is rejected
    #[tokio::test]
    async fn test0120_registry_url_under_dev_slug_is_rejected() {
        let root = tempdir().unwrap();
        // A non-null registry_url placed under the reserved dev folder violates
        // the charter rule — read_from_dir rejects it as a bad install context
        // (Misplaced), surfaced + logged, never hosted. This is the
        // "registry-defined url under dev/ is invalid" rule.
        let json = r#"{"name":"cart","version":"1.0.0","channel":"nightly","registry_url":"https://registry.example/cartridges","entry":"cart","installed_at":"2024-01-01T00:00:00Z","fabric_manifest_version":1}"#;
        install_fixture(
            root.path(),
            "dev",
            "nightly",
            "cart",
            "1.0.0",
            Some(json),
            "cart",
        );
        let out = discovered(root.path(), &nightly_dev_identity())
            .await
            .unwrap();
        expect_incompatible(&out, CartridgeAttachmentErrorKind::Misplaced);
    }

    fn registry_cartridge_json(url: &str, channel: &str, fmv: u32) -> String {
        format!(
            r#"{{"name":"cart","version":"1.0.0","channel":"{channel}","registry_url":"{url}","entry":"cart","installed_at":"2024-01-01T00:00:00Z","fabric_manifest_version":{fmv}}}"#
        )
    }

    // TEST1875: scan-all — a chartered registry folder AND the dev slot present
    // on disk are BOTH scanned, regardless of the host's own baked registry. The
    // dev cartridge (null registry under dev/) and the registry cartridge (its
    // url the anchor of its folder's charter) each reach their probe. Both fixtures lack
    // a real bifaci binary, so both end at HandshakeFailed — proving discovery
    // REACHED them (was not filtered out by a registry pin), which is the
    // behavior under test. A registry-pin rejection would instead surface
    // Misplaced and never probe.
    #[tokio::test]
    async fn test1875_scan_all_reaches_both_dev_and_registry_slugs() {
        let root = tempdir().unwrap();
        store_charter(root.path(), SLUG);
        // Host baked for a DIFFERENT registry than the on-disk registry cartridge.
        let host = DiscoveryIdentity {
            registry_url: Some("https://other.example.com/cartridges".to_string()),
            ..nightly_dev_identity()
        };
        install_fixture(
            root.path(),
            "dev",
            "nightly",
            "devcart",
            "1.0.0",
            Some(&dev_cartridge_json("nightly", 1).replace(r#""name":"cart""#, r#""name":"devcart""#)),
            "cart",
        );
        install_fixture(
            root.path(),
            SLUG,
            "nightly",
            "regcart",
            "1.0.0",
            Some(&registry_cartridge_json(ANCHOR, "nightly", 1).replace(r#""name":"cart""#, r#""name":"regcart""#)),
            "cart",
        );
        let out = discovered(root.path(), &host).await.unwrap();
        assert_eq!(out.len(), 2, "both slugs must be scanned, got: {out:?}");
        for c in &out {
            match c {
                DiscoveredCartridge::Incompatible { error, .. } => {
                    assert_eq!(
                        error.kind,
                        CartridgeAttachmentErrorKind::HandshakeFailed,
                        "both reached the probe (not registry-pin-rejected): {}",
                        error.message
                    );
                }
                other => panic!("expected probe-stage Incompatible, got {other:?}"),
            }
        }
    }

    // TEST1876: only the host's channel subtree is scanned. A cartridge under a
    // slug's `release/` folder is invisible to a nightly host even though the
    // slug folder is present (its `nightly/` subtree is absent).
    #[tokio::test]
    async fn test1876_other_channel_subtree_is_skipped() {
        let root = tempdir().unwrap();
        store_charter(root.path(), SLUG);
        install_fixture(
            root.path(),
            SLUG,
            "release",
            "regcart",
            "1.0.0",
            Some(&registry_cartridge_json(ANCHOR, "release", 1)),
            "cart",
        );
        let out = discovered(root.path(), &nightly_dev_identity())
            .await
            .unwrap();
        assert!(
            out.is_empty(),
            "a release-only slug must be invisible to a nightly host, got: {out:?}"
        );
    }

    // TEST1879: only the host's registry-VERSION subtree is scanned. A cartridge
    // installed under `{slug}/v{N+1}/nightly/…` (a different registry regime) is
    // invisible to a host that speaks v{N} — the version level is pinned exactly
    // like the channel, so v1 and v2 cartridges of the same registry never mix.
    #[tokio::test]
    async fn test1879_other_registry_version_subtree_is_skipped() {
        let root = tempdir().unwrap();
        store_charter(root.path(), SLUG);
        // Hand-place a cartridge under the NEXT registry version's subtree
        // (install_fixture always writes the host's version, so compose directly).
        let other_version = crate::CARTRIDGE_REGISTRY_VERSION + 1;
        let dir = root
            .path()
            .join(SLUG)
            .join(format!("v{other_version}"))
            .join("nightly")
            .join("regcart")
            .join("1.0.0");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("cartridge.json"),
            registry_cartridge_json(ANCHOR, "nightly", 1),
        )
        .unwrap();
        let entry = dir.join("cart");
        std::fs::write(&entry, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&entry, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let out = discovered(root.path(), &nightly_dev_identity())
            .await
            .unwrap();
        assert!(
            out.is_empty(),
            "a cartridge under a different registry-version subtree must be invisible, got: {out:?}"
        );
    }

    // TEST1877: a registry cartridge hand-copied into the folder of ANOTHER
    // registry fails the charter rule (Misplaced) — scan-all does not mean
    // "accept anywhere", placement must still be self-consistent.
    #[tokio::test]
    async fn test1877_registry_cartridge_under_wrong_slug_is_bad_install() {
        let root = tempdir().unwrap();
        store_charter(root.path(), SLUG);
        let json = registry_cartridge_json("https://somewhere-else.example/cartridges", "nightly", 1);
        install_fixture(root.path(), SLUG, "nightly", "cart", "1.0.0", Some(&json), "cart");
        let out = discovered(root.path(), &nightly_dev_identity())
            .await
            .unwrap();
        expect_incompatible(&out, CartridgeAttachmentErrorKind::Misplaced);
    }

    // TEST12923: a registry folder is what its stored charter proves, never
    // what its name says. The same cartridge, recording the same anchor, is
    // misplaced in a folder with no charter and in a folder whose charter is
    // stored under another name; it reaches its probe only in the folder its
    // charter names.
    #[tokio::test]
    async fn test12923_a_registry_folder_is_proven_by_its_charter_not_its_name() {
        let json = registry_cartridge_json(ANCHOR, "nightly", 1);

        // A folder named for the registry, holding no charter.
        let unchartered = tempdir().unwrap();
        install_fixture(unchartered.path(), SLUG, "nightly", "cart", "1.0.0", Some(&json), "cart");
        let out = discovered(unchartered.path(), &nightly_dev_identity()).await.unwrap();
        expect_incompatible(&out, CartridgeAttachmentErrorKind::Misplaced);
        if let DiscoveredCartridge::Incompatible { error, .. } = &out[0] {
            assert!(error.message.contains("no charter that verifies"), "{}", error.message);
        }

        // The registry's charter, stored in a folder of another name.
        let renamed = tempdir().unwrap();
        store_charter(renamed.path(), "cartridges.example.com");
        install_fixture(renamed.path(), "cartridges.example.com", "nightly", "cart", "1.0.0", Some(&json), "cart");
        let out = discovered(renamed.path(), &nightly_dev_identity()).await.unwrap();
        expect_incompatible(&out, CartridgeAttachmentErrorKind::Misplaced);

        // Its charter, in the folder the charter names: placement holds, and
        // discovery goes on to probe the (fake) binary.
        let placed = tempdir().unwrap();
        store_charter(placed.path(), SLUG);
        install_fixture(placed.path(), SLUG, "nightly", "cart", "1.0.0", Some(&json), "cart");
        let out = discovered(placed.path(), &nightly_dev_identity()).await.unwrap();
        expect_incompatible(&out, CartridgeAttachmentErrorKind::HandshakeFailed);
    }

    /// The `cartridge.json` of a bundled cartridge in the dev slot.
    ///
    /// Placement is self-consistent (null registry → dev slug), so it passes
    /// every earlier check and reaches the bundled-integrity gate, which is
    /// what these tests are about.
    fn bundled_cartridge_json() -> &'static str {
        r#"{"name":"cart","version":"1.0.0","channel":"nightly","registry_url":null,"entry":"cart","installed_at":"2024-01-01T00:00:00Z","installed_from":"bundle","fabric_manifest_version":1}"#
    }

    // TEST1878: a bundled cartridge in a root that proves nothing is refused —
    // on every platform.
    //
    // This is the check macOS did not have. The old rule was platform-split:
    // Linux and Windows verified a baked content hash and macOS verified
    // nothing of ours, trusting Gatekeeper instead. So this test was
    // `#[cfg(not(target_os = "macos"))]` — it asserted that the guard existed
    // on two platforms out of three. It is unconditional now because the guard
    // is.
    #[tokio::test]
    async fn test1878_a_bundled_cartridge_is_refused_where_nothing_proves_it() {
        let root = tempdir().unwrap();
        install_fixture(
            root.path(),
            "dev",
            "nightly",
            "cart",
            "1.0.0",
            Some(bundled_cartridge_json()),
            "cart",
        );
        // `nightly_dev_identity` carries `BundleProof::none` — a root nothing
        // built, which is what the operator's installed-cartridges directory
        // is. A cartridge claiming to be bundled there is in the wrong place.
        let out = discovered(root.path(), &nightly_dev_identity())
            .await
            .unwrap();
        expect_incompatible(&out, CartridgeAttachmentErrorKind::Misplaced);
        if let DiscoveredCartridge::Incompatible { error, .. } = &out[0] {
            assert!(
                error.message.contains("bundled cartridge integrity"),
                "message should name the bundled-integrity failure: {}",
                error.message
            );
        }
    }

    /// The cap groups a build recorded for the fixture cartridge: one cap,
    /// which discovery must hand back as recorded.
    fn recorded_cap_groups() -> Vec<CapGroup> {
        let identity = crate::CapUrn::from_string(crate::standard::caps::CAP_IDENTITY).unwrap();
        vec![CapGroup {
            name: "cart".to_string(),
            caps: vec![crate::Cap::new(identity, "Identity".to_string(), vec!["identity".to_string()])],
            adapter_urns: Vec::new(),
        }]
    }

    /// A manifest recording the fixture cartridge at `sha256`, built for
    /// fabric manifest version `fabric_manifest_version`.
    fn recorded(sha256: String, fabric_manifest_version: u32) -> crate::bifaci::bundle_manifest::BundleManifest {
        crate::bifaci::bundle_manifest::BundleManifest::new(
            "dev",
            vec![crate::bifaci::bundle_manifest::BundledCartridge {
                name: "cart".to_string(),
                version: "1.0.0".to_string(),
                channel: "nightly".to_string(),
                sha256,
                fabric_manifest_version,
                cap_groups: recorded_cap_groups(),
            }],
        )
    }

    /// Lay down the bundled fixture cartridge with an entry point that cannot
    /// be started on any platform: marked executable, as an installed entry
    /// point must be, and not a program. A discovery that started it would
    /// end at HandshakeFailed.
    fn install_unstartable_bundled(root: &Path) -> PathBuf {
        let dir = root
            .join("dev")
            .join(format!("v{}", crate::CARTRIDGE_REGISTRY_VERSION))
            .join("nightly")
            .join("cart")
            .join("1.0.0");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("cartridge.json"), bundled_cartridge_json()).unwrap();
        fs::write(dir.join("cart"), b"not a program").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(dir.join("cart"), fs::Permissions::from_mode(0o755)).unwrap();
        }
        dir
    }

    // TEST1928: a bundled cartridge is admitted exactly when the manifest
    // records it, and refused, before anything runs, when it does not.
    //
    // The other half of TEST1878, and the one that proves the gate is a real
    // check rather than a refusal of everything: the same tree, the same
    // cartridge, and the only difference is what the build recorded about it.
    #[tokio::test]
    async fn test1928_a_bundled_cartridge_passes_exactly_when_the_manifest_records_it() {
        let root = tempdir().unwrap();
        install_unstartable_bundled(root.path());

        let out = discovered(root.path(), &bundled_identity(recorded("a".repeat(64), 1)))
            .await
            .unwrap();
        assert_eq!(out.len(), 1);
        assert!(
            matches!(&out[0], DiscoveredCartridge::Directory { .. }),
            "a recorded bundled cartridge must be admitted: {:?}",
            out[0]
        );

        // Recorded under another name: this build ships a cartridge it did not
        // record.
        let mut other = recorded("a".repeat(64), 1);
        other.cartridges[0].name = "other".to_string();
        let out = discovered(root.path(), &bundled_identity(other)).await.unwrap();
        expect_incompatible(&out, CartridgeAttachmentErrorKind::Misplaced);
        if let DiscoveredCartridge::Incompatible { error, .. } = &out[0] {
            assert!(
                error.message.contains("bundled cartridge integrity"),
                "a cartridge the manifest does not record must be refused: {}",
                error.message
            );
        }
    }

    // TEST1931: discovering a bundle neither starts nor hashes a cartridge:
    // its caps and its content hash are the ones the signed manifest records.
    //
    // The entry point cannot be started, so a discovery that probed it would
    // report HandshakeFailed; and the recorded hash is not the directory's, so
    // a discovery that hashed it would refuse it. The hash is held to the
    // directory when a host starts the cartridge (TEST1932's half).
    #[tokio::test]
    async fn test1931_bundled_discovery_reads_the_manifest_and_starts_nothing() {
        let root = tempdir().unwrap();
        let dir = install_unstartable_bundled(root.path());

        let out = discovered(root.path(), &bundled_identity(recorded("f".repeat(64), 1)))
            .await
            .unwrap();
        match &out[..] {
            [DiscoveredCartridge::Directory { cap_groups, sha256, bundled, version_dir, entry_point, .. }] => {
                assert_eq!(cap_groups, &recorded_cap_groups(), "the caps must be the recorded ones");
                assert_eq!((sha256, bundled), (&"f".repeat(64), &true));
                assert_eq!(version_dir, &dir);
                assert_eq!(entry_point, &dir.join("cart"));
            }
            other => panic!("expected the bundled cartridge admitted from its manifest, got {other:?}"),
        }
    }

    // TEST1932: a bundled cartridge whose build recorded another fabric
    // manifest version is refused as built for another fabric, without being
    // started.
    //
    // Its cartridge.json says the host's version; the signed record says
    // otherwise, and the signed record is what discovery believes, since
    // cartridge.json is outside the hash.
    #[tokio::test]
    async fn test1932_a_bundled_cartridge_built_for_another_fabric_is_refused_unstarted() {
        let root = tempdir().unwrap();
        install_unstartable_bundled(root.path());

        let out = discovered(root.path(), &bundled_identity(recorded("a".repeat(64), 2)))
            .await
            .unwrap();
        expect_incompatible(&out, CartridgeAttachmentErrorKind::FabricManifestVersionMismatch);
        if let DiscoveredCartridge::Incompatible { error, .. } = &out[0] {
            assert!(
                error.message.contains("was built for fabric manifest 2, as its build's signed bundle manifest records"),
                "{}",
                error.message
            );
        }
    }

    // TEST8982: of a cartridge's copies on a machine, a dev cartridge serves
    // before the bundle's, and the bundle's before the host's own registry's,
    // however they are listed; a copy from another registry never serves.
    #[test]
    fn test8982_a_cartridges_copies_serve_dev_then_bundle_then_the_hosts_registry() {
        use CartridgeSource::{Bundle, Dev, OtherRegistry, Registry};
        const OURS: &str = "https://cartridges.example.com";
        let staged = installed_source(Some("https://cartridges-staging.example.com"), Some(OURS));
        assert!(matches!(staged, OtherRegistry));
        assert!(matches!(installed_source(Some(OURS), Some(OURS)), Registry));
        assert!(matches!(installed_source(None, Some(OURS)), Dev));
        // A build bound to no registry uses no registry's copy.
        assert!(matches!(installed_source(Some(OURS), None), OtherRegistry));

        assert_eq!(serving_order(&[OtherRegistry, Registry, Bundle, Dev]), [3, 2, 1]);
        assert_eq!(serving_order(&[Registry, Dev, Bundle, Dev]), [1, 3, 2, 0]);
        assert_eq!(serving(&[Registry, Dev]), Some(1));
        assert_eq!(serving(&[Registry, Bundle]), Some(1));
        assert_eq!(serving(&[OtherRegistry, Registry]), Some(1));
        assert_eq!(serving(&[OtherRegistry]), None);
        assert_eq!(serving(&[]), None);
    }

    // TEST25063: discovery ends with a cartridge that is alive and never greets:
    // it is stopped at the limit and says so. Several are waited for together,
    // not one after another, and the others are found all the same.
    #[tokio::test]
    async fn test25063_cartridges_that_never_greet_do_not_hold_discovery_up() {
        let root = tempdir().unwrap();
        let place = |name: &str, does: Step| {
            let dir = install_stand_in(root.path(), name, name, "1.0.0");
            // No two of the same bytes, which are greeted once.
            stand_in::place(&dir, &[Step::Say(name), does]);
        };
        // As many as are greeted at the same time.
        let silent = ["silent-a", "silent-b", "silent-c", "silent-d", "silent-e", "silent-f", "silent-g"];
        for name in silent {
            place(name, Step::Sleep(300));
        }
        place("ends", Step::Exit(3));

        let limit = std::time::Duration::from_secs(2) * PACE;
        let began = std::time::Instant::now();
        let found = discover_within(root.path(), &nightly_dev_identity(), &OpenPolicy, &Greetings::default(), limit).await.unwrap();
        assert!(began.elapsed() < limit * 2, "waited for together, not {:?}", began.elapsed());
        assert_eq!(found.len(), TOGETHER);
        for cartridge in &found {
            let DiscoveredCartridge::Incompatible { id, error, .. } = cartridge else { panic!("none of them runs: {cartridge:?}") };
            assert_eq!(error.kind, CartridgeAttachmentErrorKind::HandshakeFailed);
            let stopped = error.message.contains(&format!("did not greet its host within {} s, so it was stopped", limit.as_secs()));
            assert_eq!(stopped, silent.contains(&id.as_str()), "{id}: {}", error.message);
        }
    }

    /// What a policy of these tests says of the cartridges, by their ids.
    #[derive(Default)]
    struct Says {
        copy: &'static str,
        quarantined: &'static str,
        disabled: &'static str,
        listing: std::collections::HashMap<&'static str, Listing>,
    }

    impl DiscoveryPolicy for Says {
        fn copy_of_own(&self, found: &FoundCartridge) -> Option<String> {
            (found.id == self.copy).then(|| "the app brings it".to_string())
        }
        fn quarantined(&self, found: &FoundCartridge, entry_point: &Path) -> Option<String> {
            assert!(entry_point.starts_with(&found.version_dir), "{entry_point:?}");
            (found.id == self.quarantined).then(|| "it crashed its host".to_string())
        }
        fn disabled(&self, found: &FoundCartridge) -> Option<String> {
            (found.id == self.disabled).then(|| "its operator disabled it".to_string())
        }
        fn listing(&self, found: &FoundCartridge) -> Listing {
            assert!(found.arrived_unix_seconds.is_some_and(|at| at > 1_700_000_000), "{found:?}");
            self.listing.get(found.id.as_str()).cloned().unwrap_or(Listing::Listed)
        }
    }

    /// What a cartridge says when its host greets it, as bytes, serving the
    /// identity alone.
    pub(crate) async fn greeting() -> Vec<u8> {
        let (host_side, cartridge_side) = tokio::io::duplex(64 * 1024);
        let host = tokio::spawn(async move {
            let (read, write) = tokio::io::split(host_side);
            let _ = crate::handshake(&mut crate::FrameReader::new(read), &mut crate::FrameWriter::new(write)).await;
        });
        let manifest = serde_json::json!({
            "name": "cart", "version": "1.0.0", "channel": "nightly", "registry_url": null, "description": "cart",
            "cap_groups": [{ "name": "cart", "adapter_urns": [], "caps": [{
                "urn": crate::standard::caps::CAP_IDENTITY, "title": "Identity", "aliases": ["identity"],
                "args": [{ "media_urn": "media:", "name": "input", "required": true, "sources": [{ "stdin": "media:" }] }],
                "outputs": [{ "media_urn": "media:", "name": "output", "output_description": "The same" }],
            }] }],
        });
        let at_rest = |pool: &str| (pool.to_string(), crate::bifaci::pools::PoolState::declared(0, Vec::new()));
        let pools = crate::bifaci::pools::PoolStates::from([
            at_rest(crate::standard::caps::CAP_IDENTITY),
            at_rest(crate::bifaci::pools::POOL_ALL),
        ]);
        let (read, _write) = tokio::io::split(cartridge_side);
        let mut said = Vec::new();
        crate::handshake_accept(
            &mut crate::FrameReader::new(read),
            &mut crate::FrameWriter::new(&mut said),
            &serde_json::to_vec(&manifest).unwrap(),
            &pools,
        )
        .await
        .expect("the host greets it");
        host.abort();
        said
    }

    /// Install the dev cartridge `name` in the folder `folder`, which notes in
    /// `{root}/started` each time it is started and then greets its host.
    pub(crate) async fn install_greeting(root: &Path, folder: &str, name: &str) -> PathBuf {
        install_version(root, folder, name, "1.0.0").await
    }

    /// [`install_greeting`], of `version`.
    async fn install_version(root: &Path, folder: &str, name: &str, version: &str) -> PathBuf {
        let dir = install_stand_in(&root.join("installed"), folder, name, version);
        fs::write(root.join("greeting"), greeting().await).unwrap();
        greets(root, &dir, name);
        dir
    }

    /// Install `version` of the dev cartridge `name` in the folder `folder`, whose
    /// program a test places.
    fn install_stand_in(installed: &Path, folder: &str, name: &str, version: &str) -> PathBuf {
        let json = dev_cartridge_json("nightly", 1)
            .replace(r#""name":"cart""#, &format!(r#""name":"{name}""#))
            .replace(r#""entry":"cart""#, &format!(r#""entry":"{}""#, stand_in::ENTRY))
            .replace("1.0.0", version);
        install_fixture(installed, "dev", "nightly", folder, version, Some(&json), stand_in::ENTRY);
        installed
            .join("dev")
            .join(format!("v{}", crate::CARTRIDGE_REGISTRY_VERSION))
            .join("nightly")
            .join(folder)
            .join(version)
    }

    /// Have the cartridge in `dir` note its start and then greet its host.
    fn greets(root: &Path, dir: &Path, name: &str) {
        stand_in::place(dir, &[Step::Note(name, &root.join("started")), Step::Write(&root.join("greeting")), Step::Sleep(30)]);
    }

    /// The cartridges started since this was last asked.
    pub(crate) fn started(root: &Path) -> Vec<String> {
        let notes = root.join("started");
        let mut names: Vec<String> = fs::read_to_string(&notes).unwrap_or_default().lines().map(|name| name.trim().to_string()).collect();
        let _ = fs::remove_file(notes);
        names.sort();
        names
    }

    /// The refusal of `id`, or `None` when it is attached.
    fn refusal_of<'a>(found: &'a [DiscoveredCartridge], id: &str) -> Option<&'a CartridgeAttachmentError> {
        found
            .iter()
            .find_map(|cartridge| match cartridge {
                DiscoveredCartridge::Directory { id: its, .. } => (its == id).then_some(None),
                DiscoveredCartridge::Incompatible { id: its, error, .. } => (its == id).then_some(Some(error)),
            })
            .unwrap_or_else(|| panic!("{id} is not in {found:?}"))
    }

    // TEST25164: a cartridge that is a copy, quarantined, disabled, not listed, or
    // held back for want of its registry's answer is never started; each carries
    // its own kind and the policy's words, and the one nothing refuses greets.
    #[tokio::test]
    async fn test25164_a_cartridge_refused_or_held_back_is_never_started() {
        let root = tempdir().unwrap();
        for name in ["copied", "crashed", "disabled", "unlisted", "held", "sound"] {
            install_greeting(root.path(), name, name).await;
        }
        let says = Says {
            copy: "copied",
            quarantined: "crashed",
            disabled: "disabled",
            listing: [
                ("unlisted", Listing::NotListed("its registry does not list it".to_string())),
                ("held", Listing::NoAnswer("its registry has not answered".to_string())),
            ]
            .into(),
        };
        let found =
            discover_cartridges(&root.path().join("installed"), &nightly_dev_identity(), &says, &Greetings::default())
                .await
                .unwrap();
        assert_eq!(started(root.path()), ["sound"]);
        assert!(refusal_of(&found, "sound").is_none());
        for (id, kind, why) in [
            ("copied", CartridgeAttachmentErrorKind::Duplicate, "the app brings it"),
            ("crashed", CartridgeAttachmentErrorKind::Quarantined, "it crashed its host"),
            ("disabled", CartridgeAttachmentErrorKind::Disabled, "its operator disabled it"),
            ("unlisted", CartridgeAttachmentErrorKind::NotListed, "its registry does not list it"),
            ("held", CartridgeAttachmentErrorKind::RegistryUnverified, "its registry has not answered"),
        ] {
            let error = refusal_of(&found, id).expect("it is refused");
            assert_eq!((error.kind, error.message.as_str()), (kind, why), "{id}");
        }
        for cartridge in &found {
            let (DiscoveredCartridge::Directory { sha256, version_dir, .. }
            | DiscoveredCartridge::Incompatible { sha256, version_dir, .. }) = cartridge;
            assert_eq!(*sha256, crate::bifaci::cartridge_json::hash_cartridge_directory(version_dir).unwrap());
        }
    }

    // TEST25135: a cartridge that has greeted is not started again until it is installed
    // with other files, and one held back or disabled after it greeted keeps the names of
    // what it can do. Nor is one that did not greet, until that is forgotten.
    #[tokio::test]
    async fn test25135_a_cartridge_that_has_greeted_is_not_started_again() {
        let root = tempdir().unwrap();
        let kept = install_greeting(root.path(), "kept", "kept").await;
        install_greeting(root.path(), "other", "other").await;

        let greetings = Greetings::default();
        let installed = root.path().join("installed");
        let identity = nightly_dev_identity();
        let look = |says: Says| {
            let (installed, identity, greetings) = (&installed, &identity, &greetings);
            async move { discover_cartridges(installed, identity, &says, greetings).await.unwrap() }
        };
        let first = look(Says::default()).await;
        assert_eq!(started(root.path()), ["kept", "other"], "{first:?}");
        let again = look(Says::default()).await;
        assert!(started(root.path()).is_empty());
        assert!(refusal_of(&again, "kept").is_none());
        let disabled = look(Says { disabled: "kept", ..Says::default() }).await;
        let declared = disabled
            .iter()
            .find_map(|cartridge| match cartridge {
                DiscoveredCartridge::Incompatible { declared_caps, .. } => Some(declared_caps),
                _ => None,
            })
            .expect("it is disabled");
        assert_eq!(declared.len(), 1, "{declared:?}");
        started(root.path());

        install_greeting(root.path(), "kept", "kept").await;
        fs::write(kept.join("data"), "another version of it").unwrap();
        look(Says::default()).await;
        assert_eq!(started(root.path()), ["kept"]);

        install_greeting(root.path(), "kept", "kept").await;
        fs::write(root.path().join("greeting"), "nonsense").unwrap();
        fs::write(kept.join("data"), "a version that does not greet").unwrap();
        for starts in [vec!["kept"], vec![], vec!["kept"]] {
            let found = look(Says::default()).await;
            assert_eq!(refusal_of(&found, "kept").map(|error| error.kind), Some(CartridgeAttachmentErrorKind::HandshakeFailed));
            assert_eq!(started(root.path()), starts);
            if starts.is_empty() {
                greetings.forget_failures();
            }
        }
    }

    /// Have the cartridge in `dir` note its start and then say nothing.
    fn silence(root: &Path, dir: &Path, name: &str) {
        stand_in::place(dir, &[Step::Note(name, &root.join("started")), Step::Sleep(300)]);
    }

    /// The version of `id` that stands in `picture`, and why it is not attached.
    fn stands(picture: &Picture, id: &str) -> (String, Option<CartridgeAttachmentErrorKind>) {
        let found = picture.cartridges();
        let version = found.iter().map(DiscoveredCartridge::address).find(|address| address.id == id).expect("it is there").version;
        (version, refusal_of(&found, id).map(|error| error.kind))
    }

    // TEST25256: a cartridge that never greets holds back itself alone. A look
    // starts none and waits for none; the sound one is attached as soon as it has
    // greeted; the silent one is held back, and then refused, and no later look
    // starts it. When that is forgotten it is tried again, and stays refused
    // meanwhile.
    #[tokio::test]
    async fn test25256_a_cartridge_that_never_greets_holds_back_itself_alone() {
        use CartridgeAttachmentErrorKind::{AwaitsGreeting, HandshakeFailed};
        let root = tempdir().unwrap();
        install_greeting(root.path(), "sound", "sound").await;
        let silent = install_greeting(root.path(), "silent", "silent").await;
        silence(root.path(), &silent, "silent");
        let (installed, identity) = (root.path().join("installed"), nightly_dev_identity());
        let greetings = std::sync::Arc::new(Greetings::default());
        let greeter = Greeter { limit: std::time::Duration::from_secs(2) * PACE, ..Greeter::default() };
        let (ended, mut ends) = tokio::sync::mpsc::unbounded_channel();
        let ended = move |_| ended.send(()).unwrap();
        let looks = || look(&installed, &identity, &OpenPolicy, &greetings);

        let first = looks().await.unwrap();
        assert!(started(root.path()).is_empty(), "a look starts nothing");
        let mut picture = first.picture(&[], |_| false, &greetings);
        greeter.greet(picture.to_greet(), &greetings, ended.clone());
        assert_eq!((stands(&picture, "sound").1, stands(&picture, "silent").1), (Some(AwaitsGreeting), Some(AwaitsGreeting)));
        ends.recv().await.unwrap();
        assert!(picture.decide(&OpenPolicy, &greetings));
        assert_eq!((stands(&picture, "sound").1, stands(&picture, "silent").1), (None, Some(AwaitsGreeting)));

        // A look meanwhile neither ends the greeting nor begins another.
        greeter.greet(looks().await.unwrap().picture(&[], |_| false, &greetings).to_greet(), &greetings, ended.clone());
        ends.recv().await.unwrap();
        assert!(picture.decide(&OpenPolicy, &greetings));
        assert_eq!(stands(&picture, "silent").1, Some(HandshakeFailed));
        let later = looks().await.unwrap();
        assert!(later.picture(&[], |_| false, &greetings).to_greet().is_empty());
        assert_eq!(started(root.path()), ["silent", "sound"]);

        greetings.forget_failures();
        let again = looks().await.unwrap();
        let formers = again.formers(&picture, &greetings).await.unwrap();
        let picture = again.picture(&formers, |_| false, &greetings);
        assert_eq!(picture.to_greet().len(), 1);
        assert_eq!(stands(&picture, "silent").1, Some(HandshakeFailed), "it stays refused while it is tried again");
    }

    // TEST25257: while an update has not greeted, the version before stands, for
    // as long as it can be called: its files are there, or its process runs. Then
    // the update stands, as soon as it has greeted. The same for other bytes in
    // the same version's folder.
    #[tokio::test]
    async fn test25257_the_version_before_stands_until_its_update_is_decided() {
        let root = tempdir().unwrap();
        let old = install_version(root.path(), "pdf", "pdf", "1.0.0").await;
        let (installed, identity) = (root.path().join("installed"), nightly_dev_identity());
        let greetings = Greetings::default();
        discover_cartridges(&installed, &identity, &OpenPolicy, &greetings).await.unwrap();
        let looks = || look(&installed, &identity, &OpenPolicy, &greetings);
        let before = looks().await.unwrap().picture(&[], |_| false, &greetings);
        assert_eq!(stands(&before, "pdf"), ("1.0.0".to_string(), None));
        let replaced = |picture: &Picture| {
            let Some(DiscoveredCartridge::Directory { replaced, sha256, .. }) = picture.cartridges().pop() else {
                panic!("it is attached")
            };
            (replaced, sha256)
        };
        let held_back = Some(CartridgeAttachmentErrorKind::AwaitsGreeting);

        let new = install_version(root.path(), "pdf", "pdf", "1.1.0").await;
        fs::write(new.join("data"), "what is new").unwrap();
        for (there, runs, comes) in [
            (true, false, ("1.0.0", None)),
            (false, true, ("1.0.0", None)),
            (false, false, ("1.1.0", held_back)),
        ] {
            if !there && old.exists() {
                fs::remove_dir_all(&old).unwrap();
            }
            let look = looks().await.unwrap();
            let formers = look.formers(&before, &greetings).await.unwrap();
            let mut picture = look.picture(&formers, |_| runs, &greetings);
            assert_eq!(picture.to_greet().len(), 1);
            assert_eq!(stands(&picture, "pdf"), (comes.0.to_string(), comes.1));
            if comes.1.is_none() {
                assert_eq!(replaced(&picture).0, !there, "whether it can be started");
            }
            let greeted = Greetings::default();
            let key = picture.0[0].awaited.as_ref().expect("the update waits").key.clone();
            greeted.keep(key, Greeted::Said(Vec::new()));
            assert!(picture.decide(&OpenPolicy, &greeted));
            assert_eq!(stands(&picture, "pdf"), ("1.1.0".to_string(), None));
        }

        discover_cartridges(&installed, &identity, &OpenPolicy, &greetings).await.unwrap();
        let before = looks().await.unwrap().picture(&[], |_| false, &greetings);
        let (_, sha256) = replaced(&before);
        install_version(root.path(), "pdf", "pdf", "1.1.0").await;
        fs::write(new.join("data"), "the same version, built again").unwrap();
        let look = looks().await.unwrap();
        let formers = look.formers(&before, &greetings).await.unwrap();
        assert_eq!(replaced(&look.picture(&formers, |_| true, &greetings)), (true, sha256), "the one that runs, and is not started");
    }

    // TEST25265: a cartridge that writes in its own folder as it is started, a cache
    // or a log, is known by the bytes the folder has after its greeting, whether it
    // greeted or not: no look starts it again. Where an update lands in the folder
    // during the greeting, what was said is not taken for the update's: the host
    // looks again.
    #[tokio::test]
    async fn test25265_a_cartridge_that_writes_in_its_folder_greets_once() {
        let root = tempdir().unwrap();
        let (installed, identity) = (root.path().join("installed"), nightly_dev_identity());
        let greetings = std::sync::Arc::new(Greetings::default());
        let hash = |dir: &Path| crate::bifaci::cartridge_json::hash_cartridge_directory(dir).unwrap();
        let (notes, greeting) = (root.path().join("started"), root.path().join("greeting"));
        let sound = install_greeting(root.path(), "sound", "sound").await;
        let log = sound.join("log");
        stand_in::place(&sound, &[Step::Note("sound", &notes), Step::Log(&log), Step::Write(&greeting), Step::Sleep(30)]);
        let broken = install_greeting(root.path(), "broken", "broken").await;
        stand_in::place(&broken, &[Step::Note("broken", &notes), Step::Log(&broken.join("log")), Step::Exit(3)]);
        // By a command, which waits, and by a host, which does not.
        for host in [false, true] {
            if host {
                let (ended, mut ends) = tokio::sync::mpsc::unbounded_channel();
                let mut picture = look(&installed, &identity, &OpenPolicy, &greetings).await.unwrap().picture(&[], |_| false, &greetings);
                Greeter::default().greet(picture.to_greet(), &greetings, move |one| ended.send(one).unwrap());
                for _ in 0..2 {
                    picture.greeted(&ends.recv().await.unwrap(), &greetings);
                }
                assert!(picture.decide(&OpenPolicy, &greetings) && picture.to_greet().is_empty());
                for (id, dir) in [("sound", &sound), ("broken", &broken)] {
                    let found = picture.cartridges();
                    assert_eq!(found.iter().find(|one| one.address().id == id).unwrap().sha256(), hash(dir), "by the bytes it has now");
                }
            }
            for starts in [if host { vec![] } else { vec!["broken", "sound"] }, vec![]] {
                let found = discover_cartridges(&installed, &identity, &OpenPolicy, &greetings).await.unwrap();
                assert!(refusal_of(&found, "sound").is_none());
                assert_eq!(refusal_of(&found, "broken").map(|error| error.kind), Some(CartridgeAttachmentErrorKind::HandshakeFailed));
                if !host {
                    assert_eq!(started(root.path()), starts);
                }
            }
            if host {
                assert_eq!(started(root.path()), ["broken", "sound"]);
            }
            greetings.retain(&std::collections::HashSet::new());
        }

        let updated = install_greeting(root.path(), "updated", "updated").await;
        stand_in::place(&updated, &[Step::Note("updated", &notes), Step::Sleep(PACE)]);
        let before = hash(&updated);
        let going = tokio::spawn({
            let (installed, identity, greetings) = (installed.clone(), identity.clone(), greetings.clone());
            async move { discover_cartridges(&installed, &identity, &OpenPolicy, &greetings).await.unwrap() }
        });
        while !fs::read_to_string(root.path().join("started")).is_ok_and(|starts| starts.contains("updated")) {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        fs::remove_dir_all(&updated).unwrap();
        install_greeting(root.path(), "updated", "updated").await;
        assert!(refusal_of(&going.await.unwrap(), "updated").is_none());
        assert!(greetings.declared(&before).is_empty() && !greetings.hashes().contains(&before));
        assert_eq!(started(root.path()).iter().filter(|name| *name == "updated").count(), 2);
    }

    /// A host of the cartridges installed under `{root}/installed`: it looks when it is
    /// told to, and has a picture that each greeting's end is decided in.
    struct Host {
        root: PathBuf,
        greetings: std::sync::Arc<Greetings>,
        greeter: Greeter,
        picture: std::sync::Arc<std::sync::Mutex<Picture>>,
        /// Whether each greeting that has ended was of an install that is still there.
        ended: std::sync::Arc<std::sync::Mutex<Vec<bool>>>,
    }

    impl Host {
        fn of(root: &Path, limit: std::time::Duration) -> Self {
            let greeter = Greeter { limit, ..Greeter::default() };
            Self { root: root.to_path_buf(), greetings: Default::default(), greeter, picture: Default::default(), ended: Default::default() }
        }

        async fn looks(&self) {
            let installed = self.root.join("installed");
            let found = look(&installed, &nightly_dev_identity(), &OpenPolicy, &self.greetings).await.unwrap();
            let mut picture = self.picture.lock().unwrap();
            *picture = found.picture(&[], |_| false, &self.greetings);
            picture.decide(&OpenPolicy, &self.greetings);
            let (greetings, decides, ended) = (self.greetings.clone(), self.picture.clone(), self.ended.clone());
            self.greeter.greet(picture.to_greet(), &self.greetings, move |one| {
                let mut picture = decides.lock().unwrap();
                picture.greeted(&one, &greetings);
                picture.decide(&OpenPolicy, &greetings);
                ended.lock().unwrap().push(!one.replaced());
            });
        }

        /// Look again and again until the cartridge `id` stands for `kind`.
        async fn looks_until(&self, id: &str, kind: Option<CartridgeAttachmentErrorKind>) {
            let end = std::time::Instant::now() + std::time::Duration::from_secs(20) * PACE;
            loop {
                self.looks().await;
                if stands(&self.picture.lock().unwrap(), id).1 == kind {
                    return;
                }
                assert!(std::time::Instant::now() < end, "{id} does not come to {kind:?}");
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        }
    }

    // TEST25310: a cartridge that writes in its folder as it starts, and is not done
    // greeting while its host looks again and again, is started once: each look finds
    // other bytes there, and the same install. It holds one place, so that a sound one
    // installed meanwhile is used at once; and when it has greeted, or has not, it is
    // decided by the bytes that are there then, and started by no later look.
    #[tokio::test]
    async fn test25310_a_cartridge_that_writes_as_it_greets_is_started_once() {
        use CartridgeAttachmentErrorKind::{AwaitsGreeting, HandshakeFailed};
        let root = tempdir().unwrap();
        let (notes, greeting) = (root.path().join("started"), root.path().join("greeting"));
        let limit = std::time::Duration::from_secs(4) * PACE;
        let host = Host::of(root.path(), limit);
        let late = install_greeting(root.path(), "late", "late").await;
        let silent = install_greeting(root.path(), "silent", "silent").await;
        for (dir, name, greets) in [(&late, "late", true), (&silent, "silent", false)] {
            let log = dir.join("log");
            let (writes, waits) = ([Step::Note(name, &notes), Step::Log(&log)], Step::Sleep(2 * PACE));
            let then = if greets { [waits, Step::Write(&greeting), Step::Sleep(30)] } else { [waits, Step::Log(&log), Step::Sleep(300)] };
            stand_in::place(dir, &writes.into_iter().chain(then).collect::<Vec<_>>());
        }
        host.looks_until("late", Some(AwaitsGreeting)).await;
        while !late.join("log").exists() || !silent.join("log").exists() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        install_greeting(root.path(), "sound", "sound").await;
        let began = std::time::Instant::now();
        host.looks_until("sound", None).await;
        assert!(began.elapsed() < limit / 2, "{:?}", began.elapsed());
        host.looks_until("late", None).await;
        host.looks_until("silent", Some(HandshakeFailed)).await;
        host.looks().await;
        host.looks().await;
        assert!(host.picture.lock().unwrap().to_greet().is_empty());
        for (id, dir) in [("late", &late), ("silent", &silent)] {
            let found = host.picture.lock().unwrap().cartridges();
            let hash = crate::bifaci::cartridge_json::hash_cartridge_directory(dir).unwrap();
            assert_eq!(found.iter().find(|one| one.address().id == id).unwrap().sha256(), hash);
        }
        assert_eq!(started(root.path()), ["late", "silent", "sound"]);

        // A look that read the folder while a cartridge was being greeted, and is done
        // after that, starts it no second time, and has nothing forgotten that it said.
        let slow = install_greeting(root.path(), "slow", "slow").await;
        let log = slow.join("log");
        stand_in::place(
            &slow,
            &[Step::Note("slow", &notes), Step::Log(&log), Step::Sleep(2 * PACE), Step::Log(&log), Step::Write(&greeting), Step::Sleep(30)],
        );
        host.looks().await;
        while !log.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let installed = root.path().join("installed");
        let mut looked = look(&installed, &nightly_dev_identity(), &OpenPolicy, &host.greetings).await.unwrap();
        // Something is held that no cartridge is of, so that what is gone is looked for.
        host.greetings.keep(GreetingKey { sha256: "gone".into(), entry: "cart".into(), interpreter: None }, Greeted::Said(Vec::new()));
        looked.read_passed_over(&host.greetings, &[]).await.unwrap();
        while stands(&host.picture.lock().unwrap(), "slow").1.is_some() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let mut picture = looked.picture(&[], |_| false, &host.greetings);
        picture.decide(&OpenPolicy, &host.greetings);
        assert_eq!((stands(&picture, "slow").1, picture.to_greet().len()), (None, 0));
        assert!(!host.greetings.hashes().contains("gone"));
        host.looks().await;
        assert!(host.picture.lock().unwrap().to_greet().is_empty());
        assert_eq!(started(root.path()), ["slow"]);

        // The same where it was disabled meanwhile: it is named for what it said, and
        // is not started again when it is enabled.
        let stopped = install_greeting(root.path(), "stopped", "stopped").await;
        let log = stopped.join("log");
        stand_in::place(
            &stopped,
            &[Step::Note("stopped", &notes), Step::Log(&log), Step::Sleep(2 * PACE), Step::Log(&log), Step::Write(&greeting), Step::Sleep(30)],
        );
        host.looks().await;
        while !log.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let disabled = Says { disabled: "stopped", ..Says::default() };
        let mut looked = look(&installed, &nightly_dev_identity(), &disabled, &host.greetings).await.unwrap();
        host.greetings.keep(GreetingKey { sha256: "gone".into(), entry: "cart".into(), interpreter: None }, Greeted::Said(Vec::new()));
        looked.read_passed_over(&host.greetings, &[]).await.unwrap();
        while stands(&host.picture.lock().unwrap(), "stopped").1.is_some() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let picture = looked.picture(&[], |_| false, &host.greetings);
        let named = picture.cartridges().into_iter().find(|one| one.address().id == "stopped");
        assert!(matches!(named, Some(DiscoveredCartridge::Incompatible { declared_caps, .. }) if declared_caps.len() == 1));
        host.looks().await;
        assert!(host.picture.lock().unwrap().to_greet().is_empty());
        assert_eq!(started(root.path()), ["stopped"]);
    }

    // TEST25316: a cartridge that writes beside itself once it is in use, a cache or a
    // log, stays what it is: it keeps its name, attached, disabled or as the one before
    // an update, its folder counts as holding it, and it is not started for that. A
    // host that starts later on the same data knows it too. One that did not greet is
    // tried again, and so is another program put in its place under the same record.
    #[tokio::test]
    async fn test25316_a_cartridge_that_writes_beside_itself_in_use_stays_what_it_is() {
        let root = tempdir().unwrap();
        let (installed, identity, kept) = (root.path().join("installed"), nightly_dev_identity(), root.path().join("kept"));
        let used = install_version(root.path(), "used", "used", "1.0.0").await;
        let broken = install_greeting(root.path(), "broken", "broken").await;
        stand_in::place(&broken, &[Step::Note("broken", &root.path().join("started")), Step::Exit(3)]);
        let greetings = Greetings::kept_in(&kept);
        discover_cartridges(&installed, &identity, &OpenPolicy, &greetings).await.unwrap();
        assert_eq!(started(root.path()), ["broken", "used"]);
        let looks = async |says: Says| {
            let mut look = look(&installed, &identity, &says, &greetings).await.unwrap();
            look.read_passed_over(&greetings, &[]).await.unwrap();
            look
        };
        let before = looks(Says::default()).await.picture(&[], |_| false, &greetings);
        let of_used = |picture: &Picture| picture.cartridges().into_iter().find(|one| one.address().id == "used").unwrap();
        let address = of_used(&before).address();

        for line in ["one", "two"] {
            fs::write(used.join("log"), line).unwrap();
            fs::write(broken.join("log"), line).unwrap();
            let picture = looks(Says::default()).await.picture(&[], |_| false, &greetings);
            assert_eq!(of_used(&picture).address(), address);
            assert!(matches!(of_used(&picture), DiscoveredCartridge::Directory { replaced: false, .. }));
            let to_greet: Vec<String> = picture.to_greet().into_iter().map(|one| one.found.id).collect();
            assert_eq!(to_greet, ["broken"], "other bytes are a reason to try that one again");
        }
        let disabled = looks(Says { disabled: "used", ..Says::default() }).await.picture(&[], |_| false, &greetings);
        let DiscoveredCartridge::Incompatible { declared_caps, .. } = of_used(&disabled) else { panic!("it is disabled") };
        assert_eq!((of_used(&disabled).address(), declared_caps.len()), (address.clone(), 1));

        let copy = install_version(root.path(), "used-again", "used", "1.0.0").await;
        for file in fs::read_dir(&used).unwrap() {
            let file = file.unwrap();
            fs::copy(file.path(), copy.join(file.file_name())).unwrap();
        }
        let picture = looks(Says::default()).await.picture(&[], |_| false, &greetings);
        let refused = picture.cartridges().into_iter().find(|one| one.version_dir() == copy).unwrap();
        assert!(matches!(refused, DiscoveredCartridge::Incompatible { error, .. } if error.kind == CartridgeAttachmentErrorKind::Duplicate));
        fs::remove_dir_all(copy.parent().unwrap()).unwrap();

        let after = Greetings::kept_in(&kept);
        let found = look(&installed, &identity, &OpenPolicy, &after).await.unwrap().picture(&[], |_| false, &after);
        assert!(matches!(of_used(&found), DiscoveredCartridge::Directory { .. }), "a host that starts later knows it");

        let update = install_version(root.path(), "used", "used", "1.1.0").await;
        fs::write(update.join("data"), "what is new").unwrap();
        let look = looks(Says::default()).await;
        let formers = look.formers(&before, &greetings).await.unwrap();
        let picture = look.picture(&formers, |_| false, &greetings);
        assert_eq!(of_used(&picture).address(), address);
        assert!(matches!(of_used(&picture), DiscoveredCartridge::Directory { replaced: false, .. }), "it can be started again");
        fs::remove_dir_all(&update).unwrap();

        stand_in::place(&used, &[Step::Write(&root.path().join("greeting")), Step::Sleep(20)]);
        let picture = looks(Says::default()).await.picture(&[], |_| false, &greetings);
        assert!(picture.to_greet().iter().any(|one| one.found.id == "used"), "another program is another cartridge");
        assert!(started(root.path()).is_empty());
    }

    // TEST25311: an install that lands in the folder of a cartridge that is being
    // greeted is another one: it is started at once, beside the first, and used. When
    // the first is given up, nothing is kept of it, and the second stands as it did.
    #[tokio::test]
    async fn test25311_an_install_that_lands_during_a_greeting_waits_for_nothing() {
        let root = tempdir().unwrap();
        let limit = std::time::Duration::from_secs(4) * PACE;
        let host = Host::of(root.path(), limit);
        let notes = root.path().join("started");
        let dir = install_greeting(root.path(), "cart", "cart").await;
        stand_in::place(&dir, &[Step::Note("cart", &notes), Step::Sleep(300)]);
        host.looks().await;
        let before = host.picture.lock().unwrap().cartridges()[0].sha256().to_string();
        while !notes.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        fs::remove_dir_all(&dir).unwrap();
        install_greeting(root.path(), "cart", "cart").await;
        let began = std::time::Instant::now();
        host.looks_until("cart", None).await;
        assert!(began.elapsed() < limit / 2, "{:?}", began.elapsed());
        assert_eq!(*host.ended.lock().unwrap(), [true], "the first is not done");
        while host.ended.lock().unwrap().len() < 2 {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(*host.ended.lock().unwrap(), [true, false]);
        assert_eq!(stands(&host.picture.lock().unwrap(), "cart").1, None);
        assert!(!host.greetings.hashes().contains(&before));
        host.looks().await;
        assert_eq!(stands(&host.picture.lock().unwrap(), "cart").1, None);
        assert_eq!(started(root.path()), ["cart", "cart"]);
    }

    // TEST25262: whoever watches a greeter is told of each start before it is made
    // and once it has ended; one it wants started alone is, before the others; and
    // one that waits for its turn and is no longer wanted is never started.
    #[tokio::test]
    async fn test25262_a_watched_greeter_tells_of_each_start() {
        #[derive(Default)]
        struct Notes {
            root: PathBuf,
            told: std::sync::Mutex<Vec<String>>,
        }
        impl Notes {
            fn note(&self, what: &str, entry_point: &Path) {
                let id = entry_point.parent().unwrap().parent().unwrap().file_name().unwrap().to_string_lossy();
                let ran = fs::read_to_string(self.root.join("started")).unwrap_or_default().lines().any(|name| name.trim() == id);
                self.told.lock().unwrap().push(format!("{what} {id}{}", if ran { ", started" } else { "" }));
            }
        }
        impl GreetingWatch for Notes {
            fn greets_alone(&self, entry_point: &Path) -> bool {
                entry_point.to_string_lossy().contains("alone")
            }
            fn greets(&self, entry_point: &Path) {
                self.note("greets", entry_point);
            }
            fn greeted(&self, entry_point: &Path) {
                self.note("greeted", entry_point);
            }
        }
        let root = tempdir().unwrap();
        for name in ["alone-1", "alone-2", "beside"] {
            install_greeting(root.path(), name, name).await;
        }
        let greetings = std::sync::Arc::new(Greetings::default());
        let picture = look(&root.path().join("installed"), &nightly_dev_identity(), &OpenPolicy, &greetings).await.unwrap().picture(&[], |_| false, &greetings);
        let notes = std::sync::Arc::new(Notes { root: root.path().to_path_buf(), ..Notes::default() });
        let greeter = Greeter::watched_by(notes.clone());
        let (ended, mut ends) = tokio::sync::mpsc::unbounded_channel();
        greeter.greet(picture.to_greet(), &greetings, move |_| ended.send(()).unwrap());
        while ends.recv().await.is_some() {}
        let told = std::mem::take(&mut *notes.told.lock().unwrap());
        let each = |id: &str| [format!("greets {id}"), format!("greeted {id}, started")];
        assert_eq!(told, [each("alone-1"), each("alone-2"), each("beside")].concat());

        greetings.retain(&std::collections::HashSet::new());
        let (ended, mut ends) = tokio::sync::mpsc::unbounded_channel();
        let ended = move |_| ended.send(()).unwrap();
        greeter.greet(picture.to_greet(), &greetings, ended.clone());
        greeter.greet(Vec::new(), &greetings, ended);
        while ends.recv().await.is_some() {}
        let told = std::mem::take(&mut *notes.told.lock().unwrap());
        assert_eq!(told, ["greets alone-1, started", "greeted alone-1, started"]);

        // One to be started alone waits for those under way as well.
        greetings.retain(&std::collections::HashSet::new());
        let (ended, mut ends) = tokio::sync::mpsc::unbounded_channel();
        let ended = move |_| ended.send(()).unwrap();
        let only = |ids: &[&str]| picture.to_greet().into_iter().filter(|one| ids.contains(&one.found.id.as_str())).collect();
        greeter.greet(only(&["beside"]), &greetings, ended.clone());
        greeter.greet(only(&["alone-1", "beside"]), &greetings, ended);
        while ends.recv().await.is_some() {}
        let told: Vec<String> = notes.told.lock().unwrap().iter().map(|told| told.replace(", started", "")).collect();
        assert_eq!(told, ["greets beside", "greeted beside", "greets alone-1", "greeted alone-1"]);
    }

    // TEST25261: a refused copy of a cartridge, in a folder that sorts before the
    // cartridge's own, is not what stood before its update: the version that works
    // is used until the update is decided. Nor is an update that does not greet
    // said to be a copy when it is tried again.
    #[tokio::test]
    async fn test25261_a_refused_copy_never_takes_the_working_version_away() {
        use CartridgeAttachmentErrorKind::{Duplicate, HandshakeFailed};
        let root = tempdir().unwrap();
        let (installed, identity) = (root.path().join("installed"), nightly_dev_identity());
        let greetings = Greetings::default();
        let in_own_folder = |picture: &Picture, version: &str| {
            let found = picture.cartridges();
            let is = |cartridge: &&DiscoveredCartridge| cartridge.version_dir().ends_with(format!("pdf/{version}"));
            found.iter().find(is).map(|cartridge| refusal_of(std::slice::from_ref(cartridge), "pdf").map(|error| error.kind))
        };
        install_version(root.path(), "pdf", "pdf", "1.0.0").await;
        install_version(root.path(), "a-copy", "pdf", "1.0.0").await;
        discover_cartridges(&installed, &identity, &OpenPolicy, &greetings).await.unwrap();
        let looks = || look(&installed, &identity, &OpenPolicy, &greetings);
        let before = looks().await.unwrap().picture(&[], |_| false, &greetings);
        assert_eq!(before.cartridges()[0].version_dir().parent().unwrap().file_name().unwrap(), "a-copy");
        assert_eq!(in_own_folder(&before, "1.0.0"), Some(None));

        let update = install_version(root.path(), "pdf", "pdf", "1.1.0").await;
        fs::write(update.join("data"), "what is new").unwrap();
        let after = looks().await.unwrap();
        let formers = after.formers(&before, &greetings).await.unwrap();
        assert_eq!(in_own_folder(&after.picture(&formers, |_| false, &greetings), "1.0.0"), Some(None), "it works on");

        silence(root.path(), &update, "pdf");
        let copy = install_version(root.path(), "a-copy", "pdf", "1.1.0").await;
        fs::write(copy.join("data"), "what is new").unwrap();
        silence(root.path(), &copy, "pdf");
        let limit = std::time::Duration::from_secs(1) * PACE;
        discover_within(&installed, &identity, &OpenPolicy, &greetings, limit).await.unwrap();
        let before = looks().await.unwrap().picture(&[], |_| false, &greetings);
        assert_eq!(refusal_of(&before.cartridges()[..1], "pdf").map(|error| error.kind), Some(Duplicate));
        assert_eq!(in_own_folder(&before, "1.1.0"), Some(Some(HandshakeFailed)));
        greetings.forget_failures();
        let again = looks().await.unwrap();
        let formers = again.formers(&before, &greetings).await.unwrap();
        assert_eq!(in_own_folder(&again.picture(&formers, |_| false, &greetings), "1.1.0"), Some(Some(HandshakeFailed)), "it stays refused for what it did");
    }

    // TEST25259: after a restart a cartridge that greeted once is attached without
    // being started, and one that is disabled is named by what it can do. An older
    // version beside the one taken is not forgotten; one that is gone is.
    #[tokio::test]
    async fn test25259_a_known_cartridge_is_attached_after_a_restart_without_a_start() {
        let root = tempdir().unwrap();
        let pdf = install_version(root.path(), "pdf", "pdf", "1.0.0").await;
        let txt = install_greeting(root.path(), "txt", "txt").await;
        let (installed, identity, kept) = (root.path().join("installed"), nightly_dev_identity(), root.path().join("kept"));
        discover_cartridges(&installed, &identity, &OpenPolicy, &Greetings::kept_in(&kept)).await.unwrap();
        assert_eq!(started(root.path()), ["pdf", "txt"]);

        let greetings = Greetings::kept_in(&kept);
        let says = Says { disabled: "txt", ..Says::default() };
        let found = look(&installed, &identity, &says, &greetings).await.unwrap();
        let found = found.picture(&[], |_| false, &greetings);
        assert!(found.to_greet().is_empty());
        let found = found.cartridges();
        assert!(refusal_of(&found, "pdf").is_none());
        assert!(found.iter().any(|cartridge| matches!(cartridge,
            DiscoveredCartridge::Incompatible { id, declared_caps, .. } if id == "txt" && declared_caps.len() == 1)));

        let hash = |dir: &Path| crate::bifaci::cartridge_json::hash_cartridge_directory(dir).unwrap();
        let (older, gone) = (hash(&pdf), hash(&txt));
        let newer = install_version(root.path(), "pdf", "pdf", "1.1.0").await;
        fs::write(newer.join("data"), "what is new").unwrap();
        fs::remove_dir_all(txt.parent().unwrap()).unwrap();
        discover_cartridges(&installed, &identity, &OpenPolicy, &greetings).await.unwrap();
        assert!(Greetings::kept_in(&kept).hashes().contains(&older));
        assert!(!Greetings::kept_in(&kept).hashes().contains(&gone));
    }

    // TEST25136: of two installs of one cartridge, the one in the folder of its
    // name runs, and the one under another folder's name is refused as its copy,
    // naming both.
    #[tokio::test]
    async fn test25136_a_copy_is_refused_and_the_cartridge_runs() {
        let root = tempdir().unwrap();
        let own = install_greeting(root.path(), "pdf", "pdf").await;
        let copy = install_greeting(root.path(), "pdf-again", "pdf").await;
        let found = discovered(&root.path().join("installed"), &nightly_dev_identity()).await.unwrap();
        assert_eq!(found.len(), 2);
        for cartridge in &found {
            match cartridge {
                DiscoveredCartridge::Directory { version_dir, .. } => assert_eq!(version_dir, &own),
                DiscoveredCartridge::Incompatible { version_dir, error, .. } => {
                    assert_eq!((version_dir, error.kind), (&copy, CartridgeAttachmentErrorKind::Duplicate));
                    for place in [&own, &copy] {
                        assert!(error.message.contains(&place.display().to_string()), "{}", error.message);
                    }
                }
            }
        }
    }

    // TEST25137: two installs of one identity that both stand in a folder of its
    // name, which differ in case alone, are twins: neither is attached. One that
    // is disabled is not counted, and shuts out no sound one.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn test25137_twins_are_both_refused_but_one_disabled_is_none() {
        struct DisabledIn(PathBuf);
        impl DiscoveryPolicy for DisabledIn {
            fn copy_of_own(&self, _: &FoundCartridge) -> Option<String> {
                None
            }
            fn quarantined(&self, found: &FoundCartridge, _: &Path) -> Option<String> {
                (found.version_dir == self.0).then(|| "quarantined".to_string())
            }
            fn disabled(&self, _: &FoundCartridge) -> Option<String> {
                None
            }
            fn listing(&self, _: &FoundCartridge) -> Listing {
                Listing::Listed
            }
        }
        let root = tempdir().unwrap();
        let places = [install_greeting(root.path(), "pdf", "pdf").await, install_greeting(root.path(), "PDF", "pdf").await];
        let installed = root.path().join("installed");
        let twins = discovered(&installed, &nightly_dev_identity()).await.unwrap();
        assert_eq!(twins.len(), 2);
        for twin in &twins {
            let DiscoveredCartridge::Incompatible { error, declared_caps, .. } = twin else { panic!("{twin:?}") };
            assert_eq!(error.kind, CartridgeAttachmentErrorKind::Duplicate);
            assert_eq!(declared_caps.len(), 1);
            for place in &places {
                assert!(error.message.contains(&place.display().to_string()), "{}", error.message);
            }
        }
        let policy = DisabledIn(places[1].clone());
        let found =
            discover_cartridges(&installed, &nightly_dev_identity(), &policy, &Greetings::default()).await.unwrap();
        let attached: Vec<&PathBuf> = found
            .iter()
            .filter_map(|cartridge| match cartridge {
                DiscoveredCartridge::Directory { version_dir, .. } => Some(version_dir),
                DiscoveredCartridge::Incompatible { .. } => None,
            })
            .collect();
        assert_eq!(attached, [&places[0]]);
    }

    // TEST25138: a cartridge whose folder is not of the name, or the version, its
    // record says is misplaced, and never started; the case of its name does not
    // matter.
    #[tokio::test]
    async fn test25138_a_cartridge_in_a_folder_of_another_name_or_version_is_misplaced() {
        let root = tempdir().unwrap();
        install_greeting(root.path(), "other", "cart").await;
        install_greeting(root.path(), "Sound", "sound").await;
        let versioned = install_greeting(root.path(), "versioned", "versioned").await;
        fs::rename(&versioned, versioned.with_file_name("2.0.0")).unwrap();
        let found = discovered(&root.path().join("installed"), &nightly_dev_identity()).await.unwrap();
        assert!(refusal_of(&found, "sound").is_none());
        for (id, says) in [("cart", "cart 1.0.0, and its folder is that of other 1.0.0"), ("versioned", "versioned 1.0.0, and its folder is that of versioned 2.0.0")] {
            let error = refusal_of(&found, id).expect("it is misplaced");
            assert_eq!(error.kind, CartridgeAttachmentErrorKind::Misplaced);
            assert!(error.message.contains(says), "{}", error.message);
        }
        assert_eq!(started(root.path()), ["sound"]);
    }

    // TEST25139: a version folder with no record, as one an installer is still
    // writing, is looked past while another version stands beside it, in a
    // registry's folder and in dev. One whose record is there and cannot be read
    // is not.
    #[tokio::test]
    async fn test25139_a_version_folder_without_a_record_is_looked_past() {
        for slug in ["dev", SLUG] {
            let root = tempdir().unwrap();
            store_charter(root.path(), SLUG);
            let json = match slug {
                "dev" => dev_cartridge_json("nightly", 1),
                _ => registry_cartridge_json(ANCHOR, "nightly", 1),
            };
            install_fixture(root.path(), slug, "nightly", "cart", "1.0.0", Some(&json), "cart");
            install_fixture(root.path(), slug, "nightly", "cart", "1.1.0", None, "cart");
            let shown = |found: Vec<DiscoveredCartridge>| match found.as_slice() {
                [DiscoveredCartridge::Incompatible { version, error, .. }] => (version.clone(), error.kind),
                other => panic!("one cartridge, which is no program that greets: {other:?}"),
            };
            let found = discovered(root.path(), &nightly_dev_identity()).await.unwrap();
            assert_eq!(shown(found), ("1.0.0".to_string(), CartridgeAttachmentErrorKind::HandshakeFailed), "{slug}");

            install_fixture(root.path(), slug, "nightly", "cart", "1.1.0", Some("{"), "cart");
            let found = discovered(root.path(), &nightly_dev_identity()).await.unwrap();
            assert_eq!(shown(found), ("1.1.0".to_string(), CartridgeAttachmentErrorKind::ManifestInvalid), "{slug}");
        }
    }

    // TEST25130: what is found is in the order of its folders, whatever order they
    // were made in or the file system lists them in.
    #[tokio::test]
    async fn test25130_what_is_found_is_in_the_order_of_its_folders() {
        let root = tempdir().unwrap();
        let mut names: Vec<String> = (0..12).map(|n| format!("cart{:02}", n * 7 % 12)).collect();
        for name in &names {
            install_fixture(root.path(), "dev", "nightly", name, "1.0.0", Some("{"), "cart");
        }
        let found = discovered(root.path(), &nightly_dev_identity()).await.unwrap();
        let found: Vec<String> = found
            .into_iter()
            .map(|cartridge| match cartridge {
                DiscoveredCartridge::Incompatible { id, .. } => id,
                other => panic!("none has a record: {other:?}"),
            })
            .collect();
        names.sort();
        assert_eq!(found, names);
    }

    // TEST25155: discovery decides of a cartridge as the proved model does, for
    // everything a host can know of one before it greets, and finds the twins the
    // model finds.
    #[test]
    fn test25155_discovery_decides_as_the_model_does() {
        use crate::bifaci::conformance_tests::{conclude, rows};
        struct Row<'a>(&'a serde_json::Value);
        impl Row<'_> {
            fn says(&self, what: &str) -> Option<String> {
                self.0[what].as_bool().unwrap().then(|| what.to_string())
            }
        }
        impl DiscoveryPolicy for Row<'_> {
            fn copy_of_own(&self, _: &FoundCartridge) -> Option<String> {
                self.says("copy")
            }
            fn quarantined(&self, _: &FoundCartridge, _: &Path) -> Option<String> {
                self.says("quarantined")
            }
            fn disabled(&self, _: &FoundCartridge) -> Option<String> {
                self.says("disabled")
            }
            fn listing(&self, _: &FoundCartridge) -> Listing {
                match self.0["voucher"].as_str().unwrap() {
                    "nobody" | "listed" => Listing::Listed,
                    "not_listed" => Listing::NotListed("not_listed".to_string()),
                    "no_answer" | "unanswered" => Listing::NoAnswer("held_back".to_string()),
                    other => panic!("the model's table names a voucher '{other}' nobody knows"),
                }
            }
        }
        let cartridge: CartridgeJson = {
            let dir = tempdir().unwrap();
            install_fixture(dir.path(), "dev", "nightly", "cart", "1.0.0", Some(&dev_cartridge_json("nightly", 1)), "cart");
            let at = dir.path().join("dev").join(format!("v{}", crate::CARTRIDGE_REGISTRY_VERSION)).join("nightly/cart/1.0.0");
            CartridgeJson::read_from_dir(&at, &RegistryFolder::Dev).unwrap()
        };
        let found = |of: &str| FoundCartridge {
            version_dir: PathBuf::from("/installed/cart/1.0.0"),
            id: "cart".to_string(),
            channel: CartridgeChannel::Nightly,
            registry_url: None,
            version: "1.0.0".to_string(),
            sha256: of.repeat(64),
            arrived_unix_seconds: None,
        };
        // The cartridge of the bytes `of`, standing as the table names it.
        let standing = |name: &str, of: &str| {
            let FoundCartridge { version_dir, id, channel, registry_url, version, sha256, .. } = found(of);
            let mut stands = DiscoveredCartridge::Directory {
                entry_point: version_dir.join("cart"),
                interpreter: None,
                version_dir,
                id,
                channel,
                registry_url,
                version,
                cap_groups: Vec::new(),
                sha256,
                bundled: false,
                replaced: false,
            };
            let kind = match name {
                "attached" => return stands,
                "awaits_greeting" => CartridgeAttachmentErrorKind::AwaitsGreeting,
                "awaits_registry" => CartridgeAttachmentErrorKind::RegistryUnverified,
                "copy" => CartridgeAttachmentErrorKind::Duplicate,
                "faulty" => CartridgeAttachmentErrorKind::Misplaced,
                "quarantined" => CartridgeAttachmentErrorKind::Quarantined,
                "disabled" => CartridgeAttachmentErrorKind::Disabled,
                "not_listed" => CartridgeAttachmentErrorKind::NotListed,
                "no_greeting" => CartridgeAttachmentErrorKind::HandshakeFailed,
                other => panic!("the model's table names a standing '{other}' nobody knows"),
            };
            stands.refuse(because(kind, name.to_string()));
            stands
        };
        let (mut tried, mut wrong) = (0, Vec::new());
        for row in rows("standing") {
            match row["kind"].as_str().unwrap() {
                "decide" => {
                    tried += 1;
                    let greetings = Greetings::default();
                    let key = GreetingKey {
                        sha256: "a".repeat(64),
                        entry: cartridge.entry.clone(),
                        interpreter: cartridge.interpreter.clone(),
                    };
                    match row["greeting"].as_str().unwrap() {
                        "not_yet" => {}
                        "greeted" => greetings.keep(key, Greeted::Said(recorded_cap_groups())),
                        "failed" => greetings.keep(key, Greeted::Failed { message: "no_greeting".to_string(), at_unix_seconds: 1 }),
                        other => panic!("the model's table names a greeting '{other}' nobody knows"),
                    }
                    let on_disk = match row["faulty"].as_bool().unwrap() {
                        true => Err(because(CartridgeAttachmentErrorKind::Misplaced, "faulty".to_string())),
                        false => Ok(OnDisk { cartridge: cartridge.clone(), recorded: None, install: InstallMark::of(Path::new("/installed/cart/1.0.0"), Path::new("/installed/cart/1.0.0/cart")) }),
                    };
                    let stands = decide(found("a"), on_disk, None, &Row(row), &greetings);
                    let came = match &stands.now {
                        DiscoveredCartridge::Directory { .. } => "attached",
                        DiscoveredCartridge::Incompatible { error, .. } => match error.kind {
                            CartridgeAttachmentErrorKind::AwaitsGreeting => "awaits_greeting",
                            CartridgeAttachmentErrorKind::RegistryUnverified => "awaits_registry",
                            _ => error.message.as_str(),
                        },
                    };
                    if row["standing"] != came || stands.awaited.is_some() != (came == "awaits_greeting") {
                        wrong.push(format!("{row}: {came}"));
                    }
                }
                "stays" => {
                    tried += 1;
                    let stands = |name: &str, of: &str| Stands { now: standing(name, of), install: None, awaited: None };
                    let (now, callable) = (row["now"].as_str().unwrap(), row["callable"].as_bool().unwrap());
                    let former_of = if row["same"] == true { "b" } else { "a" };
                    let formers: Vec<Former> = row["former"]
                        .as_str()
                        .map(|former| Former { was: standing(former, former_of), there: false })
                        .into_iter()
                        .collect();
                    let picture = Look { stands: vec![stands(now, "b")], ..Look::from(Vec::new()) }.picture(&formers, |_| callable, &Greetings::default());
                    let kept = formers.iter().any(|former| {
                        former_of != "b" && picture.0[0].now.sha256() == former.was.sha256()
                            || former_of == "b" && picture.0[0].now.standing() != standing(now, "b").standing()
                    });
                    if row["stays"] != kept {
                        wrong.push(format!("{row}: {kept}"));
                    }
                }
                "twins" => {
                    tried += 1;
                    let named: Vec<CartridgeAddress> = row["identities"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|id| CartridgeAddress {
                            registry_url: None,
                            channel: CartridgeChannel::Nightly,
                            id: id.as_str().unwrap().to_string(),
                            version: "1.0.0".to_string(),
                            sha256: "a".repeat(64),
                        })
                        .collect();
                    let came: Vec<usize> = twins(&named, |at| at.to_string()).into_iter().map(|(at, _)| at).collect();
                    if row["twins"] != serde_json::json!(came) {
                        wrong.push(format!("{row}: {came:?}"));
                    }
                }
                _ => {}
            }
        }
        conclude("standing", tried, wrong);
    }
}
