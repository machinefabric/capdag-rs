//! What a dry run offers a person: every line it prints to type next runs as
//! printed, and the machines it lists come in the order the planner ranks
//! them, played by the capdag-tuikit binary on the ordinary world.
#![cfg(unix)]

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

/// The words of a line as a POSIX shell reads them: bare words, and words in
/// single quotes, `'\''` putting a quote inside one, as capdag quotes them.
fn shell_words(line: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                let word = word.get_or_insert_with(String::new);
                for q in chars.by_ref() {
                    if q == '\'' {
                        break;
                    }
                    word.push(q);
                }
            }
            '\\' => word.get_or_insert_with(String::new).extend(chars.next()),
            c if c.is_whitespace() => words.extend(word.take()),
            c => word.get_or_insert_with(String::new).push(c),
        }
    }
    words.extend(word);
    words
}

/// The commands a dry run printed for a person to type next: the text after
/// a line's label, `<label>:  capdag …` or `<label>: echo …`.
fn hints(shown: &str) -> Vec<String> {
    shown
        .lines()
        .filter_map(|line| line.split_once(':'))
        .map(|(_, rest)| rest.trim().to_string())
        .filter(|command| command.starts_with("capdag ") || command.starts_with("echo "))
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
        plain.code == Some(2) && plain.shown.contains("nobody to ask"),
        "the hint `{hint}` runs as printed: it exited {:?}\n--- stdout ---\n{}\n--- stderr ---\n{}",
        plain.code,
        plain.stdout,
        plain.shown
    );
    let asked = play(
        &args,
        Mode::Inline,
        serde_json::json!([{ "wait": "Choose" }, { "press": "Enter" }]),
        dir,
    );
    assert_eq!(asked.code, Some(0), "the hint `{hint}` runs at a terminal, the first choice taken\n{}", asked.shown);
}

// TEST23349: every command a dry run prints for a person to type next runs as
// printed. What a PDF can become names each target by the alias `--to` takes,
// and its two lines, listing the machines that make one and making one, run;
// the machines that make text of it name the first of them, which runs on the
// same file, and kept in a file by the line that keeps it, runs from there.
#[test]
fn test23349_every_hint_a_dry_run_prints_runs_as_printed() {
    let dir = tempfile::tempdir().expect("a working directory");
    let targets = play(&["run", "report.pdf", "--dry-run"], Mode::Plain, serde_json::json!([]), dir.path());
    assert_eq!(targets.code, Some(0), "{}", targets.shown);
    let printed = hints(&targets.shown);
    assert_eq!(printed.len(), 2, "two lines to type next\n{}", targets.shown);
    // Each hint runs where nothing else has run: two machines may write
    // files of one name, and a run refuses to overwrite what it did not write.
    for hint in &printed {
        let own = tempfile::tempdir().expect("a working directory");
        runs_as_printed(hint, own.path());
    }

    let machines = play(&["run", "report.pdf", "--to", "txt", "--dry-run"], Mode::Plain, serde_json::json!([]), dir.path());
    assert_eq!(machines.code, Some(0), "{}", machines.shown);
    let printed = hints(&machines.shown);
    assert_eq!(printed.len(), 2, "a line that runs the first machine, and one that keeps it\n{}", machines.shown);
    let own = tempfile::tempdir().expect("a working directory");
    runs_as_printed(&printed[0], own.path());
    let keep = shell_words(&printed[1]);
    assert_eq!(keep.len(), 4, "echo <machine> > <file>: {}", printed[1]);
    assert_eq!((keep[0].as_str(), keep[2].as_str()), ("echo", ">"), "{}", printed[1]);
    // Kept where nothing has run yet, so its result is the only one written.
    let fresh = tempfile::tempdir().expect("a working directory");
    let kept = std::process::Command::new("sh")
        .arg("-c")
        .arg(&printed[1])
        .current_dir(fresh.path())
        .status()
        .expect("sh runs the line that keeps the machine");
    assert!(kept.success(), "{}", printed[1]);
    let file = &keep[3];
    let from_file = play(&["run", file, "report.pdf"], Mode::Plain, serde_json::json!([]), fresh.path());
    assert_eq!(from_file.code, Some(0), "the kept machine runs from {file}\n{}", from_file.shown);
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
    let value = play(&["run", "people.csv", "--to", "json", "--dry-run"], Mode::Json, serde_json::json!([]), dir.path());
    assert_eq!(value.code, Some(0), "{}", value.shown);
    let records =
        play(&["run", "people.csv", "--to", "json-records", "--dry-run"], Mode::Json, serde_json::json!([]), dir.path());
    assert_eq!(records.code, Some(0), "{}", records.shown);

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

/// The machines a `--json` dry run lists, each as its notation and whether it
/// needs a cartridge download.
fn listed_downloads(played: &Played) -> Vec<(String, bool)> {
    played
        .stdout
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap_or_else(|e| panic!("a JSON line ({e}): {line}")))
        .filter(|r| r["type"] == "machine")
        .map(|r| {
            (
                r["notation"].as_str().expect("a machine has its notation").to_string(),
                r["downloads"].as_bool().expect("a machine says whether it needs a download"),
            )
        })
        .collect()
}

// TEST24406: a planned machine needs a cartridge download only when a cap it
// runs has no cartridge on this machine. With the PDF cartridge installed
// from the registry and nothing bundled, the machine that renders a PDF's
// pages with pdf2png, and the one that takes its text with disbind-pdf, need
// no download, in the listing and in the JSON alike; the machine that renders
// that text with render-txt2png, which no cartridge here provides, still does.
#[test]
fn test24406_a_cap_an_installed_cartridge_provides_needs_no_download() {
    let dir = tempfile::tempdir().expect("a working directory");
    let downloads = |to: &str| -> Vec<(String, bool)> {
        let played = play_on("installed", &["run", "report.pdf", "--to", to, "--dry-run"], Mode::Json, serde_json::json!([]), dir.path());
        assert_eq!(played.code, Some(0), "--to {to}\n{}", played.shown);
        listed_downloads(&played)
    };
    let needs_download = |listed: &[(String, bool)], notation: &str| -> bool {
        listed
            .iter()
            .find(|(listed, _)| listed == notation)
            .unwrap_or_else(|| panic!("{notation} is listed: {listed:?}"))
            .1
    };

    let png = downloads("png");
    assert!(
        !needs_download(&png, "[(input=pdf) -> pdf2png -> (output=png)]"),
        "the installed pdfcartridge runs pdf2png: {png:?}"
    );
    assert!(
        needs_download(&png, "[(input=pdf) -> disbind-pdf -> (output=txt)]\n[(input=txt) -> render-txt2png -> (output=png)]"),
        "no cartridge here runs render-txt2png: {png:?}"
    );
    let txt = downloads("txt");
    assert!(
        !needs_download(&txt, "[(input=pdf) -> disbind-pdf -> (output=txt)]"),
        "the installed pdfcartridge runs disbind-pdf: {txt:?}"
    );

    let shown = play_on("installed", &["run", "report.pdf", "--to", "png", "--dry-run"], Mode::Plain, serde_json::json!([]), dir.path());
    assert_eq!(shown.code, Some(0), "{}", shown.shown);
    let lines: Vec<&str> = shown.stdout.lines().collect();
    let at = lines
        .iter()
        .position(|line| line.trim() == "[(input=pdf) -> pdf2png -> (output=png)]")
        .unwrap_or_else(|| panic!("the pdf2png machine is listed\n{}", shown.stdout));
    assert!(
        at > 0 && lines[at - 1].trim().ends_with("1 step"),
        "the pdf2png machine is said to be one step and nothing more\n{}",
        shown.stdout
    );
}
