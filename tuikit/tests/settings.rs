//! Settings: a value set once with `capdag setting set` is given to every
//! step that takes it, on the market world, whose cartridge sends the SEC
//! contact to EDGAR and refuses a request without it. The commands are played
//! one after another in one working directory, as a person types them.
#![cfg(unix)]

use capdag_tuikit::scenario::journey::{Journey, Mode};
use capdag_tuikit::scenario::play::{Played, Player};
use capdag_tuikit::scenario::world::Scenarios;
use std::path::Path;

const CONTACT: &str = "Jane Doe jane@example.com";

fn play(args: &[&str], dir: &Path) -> Played {
    let journey: Journey = serde_json::from_value(serde_json::json!({
        "title": format!("capdag {}", args.join(" ")),
        "world": "market",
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

// TEST22700: the SEC contact, set once, is sent by a machine that does not
// mention it: the step that reads EDGAR is given it and runs; unset, the same
// machine's step is given none and its cartridge refuses the request, naming
// the contact.
#[test]
fn test22700_a_setting_set_once_is_given_to_a_machine_that_does_not_mention_it() {
    let dir = tempfile::tempdir().expect("a working directory");
    let unset = play(&["run", "facts.machine", "--input", "company=AAPL"], dir.path());
    assert_eq!(unset.code, Some(1), "with no contact set the cartridge refuses: {}", said(&unset));
    assert!(unset.shown.contains("sec-contact was given no value"), "the refusal names the contact: {}", said(&unset));

    let set = play(&["setting", "set", "sec-contact", CONTACT], dir.path());
    assert_eq!(set.code, Some(0), "the contact is set: {}", said(&set));

    let run = play(&["run", "facts.machine", "--input", "company=AAPL"], dir.path());
    assert_eq!(run.code, Some(0), "the step is given the contact and runs: {}", said(&run));
    let facts = std::fs::read_to_string(dir.path().join("company · 1.facts.json"))
        .unwrap_or_else(|e| panic!("the first fact is written: {e}\n{}", said(&run)));
    assert!(facts.contains("us-gaap:Revenues"), "the facts are what EDGAR gave: {facts}");

    let list = play(&["setting", "list"], dir.path());
    assert_eq!(list.code, Some(0), "{}", said(&list));
    assert!(list.stdout.contains(&format!("sec-contact = {CONTACT}")), "the list shows the value set: {}", said(&list));

    let unset_again = play(&["setting", "unset", "sec-contact"], dir.path());
    assert_eq!(unset_again.code, Some(0), "{}", said(&unset_again));
    let after = play(&["run", "facts.machine", "--input", "company=AAPL"], dir.path());
    assert_eq!(after.code, Some(1), "unset, the contact is given no more: {}", said(&after));
}

// TEST22701: a machine that writes its own value for a setting's argument
// keeps it: the value set is given only where nothing else gives one.
#[test]
fn test22701_a_value_the_machine_writes_is_kept_over_the_setting() {
    let dir = tempfile::tempdir().expect("a working directory");
    let set = play(&["setting", "set", "sec-contact", CONTACT], dir.path());
    assert_eq!(set.code, Some(0), "{}", said(&set));
    let run = play(&["run", "facts-as-other.machine", "--input", "company=AAPL"], dir.path());
    assert_eq!(run.code, Some(1), "the machine's own contact is sent, which the world refuses: {}", said(&run));
    assert!(
        run.shown.contains("sec-contact was given 'Other Person other@example.com'"),
        "the step was given the machine's value, not the setting: {}",
        said(&run)
    );
}

// TEST22702: a setting is refused a value its media type does not take, and a
// name that is no setting's is refused, each with exit 2 and nothing kept.
#[test]
fn test22702_a_setting_is_set_only_to_a_value_it_takes_and_by_a_name_it_has() {
    let dir = tempfile::tempdir().expect("a working directory");
    let no_address = play(&["setting", "set", "sec-contact", "Jane Doe"], dir.path());
    assert_eq!(no_address.code, Some(2), "a contact with no email address is refused: {}", said(&no_address));
    assert!(no_address.shown.contains("the setting does not take that value"), "{}", said(&no_address));

    let nothing = play(&["setting", "set", "no-such-setting", "x"], dir.path());
    assert_eq!(nothing.code, Some(2), "{}", said(&nothing));
    assert!(nothing.shown.contains("no setting has that name"), "{}", said(&nothing));

    assert!(!dir.path().join(".capdag-world/settings.json").exists(), "nothing was kept");
}
