//! A directory given to a run is the files in it: a machine that takes text,
//! given a folder of `.txt` files, runs on each of them, played by the
//! capdag-tuikit binary on the ordinary world.
#![cfg(unix)]

use capdag_tuikit::scenario::journey::{Journey, Mode};
use capdag_tuikit::scenario::play::Player;
use capdag_tuikit::scenario::world::Scenarios;

// TEST24407: a text machine given a folder of `.txt` files takes each of them
// as an input: summarizing `abstracts/` takes its three abstracts as one
// sequence, in order, and its summary is named for the three of them.
#[test]
fn test24407_a_text_machine_given_a_folder_of_txt_files_takes_each() {
    let journey: Journey = serde_json::from_value(serde_json::json!({
        "title": "Summarize every abstract in a folder",
        "world": "ordinary",
        "args": ["run", "[(doc, for=\"a reader in a hurry\") -> summarize-en -> summary]", "abstracts/", "-o", "out"],
        "modes": { "plain": { "expect": { "exit": 0 } } },
    }))
    .expect("a journey");
    let player =
        Player { exe: env!("CARGO_BIN_EXE_capdag-tuikit").into(), scenarios: Scenarios::bundled(), speed: 20.0 };
    let dir = tempfile::tempdir().expect("a working directory");
    let played = player.play(&journey, Mode::Plain, dir.path(), None).expect("the run is played");
    assert_eq!(played.code, Some(0), "the run succeeds\n--- stdout ---\n{}\n--- shown ---\n{}", played.stdout, played.shown);

    let mut written: Vec<String> = std::fs::read_dir(dir.path().join("out"))
        .expect("the run writes its results in out/")
        .map(|entry| entry.expect("an entry of out/").file_name().to_string_lossy().into_owned())
        .collect();
    written.sort();
    assert_eq!(
        written,
        ["01-tutoring + 02-sleep + 03-feedback.summary.txt"],
        "one summary, of every abstract\n--- shown ---\n{}",
        played.shown
    );
}
