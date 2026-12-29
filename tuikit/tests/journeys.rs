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

// TEST24745: a save cap is known by its declaration, never by its name: of all
// the caps the fabric publishes, those that are one are the save-as caps, and
// no other, so a cap that breaks this is named.
#[test]
fn test24745_the_fabrics_save_caps_are_its_save_as_caps_and_no_other() {
    let snapshot = Scenarios::bundled().fabric("capdag.json").expect("the bundled fabric snapshot");
    let is_named = |cap: &capdag::Cap| cap.aliases.iter().any(|alias| alias.starts_with("save-as-"));
    assert!(snapshot.caps.iter().any(is_named), "the fabric publishes save caps");
    let wrong: Vec<String> = snapshot
        .caps
        .iter()
        .filter(|cap| cap.urn.is_save() != is_named(cap))
        .map(|cap| format!("{:?}: {} is {}a save cap by its declaration", cap.aliases, cap.urn, if cap.urn.is_save() { "" } else { "not " }))
        .collect();
    assert!(wrong.is_empty(), "{wrong:#?}");
}

// TEST24746: a recording becomes its transcript, a video's sound too: over the
// fabric's own caps, a .wav, .mp3, .m4a, .mp4 and .mov each plan to
// `transcript`, first by the transcription of the sound and the save of what it
// gives. This is the ending in JSON records, one file for each 30 seconds of
// sound; the other ending, one text file (`--to txt`), is a capability of
// manifest 24, which this snapshot, of manifest 22, does not hold.
#[tokio::test]
async fn test24746_a_recording_and_a_video_plan_their_transcript_first() {
    use capdag::planner::{LiveCapFab, PlanRequest};
    let snapshot = Scenarios::bundled().fabric("capdag.json").expect("the bundled fabric snapshot");
    let registry = snapshot.registry().expect("the snapshot holds what its caps are held with");
    let graph = LiveCapFab::from_fabric(&registry).await.expect("the graph of the whole fabric");
    let media = |urn: &str| capdag::MediaUrn::from_string(urn).expect("a media URN");
    let urn_of = |alias: &str| {
        let named = snapshot.caps.iter().find(|cap| cap.aliases.iter().any(|a| a == alias));
        named.unwrap_or_else(|| panic!("the fabric publishes {alias}")).urn.to_string()
    };
    for (file, before) in [
        ("media:audio;ext=wav", &[][..]),
        ("media:audio;ext=mp3", &["mp32wav"]),
        ("media:audio;ext=m4a", &["m4a2wav"]),
        ("media:ext=mp4;video", &["audio-from-mp4", "m4a2wav"]),
        ("media:ext=mov;video", &["audio-from-mov", "m4a2wav"]),
    ] {
        let routes = graph
            .find_paths_to_exact_target(
                &media(file),
                &media("media:enc=utf8;fmt=json;record;transcript"),
                false,
                PlanRequest::DEFAULT_MAX_DEPTH,
                PlanRequest::DEFAULT_MAX_PATHS,
            )
            .expect("the file is a file type");
        let first = routes.first().unwrap_or_else(|| panic!("no machine makes a transcript of {file}"));
        let caps: Vec<String> = first.steps.iter().filter_map(|step| step.cap_urn()).map(|urn| urn.to_string()).collect();
        let expected: Vec<String> =
            before.iter().chain(&["transcribe-candle", "save-as-json-record"]).map(|alias| urn_of(alias)).collect();
        assert_eq!(caps, expected, "{file}");
    }
}

// TEST22290: stdout closed before the command writes to it — `capdag caps |
// head`, with the reader already gone — ends the command quietly and
// successfully, as it ends any Unix filter, and does not panic.
#[test]
fn test22290_a_closed_stdout_ends_the_command_quietly() {
    let scenarios = Scenarios::bundled();
    let dir = tempfile::tempdir().expect("a working directory");
    scenarios.world("ordinary").expect("the ordinary world").write_files(dir.path()).expect("its files are written");
    for args in [&["caps"][..], &["info", "disbind-pdf"], &["run", "[doc -> disbind-pdf -> pages]", "report.pdf", "--dry-run"]] {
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

// TEST24616: `cartridge list` keeps each cartridge's version, and its state,
// in one column, whatever the length of its name or version: on a colour
// terminal as on pipes. Names of 13, 15 and 28 characters, and versions of
// 6 to 13, are listed; every row's version and state start where the others'
// do, as a person reads them on the screen and in what stdout holds.
#[test]
fn test24616_cartridge_list_keeps_versions_in_one_column() {
    use capdag_tuikit::scenario::journey::{Journey, Mode};

    let bundled = Scenarios::bundled();
    let dir = tempfile::tempdir().expect("a scenarios directory");
    for sub in ["worlds", "journeys", "fabric"] {
        std::fs::create_dir_all(dir.path().join(sub)).unwrap();
    }
    std::fs::copy(bundled.dir.join("fabric/capdag.json"), dir.path().join("fabric/capdag.json")).unwrap();
    let cartridges = [
        ("datacartridge", "1.285.1141", "bundled"),
        ("marketcartridge", "1.68.960", "bundled"),
        ("speechtranscriptioncartridge", "12.1234.56789", "bundled"),
        ("candlecartridge", "1.426.1316", "installed"),
        ("pdfcartridge", "2.0.1", "installed"),
        ("notecartridge", "0.1.0", "dev"),
    ];
    let entry = |id: &str, version: &str, dev: bool| {
        serde_json::json!({ "id": id, "version": version, "caps": ["pdf2png"], "dev": dev })
    };
    let world = serde_json::json!({
        "description": "cartridges whose names and versions are of many lengths",
        "fabric": "capdag.json",
        "cartridge_registry": "https://cartridges.capdag.com",
        "bundled": cartridges.iter().filter(|c| c.2 == "bundled").map(|c| serde_json::json!({ "id": c.0, "version": c.1, "caps": ["pdf2png"] })).collect::<Vec<_>>(),
        "installed": cartridges.iter().filter(|c| c.2 != "bundled").map(|c| entry(c.0, c.1, c.2 == "dev")).collect::<Vec<_>>(),
    });
    std::fs::write(dir.path().join("worlds/lengths.json"), world.to_string()).unwrap();
    let scenarios = Scenarios::at(dir.path());
    let journey: Journey = serde_json::from_value(serde_json::json!({
        "title": "List cartridges whose names and versions are of many lengths",
        "world": "lengths",
        "args": ["cartridge", "list"],
        "modes": {
            "full_screen": { "expect": { "exit": 0 } },
            "inline": { "expect": { "exit": 0 } },
            "plain": { "expect": { "exit": 0 } }
        }
    }))
    .expect("the journey is valid");
    let player = player(scenarios);

    // Where each column starts on a row, in characters, as a terminal shows
    // it: the colour's escapes take no column.
    let shown = |text: &str| -> String {
        let mut out = String::new();
        let mut chars = text.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\x1b' && chars.peek() == Some(&'[') {
                chars.next();
                for c in chars.by_ref() {
                    if c.is_ascii_alphabetic() {
                        break;
                    }
                }
            } else {
                out.push(c);
            }
        }
        out
    };
    for mode in [Mode::FullScreen, Mode::Inline, Mode::Plain] {
        let work = tempfile::tempdir().expect("a working directory for the journey");
        let played = player.play(&journey, mode, work.path(), None).expect("the journey plays");
        assert_eq!(played.code, Some(0), "{} mode: {played:?}", mode.name());
        let listed = if mode == Mode::FullScreen { &played.shown } else { &played.stdout };
        let mut columns = Vec::new();
        for (id, version, state) in cartridges {
            let line = listed
                .lines()
                .map(shown)
                .find(|line| line.split_whitespace().next() == Some(id))
                .unwrap_or_else(|| panic!("{} mode: {id} is listed in {listed:?}", mode.name()));
            let at = |text: &str| line.find(&format!(" {text}")).map(|i| line[..=i].chars().count());
            let (Some(v), Some(s)) = (at(version), at(state)) else {
                panic!("{} mode: {id}'s row gives {version} and {state}: {line:?}", mode.name());
            };
            columns.push((id, v, s, line));
        }
        let (_, v0, s0, _) = columns[0];
        for (id, v, s, _) in &columns {
            assert!(
                *v == v0 && *s == s0,
                "{} mode: {id}'s version starts at column {v} and its state at {s}, where the first row's start at {v0} and {s0}:\n{}",
                mode.name(),
                columns.iter().map(|c| c.3.as_str()).collect::<Vec<_>>().join("\n"),
            );
        }
    }
}

// TEST24883: what a program reading stdout prints on the terminal stays
// there. `capdag run … | tee kept` of a machine of two parts, one ending while
// the other still runs, leaves on the screen every line tee was given, with
// -q as without it; and --progress live, which would draw over them, is
// refused, saying why. A run of one result, which is written to stdout as it
// is, leaves the whole of it on the screen too.
#[test]
fn test24883_what_tee_prints_of_a_run_stays_on_the_screen() {
    use capdag_tuikit::scenario::terminal::{Attached, Session};
    use std::time::Duration;

    let scenarios = Scenarios::bundled();
    let world = scenarios.world("ordinary").expect("the ordinary world");
    let machine = "[(notes, for=\"a reader in a hurry\") -> summarize-en -> summary]\n[doc -> disbind-pdf -> pages]\n";
    let both = ["both.machine", "--input", "notes=@notes.txt", "--input", "doc=@report.pdf"];
    let run = |given: &[&str], flags: &[&str]| {
        let dir = tempfile::tempdir().expect("a working directory");
        world.write_files(dir.path()).expect("the world's files are written");
        std::fs::write(dir.path().join("both.machine"), machine).unwrap();
        let mut command = std::process::Command::new("sh");
        command
            .args(["-c", "\"$@\" | tee kept", "sh", env!("CARGO_BIN_EXE_capdag-tuikit"), "--scenarios"])
            .arg(&scenarios.dir)
            .args(["--world", "ordinary", "--speed", "1", "--", "run"])
            .args(given)
            .args(flags)
            .current_dir(dir.path())
            .env("TMPDIR", dir.path())
            .env("TERM", "xterm-256color")
            .env_remove("CI");
        let session = Session::start(command, Attached::All, 100, 32, None).expect("the command starts");
        let ended = session.finish(Duration::from_secs(60)).expect("the command ends");
        (std::fs::read_to_string(dir.path().join("kept")).expect("tee kept what it was given"), ended.screen)
    };
    for flags in [&[][..], &["-q"][..]] {
        let (kept, screen) = run(&["[(notes, for=\"a reader in a hurry\") -> summarize-en -> summary]", "notes.txt"], flags);
        assert_eq!(kept, "Three errands:\nbuy milk,\ncall the bank,\nread the report.\n", "the one result, with {flags:?}:\n{screen}");
        for line in kept.lines() {
            assert!(screen.contains(line), "'{line}' is gone from the screen, with {flags:?}:\n{screen}");
        }
        let (kept, screen) = run(&both, flags);
        assert_eq!(kept.lines().count(), 4, "one summary and three pages are listed, with {flags:?}:\n{kept}\n{screen}");
        for line in kept.lines() {
            assert!(screen.contains(line), "'{line}' is gone from the screen, with {flags:?}:\n{screen}");
        }
    }
    let (kept, screen) = run(&both, &["--progress", "live"]);
    assert_eq!(kept, "", "nothing runs");
    assert!(screen.contains("--progress live cannot be drawn while another program reads stdout"), "{screen}");
    assert!(screen.contains("leave --progress out for plain lines"), "what to do instead is said:\n{screen}");
}

// TEST24885: a person is asked at the terminal when stdout is a pipe, as when
// it is not: `capdag run … | tee kept` of a machine whose input the line leaves
// out asks for it, and runs with what is typed.
#[test]
fn test24885_a_missing_value_is_asked_for_when_stdout_is_a_pipe() {
    use capdag_tuikit::scenario::terminal::{Attached, Session};
    use std::time::Duration;

    let scenarios = Scenarios::bundled();
    let dir = tempfile::tempdir().expect("a working directory");
    scenarios.world("ordinary").expect("the ordinary world").write_files(dir.path()).expect("the world's files are written");
    let mut command = std::process::Command::new("sh");
    command
        .args(["-c", "\"$@\" | tee kept", "sh", env!("CARGO_BIN_EXE_capdag-tuikit"), "--scenarios"])
        .arg(&scenarios.dir)
        .args(["--world", "ordinary", "--speed", "20", "--", "run", "summaries.machine", "-o", "out"])
        .current_dir(dir.path())
        .env("TMPDIR", dir.path())
        .env("TERM", "xterm-256color")
        .env_remove("CI");
    let mut session = Session::start(command, Attached::All, 100, 32, None).expect("the command starts");
    session.wait_for("A value for the input doc", Duration::from_secs(60)).expect("the value is asked for");
    session.type_bytes(b"@report.pdf").expect("it is typed");
    std::thread::sleep(Duration::from_millis(120));
    session.type_bytes(b"\r").expect("and given");
    let ended = session.finish(Duration::from_secs(60)).expect("the command ends");
    let kept = std::fs::read_to_string(dir.path().join("kept")).expect("tee kept what it was given");
    assert!(kept.contains("report.summary/1.txt"), "the machine ran:\n{kept}\n{}", ended.screen);
}

// TEST20307: asked what - holds, a word that names several kinds of file is
// answered with the title and the word of each and asked again, and
// json-records, an alias of content, is taken as the JSON file that holds it.
#[test]
fn test20307_what_stdin_holds_is_asked_again_with_the_words_for_it() {
    use capdag_tuikit::scenario::terminal::{Attached, Session};
    use std::time::Duration;

    let scenarios = Scenarios::bundled();
    let dir = tempfile::tempdir().expect("a working directory");
    let mut command = std::process::Command::new("sh");
    command
        .args(["-c", "echo '[]' | \"$@\"", "sh", env!("CARGO_BIN_EXE_capdag-tuikit"), "--scenarios"])
        .arg(&scenarios.dir)
        .args(["--world", "tables", "--speed", "20", "--", "run", "-", "--to", "yaml", "--dry-run"])
        .current_dir(dir.path())
        .env("TMPDIR", dir.path())
        .env("TERM", "xterm-256color")
        .env_remove("CI");
    let mut session = Session::start(command, Attached::All, 160, 32, None).expect("the command starts");
    session.wait_for("A value for what - holds", Duration::from_secs(60)).expect("what - holds is asked for");
    session.type_bytes(b"ts").expect("it is typed");
    std::thread::sleep(Duration::from_millis(120));
    session.type_bytes(b"\r").expect("and given");
    session
        .wait_for("TypeScript Source (mts) or MPEG Transport Stream: name one, such as mts", Duration::from_secs(60))
        .expect("the kinds are told apart by their words");
    std::thread::sleep(Duration::from_millis(300));
    session.type_bytes(b"json-records").expect("it is typed");
    std::thread::sleep(Duration::from_millis(120));
    session.type_bytes(b"\r").expect("and given");
    let ended = session.finish(Duration::from_secs(60)).expect("the command ends");
    assert!(ended.screen.contains("json2yaml"), "a way from the JSON file is planned:\n{}", ended.screen);
}

// TEST20308: --rank orders the ways of files of unlike types. By intent, the
// default, a way that converts each file as it would be alone comes before a
// shorter one that reads the table as less than it is; by the fewest caps or
// steps, after it.
#[test]
fn test20308_rank_orders_the_ways_of_files_of_unlike_types() {
    let ways = |rank: &[&str]| -> Vec<(String, u64)> {
        let args = [&["run", "people.csv", "towns.tsv", "--to", "json", "--dry-run"], rank].concat();
        let journey = serde_json::from_value(serde_json::json!({
            "title": "ways", "world": "readers", "args": args, "modes": { "json": { "expect": { "exit": 2 } } },
        }))
        .expect("a journey");
        let dir = tempfile::tempdir().expect("a working directory");
        let played = player(Scenarios::bundled())
            .play(&journey, capdag_tuikit::scenario::journey::Mode::Json, dir.path(), None)
            .expect("it is played");
        played
            .stdout
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("a record"))
            .filter(|record| record["offered"] == "more")
            .map(|way| (way["words"].to_string(), way["steps"].as_u64().expect("a number of steps")))
            .collect()
    };
    let intent = ways(&["--rank", "intent"]);
    assert_eq!(ways(&[]), intent, "intent is the default");
    let place = |ways: &[(String, u64)]| {
        let at = |merges: bool| {
            ways.iter()
                .position(|(words, _)| if merges { words.contains("Merge CSV Files into JSON Array") && words.contains("Text List") } else { words.contains("Repair JSON") })
                .unwrap_or_else(|| panic!("both ways are offered: {ways:?}"))
        };
        (at(true), at(false))
    };
    let (merged, mended) = place(&intent);
    assert!(merged < mended, "{intent:?}");
    for rank in ["shortest", "cost"] {
        let ranked = ways(&["--rank", rank]);
        let (merged, mended) = place(&ranked);
        assert!(mended < merged, "by {rank}: {ranked:?}");
    }
}

// TEST24888: a world whose map reaches the whole before its last item has
// ended says what no run does, and is refused, naming the map.
#[tokio::test]
async fn test24888_a_map_whole_before_its_items_ended_is_refused() {
    let bundled = Scenarios::bundled();
    let dir = tempfile::tempdir().expect("a scenarios directory");
    for sub in ["worlds", "journeys", "fabric"] {
        std::fs::create_dir_all(dir.path().join(sub)).unwrap();
    }
    std::fs::copy(bundled.dir.join("fabric/capdag.json"), dir.path().join("fabric/capdag.json")).unwrap();
    let mut world: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(bundled.dir.join("worlds/ordinary.json")).unwrap()).unwrap();
    let signals = world["runs"]["disbind-pdf > summarize-en"]["signals"].as_array_mut().expect("the run's signals");
    let first_end = signals.iter().position(|signal| signal.get("outcomes").is_some()).expect("an item ends");
    signals.insert(first_end, serde_json::json!({ "step": { "step": "summarize-en", "progress": 1.0 } }));
    std::fs::write(dir.path().join("worlds/early.json"), world.to_string()).unwrap();
    let wrong = check(&Scenarios::at(dir.path())).await;
    assert!(
        wrong.iter().any(|line| line.contains("the map 'summarize-en' reaches the whole before its last item")),
        "{wrong:?}"
    );
}
