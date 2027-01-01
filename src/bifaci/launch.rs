//! How a cartridge entry is started.
//!
//! A scaffolded Python cartridge is `cartridge.py`, and on Unix its shebang
//! makes it directly executable. Windows has no shebang: `CreateProcess` — and
//! so every language's `exec` — refuses the file outright with
//!
//! ```text
//! %1 is not a valid Win32 application
//! ```
//!
//! `capdag dev install` therefore could not read a Python project's manifest,
//! and no scaffolded Python cartridge could be launched on the platform at all.
//! Naming the interpreter is what the shebang was doing; doing it here does it
//! on both platforms.
//!
//! One module, because starting a cartridge happens in three places — reading a
//! manifest, probing its caps, hosting it — and each of them wrote its own
//! `Command::new(entry)`. All three were wrong in the same way at once, which
//! is what having three of them buys.
//!
//! A cartridge is started in a process group of its own (on Windows, with
//! `CREATE_NEW_PROCESS_GROUP`): a terminal's Ctrl-C, Ctrl-\\ and hangup go to
//! the terminal's foreground group, which is its host's, and reach only the
//! host. The host turns a Ctrl-C into the run's stop, which reaches the
//! cartridges through the protocol. Its stdin, stdout and stderr are pipes to
//! the host, never the terminal, so a cartridge in a background group is never
//! stopped for reading or writing it.
//!
//! A hosted cartridge never outlives its host ([`spawn`]): the host tells it
//! its pid ([`HOST_PID_ENV`]), which the cartridge's runtime watches; on Linux
//! the kernel kills it when its host ends (`PR_SET_PDEATHSIG`); on Windows it
//! is in a job object that ends with the host's process.

use std::path::Path;

/// The variable a host names its own process id in, for each cartridge it
/// starts. The cartridge's runtime watches that process and, when it ends,
/// stops as it does when its stdin closes (docs 13.1). A cartridge run from a
/// command line, with no host, has no such variable and watches nothing.
pub const HOST_PID_ENV: &str = "CAPDAG_HOST_PID";

/// How an entry that is a SCRIPT is run, by extension.
///
/// Keyed on the extension rather than on the language, because the callers that
/// need it have a PATH and not a language: `project_entry` finds an entry by
/// looking, and what it finds is a filename.
const INTERPRETERS: &[(&str, &str)] = &[("py", "python3"), ("js", "node")];

/// What a COMPILED entry is called on this platform.
///
/// A scaffolded Rust cartridge declares `target/release/<name>` and Cargo
/// writes `target/release/<name>.exe`. Looking for the declared spelling found
/// nothing on Windows, so a project that had built perfectly reported that it
/// had no entry.
pub fn executable_suffix() -> &'static str {
    if cfg!(target_os = "windows") {
        ".exe"
    } else {
        ""
    }
}

/// The program that runs `entry`, and the arguments that precede the entry's
/// own.
///
/// A compiled entry runs itself. A script entry runs under `interpreter` when
/// one is given: the absolute path its install recorded
/// ([`crate::CartridgeJson::interpreter`]), which is how a Python cartridge
/// whose runtime is in its project's venv runs from any shell and under any
/// host. With none, it runs under the interpreter its extension names, found
/// on PATH.
pub fn launcher(entry: &Path, interpreter: Option<&Path>) -> (String, Vec<String>) {
    let Some(named) = script_interpreter(entry) else {
        return (entry.display().to_string(), Vec::new());
    };
    let entry = entry.display().to_string();
    if let Some(recorded) = interpreter {
        return (recorded.display().to_string(), vec![entry]);
    }
    // `python3` is the name everywhere except a Windows install, which ships
    // `python.exe` and no `python3.exe`. Asked in order, and the entry itself
    // is never the answer here: a machine with no interpreter gets a refusal
    // naming the interpreter rather than one naming the file.
    if cfg!(target_os = "windows") && named == "python3" {
        for candidate in ["python3", "python"] {
            if find_on_path(candidate).is_some() {
                return (candidate.to_string(), vec![entry]);
            }
        }
    }
    (named.to_string(), vec![entry])
}

/// The interpreter a SCRIPT entry's extension names (`python3` for a `.py`),
/// or `None` for an entry that is a program itself.
pub fn script_interpreter(entry: &Path) -> Option<&'static str> {
    let extension = entry
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    INTERPRETERS
        .iter()
        .find(|(name, _)| *name == extension)
        .map(|(_, interpreter)| *interpreter)
}

/// The absolute path of the interpreter a script entry runs under when its
/// install recorded none, as PATH resolves it. `None` for a compiled entry,
/// and for a script whose interpreter no PATH directory holds.
pub fn path_interpreter(entry: &Path) -> Option<std::path::PathBuf> {
    let (program, leading) = launcher(entry, None);
    if leading.is_empty() {
        return None;
    }
    find_on_path(&program)
}

/// Where a bare program name resolves on this machine, as PATH finds it.
///
/// `PATHEXT` is consulted on Windows, because `python` there is `python.exe`
/// and a search for the bare name finds nothing.
fn find_on_path(program: &str) -> Option<std::path::PathBuf> {
    let path = std::env::var_os("PATH")?;
    let extensions: Vec<String> = if cfg!(target_os = "windows") {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string())
            .split(';')
            .filter(|e| !e.is_empty())
            .map(|e| e.to_lowercase())
            .collect()
    } else {
        vec![String::new()]
    };
    std::env::split_paths(&path).find_map(|directory| {
        extensions
            .iter()
            .map(|extension| directory.join(format!("{program}{extension}")))
            .find(|candidate| candidate.is_file())
    })
}

/// A command that runs a cartridge entry, under the interpreter its install
/// recorded when it is a script (see [`launcher`]), telling it the level this
/// process listens at: the level it sends its log at
/// ([`crate::bifaci::cartridge_log`]).
///
/// The process is started in a process group of its own (see the module's
/// documentation).
pub fn command(entry: &Path, interpreter: Option<&Path>) -> std::process::Command {
    let (program, leading) = launcher(entry, interpreter);
    let mut command = std::process::Command::new(program);
    command.args(leading).env(
        crate::bifaci::cartridge_log::LOG_LEVEL_ENV,
        crate::bifaci::cartridge_log::LogLevel::of_this_process().as_str(),
    );
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(
        &mut command,
        windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP,
    );
    command
}

/// The same, for the async host. A cartridge the host keeps running is
/// started with [`spawn`].
pub fn tokio_command(entry: &Path, interpreter: Option<&Path>) -> tokio::process::Command {
    let (program, leading) = launcher(entry, interpreter);
    let mut command = tokio::process::Command::new(program);
    command.args(leading).env(
        crate::bifaci::cartridge_log::LOG_LEVEL_ENV,
        crate::bifaci::cartridge_log::LogLevel::of_this_process().as_str(),
    );
    #[cfg(unix)]
    command.process_group(0);
    #[cfg(windows)]
    command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP);
    command
}

/// Start a cartridge from `command` (one [`tokio_command`] made, with its
/// pipes set) so that it does not outlive this process:
///
/// - it is told this process's id in [`HOST_PID_ENV`], which its runtime
///   watches;
/// - on Linux, the kernel sends it SIGKILL when the thread that started it
///   ends (`PR_SET_PDEATHSIG`). That is the thread's death, not the process's,
///   so every cartridge is started from one thread that lives as long as this
///   process (never a tokio worker or blocking-pool thread, which can end
///   while the host runs). A host that ended before the setting took hold is
///   seen in the child, which then does not run;
/// - on Windows, it is assigned to one job object this process holds, made to
///   end every process in it when its last handle closes: when this process
///   ends, however it ends, Windows closes the handle and ends the cartridges.
///
/// Must be called within a tokio runtime, whose reactor the child is
/// registered with.
pub async fn spawn(mut command: tokio::process::Command) -> std::io::Result<tokio::process::Child> {
    command.env(HOST_PID_ENV, std::process::id().to_string());
    #[cfg(target_os = "linux")]
    {
        let host = std::process::id() as libc::pid_t;
        // SAFETY: between fork and exec only async-signal-safe calls are
        // made (prctl, getppid), and the error is built without allocating.
        unsafe {
            command.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong, 0, 0, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                // The host ended between fork and prctl: its death signal was
                // never set, and the cartridge would run with no host.
                if libc::getppid() != host {
                    return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
                }
                Ok(())
            });
        }
    }
    let runtime = tokio::runtime::Handle::current();
    let (answer, answered) = tokio::sync::oneshot::channel();
    spawner()
        .lock()
        .expect("the cartridge spawner's sender is never poisoned")
        .send(Box::new(move || {
            let _entered = runtime.enter();
            let _ = answer.send(command.spawn());
        }))
        .expect("the cartridge spawner thread lives as long as the process");
    let child = answered
        .await
        .expect("the cartridge spawner thread answers every request")?;
    #[cfg(windows)]
    assign_to_host_job(&child)?;
    Ok(child)
}

type SpawnJob = Box<dyn FnOnce() + Send>;

/// The one thread every hosted cartridge is started from. It is never
/// joined and never ends: its sender is held for the process's life.
fn spawner() -> &'static std::sync::Mutex<std::sync::mpsc::Sender<SpawnJob>> {
    static SPAWNER: std::sync::OnceLock<std::sync::Mutex<std::sync::mpsc::Sender<SpawnJob>>> =
        std::sync::OnceLock::new();
    SPAWNER.get_or_init(|| {
        let (jobs, received) = std::sync::mpsc::channel::<SpawnJob>();
        std::thread::Builder::new()
            .name("capdag-cartridge-spawner".into())
            .spawn(move || {
                while let Ok(job) = received.recv() {
                    job();
                }
            })
            .expect("the cartridge spawner thread starts");
        std::sync::Mutex::new(jobs)
    })
}

/// Put `child` in the job object every cartridge of this process is in,
/// made on first use and held open until the process ends.
#[cfg(windows)]
fn assign_to_host_job(child: &tokio::process::Child) -> std::io::Result<()> {
    use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
    let Some(process) = child.raw_handle() else {
        // The child has already been collected: there is nothing to end.
        return Ok(());
    };
    let job = host_job()?;
    // SAFETY: both handles are open: the job's for the process's life, the
    // child's while `child` is.
    if unsafe { AssignProcessToJobObject(job as _, process as _) } == 0 {
        return Err(std::io::Error::other(format!(
            "the cartridge could not be put in the host's job object, which ends it with the host: {}",
            std::io::Error::last_os_error()
        )));
    }
    Ok(())
}

/// The job object, as a handle's address: made with
/// `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, and never closed by this process.
#[cfg(windows)]
fn host_job() -> std::io::Result<usize> {
    use windows_sys::Win32::System::JobObjects::{
        CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    static JOB: std::sync::OnceLock<Result<usize, String>> = std::sync::OnceLock::new();
    let made = JOB.get_or_init(|| {
        // SAFETY: no security attributes and no name: an anonymous job.
        let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if job.is_null() {
            return Err(format!(
                "the host's job object, which ends its cartridges with it, could not be made: {}",
                std::io::Error::last_os_error()
            ));
        }
        // SAFETY: a zeroed limit structure is valid; only the flag is set.
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: `job` is open and `limits` is the structure the class names.
        let set = unsafe {
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &limits as *const _ as *const core::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if set == 0 {
            return Err(format!(
                "the host's job object could not be made to end its cartridges with it: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(job as usize)
    });
    made.clone().map_err(std::io::Error::other)
}

/// How much of what a probed cartridge writes on stderr is kept: the end of
/// it, where a crash or a refusal says why.
pub const PROBE_STDERR_TAIL: usize = 4096;

/// How often a killed cartridge's process is asked whether it has exited, and
/// how long it is asked for.
pub(crate) const REAP_POLL: std::time::Duration = std::time::Duration::from_millis(20);
const REAP_LIMIT: std::time::Duration = std::time::Duration::from_secs(10);

/// How long the last lines a cartridge wrote on stderr are waited for once its
/// process has ended. Its end ends the stream, unless a process it started
/// still holds it; what was read by then is what there is.
pub(crate) const STDERR_DRAIN_GRACE: std::time::Duration = std::time::Duration::from_millis(500);

/// Kill a cartridge's process and collect its exit — by ASKING for it.
///
/// `Child::kill().await` sends the signal and then waits to be TOLD the process
/// has gone: on unix that telling is SIGCHLD. Every kill in this file is made
/// from inside the host's one event loop, so a telling that does not come
/// parks the loop — no frame routed, no heartbeat sent, nothing failed, for
/// every cartridge the host has. That is what a wedged cartridge did to the
/// engine: the frozen process was killed, was a zombie under the engine for as
/// long as anyone looked, and the request it had been serving was never
/// failed; once, the loop came back six minutes later, when some other child
/// exited and its SIGCHLD stood in for the one that had not come.
///
/// A killed process cannot refuse to die, and whether it has is a question the
/// kernel answers at once (`try_wait`). So it is asked, a few times a second,
/// and the loop never depends on being told. A process that has still not
/// exited after `REAP_LIMIT` is one the kernel cannot end; that is said, and
/// the loop goes on — the `Child` is dropped by its owner and reaped whenever
/// it does go.
///
/// What the cartridge itself started goes with it, on Unix: it is in the
/// cartridge's process group, which nothing else is in ([`command`]), and a
/// wrapper that is killed alone leaves the program it started running, with the
/// wrapper's pipes in its hands. On Windows such a process goes on until this
/// one ends ([`spawn`]), and nothing here waits for it.
pub async fn kill_and_reap(child: &mut tokio::process::Child) {
    let pid = child.id();
    // A process not collected yet keeps its id, so the group of that id is its
    // own, if it leads one at all.
    #[cfg(unix)]
    if let Some(group) = pid.and_then(|pid| libc::pid_t::try_from(pid).ok()) {
        // SAFETY: killpg touches no memory of this process.
        if unsafe { libc::killpg(group, libc::SIGKILL) } == -1 {
            let error = std::io::Error::last_os_error();
            tracing::debug!(target: "host_runtime", ?pid, %error, "a cartridge's process group could not be signalled");
        }
    }
    if let Err(error) = child.start_kill() {
        // Already gone and already collected is the ordinary way for this to
        // fail; `try_wait` below says which it was.
        tracing::debug!(target: "host_runtime", ?pid, %error, "a cartridge process could not be signalled");
    }
    let asked_from = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) => {}
            Err(error) => {
                tracing::error!(target: "host_runtime", ?pid, %error, "a killed cartridge process cannot be asked whether it has exited");
                return;
            }
        }
        if asked_from.elapsed() >= REAP_LIMIT {
            tracing::error!(
                target: "host_runtime",
                ?pid,
                "a cartridge process was killed and has not exited after {}s — going on without it",
                REAP_LIMIT.as_secs()
            );
            return;
        }
        tokio::time::sleep(REAP_POLL).await;
    }
}

/// The last [`PROBE_STDERR_TAIL`] bytes a cartridge writes on stderr, read as it
/// writes them.
struct StderrTail {
    kept: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    drain: tokio::task::JoinHandle<()>,
}

impl StderrTail {
    /// Drain `stderr` to its end, so that a cartridge that writes a lot is never
    /// blocked on it, and keep the end of it.
    fn of(mut stderr: tokio::process::ChildStderr) -> Self {
        let kept: std::sync::Arc<std::sync::Mutex<Vec<u8>>> = Default::default();
        let keeps = kept.clone();
        let drain = tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            let mut buffer = [0u8; 4096];
            while let Ok(read) = stderr.read(&mut buffer).await {
                if read == 0 {
                    return;
                }
                let mut tail = keeps.lock().expect("a stderr tail is never poisoned");
                tail.extend_from_slice(&buffer[..read]);
                let over = tail.len().saturating_sub(PROBE_STDERR_TAIL);
                tail.drain(..over);
            }
        });
        Self { kept, drain }
    }

    /// `message`, followed by what the cartridge, which has ended, wrote on
    /// stderr when it wrote anything. Waits [`STDERR_DRAIN_GRACE`] at most.
    async fn quoted(mut self, message: String) -> String {
        let _ = tokio::time::timeout(STDERR_DRAIN_GRACE, &mut self.drain).await;
        self.drain.abort();
        let tail = std::mem::take(&mut *self.kept.lock().expect("a stderr tail is never poisoned"));
        if tail.iter().all(u8::is_ascii_whitespace) {
            return message;
        }
        format!(
            "{message}\n--- cartridge stderr (last {} bytes) ---\n{}",
            tail.len(),
            String::from_utf8_lossy(&tail).trim_end()
        )
    }
}

/// Why a cartridge that was started only to be asked who it is did not say. Which
/// cartridge it was is its caller's to say: the same bytes may be installed in
/// several places.
#[derive(Debug, thiserror::Error)]
pub enum NotGreeted {
    #[error("it could not be started: {0}")]
    NotStarted(std::io::Error),
    /// It was started, and why it did not greet, with what it wrote on stderr.
    #[error("{0}")]
    Failed(String),
    /// The same, of one that said nothing in the time it had.
    #[error("{0}")]
    Late(String),
}

/// Start a cartridge, take its greeting, and stop it again: the manifest it
/// greets with. It has `limit` to greet, and no end of this waits for the
/// cartridge: whatever it does, or leaves running, this returns.
///
/// Such a start never lets the cartridge write on the caller's own stderr:
/// whoever ran the command owns that stream — a terminal interface drawing
/// on it, a pipe being parsed — and a cartridge's start-up chatter has no
/// place in it. What it wrote is quoted when it does not greet.
pub async fn greeted_manifest(
    path: &Path,
    interpreter: Option<&Path>,
    limit: std::time::Duration,
) -> Result<Vec<u8>, NotGreeted> {
    use crate::{handshake, FrameReader, FrameWriter};
    use tokio::io::{BufReader, BufWriter};

    // Through the launcher, because a dev cartridge's entry may be a script
    // and Windows cannot execute one.
    let mut command = tokio_command(path, interpreter);
    command
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let mut child = spawn(command).await.map_err(NotGreeted::NotStarted)?;
    let stderr = StderrTail::of(child.stderr.take().expect("its stderr is a pipe"));
    let mut reader = FrameReader::new(BufReader::new(child.stdout.take().expect("its stdout is a pipe")));
    let mut writer = FrameWriter::new(BufWriter::new(child.stdin.take().expect("its stdin is a pipe")));

    let greeted = tokio::time::timeout(limit, handshake(&mut reader, &mut writer)).await;
    // It has said who it is, or will not: there is no clean exit to wait for.
    kill_and_reap(&mut child).await;
    match greeted {
        Ok(Ok(result)) => Ok(result.manifest),
        Ok(Err(e)) => Err(NotGreeted::Failed(stderr.quoted(format!("HELLO failed: {e}")).await)),
        Err(_) => {
            let waited = limit.as_secs_f64().round();
            let why = format!("it was started but did not greet its host within {waited} s, so it was stopped");
            Err(NotGreeted::Late(stderr.quoted(why).await))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    // TEST25132: a cartridge that fails its greeting and leaves a program running
    // that holds its stderr and its stdout is done with at once, with what it
    // wrote; and the program it started ends with it. The same when it greets too
    // late.
    #[cfg(unix)]
    #[tokio::test]
    async fn test25132_what_a_cartridge_leaves_running_holds_no_greeting_open() {
        use std::os::unix::fs::PermissionsExt;
        let limit = std::time::Duration::from_secs(2);
        for (does, why) in [
            ("echo this is no greeting", "HELLO failed"),
            ("wait", "was started but did not greet its host within 2 s"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (entry, child) = (dir.path().join("cart"), dir.path().join("child"));
            let script = format!("#!/bin/sh\nsleep 300 &\necho $! > '{}'\necho a library is missing >&2\n{does}\n", child.display());
            std::fs::write(&entry, script).unwrap();
            std::fs::set_permissions(&entry, std::fs::Permissions::from_mode(0o755)).unwrap();

            let began = std::time::Instant::now();
            let greeted = tokio::time::timeout(limit * 5, greeted_manifest(&entry, None, limit)).await;
            let said = greeted.expect("it is done with").expect_err("it does not greet").to_string();
            assert!(began.elapsed() < limit * 2, "{:?}", began.elapsed());
            assert!(said.contains(why) && said.contains("a library is missing"), "{said}");

            let left: libc::pid_t = std::fs::read_to_string(&child).unwrap().trim().parse().unwrap();
            let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
            // SAFETY: signal 0 only asks whether the process is there.
            while unsafe { libc::kill(left, 0) } == 0 {
                assert!(std::time::Instant::now() < end, "what it started still runs");
                tokio::time::sleep(REAP_POLL).await;
            }
        }
    }

    /// TEST7162: a script cartridge is started through its interpreter.
    #[test]
    fn test7162_a_script_entry_is_launched_through_an_interpreter() {
        let entry = PathBuf::from("proj").join("cartridge.py");
        let (program, leading) = launcher(&entry, None);
        assert_ne!(
            program,
            entry.display().to_string(),
            "a .py must not be launched as a program"
        );
        assert_eq!(leading, vec![entry.display().to_string()]);

        // Case does not decide it.
        let (program, _) = launcher(Path::new("CARTRIDGE.PY"), None);
        assert_ne!(program, "CARTRIDGE.PY", "extension matching is case-blind");
    }

    /// TEST7449: a script runs under the interpreter its install recorded.
    ///
    /// A Python cartridge's runtime is installed in its project's venv, not in
    /// any interpreter a PATH lookup finds: run under `python3` it fails on
    /// `import capdag`. The recorded interpreter is the one that has it, and a
    /// compiled entry, which needs none, is not started through one.
    #[test]
    fn test7449_a_script_runs_under_its_recorded_interpreter() {
        let entry = PathBuf::from("proj").join("cartridge.py");
        let venv = PathBuf::from("proj").join(".venv").join("bin").join("python");
        let (program, leading) = launcher(&entry, Some(&venv));
        assert_eq!(program, venv.display().to_string());
        assert_eq!(leading, vec![entry.display().to_string()]);

        let compiled = PathBuf::from("target").join("release").join("tagger");
        let (program, leading) = launcher(&compiled, Some(&venv));
        assert_eq!(program, compiled.display().to_string(), "a compiled entry runs itself");
        assert!(leading.is_empty());
    }

    /// TEST7163: a compiled cartridge is started as itself.
    ///
    /// The rule keys on the extension, so it has to leave alone the entries
    /// that already are programs. Running a Rust cartridge's binary through an
    /// interpreter would be a new failure invented by the fix.
    #[test]
    fn test7163_a_compiled_entry_runs_itself() {
        let entry = PathBuf::from("target")
            .join("release")
            .join(format!("mood-tagger{}", executable_suffix()));
        let (program, leading) = launcher(&entry, None);
        assert_eq!(program, entry.display().to_string());
        assert!(leading.is_empty(), "a compiled entry takes no leading arguments");
    }

    /// TEST7164: a compiled entry carries the platform's suffix.
    ///
    /// The stub declares `target/release/<name>` — one string, vendored into
    /// four mirrors, so it cannot carry one platform's spelling. Cargo writes
    /// `<name>.exe` on Windows, and looking for the declared spelling found
    /// nothing: a project that had built perfectly reported that it had no
    /// entry.
    #[test]
    fn test7164_a_compiled_entry_carries_the_platforms_suffix() {
        if cfg!(target_os = "windows") {
            assert_eq!(executable_suffix(), ".exe");
        } else {
            assert_eq!(executable_suffix(), "");
        }
    }

    /// TEST7165: the entry's own arguments come after the interpreter's.
    ///
    /// `command(entry).arg("manifest")` has to produce
    /// `python3 cartridge.py manifest` and never
    /// `python3 manifest cartridge.py`, which would ask the interpreter to run
    /// a file called `manifest`.
    #[test]
    fn test7165_the_entrys_arguments_follow_it() {
        let entry = PathBuf::from("proj").join("cartridge.py");
        let mut built = command(&entry, None);
        built.arg("manifest");
        let argv: Vec<String> = built
            .get_args()
            .map(|a| a.to_string_lossy().to_string())
            .collect();
        assert_eq!(argv.last().map(String::as_str), Some("manifest"));
        assert!(
            argv[argv.len() - 2].ends_with("cartridge.py"),
            "the entry must precede its own arguments: {argv:?}"
        );
    }

    /// TEST12165: nothing starts a process except through here.
    ///
    /// Starting a cartridge happened in four places, each writing its own
    /// `Command::new(entry)`. Three were routed through this module; the
    /// orchestrator's manifest discovery was not, and a Python dev cartridge
    /// failed there on Windows with "%1 is not a valid Win32 application" while
    /// every other start of it worked. A fifth would be missed the same way, so
    /// the source is read for one.
    #[test]
    fn test12165_every_process_start_goes_through_the_launcher() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut found = Vec::new();
        let mut stack = vec![src];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).expect("reading src") {
                let path = entry.expect("an entry").path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                if path.extension().and_then(|e| e.to_str()) != Some("rs")
                    || path.ends_with("launch.rs")
                {
                    continue;
                }
                let text = std::fs::read_to_string(&path).expect("reading a source file");
                for (number, line) in text.lines().enumerate() {
                    let code = line.split("//").next().unwrap_or("");
                    if code.contains("Command::new(") {
                        found.push(format!("{}:{}", path.display(), number + 1));
                    }
                }
            }
        }
        assert!(
            found.is_empty(),
            "a process is started outside bifaci::launch, so a script entry \
             cannot run there on Windows: {found:?}"
        );
    }
}
