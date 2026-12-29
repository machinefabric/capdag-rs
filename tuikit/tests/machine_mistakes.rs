//! What a person reads of a machine that is not right, or that leaves a value
//! open: what is wrong and where, the line as it should read, each step and
//! type by its short name, and what an option is for in the capability's own
//! words. Played by the capdag-tuikit binary on its bundled worlds.
#![cfg(unix)]

mod common;

use capdag_tuikit::scenario::journey::{Journey, Mode};
use capdag_tuikit::scenario::play::{Played, Player};
use capdag_tuikit::scenario::world::Scenarios;
use common::shell_words;

/// `capdag run args`, on pipes, on the ordinary world.
fn run(args: &[&str]) -> Played {
    run_on("ordinary", args)
}

fn run_on(world: &str, args: &[&str]) -> Played {
    let dir = tempfile::tempdir().expect("a working directory");
    let args: Vec<&str> = [&["run"], args].concat();
    let journey: Journey = serde_json::from_value(serde_json::json!({
        "title": format!("capdag {}", args.join(" ")),
        "world": world,
        "args": args,
        "modes": { "plain": { "expect": { "exit": 0 } } },
    }))
    .expect("a journey");
    Player { exe: env!("CARGO_BIN_EXE_capdag-tuikit").into(), scenarios: Scenarios::bundled(), speed: 20.0 }
        .play(&journey, Mode::Plain, dir.path(), None)
        .unwrap_or_else(|e| panic!("capdag {} could not be played: {e}", args.join(" ")))
}

fn said(played: &Played) -> String {
    format!("exit {:?}\n--- stdout ---\n{}\n--- shown ---\n{}", played.code, played.stdout, played.shown)
}

/// `args`, ending with exit `code`: every text of `lines` is said, and no
/// word of the grammar's and no URN is, but in what was typed.
fn told(args: &[&str], code: i32, lines: &[&str]) {
    let played = run(args);
    assert_eq!(played.code, Some(code), "{}", said(&played));
    for line in lines {
        assert!(played.shown.contains(line), "{line:?} is said\n{}", said(&played));
    }
    for word in ["cap:", "media:", "URN", "strand", "expected target_group", "machine_kw", "cap_urn", "arg named", "parse error", "§"] {
        assert!(!played.shown.contains(word), "{word:?} is not said\n{}", said(&played));
    }
}

// TEST20297: a bracket left out, a `>` typed for the arrow, and an option a
// step does not have are each said with what is wrong and where. A mistake one
// sign puts right is answered with the line as it should be; an option, with
// those the step has; and a mistake with no one cure, with the address of the
// page on how a machine is written.
#[test]
fn test20297_a_mistake_in_a_machine_is_said_with_what_puts_it_right() {
    told(
        &["[(table -> csv2json -> records]", "people.csv"],
        1,
        &[
            "error: the machine is missing a ): the ( before `table` is not closed\n",
            "--> 1:8\n",
            "hint: write it so: capdag run '[(table) -> csv2json -> records]' people.csv\n",
        ],
    );
    told(
        &["[table > csv2json -> records]", "people.csv"],
        1,
        &[
            "error: an arrow in a machine is written ->, not >\n",
            "--> 1:8\n",
            "hint: write it so: capdag run '[table -> csv2json -> records]' people.csv\n",
        ],
    );
    told(
        &["[(table, foo=\"x\") -> csv2json -> records]", "people.csv"],
        1,
        &["error: the step csv2json has no option foo; its options are: input", "hint: see what the step takes and gives: capdag info csv2json\n"],
    );
    told(
        &["[(table records) -> csv2json -> yaml]", "people.csv"],
        1,
        &["`records` stands where a , or an = was expected", "hint: how a machine is written: https://machinefabric.com/capdag/docs/09-machine-notation/\n"],
    );
}

// TEST20298: a value an option does not take is said with the rule it breaks,
// and a type's name written where a step belongs is said to be a type, with
// its place and the search that finds a step.
#[test]
fn test20298_a_wrong_value_and_a_type_as_a_step_are_said_by_name() {
    told(
        &["[(notes, for=\"the team\", budget=0) -> summarize-en -> summary]", "notes.txt"],
        1,
        &["error: the option budget of the step summarize-en cannot be 0: it breaks the rule: minimum value 1\n"],
    );
    told(
        &["[table -> yaml -> out]", "people.csv"],
        1,
        &[
            "error: yaml is a type, not a capability, and stands where a step belongs: [input -> step -> output]\n",
            "--> 1:11\n",
            "hint: find the step you mean: capdag caps yaml\n",
        ],
    );
}

// TEST20299: an option a machine leaves to the run is said by what the
// capability says it is for, wherever it is listed or asked for, and never by
// the title of its type; one that takes one of a few values is said with them.
#[test]
fn test20299_an_option_is_said_by_what_it_is_for() {
    let summary = "[notes -> summarize-en -> summary]";
    let purpose = "the purpose the summary serves (what the reader will do with it)";
    let explained = run(&[summary, "--explain"]);
    assert_eq!(explained.code, Some(0), "{}", said(&explained));
    assert!(explained.stdout.contains(&format!("    --arg for=<text>  {purpose}\n")), "{}", said(&explained));
    assert!(!explained.stdout.contains("Judgment Criterion"), "{}", said(&explained));

    told(&[summary, "notes.txt"], 2, &[&format!("error: summarize-en needs `for`: {purpose}\n")]);
    told(&[summary, "notes.txt", "--dry-run"], 0, &[&format!("open: summarize-en needs `for`: {purpose}\n")]);
    told(
        &[summary, "notes.txt", "--arg", "fro=the team"],
        2,
        &[&format!("what it leaves to the run: --arg for=<text>, {purpose}\n")],
    );

    let series = "[prices -> summarize-series -> figure]";
    let explained = run(&[series, "--explain"]);
    assert!(
        explained.stdout.contains("    --arg summary=<value>  which summary to take: one of last, first, mean, stdev, min, max, count\n"),
        "{}",
        said(&explained)
    );
}

// TEST20300: the machine a dry run writes keeps every name the person gave,
// the one between two steps too, and the line it prints is of the same machine.
#[test]
fn test20300_a_dry_run_keeps_the_names_a_person_gave() {
    let played = run_on(
        "tables",
        &["[table -> csv2json -> records][records -> save-as-json-list-records -> saved]", "people.csv", "--dry-run"],
    );
    assert_eq!(played.code, Some(0), "{}", said(&played));
    assert_eq!(
        played.stdout,
        "[(input=table) -> csv2json -> (output=records)]\n[(input=records) -> save-as-json-list-records -> (output=saved)]\n",
        "{}",
        said(&played)
    );
    let line = played.shown.lines().find_map(|line| line.split_once("Run it with: ")).expect("the line that runs it").1;
    let words = shell_words(line);
    let again: Vec<&str> = words[2..].iter().map(String::as_str).chain(["--dry-run"]).collect();
    assert_eq!(run_on("tables", &again).stdout, played.stdout, "{line}");
}
