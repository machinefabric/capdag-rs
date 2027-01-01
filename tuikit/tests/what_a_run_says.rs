//! What a run says it downloads and shows it downloading, and what a command
//! line stopped before its run says. Played by the capdag-tuikit binary on a
//! world whose cartridges and model are all still to be downloaded.
#![cfg(unix)]

use capdag_tuikit::scenario::journey::{Journey, Mode};
use capdag_tuikit::scenario::play::{Played, Player};
use capdag_tuikit::scenario::world::Scenarios;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const SUMMARIZE: &str = "[(notes, for=\"a reader in a hurry\") -> summarize-en -> summary]";
const SPEC: &str = "hf:unsloth/Qwen3-4B-Instruct-2507-GGUF?include=Qwen3-4B-Instruct-2507-Q4_K_M.gguf";

fn play(world: &str, args: &[&str], mode: Mode, dir: &Path) -> Played {
    play_at(20.0, world, args, mode, dir)
}

fn play_at(speed: f64, world: &str, args: &[&str], mode: Mode, dir: &Path) -> Played {
    let journey: Journey = serde_json::from_value(serde_json::json!({
        "title": format!("capdag {}", args.join(" ")),
        "world": world,
        "args": args,
        "modes": { "plain": { "expect": { "exit": 0 } }, "json": { "expect": { "exit": 0 } } },
    }))
    .expect("a journey");
    Player { exe: env!("CARGO_BIN_EXE_capdag-tuikit").into(), scenarios: Scenarios::bundled(), speed }
        .play(&journey, mode, dir, None)
        .unwrap_or_else(|e| panic!("capdag {} could not be played: {e}", args.join(" ")))
}

fn records(played: &Played) -> Vec<serde_json::Value> {
    played.stdout.lines().map(|line| serde_json::from_str(line).unwrap_or_else(|e| panic!("a JSON line ({e}): {line}"))).collect()
}

// TEST20324: a way that uses a model says, before it runs, all it downloads:
// the step's cartridge, the one that runs the model, and the model, each with
// its size; so does its record.
#[test]
fn test20324_a_way_says_its_model_and_what_runs_it_before_it_runs() {
    let dir = tempfile::tempdir().unwrap();
    let args = ["-v", "run", "report.pdf", "--to", "txt", "--dry-run"];
    let shown = play("models", &args, Mode::Plain, dir.path());
    let whole = "uses a model · downloads 3.5 GB: datacartridge 24 MB, ggufcartridge 962 MB, the model unsloth/Qwen3-4B-Instruct-2507-GGUF 2.5 GB";
    assert!(shown.shown.contains(whole), "{}", shown.shown);
    let listed = records(&play("models", &args[1..], Mode::Json, dir.path()));
    let way = listed.iter().find(|r| r["type"] == "machine" && r["model"] == true).unwrap_or_else(|| panic!("{listed:#?}"));
    assert_eq!(way["download_bytes"], 24_000_000u64 + 962_000_000 + 2_497_281_312);
    assert_eq!(
        way["download"],
        serde_json::json!([
            { "cartridge": "datacartridge", "bytes": 24_000_000 },
            { "cartridge": "ggufcartridge", "bytes": 962_000_000 },
            { "model": SPEC, "bytes": 2_497_281_312u64 },
        ])
    );
}

// TEST20325: a run whose step has a model downloaded shows the download to its
// end, in plain lines and in records, with its size, the file, how much of how
// much and the pace.
#[test]
fn test20325_a_run_shows_its_model_coming_to_the_end() {
    let dir = tempfile::tempdir().unwrap();
    let args = ["run", SUMMARIZE, "notes.txt", "-o", "out"];
    let shown = play("models", &args, Mode::Plain, dir.path());
    assert_eq!(shown.code, Some(0), "{}", shown.shown);
    let lines: Vec<&str> = shown.shown.lines().filter(|line| line.contains(SPEC)).collect();
    assert_eq!(
        lines,
        [
            format!("Downloading {SPEC} · 2.5 GB"),
            format!("Downloading {SPEC} · 25% · Qwen3-4B-Instruct-2507-Q4_K_M.gguf: 624 MB of 2.5 GB, 48 MB/s"),
            format!("Downloaded {SPEC}"),
        ],
        "{}",
        shown.shown
    );
    let dir = tempfile::tempdir().unwrap();
    let told = records(&play("models", &args, Mode::Json, dir.path()));
    let states: Vec<(&str, f64)> = told
        .iter()
        .filter(|r| r["type"] == "download" && r["model"] == SPEC)
        .map(|r| (r["state"].as_str().unwrap(), r["progress"].as_f64().unwrap()))
        .collect();
    assert_eq!(states, [("coming", 0.0), ("coming", 0.25), ("coming", 0.5), ("coming", 1.0), ("downloaded", 1.0)]);
}

// TEST20331: under --json a command that answers a question prints the answer
// alone on stdout, however long the network takes: that it waits is a record on
// stderr. A run's records are all on stdout, that one among them.
#[test]
fn test20331_an_answer_is_alone_on_stdout() {
    let dir = tempfile::tempdir().unwrap();
    let types = |text: &str| -> Vec<String> {
        text.lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .map(|record| record["type"].as_str().unwrap_or_default().to_string())
            .collect()
    };
    for (args, answer) in [
        (vec!["info", "summarize-en"], "cap"),
        (vec!["run", "report.pdf", "--to", "txt", "--dry-run"], "input"),
    ] {
        let played = play_at(1.0, "models", &args, Mode::Json, dir.path());
        let answered = types(&played.stdout);
        assert_eq!(answered.first().map(String::as_str), Some(answer), "{args:?}: {}", played.stdout);
        assert!(!answered.contains(&"fetching".to_string()), "{args:?}: {}", played.stdout);
        assert!(types(&played.shown).contains(&"fetching".to_string()), "{args:?}: {}", played.shown);
    }
    let ran = play_at(1.0, "models", &["run", SUMMARIZE, "notes.txt", "-o", "out"], Mode::Json, dir.path());
    assert!(types(&ran.stdout).contains(&"fetching".to_string()), "{}", ran.stdout);
}

// TEST20326: a Ctrl-C before the run has begun ends the command at once with one
// line that says it was stopped and that nothing was written, as a record too
// under --json, and exits 130.
#[test]
fn test20326_an_interrupt_before_the_run_says_so() {
    for json in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_capdag-tuikit"));
        command.arg("--scenarios").arg(&Scenarios::bundled().dir).args(["--world", "ordinary", "--"]);
        if json {
            command.arg("--json");
        }
        // The run waits for its input on stdin, which never comes: it is not
        // begun.
        let mut child = command
            .args(["run", SUMMARIZE, "--input", "notes=-"])
            .current_dir(dir.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("the command starts");
        let _open = child.stdin.take();
        std::thread::sleep(Duration::from_secs(2));
        assert!(child.try_wait().unwrap().is_none(), "it is waiting for its input");
        assert!(Command::new("kill").args(["-INT", &child.id().to_string()]).status().unwrap().success());
        let since = Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if since.elapsed() > Duration::from_secs(10) {
                let _ = child.kill();
                panic!("one Ctrl-C did not end it");
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let (mut out, mut err) = (String::new(), String::new());
        child.stdout.take().unwrap().read_to_string(&mut out).unwrap();
        child.stderr.take().unwrap().read_to_string(&mut err).unwrap();
        const SAID: &str = "stopped before the run began: nothing was written";
        assert_eq!((status.code(), err.lines().last()), (Some(130), Some(SAID)), "{err}");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        if json {
            let record: serde_json::Value = serde_json::from_str(out.lines().last().unwrap()).unwrap();
            assert_eq!((&record["problem"], &record["exit"]), (&SAID.into(), &130.into()));
        }
    }
}

// TEST25306: with --offline, a run that needs what a refused cartridge of the registry
// provides names that cartridge, why it is not used and where it is: as the one that
// provides it, where the registry's list is kept here, and as one that may, where none
// is. It never says that no cartridge here provides it.
#[test]
fn test25306_offline_a_run_names_the_installed_cartridge_it_cannot_use() {
    let root = tempfile::tempdir().unwrap();
    let scenarios = root.path().join("scenarios");
    std::fs::create_dir_all(scenarios.join("worlds")).unwrap();
    let bundled = Scenarios::bundled().dir;
    std::os::unix::fs::symlink(bundled.join("fabric"), scenarios.join("fabric")).unwrap();
    for (listed, says) in [
        (true, ["error: the installed pdfcartridge cannot be used", "pdfcartridge 0.9.1 provides disbind-pdf. it was built for another capdag"]),
        (false, ["error: nothing in use here provides disbind-pdf", "the installed pdfcartridge 0.9.1 may, and is not used. it was built for another capdag"]),
    ] {
        let world = serde_json::json!({
            "description": "One cartridge of the registry, which is refused",
            "fabric": "capdag.json",
            "cartridge_registry": "https://cartridges.capdag.com",
            "refused": [{ "id": "pdfcartridge", "version": "0.9.1", "reason": "it was built for another capdag" }],
            "store": if listed { serde_json::json!([{ "id": "pdfcartridge", "version": "1.42.0", "caps": ["disbind-pdf"] }]) } else { serde_json::json!([]) },
            "files": { "report.pdf": "%PDF-1.7 a report of three pages\n" },
        });
        std::fs::write(scenarios.join("worlds/refused.json"), world.to_string()).unwrap();
        let args = ["--offline", "run", "[in -> disbind-pdf -> out]", "report.pdf"];
        let journey: Journey = serde_json::from_value(serde_json::json!({
            "title": "capdag --offline run", "world": "refused", "args": args, "modes": { "plain": { "expect": { "exit": 1 } } },
        }))
        .expect("a journey");
        let dir = tempfile::tempdir().unwrap();
        let played = Player { exe: env!("CARGO_BIN_EXE_capdag-tuikit").into(), scenarios: Scenarios::at(&scenarios), speed: 20.0 }
            .play(&journey, Mode::Plain, dir.path(), None)
            .expect("it is played");
        assert_eq!(played.code, Some(1), "{}", played.shown);
        for line in says {
            assert!(played.shown.contains(line), "{line}\n{}", played.shown);
        }
        assert!(!played.shown.contains("is provided by no cartridge here"), "{}", played.shown);
    }
}
