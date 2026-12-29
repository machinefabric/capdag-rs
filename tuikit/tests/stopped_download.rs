//! One Ctrl-C while `capdag cartridge install` downloads ends the command at
//! once: played by the capdag-tuikit binary on the ordinary world, whose
//! registry takes minutes to give the cartridge.
#![cfg(unix)]

use capdag_tuikit::scenario::world::Scenarios;
use std::io::{BufRead, BufReader, Read};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

// TEST20245: one Ctrl-C ends an install that is still downloading: the command
// says what was not installed and how to install it, prints no path, and exits
// 130, as a command a person interrupted does.
#[test]
fn test20245_one_ctrl_c_ends_an_install() {
    let scenarios = Scenarios::bundled();
    let dir = tempfile::tempdir().expect("a working directory");
    let mut child = Command::new(env!("CARGO_BIN_EXE_capdag-tuikit"))
        .arg("--scenarios")
        .arg(&scenarios.dir)
        // 1500 ms of install, played a hundred times slower.
        .args(["--world", "ordinary", "--speed", "0.01", "--"])
        .args(["cartridge", "install", "imagecartridge"])
        .current_dir(dir.path())
        .env("CI", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the command starts");
    let mut said = BufReader::new(child.stderr.take().expect("its stderr"));
    let mut heard = String::new();
    while !heard.contains("imagecartridge") {
        assert_ne!(said.read_line(&mut heard).expect("its stderr is text"), 0, "it ended by itself: {heard}");
    }
    let interrupted = Command::new("kill").args(["-INT", &child.id().to_string()]).status().expect("kill runs");
    assert!(interrupted.success());
    let since = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().expect("the command is waited for") {
            break status;
        }
        if since.elapsed() > Duration::from_secs(20) {
            let _ = child.kill();
            panic!("one Ctrl-C did not end the install");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    said.read_to_string(&mut heard).expect("its stderr is text");
    let mut stdout = String::new();
    child.stdout.take().expect("its stdout").read_to_string(&mut stdout).expect("its stdout is text");
    assert_eq!(status.code(), Some(130), "{heard}");
    assert!(heard.lines().any(|line| line == "stopped before imagecartridge was installed"), "{heard}");
    assert!(!heard.contains("error:") && !heard.contains("hint:"), "a person who stopped it is asked nothing more: {heard}");
    assert_eq!(stdout, "", "no path is printed for what is not there");
}

// TEST20310: one Ctrl-C ends a model's download at once: the command says that
// what came is kept and the line that goes on from there, and exits 130. No
// second Ctrl-C is asked for, and nothing is said of what started finishing.
#[test]
fn test20310_one_ctrl_c_ends_a_models_download() {
    const SPEC: &str = "hf:unsloth/Qwen3-4B-Instruct-2507-GGUF?include=Qwen3-4B-Instruct-2507-Q4_K_M.gguf";
    let scenarios = Scenarios::bundled();
    let dir = tempfile::tempdir().expect("a working directory");
    let mut child = Command::new(env!("CARGO_BIN_EXE_capdag-tuikit"))
        .arg("--scenarios")
        .arg(&scenarios.dir)
        // 700 ms between two words of it, played a hundred times slower.
        .args(["--world", "ordinary", "--speed", "0.01", "--", "model", "pull", SPEC])
        .current_dir(dir.path())
        .env("CI", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the command starts");
    let mut said = BufReader::new(child.stderr.take().expect("its stderr"));
    let mut heard = String::new();
    while !heard.contains("2.5 GB") {
        assert_ne!(said.read_line(&mut heard).expect("its stderr is text"), 0, "it ended by itself: {heard}");
    }
    assert_eq!(
        heard,
        format!("Downloading {SPEC} · Checking availability\nDownloading {SPEC} · 2.5 GB\n"),
        "it is named from the first line on, and its size is said as soon as it is known"
    );
    let interrupted = Command::new("kill").args(["-INT", &child.id().to_string()]).status().expect("kill runs");
    assert!(interrupted.success());
    let since = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().expect("the command is waited for") {
            break status;
        }
        if since.elapsed() > Duration::from_secs(10) {
            let _ = child.kill();
            panic!("one Ctrl-C did not end the download");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    said.read_to_string(&mut heard).expect("its stderr is text");
    assert_eq!(status.code(), Some(130), "{heard}");
    let last = heard.lines().last().unwrap_or_default();
    assert_eq!(
        last,
        format!(
            "stopped before {SPEC} was downloaded: what came of it is kept, and the same line goes on from there: capdag model pull '{SPEC}'"
        ),
        "{heard}"
    );
    assert_eq!(heard.lines().count(), 3, "nothing is said of what started finishing: {heard}");
}
