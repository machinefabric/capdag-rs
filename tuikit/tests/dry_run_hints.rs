//! What a dry run offers a person: every line it prints to type next runs as
//! printed, and the machines it lists come in the order the planner ranks
//! them, played by the capdag-tuikit binary on the ordinary world.
#![cfg(unix)]

mod common;

use common::shell_words;
use capdag_tuikit::scenario::journey::{Journey, Mode};
use capdag_tuikit::scenario::play::{Played, Player};
use capdag_tuikit::scenario::world::Scenarios;
use std::path::Path;

fn player() -> Player {
    Player { exe: env!("CARGO_BIN_EXE_capdag-tuikit").into(), scenarios: Scenarios::bundled(), speed: 20.0 }
}

/// The journey of `args` on `world`, played in `mode` with `keys` at the
/// terminal; what it comes to is held by each test itself.
fn journey(world: &str, args: &[&str], mode: Mode, keys: serde_json::Value) -> Journey {
    let mode = match mode {
        Mode::Plain => "plain",
        Mode::Json => "json",
        Mode::Inline => "inline",
        Mode::FullScreen => "full_screen",
    };
    serde_json::from_value(serde_json::json!({
        "title": format!("capdag {}", args.join(" ")),
        "world": world,
        "args": args,
        "modes": { mode: { "keys": keys, "expect": { "exit": 0 } } },
    }))
    .expect("a journey")
}

/// `args` played on the ordinary world.
fn play(args: &[&str], mode: Mode, keys: serde_json::Value, dir: &Path) -> Played {
    play_on("ordinary", args, mode, keys, dir)
}

fn play_on(world: &str, args: &[&str], mode: Mode, keys: serde_json::Value, dir: &Path) -> Played {
    player()
        .play(&journey(world, args, mode, keys), mode, dir, None)
        .unwrap_or_else(|e| panic!("capdag {} could not be played on {world}: {e}", args.join(" ")))
}

/// The commands printed for a person to type next: the text after a line's
/// label, `Make one: capdag …`, `hint: run the recommended one: capdag …`.
fn hints(shown: &str) -> Vec<String> {
    shown
        .lines()
        .filter_map(|line| line.split_once(": capdag "))
        .map(|(_, rest)| format!("capdag {}", rest.trim()))
        .collect()
}

/// Run `hint`, a capdag command line, as a person types it: on pipes; and
/// where it stops only because a choice is open and nobody can be asked, at
/// a terminal, where the first of what it offers is taken.
fn runs_as_printed(hint: &str, dir: &Path) {
    let words = shell_words(hint);
    assert_eq!(words[0], "capdag", "{hint}");
    let args: Vec<&str> = words[1..].iter().map(String::as_str).collect();
    let plain = play(&args, Mode::Plain, serde_json::json!([]), dir);
    if plain.code == Some(0) {
        return;
    }
    assert!(
        plain.code == Some(2) && plain.shown.contains("nobody can be asked"),
        "the hint `{hint}` runs as printed: it exited {:?}\n--- stdout ---\n{}\n--- stderr ---\n{}",
        plain.code,
        plain.stdout,
        plain.shown
    );
    let asked = play(
        &args,
        Mode::Inline,
        serde_json::json!([{ "wait": "Enter choose" }, { "press": "Enter" }]),
        dir,
    );
    assert_eq!(asked.code, Some(0), "the hint `{hint}` runs at a terminal, the first choice taken\n{}", asked.shown);
}

// TEST23349: every command capdag prints for a person to type next runs as
// printed. What a PDF can become is a row for each short name, and the line
// that makes the first runs. Asked for text, which several ways make, with
// nobody to ask, a dry run settles on none: nothing is on stdout, where a
// machine would be, it exits 2, and the line it recommends runs on the same
// file.
#[test]
fn test23349_every_hint_a_dry_run_prints_runs_as_printed() {
    let dir = tempfile::tempdir().expect("a working directory");
    let targets = play(&["run", "report.pdf", "--dry-run"], Mode::Plain, serde_json::json!([]), dir.path());
    assert_eq!(targets.code, Some(0), "{}", targets.shown);
    assert!(!targets.stdout.contains("media:"), "no URN is read in the list\n{}", targets.stdout);
    let printed = hints(&targets.shown);
    assert_eq!(printed.len(), 1, "one line to type next\n{}", targets.shown);
    let own = tempfile::tempdir().expect("a working directory");
    runs_as_printed(&printed[0], own.path());

    let ways = play(&["run", "report.pdf", "--to", "txt", "--dry-run"], Mode::Plain, serde_json::json!([]), dir.path());
    assert_eq!(ways.code, Some(2), "{}", ways.shown);
    assert_eq!(ways.stdout, "", "what is kept in a file is a machine, or nothing");
    let printed = hints(&ways.shown);
    assert_eq!(printed.len(), 1, "the line that runs the recommended way\n{}", ways.shown);
    let own = tempfile::tempdir().expect("a working directory");
    let run = play(&shell_words(&printed[0])[1..].iter().map(String::as_str).collect::<Vec<_>>(), Mode::Plain, serde_json::json!([]), own.path());
    assert_eq!(run.code, Some(0), "the recommended way runs, asking nothing: {}\n{}", printed[0], run.shown);
}

/// The notation of the machine a `--json` dry run lists first.
fn first_listed(played: &Played) -> String {
    let records: Vec<serde_json::Value> = played
        .stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap_or_else(|e| panic!("a JSON line ({e}): {line}")))
        .collect();
    let first = records
        .iter()
        .find(|r| r["type"] == "machine" && r["index"] == 1)
        .unwrap_or_else(|| panic!("machines are listed\n{}", played.stdout));
    first["notation"].as_str().expect("a machine has its notation").to_string()
}

// TEST23350: a plan ends on a file type, whatever `--to` names: the machines
// that make JSON of a CSV, `--to json` (JSON content of any shape) and
// `--to json-records` (a JSON list of records), each save the JSON they make
// as a file, and none ends on JSON content no file holds, such as the CSV's
// text repaired as JSON.
// The CSV is named by its alias, or by none, never by its title.
#[test]
fn test23350_a_csv_to_json_saves_every_machines_json_as_a_file() {
    let dir = tempfile::tempdir().expect("a working directory");
    let value = play_on("tables", &["run", "people.csv", "--to", "json", "--dry-run"], Mode::Json, serde_json::json!([]), dir.path());
    assert_eq!(value.code, Some(2), "several ways, and nobody to ask\n{}", value.shown);
    let records =
        play_on("tables", &["run", "people.csv", "--to", "json-records", "--dry-run"], Mode::Json, serde_json::json!([]), dir.path());
    assert_eq!(records.code, Some(2), "several ways, and nobody to ask\n{}", records.shown);

    for (to, played) in [("json", &value), ("json-records", &records)] {
        let machines: Vec<String> = played
            .stdout
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("a JSON line"))
            .filter(|r| r["type"] == "machine")
            .map(|r| r["notation"].as_str().expect("a machine has its notation").to_string())
            .collect();
        assert!(!machines.is_empty(), "--to {to} lists machines\n{}", played.stdout);
        for notation in &machines {
            // JSON content becomes a file only through a save; what a step
            // after the save does keeps it the file it is.
            assert!(
                notation.contains("save"),
                "--to {to}: every machine saves its JSON as a file: {notation}\n{}",
                played.stdout
            );
        }
        assert!(
            !first_listed(played).ends_with("-> repair-json -> (output=json)]"),
            "--to {to}: repairing the text as JSON gives content no file holds, so it is no machine's end"
        );
    }
    for played in [&value, &records] {
        let input = played
            .stdout
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("a JSON line"))
            .find(|r| r["type"] == "input")
            .unwrap_or_else(|| panic!("the CSV is an input record\n{}", played.stdout));
        assert!(
            input["alias"].is_null() || !input["alias"].as_str().unwrap_or("").contains(", "),
            "the CSV is named by an alias or by none, not by its title: {input}"
        );
    }
}

// TEST24406: a way downloads only what no cartridge on this machine provides,
// and says how much. With the PDF cartridge installed from the registry and
// nothing bundled, the way that renders a PDF's pages needs no download, in
// the list and in the JSON alike; the way that renders its text says the size
// of the cartridge it needs; and a way whose cartridge the registry has no
// build of for this machine is not offered, and is in the JSON with why.
#[test]
fn test24406_a_way_says_what_it_downloads_and_one_that_cannot_run_is_not_offered() {
    let dir = tempfile::tempdir().expect("a working directory");
    let records = |to: &str| -> Vec<serde_json::Value> {
        let played = play_on("installed", &["run", "report.pdf", "--to", to, "--dry-run"], Mode::Json, serde_json::json!([]), dir.path());
        played
            .stdout
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap_or_else(|e| panic!("a JSON line ({e}): {line}")))
            .filter(|r| r["type"] == "machine")
            .collect()
    };
    let way = |listed: &[serde_json::Value], notation: &str| -> serde_json::Value {
        listed.iter().find(|r| r["notation"] == notation).unwrap_or_else(|| panic!("{notation} is among {listed:#?}")).clone()
    };

    let png = records("png");
    let pages = way(&png, "[(input=pdf) -> pdf2png -> (output=png)]");
    assert_eq!((&pages["downloads"], &pages["download_bytes"]), (&serde_json::json!(false), &serde_json::json!(0)), "{pages}");
    let text = way(&png, "[(input=pdf) -> disbind-pdf -> (output=txt)]\n[(input=txt) -> render-txt2png -> (output=png)]");
    assert_eq!((&text["downloads"], &text["download_bytes"]), (&serde_json::json!(true), &serde_json::json!(48_000_000)), "{text}");

    let txt = records("txt");
    let described = way(&txt, "[(input=pdf) -> pdf2png -> (output=png)]\n[(input=png) -> describe-image-mlx -> (output=txt)]");
    assert_eq!(described["offered"], "left out", "{described}");
    assert!(described["reason"].as_str().is_some_and(|why| why.contains("mlxcartridge")), "it says why: {described}");
    assert!(described["index"].is_null(), "{described}");

    let shown = play_on("installed", &["-v", "run", "report.pdf", "--to", "png", "--dry-run"], Mode::Plain, serde_json::json!([]), dir.path());
    assert_eq!(shown.code, Some(2), "{}", shown.shown);
    assert!(shown.shown.contains("Extract Text from PDF Pages, then Render Text Page Image"), "{}", shown.shown);
    assert!(shown.shown.contains("2 steps · downloads txtcartridge, 48 MB"), "{}", shown.shown);
    assert!(!shown.shown.contains("MLX"), "a way that cannot run here is not listed\n{}", shown.shown);
}
