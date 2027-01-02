//! Cartridges that tests install and a host starts: a script each, which takes the
//! steps it is given, one after the other, and ends. They run as a shell script on
//! Unix and as a batch file on Windows, and every process one starts there is a
//! child of its own.

use std::path::{Path, PathBuf};
use std::time::Duration;

/// The entry of a stand-in, by the name its system starts.
pub(crate) const ENTRY: &str = if cfg!(windows) { "cart.cmd" } else { "cart" };

/// How much longer than elsewhere a test gives a stand-in: Windows starts a process
/// slowly.
pub(crate) const PACE: u32 = if cfg!(windows) { 4 } else { 1 };

/// What a stand-in does.
pub(crate) enum Step<'a> {
    /// Adds the words, as a line, to the file.
    Note(&'a str, &'a Path),
    /// Adds a line that is never the same to the file.
    Log(&'a Path),
    /// Writes what the file holds.
    Write(&'a Path),
    /// Writes the words.
    Print(&'a str),
    /// Writes the words on stderr.
    Say(&'a str),
    Sleep(u32),
    /// Leaves a process running, which adds to the file as long as it runs, and goes
    /// on once it does. It holds the stand-in's output and stderr open.
    Leave(&'a Path),
    /// The same, holding neither open.
    LeaveQuietly(&'a Path),
    Exit(u32),
}

/// Write a stand-in that takes `steps` in `dir`, over the one that is there, and
/// give its entry.
pub(crate) fn place(dir: &Path, steps: &[Step]) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let entry = dir.join(ENTRY);
    let steps: Vec<String> = steps.iter().map(step).collect();
    // A batch file is read line by line as it runs: as one, nothing more is read of
    // one that was replaced.
    #[cfg(windows)]
    std::fs::write(&entry, format!("@({})\r\n", steps.join("&"))).unwrap();
    #[cfg(unix)]
    {
        std::fs::write(&entry, format!("#!/bin/sh\n{}\n", steps.join("\n"))).unwrap();
        std::fs::set_permissions(&entry, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    }
    entry
}

#[cfg(unix)]
fn step(step: &Step) -> String {
    match step {
        Step::Note(words, file) => format!("echo '{words}' >> '{}'", file.display()),
        Step::Log(file) => format!("echo $$ $(date +%s%N) >> '{}'", file.display()),
        Step::Write(file) => format!("cat '{}'", file.display()),
        Step::Print(words) => format!("echo '{words}'"),
        Step::Say(words) => format!("echo '{words}' >&2"),
        Step::Sleep(seconds) => format!("sleep {seconds}"),
        Step::Leave(file) => leave(file, ""),
        Step::LeaveQuietly(file) => leave(file, " >/dev/null 2>&1"),
        Step::Exit(code) => format!("exit {code}"),
    }
}

#[cfg(unix)]
fn leave(file: &Path, quietly: &str) -> String {
    let file = file.display();
    format!("(while :; do echo runs >> '{file}'; sleep 0.1; done){quietly} &\nwhile [ ! -e '{file}' ]; do sleep 0.01; done")
}

#[cfg(windows)]
fn step(step: &Step) -> String {
    // The redirection comes first: a digit that ends the words would name a handle.
    match step {
        Step::Note(words, file) => format!(">>\"{}\" echo {words}", file.display()),
        Step::Log(file) => format!(">>\"{}\" echo %random% %random% %time%", file.display()),
        Step::Write(file) => format!("type \"{}\"", file.display()),
        Step::Print(words) => format!("echo {words}"),
        Step::Say(words) => format!(">&2 echo {words}"),
        Step::Sleep(seconds) => format!("ping -n {} 127.0.0.1 >nul", seconds + 1),
        Step::Leave(file) => leave(file, false),
        Step::LeaveQuietly(file) => leave(file, true),
        Step::Exit(code) => format!("exit {code}"),
    }
}

#[cfg(windows)]
fn leave(file: &Path, quietly: bool) -> String {
    let (does, file) = (file.with_extension("cmd"), file.display());
    std::fs::write(&does, format!("@echo off\r\n:again\r\n>>\"{file}\" echo runs\r\nping -n 2 127.0.0.1 >nul\r\ngoto again\r\n")).unwrap();
    // `start` hands this one's output on, whatever it is told; PowerShell does not.
    let start = match quietly {
        true => format!("powershell -NoProfile -Command \"Start-Process -WindowStyle Hidden '{}'\"", does.display()),
        false => format!("start \"\" /b cmd /c \"{}\"", does.display()),
    };
    // In brackets: a step after it would else be the loop's, and not taken at all
    // where the file is there already.
    format!(
        "{start}&(for /l %%i in (1,1,60) do @if not exist \"{file}\" ping -n 2 127.0.0.1 >nul)"
    )
}

/// Wait until what a stand-in left running, by the file it adds to, has ended.
pub(crate) async fn is_gone(file: &Path) {
    let size = || std::fs::metadata(file).expect("it ran").len();
    let began = std::time::Instant::now();
    loop {
        let before = size();
        tokio::time::sleep(Duration::from_secs(1) * PACE).await;
        if size() == before {
            return;
        }
        assert!(began.elapsed() < Duration::from_secs(5) * PACE, "what a cartridge left running still runs");
    }
}
