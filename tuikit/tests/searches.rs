//! What a person finds by the words they would use: `capdag caps <words>`, a
//! step or a command nothing has the name of. Played by the capdag-tuikit
//! binary on the ordinary world, whose fabric is a snapshot of the published
//! one.
#![cfg(unix)]

use capdag_tuikit::scenario::journey::{Journey, Mode};
use capdag_tuikit::scenario::play::{Played, Player};
use capdag_tuikit::scenario::world::Scenarios;

fn play(args: &[&str]) -> Played {
    let dir = tempfile::tempdir().expect("a working directory");
    let journey: Journey = serde_json::from_value(serde_json::json!({
        "title": format!("capdag {}", args.join(" ")),
        "world": "ordinary",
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

/// The hint of a line that is refused.
fn hint(args: &[&str]) -> String {
    let played = play(args);
    assert!(matches!(played.code, Some(1 | 2)), "{}", said(&played));
    let hint = played.shown.lines().find_map(|line| line.strip_prefix("hint: "));
    hint.unwrap_or_else(|| panic!("a hint is given\n{}", said(&played))).to_string()
}

// TEST20302: a search finds the capability that does what its words say,
// among the first five; and where the fabric has none, it says so, with where
// one is proposed, and does not advise fewer words. What goes the other way
// than the search asks is none.
#[test]
fn test20302_a_search_finds_what_does_it_or_says_there_is_none() {
    for (words, does_it) in [
        ("summary", "summarize-en"),
        ("summaries", "summarize-en"),
        ("pdf to text", "disbind-pdf"),
        ("pdf2text", "disbind-pdf"),
        ("extract text from a pdf", "disbind-pdf"),
        ("audio to text", "transcribe-candle"),
        ("text to summary", "summarize-en"),
    ] {
        let args: Vec<&str> = std::iter::once("caps").chain(words.split(' ')).collect();
        let played = play(&args);
        assert_eq!(played.code, Some(0), "{words}: {}", said(&played));
        let first: Vec<&str> = played.stdout.lines().take(5).filter_map(|line| line.split_whitespace().next()).collect();
        assert!(first.contains(&does_it), "{words}: {}", said(&played));
    }
    for words in ["translate", "resize", "audiobook", "text to pdf", "text to audio"] {
        let args: Vec<&str> = std::iter::once("caps").chain(words.split(' ')).collect();
        let played = play(&args);
        assert_eq!((played.code, played.stdout.as_str()), (Some(1), ""), "{words}: {}", said(&played));
        assert!(played.shown.contains(&format!("error: no capability does this: {words}\n")), "{}", said(&played));
        assert!(played.shown.contains("one can be proposed at https://"), "{}", said(&played));
        assert!(!played.shown.contains("fewer words"), "{}", said(&played));
    }
}

// TEST20327: a search with a word mistyped, which finds nothing, is answered
// with the line of the word meant, which finds what does it; the other words
// and options of the line stay.
#[test]
fn test20327_a_mistyped_search_is_answered_as_spelt() {
    assert_eq!(hint(&["caps", "sumarize"]), "did you mean summarize: capdag caps summarize");
    assert_eq!(
        hint(&["caps", "--in", "txt", "sumarize"]),
        "did you mean summarize: capdag caps --in txt summarize"
    );
    let found = play(&["caps", "summarize"]);
    assert_eq!(found.code, Some(0), "{}", said(&found));
    assert!(found.stdout.contains("summarize-en"), "{}", said(&found));
}

// TEST20303: a step named by what it does leads to the capability that does
// it, and never to one that does the reverse.
#[test]
fn test20303_a_step_named_by_what_it_does_leads_to_the_capability() {
    assert_eq!(
        hint(&["run", "[doc -> pdf2text -> out]", "report.pdf"]),
        "did you mean disbind-pdf: capdag run '[doc -> disbind-pdf -> out]' report.pdf"
    );
    assert_eq!(hint(&["run", "[notes -> txt2pdf -> out]", "notes.txt"]), "see every capability with: capdag caps");
}

// TEST20304: a first word that is no command names the command that does it;
// and where only a command's help has the word, the capabilities that do it
// too: each with its line, or, being many, the search that lists them.
#[test]
fn test20304_a_word_that_is_no_command_names_what_does_it() {
    assert!(hint(&["list"]).starts_with("capdag cartridge list; or "), "{}", hint(&["list"]));
    assert!(hint(&["install"]).starts_with("capdag cartridge install <"), "{}", hint(&["install"]));
    assert!(!hint(&["install"]).contains("does it"), "{}", hint(&["install"]));

    let convert = hint(&["convert", "report.pdf"]);
    assert!(convert.starts_with("capdag run report.pdf --to <type>; or the "), "{convert}");
    assert!(convert.ends_with(" capabilities that do it: capdag caps convert"), "{convert}");

    let summarize = hint(&["summarize", "notes.txt"]);
    assert!(summarize.starts_with("capdag run notes.txt --to <type>; or "), "{summarize}");
    assert!(summarize.contains("summarize-en does it: capdag run '[in -> summarize-en -> out]' notes.txt"), "{summarize}");
}
