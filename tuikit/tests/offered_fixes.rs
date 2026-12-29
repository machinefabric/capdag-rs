//! What a refusal offers runs: a name that is none, a typo away from one that
//! is, and a value given where it does not go, each said with the line that
//! puts it right, in text and under `--json`; and that line, run as printed,
//! does what was meant. Played on the ordinary world, which has a cartridge
//! registry, models on this machine and live sources.
#![cfg(unix)]

mod common;

use capdag_tuikit::scenario::journey::{Journey, Mode};
use capdag_tuikit::scenario::play::{Played, Player};
use capdag_tuikit::scenario::world::Scenarios;
use common::shell_words;
use std::path::Path;

fn play(args: &[&str], dir: &Path) -> Played {
    let journey: Journey = serde_json::from_value(serde_json::json!({
        "title": format!("capdag {}", args.join(" ")),
        "world": "ordinary",
        "args": args,
        "modes": { "plain": { "expect": { "exit": 0 } } },
    }))
    .expect("a journey");
    Player { exe: env!("CARGO_BIN_EXE_capdag-tuikit").into(), scenarios: Scenarios::bundled(), speed: 20.0 }
        .play(&journey, Mode::Plain, dir, None)
        .unwrap_or_else(|e| panic!("capdag {} could not be played: {e}", args.join(" ")))
}

fn said(played: &Played) -> String {
    format!("exit {:?}\n--- stdout ---\n{}\n--- shown ---\n{}", played.code, played.stdout, played.shown)
}

/// `args`, refused in text and under `--json` with the same problem and with
/// `hint`, where `capdag` in the hint is `capdag --json` under `--json`, as
/// the line was typed. Nothing is on stdout in text, and one record is under
/// `--json`. A machine that does not resolve ends 1, and every other line 2.
fn refused(args: &[&str], problem: &str, hint: &str, dir: &Path) {
    let exit = if problem.starts_with("there is no capability named ") { 1 } else { 2 };
    let plain = play(args, dir);
    assert_eq!(plain.code, Some(exit), "{}", said(&plain));
    assert_eq!(plain.stdout, "", "{}", said(&plain));
    assert!(plain.shown.contains(&format!("error: {problem}\n")), "{}", said(&plain));
    assert!(plain.shown.ends_with(&format!("hint: {hint}\n")), "the hint is\n{hint}\n{}", said(&plain));

    let json = play(&[&["--json"], args].concat(), dir);
    assert_eq!(json.code, Some(exit), "{}", said(&json));
    let record: serde_json::Value =
        serde_json::from_str(&json.stdout).unwrap_or_else(|e| panic!("the refusal is one record: {e}\n{}", said(&json)));
    assert_eq!(record["type"], "error", "{record}");
    assert_eq!(record["problem"], problem, "{record}");
    assert_eq!(record["hint"], hint.replace("capdag ", "capdag --json "), "{record}");
    assert_eq!(record["exit"], exit, "{record}");
}

/// A line a refusal offered, run as printed.
fn run_offered(line: &str, dir: &Path) -> Played {
    let words = shell_words(line);
    assert_eq!(words[0], "capdag", "{line}");
    play(&words[1..].iter().map(String::as_str).collect::<Vec<_>>(), dir)
}

fn dir() -> tempfile::TempDir {
    tempfile::tempdir().expect("a working directory")
}

// TEST24728: `cartridge install` of a name that is none is said with the name
// it is a typo of: a cartridge of the registry, one bundled with capdag, and a
// capability a cartridge provides; each line offered runs. A capability no
// cartridge provides is not offered, however near, and nothing near is
// answered with the lists.
#[test]
fn test24728_a_mistyped_cartridge_to_install_is_offered_as_spelt() {
    let dir = dir();
    for (typed, meant, installs) in [
        ("imagecartrigde", "imagecartridge", "Installed and verified imagecartridge"),
        ("pdfcartrigde", "pdfcartridge", "pdfcartridge 1.42.0 is bundled with capdag: nothing to install"),
        ("pdf2pgn", "pdf2png", "pdf2png is provided by pdfcartridge 1.42.0, bundled with capdag: nothing to install"),
    ] {
        let line = format!("capdag cartridge install {meant}");
        refused(
            &["cartridge", "install", typed],
            &format!("'{typed}': nothing of that name: see capdag caps, capdag cartridge list"),
            &format!("did you mean {meant}: {line}"),
            dir.path(),
        );
        let installed = run_offered(&line, dir.path());
        assert_eq!(installed.code, Some(0), "{}", said(&installed));
        assert!(installed.shown.contains(installs), "{}", said(&installed));
    }

    // flac2wav is a capability of the fabric, and no cartridge of this world
    // provides it.
    let known = play(&["info", "flac2wav"], dir.path());
    assert_eq!(known.code, Some(0), "{}", said(&known));
    for nothing in ["flac2vaw", "nosuchthing"] {
        let run = play(&["cartridge", "install", nothing], dir.path());
        assert_eq!(run.code, Some(2), "{}", said(&run));
        assert!(
            run.shown.ends_with("hint: see the cartridges with: capdag cartridge list; find a capability with: capdag caps\n"),
            "{}",
            said(&run)
        );
    }
}

// TEST24729: `model remove` of a well-formed spec this machine has no model of
// is said with the listed one it is a typo of, by its repository where the
// spec names no files and by its whole spec where it does; the line offered
// removes it. With none near, no name is offered, and the hint is where the
// models are listed.
#[test]
fn test24729_a_mistyped_model_to_remove_is_offered_as_listed() {
    let dir = dir();
    let repository = "hf:unsloth/Qwen3-4B-Instruct-2507-GGUF";
    let file = "?include=Qwen3-4B-Instruct-2507-Q4_K_M.gguf";
    for (typed, meant, written) in [
        ("hf:unsloth/Qwen3-4B-Instruct-2507-GUFG".to_string(), repository.to_string(), repository.to_string()),
        (format!("{repository}{}", file.replace("Q4_K_M", "Q4_K_N")), format!("{repository}{file}"), format!("'{repository}{file}'")),
    ] {
        let line = format!("capdag model remove {written}");
        refused(
            &["model", "remove", &typed],
            &format!("'{typed}': this machine has no model of that spec: see capdag model list"),
            &format!("did you mean {meant}: {line}"),
            dir.path(),
        );
        let removed = run_offered(&line, dir.path());
        assert_eq!(removed.code, Some(0), "{}", said(&removed));
        assert!(removed.shown.contains(&format!("Removed {meant}")), "{}", said(&removed));
    }

    let far = play(&["model", "remove", "hf:nobody/nothing"], dir.path());
    assert_eq!(far.code, Some(2), "{}", said(&far));
    assert_eq!(
        far.shown, "error: 'hf:nobody/nothing': this machine has no model of that spec: see capdag model list\n\
         hint: see the models on this machine: capdag model list\n",
        "no model is named"
    );
}

/// A machine whose one input takes what a microphone gives. No cartridge of
/// this world provides its step, so a line that gives it what it takes comes
/// to that, and opens no device.
const RECORD: &str = "[mic -> encode-audio-frames-wav -> out]";
const MICROPHONE: &str = "media:audio;live;microphone";

fn takes_the_microphone(line: &str, dir: &Path) {
    let run = run_offered(line, dir);
    assert_eq!(run.code, Some(1), "{}", said(&run));
    assert!(
        run.shown.starts_with("error: the run needs a cartridge no registry provides\n"),
        "the live source is taken, and what is left is the cartridge: {}",
        said(&run)
    );
}

// TEST24730: a live source given by position beside a machine is said with the
// input that takes what it gives, and the line that names it to that input,
// which the machine takes.
#[test]
fn test24730_a_live_source_by_position_is_offered_by_name() {
    let dir = dir();
    let line = format!("capdag run '{RECORD}' --live 'mic={MICROPHONE}'");
    refused(
        &["run", RECORD, MICROPHONE],
        &format!("{MICROPHONE}: a live source beside a machine is given by name, to an input that takes what it gives"),
        &format!("to mic: {line}"),
        dir.path(),
    );
    takes_the_microphone(&line, dir.path());
}

// TEST24731: a live source the fabric does not define is said with the one it
// is a typo of, and the line with it, which the machine takes.
#[test]
fn test24731_a_mistyped_live_source_is_offered_as_spelt() {
    let dir = dir();
    let line = format!("capdag run '{RECORD}' --live 'mic={MICROPHONE}'");
    refused(
        &["run", RECORD, "--live", "mic=media:audio;live;micropohne"],
        "media:audio;live;micropohne: the fabric defines no live source of that name",
        &format!("did you mean {MICROPHONE}: {line}"),
        dir.path(),
    );
    takes_the_microphone(&line, dir.path());
}

// TEST24741: this release has no camera, and a line that names one says so, and
// to give a recorded file instead: beside a machine, under a machine's input, planned from, near
// a typo of it, on the machine made for it given nothing, and in what `info`
// says of it. No refusal offers it or names it as a choice.
#[test]
fn test24741_a_camera_is_refused_as_not_in_this_release() {
    let dir = dir();
    const NO_CAMERA: &str = "this release has no camera";
    const WEBCAM: &str = "media:image;live;webcam";
    const FRAMES: &str = "[cam -> video-frames-to-png -> frames]";
    let given = format!("cam={WEBCAM}");
    for args in [vec!["run", FRAMES, "--live", &given], vec!["run", FRAMES, WEBCAM], vec!["run", WEBCAM, "--to", "png"]] {
        let run = play(&args, dir.path());
        assert_eq!(run.code, Some(2), "{args:?}: {}", said(&run));
        assert_eq!(run.shown, format!("error: {WEBCAM}: {NO_CAMERA}\nhint: give the run a file recorded beforehand instead\n"), "{args:?}");
    }

    let typo = play(&["run", FRAMES, "--live", "cam=media:image;live;webcma"], dir.path());
    assert_eq!(typo.code, Some(2), "{}", said(&typo));
    assert!(!typo.shown.contains("webcam"), "a camera is not offered: {}", said(&typo));

    std::fs::write(dir.path().join("frames.machine"), format!("{FRAMES}\n")).unwrap();
    for machine in [FRAMES, "frames.machine"] {
        let kept = play(&["run", machine], dir.path());
        assert_eq!(kept.code, Some(1), "{}", said(&kept));
        assert!(
            kept.shown.starts_with(&format!("error: nothing can be given to the input cam: {NO_CAMERA}\n")),
            "{}",
            said(&kept)
        );
    }

    let planned = play(&["run", "-", "--from", "media:image;video-frame", "--to", "png"], dir.path());
    assert_eq!(planned.code, Some(2), "{}", said(&planned));
    assert!(planned.shown.contains(NO_CAMERA), "{}", said(&planned));

    let info = play(&["info", WEBCAM], dir.path());
    assert_eq!(info.code, Some(0), "{}", said(&info));
    assert!(info.stdout.contains(&format!("Nothing runs on it: {NO_CAMERA}.")), "{}", said(&info));
}

// TEST24732: a step option the machine does not leave to the run: a typo of
// the one it leaves, or another name where it leaves one, is said with the
// line that gives that one, which runs; one a step has a default for, or that
// the machine sets, is said with where it is written, and written there it
// runs.
#[test]
fn test24732_an_option_not_left_to_the_run_is_said_with_where_it_goes() {
    let dir = dir();
    let summarize = "[doc -> summarize-en -> s]";
    let says = "--arg names no step option the machine leaves to the run: see capdag run <machine> --explain";
    let line = format!("capdag run '{summarize}' notes.txt --arg for=children");
    for (typed, why) in [("fro", "did you mean for"), ("criterion", "its one is for")] {
        refused(
            &["run", summarize, "notes.txt", "--arg", &format!("{typed}=children")],
            &format!("'{typed}': {says}"),
            &format!("{why}: {line}"),
            dir.path(),
        );
    }
    let run = run_offered(&line, dir.path());
    assert_eq!(run.code, Some(0), "{}", said(&run));

    for (machine, file, option) in [
        ("[doc -> disbind-pdf -> pages]", "report.pdf", "index-range"),
        ("[(doc, index-range=\"1-2\") -> disbind-pdf -> pages]", "report.pdf", "index-range"),
        ("[(doc, for=\"adults\") -> summarize-en -> s]", "notes.txt", "for"),
    ] {
        refused(
            &["run", machine, file, "--arg", &format!("{option}=1-2")],
            &format!("'{option}': {says}"),
            &format!(
                "an option a step has a default for, or may go without, is written in the machine: [(<input>, {option}=<value>) -> <step> -> <output>]"
            ),
            dir.path(),
        );
    }
    let written = play(&["run", "[(doc, index-range=\"1-2\") -> disbind-pdf -> pages]", "report.pdf", "-o", "written"], dir.path());
    assert_eq!(written.code, Some(0), "{}", said(&written));
}

// TEST24734: the line offered for a machine, a file or a capability typed where
// a command goes, for a machine to edit written without its brackets, for a
// file or a live source the machine does not take, for a choice between
// machines and for a project with no language, runs as printed.
#[test]
fn test24734_every_line_offered_for_what_is_there_runs() {
    let pages = "[doc -> disbind-pdf -> pages]";
    for (args, hint) in [
        (vec!["summaries.machine", "report.pdf"], "capdag run summaries.machine report.pdf"),
        (vec![pages, "report.pdf"], "capdag run '[doc -> disbind-pdf -> pages]' report.pdf"),
        (vec!["report.pdf"], "what it can become: capdag run report.pdf --dry-run"),
        (vec!["disbind-pdf", "report.pdf"], "capdag run '[in -> disbind-pdf -> out]' report.pdf"),
        (
            vec!["edit", "doc -> disbind-pdf -> pages"],
            "view it: capdag view '[doc -> disbind-pdf -> pages]'; to edit it, write it to a .machine file first",
        ),
        (vec!["run", pages, "people.csv"], "see what it can become: capdag run people.csv --dry-run"),
        (
            vec!["run", pages, "media:audio;live;microphone"],
            "see what each input takes: capdag run '[doc -> disbind-pdf -> pages]' --explain",
        ),
        (
            vec!["run", "report.pdf", "--to", "txt"],
            "run the recommended one: capdag run '[(input=pdf) -> disbind-pdf -> (output=txt)]' report.pdf",
        ),
        (vec!["dev", "new", "sentiment"], "capdag dev new sentiment --lang python"),
    ] {
        let dir = dir();
        let refused = play(&args, dir.path());
        assert!(matches!(refused.code, Some(1 | 2)), "{args:?} is refused: {}", said(&refused));
        assert!(refused.shown.ends_with(&format!("hint: {hint}\n")), "the hint is\n{hint}\n{}", said(&refused));
        let at = hint.find("capdag ").expect("a hint with a line");
        let line = hint[at..].split("; to edit it").next().expect("the line");
        let run = run_offered(line, dir.path());
        assert_eq!(run.code, Some(0), "`{line}` runs as printed: {}", said(&run));
    }
}

// TEST24735: a mistyped command, alone, before the rest of its line or after
// `help`, is said with the command it is a typo of and the whole line with it,
// which runs.
#[test]
fn test24735_a_mistyped_command_is_offered_with_its_whole_line() {
    let dir = dir();
    for (args, says, meant, line) in [
        (vec!["cartrige", "list"], "there is no command of that name", "cartridge", "capdag cartridge list"),
        (vec!["rnu", "report.pdf", "--dry-run"], "there is no command of that name", "run", "capdag run report.pdf --dry-run"),
        (vec!["cpas"], "there is no command of that name", "caps", "capdag caps"),
        (vec!["help", "cartrige", "list"], "capdag help names no command", "cartridge", "capdag help cartridge list"),
    ] {
        let named = if args[0] == "help" { args[1..].join(" ") } else { args[0].to_string() };
        let plain = play(&args, dir.path());
        assert_eq!(plain.code, Some(2), "{}", said(&plain));
        assert_eq!(plain.shown, format!("error: '{named}': {says}\nhint: did you mean {meant}: {line}\n"), "{}", said(&plain));
        let run = run_offered(line, dir.path());
        assert_eq!(run.code, Some(0), "`{line}` runs as printed: {}", said(&run));
    }
    refused(
        &["cartrige", "list"],
        "'cartrige': there is no command of that name",
        "did you mean cartridge: capdag cartridge list",
        dir.path(),
    );
}

// TEST24736: a mistyped capability is said with the one it is a typo of, and
// the whole line with it: in a machine written on the line, where only the
// step is written again and not an input of the same name; and as the first
// word. In a machine file it is said with the file. Where the machine has
// another mistake too, no line is offered, and where nothing is near, the
// hint lists every capability and never searches for the misspelt word.
#[test]
fn test24736_a_mistyped_capability_is_offered_with_its_whole_line() {
    let dir = dir();
    for (typed, fixed) in [
        ("[doc -> disbind-pfd -> pages]", "[doc -> disbind-pdf -> pages]"),
        ("[(doc, index-range=\"1-2\") -> disbind-pfd{on_error=absent} -> pages]", "[(doc, index-range=\"1-2\") -> disbind-pdf{on_error=absent} -> pages]"),
        ("[disbind-pfd -> disbind-pfd -> pages]", "[disbind-pfd -> disbind-pdf -> pages]"),
    ] {
        let line = format!("capdag run '{fixed}' report.pdf -o out");
        let own = tempfile::tempdir().expect("a working directory");
        refused(
            &["run", typed, "report.pdf", "-o", "out"],
            "there is no capability named disbind-pfd",
            &format!("did you mean disbind-pdf: {line}"),
            own.path(),
        );
        let run = run_offered(&line, own.path());
        assert_eq!(run.code, Some(0), "`{line}` runs as printed: {}", said(&run));
    }

    let first = "capdag run '[in -> disbind-pdf -> out]' report.pdf";
    refused(
        &["disbind-pfd", "report.pdf"],
        "'disbind-pfd': there is no command or capability of that name",
        &format!("did you mean disbind-pdf: {first}"),
        dir.path(),
    );
    let run = run_offered(first, dir.path());
    assert_eq!(run.code, Some(0), "{}", said(&run));

    std::fs::write(dir.path().join("mine.machine"), "[doc -> disbind-pfd -> pages]\n").expect("a machine file");
    let kept = play(&["run", "mine.machine", "report.pdf"], dir.path());
    assert_eq!(kept.code, Some(1), "{}", said(&kept));
    assert!(kept.shown.ends_with("hint: did you mean disbind-pdf? Write it in mine.machine\n"), "{}", said(&kept));

    let two = play(&["run", "[doc -> disbind-pfd -> pages][pages -> sumarize-en -> s]", "report.pdf"], dir.path());
    assert_eq!(two.code, Some(1), "{}", said(&two));
    assert!(two.shown.contains("error: there is no capability named disbind-pfd\n") && two.shown.ends_with("hint: did you mean disbind-pdf?\n"), "{}", said(&two));

    for args in [vec!["run", "[doc -> nosuchthing -> pages]", "report.pdf"], vec!["nosuchthing"], vec!["info", "nosuchthing"]] {
        let far = play(&args, dir.path());
        assert!(matches!(far.code, Some(1 | 2)), "{}", said(&far));
        assert!(far.shown.ends_with("hint: see every capability with: capdag caps\n"), "{}", said(&far));
    }
    let every = play(&["caps"], dir.path());
    assert_eq!(every.code, Some(0), "{}", said(&every));
}

// TEST24737: the line a refusal offers keeps the options every command takes,
// each as the line typed gave it, whether the line offered is the one typed put
// right or another command's; so under `--json` it answers in records, on the
// same fabric and as loud. Each line runs as printed. An option given after the
// words, in a cluster or as `--flag=value` is kept too, once.
#[test]
fn test24737_a_line_offered_keeps_the_options_every_command_takes() {
    let pages = "[doc -> disbind-pdf -> pages]";
    for (args, words) in [
        (vec!["summaries.machine", "report.pdf"], "run summaries.machine report.pdf"),
        (vec![pages, "report.pdf"], "run '[doc -> disbind-pdf -> pages]' report.pdf"),
        (vec!["doc -> disbind-pdf -> pages", "report.pdf"], "run '[doc -> disbind-pdf -> pages]' report.pdf"),
        (vec!["report.pdf"], "run report.pdf --dry-run"),
        (vec!["disbind-pdf", "report.pdf"], "run '[in -> disbind-pdf -> out]' report.pdf"),
        (vec!["disbind-pfd", "report.pdf"], "run '[in -> disbind-pdf -> out]' report.pdf"),
        (vec!["cartrige", "list"], "cartridge list"),
        (vec!["help", "cartrige", "list"], "help cartridge list"),
        (vec!["nosuchthing"], "caps"),
        (vec!["info", "nosuchthing"], "caps"),
        (vec!["info", "report.pdf"], "run report.pdf --dry-run"),
        (vec!["edit", "doc -> disbind-pdf -> pages"], "view '[doc -> disbind-pdf -> pages]'"),
        (vec!["cartridge", "install", "imagecartrigde"], "cartridge install imagecartridge"),
        (vec!["cartridge", "install", "nosuchthing"], "cartridge list"),
        (vec!["cartridge", "remove", "ggufcartrigde"], "cartridge remove ggufcartridge"),
        (vec!["model", "remove", "hf:unsloth/Qwen3-4B-Instruct-2507-GUFG"], "model remove hf:unsloth/Qwen3-4B-Instruct-2507-GGUF"),
        (vec!["run", pages, "people.csv"], "run people.csv --dry-run"),
        (vec!["run", pages, "media:audio;live;microphone"], "run '[doc -> disbind-pdf -> pages]' --explain"),
        (vec!["run", "report.pdf", "--to", "txt"], "run '[(input=pdf) -> disbind-pdf -> (output=txt)]' report.pdf"),
        (vec!["dev", "new", "sentiment"], "dev new sentiment --lang python"),
    ] {
        for options in [&["--color", "never", "-v"][..], &["--json", "--no-input"][..]] {
            let dir = dir();
            let line = format!("capdag {} {words}", options.join(" "));
            let refused = play(&[options, &args].concat(), dir.path());
            assert!(matches!(refused.code, Some(1 | 2)), "{args:?} is refused: {}", said(&refused));
            let hint = refused.shown.lines().rev().find_map(|shown| shown.strip_prefix("hint: ")).unwrap_or_else(|| panic!("{}", said(&refused)));
            let offered = &hint[hint.find("capdag ").unwrap_or_else(|| panic!("a line is offered: {hint}"))..];
            assert_eq!(offered.split("; ").next(), Some(line.as_str()), "{args:?}: {hint}");
            let run = run_offered(&line, dir.path());
            assert_eq!(run.code, Some(0), "`{line}` runs as printed: {}", said(&run));
            if options[0] == "--json" {
                let last = refused.stdout.lines().last().expect("a record");
                let record: serde_json::Value = serde_json::from_str(last).expect("the refusal is a record");
                assert_eq!(record["hint"], hint, "{record}");
            }
        }
    }

    let dir = dir();
    for (args, line) in [
        (vec!["report.pdf", "--json"], "capdag --json run report.pdf --dry-run"),
        (vec!["info", "nosuchthing", "--color=never", "-vv"], "capdag --color=never -vv caps"),
        (vec!["summaries.machine", "report.pdf", "--json"], "capdag run summaries.machine report.pdf --json"),
        (vec!["run", pages, "people.csv", "-qo", "out"], "capdag -q run people.csv --dry-run"),
    ] {
        let refused = play(&args, dir.path());
        assert!(refused.shown.trim_end().ends_with(&format!(": {line}")), "{line}\n{}", said(&refused));
    }
}

// TEST20328: a file's name given to `--to` is answered with the line that writes
// that file, which it does; and a name `-o` gives several results is answered
// with a folder that does not bear the file's ending, which they are written in.
#[test]
fn test20328_a_file_named_is_written_and_a_folder_bears_no_ending() {
    let dir = dir();
    let line = "capdag run --to txt notes.txt -o summary.txt";
    refused(
        &["run", "--to", "summary.txt", "notes.txt"],
        "'summary.txt': --to or --from names no media type: see capdag caps",
        &format!("to write txt into summary.txt: {line}"),
        dir.path(),
    );
    let several = "[doc -> disbind-pdf -> txt]";
    let line = format!("capdag run '{several}' report.pdf -o pages/");
    refused(
        &["run", several, "report.pdf", "-o", "pages.png"],
        "pages.png: -o names one file, and the run makes several results: give a folder",
        &format!("for a folder: {line}"),
        dir.path(),
    );
    let ran = run_offered(&line, dir.path());
    assert_eq!(ran.code, Some(0), "{}", said(&ran));
    assert!(ran.stdout.starts_with("pages/report/1.txt\n"), "{}", said(&ran));
}
