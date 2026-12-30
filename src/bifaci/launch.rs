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

/// Drain a started cartridge's stderr and keep its last
/// [`PROBE_STDERR_TAIL`] bytes, for a start that only asks the cartridge who
/// it is (its manifest) and stops it again.
///
/// Such a start never lets the cartridge write on the caller's own stderr:
/// whoever ran the command owns that stream — a terminal interface drawing
/// on it, a pipe being parsed — and a cartridge's start-up chatter has no
/// place in it. What it wrote is not thrown away either: a probe that fails
/// says what the cartridge said ([`with_stderr`]). The pipe is drained to its
/// end, so a cartridge that writes a lot is never blocked on it; the task
/// ends when the process does.
pub fn drain_stderr_tail(stderr: tokio::process::ChildStderr) -> StderrTail {
    let bytes = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let kept = bytes.clone();
    let drain = tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut stderr = stderr;
        let mut buffer = [0u8; 4096];
        loop {
            match stderr.read(&mut buffer).await {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    let mut tail = kept.lock().expect("a stderr tail's lock is never poisoned");
                    tail.extend_from_slice(&buffer[..read]);
                    let over = tail.len().saturating_sub(PROBE_STDERR_TAIL);
                    tail.drain(..over);
                }
            }
        }
    });
    StderrTail { bytes, drain }
}

/// What [`drain_stderr_tail`] keeps.
pub struct StderrTail {
    bytes: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    drain: tokio::task::JoinHandle<()>,
}

/// `message`, followed by what the cartridge wrote on stderr when it wrote
/// anything. Call it once the process has been stopped, whose end ends the
/// stream. A descendant that still holds it keeps it open: the drain is given
/// [`STDERR_DRAIN_GRACE`](crate::bifaci::host_runtime::STDERR_DRAIN_GRACE), and
/// what was read by then is what is quoted.
pub async fn with_stderr(message: String, mut tail: StderrTail) -> String {
    if tokio::time::timeout(crate::bifaci::host_runtime::STDERR_DRAIN_GRACE, &mut tail.drain).await.is_err() {
        tail.drain.abort();
    }
    let bytes = tail.bytes.lock().expect("a stderr tail's lock is never poisoned");
    if bytes.iter().all(|byte| byte.is_ascii_whitespace()) {
        return message;
    }
    format!(
        "{message}\n--- cartridge stderr (last {} bytes) ---\n{}",
        bytes.len(),
        String::from_utf8_lossy(&bytes).trim_end()
    )
}

/// Stops a cartridge started only to be asked who it is, with whatever it
/// started itself, when dropped: its process group is its own ([`command`]).
/// On Windows it stops nothing, and the cartridge alone is stopped.
///
/// Drop it before the process is waited for: until then its id is nobody
/// else's. Declared after the `Child`, it is dropped before it.
pub struct GroupStop {
    #[cfg(unix)]
    leader: Option<libc::pid_t>,
}

impl GroupStop {
    pub fn of(child: &tokio::process::Child) -> Self {
        #[cfg(windows)]
        let _ = child;
        Self {
            #[cfg(unix)]
            leader: child.id().map(|pid| pid as libc::pid_t),
        }
    }
}

#[cfg(unix)]
impl Drop for GroupStop {
    fn drop(&mut self) {
        if let Some(leader) = self.leader {
            // SAFETY: a signal to the group this process made for its child,
            // which has not been waited for. None left in it is no error here.
            unsafe { libc::kill(-leader, libc::SIGKILL) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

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
