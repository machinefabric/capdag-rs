//! The file media types a file's extension names, from the whole manifest,
//! and what a file is.
//!
//! A registry fixture serves, at its `definition` location, every media
//! definition of fabric manifest 17 that carries the `ext=` file-type tag,
//! and the JSON records that list an extension without one, as published
//! (`fixtures/fabric17_file_media.json`). The registry's manifest names them
//! all; what its cache holds is up to each test.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use capdag::{FabricRegistry, FabricRegistryError, MediaUrn, RegistryConfig, StoredMediaDef};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const FIXTURE: &str = include_str!("fixtures/fabric17_file_media.json");
const MANIFEST_VERSION: u32 = 17;

fn definitions() -> BTreeMap<String, StoredMediaDef> {
    #[derive(serde::Deserialize)]
    struct Fixture {
        definitions: BTreeMap<String, StoredMediaDef>,
    }
    serde_json::from_str::<Fixture>(FIXTURE).expect("the fixture parses").definitions
}

fn is_file_type(urn: &str) -> bool {
    MediaUrn::from_string(urn).unwrap().get_tag("ext").is_some()
}

/// The fixture registry: serves `/media/<sha256 of URN>/<defver>.json` for
/// every definition, 404 for anything else, and counts what it served.
async fn serve(defs: &BTreeMap<String, StoredMediaDef>) -> (String, Arc<AtomicUsize>) {
    let mut bodies: BTreeMap<String, String> = BTreeMap::new();
    for (urn, def) in defs {
        let hash = format!("{:x}", Sha256::digest(urn.as_bytes()));
        bodies.insert(
            format!("/media/{hash}/{}.json", def.version),
            serde_json::to_string(def).unwrap(),
        );
    }
    let bodies = Arc::new(bodies);
    let served = Arc::new(AtomicUsize::new(0));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let counter = Arc::clone(&served);
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { return };
            let bodies = Arc::clone(&bodies);
            let counter = Arc::clone(&counter);
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut buf = [0u8; 2048];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    match sock.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => request.extend_from_slice(&buf[..n]),
                    }
                }
                let line = String::from_utf8_lossy(&request);
                let path = line.split_whitespace().nth(1).unwrap_or("").split('?').next().unwrap_or("");
                let response = match bodies.get(path) {
                    Some(body) => {
                        counter.fetch_add(1, Ordering::SeqCst);
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    }
                    None => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                };
                let _ = sock.write_all(response.as_bytes()).await;
                let _ = sock.flush().await;
            });
        }
    });
    (format!("http://{addr}"), served)
}

/// A registry pinned at manifest 17 whose manifest names every fixture
/// definition, fetching from `anchor`; the definitions in `cached` are in
/// its cache already.
fn registry(anchor: &str, cached: &[&str]) -> FabricRegistry {
    let registry = FabricRegistry::new_for_test_with_config_and_version(
        RegistryConfig::new().with_anchor(anchor),
        MANIFEST_VERSION,
    );
    let defs = definitions();
    for (urn, def) in &defs {
        if cached.contains(&urn.as_str()) {
            registry.insert_cached_media_def_for_test(def.clone()).expect("the registry cache holds the test media def");
        } else {
            registry.list_media_in_manifest_for_test(urn, def.version).expect("the test manifest lists the media");
        }
    }
    registry
}

async fn urns(registry: &FabricRegistry, extension: &str) -> Vec<String> {
    registry
        .file_media_for_extension(extension)
        .await
        .unwrap_or_else(|e| panic!(".{extension}: {e}"))
        .into_iter()
        .map(|d| d.urn)
        .collect()
}

// TEST7177: on a cold cache, a file's extension names every file media type
// the manifest declares for it, fetched from the registry: .csv and .yaml
// are known although nothing has cached them, and the content-only JSON
// records a machine has cached (a model download result) are no file types
#[tokio::test]
async fn test7177_extensions_name_the_manifests_file_types_on_a_cold_cache() {
    let defs = definitions();
    let (anchor, served) = serve(&defs).await;
    let registry = registry(&anchor, &["media:download-result;enc=utf8;fmt=json;record"]);

    assert_eq!(urns(&registry, "csv").await, vec!["media:enc=utf8;ext=csv;fmt=csv;list;record"]);
    let yaml = vec![
        "media:enc=utf8;ext=yaml;fmt=yaml",
        "media:enc=utf8;ext=yaml;fmt=yaml;list",
        "media:enc=utf8;ext=yaml;fmt=yaml;list;record",
        "media:enc=utf8;ext=yaml;fmt=yaml;record",
    ];
    assert_eq!(urns(&registry, "yaml").await, yaml);
    assert_eq!(urns(&registry, "YML").await, yaml);
    assert_eq!(
        urns(&registry, "json").await,
        vec![
            "media:enc=utf8;ext=json;fmt=json",
            "media:enc=utf8;ext=json;fmt=json;json-schema;record",
            "media:enc=utf8;ext=json;fmt=json;list",
            "media:enc=utf8;ext=json;fmt=json;list;record",
            "media:enc=utf8;ext=json;fmt=json;record",
        ]
    );
    assert_eq!(
        urns(&registry, "txt").await,
        vec!["media:enc=utf8;ext=txt;text=pip-requirements", "media:enc=utf8;ext=txt;text=prose"]
    );
    assert_eq!(urns(&registry, "ts").await, vec!["media:code;enc=utf8;ext=typescript;typescript", "media:ext=ts;video"]);
    assert_eq!(urns(&registry, "key").await, vec!["media:document;ext=keynote", "media:enc=utf8;ext=pem"]);

    let file_types = defs.keys().filter(|u| is_file_type(u)).count();
    assert_eq!(file_types, 202, "manifest 17 has 202 file media types");
    assert_eq!(
        served.load(Ordering::SeqCst),
        file_types,
        "every file media type is fetched once, and nothing else"
    );
}

// TEST7178: the file media types load only when a file's type is first
// asked, once: making the registry and reading other definitions fetches
// none of them, and a second question fetches nothing more
#[tokio::test]
async fn test7178_file_media_types_load_lazily_and_once() {
    let defs = definitions();
    let (anchor, served) = serve(&defs).await;
    let registry = registry(&anchor, &[]);

    registry.get_media_def("media:enc=utf8;fmt=json;model-list;record").await.unwrap();
    assert_eq!(served.load(Ordering::SeqCst), 1, "only the definition asked for is fetched");

    urns(&registry, "pdf").await;
    let after_first = served.load(Ordering::SeqCst);
    assert_eq!(after_first, 1 + 202);
    urns(&registry, "csv").await;
    urns(&registry, "md").await;
    assert_eq!(served.load(Ordering::SeqCst), after_first, "the index is loaded once");
}

// TEST7179: file media types already cached are not fetched again
#[tokio::test]
async fn test7179_cached_file_media_types_are_not_fetched() {
    let defs = definitions();
    let (anchor, served) = serve(&defs).await;
    let all: Vec<&str> = defs.keys().map(String::as_str).collect();
    let registry = registry(&anchor, &all);
    assert_eq!(urns(&registry, "csv").await, vec!["media:enc=utf8;ext=csv;fmt=csv;list;record"]);
    assert_eq!(served.load(Ordering::SeqCst), 0);
}

// TEST7180: offline with a cold cache, a file's type cannot be told: the
// question fails saying how many of the fabric's file types are not cached
// and that the command is offline, and never answers from the part of the
// fabric that is cached
#[tokio::test]
async fn test7180_offline_on_a_cold_cache_fails_saying_what_is_not_cached() {
    let defs = definitions();
    let (anchor, served) = serve(&defs).await;
    let registry = registry(&anchor, &["media:enc=utf8;ext=txt;text=prose", "media:document;ext=pdf"]);
    registry.set_offline(true);

    let err = registry.file_media_for_extension("txt").await.unwrap_err();
    assert!(matches!(err, FabricRegistryError::NotCached(_)), "{err:?}");
    assert_eq!(
        err.to_string(),
        "the fabric's file types are not all cached on this machine (200 of the 202 of manifest v17 are not), \
         and --offline was given"
    );
    assert_eq!(served.load(Ordering::SeqCst), 0);

    registry.set_offline(false);
    assert_eq!(urns(&registry, "csv").await, vec!["media:enc=utf8;ext=csv;fmt=csv;list;record"]);
}

// ---------------------------------------------------------------------------
// What a file is
// ---------------------------------------------------------------------------

use capdag::{
    detect_file_media, extension_media, CartridgeAdapterInvoker, InputResolverError, InspectionFailure,
    MediaAdapterRegistry, NoAdapters, NoInvoker, ValueAdapterRegistry,
};
use std::path::{Path, PathBuf};

fn write(dir: &tempfile::TempDir, name: &str, content: &str) -> PathBuf {
    let path = dir.path().join(name);
    std::fs::write(&path, content).unwrap();
    path
}

/// A registry over the fixture whose cache holds what a machine that has run
/// a model download holds.
async fn warm_machine_registry() -> FabricRegistry {
    let (anchor, _) = serve(&definitions()).await;
    registry(&anchor, &["media:download-result;enc=utf8;fmt=json;record"])
}

/// One file of each common kind, its content, and the one kind a host with no
/// cartridge to ask takes it as.
const NO_ADAPTER_TABLE: &[(&str, &str, &str)] = &[
    ("notes.txt", "A line of text.\n", "media:enc=utf8;ext=txt;text=prose"),
    ("requirements.txt", "requests>=2.31\nflask==3.0  # web\n", "media:enc=utf8;ext=txt;text=pip-requirements"),
    ("people.csv", "name,age\nann,30\n", "media:enc=utf8;ext=csv;fmt=csv;list;record"),
    ("rows.tsv", "name\tage\nann\t30\n", "media:enc=utf8;ext=tsv;fmt=tsv;list;record"),
    ("config.toml", "a = 1\n", "media:enc=utf8;ext=toml"),
    ("README.md", "# Title\n", "media:enc=utf8;ext=md;text=prose"),
    ("run.log", "started\n", "media:enc=utf8;ext=log;text=prose"),
    ("page.html", "<html></html>", "media:enc=utf8;ext=html"),
    ("notebook.ipynb", "{\"cells\": []}", "media:enc=utf8;ext=jupyter;record"),
    ("report.pdf", "%PDF-1.4\n", "media:document;ext=pdf"),
    ("letter.docx", "PK", "media:document;ext=docx"),
    ("sheet.xlsx", "PK", "media:document;ext=xlsx"),
    ("photo.png", "\u{89}PNG", "media:ext=png;image"),
    ("photo.jpg", "\u{ff}\u{d8}", "media:ext=jpeg;image"),
    ("song.mp3", "ID3", "media:audio;ext=mp3"),
    ("clip.mp4", "ftyp", "media:ext=mp4;video"),
    ("bundle.zip", "PK", "media:archive;ext=zip"),
    ("app.ts", "const answer: number = 42;\n", "media:code;enc=utf8;ext=typescript;typescript"),
    ("server.key", "-----BEGIN PRIVATE KEY-----\nMIIE\n-----END PRIVATE KEY-----\n", "media:enc=utf8;ext=pem"),
    ("talk.key", "PK", "media:document;ext=keynote"),
];

async fn primary_without_adapters(registry: &FabricRegistry, path: &Path) -> String {
    detect_file_media(path, registry, &NoAdapters, &NoInvoker, &ValueAdapterRegistry::new())
        .await
        .map(|found| found.primary().to_string())
        .unwrap_or_else(|e| format!("error: {e}"))
}

// TEST7181: with no cartridge to ask (the capdag CLI, a host before its
// cartridges attach), a file is the one kind its content leaves standing: a
// .txt is prose unless its lines are pip requirements; a .ts is TypeScript
// unless its bytes are transport-stream packets; a .key is a Keynote document
// unless it opens as PEM. The shapes of JSON, YAML, NDJSON and XML are kinds
// no file is two of, which only the data cartridge tells apart, so without it
// such a file is refused, naming the first two of them
#[tokio::test]
async fn test7181_common_extensions_are_their_file_types_without_adapters() {
    let registry = warm_machine_registry().await;
    let dir = tempfile::tempdir().unwrap();
    let mut wrong = Vec::new();
    for (name, content, expected) in NO_ADAPTER_TABLE {
        let path = write(&dir, name, content);
        let got = primary_without_adapters(&registry, &path).await;
        if got != *expected {
            wrong.push(format!("{name}: {got}, expected {expected}"));
        }
    }
    assert!(wrong.is_empty(), "wrongly identified:\n  {}", wrong.join("\n  "));

    let packets: Vec<u8> = (0..2).flat_map(|_| std::iter::once(0x47u8).chain(std::iter::repeat(0u8).take(187))).collect();
    let stream = dir.path().join("broadcast.ts");
    std::fs::write(&stream, &packets).unwrap();
    assert_eq!(primary_without_adapters(&registry, &stream).await, "media:ext=ts;video");

    for (name, content, first, second) in [
        ("a.json", "{\"name\": \"ann\"}", "media:enc=utf8;ext=json;fmt=json", "media:enc=utf8;ext=json;fmt=json;json-schema;record"),
        ("config.yaml", "name: ann\n", "media:enc=utf8;ext=yaml;fmt=yaml", "media:enc=utf8;ext=yaml;fmt=yaml;list"),
        ("events.jsonl", "{\"a\":1}\n", "media:enc=utf8;ext=ndjson;fmt=ndjson", "media:enc=utf8;ext=ndjson;fmt=ndjson;list"),
        ("data.xml", "<a><b/></a>", "media:enc=utf8;ext=xml;fmt=xml", "media:enc=utf8;ext=xml;fmt=xml;list"),
    ] {
        let path = write(&dir, name, content);
        let err = detect_file_media(&path, &registry, &NoAdapters, &NoInvoker, &ValueAdapterRegistry::new())
            .await
            .unwrap_err();
        match &err {
            InputResolverError::TwoKinds { path: refused, first: a, second: b, proven: false } => {
                assert_eq!((refused, a.as_str(), b.as_str()), (&path, first, second), "{name}")
            }
            other => panic!("{name}: {other}"),
        }
    }

    let unknown = write(&dir, "thing.zzzz", "x");
    let err = detect_file_media(&unknown, &registry, &NoAdapters, &NoInvoker, &ValueAdapterRegistry::new())
        .await
        .unwrap_err();
    assert!(
        matches!(&err, InputResolverError::UnknownExtension { extension, .. } if extension == "zzzz"),
        "{err}"
    );
    let bare = write(&dir, "Makefile", "all:\n");
    let err = detect_file_media(&bare, &registry, &NoAdapters, &NoInvoker, &ValueAdapterRegistry::new())
        .await
        .unwrap_err();
    assert!(matches!(err, InputResolverError::NoExtension(_)), "{err}");
}

/// The adapter URNs the data cartridge declares, and the one kind it claims
/// each of the test's files is (its adapter's answer for that content).
struct BundledAdapters;

#[async_trait::async_trait]
impl CartridgeAdapterInvoker for BundledAdapters {
    async fn invoke_adapter_selection(
        &self,
        cartridge_id: &str,
        file_path: &Path,
    ) -> Result<Option<Vec<String>>, InputResolverError> {
        let name = file_path.file_name().unwrap().to_str().unwrap();
        let claim = match (cartridge_id, name) {
            ("datacartridge", "record.json") => "media:enc=utf8;ext=json;fmt=json;record",
            ("datacartridge", "rows.json") => "media:enc=utf8;ext=json;fmt=json;list;record",
            ("datacartridge", "schema.json") => "media:enc=utf8;ext=json;fmt=json;json-schema;record",
            (cartridge, file) => panic!("{cartridge} was not expected to be asked about {file}"),
        };
        Ok(Some(vec![claim.to_string()]))
    }
}

fn bundled_adapter_registry(fabric: Arc<FabricRegistry>) -> MediaAdapterRegistry {
    let mut adapters = MediaAdapterRegistry::new(fabric);
    let data: Vec<String> = ["media:enc=utf8;fmt=json", "media:enc=utf8;fmt=ndjson", "media:enc=utf8;fmt=yaml", "media:ext=xml"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    adapters.register_cap_group("data-formats", &data, "datacartridge").unwrap();
    adapters
}

// TEST7182: with the bundled cartridges' adapters (a desktop client), what a
// cartridge claims proves the one kind a file is: a JSON object is a JSON
// record, an array of objects a list of records, an object naming "$schema"
// a JSON Schema document; no cartridge is asked about a .csv or a .txt, and
// a .txt is prose or pip requirements by its own content
#[tokio::test]
async fn test7182_cartridge_claims_prove_refinements() {
    let fabric = Arc::new(warm_machine_registry().await);
    let adapters = bundled_adapter_registry(Arc::clone(&fabric));
    let dir = tempfile::tempdir().unwrap();
    let detect = |path: PathBuf| {
        let fabric = Arc::clone(&fabric);
        let adapters = &adapters;
        async move {
            detect_file_media(&path, &fabric, adapters, &BundledAdapters, &ValueAdapterRegistry::new())
                .await
                .unwrap()
        }
    };

    let found = detect(write(&dir, "record.json", "{\"name\": \"ann\"}")).await;
    assert_eq!(found.media, vec!["media:enc=utf8;ext=json;fmt=json;record"]);

    let found = detect(write(&dir, "rows.json", "[{\"name\": \"ann\"}]")).await;
    assert_eq!(found.media, vec!["media:enc=utf8;ext=json;fmt=json;list;record"]);

    let found = detect(write(&dir, "schema.json", "{\"$schema\": \"https://json-schema.org/draft/2020-12/schema\"}")).await;
    assert_eq!(found.media, vec!["media:enc=utf8;ext=json;fmt=json;json-schema;record"]);

    let found = detect(write(&dir, "people.csv", "name\nann\n")).await;
    assert_eq!(found.media, vec!["media:enc=utf8;ext=csv;fmt=csv;list;record"]);

    let found = detect(write(&dir, "notes.txt", "A line of text.\n")).await;
    assert_eq!(found.media, vec!["media:enc=utf8;ext=txt;text=prose"]);

    let found = detect(write(&dir, "requirements.txt", "numpy>=1.26\n")).await;
    assert_eq!(found.media, vec!["media:enc=utf8;ext=txt;text=pip-requirements"]);
}

// TEST7183: from its name alone, before its content is read, a file may be
// any kind its extension names, and every one is listed: a .json may be any of
// JSON's shapes, a .txt prose or pip requirements
#[tokio::test]
async fn test7183_a_files_media_by_name_alone_is_every_kind_its_extension_names() {
    let registry = warm_machine_registry().await;
    assert_eq!(
        extension_media("json", &registry).await.unwrap(),
        vec![
            "media:enc=utf8;ext=json;fmt=json",
            "media:enc=utf8;ext=json;fmt=json;json-schema;record",
            "media:enc=utf8;ext=json;fmt=json;list",
            "media:enc=utf8;ext=json;fmt=json;list;record",
            "media:enc=utf8;ext=json;fmt=json;record",
        ]
    );
    let txt = extension_media("TXT", &registry).await.unwrap();
    assert_eq!(txt, vec!["media:enc=utf8;ext=txt;text=pip-requirements", "media:enc=utf8;ext=txt;text=prose"]);
    assert_eq!(
        extension_media("ts", &registry).await.unwrap(),
        vec!["media:code;enc=utf8;ext=typescript;typescript", "media:ext=ts;video"]
    );
    assert!(matches!(
        extension_media("zzzz", &registry).await,
        Err(InputResolverError::UnknownExtension { .. })
    ));
}

// TEST7184: a refinement whose declared validation rules the content meets
// stands without a cartridge; one whose rules it fails falls; a definition
// with an invalid pattern is an error naming it
#[tokio::test]
async fn test7184_validation_rules_prove_or_disprove_a_refinement() {
    let script = |urn: &str, pattern: &str| {
        serde_json::from_value::<StoredMediaDef>(serde_json::json!({
            "urn": urn, "version": 1, "media_type": "text/plain", "title": "t", "extensions": ["txt"],
            "validation": {"pattern": pattern}
        }))
        .unwrap()
    };
    let base: StoredMediaDef = serde_json::from_value(serde_json::json!({
        "urn": "media:enc=utf8;ext=txt;text=prose", "version": 1, "media_type": "text/plain",
        "title": "Prose", "extensions": ["txt"]
    }))
    .unwrap();
    let registry = FabricRegistry::new_for_test();
    registry.insert_cached_media_def_for_test(base).expect("the registry cache holds the test media def");
    registry.insert_cached_media_def_for_test(script("media:enc=utf8;ext=txt;shebang;text=prose", "^#!")).expect("the registry cache holds the test media def");
    let dir = tempfile::tempdir().unwrap();
    let media = |name: &str, content: &str| {
        let path = write(&dir, name, content);
        let registry = &registry;
        async move {
            detect_file_media(&path, registry, &NoAdapters, &NoInvoker, &ValueAdapterRegistry::new())
                .await
                .map(|f| f.media)
        }
    };
    assert_eq!(
        media("run.txt", "#!/bin/sh\n").await.unwrap(),
        vec!["media:enc=utf8;ext=txt;shebang;text=prose"]
    );
    assert_eq!(media("prose.txt", "hello\n").await.unwrap(), vec!["media:enc=utf8;ext=txt;text=prose"]);

    let broken = FabricRegistry::new_for_test();
    broken.insert_cached_media_def_for_test(script("media:broken;enc=utf8;ext=txt;text=prose", "((")).expect("the registry cache holds the test media def");
    let path = write(&dir, "x.txt", "x");
    let err = detect_file_media(&path, &broken, &NoAdapters, &NoInvoker, &ValueAdapterRegistry::new())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("media:broken;enc=utf8;ext=txt;text=prose"), "{err}");
}

/// Cartridges asked what a `.txt` is: `prosecartridge` claims prose, and
/// `brokencartridge` fails, as a cartridge that could not be started or whose
/// answer was an error does.
struct TxtInspectors;

#[async_trait::async_trait]
impl CartridgeAdapterInvoker for TxtInspectors {
    async fn invoke_adapter_selection(
        &self,
        cartridge_id: &str,
        file_path: &Path,
    ) -> Result<Option<Vec<String>>, InputResolverError> {
        match cartridge_id {
            "prosecartridge" => Ok(Some(vec!["media:enc=utf8;ext=txt;text=prose".to_string()])),
            "brokencartridge" => Err(InputResolverError::InspectionFailed {
                path: file_path.to_path_buf(),
                reason: "it ended while starting".to_string(),
            }),
            other => panic!("{other} was not expected to be asked"),
        }
    }
}

// TEST1716: a file whose owning cartridge fails is not inspected: a .txt
// whose lines match pip requirements' pattern, owned by a cartridge that
// fails, is refused naming the cartridge and why, and is neither prose nor
// pip requirements
#[tokio::test]
async fn test1716_a_file_whose_inspector_fails_is_not_inspected() {
    let fabric = Arc::new(warm_machine_registry().await);
    let mut adapters = MediaAdapterRegistry::new(Arc::clone(&fabric));
    adapters
        .register_cap_group("txt", &["media:enc=utf8;ext=txt".to_string()], "brokencartridge")
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = write(&dir, "requirements.txt", "numpy>=1.26\n");
    let err = detect_file_media(&path, &fabric, &adapters, &TxtInspectors, &ValueAdapterRegistry::new())
        .await
        .expect_err("a file its inspector could not judge is not detected");
    match &err {
        InputResolverError::NotInspected { path: refused, failures } => {
            assert_eq!(refused, &path);
            assert_eq!(
                failures,
                &vec![InspectionFailure {
                    cartridge: "brokencartridge".to_string(),
                    reason: "it ended while starting".to_string()
                }]
            );
        }
        other => panic!("not inspected, not {other}"),
    }
    assert_eq!(
        err.to_string(),
        format!(
            "{} could not be inspected: the cartridge 'brokencartridge' failed: it ended while starting",
            path.display()
        )
    );
}

// TEST1717: of two cartridges owning a file's candidates, one failing leaves
// the file not inspected, naming that one only, and the other's claim decides
// nothing
#[tokio::test]
async fn test1717_one_failing_owner_of_two_leaves_the_file_not_inspected() {
    let fabric = Arc::new(warm_machine_registry().await);
    let mut adapters = MediaAdapterRegistry::new(Arc::clone(&fabric));
    adapters
        .register_cap_group("prose", &["media:enc=utf8;ext=txt;text=prose".to_string()], "prosecartridge")
        .unwrap();
    adapters
        .register_cap_group("pip", &["media:enc=utf8;ext=txt;text=pip-requirements".to_string()], "brokencartridge")
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = write(&dir, "notes.txt", "A line of text.\n");
    let err = detect_file_media(&path, &fabric, &adapters, &TxtInspectors, &ValueAdapterRegistry::new())
        .await
        .expect_err("prose's claim does not decide a file another owner could not judge");
    match err {
        InputResolverError::NotInspected { failures, .. } => {
            let named: Vec<&str> = failures.iter().map(|f| f.cartridge.as_str()).collect();
            assert_eq!(named, vec!["brokencartridge"], "only the cartridge that failed is named");
        }
        other => panic!("not inspected, not {other}"),
    }
}
