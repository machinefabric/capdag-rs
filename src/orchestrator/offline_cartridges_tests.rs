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
    served: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    /// What the binary's address answers with instead of the binary, when set.
    binary_answer: Arc<Mutex<Option<Answer>>>,
    manifest: Vec<u8>,
    signature: Vec<u8>,
}

/// The binary [`Published::start`] publishes.
const BINARY: &[u8] = b"#!/bin/sh\necho testcart\n";

impl Published {
    async fn start() -> Published {
        Published::publishing(BINARY.to_vec()).await
    }

    /// The registry whose [`ID`] is `binary`.
    async fn publishing(binary: Vec<u8>) -> Published {
        Published::listing(&[(VERSION, crate::FABRIC_MANIFEST_VERSION)], binary).await
    }

    /// The registry whose [`ID`] has these versions, newest last, each `binary`
    /// built for the fabric manifest beside it.
    async fn listing(versions: &[(&str, u32)], binary: Vec<u8>) -> Published {
        let line = Line::current();
        let served: Arc<Mutex<HashMap<String, Vec<u8>>>> = Arc::new(Mutex::new(HashMap::new()));
        let down = Arc::new(AtomicBool::new(false));
        let binary_answer: Arc<Mutex<Option<Answer>>> = Arc::new(Mutex::new(None));
        let stub = {
            let served = Arc::clone(&served);
            let down = Arc::clone(&down);
            let binary_answer = Arc::clone(&binary_answer);
            StubRegistry::start(move |path| {
                if down.load(Ordering::SeqCst) {
                    return Answer::Hangup;
                }
                let path = path.split('?').next().unwrap_or(path);
                if let ("/bin", Some(answer)) = (path, binary_answer.lock().unwrap().clone()) {
                    return answer;
                }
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
        let manifest = manifest(&line, &anchor, &format!("{}/bin", stub.anchor), &binary, versions);
        let signature = line.sign(&manifest);
        {
            let mut table = served.lock().unwrap();
            let manifest_path = format!("/cartridges/v{}/manifest", crate::CARTRIDGE_REGISTRY_VERSION);
            table.insert("/cartridges/charter.json".to_string(), charter);
            table.insert("/cartridges/charter.json.sig".to_string(), charter_signature);
            table.insert(format!("{manifest_path}.sig"), signature.clone());
            table.insert(manifest_path, manifest.clone());
            table.insert("/bin".to_string(), binary);
        }
        Published { line, stub, anchor, down, served, binary_answer, manifest, signature }
    }

    /// A manager of this registry installing into `dir`, online.
    fn manager(&self, dir: &Path) -> CartridgeManager {
        self.manager_at(dir, crate::FABRIC_MANIFEST_VERSION)
    }

    /// [`Self::manager`] of a capdag that reads fabric manifest `pin`.
    fn manager_at(&self, dir: &Path, pin: u32) -> CartridgeManager {
        CartridgeManager::new(
            dir.to_path_buf(),
            Some(self.anchor.clone()),
            CartridgeChannel::Release,
            pin,
            Vec::new(),
            Some(self.line.trust()),
            FABRIC.to_string(),
            self.line.charter_trust(),
        )
    }

    /// The binary's address answers with `answer` from now on.
    fn answer_binary_with(&self, answer: Answer) {
        *self.binary_answer.lock().unwrap() = Some(answer);
    }

    /// The registry takes every connection and closes it without a word.
    fn take_down(&self) {
        self.down.store(true, Ordering::SeqCst);
    }

    /// The registry answers its manifest's address with HTTP 404, and serves
    /// its charter as before.
    fn withdraw_manifest(&self) {
        let manifest_path = format!("/cartridges/v{}/manifest", crate::CARTRIDGE_REGISTRY_VERSION);
        self.served.lock().unwrap().remove(&manifest_path);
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

/// The registry's manifest: [`ID`] at `versions`, newest last, each for the
/// fabric manifest beside it, its binary at `binary_url`.
fn manifest(line: &Line, anchor: &str, binary_url: &str, binary: &[u8], versions: &[(&str, u32)]) -> Vec<u8> {
    use sha2::{Digest, Sha256};
    let sha256 = format!("{:x}", Sha256::digest(binary));
    let build = |version: &str, built_for: u32| CartridgeBuild {
        platform: detect_platform(),
        fabric_manifest_version: Some(built_for),
        packages: Some(vec![CartridgeDistributionInfo {
            name: format!("{ID}-{version}.tar.gz"),
            sha256: sha256.clone(),
            size: binary.len() as u64,
            url: format!("{binary_url}.tar.gz"),
            format: Some("targz".to_string()),
        }]),
        binary: Some(CartridgeBinaryInfo {
            name: format!("{ID}-{version}.bin"),
            sha256: sha256.clone(),
            size: binary.len() as u64,
            url: binary_url.to_string(),
            signature: line.release.minisign(binary),
        }),
        libraries: Vec::new(),
    };
    let entry = CartridgeRegistryEntry {
        name: ID.to_string(),
        description: "A cartridge of the test registry".to_string(),
        author: "Tests".to_string(),
        page_url: String::new(),
        team_id: "TEAM".to_string(),
        min_app_version: String::new(),
        cap_groups: Vec::new(),
        categories: Vec::new(),
        tags: Vec::new(),
        latest_version: versions.last().expect("a version").0.to_string(),
        versions: versions
            .iter()
            .map(|(version, built_for)| {
                (
                    version.to_string(),
                    CartridgeVersionData {
                        release_date: "2026-12-01".to_string(),
                        changelog: Vec::new(),
                        min_app_version: String::new(),
                        builds: vec![build(version, *built_for)],
                        notes_url: None,
                    },
                )
            })
            .collect(),
    };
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

// TEST24402: a registry that answers its manifest with HTTP 404 and one that
// cannot be reached are told different things to do. The 404 stops the
// manager naming the registry, its state and the status, as a registry
// failure of the environment, and its hint is to try later or run offline,
// never to connect; the blocked connection does not stop it, and a cartridge
// it cannot bring is refused with the hint to connect and install it.
#[tokio::test]
async fn test24402_an_http_404_and_a_blocked_connection_give_different_hints() {
    use crate::bifaci::registry_verdict::RegistryVerdictState;
    let answered = Published::start().await;
    answered.withdraw_manifest();
    let dir = tempfile::tempdir().unwrap();
    let error = answered.manager(dir.path()).init().await.expect_err("a manifest answered with 404 is no registry");
    assert!(
        matches!(&error, ExecutionError::RegistryNotVerified { state: RegistryVerdictState::HttpError, .. }),
        "{error:?}"
    );
    let manifest_url = format!("{}/v{}/manifest", answered.anchor, crate::CARTRIDGE_REGISTRY_VERSION);
    assert_eq!(error.to_string(), format!("{manifest_url} answered HTTP 404"));
    let (url, _, detail) = error.failure_registry().expect("the failure is about the registry");
    assert_eq!((url, detail), (answered.anchor.as_str(), format!("{manifest_url} answered HTTP 404").as_str()));
    assert_eq!(error.failure_code(), Some(crate::EngineCode::CartridgeRegistryUnavailable.as_str()));
    assert_eq!(error.attribution_class(), crate::failure::AttributionClass::Environment);
    let answered_hint = error.failure_hint().expect("a registry that answered badly has a next step").to_string();
    assert_eq!(answered_hint, "run it again later, or with --offline to use the installed cartridges");

    let blocked = Published::start().await;
    blocked.take_down();
    let dir = tempfile::tempdir().unwrap();
    let mut manager = blocked.manager(dir.path());
    manager.init().await.expect("a registry that gives no answer is not a refused one");
    let (_, blocked_hint) = offline_reason(manager.get_cartridge_path(ID).await.unwrap_err());
    assert_eq!(blocked_hint, format!("connect, then run `capdag cartridge install {ID}`"));

    assert!(!answered_hint.contains("connect"), "a registry that answered is not a connection to check: {answered_hint}");
    assert_ne!(answered_hint, blocked_hint);
}

/// The files under `dir` a download has written and not installed.
fn staged(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().starts_with(".download-"))
        .flat_map(|entry| std::fs::read_dir(entry.path()).into_iter().flatten().filter_map(Result::ok).map(|file| file.path()))
        .collect()
}

// TEST20240: a cartridge is written to disk as it comes, and not held until
// it is whole: while the server has given only the first bytes and its answer
// goes on, those bytes are in the download's own folder, and nothing is in the
// cartridge's.
#[tokio::test]
async fn test20240_a_download_is_written_as_it_comes() {
    let published = Published::start().await;
    published.answer_binary_with(Answer::Unending { says: BINARY.len(), gives: BINARY[..9].to_vec() });
    let dir = tempfile::tempdir().unwrap();
    let mut manager = published.manager(dir.path());
    manager.init().await.expect("the signed registry syncs");
    let written = async {
        loop {
            if staged(dir.path()).iter().any(|file| std::fs::read(file).is_ok_and(|bytes| bytes == BINARY[..9])) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    };
    tokio::select! {
        done = manager.get_cartridge_path(ID) => panic!("the answer never ends, so neither does the download: {done:?}"),
        () = written => {}
        () = tokio::time::sleep(std::time::Duration::from_secs(20)) => panic!("the first bytes never reached the disk"),
    }
    assert!(!published.version_dir(dir.path(), VERSION).exists(), "no host sees part of a version");
    // The download was dropped above, and took what it had written with it.
    assert_eq!(staged(dir.path()), Vec::<PathBuf>::new());
    assert!(!std::fs::read_dir(dir.path()).unwrap().any(|e| e.unwrap().file_name().to_string_lossy().starts_with(".download-")));
}

// TEST20241: an artifact that is longer than the manifest says is refused as
// soon as it is, and one of the right length whose bytes are not the ones
// published is refused by its hash; neither leaves anything behind.
#[tokio::test]
async fn test20241_a_download_that_is_not_what_was_published_leaves_nothing() {
    let longer = [BINARY, b"more"].concat();
    let mut other = BINARY.to_vec();
    other[3] ^= 1;
    for (bytes, why) in [(longer, "gave more than the"), (other, "SHA256 mismatch")] {
        let published = Published::start().await;
        published.answer_binary_with(Answer::Body(bytes));
        let dir = tempfile::tempdir().unwrap();
        let mut manager = published.manager(dir.path());
        manager.init().await.expect("the signed registry syncs");
        let error = manager.get_cartridge_path(ID).await.expect_err("it is not what the registry signed");
        assert!(error.to_string().contains(why), "{error}");
        assert_eq!(staged(dir.path()), Vec::<PathBuf>::new());
        assert!(!published.version_dir(dir.path(), VERSION).exists());
    }
}

// TEST20242: a stop ends a download at once, wherever it is: waiting for the
// server's first answer, part way through a file that never ends, and before
// the first request of a file after another. Nothing of it is left, and what
// was being downloaded is named. The server of each case never lets the
// download end by itself.
#[tokio::test]
async fn test20242_a_stop_drops_a_download_wherever_it_is() {
    let never = tokio::sync::watch::channel(false);
    for (at, answer, asked_first) in [
        ("before the first answer", Answer::Silence, true),
        ("part way", Answer::Unending { says: BINARY.len(), gives: BINARY[..9].to_vec() }, true),
        ("held back", Answer::After(never.1.clone(), Box::new(Answer::Body(BINARY.to_vec()))), true),
        ("already stopped", Answer::Silence, false),
    ] {
        let published = Published::start().await;
        published.answer_binary_with(answer);
        let dir = tempfile::tempdir().unwrap();
        let downloads = Arc::new(Downloads::default());
        let mut manager = published.manager(dir.path()).with_downloads(downloads.clone());
        manager.init().await.expect("the signed registry syncs");
        if !asked_first {
            downloads.stop();
        }
        let stop = async {
            let sha = format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(BINARY));
            while asked_first && published.stub.requests_for(&format!("/bin?sha256={sha}")) == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            downloads.stop();
        };
        let both = async { tokio::join!(manager.get_cartridge_path(ID), stop).0 };
        let error = tokio::time::timeout(std::time::Duration::from_secs(20), both)
            .await
            .unwrap_or_else(|_| panic!("{at}: the stop did not end the download"))
            .expect_err("nothing was installed");
        assert!(error.is_not_fetched(), "{at}: {error:?}");
        assert_eq!(error.to_string(), format!("stopped while {ID} was being downloaded"), "{at}");
        assert_eq!(error.attribution_class(), crate::failure::AttributionClass::User, "{at}");
        assert_eq!(staged(dir.path()), Vec::<PathBuf>::new(), "{at}");
        assert!(!published.version_dir(dir.path(), VERSION).exists(), "{at}");
    }
}

// TEST20243: a cartridge that was downloaded and checked when the stop comes
// stays installed, and is used: only a download is dropped.
#[tokio::test]
async fn test20243_what_was_installed_before_the_stop_stays() {
    let published = Published::start().await;
    let dir = tempfile::tempdir().unwrap();
    let downloads = Arc::new(Downloads::default());
    let mut manager = published.manager(dir.path()).with_downloads(downloads.clone());
    manager.init().await.expect("the signed registry syncs");
    let heard: Arc<Mutex<Vec<DownloadNews>>> = Arc::default();
    let told = heard.clone();
    downloads.tell(move |news| told.lock().unwrap().push(news));
    let path = manager.get_cartridge_path(ID).await.expect("the signed cartridge installs");
    // What was said of it: its name, its whole size from the start, and that
    // it was installed.
    {
        let heard = heard.lock().unwrap();
        let said: Vec<(DownloadState, u64)> = heard
            .iter()
            .map(|news| match news {
                DownloadNews::Cartridge(at) => {
                    assert_eq!((at.cartridge.as_str(), at.version.as_str(), at.of), (ID, VERSION, Some(BINARY.len() as u64)));
                    (at.state, at.bytes)
                }
                DownloadNews::List => panic!("the list was there before the download"),
                DownloadNews::Model(_) => panic!("no step asks for a model"),
                DownloadNews::Without(refused) => panic!("no installed cartridge is refused: {refused}"),
            })
            .collect();
        assert_eq!(said.first(), Some(&(DownloadState::Started, 0)), "{said:?}");
        assert_eq!(said.last(), Some(&(DownloadState::Installed, BINARY.len() as u64)), "{said:?}");
    }
    downloads.stop();
    assert_eq!(manager.get_cartridge_path(ID).await.expect("it is there"), path);
    assert_eq!(std::fs::read(&path).unwrap(), BINARY);
}

// TEST20283: a file is read once, and its sha256 and size are of all of it
// whether the check beside it reads everything, a part or nothing; a read that
// fails is that failure, wherever it comes, and never a sum of what came
// before it.
#[test]
fn test20283_a_file_is_read_once_beside_its_sha256() {
    use sha2::{Digest, Sha256};
    use std::io::Read;

    struct Counted<'a>(&'a [u8], &'a std::cell::Cell<usize>);
    impl Read for Counted<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            let read = self.0.read(buffer)?;
            self.1.set(self.1.get() + read);
            Ok(read)
        }
    }
    struct Fails;
    impl Read for Fails {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("the disk said no"))
        }
    }

    // More pieces than wait for the sha256 at once.
    let bytes: Vec<u8> = (0..1_000_003u32).map(|i| (i * 31 % 251) as u8).collect();
    let sha256 = format!("{:x}", Sha256::digest(&bytes));
    for part in [0, 1, 300_000, bytes.len()] {
        let read = std::cell::Cell::new(0);
        let (computed, size, seen) = read_beside_sha256(Counted(&bytes, &read), |reader| {
            let mut seen = Vec::new();
            reader.take(part as u64).read_to_end(&mut seen)?;
            Ok(seen)
        })
        .expect("bytes in memory read");
        assert_eq!((computed, size), (sha256.clone(), bytes.len() as u64), "the check read {part}");
        assert_eq!(seen, bytes[..part], "the check is given the file's own bytes");
        assert_eq!(read.get(), bytes.len(), "each byte is read once");

        // The failure comes after the last byte: during the check when it
        // reads on, after it when it stopped.
        let failed = read_beside_sha256(bytes.as_slice().chain(Fails), |reader| {
            let mut sink = std::io::sink();
            if part == bytes.len() { std::io::copy(reader, &mut sink) } else { std::io::copy(&mut reader.take(part as u64), &mut sink) }
        });
        assert_eq!(failed.expect_err("the file could not be read to its end").to_string(), "the disk said no");
    }
}

/// Set for the process TEST20284 starts to measure itself in.
#[cfg(target_os = "linux")]
const MEASURED_ALONE: &str = "CAPDAG_TEST_MEASURED_ALONE";

/// The most memory this process has held since [`forget_the_peak`], in bytes.
#[cfg(target_os = "linux")]
fn peak_memory() -> usize {
    let status = std::fs::read_to_string("/proc/self/status").expect("this process's status");
    let line = status.lines().find_map(|line| line.strip_prefix("VmHWM:")).expect("its peak resident memory");
    line.trim().trim_end_matches(" kB").parse::<usize>().expect("a number of kB") * 1024
}

#[cfg(target_os = "linux")]
fn forget_the_peak() {
    std::fs::write("/proc/self/clear_refs", "5").expect("the peak is reset");
}

// TEST20284: a cartridge's file is never held in memory, however large it is:
// installing one of 64 MiB, checked as it is installed, and checking it again
// before it is used, each raise the memory of the process by less than a
// quarter of the file. Measured in a process of its own, where nothing else
// runs.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn test20284_a_large_cartridge_is_never_held_in_memory() {
    const SIZE: usize = 64 * 1024 * 1024;
    if std::env::var_os(MEASURED_ALONE).is_none() {
        let this_binary = std::env::current_exe().expect("this test's own executable");
        let ended = crate::bifaci::launch::tokio_command(&this_binary, None)
            .args([
                "orchestrator::executor::offline_cartridges_tests::test20284_a_large_cartridge_is_never_held_in_memory",
                "--exact",
                "--nocapture",
            ])
            .env(MEASURED_ALONE, "1")
            .output()
            .await
            .expect("this test runs in a process of its own");
        let said = format!("{}{}", String::from_utf8_lossy(&ended.stdout), String::from_utf8_lossy(&ended.stderr));
        assert!(ended.status.success(), "{said}");
        assert!(said.contains("1 passed"), "the test ran there: {said}");
        return;
    }

    let source = tempfile::tempdir().unwrap();
    let file = source.path().join("binary");
    let published = {
        let binary: Vec<u8> = (0..SIZE).map(|i| (i % 251) as u8).collect();
        std::fs::write(&file, &binary).unwrap();
        Published::publishing(binary).await
    };
    // From here on, only the disk holds the published binary.
    published.served.lock().unwrap().remove("/bin").expect("the binary was served from memory");
    published.answer_binary_with(Answer::File(file.clone()));

    let dir = tempfile::tempdir().unwrap();
    let mut manager = published.manager(dir.path());
    manager.init().await.expect("the signed registry syncs");
    for what in ["installing it", "checking it before it is used"] {
        forget_the_peak();
        let before = peak_memory();
        let path = manager.get_cartridge_path(ID).await.unwrap_or_else(|e| panic!("{what}: {e}"));
        let raised = peak_memory().saturating_sub(before);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), SIZE as u64);
        assert!(raised < SIZE / 4, "{what} raised the memory held by {raised} bytes, for a file of {SIZE}");
    }
}

// =============================================================================
// A cartridge installed for another fabric manifest
// =============================================================================

/// The fabric manifests of an earlier capdag, this one, and a later one.
const EARLIER: u32 = NOW - 1;
const NOW: u32 = crate::FABRIC_MANIFEST_VERSION;
const LATER: u32 = NOW + 1;

/// A registry with a build for each of them, the earliest the oldest version.
async fn for_every_capdag() -> Published {
    Published::listing(&[("1.0.0", EARLIER), ("1.1.0", NOW), ("1.2.0", LATER)], BINARY.to_vec()).await
}

/// A manager of a capdag at `pin`, synced, and what it is told of its downloads.
async fn capdag_at(published: &Published, dir: &Path, pin: u32) -> (CartridgeManager, Arc<Mutex<Vec<CartridgeDownload>>>) {
    let mut manager = published.manager_at(dir, pin);
    manager.init().await.expect("the signed registry syncs");
    let told: Arc<Mutex<Vec<CartridgeDownload>>> = Arc::default();
    let heard = Arc::clone(&told);
    manager.downloads().tell(move |news| {
        if let DownloadNews::Cartridge(download) = news {
            heard.lock().unwrap().push(download);
        }
    });
    (manager, told)
}

/// [`ID`] installed by a capdag at `pin` that has ended.
async fn installed_at(published: &Published, dir: &Path, pin: u32) {
    let (manager, _) = capdag_at(published, dir, pin).await;
    manager.get_cartridge_path(ID).await.expect("its own build installs");
}

/// The versions installed under `dir`, oldest first.
fn versions_there(published: &Published, dir: &Path) -> Vec<String> {
    let mut there: Vec<String> = std::fs::read_dir(published.version_dir(dir, "").as_path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    there.sort();
    there
}

// TEST20287: a cartridge installed for an earlier capdag is brought up to date
// where it is needed, with no removal first: this capdag's own build is
// downloaded, verified and answered, the former one is removed once it is in its
// place, and what is told says which version it updates and how much that freed.
#[tokio::test]
async fn test20287_a_cartridge_of_an_earlier_capdag_is_brought_up_to_date() {
    let published = for_every_capdag().await;
    let dir = tempfile::tempdir().unwrap();
    installed_at(&published, dir.path(), EARLIER).await;
    assert_eq!(versions_there(&published, dir.path()), ["1.0.0"]);

    let (manager, told) = capdag_at(&published, dir.path(), NOW).await;
    let path = manager.get_cartridge_path(ID).await.expect("it is brought up to date");
    assert!(path.starts_with(published.version_dir(dir.path(), "1.1.0")), "{path:?}");
    assert_eq!(versions_there(&published, dir.path()), ["1.1.0"], "the former build is gone");
    let told = told.lock().unwrap();
    let former = Some(Former { version: "1.0.0".into(), for_newer_host: false });
    assert!(told.iter().all(|download| download.updates == former), "{told:?}");
    let (done, before) = told.split_last().unwrap();
    assert_eq!((done.state, done.version.as_str()), (DownloadState::Installed, "1.1.0"));
    assert!(before.iter().all(|download| download.removed.is_empty()), "nothing is removed before: {before:?}");
    let [removed] = done.removed.as_slice() else { panic!("{done:?}") };
    assert_eq!(removed.version, "1.0.0");
    assert!(removed.bytes > BINARY.len() as u64, "its record is counted too: {removed:?}");
    assert!(staged(dir.path()).is_empty());
    let left: Vec<_> = std::fs::read_dir(dir.path()).unwrap().map(|entry| entry.unwrap().file_name()).collect();
    assert_eq!(left, [SLUG], "nothing but the registry's folder is left");
}

// TEST20288: an update that fails leaves the former build as it was, and so does
// one there is nothing for: the registry has no build for this capdag, which is
// said in plain words, with nothing downloaded.
#[tokio::test]
async fn test20288_an_update_that_cannot_be_made_leaves_the_former_build() {
    let published = for_every_capdag().await;
    let dir = tempfile::tempdir().unwrap();
    installed_at(&published, dir.path(), EARLIER).await;
    published.answer_binary_with(Answer::Hangup);
    let (manager, _) = capdag_at(&published, dir.path(), NOW).await;
    manager.get_cartridge_path(ID).await.expect_err("the download fails");
    assert_eq!(versions_there(&published, dir.path()), ["1.0.0"]);

    let behind = Published::listing(&[("1.0.0", EARLIER)], BINARY.to_vec()).await;
    let dir = tempfile::tempdir().unwrap();
    installed_at(&behind, dir.path(), EARLIER).await;
    let (manager, told) = capdag_at(&behind, dir.path(), NOW).await;
    let error = manager.get_cartridge_path(ID).await.expect_err("there is no build to update it with");
    assert_eq!(
        error.to_string(),
        format!(
            "{ID} 1.0.0 was installed for an earlier capdag, and {} has no version of it for this one yet; what is \
             installed was left as it is",
            registry_host(&behind.anchor)
        )
    );
    assert_eq!(error.failure_hint(), Some(format!("once there is one: capdag cartridge install {ID}").as_str()));
    assert!(told.lock().unwrap().is_empty());
    assert_eq!(versions_there(&behind, dir.path()), ["1.0.0"]);
}

// TEST20289: a build of a newer capdag is never taken from it: an older one
// installs its own beside it, and from then on each runs its own and nothing is
// downloaded or removed again.
#[tokio::test]
async fn test20289_two_capdags_do_not_take_a_cartridge_from_each_other() {
    let published = for_every_capdag().await;
    let dir = tempfile::tempdir().unwrap();
    installed_at(&published, dir.path(), LATER).await;
    let (manager, told) = capdag_at(&published, dir.path(), NOW).await;
    manager.get_cartridge_path(ID).await.expect("this capdag installs its own");
    assert_eq!(versions_there(&published, dir.path()), ["1.1.0", "1.2.0"]);
    let last = told.lock().unwrap().last().cloned().unwrap();
    assert_eq!(last.updates, Some(Former { version: "1.2.0".into(), for_newer_host: true }));
    assert!(last.removed.is_empty(), "{last:?}");
    drop(manager);

    for (pin, own) in [(LATER, "1.2.0"), (NOW, "1.1.0"), (LATER, "1.2.0")] {
        let (manager, told) = capdag_at(&published, dir.path(), pin).await;
        let path = manager.get_cartridge_path(ID).await.expect("its own build is there");
        assert!(path.starts_with(published.version_dir(dir.path(), own)), "{path:?}");
        assert!(told.lock().unwrap().is_empty(), "nothing is downloaded again");
        assert_eq!(versions_there(&published, dir.path()), ["1.1.0", "1.2.0"]);
    }
}

// TEST20290: a build an earlier capdag is using is not removed from under it:
// one that a manager of it answered with, and one whose program runs, whoever
// started it. A later update takes it.
#[tokio::test]
async fn test20290_a_build_in_use_stays_for_a_later_update() {
    let published = for_every_capdag().await;
    let dir = tempfile::tempdir().unwrap();
    let (earlier, _) = capdag_at(&published, dir.path(), EARLIER).await;
    earlier.get_cartridge_path(ID).await.expect("its own build installs");
    let (manager, told) = capdag_at(&published, dir.path(), NOW).await;
    manager.get_cartridge_path(ID).await.expect("it is brought up to date");
    assert_eq!(versions_there(&published, dir.path()), ["1.0.0", "1.1.0"], "the one in use stays");
    assert!(told.lock().unwrap().last().unwrap().removed.is_empty());
    drop((earlier, manager));
    let (later, _) = capdag_at(&published, dir.path(), LATER).await;
    later.get_cartridge_path(ID).await.expect("it is brought up to date");
    assert_eq!(versions_there(&published, dir.path()), ["1.2.0"], "a later update takes both");
}

/// Set for the program TEST20291 starts from a version's folder, which waits to
/// be ended.
const WAITS: &str = "CAPDAG_TEST_WAITS_TO_BE_ENDED";

// TEST20291: a version some program was started from is in use, with no lock
// held on it, on every system: the capdags released before took none. It is not
// removed, and stays whole; once the program has ended, it is removed. The
// program is this test's own, copied there.
#[test]
fn test20291_a_version_whose_program_runs_is_in_use() {
    use crate::cartridge_versions::{in_use, remove_version};
    if std::env::var_os(WAITS).is_some() {
        std::thread::sleep(std::time::Duration::from_secs(120));
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let version = root.path().join("cart").join("1.0.0");
    std::fs::create_dir_all(&version).unwrap();
    std::fs::write(version.join("cartridge.json"), "{}").unwrap();
    let program = version.join(platform_binary_name("cart"));
    std::fs::copy(std::env::current_exe().unwrap(), &program).unwrap();
    assert!(!in_use(&version), "nothing runs from it yet");

    // As a host starts a cartridge.
    let mut start = crate::bifaci::launch::command(&program, None);
    start
        .args(["--exact", "orchestrator::executor::offline_cartridges_tests::test20291_a_version_whose_program_runs_is_in_use"])
        .env(WAITS, "1")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    // A process another test starts can hold the copy open for writing for a
    // moment, as long as it has not begun its own program.
    let mut running = loop {
        match start.spawn() {
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy => std::thread::sleep(std::time::Duration::from_millis(20)),
            started => break started.expect("this test's program starts from there"),
        }
    };
    std::thread::sleep(std::time::Duration::from_millis(500));
    let ended = running.try_wait().unwrap();
    let used = in_use(&version);
    let kept = remove_version(root.path(), &version);
    running.kill().unwrap();
    running.wait().unwrap();
    assert_eq!(ended, None, "the program waited to be ended");
    assert!(used, "a program runs from it");
    assert_eq!(kept.unwrap(), None);
    assert!(program.is_file() && version.join("cartridge.json").is_file(), "it stays whole");

    // Windows lets go of an ended program's file a moment after it has ended.
    let since = std::time::Instant::now();
    let removed = loop {
        match remove_version(root.path(), &version).unwrap() {
            Some(removed) => break removed,
            None => assert!(since.elapsed() < std::time::Duration::from_secs(20), "nobody uses it now"),
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    };
    assert_eq!(removed.version, "1.0.0");
    assert!(!version.exists());
}

// TEST20294: a removal that is cut short leaves nothing where a host looks, and
// the next one deletes what it left. Where the folder cannot be moved out of its
// place, the version stays there whole.
#[test]
fn test20294_a_removal_cut_short_is_finished_by_the_next() {
    use crate::cartridge_versions::{finish_removals, remove_version};
    let root = tempfile::tempdir().unwrap();
    let version = |name: &str| {
        let dir = root.path().join("cart").join(name);
        std::fs::create_dir_all(dir.join("lib")).unwrap();
        std::fs::write(dir.join("cartridge.json"), "{}").unwrap();
        std::fs::write(dir.join("lib").join("library"), "a library").unwrap();
        dir
    };
    let there = || {
        let mut names: Vec<String> =
            std::fs::read_dir(root.path()).unwrap().map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        names
    };
    // What a process that ended in the middle of a removal left.
    let left = root.path().join(".replaced-cart-0.9.0-1").join("lib");
    std::fs::create_dir_all(&left).unwrap();
    std::fs::write(left.join("library"), "part of a version").unwrap();
    let first = version("1.0.0");
    assert_eq!(remove_version(root.path(), &first).unwrap().unwrap().bytes, 2 + 9);
    assert_eq!(there(), ["cart"], "the earlier removal is finished with this one");

    // A folder whose files its owner may not delete stops the deletion part way.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let locked = version("1.1.0");
        std::fs::set_permissions(locked.join("lib"), std::fs::Permissions::from_mode(0o500)).unwrap();
        let removed = remove_version(root.path(), &locked).unwrap().expect("it is out of every host's sight");
        assert!(!locked.exists());
        // An administrator may delete them all the same.
        if let Some(left) = there().into_iter().find(|name| name.starts_with(".replaced-")) {
            assert!(removed.bytes <= 2, "only what was freed is counted: {removed:?}");
            std::fs::set_permissions(root.path().join(left).join("lib"), std::fs::Permissions::from_mode(0o700)).unwrap();
            finish_removals(root.path());
        }
        assert_eq!(there(), ["cart"]);
    }

    // Windows moves no folder while a file in it is open.
    #[cfg(windows)]
    {
        let open = version("1.1.0");
        let held = std::fs::File::open(open.join("lib").join("library")).unwrap();
        assert!(remove_version(root.path(), &open).is_err(), "a file of it is open");
        assert!(open.join("cartridge.json").is_file() && open.join("lib").join("library").is_file(), "it stays whole");
        drop(held);
        assert!(remove_version(root.path(), &open).unwrap().is_some());
        assert_eq!(there(), ["cart"]);
    }
}

// TEST20292: offline, a cartridge installed for an earlier capdag is refused
// saying it needs an update, with the command that makes it, and stays.
#[tokio::test]
async fn test20292_offline_a_cartridge_that_needs_an_update_says_so() {
    let published = for_every_capdag().await;
    let dir = tempfile::tempdir().unwrap();
    installed_at(&published, dir.path(), EARLIER).await;
    let manager = offline(&published, dir.path()).await;
    let (reason, hint) = offline_reason(manager.get_cartridge_path(ID).await.unwrap_err());
    assert_eq!(reason, format!("{ID} 1.0.0 needs an update for this capdag, and --offline was given"));
    assert_eq!(hint, format!("drop --offline, or connect and run `capdag cartridge install {ID}`"));
    assert_eq!(versions_there(&published, dir.path()), ["1.0.0"]);
}

/// A capability of the test registry's cartridges.
const SHOUT: &str = r#"cap:in="media:enc=utf8";shout;out="media:enc=utf8""#;

/// Have the registry list [`ID`], and a copy of it under each of `others`, as
/// providing [`SHOUT`].
fn provide_shout(published: &Published, others: &[&str]) {
    let mut listed: serde_json::Value = serde_json::from_slice(&published.manifest).unwrap();
    let cartridges = &mut listed["channels"]["release"]["cartridges"];
    let mut cap = crate::Cap::new(CapUrn::from_string(SHOUT).unwrap(), "Shout".to_string(), vec!["shout".to_string()]);
    cap.add_arg(crate::CapArg::new(
        "media:enc=utf8",
        "input",
        true,
        vec![crate::ArgSource::Stdin { stdin: "media:enc=utf8".to_string() }],
    ));
    cap.set_outputs(vec![crate::CapOutput::new("media:enc=utf8", "loud", "The text in capitals")]);
    cartridges[ID]["cap_groups"] =
        serde_json::to_value([crate::CapGroup { name: "shout".into(), caps: vec![cap], adapter_urns: Vec::new() }]).unwrap();
    for other in others {
        let mut copy = cartridges[ID].clone();
        copy["name"] = (*other).into();
        cartridges[*other] = copy;
    }
    let manifest = serde_json::to_vec(&listed).unwrap();
    let path = format!("/cartridges/v{}/manifest", crate::CARTRIDGE_REGISTRY_VERSION);
    let mut served = published.served.lock().unwrap();
    served.insert(format!("{path}.sig"), published.line.sign(&manifest));
    served.insert(path, manifest);
}

// TEST20293: of several cartridges that provide a cap, the one installed for an
// earlier capdag is the one the person chose: it is brought up to date, and which
// to install is not asked. Where none is installed it is, naming all of them.
#[tokio::test]
async fn test20293_of_several_providers_the_installed_one_is_updated() {
    let published = for_every_capdag().await;
    provide_shout(&published, &["othercart"]);

    let dir = tempfile::tempdir().unwrap();
    let (manager, _) = capdag_at(&published, dir.path(), NOW).await;
    let error = manager.find_cartridges(SHOUT).await.expect_err("which to install is the person's to say");
    let ExecutionError::CartridgeNotChosen { providers, .. } = &error else { panic!("{error:?}") };
    assert_eq!(providers, &["othercart", ID]);

    installed_at(&published, dir.path(), EARLIER).await;
    let (manager, told) = capdag_at(&published, dir.path(), NOW).await;
    let found = manager.find_cartridges(SHOUT).await.expect("the installed one is brought up to date");
    let [CartridgeRef::Installed(installed)] = found.as_slice() else { panic!("{found:?}") };
    assert_eq!(installed.version_dir, published.version_dir(dir.path(), "1.1.0"));
    assert!(told.lock().unwrap().iter().all(|download| download.cartridge == ID));
}

/// What a manager of a command is told that its run goes on without: each by its id,
/// and whether it is known to provide what is needed.
fn without(manager: &CartridgeManager) -> Arc<Mutex<Vec<(String, bool)>>> {
    let told: Arc<Mutex<Vec<(String, bool)>>> = Arc::default();
    let heard = Arc::clone(&told);
    manager.downloads().tell(move |news| {
        if let DownloadNews::Without(refused) = news {
            heard.lock().unwrap().push((refused.id, refused.known));
        }
    });
    told
}

fn stopped(error: ExecutionError) -> (String, bool, crate::CartridgeAttachmentErrorKind) {
    let refused = error.not_used().unwrap_or_else(|| panic!("not an installed cartridge that is not used: {error:?}"));
    (refused.id.clone(), refused.known, refused.why.kind)
}

// TEST25301: of the installed dev cartridges a run uses those that a list shows
// attached, and starts none that said before what it can do. One that is refused and
// known to provide what is needed ends the run, though the bundle provides it too;
// one that never said so is named, as what the run goes on without, or as what ends
// it where nothing else provides it. It is not started again for that.
#[tokio::test]
async fn test25301_a_run_takes_the_dev_cartridges_a_list_shows_attached() {
    use crate::bifaci::stand_in::{place, Step};
    use crate::cartridge_discovery::tests::{fixture_trust, install_greeting, started};
    use crate::CartridgeAttachmentErrorKind::{FabricManifestVersionMismatch, HandshakeFailed};
    const CAP: &str = crate::standard::caps::CAP_IDENTITY;
    let root = tempfile::tempdir().unwrap();
    let sound = install_greeting(root.path(), "sound", "sound").await;
    let command = || {
        let known = installed::KnownInstalled { greetings: Arc::new(crate::Greetings::kept_in(&root.path().join("kept"))), found: None };
        let manager = CartridgeManager::new(
            root.path().join("installed"),
            None,
            CartridgeChannel::Nightly,
            1,
            Vec::new(),
            None,
            FABRIC.to_string(),
            fixture_trust(),
        );
        manager.with_installed(known)
    };
    assert!(command().provided_locally(CAP, false).await.unwrap());
    assert_eq!(started(root.path()), ["sound"]);
    let again = command();
    assert!(again.provided_locally(CAP, false).await.unwrap());
    let [hosted] = &again.hostable_dev_cartridges().await.unwrap()[..] else { panic!("one is installed") };
    assert_eq!((hosted.version_dir.as_deref(), hosted.cap_groups.len()), (Some(sound.as_path()), 1));
    assert!(started(root.path()).is_empty(), "it said what it can do before");

    let quiet = install_greeting(root.path(), "a-quiet", "a-quiet").await;
    place(&quiet, &[Step::Note("a-quiet", &root.path().join("started")), Step::Exit(3)]);
    for starts in [vec!["a-quiet"], vec![]] {
        let manager = command();
        let told = without(&manager);
        for _ in 0..2 {
            assert!(manager.provided_locally(CAP, false).await.unwrap());
        }
        assert_eq!(*told.lock().unwrap(), [("a-quiet".to_string(), false)], "it is said once");
        assert_eq!(started(root.path()), starts);
    }

    // The same bytes, and a record for another fabric: it is known what it can do.
    let record = sound.join("cartridge.json");
    let for_another = std::fs::read_to_string(&record).unwrap().replace(r#""fabric_manifest_version":1"#, r#""fabric_manifest_version":2"#);
    std::fs::write(&record, for_another).unwrap();
    for bundled in [false, true] {
        let error = command().provided_locally(CAP, bundled).await.unwrap_err();
        assert_eq!(stopped(error), ("sound".to_string(), true, FabricManifestVersionMismatch));
    }
    std::fs::remove_dir_all(sound.parent().unwrap()).unwrap();
    let error = command().find_cartridges(CAP).await.unwrap_err();
    assert!(error.failure_hint().unwrap().starts_with("capdag cartridge list, which tries it again"), "{error:?}");
    assert_eq!(stopped(error), ("a-quiet".to_string(), false, HandshakeFailed));
    assert!(started(root.path()).is_empty());
}

// TEST25302: of the registry's cartridges a run uses those that a list shows
// attached. One it installs is started once to say what it can do, and by no later
// run for that. Where the only one installed did not answer, the run stops, and
// names it; where another that is installed provides the same, it goes on with that,
// and says which one it is without.
#[cfg(unix)]
#[tokio::test]
async fn test25302_a_run_takes_the_registrys_cartridges_a_list_shows_attached() {
    use crate::cartridge_discovery::tests::{greeting, started};
    let root = tempfile::tempdir().unwrap();
    let (notes, said) = (root.path().join("started"), root.path().join("greeting"));
    std::fs::write(&said, greeting().await).unwrap();
    // Each notes the folder of its name as it starts, and greets unless it is told to
    // be quiet.
    let binary = format!(
        "#!/bin/sh\nname=$(basename \"$(dirname \"$(dirname \"$0\")\")\")\necho \"$name\" >> '{}'\n\
         [ -e \"{}/$name.quiet\" ] && exit 3\ncat '{}'\nexec sleep 30\n",
        notes.display(),
        root.path().display(),
        said.display()
    );
    let published = Published::publishing(binary.into_bytes()).await;
    provide_shout(&published, &["othercart"]);
    let cartridges = root.path().join("cartridges");
    let command = || async {
        let greetings = Arc::new(crate::Greetings::kept_in(&root.path().join("kept")));
        let mut manager = published.manager(&cartridges).with_installed(installed::KnownInstalled { greetings, found: None });
        manager.init().await.expect("the signed registry syncs");
        manager
    };
    let run = |manager: CartridgeManager| async move {
        let hosted = manager.resolve_cartridges(&[SHOUT]).await?;
        Ok::<Vec<String>, ExecutionError>(hosted.into_iter().map(|cartridge| cartridge.identity.unwrap().0).collect())
    };
    command().await.get_cartridge_path(ID).await.expect("it installs");
    assert!(started(root.path()).is_empty(), "an install starts nothing");
    for starts in [vec![ID], vec![]] {
        assert_eq!(run(command().await).await.unwrap(), [ID]);
        assert_eq!(started(root.path()), starts);
    }

    // The same bytes are the same cartridge: what they said is forgotten.
    std::fs::remove_dir_all(root.path().join("kept")).unwrap();
    std::fs::write(root.path().join(format!("{ID}.quiet")), "").unwrap();
    for starts in [vec![ID], vec![]] {
        let (id, known, kind) = stopped(run(command().await).await.unwrap_err());
        assert_eq!((id.as_str(), known, kind), (ID, true, crate::CartridgeAttachmentErrorKind::HandshakeFailed));
        assert_eq!(started(root.path()), starts);
    }
    assert!(command().await.get_cartridge_path(ID).await.is_ok(), "its files are as they should be");
}

// TEST25304: a run holds the files of a registry's cartridge to the signed manifest at
// every use, whatever is kept of its greeting: one whose program was changed is fetched
// again before it is hosted, whether or not the changed one answers; with no network it
// is refused, and left as it is.
#[cfg(unix)]
#[tokio::test]
async fn test25304_a_run_holds_an_installed_cartridge_to_the_signed_manifest() {
    use crate::cartridge_discovery::tests::greeting;
    let root = tempfile::tempdir().unwrap();
    let said = root.path().join("greeting");
    std::fs::write(&said, greeting().await).unwrap();
    let binary = format!("#!/bin/sh\ncat '{}'\nexec sleep 30\n", said.display()).into_bytes();
    let published = Published::publishing(binary.clone()).await;
    provide_shout(&published, &[]);
    let cartridges = root.path().join("cartridges");
    let known = || installed::KnownInstalled { greetings: Arc::new(crate::Greetings::kept_in(&root.path().join("kept"))), found: None };
    let run = async || {
        let mut manager = published.manager(&cartridges).with_installed(known());
        manager.init().await.expect("the signed registry syncs");
        manager.resolve_cartridges(&[SHOUT]).await.map(|hosted| hosted[0].entry_point.clone())
    };
    let program = run().await.expect("it is installed, and answers");
    let answers = [&binary[..], b"# changed\n"].concat();
    for changed in [answers.clone(), b"#!/bin/sh\nexit 3\n".to_vec()] {
        std::fs::write(&program, &changed).unwrap();
        let mut manager = published.manager(&cartridges);
        manager.init().await.unwrap();
        assert!(!manager.is_as_published(ID).await.unwrap());
        assert_eq!(std::fs::read(&program).unwrap(), changed, "it is only looked at");
        assert_eq!(run().await.expect("it is fetched again"), program);
        assert_eq!(std::fs::read(&program).unwrap(), binary);
    }

    std::fs::write(&program, &answers).unwrap();
    let mut manager = published.manager(&cartridges).offline().with_installed(known());
    manager.init().await.unwrap();
    let error = manager.resolve_cartridges(&[SHOUT]).await.err().expect("what is there is not what was published");
    assert!(error.refused_cartridge().is_some() && error.to_string().contains("failed verification"), "{error}");
    assert_eq!(std::fs::read(&program).unwrap(), answers);
}

// TEST25305: with no network, a registry's cartridge that is installed and never
// answered is named for what it provides, as the registry's kept manifest lists it; and
// with none kept, as one that may. It is never said that nothing here provides it.
#[cfg(unix)]
#[tokio::test]
async fn test25305_offline_a_cartridge_that_never_answered_is_named() {
    let root = tempfile::tempdir().unwrap();
    let published = Published::publishing(b"#!/bin/sh\nexit 3\n".to_vec()).await;
    provide_shout(&published, &[]);
    installed(&published, root.path()).await;
    for known in [true, false] {
        if !known {
            std::fs::remove_file(published.folder(root.path()).join(KEPT_MANIFEST_FILE)).unwrap();
        }
        let error = offline(&published, root.path()).await.find_cartridges(SHOUT).await.unwrap_err();
        assert_eq!(stopped(error), (ID.to_string(), known, crate::CartridgeAttachmentErrorKind::HandshakeFailed));
    }
}
