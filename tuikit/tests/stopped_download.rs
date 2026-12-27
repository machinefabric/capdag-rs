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
