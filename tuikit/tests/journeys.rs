//! The scenarios: every journey, played in every mode it declares by the
//! capdag-tuikit binary on its world, comes to what it should; and every world
//! says only what the engine could.
#![cfg(unix)]

use capdag_tuikit::scenario::check::check;
use capdag_tuikit::scenario::play::{unmet, Player};
use capdag_tuikit::scenario::world::{FabricSnapshot, Scenarios};

fn player(scenarios: Scenarios) -> Player {
    // Twenty times as fast as the scripts' waits: what a journey waits for
    // still comes in the order its script gives.
    Player { exe: env!("CARGO_BIN_EXE_capdag-tuikit").into(), scenarios, speed: 20.0 }
}

// TEST22285: every journey, in every mode it declares — full screen, inline,
// plain and --json — comes to what it says: its exit status, what stdout
// holds, what is shown, and what is not.
#[test]
fn test22285_every_journey_comes_to_what_it_should() {
    let scenarios = Scenarios::bundled();
    let player = player(scenarios.clone());
    let ids = scenarios.journeys().expect("the journeys are listed");
    assert!(!ids.is_empty(), "there are journeys");
    let mut failures = Vec::new();
    for id in ids {
        let journey = scenarios.journey(&id).expect("every journey is valid");
        for (mode, leg) in &journey.modes {
            let dir = tempfile::tempdir().expect("a working directory for the journey");
            match player.play(&journey, *mode, dir.path(), None) {
                Ok(played) => {
                    let unmet = unmet(&leg.expect, &played, dir.path());
                    if !unmet.is_empty() {
                        failures.push(format!(
                            "{id} in {} mode: {}\n--- stdout ---\n{}\n--- shown ---\n{}",
                            mode.name(),
                            unmet.join("; "),
                            played.stdout,
                            played.shown
                        ));
                    }
                }
                Err(e) => failures.push(format!("{id} in {} mode: {e}", mode.name())),
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

// TEST22286: the scenarios are whole: every world's script, played against
// the plan of the machine it is a run of, says only what a run can, every
// world's cartridges provide caps of its fabric, and every journey names a
// world there is.
#[tokio::test]
async fn test22286_the_scenarios_say_only_what_the_engine_could() {
    let wrong = check(&Scenarios::bundled()).await;
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

// TEST22287: a script that says what no run could is refused, saying what:
// a report for a step its plan does not hold, and an item outcome for a run
// with no map.
#[tokio::test]
async fn test22287_a_script_no_run_could_play_is_refused() {
    let bundled = Scenarios::bundled();
    let dir = tempfile::tempdir().expect("a scenarios directory");
    for sub in ["worlds", "journeys", "fabric"] {
        std::fs::create_dir_all(dir.path().join(sub)).unwrap();
    }
    let world: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(bundled.dir.join("worlds/ordinary.json")).unwrap()).unwrap();
    let fabric = world["fabric"].as_str().expect("a world names its fabric").to_string();
    std::fs::copy(bundled.dir.join("fabric").join(&fabric), dir.path().join("fabric").join(&fabric)).unwrap();
    let script = |signals: serde_json::Value| {
        serde_json::json!({
            "description": "a world whose one run says what no run can",
            "fabric": fabric,
            "runs": { "disbind-pdf": { "signals": signals, "end": { "completed": { "outputs": { "page-text": ["page one"] } } } } }
        })
    };
    let cases = [
        (serde_json::json!([{ "report": { "step": "nosuch", "outcome": { "skipped": { "absent": [] } } } }]), "no step 'nosuch'"),
        (serde_json::json!([{ "items": { "map": "disbind-pdf", "items": ["a"] } }]), "no map 'disbind-pdf'"),
    ];
    for (signals, said) in cases {
        std::fs::write(dir.path().join("worlds/bad.json"), script(signals).to_string()).unwrap();
        let wrong = check(&Scenarios::at(dir.path())).await;
        assert!(
            wrong.iter().any(|line| line.contains("world bad") && line.contains(said)),
            "the check says {said}: {wrong:?}"
        );
    }
}

// TEST22288: a world that uses what its fabric snapshot lacks is refused,
// saying what: a file of a type the snapshot holds none of, and a machine
// file naming a cap it does not have; and a machine file the world holds to
// be refused must be.
#[tokio::test]
async fn test22288_a_world_using_what_its_snapshot_lacks_is_refused() {
    let bundled = Scenarios::bundled();
    let dir = tempfile::tempdir().expect("a scenarios directory");
    for sub in ["worlds", "journeys", "fabric"] {
        std::fs::create_dir_all(dir.path().join(sub)).unwrap();
    }
    std::fs::copy(bundled.dir.join("fabric/capdag.json"), dir.path().join("fabric/capdag.json")).unwrap();
    let world = |files: serde_json::Value, refused: serde_json::Value| {
        serde_json::json!({
            "description": "a world that uses what its snapshot lacks",
            "fabric": "capdag.json",
            "files": files,
            "refused_machines": refused
        })
    };
    let pages = "[doc -> disbind-pdf -> pages]\n";
    let cases = [
        (world(serde_json::json!({ "scan.qqz": "?" }), serde_json::json!([])), "is of no file type its fabric snapshot capdag.json holds (.qqz)"),
        (
            world(serde_json::json!({ "odd.machine": "[doc -> disbind-qqz -> pages]\n" }), serde_json::json!([])),
            "the machine file 'odd.machine' does not plan against its fabric snapshot",
        ),
        (
            world(serde_json::json!({ "pages.machine": pages }), serde_json::json!(["pages.machine"])),
            "the machine file 'pages.machine' is said to be refused, and it plans",
        ),
    ];
    for (declared, said) in cases {
        std::fs::write(dir.path().join("worlds/bad.json"), declared.to_string()).unwrap();
        let wrong = check(&Scenarios::at(dir.path())).await;
        assert!(
            wrong.iter().any(|line| line.contains("world bad") && line.contains(said)),
            "the check says {said}: {wrong:?}"
        );
    }
    // The same world, with what it uses held by the snapshot, is whole.
    let whole = world(serde_json::json!({ "report.pdf": "%PDF-1.7\n", "pages.machine": pages }), serde_json::json!([]));
    std::fs::write(dir.path().join("worlds/bad.json"), whole.to_string()).unwrap();
    let wrong = check(&Scenarios::at(dir.path())).await;
    assert!(wrong.is_empty(), "{wrong:?}");
}

// TEST22300: a fabric snapshot keeps every media shape a cap is held with,
// an abstract cap's as well as a concrete one's — disbind is held with
// media:document, convert-image with media:image, convert-audio with
// media:audio, which no concrete cap names, and decimate-sequence with the
// universal type media:, which ends no plan — and a manifest whose caps are
// held with a shape it does not publish cannot be snapshot.
#[test]
fn test22300_a_snapshot_keeps_what_every_cap_is_held_with() {
    let bundled = Scenarios::bundled();
    let snapshot = bundled.fabric("capdag.json").expect("the bundled fabric snapshot");
    let published: Vec<capdag::MediaUrn> =
        snapshot.media.iter().map(|media| capdag::MediaUrn::from_string(&media.urn).expect("a media URN")).collect();
    let keep = FabricSnapshot::media_to_keep(&snapshot.caps, &snapshot.aliases, &published, snapshot.manifest_version)
        .expect("the manifest publishes what its caps are held with");
    for shape in ["media:document", "media:image", "media:audio", "media:video", "media:"] {
        assert!(keep.contains(shape), "the snapshot keeps {shape}, which an abstract cap is held with: {keep:?}");
    }
    let without: Vec<capdag::MediaUrn> =
        published.iter().filter(|urn| urn.to_string() != "media:document").cloned().collect();
    let refused = FabricSnapshot::media_to_keep(&snapshot.caps, &snapshot.aliases, &without, snapshot.manifest_version)
        .expect_err("a cap held with an unpublished shape is refused");
    assert!(
        refused.contains("cap 'cap:disbind;in=media:document;out=\"media:enc=utf8;ext=txt;text=prose\"' is held with media 'media:document', which manifest v22 does not publish"),
        "{refused}"
    );
}

// TEST22301: a world whose fabric snapshot lacks the definition of a media
// shape one of its caps is held with is refused, saying which: a registry
// would refuse the cap, and `capdag info --json` could not write it.
#[tokio::test]
async fn test22301_a_snapshot_lacking_what_a_cap_is_held_with_is_refused() {
    let bundled = Scenarios::bundled();
    let dir = tempfile::tempdir().expect("a scenarios directory");
    for sub in ["worlds", "journeys", "fabric"] {
        std::fs::create_dir_all(dir.path().join(sub)).unwrap();
    }
    let mut snapshot = bundled.fabric("capdag.json").expect("the bundled fabric snapshot");
    let world = serde_json::json!({ "description": "a world whose snapshot lacks media:document", "fabric": "capdag.json" });
    std::fs::write(dir.path().join("worlds/bad.json"), world.to_string()).unwrap();
    // As bundled, the snapshot holds what every cap is held with.
    std::fs::write(dir.path().join("fabric/capdag.json"), serde_json::to_string(&snapshot).unwrap()).unwrap();
    let wrong = check(&Scenarios::at(dir.path())).await;
    assert!(wrong.is_empty(), "{wrong:?}");
    snapshot.media.retain(|media| media.urn != "media:document");
    std::fs::write(dir.path().join("fabric/capdag.json"), serde_json::to_string(&snapshot).unwrap()).unwrap();
    let wrong = check(&Scenarios::at(dir.path())).await;
    let said = "references media URN 'media:document', whose shape 'media:document' is not in manifest v22";
    assert!(
        wrong.iter().any(|line| line.contains("world bad") && line.contains("lacks what its caps are held with") && line.contains(said)),
        "the check says {said}: {wrong:?}"
    );
}

// TEST22290: stdout closed before the command writes to it — `capdag caps |
// head`, with the reader already gone — ends the command quietly and
// successfully, as it ends any Unix filter, and does not panic.
#[test]
fn test22290_a_closed_stdout_ends_the_command_quietly() {
    let scenarios = Scenarios::bundled();
    let dir = tempfile::tempdir().expect("a working directory");
    scenarios.world("ordinary").expect("the ordinary world").write_files(dir.path()).expect("its files are written");
    for args in [&["caps"][..], &["info", "disbind-pdf"], &["run", "report.pdf", "--to", "txt", "--dry-run"]] {
        let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_capdag-tuikit"))
            .arg("--scenarios")
            .arg(&scenarios.dir)
            .args(["--world", "ordinary", "--speed", "20", "--"])
            .args(args)
            .current_dir(dir.path())
            .env("CI", "1")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("the command starts");
        // The reader is gone before the command writes a line.
        drop(child.stdout.take());
        let ended = child.wait_with_output().expect("the command ends");
        let stderr = String::from_utf8_lossy(&ended.stderr);
        assert_eq!(ended.status.code(), Some(0), "capdag {args:?} ended {:?}: {stderr}", ended.status);
        assert!(!stderr.contains("panicked"), "capdag {args:?} panicked: {stderr}");
    }
}
