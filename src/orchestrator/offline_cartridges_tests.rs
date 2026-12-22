//! A cartridge installed from a registry, run with no network: against the
//! registry's manifest this machine last verified, which a verified sync keeps
//! beside the registry's charter.
//!
//! The registry is real: served over http on the loopback interface (which a
//! charter may name for a test), its charter, its manifest and the cartridge's
//! binary signed by a release line the tests make ([`crate::test_signing`]),
//! and the manager under test fetches, verifies and installs from it as it
//! does from a published one. "No network" is either the command's own
//! `--offline` ([`CartridgeManager::offline`]) or a registry that takes every
//! connection and closes it without a word.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use super::*;
use crate::bifaci::cartridge_json::CartridgeJson;
use crate::bifaci::cartridge_repo::{
    CartridgeBinaryInfo, CartridgeBuild, CartridgeChannel, CartridgeChannelEntries, CartridgeDistributionInfo,
    CartridgeRegistry, CartridgeRegistryChannels, CartridgeRegistryEntry, CartridgeVersionData, KEPT_MANIFEST_FILE,
    KEPT_MANIFEST_SIG_FILE,
};
use crate::bifaci::charter::RegistryFolder;
use crate::fabric::stub_registry::{Answer, StubRegistry};
use crate::test_signing::Line;

const FABRIC: &str = "https://fabric.example";
const ID: &str = "testcart";
const VERSION: &str = "1.0.0";
const SLUG: &str = "cartridges.test";

/// A registry publishing [`ID`] at [`VERSION`] for this platform, signed by
/// `line`, served until it is taken down.
struct Published {
    line: Line,
    stub: StubRegistry,
    anchor: String,
    down: Arc<AtomicBool>,
    manifest: Vec<u8>,
    signature: Vec<u8>,
}

impl Published {
    async fn start() -> Published {
        Self::start_with(|_| ()).await
    }

    /// A registry whose entry for [`ID`] `change` has made what it is.
    async fn start_with(change: impl FnOnce(&mut CartridgeRegistryEntry)) -> Published {
        Self::start_serving(b"#!/bin/sh\necho testcart\n".to_vec(), change).await
    }

    /// The same, whose every build's binary is `binary`.
    async fn start_serving(binary: Vec<u8>, change: impl FnOnce(&mut CartridgeRegistryEntry)) -> Published {
        let line = Line::current();
        let served: Arc<Mutex<HashMap<String, Vec<u8>>>> = Arc::new(Mutex::new(HashMap::new()));
        let down = Arc::new(AtomicBool::new(false));
        let stub = {
            let served = Arc::clone(&served);
            let down = Arc::clone(&down);
            StubRegistry::start(move |path| {
                if down.load(Ordering::SeqCst) {
                    return Answer::Hangup;
                }
                let path = path.split('?').next().unwrap_or(path);
                match served.lock().unwrap().get(path) {
                    Some(body) => Answer::Body(body.clone()),
                    None => Answer::Status(404),
                }
            })
            .await
        };
        let anchor = format!("{}/cartridges", stub.anchor);
        let (charter, charter_signature) = line.charter(serde_json::json!({
            "format": "machinefabric-registry-charter/1",
            "anchor": anchor,
            "kind": "cartridges",
            "slug": SLUG,
            "environment": "prod",
            "locations": { "manifest": format!("{anchor}/v{{registry_version}}/manifest") },
            "fabric": FABRIC,
            "issued_at": line.issued_at,
            "not_after": null,
        }));
        let manifest = manifest(&line, &anchor, &format!("{}/bin", stub.anchor), &binary, change);
        let signature = line.sign(&manifest);
        {
            let mut table = served.lock().unwrap();
            let manifest_path = format!("/cartridges/v{}/manifest", crate::CARTRIDGE_REGISTRY_VERSION);
            table.insert("/cartridges/charter.json".to_string(), charter);
            table.insert("/cartridges/charter.json.sig".to_string(), charter_signature);
            table.insert(format!("{manifest_path}.sig"), signature.clone());
            table.insert(manifest_path, manifest.clone());
            table.insert("/bin".to_string(), binary.clone());
        }
        Published { line, stub, anchor, down, manifest, signature }
    }

    /// A manager of this registry installing into `dir`, online.
    fn manager(&self, dir: &Path) -> CartridgeManager {
        CartridgeManager::new(
            dir.to_path_buf(),
            Some(self.anchor.clone()),
            CartridgeChannel::Release,
            crate::FABRIC_MANIFEST_VERSION,
            Vec::new(),
            Some(self.line.trust()),
            FABRIC.to_string(),
            self.line.charter_trust(),
        )
    }

    /// The registry takes every connection and closes it without a word.
    fn take_down(&self) {
        self.down.store(true, Ordering::SeqCst);
    }

    /// The registry's folder of the cartridges root `dir`.
    fn folder(&self, dir: &Path) -> PathBuf {
        dir.join(SLUG)
    }

    /// Where [`ID`] is installed at `version` under `dir`.
    fn version_dir(&self, dir: &Path, version: &str) -> PathBuf {
        self.folder(dir)
            .join(format!("v{}", crate::CARTRIDGE_REGISTRY_VERSION))
            .join("release")
            .join(ID)
            .join(version)
    }
}

/// The registry's manifest: [`ID`] at [`VERSION`], its binary at `binary_url`.
fn manifest(
    line: &Line,
    anchor: &str,
    binary_url: &str,
    binary: &[u8],
    change: impl FnOnce(&mut CartridgeRegistryEntry),
) -> Vec<u8> {
    use sha2::{Digest, Sha256};
    let sha256 = format!("{:x}", Sha256::digest(binary));
    let build = CartridgeBuild {
        platform: detect_platform(),
        fabric_manifest_version: Some(crate::FABRIC_MANIFEST_VERSION),
        glibc: cfg!(target_os = "linux").then(|| crate::GlibcVersion::new(2, 2)),
        packages: Some(vec![CartridgeDistributionInfo {
            name: format!("{ID}-{VERSION}.tar.gz"),
            sha256: sha256.clone(),
            size: binary.len() as u64,
            url: format!("{binary_url}.tar.gz"),
            format: Some("targz".to_string()),
        }]),
        binary: Some(CartridgeBinaryInfo {
            name: format!("{ID}-{VERSION}.bin"),
            sha256,
            size: binary.len() as u64,
            url: binary_url.to_string(),
            signature: line.release.minisign(binary),
        }),
        libraries: Vec::new(),
    };
    let mut entry = CartridgeRegistryEntry {
        name: ID.to_string(),
        description: "A cartridge of the test registry".to_string(),
        author: "Tests".to_string(),
        page_url: String::new(),
        team_id: "TEAM".to_string(),
        min_app_version: String::new(),
        cap_groups: Vec::new(),
        categories: Vec::new(),
        tags: Vec::new(),
        latest_version: VERSION.to_string(),
        versions: HashMap::from([(
            VERSION.to_string(),
            CartridgeVersionData {
                release_date: "2026-12-01".to_string(),
                changelog: Vec::new(),
                min_app_version: String::new(),
                builds: vec![build],
                notes_url: None,
            },
        )]),
    };
    change(&mut entry);
    let registry = CartridgeRegistry {
        schema_version: crate::CARTRIDGE_REGISTRY_SCHEMA_VERSION.to_string(),
        registry_version: crate::CARTRIDGE_REGISTRY_VERSION,
        last_updated: "2026-12-01".to_string(),
        registry_url: anchor.to_string(),
        fabric_registry_url: FABRIC.to_string(),
        channels: CartridgeRegistryChannels {
            release: CartridgeChannelEntries { cartridges: HashMap::from([(ID.to_string(), entry)]) },
            nightly: CartridgeChannelEntries::default(),
        },
    };
    serde_json::to_vec(&registry).unwrap()
}

/// [`ID`] installed into `dir` from `published` by a manager online: what a
/// `capdag cartridge install` does. Answers where it is.
async fn installed(published: &Published, dir: &Path) -> PathBuf {
    let mut manager = published.manager(dir);
    manager.init().await.expect("the signed registry syncs");
    manager.get_cartridge_path(ID).await.expect("the signed cartridge installs")
}

/// A manager of `published` for a command given `--offline`, initialised.
async fn offline(published: &Published, dir: &Path) -> CartridgeManager {
    let mut manager = published.manager(dir).offline();
    manager.init().await.expect("an offline manager starts on what this machine holds");
    manager
}

fn offline_reason(error: ExecutionError) -> (String, String) {
    match error {
        ExecutionError::CartridgeOffline { reason, hint } => (reason, hint),
        other => panic!("not a cartridge that cannot be run offline: {other:?}"),
    }
}

// TEST8531: a verified sync keeps the registry's manifest beside its charter,
// exactly as served, with its signature; a cartridge installed then runs with
// --offline, verified against that kept manifest, and nothing is asked of the
// registry
#[tokio::test]
async fn test8531_an_installed_cartridge_runs_offline_on_the_manifest_kept_at_its_install() {
    let published = Published::start().await;
    let dir = tempfile::tempdir().unwrap();
    let path = installed(&published, dir.path()).await;
    let folder = published.folder(dir.path());
    assert_eq!(std::fs::read(folder.join(KEPT_MANIFEST_FILE)).unwrap(), published.manifest, "kept as served");
    assert_eq!(std::fs::read(folder.join(KEPT_MANIFEST_SIG_FILE)).unwrap(), published.signature, "with its signature");

    let asked = published.stub.total_requests();
    let manager = offline(&published, dir.path()).await;
    assert_eq!(manager.get_cartridge_path(ID).await.expect("the installed cartridge runs offline"), path);
    assert_eq!(published.stub.total_requests(), asked, "nothing is asked of the registry offline");
}

// TEST8533: a registry that cannot be reached puts the manager offline at its
// start, once: the installed cartridge runs as the kept manifest lists it,
// and nothing is downloaded or retried
#[tokio::test]
async fn test8533_an_unreachable_registry_runs_the_installed_cartridge_as_it_was_last_verified() {
    let published = Published::start().await;
    let dir = tempfile::tempdir().unwrap();
    let path = installed(&published, dir.path()).await;
    published.take_down();

    let mut manager = published.manager(dir.path());
    manager.init().await.expect("an unreachable registry is not a refused one");
    assert!(manager.unreachable().is_some(), "the manager knows the registry gave no answer");
    let asked = published.stub.total_requests();
    assert_eq!(manager.get_cartridge_path(ID).await.expect("the installed cartridge runs"), path);
    assert_eq!(published.stub.total_requests(), asked, "nothing more is asked of a registry found unreachable");
}

// TEST8534: with no network and no manifest of the registry kept, an
// installed cartridge is not run: the refusal says why, and what brings the
// manifest once connected
#[tokio::test]
async fn test8534_with_no_manifest_kept_an_installed_cartridge_is_refused_saying_why() {
    let published = Published::start().await;
    let dir = tempfile::tempdir().unwrap();
    installed(&published, dir.path()).await;
    std::fs::remove_file(published.folder(dir.path()).join(KEPT_MANIFEST_FILE)).unwrap();

    let manager = offline(&published, dir.path()).await;
    let (reason, hint) = offline_reason(manager.get_cartridge_path(ID).await.unwrap_err());
    assert_eq!(
        reason,
        format!("{ID} cannot be verified: no manifest of {} is kept on this machine, and --offline was given", published.anchor)
    );
    assert_eq!(hint, format!("drop --offline, or connect and run `capdag cartridge install {ID}`"));
}

// TEST8535: offline, an installed version the kept manifest does not list is
// not run, and nothing is removed or installed in its place
#[tokio::test]
async fn test8535_an_installed_version_the_kept_manifest_does_not_list_is_refused() {
    let published = Published::start().await;
    let dir = tempfile::tempdir().unwrap();
    installed(&published, dir.path()).await;
    let listed = published.version_dir(dir.path(), VERSION);
    let other = published.version_dir(dir.path(), "0.9.0");
    std::fs::rename(&listed, &other).unwrap();
    let folder = RegistryFolder::open(&published.folder(dir.path()), &published.line.charter_trust(), Some("prod"), mg_srel::unix_now())
        .expect("the stored charter verifies");
    let mut record = CartridgeJson::read_from_dir(&other, &folder).unwrap();
    record.version = "0.9.0".to_string();
    record.write_to_dir(&other).unwrap();

    let manager = offline(&published, dir.path()).await;
    let (reason, _) = offline_reason(manager.get_cartridge_path(ID).await.unwrap_err());
    assert_eq!(reason, format!("{ID} 0.9.0 is not listed by the manifest {} last gave", published.anchor));
    assert!(other.is_dir(), "the installed version is left as it is");
    assert!(!listed.exists(), "nothing is installed in its place");
}

// TEST8536: offline, an installed binary that is not the one the kept
// manifest vouches for is refused as an installed cartridge that cannot be
// used; it is not removed, and nothing is downloaded
#[tokio::test]
async fn test8536_offline_a_changed_installed_binary_is_refused_and_left_in_place() {
    let published = Published::start().await;
    let dir = tempfile::tempdir().unwrap();
    let path = installed(&published, dir.path()).await;
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[0] ^= 0x01;
    std::fs::write(&path, &bytes).unwrap();

    let asked = published.stub.total_requests();
    let manager = offline(&published, dir.path()).await;
    let error = manager.get_cartridge_path(ID).await.unwrap_err();
    let (refused, version_dir) = error.refused_cartridge().expect("an installed cartridge that cannot be used");
    assert_eq!(refused, ID);
    assert_eq!(version_dir, published.version_dir(dir.path(), VERSION));
    assert!(error.to_string().contains("failed verification against the manifest"), "{error}");
    assert_eq!(std::fs::read(&path).unwrap(), bytes, "the installed bytes are left as they are");
    assert_eq!(published.stub.total_requests(), asked, "nothing is downloaded offline");
}

// TEST8537: offline, a cartridge of the registry that is not installed is
// refused, naming the command that installs it once connected
#[tokio::test]
async fn test8537_offline_a_cartridge_not_installed_is_refused_naming_its_install() {
    let published = Published::start().await;
    let dir = tempfile::tempdir().unwrap();
    let mut manager = published.manager(dir.path());
    manager.init().await.expect("the signed registry syncs");
    assert!(published.folder(dir.path()).join(KEPT_MANIFEST_FILE).is_file(), "a verified sync keeps the manifest");

    let manager = offline(&published, dir.path()).await;
    let (reason, hint) = offline_reason(manager.get_cartridge_path(ID).await.unwrap_err());
    assert_eq!(reason, format!("{ID} is not installed on this machine, and --offline was given"));
    assert_eq!(hint, format!("drop --offline, or connect and run `capdag cartridge install {ID}`"));
}

// TEST8538: a kept manifest that is not the one its signature signs is
// refused when the manager starts offline, as a fetched one would be
#[tokio::test]
async fn test8538_a_kept_manifest_its_signature_does_not_sign_is_refused() {
    let published = Published::start().await;
    let dir = tempfile::tempdir().unwrap();
    installed(&published, dir.path()).await;
    let kept = published.folder(dir.path()).join(KEPT_MANIFEST_FILE);
    let mut bytes = std::fs::read(&kept).unwrap();
    let at = bytes.iter().position(|b| *b == b'T').expect("the manifest names its team");
    bytes[at] = b'X';
    std::fs::write(&kept, bytes).unwrap();

    let mut manager = published.manager(dir.path()).offline();
    let error = manager.init().await.unwrap_err();
    assert!(error.to_string().contains("kept on this machine cannot be used"), "{error}");
    assert!(error.to_string().contains("signature chain verification FAILED"), "{error}");
}

/// A newer version than [`VERSION`], whose build asks for a glibc no system
/// has, listed as the latest.
#[cfg(target_os = "linux")]
fn a_newer_version_no_system_runs(entry: &mut CartridgeRegistryEntry) {
    let mut newer = entry.versions[VERSION].clone();
    newer.builds[0].glibc = Some("99.1".parse().unwrap());
    entry.versions.insert("2.0.0".to_string(), newer);
    entry.latest_version = "2.0.0".to_string();
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn this_glibc() -> crate::GlibcVersion {
    crate::HostSystem::current().glibc.expect("this system's glibc")
}

// TEST8572: a cartridge whose binary needs a newer glibc than this system has
// is refused before anything of it is downloaded, naming the cartridge, the
// glibc it needs and the one the system has, and leaves nothing installed for
// a later command to find
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[tokio::test]
async fn test8572_a_cartridge_needing_a_newer_glibc_is_refused_before_it_is_downloaded() {
    let published = Published::start_with(|entry| {
        a_newer_version_no_system_runs(entry);
        entry.versions.remove(VERSION);
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    let mut manager = published.manager(dir.path());
    manager.init().await.expect("the signed registry syncs");
    let error = manager.get_cartridge_path(ID).await.expect_err("no system runs it").to_string();
    assert!(
        error.contains(&format!(
            "no version of {ID} runs here: the least any needs is glibc 99.1, and this system has {}",
            this_glibc()
        )),
        "{error}"
    );
    let asked = published.stub.requested();
    assert!(!asked.iter().any(|path| path.starts_with("/bin")), "the binary was asked for: {asked:?}");
    assert!(!published.version_dir(dir.path(), "2.0.0").parent().unwrap().exists(), "something was installed");
}

// TEST8573: when the newest version needs a newer glibc than this system has,
// the newest that runs is installed, and what installed it is told why it is
// not the newest; an install already there says nothing of it again
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[tokio::test]
async fn test8573_an_older_version_that_runs_is_installed_and_said() {
    let published = Published::start_with(a_newer_version_no_system_runs).await;
    let dir = tempfile::tempdir().unwrap();
    let mut manager = published.manager(dir.path());
    manager.init().await.expect("the signed registry syncs");
    let first = manager.installed_cartridge(ID).await.expect("the older version installs");
    assert_eq!(first.version_dir, published.version_dir(dir.path(), VERSION));
    assert!(first.just_installed);
    assert_eq!(
        first.says(),
        format!(
            "{ID} {VERSION}, not the newest: 2.0.0 needs glibc 99.1 or later, and this system has {}",
            this_glibc()
        )
    );
    assert_eq!(first.newest.as_ref().map(|newest| newest.version.as_str()), Some("2.0.0"));
    assert!(!published.stub.requested().iter().any(|path| path.contains("2.0.0")), "something of the newest was fetched");
    let again = manager.installed_cartridge(ID).await.expect("the installed version runs");
    assert_eq!((again.version_dir, again.just_installed, again.newest), (first.version_dir, false, None));
}

// TEST8574: an installed cartridge this system cannot start is refused from its
// own files, by a run and by the roster alike, naming the glibc it needs, and
// is never started to find that out: the roster's refusal is not a failed
// handshake, and carries nothing the loader said
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[tokio::test]
async fn test8574_an_installed_cartridge_this_system_cannot_start_is_not_started() {
    use crate::cartridge_discovery::{discover_cartridges, DiscoveredCartridge, DiscoveryIdentity};
    let published = Published::start().await;
    let dir = tempfile::tempdir().unwrap();
    let path = installed(&published, dir.path()).await;
    fs::write(&path, crate::bifaci::system::tests::program_needing("GLIBC_2.2.5", "GLIBC_9.2.5")).unwrap();
    let needs = format!("{ID} {VERSION} needs glibc 9.2.5 or later, and this system has {}", this_glibc());

    let mut manager = published.manager(dir.path());
    manager.init().await.expect("the signed registry syncs");
    let error = manager.get_cartridge_path(ID).await.expect_err("it cannot start");
    assert_eq!(error.refused_cartridge().map(|(id, _)| id), Some(ID), "{error}");
    assert!(error.to_string().contains(&needs), "{error}");

    let identity = DiscoveryIdentity {
        channel: CartridgeChannel::Release,
        registry_url: Some(published.anchor.clone()),
        fabric_manifest_version: crate::FABRIC_MANIFEST_VERSION,
        cartridge_registry_version: crate::CARTRIDGE_REGISTRY_VERSION,
        signing_environment: Some("prod".to_string()),
        charter_trust: published.line.charter_trust(),
        now_unix: mg_srel::unix_now(),
        bundle: crate::bifaci::bundle_manifest::BundleProof::none("no bundle"),
    };
    let roster = discover_cartridges(dir.path(), &identity).await.unwrap();
    let [DiscoveredCartridge::Incompatible { id, error, .. }] = roster.as_slice() else {
        panic!("the one installed cartridge, refused: {roster:?}");
    };
    assert_eq!((id.as_str(), error.kind), (ID, crate::bifaci::relay_switch::CartridgeAttachmentErrorKind::Incompatible));
    assert!(error.message.starts_with(&needs) && !error.message.contains("GLIBC_"), "{}", error.message);
}

/// A program that greets its host as a cartridge declaring `caps` does, with a
/// real HELLO, and then waits to be ended.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
async fn a_cartridge_declaring(caps: Vec<crate::Cap>) -> Vec<u8> {
    use crate::bifaci::cartridge_repo::tests::build_cap_group;
    let manifest = crate::CapManifest::new(
        ID.to_string(),
        VERSION.to_string(),
        CartridgeChannel::Release,
        None,
        "A cartridge of the test registry".to_string(),
        vec![build_cap_group("testcart", caps, vec![])],
    );
    let hello = crate::Frame::hello_with_manifest(
        &crate::Limits::default(),
        &serde_json::to_vec(&manifest).unwrap(),
        &Default::default(),
    );
    let mut greeting = Vec::new();
    crate::FrameWriter::new(&mut greeting).write(&hello).await.unwrap();
    let octal: String = greeting.iter().map(|byte| format!("\\{byte:03o}")).collect();
    format!("#!/bin/sh\nprintf '{octal}'\nexec sleep 60\n").into_bytes()
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
const STAMP: &str = "cap:in=\"media:void\";stamp;out=\"media:void\"";
#[cfg(all(target_os = "linux", target_env = "gnu"))]
const SEAL: &str = "cap:in=\"media:void\";out=\"media:void\";seal";

/// A registry whose cartridge has two versions: 2.0.0, which no system runs and
/// whose caps, [`STAMP`] and [`SEAL`], are the ones the registry lists, and the
/// older [`VERSION`], which runs here and declares [`STAMP`] alone.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
async fn a_newer_version_with_one_more_cap() -> Published {
    use crate::bifaci::cartridge_repo::tests::{build_cap, build_cap_group};
    let identity = || build_cap(crate::standard::caps::CAP_IDENTITY, "Identity", "identity");
    let old = a_cartridge_declaring(vec![identity(), build_cap(STAMP, "Stamp", "stamp")]).await;
    Published::start_serving(old, |entry| {
        a_newer_version_no_system_runs(entry);
        entry.cap_groups = vec![build_cap_group(
            "testcart",
            vec![identity(), build_cap(STAMP, "Stamp", "stamp"), build_cap(SEAL, "Seal", "seal")],
            vec![],
        )];
    })
    .await
}

/// That [`VERSION`], installed, does not provide [`SEAL`].
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn lacks_the_seal() -> String {
    format!(
        "{ID} {VERSION} does not provide {SEAL}, which the registry lists for 2.0.0: 2.0.0 needs glibc 99.1 or later, \
         and this system has {}",
        this_glibc()
    )
}

// TEST8575: a registry lists the caps of a cartridge's newest version. When
// the older one a system installs does not declare the cap a run needs, the run
// stops as its cartridges are resolved, before a step waits for a provider that
// is not coming, naming both versions and why the newest is not installed; a
// cap both declare is hosted.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[tokio::test]
async fn test8575_a_cap_the_installed_version_lacks_stops_the_run_naming_both_versions() {
    let published = a_newer_version_with_one_more_cap().await;
    let dir = tempfile::tempdir().unwrap();
    let mut manager = published.manager(dir.path());
    manager.init().await.expect("the signed registry syncs");

    let hosted = manager.resolve_cartridges(&[STAMP]).await.expect("the older version declares it");
    assert_eq!(hosted.len(), 1);

    let error = manager.resolve_cartridges(&[STAMP, SEAL]).await.expect_err("only the newest declares it");
    assert!(matches!(error, ExecutionError::CapNotInInstalledVersion { .. }), "{error:?}");
    assert_eq!(error.to_string(), lacks_the_seal());
}

// TEST8576: a cap another cartridge calls, which the registry lists for a
// cartridge's newest version and the version installed here lacks, ends the
// call as soon as that version has said what it declares, naming both versions
// and why the newest is not installed: the call is not held for it
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[tokio::test]
async fn test8576_a_called_cap_the_installed_version_lacks_ends_the_call_naming_both_versions() {
    let published = a_newer_version_with_one_more_cap().await;
    let dir = tempfile::tempdir().unwrap();
    let mut manager = published.manager(dir.path());
    manager.init().await.expect("the signed registry syncs");
    let refusal = crate::orchestrator::cli_runtime::bring_peer_provider(manager, SEAL)
        .await
        .expect_err("only the newest version provides it");
    assert_eq!(refusal.message, lacks_the_seal());
    assert_eq!(refusal.code, crate::EngineCode::NoHandler.as_str());
}

// TEST8577: a run that installs a cartridge it needs says once which version it
// installed, as a warning when the registry lists a newer one, naming that one
// and why it is not installed; a later run of the installed version says
// nothing of versions
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[tokio::test]
async fn test8577_a_run_says_once_that_what_it_installed_is_not_the_newest() {
    let published = a_newer_version_with_one_more_cap().await;
    let dir = tempfile::tempdir().unwrap();
    let mut said = Vec::new();
    for _ in 0..2 {
        let mut manager = published.manager(dir.path());
        manager.init().await.expect("the signed registry syncs");
        let (_collecting, logged) = crate::bifaci::logged::collect();
        manager.resolve_cartridges(&[STAMP]).await.expect("the version installed provides it");
        let logged: Vec<_> = logged.lock().unwrap().iter().filter(|(_, line)| line.contains("newest")).cloned().collect();
        said.push(logged);
    }
    assert_eq!(
        said,
        vec![
            vec![(
                tracing::Level::WARN,
                format!(
                    "installed and verified {ID} {VERSION}, not the newest: 2.0.0 needs glibc 99.1 or later, and this \
                     system has {}",
                    this_glibc()
                )
            )],
            Vec::new()
        ]
    );
}
