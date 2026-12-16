//! The fabric's caps as a whole — `FabricRegistry::manifest_caps` — and the
//! graph plans are found in, made of them (`LiveCapFab::from_fabric`), against
//! a registry whose manifest names caps its cache does not hold.
//!
//! The fixture (`tests/fixtures/fabric18_plan_caps.json`) is five caps of
//! fabric manifest 18 as published — render-page-image-txt, png2jpeg,
//! csv2json, json2csv and disbind-pdf — with every media definition and dim
//! they name. A stub registry serves them at the publisher's layout; the
//! registry under test starts with nothing of them in memory and keeps what
//! it fetches in a cache folder of its own.

use std::collections::BTreeMap;
use std::sync::Arc;

use super::*;
use crate::fabric::stub_registry::{Answer, StubRegistry};
use crate::planner::{LiveCapFab, PlanRequest, SourceSpec, TargetSpec};

const FIXTURE: &str = include_str!("../../tests/fixtures/fabric18_plan_caps.json");

/// The fixture's definitions, each as the registry serves it.
struct Fabric {
    version: u32,
    caps: BTreeMap<String, serde_json::Value>,
    media: BTreeMap<String, serde_json::Value>,
    dims: BTreeMap<String, serde_json::Value>,
}

fn fabric() -> Fabric {
    #[derive(Deserialize)]
    struct Fixture {
        manifest_version: u32,
        caps: BTreeMap<String, serde_json::Value>,
        media: BTreeMap<String, serde_json::Value>,
        dims: BTreeMap<String, serde_json::Value>,
    }
    let fixture: Fixture = serde_json::from_str(FIXTURE).expect("the fixture parses");
    Fabric {
        version: fixture.manifest_version,
        caps: fixture.caps.into_iter().map(|(urn, def)| (normalize_cap_urn(&urn).unwrap(), def)).collect(),
        media: fixture.media.into_iter().map(|(urn, def)| (normalize_media_urn(&urn).unwrap(), def)).collect(),
        dims: fixture.dims,
    }
}

fn defver(def: &serde_json::Value) -> u32 {
    def["version"].as_u64().expect("a published definition has a version") as u32
}

/// The path a definition is served at in the publisher's layout.
fn path_of(kind: &str, key: &str, version: u32) -> String {
    let url = layout_locations("http://stub").definition(kind, &cache::key_hash(key), version);
    url.strip_prefix("http://stub").unwrap().to_string()
}

impl Fabric {
    /// Every definition's path and body.
    fn bodies(&self) -> BTreeMap<String, Vec<u8>> {
        let mut bodies = BTreeMap::new();
        for (kind, defs) in [("caps", &self.caps), ("media", &self.media), ("dims", &self.dims)] {
            for (key, def) in defs {
                bodies.insert(path_of(kind, key, defver(def)), serde_json::to_vec(def).unwrap());
            }
        }
        bodies
    }

    fn cap_path(&self, urn: &str) -> String {
        path_of("caps", urn, defver(&self.caps[urn]))
    }
}

/// A stub serving the fixture: each path in `refused` answered 403, every
/// other definition with its body, anything else 404.
async fn serve(fabric: &Fabric, refused: &[String]) -> StubRegistry {
    let bodies = Arc::new(fabric.bodies());
    let refused: Vec<String> = refused.to_vec();
    StubRegistry::start(move |path| {
        if refused.iter().any(|r| r == path) {
            return Answer::Status(403);
        }
        match bodies.get(path) {
            Some(body) => Answer::Body(body.clone()),
            None => Answer::Status(404),
        }
    })
    .await
}

/// A registry pinned at the fixture's manifest version whose manifest names
/// every fixture definition, none of them in memory, caching into `cache`.
fn registry(stub: &StubRegistry, fabric: &Fabric, cache: &tempfile::TempDir) -> FabricRegistry {
    let mut registry = FabricRegistry::new_for_test_with_config_and_version(
        RegistryConfig::new().with_anchor(stub.anchor.clone()),
        fabric.version,
    );
    registry.cache_dir = cache.path().to_path_buf();
    for kind in cache::KIND_FOLDERS {
        fs::create_dir_all(registry.cache_dir.join(kind)).unwrap();
    }
    {
        let mut manifest = registry.manifest.lock().unwrap();
        for (urn, def) in &fabric.caps {
            manifest.caps.insert(urn.clone(), defver(def));
        }
        for (urn, def) in &fabric.media {
            manifest.media.insert(urn.clone(), defver(def));
        }
        for (name, def) in &fabric.dims {
            manifest.dims.insert(name.clone(), defver(def));
        }
    }
    registry
}

fn identity() -> String {
    normalize_cap_urn(crate::standard::caps::CAP_IDENTITY).unwrap()
}

// TEST8207: on a cold cache, the fabric's caps are every cap its manifest
// names, fetched from the registry, each once, with the media and dims they
// name; a second question fetches nothing
#[tokio::test]
async fn test8207_the_fabrics_caps_are_every_cap_the_manifest_names_on_a_cold_cache() {
    let fabric = fabric();
    let stub = serve(&fabric, &[]).await;
    let cache = tempfile::tempdir().unwrap();
    let registry = registry(&stub, &fabric, &cache);
    assert!(
        registry.get_cached_caps().await.unwrap().iter().all(|c| c.urn.to_string() == identity()),
        "nothing of the fabric is in memory yet"
    );

    let caps = registry.manifest_caps().await.unwrap();
    let mut got: Vec<String> = caps.iter().map(|c| c.urn.to_string()).collect();
    let mut expected: Vec<String> = fabric.caps.keys().cloned().chain([identity()]).collect();
    got.sort();
    expected.sort();
    assert_eq!(got, expected);
    for urn in fabric.caps.keys() {
        assert_eq!(stub.requests_for(&fabric.cap_path(urn)), 1, "{urn} is fetched once");
    }

    let fetched = stub.total_requests();
    assert_eq!(registry.manifest_caps().await.unwrap().len(), expected.len());
    assert_eq!(stub.total_requests(), fetched, "a second question fetches nothing");
}

// TEST8208: offline with a cold cache, the fabric's caps cannot be had: the
// question fails saying how many are not cached and that the command is
// offline, and never answers with the part of the fabric that is in memory
#[tokio::test]
async fn test8208_offline_on_a_cold_cache_the_caps_fail_saying_they_are_not_cached() {
    let fabric = fabric();
    let stub = serve(&fabric, &[]).await;
    let cache = tempfile::tempdir().unwrap();
    let registry = registry(&stub, &fabric, &cache);
    registry.set_offline(true);

    let error = registry.manifest_caps().await.unwrap_err();
    assert!(matches!(error, FabricRegistryError::NotCached(_)), "{error:?}");
    assert_eq!(
        error.to_string(),
        "the fabric's capabilities are not all cached on this machine (5 of the 6 of manifest v18 are not), \
         and --offline was given"
    );
    assert_eq!(stub.total_requests(), 0);

    registry.set_offline(false);
    assert_eq!(registry.manifest_caps().await.unwrap().len(), 6);
}

// TEST8209: a cap the registry refuses fails the question, naming that cap
// and the refusal: the fabric's caps are never answered without it
#[tokio::test]
async fn test8209_a_refused_cap_fails_the_fabrics_caps_naming_it() {
    let fabric = fabric();
    let refused = normalize_cap_urn(
        r#"cap:convert-format;in="media:enc=utf8;fmt=csv;list;record";out="media:enc=utf8;fmt=json;list;record""#,
    )
    .unwrap();
    let stub = serve(&fabric, &[fabric.cap_path(&refused)]).await;
    let cache = tempfile::tempdir().unwrap();
    let registry = registry(&stub, &fabric, &cache);

    let message = registry.manifest_caps().await.unwrap_err().to_string();
    assert!(message.starts_with("1 of the 6 caps of manifest v18 could not be loaded"), "{message}");
    assert!(message.contains(&refused) && message.contains("403"), "{message}");
}

// TEST8210: a file of a type the fabric's caps take is planned on a cold
// cache: its type is told, the graph is every cap the manifest names, and
// what it can become and the machines that make it are found — a .txt can
// become a PNG (render-page-image) and a JPEG (then png2jpeg)
#[tokio::test]
async fn test8210_a_file_is_planned_against_caps_no_cache_holds() {
    let fabric = fabric();
    let stub = serve(&fabric, &[]).await;
    let cache = tempfile::tempdir().unwrap();
    let registry = registry(&stub, &fabric, &cache);
    let files = tempfile::tempdir().unwrap();
    let file = files.path().join("notes.txt");
    fs::write(&file, "A line of text.\n").unwrap();

    let media = crate::detect_file_media(
        &file,
        &registry,
        &crate::NoAdapters,
        &crate::NoInvoker,
        &crate::ValueAdapterRegistry::new(),
    )
    .await
    .unwrap();
    let txt = crate::MediaUrn::from_string(media.primary()).unwrap();
    assert_eq!(txt.to_string(), "media:enc=utf8;ext=txt;text=prose");

    let fab = LiveCapFab::from_fabric(&registry).await.unwrap();
    let sources = vec![SourceSpec::single(txt)];
    let targets: Vec<String> = fab
        .discover_convergent_targets(&sources, PlanRequest::DEFAULT_MAX_DEPTH)
        .unwrap()
        .targets
        .into_iter()
        .map(|t| t.media_def.to_string())
        .collect();
    for wanted in ["media:ext=png;image", "media:ext=jpeg;image"] {
        assert!(targets.iter().any(|t| t == wanted), "{wanted} is not among {targets:?}");
    }

    let png = crate::MediaUrn::from_string("media:ext=png;image").unwrap();
    let outcome = fab
        .plan(&PlanRequest::auto(sources, TargetSpec::Exact(vec![png])), &registry)
        .unwrap();
    assert!(
        outcome.candidates.iter().any(|c| c.notation.contains("render-page-image")),
        "{:?}",
        outcome.candidates.iter().map(|c| &c.notation).collect::<Vec<_>>()
    );
}

/// The files kept in a manifest version's cache folder, of every kind.
fn cached_files(cache: &tempfile::TempDir) -> usize {
    cache::KIND_FOLDERS
        .iter()
        .map(|kind| {
            walk(&cache.path().join(kind))
        })
        .sum()
}

fn walk(dir: &std::path::Path) -> usize {
    fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| if entry.path().is_dir() { walk(&entry.path()) } else { 1 })
                .sum()
        })
        .unwrap_or(0)
}

// TEST8529: what commands read of the whole fabric is cached at once: every
// cap the manifest names, fetched once, with the media and dims it names,
// every file type and every dim, each kept on disk; asked again it fetches
// nothing, and offline the fabric's caps and its file types are then answered
// from the cache
#[tokio::test]
async fn test8529_cache_for_offline_keeps_every_cap_and_file_type() {
    let fabric = fabric();
    let stub = serve(&fabric, &[]).await;
    let cache = tempfile::tempdir().unwrap();
    let registry = registry(&stub, &fabric, &cache);

    let file_types: Vec<&String> = fabric.media.keys().filter(|urn| urn.contains("ext=")).collect();
    assert!(!file_types.is_empty(), "the fixture has file types");
    let wanted = fabric.caps.len() + file_types.len() + fabric.dims.len();
    assert_eq!(registry.cache_for_offline().await.unwrap(), wanted, "what was not cached");
    for (urn, def) in &fabric.caps {
        assert_eq!(stub.requests_for(&path_of("caps", urn, defver(def))), 1, "{urn} is fetched once");
    }
    // Two caps fetched at once may each fetch a media definition or dim
    // they both name; each is still kept once.
    for urn in &file_types {
        assert!(stub.requests_for(&path_of("media", urn, defver(&fabric.media[*urn]))) >= 1, "{urn} is fetched");
    }
    for (name, def) in &fabric.dims {
        assert!(stub.requests_for(&path_of("dims", name, defver(def))) >= 1, "{name} is fetched");
    }
    let definitions_fetched = fabric.bodies().keys().filter(|path| stub.requests_for(path) > 0).count();
    assert_eq!(cached_files(&cache), definitions_fetched, "every definition fetched is kept on disk");
    let fetched = stub.total_requests();

    assert_eq!(registry.cache_for_offline().await.unwrap(), 0, "a whole cache has nothing to fetch");
    registry.set_offline(true);
    assert_eq!(registry.manifest_caps().await.unwrap().len(), fabric.caps.len() + 1);
    assert!(!registry.file_media_for_extension("pdf").await.unwrap().is_empty(), "the file types are cached");
    assert_eq!(stub.total_requests(), fetched, "nothing more is fetched");
}

// TEST8530: a registry host that never answers is found unreachable once:
// caching for offline stops when the first fetches have spent their
// tries, tries no media definition or dim after them, and says the host
// cannot be reached; every later question is answered at once, without a
// connection, saying what is not cached and that the host cannot be reached
#[tokio::test]
async fn test8530_an_unreachable_host_is_tried_once_and_then_not_at_all() {
    let fabric = fabric();
    let stub = StubRegistry::start(|_| Answer::Hangup).await;
    let anchor = stub.anchor.clone();
    let cache = tempfile::tempdir().unwrap();
    let mut registry = FabricRegistry::new_for_test_with_config_and_version(
        RegistryConfig::new().with_anchor(anchor.clone()),
        fabric.version,
    );
    registry.cache_dir = cache.path().to_path_buf();
    {
        let mut manifest = registry.manifest.lock().unwrap();
        for (urn, def) in &fabric.caps {
            manifest.caps.insert(urn.clone(), defver(def));
        }
        for (urn, def) in &fabric.media {
            manifest.media.insert(urn.clone(), defver(def));
        }
        for (name, def) in &fabric.dims {
            manifest.dims.insert(name.clone(), defver(def));
        }
    }
    let host = anchor.trim_start_matches("http://").to_string();

    let error = registry.cache_for_offline().await.unwrap_err();
    assert!(matches!(error, FabricRegistryError::Unreachable(_)), "{error:?}");
    assert!(error.to_string().starts_with(&format!("{host} cannot be reached: ")), "{error}");
    assert!(registry.unreachable().is_some(), "the host is marked unreachable");
    let tried = stub.total_requests();
    assert!(
        tried <= 4 * fabric.caps.len(),
        "only the caps' fetches were tried, each at most 4 times, not the media or dims after them: {tried}"
    );

    let error = registry.manifest_caps().await.unwrap_err();
    assert_eq!(
        error.to_string(),
        format!(
            "the fabric's capabilities are not all cached on this machine (5 of the 6 of manifest v18 are not), \
             and {host} cannot be reached"
        )
    );
    let error = registry.file_media_for_extension("pdf").await.unwrap_err();
    assert!(matches!(error, FabricRegistryError::NotCached(_)), "{error:?}");
    assert!(error.to_string().ends_with(&format!("and {host} cannot be reached")), "{error}");
    assert_eq!(stub.total_requests(), tried, "nothing more is tried");
}

/// The fixture's manifest as the registry serves it: every fixture
/// definition, and the identity cap every capability set holds.
fn manifest_of(fabric: &Fabric) -> Vec<u8> {
    let pins = |defs: &BTreeMap<String, serde_json::Value>| -> BTreeMap<String, u32> {
        defs.iter().map(|(key, def)| (key.clone(), defver(def))).collect()
    };
    let mut caps = pins(&fabric.caps);
    caps.insert(identity(), 1);
    serde_json::to_vec(&serde_json::json!({
        "version": fabric.version,
        "previous": fabric.version - 1,
        "caps": caps,
        "media": pins(&fabric.media),
        "aliases": {},
        "dims": pins(&fabric.dims),
    }))
    .unwrap()
}

/// A stub serving the fixture's manifest and `bodies`, anything else 404.
/// With `answered`, the requests after the first `answered` are not
/// answered: the network is lost part way.
async fn serve_fabric(
    fabric: &Fabric,
    bodies: BTreeMap<String, Vec<u8>>,
    answered: Option<usize>,
) -> StubRegistry {
    let manifest_path = layout_locations("http://stub")
        .manifest(fabric.version)
        .strip_prefix("http://stub")
        .unwrap()
        .to_string();
    let manifest = manifest_of(fabric);
    let asked = std::sync::atomic::AtomicUsize::new(0);
    StubRegistry::start(move |path| {
        let n = asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if answered.is_some_and(|answered| n >= answered) {
            return Answer::Hangup;
        }
        if path == manifest_path {
            return Answer::Body(manifest.clone());
        }
        match bodies.get(path) {
            Some(body) => Answer::Body(body.clone()),
            None => Answer::Status(404),
        }
    })
    .await
}

/// The charter of the stub's fabric, as a refresh has it once fetched.
fn charter_of(stub: &StubRegistry) -> VerifiedCharter {
    VerifiedCharter { charter: publisher_layout_charter(&stub.anchor), body: Vec::new(), envelope: Vec::new() }
}

/// Fetch `stub`'s fabric whole beside the cache folder `target`, as
/// `capdag cache refresh` does once it has the registry's charter.
async fn stage(stub: &StubRegistry, fabric: &Fabric, target: &Path) -> Result<StagedRefresh, FabricRegistryError> {
    let config = RegistryConfig::new().with_anchor(stub.anchor.clone());
    StagedRefresh::fetch(config, fabric.version, registry_client()?, charter_of(stub), target).await
}

/// Refresh the cache folder `target` from `stub`, as `capdag cache refresh`
/// does once it has the registry's charter.
async fn refresh(stub: &StubRegistry, fabric: &Fabric, target: &Path) -> Result<PathBuf, FabricRegistryError> {
    stage(stub, fabric, target).await?.replace()
}

/// A registry reading the cache folder `target` of `stub`'s fabric with no
/// network, as every command after a refresh does.
async fn offline_reader(stub: &StubRegistry, fabric: &Fabric, target: &Path) -> FabricRegistry {
    let config = RegistryConfig::new().with_anchor(stub.anchor.clone());
    let reader = FabricRegistry::open_in(
        config,
        fabric.version,
        registry_client().unwrap(),
        Arc::new(charter_of(stub)),
        target.to_path_buf(),
    )
    .await
    .expect("the cache opens");
    reader.set_offline(true);
    reader
}

/// Every file under `dir`, by its path in it, with its bytes.
fn tree(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = Vec::new();
    files_under(dir, Path::new(""), &mut files).unwrap();
    files.into_iter().map(|file| (file.clone(), fs::read(dir.join(&file)).unwrap())).collect()
}

// TEST8548: a refresh whose network is lost part way, after the manifest and
// some definitions have come, fails saying the host cannot be reached, and
// leaves the cache exactly as it was, every file of it, with no folder of
// its own left beside it: the cache still answers every question of the
// fabric with no network
#[tokio::test]
async fn test8548_a_refresh_that_loses_the_network_part_way_keeps_the_cache_as_it_was() {
    let fabric = fabric();
    let registry_dir = tempfile::tempdir().unwrap();
    let target = cache::version_dir(registry_dir.path(), fabric.version);
    let whole = serve_fabric(&fabric, fabric.bodies(), None).await;
    refresh(&whole, &fabric, &target).await.expect("a refresh with the network whole");
    let before = tree(registry_dir.path());
    assert!(before.contains_key(&target.strip_prefix(registry_dir.path()).unwrap().join(cache::MANIFEST_FILE)));

    let cut = serve_fabric(&fabric, fabric.bodies(), Some(3)).await;
    let error = refresh(&cut, &fabric, &target).await.expect_err("the network is lost part way");
    assert!(matches!(error, FabricRegistryError::Unreachable(_)), "{error:?}");
    assert!(cut.total_requests() > 3, "the refresh had fetched the manifest and definitions before the loss");
    assert_eq!(tree(registry_dir.path()), before, "the cache is as it was, and nothing of the refresh is left");

    let kept = offline_reader(&cut, &fabric, &target).await;
    assert_eq!(kept.manifest_caps().await.unwrap().len(), fabric.caps.len() + 1, "every cap is still cached");
    assert!(!kept.file_media_for_extension("pdf").await.unwrap().is_empty(), "the file types are still cached");
}

// TEST8549: a whole refresh puts what it fetched in place of the cache: a
// definition the registry now serves otherwise under the same version is the
// new one, the files of the manifest it replaced (a version it no longer
// pins, the answers worked out from it) are removed, a temporary file a peer
// is writing is left, and its own folder is gone
#[tokio::test]
async fn test8549_a_whole_refresh_replaces_the_cache() {
    let fabric = fabric();
    let registry_dir = tempfile::tempdir().unwrap();
    let target = cache::version_dir(registry_dir.path(), fabric.version);
    let first = serve_fabric(&fabric, fabric.bodies(), None).await;
    refresh(&first, &fabric, &target).await.expect("the first refresh");

    let (urn, def) = fabric.caps.iter().next().unwrap();
    let stale = cache::entry_path(&target, "caps", urn, defver(def) + 1);
    fs::write(&stale, "{}").unwrap();
    fs::write(target.join(cache::ENDS_ON_FILE), "{}").unwrap();
    let temporary = cache::entry_path(&target, "caps", urn, defver(def)).with_file_name(".1.json.7-0.tmp");
    fs::write(&temporary, "half").unwrap();
    let mut renamed = def.clone();
    renamed["title"] = serde_json::Value::String("Renamed in place".to_string());
    let mut bodies = fabric.bodies();
    bodies.insert(fabric.cap_path(urn), serde_json::to_vec(&renamed).unwrap());
    let second = serve_fabric(&fabric, bodies, None).await;

    assert_eq!(refresh(&second, &fabric, &target).await.expect("the second refresh"), target);

    let kept = cache::read_entry::<CapCacheEntry>(&cache::entry_path(&target, "caps", urn, defver(def)), "cap")
        .unwrap()
        .expect("the cap is cached");
    assert_eq!(kept.definition.title, "Renamed in place", "the definition is the one served now");
    assert!(!stale.exists(), "a version the manifest does not pin is removed");
    assert!(!target.join(cache::ENDS_ON_FILE).exists(), "what was worked out from the old manifest is removed");
    assert!(temporary.is_file(), "a peer's temporary file is left");
    let left: Vec<String> =
        fs::read_dir(registry_dir.path()).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    assert_eq!(left, [format!("v{}", fabric.version)], "only the cache folder is left");
}

// TEST8556: clearing a manifest version's cache removes the refresh folders
// of that version a killed refresh left beside it, and no other version's
#[test]
fn test8556_clearing_removes_what_a_killed_refresh_left() {
    let registry_dir = tempfile::tempdir().unwrap();
    let v18 = cache::version_dir(registry_dir.path(), 18);
    let left = registry_dir.path().join(".v18.refresh-4242-0");
    let other = registry_dir.path().join(".v17.refresh-4242-1");
    for folder in [&v18, &left, &other] {
        fs::create_dir_all(folder.join("caps").join("ab")).unwrap();
        fs::write(folder.join("caps").join("ab").join("1.json"), "{}").unwrap();
    }

    clear_cache_folder(&v18).expect("clears");

    assert!(!left.exists(), "the killed refresh's folder is removed");
    assert!(other.join("caps").join("ab").join("1.json").is_file(), "another version's is left");
}

// TEST8557: a refresh killed while it puts the new fabric in place leaves a
// cache that reads a whole fabric with no network: killed once every entry is
// moved and before the manifest, the old manifest with every definition it
// pins, a cap the new manifest moved to another version read at the old one;
// killed once the manifest is moved and before what it no longer pins is
// removed, the new manifest with every definition it pins
#[tokio::test]
async fn test8557_a_refresh_killed_while_it_replaces_the_cache_leaves_a_whole_fabric() {
    let old = fabric();
    let mut new = fabric();
    let urn = new.caps.keys().next().unwrap().clone();
    let renewed = new.caps.get_mut(&urn).unwrap();
    renewed["version"] = serde_json::json!(defver(renewed) + 1);
    renewed["title"] = serde_json::json!("Renewed");
    let old_title = old.caps[&urn]["title"].as_str().unwrap().to_string();
    let registry_dir = tempfile::tempdir().unwrap();
    let target = cache::version_dir(registry_dir.path(), old.version);
    let first = serve_fabric(&old, old.bodies(), None).await;
    refresh(&first, &old, &target).await.expect("the first refresh");
    let second = serve_fabric(&new, new.bodies(), None).await;

    // Killed: the process ends where it stands, and nothing of it cleans up.
    let killed = stage(&second, &new, &target).await.expect("the new fabric is fetched whole");
    killed.move_entries().expect("the entries are moved");
    std::mem::forget(killed);
    let reader = offline_reader(&second, &old, &target).await;
    assert_eq!(reader.manifest_caps().await.unwrap().len(), old.caps.len() + 1, "every cap of the old manifest");
    assert_eq!(reader.get_cap(&urn).await.unwrap().title, old_title, "the cap at the version the old manifest pins");
    assert!(!reader.file_media_for_extension("pdf").await.unwrap().is_empty(), "the file types");
    drop(reader);

    let killed = stage(&second, &new, &target).await.expect("the new fabric is fetched whole");
    killed.move_entries().expect("the entries are moved");
    killed.move_manifest().expect("the manifest is moved");
    std::mem::forget(killed);
    let reader = offline_reader(&second, &new, &target).await;
    assert_eq!(reader.manifest_caps().await.unwrap().len(), new.caps.len() + 1, "every cap of the new manifest");
    assert_eq!(reader.get_cap(&urn).await.unwrap().title, "Renewed", "the cap at the version the new manifest pins");
    assert!(!reader.file_media_for_extension("pdf").await.unwrap().is_empty(), "the file types");
}
