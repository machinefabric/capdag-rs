//! What capdag itself asks a cartridge, beside a run's steps: it is asked of
//! the cartridges a run's steps are, dev cartridges first. Played by the
//! capdag-tuikit binary on a world whose model cartridge is a dev cartridge,
//! and on one whose dev cartridge is refused.
#![cfg(unix)]

use capdag_tuikit::scenario::journey::{Journey, Mode};
use capdag_tuikit::scenario::play::{Played, Player};
use capdag_tuikit::scenario::world::Scenarios;

fn play(world: &str, args: &[&str]) -> Played {
    let dir = tempfile::tempdir().expect("a working directory");
    let journey: Journey = serde_json::from_value(serde_json::json!({
        "title": format!("capdag {}", args.join(" ")),
        "world": world,
        "args": args,
        "modes": { "plain": { "expect": { "exit": 0 } } },
    }))
    .expect("a journey");
    Player { exe: env!("CARGO_BIN_EXE_capdag-tuikit").into(), scenarios: Scenarios::bundled(), speed: 20.0 }
        .play(&journey, Mode::Plain, dir.path(), None)
        .unwrap_or_else(|e| panic!("capdag {} could not be played on {world}: {e}", args.join(" ")))
}

fn said(played: &Played) -> String {
    format!("exit {:?}\n--- stdout ---\n{}\n--- shown ---\n{}", played.code, played.stdout, played.shown)
}

// TEST25086: a model cartridge installed with capdag dev lists the models, and
// tells a plan how much the model it uses is, as it serves a run's steps.
#[test]
fn test25086_a_dev_model_cartridge_answers_what_capdag_asks() {
    let listed = play("devmodel", &["model", "list"]);
    assert_eq!(listed.code, Some(0), "{}", said(&listed));
    assert_eq!(listed.stdout, "hf:acme/chat-GGUF?include=chat-Q4_K_M.gguf  Ready  2.5 GB\n", "{}", said(&listed));

    let plan = play("devmodel", &["-v", "run", "report.pdf", "--to", "txt", "--dry-run"]);
    assert!(plan.shown.contains("the model unsloth/Qwen3-4B-Instruct-2507-GGUF 2.5 GB"), "{}", said(&plan));
}

// TEST25087: where nothing else provides what capdag or a machine needs, a dev
// cartridge that is refused is named with why it is not asked, and what to do;
// it is not said that no cartridge provides it.
#[test]
fn test25087_a_refused_dev_cartridge_is_named_with_why() {
    const REFUSED: &str = "notecartridge 0.1.0 (a dev cartridge) is not used, and not asked what it provides: \
        notecartridge 0.1.0 was installed for fabric manifest 23, and this host reads fabric manifest 24. \
        Rebuild it with MFR_FABRIC_MANIFEST_VERSION=24 and install it again.";
    const HINT: &str = "hint: put it right, then install it again: capdag dev install <project>";
    let listed = play("outdated", &["model", "list"]);
    assert_eq!(listed.code, Some(1), "{}", said(&listed));
    assert_eq!(
        listed.shown,
        format!("error: no cartridge this capdag uses provides list-models\n  {REFUSED}\n{HINT}\n"),
    );

    let run = play("outdated", &["run", "[notes -> concat -> out]", "notes.txt"]);
    assert_eq!(run.code, Some(1), "{}", said(&run));
    assert_eq!(
        run.shown,
        format!("error: the run needs a cartridge no registry provides\n  concat is provided by no cartridge this capdag uses\n  {REFUSED}\n{HINT}\n"),
    );

    // With no dev cartridge there, that is what is said.
    let bare = play("models", &["model", "list"]);
    assert_eq!(bare.code, Some(1), "{}", said(&bare));
    assert!(bare.shown.contains("no cartridge provides list-models"), "{}", said(&bare));
}

// TEST25090: a run another cartridge serves names a refused dev cartridge it
// went on without once, as it ends, with what to do; -q leaves it out, and a
// command that gives no cartridge work says nothing of it.
#[test]
fn test25090_a_run_names_the_refused_dev_cartridge_it_went_on_without_once() {
    const RUN: &[&str] = &["run", "[(text, for=\"the team\") -> summarize-en -> summary]", "notes.txt", "-o", "out"];
    let run = play("outdated", RUN);
    assert_eq!(run.code, Some(0), "{}", said(&run));
    assert_eq!(run.shown.matches("notecartridge").count(), 2, "its name, and in why: {}", said(&run));
    assert!(
        run.shown.ends_with(
            "warning: notecartridge 0.1.0 (a dev cartridge) is not used, and not asked what it provides: \
             notecartridge 0.1.0 was installed for fabric manifest 23, and this host reads fabric manifest 24. \
             Rebuild it with MFR_FABRIC_MANIFEST_VERSION=24 and install it again.\n\
             hint: put it right, then install it again: capdag dev install <project>\n"
        ),
        "{}",
        said(&run)
    );

    let quiet = play("outdated", &[&["-q"], RUN].concat());
    assert_eq!(quiet.code, Some(0), "{}", said(&quiet));
    assert!(!quiet.shown.contains("notecartridge"), "{}", said(&quiet));

    let info = play("outdated", &["info", "png2jpeg"]);
    assert_eq!(info.code, Some(0), "{}", said(&info));
    assert!(!info.shown.contains("notecartridge") && !info.stdout.contains("notecartridge"), "{}", said(&info));
}
