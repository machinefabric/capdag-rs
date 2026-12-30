//! Shared cartridge discovery.
//!
//! The on-disk scan + identity validation + HELLO probe that classifies each
//! installed cartridge version directory as attachable (`Directory`) or
//! `Incompatible`. A bundled cartridge is not probed: its build's signed
//! bundle manifest records what the probe would learn, and its bytes are held
//! to that manifest when a host starts it. This is the single source of truth used by BOTH:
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
use crate::cartridge_versions::{held_version, HeldVersion};
use crate::bifaci::relay_switch::{CartridgeAttachmentError, CartridgeAttachmentErrorKind};
use crate::CapGroup;
use std::path::{Path, PathBuf};
use tracing::{error, info, warn};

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
///   its HELLO probe, or, for a bundled cartridge, from its build's signed
///   bundle manifest. Its caps will be registered for dispatch.
/// - `Incompatible` — found on disk but failed a check. NOT spawned, caps never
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
        /// For a bundled cartridge, the directory hash its build's signed
        /// bundle manifest records; `None` for an installed or dev one.
        ///
        /// Discovery does not hash a bundled cartridge. A host holds its
        /// directory to this value each time it starts the cartridge
        /// ([`crate::bifaci::bundle_manifest::verify_content`]), and refuses to
        /// start one that was changed.
        bundle_sha256: Option<String>,
    },
    Incompatible {
        version_dir: PathBuf,
        id: String,
        channel: CartridgeChannel,
        registry_url: Option<String>,
        version: String,
        error: CartridgeAttachmentError,
    },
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
        Some(RegistryFolder::Dev) | None => newest_version_dir(version_dirs).cloned(),
    }
}

impl DiscoveredCartridge {
    pub fn version_dir(&self) -> &Path {
        match self {
            DiscoveredCartridge::Directory { version_dir, .. } | DiscoveredCartridge::Incompatible { version_dir, .. } => version_dir,
        }
    }

    /// Whether this is a registry's cartridge that was built for another
    /// fabric manifest than this host reads, and nothing else is wrong with
    /// it: it is installed, and needs an update for this host. A dev cartridge
    /// is its author's to build again, and a bundled one its build's fault.
    pub fn needs_update(&self) -> bool {
        match self {
            DiscoveredCartridge::Incompatible { error, registry_url: Some(_), version_dir, .. }
                if error.kind == CartridgeAttachmentErrorKind::FabricManifestVersionMismatch =>
            {
                CartridgeJson::installed_from_in(version_dir)
                    != Some(crate::bifaci::cartridge_json::CartridgeInstallSource::Bundle)
            }
            _ => false,
        }
    }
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
    probe_within(path, interpreter, crate::bifaci::host_runtime::CARTRIDGE_START_TIMEOUT).await
}

/// [`probe_cartridge_cap_groups`], giving the cartridge `limit` to greet.
async fn probe_within(
    path: &Path,
    interpreter: Option<&Path>,
    limit: std::time::Duration,
) -> anyhow::Result<Vec<CapGroup>> {
    use crate::{handshake, FrameReader, FrameWriter};
    use tokio::io::{BufReader, BufWriter};

    // Through the launcher, because a dev cartridge's entry may be a script
    // and Windows cannot execute one. See `bifaci::launch`.
    let mut command = crate::bifaci::launch::tokio_command(path, interpreter);
    command
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        // Whoever stops waiting for its greeting stops it.
        .kill_on_drop(true);
    let mut child = crate::bifaci::launch::spawn(command)
        .await
        .map_err(|e| anyhow::anyhow!("Failed to spawn cartridge {:?}: {}", path, e))?;
    // Whatever comes of it, the cartridge is stopped with what it started.
    let group = crate::bifaci::launch::GroupStop::of(&child);
    let stderr = crate::bifaci::launch::drain_stderr_tail(
        child
            .stderr
            .take()
            .ok_or_else(|| anyhow::anyhow!("cartridge {:?} stderr pipe missing", path))?,
    );

    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| anyhow::anyhow!("cartridge {:?} stdin pipe missing", path))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow::anyhow!("cartridge {:?} stdout pipe missing", path))?;

    let mut reader = FrameReader::new(BufReader::new(stdout));
    let mut writer = FrameWriter::new(BufWriter::new(stdin));

    let greeted = match tokio::time::timeout(limit, handshake(&mut reader, &mut writer)).await {
        Ok(Ok(result)) => Ok(result),
        Ok(Err(e)) => Err(format!("cartridge {:?} HELLO failed: {}", path, e)),
        Err(_) => Err(format!(
            "cartridge {:?} was started but did not greet its host within {} s, so it was stopped",
            path,
            limit.as_secs()
        )),
    };
    let result = match greeted {
        Ok(result) => result,
        Err(why) => {
            drop(group);
            let _ = child.start_kill();
            return Err(anyhow::anyhow!(crate::bifaci::launch::with_stderr(why, stderr).await));
        }
    };

    // SIGKILL immediately — we have the manifest and don't wait for a clean exit.
    if let Err(e) = child.start_kill() {
        warn!(path = %path.display(), error = %e, "probe_cartridge_cap_groups: start_kill failed (process may have already exited)");
    }

    let manifest = CapManifest::from_advertised(&result.manifest).map_err(|e| {
        let preview = String::from_utf8_lossy(&result.manifest[..result.manifest.len().min(500)]);
        anyhow::anyhow!("cartridge {:?} invalid manifest ({}): {}", path, e, preview)
    })?;

    Ok(manifest.cap_groups)
}

/// Discover every cartridge under `{cartridges_root}/{slug}/{channel}/`, where
/// slug+channel come from `identity`. Each cartridge name directory's newest
/// version is validated against `identity` and probed; the result is the full
/// classified roster (attachable + incompatible). An empty/absent scan root is
/// not an error — it yields an empty roster. A real IO failure reading an
/// existing scan root IS an error (it would otherwise masquerade as "no
/// cartridges installed").
pub async fn discover_cartridges(
    cartridges_root: &Path,
    identity: &DiscoveryIdentity,
) -> anyhow::Result<Vec<DiscoveredCartridge>> {
    discover_within(cartridges_root, identity, crate::bifaci::host_runtime::CARTRIDGE_START_TIMEOUT).await
}

/// How many cartridges are greeted at the same time.
pub(crate) const GREETED_TOGETHER: usize = 8;

/// A cartridge the scan came to: classified by what is on disk, or one that has
/// to be started to say what it can do.
pub(crate) enum Scanned {
    Classified(DiscoveredCartridge),
    ToGreet { version_dir: PathBuf, cartridge: CartridgeJson },
}

/// [`discover_cartridges`], giving each cartridge it starts `limit` to greet.
async fn discover_within(
    cartridges_root: &Path,
    identity: &DiscoveryIdentity,
    limit: std::time::Duration,
) -> anyhow::Result<Vec<DiscoveredCartridge>> {
    let scanned = scan(cartridges_root, identity)?;

    // Greeted side by side, so that cartridges that never answer are waited for
    // together and not one after another. The roster keeps the scan's order.
    let places = std::sync::Arc::new(tokio::sync::Semaphore::new(GREETED_TOGETHER));
    let mut greetings = Vec::with_capacity(scanned.len());
    for found in scanned {
        let places = places.clone();
        greetings.push(match found {
            Scanned::Classified(classified) => Greeting::Done(classified),
            Scanned::ToGreet { version_dir, cartridge } => Greeting::Going(tokio::spawn(async move {
                let _place = places.acquire_owned().await.expect("the places are never closed");
                greet(version_dir, cartridge, limit).await
            })),
        });
    }
    let mut discovered = Vec::with_capacity(greetings.len());
    for greeting in greetings {
        discovered.push(match greeting {
            Greeting::Done(classified) => classified,
            Greeting::Going(task) => {
                task.await.map_err(|e| anyhow::anyhow!("greeting a cartridge did not finish: {e}"))?
            }
        });
    }
    Ok(discovered)
}

/// Every cartridge on disk under `cartridges_root` that a host of `identity`
/// has to do with, starting none.
pub(crate) fn scan(cartridges_root: &Path, identity: &DiscoveryIdentity) -> anyhow::Result<Vec<Scanned>> {
    if !cartridges_root.is_dir() {
        return Ok(Vec::new());
    }
    let mut scanned: Vec<Scanned> = Vec::new();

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
        .map_err(|e| anyhow::anyhow!("read_dir({}): {}", cartridges_root.display(), e))?;

    for slug_entry in slug_entries {
        let slug_entry = slug_entry.map_err(|e| {
            anyhow::anyhow!("read_dir entry in {}: {}", cartridges_root.display(), e)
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
        scan_channel_root(&scan_root, &folder, identity, &mut scanned)?;
    }
    Ok(scanned)
}

enum Greeting {
    Done(DiscoveredCartridge),
    Going(tokio::task::JoinHandle<DiscoveredCartridge>),
}

/// Start the cartridge in `version_dir` for what it can do, and classify it by
/// whether it says so.
pub(crate) async fn greet(version_dir: PathBuf, cj: CartridgeJson, limit: std::time::Duration) -> DiscoveredCartridge {
    let entry_point = cj.resolve_entry_point(&version_dir);
    let interpreter = cj.interpreter_path();
    match probe_within(&entry_point, interpreter.as_deref(), limit).await {
        Ok(cap_groups) => DiscoveredCartridge::Directory {
            entry_point,
            interpreter,
            version_dir,
            id: cj.name,
            channel: cj.channel,
            registry_url: cj.registry_url,
            version: cj.version,
            cap_groups,
            bundle_sha256: None,
        },
        Err(e) => {
            error!(cartridge = %version_dir.display(), error = %e, "Failed to probe cartridge entry point — surfacing as incompatible");
            DiscoveredCartridge::Incompatible {
                version_dir,
                id: cj.name,
                channel: cj.channel,
                registry_url: cj.registry_url,
                version: cj.version,
                error: CartridgeAttachmentError {
                    kind: CartridgeAttachmentErrorKind::HandshakeFailed,
                    message: format!("HELLO handshake / cap discovery probe failed: {}", e),
                    detected_at_unix_seconds: unix_seconds_now(),
                },
            }
        }
    }
}

/// Scan one `{slug}/{channel}/` root: classify each cartridge name directory's
/// newest version against the host identity and the registry folder it sits
/// under. `folder` is that folder, opened through its charter — or why it
/// could not be — passed to `read_from_dir` so the charter rule (folder's
/// anchor ⇔ `registry_url`) is enforced per cartridge. Appends results to
/// `scanned`.
fn scan_channel_root(
    scan_root: &Path,
    folder: &Result<RegistryFolder, String>,
    identity: &DiscoveryIdentity,
    scanned: &mut Vec<Scanned>,
) -> anyhow::Result<()> {
    let name_entries = std::fs::read_dir(scan_root)
        .map_err(|e| anyhow::anyhow!("read_dir({}): {}", scan_root.display(), e))?;

    for entry in name_entries {
        let entry = entry
            .map_err(|e| anyhow::anyhow!("read_dir entry in {}: {}", scan_root.display(), e))?;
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
                error!(dir = %version_dir.display(), reason = %reason, "registry folder has no charter that verifies — surfacing as incompatible");
                scanned.push(Scanned::Classified(DiscoveredCartridge::Incompatible {
                    version_dir: version_dir.clone(),
                    id: path_derived_name.clone(),
                    channel: identity.channel,
                    registry_url: None,
                    version: path_derived_version.clone(),
                    error: CartridgeAttachmentError {
                        kind: CartridgeAttachmentErrorKind::Misplaced,
                        message: format!(
                            "the registry folder {} has no charter that verifies: {reason}",
                            scan_root.parent().and_then(Path::parent).unwrap_or(scan_root).display()
                        ),
                        detected_at_unix_seconds: detected_at,
                    },
                }));
                continue;
            }
        };
        let cj = match CartridgeJson::read_from_dir(version_dir, opened) {
            Ok(cj) => cj,
            Err(e) => {
                error!(dir = %version_dir.display(), folder = %opened.slug(), error = %e, "cartridge.json invalid or mis-placed — surfacing as incompatible");
                scanned.push(Scanned::Classified(DiscoveredCartridge::Incompatible {
                    version_dir: version_dir.clone(),
                    id: path_derived_name.clone(),
                    channel: identity.channel,
                    registry_url: identity.registry_url.clone(),
                    version: path_derived_version.clone(),
                    error: unreadable(&e, opened.slug()).at(detected_at),
                }));
                continue;
            }
        };

        match admission(&cj, &identity.attach_terms()) {
            Err(refused) => {
                let found = DiscoveredCartridge::Incompatible {
                    version_dir: version_dir.clone(),
                    id: cj.name.clone(),
                    channel: cj.channel,
                    registry_url: cj.registry_url.clone(),
                    version: cj.version.clone(),
                    error: refused.clone().at(detected_at),
                };
                // Nothing is wrong with one that only needs an update: whoever
                // shows the roster says so.
                if found.needs_update() {
                    info!(cartridge = %version_dir.display(), name = %cj.name, version = %cj.version, reason = %refused.message, "cartridge needs an update for this host");
                } else {
                    error!(cartridge = %version_dir.display(), name = %cj.name, version = %cj.version, reason = %refused.message, "cartridge refused — surfacing as incompatible");
                }
                scanned.push(Scanned::Classified(found));
                continue;
            }
            // A bundled cartridge is neither started nor hashed here: its
            // build's signed bundle manifest records the caps a probe would
            // learn, and a host holds its bytes to the recorded hash when it
            // starts it, which is when they are about to run.
            Ok(Admission::Bundled(recorded)) => {
                scanned.push(Scanned::Classified(DiscoveredCartridge::Directory {
                    entry_point: cj.resolve_entry_point(version_dir),
                    interpreter: cj.interpreter_path(),
                    version_dir: version_dir.clone(),
                    id: cj.name,
                    channel: cj.channel,
                    registry_url: cj.registry_url,
                    version: cj.version,
                    cap_groups: recorded.cap_groups.clone(),
                    bundle_sha256: Some(recorded.sha256.clone()),
                }));
                continue;
            }
            Ok(Admission::Probe) => scanned.push(Scanned::ToGreet { version_dir: version_dir.clone(), cartridge: cj }),
        }
    }

    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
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

    fn fixture_trust() -> CharterTrust {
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

    pub(crate) fn nightly_dev_identity() -> DiscoveryIdentity {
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
    pub(crate) fn install_fixture(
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

    pub(crate) fn dev_cartridge_json(channel: &str, fabric_manifest_version: u32) -> String {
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
        let out = discover_cartridges(root.path(), &nightly_dev_identity())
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
        let out = discover_cartridges(root.path(), &nightly_dev_identity())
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
        let out = discover_cartridges(root.path(), &nightly_dev_identity())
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
        let out = discover_cartridges(root.path(), &nightly_dev_identity())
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
        let out = discover_cartridges(root.path(), &nightly_dev_identity())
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
            let mut out = discover_cartridges(root.path(), &nightly_dev_identity()).await.unwrap();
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
        let out = discover_cartridges(root.path(), &nightly_dev_identity()).await.unwrap();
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

    // TEST20309: a cartridge that only needs an update is no error, and is not
    // logged as one: the command shows warnings and errors to the person, and says
    // the update in its own words. One that is refused still is.
    #[tokio::test]
    async fn test20309_a_cartridge_that_needs_an_update_is_not_logged_as_an_error() {
        async fn worst(slug: &str, json: String) -> Vec<(tracing::Level, String)> {
            let root = tempdir().unwrap();
            store_charter(root.path(), SLUG);
            install_fixture(root.path(), slug, "nightly", "cart", "1.0.0", Some(&json), "cart");
            let (_collecting, logged) = crate::bifaci::logged::collect();
            discover_cartridges(root.path(), &nightly_dev_identity()).await.unwrap();
            let logged = logged.lock().unwrap();
            logged.iter().filter(|(level, _)| *level <= tracing::Level::WARN).cloned().collect()
        }
        assert_eq!(worst(SLUG, registry_cartridge_json(ANCHOR, "nightly", 2)).await, []);
        let dev = registry_cartridge_json(ANCHOR, "nightly", 2).replace(&format!("\"{ANCHOR}\""), "null");
        let refused = worst("dev", dev).await;
        assert!(matches!(refused.as_slice(), [(tracing::Level::ERROR, _)]), "{refused:?}");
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
        let out = discover_cartridges(root.path(), &nightly_dev_identity())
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
            Some(&dev_cartridge_json("nightly", 1)),
            "cart",
        );
        install_fixture(
            root.path(),
            SLUG,
            "nightly",
            "regcart",
            "1.0.0",
            Some(&registry_cartridge_json(ANCHOR, "nightly", 1)),
            "cart",
        );
        let out = discover_cartridges(root.path(), &host).await.unwrap();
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
        let out = discover_cartridges(root.path(), &nightly_dev_identity())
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
        let out = discover_cartridges(root.path(), &nightly_dev_identity())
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
        let out = discover_cartridges(root.path(), &nightly_dev_identity())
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
        let out = discover_cartridges(unchartered.path(), &nightly_dev_identity()).await.unwrap();
        expect_incompatible(&out, CartridgeAttachmentErrorKind::Misplaced);
        if let DiscoveredCartridge::Incompatible { error, .. } = &out[0] {
            assert!(error.message.contains("no charter that verifies"), "{}", error.message);
        }

        // The registry's charter, stored in a folder of another name.
        let renamed = tempdir().unwrap();
        store_charter(renamed.path(), "cartridges.example.com");
        install_fixture(renamed.path(), "cartridges.example.com", "nightly", "cart", "1.0.0", Some(&json), "cart");
        let out = discover_cartridges(renamed.path(), &nightly_dev_identity()).await.unwrap();
        expect_incompatible(&out, CartridgeAttachmentErrorKind::Misplaced);

        // Its charter, in the folder the charter names: placement holds, and
        // discovery goes on to probe the (fake) binary.
        let placed = tempdir().unwrap();
        store_charter(placed.path(), SLUG);
        install_fixture(placed.path(), SLUG, "nightly", "cart", "1.0.0", Some(&json), "cart");
        let out = discover_cartridges(placed.path(), &nightly_dev_identity()).await.unwrap();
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
        let out = discover_cartridges(root.path(), &nightly_dev_identity())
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

        let out = discover_cartridges(root.path(), &bundled_identity(recorded("a".repeat(64), 1)))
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
        let out = discover_cartridges(root.path(), &bundled_identity(other)).await.unwrap();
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

        let out = discover_cartridges(root.path(), &bundled_identity(recorded("f".repeat(64), 1)))
            .await
            .unwrap();
        match &out[..] {
            [DiscoveredCartridge::Directory { cap_groups, bundle_sha256, version_dir, entry_point, .. }] => {
                assert_eq!(cap_groups, &recorded_cap_groups(), "the caps must be the recorded ones");
                assert_eq!(bundle_sha256.as_deref(), Some("f".repeat(64).as_str()));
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

        let out = discover_cartridges(root.path(), &bundled_identity(recorded("a".repeat(64), 2)))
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
    #[cfg(unix)]
    #[tokio::test]
    async fn test25063_cartridges_that_never_greet_do_not_hold_discovery_up() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempdir().unwrap();
        let json = dev_cartridge_json("nightly", 1);
        let place = |name: &str, does: &str| {
            let json = json.replace(r#""name":"cart""#, &format!(r#""name":"{name}""#));
            install_fixture(root.path(), "dev", "nightly", name, "1.0.0", Some(&json), "cart");
            let entry = root.path().join("dev").join(format!("v{}", crate::CARTRIDGE_REGISTRY_VERSION)).join("nightly").join(name).join("1.0.0").join("cart");
            fs::write(&entry, format!("#!/bin/sh\n{does}\n")).unwrap();
            fs::set_permissions(&entry, fs::Permissions::from_mode(0o755)).unwrap();
        };
        let silent = ["silent-a", "silent-b", "silent-c", "silent-d"];
        for name in silent {
            place(name, "exec sleep 300");
        }
        place("ends", "exit 3");

        let limit = std::time::Duration::from_secs(2);
        let began = std::time::Instant::now();
        let found = discover_within(root.path(), &nightly_dev_identity(), limit).await.unwrap();
        assert!(began.elapsed() < limit * 3, "waited for together, not {:?}", began.elapsed());
        assert_eq!(found.len(), 5);
        for cartridge in &found {
            let DiscoveredCartridge::Incompatible { id, error, .. } = cartridge else { panic!("none of them runs: {cartridge:?}") };
            assert_eq!(error.kind, CartridgeAttachmentErrorKind::HandshakeFailed);
            let stopped = error.message.contains("did not greet its host within 2 s, so it was stopped");
            assert_eq!(stopped, silent.contains(&id.as_str()), "{id}: {}", error.message);
        }
    }

    // TEST25081: a cartridge that started a helper of its own, which holds its
    // output open, is reported as soon as another is: one that answers wrongly
    // at once, one that never answers at the limit, each with what it wrote.
    // The helper is stopped with it.
    #[cfg(unix)]
    #[tokio::test]
    async fn test25081_a_broken_cartridges_helper_does_not_hold_its_report_back() {
        use std::os::unix::fs::PermissionsExt;
        let limit = std::time::Duration::from_secs(2);
        for (says, at_most) in [("echo nonsense", limit), ("true", limit * 2)] {
            let root = tempdir().unwrap();
            let helper = root.path().join("helper");
            install_fixture(root.path(), "dev", "nightly", "cart", "1.0.0", Some(&dev_cartridge_json("nightly", 1)), "cart");
            let entry = root.path().join(format!("dev/v{}/nightly/cart/1.0.0/cart", crate::CARTRIDGE_REGISTRY_VERSION));
            let does = format!("sleep 300 &\necho $! > '{}'\necho 'no model file' >&2\n{says}\nwait", helper.display());
            fs::write(&entry, format!("#!/bin/sh\n{does}\n")).unwrap();
            fs::set_permissions(&entry, fs::Permissions::from_mode(0o755)).unwrap();

            let identity = nightly_dev_identity();
            let found = tokio::time::timeout(at_most, discover_within(root.path(), &identity, limit)).await;
            let found = found.unwrap_or_else(|_| panic!("{says}: its helper holds it back")).unwrap();
            let [DiscoveredCartridge::Incompatible { error, .. }] = &found[..] else { panic!("it does not run: {found:?}") };
            assert!(error.message.contains("no model file"), "{}", error.message);

            let helper: i32 = fs::read_to_string(&helper).unwrap().trim().parse().unwrap();
            let ends = std::time::Instant::now() + limit;
            // SAFETY: signal 0 asks whether the process is there, and sends nothing.
            while unsafe { libc::kill(helper, 0) } == 0 {
                assert!(std::time::Instant::now() < ends, "{says}: its helper {helper} is left running");
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        }
    }
}
