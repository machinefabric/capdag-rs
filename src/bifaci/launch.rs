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
//! is in a job object that ends with the host's process. And nothing it starts
//! outlives it ([`CartridgeProcess`]).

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

/// A cartridge's process, with everything it starts: the processes it leaves
/// running end when it ends, however it ended, and when this is dropped. One of
/// them may hold its output or its stderr open, and would otherwise outlive it.
///
/// They are its process group ([`command`]), which nothing else is in; on Windows
/// a job object of its own, inside its host's. On Unix a process that has left the
/// group goes on, so nothing waits for an end of a pipe without a limit.
#[derive(Debug)]
pub struct CartridgeProcess {
    child: tokio::process::Child,
    #[cfg(windows)]
    job: job::Job,
}

/// Start a cartridge from `command` (one [`tokio_command`] made, whose pipes this
/// sets) so that it does not outlive this process:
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
///   It is made suspended, and begins only when it is in that job object and in
///   its own: what it starts as its first act is in them too.
///
/// Must be called within a tokio runtime, whose reactor the child is
/// registered with.
pub async fn spawn(mut command: tokio::process::Command) -> std::io::Result<CartridgeProcess> {
    command
        .env(HOST_PID_ENV, std::process::id().to_string())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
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
    #[cfg(windows)]
    let job = {
        use windows_sys::Win32::System::Threading::{CREATE_NEW_PROCESS_GROUP, CREATE_SUSPENDED};
        command.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_SUSPENDED);
        job::Job::new()?
    };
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
    #[cfg(not(windows))]
    return Ok(CartridgeProcess { child });
    #[cfg(windows)]
    {
        #[cfg(test)]
        tests::before_it_has_hold(child.id()).await;
        let mut process = CartridgeProcess { child, job };
        if let Err(error) = process.begin() {
            process.end().await;
            return Err(error);
        }
        Ok(process)
    }
}

impl CartridgeProcess {
    /// Its process id, until its exit has been collected.
    pub fn id(&self) -> Option<u32> {
        self.child.id()
    }

    /// What it reads; taken once.
    pub fn stdin(&mut self) -> tokio::process::ChildStdin {
        self.child.stdin.take().expect("its stdin is a pipe, and is taken once")
    }

    /// What it writes; taken once.
    pub fn stdout(&mut self) -> tokio::process::ChildStdout {
        self.child.stdout.take().expect("its stdout is a pipe, and is taken once")
    }

    /// What it writes on stderr; taken once.
    pub fn stderr(&mut self) -> tokio::process::ChildStderr {
        self.child.stderr.take().expect("its stderr is a pipe, and is taken once")
    }

    /// Wait, by asking, for the cartridge to exit by itself: its exit status, or
    /// `None` when it is still running after `limit`. What an exited one left
    /// running is ended.
    pub async fn exited(&mut self, limit: std::time::Duration) -> std::io::Result<Option<std::process::ExitStatus>> {
        let asked_from = std::time::Instant::now();
        loop {
            // Before its exit is collected: until then no other group can have
            // its id.
            if self.has_exited()? {
                self.end_what_it_started();
                if let Some(status) = self.child.try_wait()? {
                    return Ok(Some(status));
                }
            }
            if asked_from.elapsed() >= limit {
                return Ok(None);
            }
            tokio::time::sleep(REAP_POLL).await;
        }
    }

    /// Whether it has exited, collected or not.
    #[cfg(unix)]
    fn has_exited(&mut self) -> std::io::Result<bool> {
        let Some(pid) = self.child.id() else { return Ok(true) };
        // SAFETY: a zeroed siginfo_t is valid, and is all that is written.
        // WNOWAIT leaves the exit to be collected.
        unsafe {
            let mut exited: libc::siginfo_t = std::mem::zeroed();
            let asked = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
            if libc::waitid(libc::P_PID, pid as libc::id_t, &mut exited, asked) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(exited.si_signo == libc::SIGCHLD)
        }
    }

    #[cfg(windows)]
    fn has_exited(&mut self) -> std::io::Result<bool> {
        Ok(self.child.try_wait()?.is_some())
    }

    /// End what is in its process group, itself included.
    #[cfg(unix)]
    fn end_what_it_started(&self) {
        // A process not collected yet keeps its id, so the group of that id is
        // its own.
        let Some(group) = self.child.id().and_then(|pid| libc::pid_t::try_from(pid).ok()) else { return };
        // SAFETY: killpg touches no memory of this process.
        if unsafe { libc::killpg(group, libc::SIGKILL) } == -1 {
            let error = std::io::Error::last_os_error();
            tracing::debug!(target: "host_runtime", group, %error, "a cartridge's process group could not be signalled");
        }
    }

    /// End what is in its job object, itself included.
    #[cfg(windows)]
    fn end_what_it_started(&self) {
        if let Err(error) = self.job.end() {
            tracing::debug!(target: "host_runtime", %error, "a cartridge's job object could not be ended");
        }
    }

    /// Put it in its host's job object and in its own, and let it begin. The
    /// host's first: a job object is nested in the one its process is in.
    #[cfg(windows)]
    fn begin(&self) -> std::io::Result<()> {
        let (process, pid) = (self.child.raw_handle(), self.child.id());
        let (process, pid) = process.zip(pid).expect("a process that is suspended has not been collected");
        job::of_the_host()?.take(process)?;
        self.job.take(process)?;
        job::resume(pid)
    }

    /// End the cartridge and everything it started, and collect its exit — by
    /// ASKING for it.
    ///
    /// `Child::kill().await` sends the signal and then waits to be TOLD the process
    /// has gone: on unix that telling is SIGCHLD. A host ends its cartridges from
    /// inside its one event loop, so a telling that does not come parks the loop —
    /// no frame routed, no heartbeat sent, nothing failed, for every cartridge the
    /// host has. That is what a wedged cartridge did to the engine: the frozen
    /// process was killed, was a zombie under the engine for as long as anyone
    /// looked, and the request it had been serving was never failed; once, the loop
    /// came back six minutes later, when some other child exited and its SIGCHLD
    /// stood in for the one that had not come.
    ///
    /// A killed process cannot refuse to die, and whether it has is a question the
    /// kernel answers at once (`try_wait`). So it is asked, a few times a second,
    /// and the loop never depends on being told. A process that has still not
    /// exited after `REAP_LIMIT` is one the kernel cannot end; that is said, and
    /// the loop goes on — it is reaped whenever it does go.
    pub async fn end(&mut self) {
        let pid = self.child.id();
        self.end_what_it_started();
        if let Err(error) = self.child.start_kill() {
            // Already gone and already collected is the ordinary way for this to
            // fail; asking below says which it was.
            tracing::debug!(target: "host_runtime", ?pid, %error, "a cartridge process could not be signalled");
        }
        match self.exited(REAP_LIMIT).await {
            Ok(Some(_)) => {}
            Ok(None) => tracing::error!(
                target: "host_runtime",
                ?pid,
                "a cartridge process was killed and has not exited after {}s — going on without it",
                REAP_LIMIT.as_secs()
            ),
            Err(error) => {
                tracing::error!(target: "host_runtime", ?pid, %error, "a killed cartridge process cannot be asked whether it has exited");
            }
        }
    }
}

impl Drop for CartridgeProcess {
    fn drop(&mut self) {
        self.end_what_it_started();
    }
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

/// The job objects that end cartridges, and the processes cartridges start, on
/// Windows.
#[cfg(windows)]
mod job {
    use std::io::{Error, Result};
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
        TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows_sys::Win32::System::Threading::{OpenThread, ResumeThread, THREAD_SUSPEND_RESUME};

    fn refused(what: &str) -> Error {
        Error::other(format!("{what}: {}", Error::last_os_error()))
    }

    /// A job object: every process in it, and every process those start, ends when
    /// its last handle closes.
    #[derive(Debug)]
    pub(super) struct Job(OwnedHandle);

    impl Job {
        pub(super) fn new() -> Result<Self> {
            // SAFETY: no security attributes and no name: an anonymous job.
            let made = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if made.is_null() {
                return Err(refused("a job object, which ends a cartridge with its host, could not be made"));
            }
            // SAFETY: the handle was just made, and is this one's alone.
            let job = Self(unsafe { OwnedHandle::from_raw_handle(made as RawHandle) });
            // SAFETY: a zeroed limit structure is valid; only the flag is set.
            let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            // SAFETY: the job is open and `limits` is the structure the class names.
            let set = unsafe {
                SetInformationJobObject(
                    job.0.as_raw_handle() as _,
                    JobObjectExtendedLimitInformation,
                    &limits as *const _ as *const core::ffi::c_void,
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            };
            if set == 0 {
                return Err(refused("a job object could not be made to end the cartridge in it"));
            }
            Ok(job)
        }

        /// Put a process, by its open handle, in it.
        pub(super) fn take(&self, process: RawHandle) -> Result<()> {
            // SAFETY: both handles are open.
            if unsafe { AssignProcessToJobObject(self.0.as_raw_handle() as _, process as _) } == 0 {
                return Err(refused("the cartridge could not be put in a job object, which ends it with its host"));
            }
            Ok(())
        }

        /// End every process in it.
        pub(super) fn end(&self) -> Result<()> {
            // SAFETY: the handle is open.
            if unsafe { TerminateJobObject(self.0.as_raw_handle() as _, 1) } == 0 {
                return Err(Error::last_os_error());
            }
            Ok(())
        }
    }

    /// The job object every cartridge of this process is in, made on first use and
    /// held open until the process ends.
    pub(super) fn of_the_host() -> Result<&'static Job> {
        static JOB: std::sync::OnceLock<std::result::Result<Job, String>> = std::sync::OnceLock::new();
        JOB.get_or_init(|| Job::new().map_err(|e| e.to_string())).as_ref().map_err(|why| Error::other(why.clone()))
    }

    /// Have the process `pid`, which was made suspended, begin. It has one thread,
    /// which is not given out by who made it: it is found among the system's.
    pub(super) fn resume(pid: u32) -> Result<()> {
        // SAFETY: asks for a list of the system's threads, and touches no memory.
        let threads = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
        if threads == INVALID_HANDLE_VALUE {
            return Err(refused("the cartridge cannot begin: the threads cannot be listed"));
        }
        // SAFETY: the handle was just made, and is this one's alone.
        let threads = unsafe { OwnedHandle::from_raw_handle(threads as RawHandle) };
        // SAFETY: a zeroed entry is valid once its size is set.
        let mut entry: THREADENTRY32 = unsafe { std::mem::zeroed() };
        entry.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
        // SAFETY: the list is open, and `entry` is of the size it says.
        let mut found = unsafe { Thread32First(threads.as_raw_handle() as _, &mut entry) };
        while found != 0 && entry.th32OwnerProcessID != pid {
            // SAFETY: as above.
            found = unsafe { Thread32Next(threads.as_raw_handle() as _, &mut entry) };
        }
        if found == 0 {
            return Err(refused("the cartridge cannot begin: its thread is not found"));
        }
        // SAFETY: opens the thread by its id.
        let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID) };
        if thread.is_null() {
            return Err(refused("the cartridge cannot begin: its thread cannot be opened"));
        }
        // SAFETY: the handle was just made, and is this one's alone.
        let thread = unsafe { OwnedHandle::from_raw_handle(thread as RawHandle) };
        // SAFETY: the thread is open for it.
        if unsafe { ResumeThread(thread.as_raw_handle() as _) } == u32::MAX {
            return Err(refused("the cartridge cannot begin: its thread cannot be resumed"));
        }
        Ok(())
    }
}

/// How much of what a probed cartridge writes on stderr is kept: the end of
/// it, where a crash or a refusal says why.
pub const PROBE_STDERR_TAIL: usize = 4096;

/// How often a killed cartridge's process is asked whether it has exited, and
/// how long it is asked for.
const REAP_POLL: std::time::Duration = std::time::Duration::from_millis(20);
const REAP_LIMIT: std::time::Duration = std::time::Duration::from_secs(10);

/// How long the last lines a cartridge wrote on stderr are waited for once its
/// process has ended. Its end ends the stream, unless a process it started
/// still holds it; what was read by then is what there is.
pub(crate) const STDERR_DRAIN_GRACE: std::time::Duration = std::time::Duration::from_millis(500);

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
    async fn quoted(self, message: String) -> String {
        let tail = self.read().await;
        if tail.is_empty() {
            return message;
        }
        format!("{message}\n--- cartridge stderr (last {} bytes) ---\n{tail}", tail.len())
    }

    /// What the cartridge, which has ended, wrote on stderr last. Waits
    /// [`STDERR_DRAIN_GRACE`] at most.
    async fn read(mut self) -> String {
        let _ = tokio::time::timeout(STDERR_DRAIN_GRACE, &mut self.drain).await;
        self.drain.abort();
        let tail = std::mem::take(&mut *self.kept.lock().expect("a stderr tail is never poisoned"));
        String::from_utf8_lossy(&tail).trim_end().to_string()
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
    let mut process = spawn(tokio_command(path, interpreter)).await.map_err(NotGreeted::NotStarted)?;
    let stderr = StderrTail::of(process.stderr());
    let mut reader = FrameReader::new(BufReader::new(process.stdout()));
    let mut writer = FrameWriter::new(BufWriter::new(process.stdin()));

    let greeted = tokio::time::timeout(limit, handshake(&mut reader, &mut writer)).await;
    // It has said who it is, or will not: there is no clean exit to wait for.
    process.end().await;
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

/// What a cartridge that was run for one answer came to.
pub struct Ran {
    /// How it ended; `None` when it had not within its time, and was ended.
    pub ended: Option<std::process::ExitStatus>,
    pub stdout: Vec<u8>,
    /// The end of what it wrote on stderr.
    pub stderr: String,
}

/// Run `command` (one [`tokio_command`] made) with nothing to read, until it ends,
/// for `limit` at most. What it leaves running ends with it, and no end of this
/// waits for that.
pub async fn run_within(command: tokio::process::Command, limit: std::time::Duration) -> std::io::Result<Ran> {
    use tokio::io::AsyncReadExt;
    let mut process = spawn(command).await?;
    drop(process.stdin());
    let tail = StderrTail::of(process.stderr());
    let (mut output, mut stdout) = (process.stdout(), Vec::new());
    let ended = {
        // Read as it writes, so that one that writes a lot is never blocked on it.
        let mut exited = std::pin::pin!(process.exited(limit));
        let mut reading = true;
        loop {
            tokio::select! {
                ended = &mut exited => break ended?,
                read = output.read_buf(&mut stdout), if reading => reading = read? > 0,
            }
        }
    };
    process.end().await;
    // What it had written by then; a process that left its group may hold the
    // output open.
    let rest = async { while output.read_buf(&mut stdout).await.is_ok_and(|read| read > 0) {} };
    let _ = tokio::time::timeout(STDERR_DRAIN_GRACE, rest).await;
    Ok(Ran { ended, stdout, stderr: tail.read().await })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bifaci::stand_in::{is_gone, place, Step, PACE};
    use std::path::PathBuf;

    /// How long this host takes, on Windows, to put a cartridge it has made in its
    /// job objects.
    #[cfg(windows)]
    static TAKES_HOLD_IN_MILLIS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    /// The cartridge this host has made and has not put in its job objects yet, by its
    /// process id.
    #[cfg(windows)]
    static MADE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

    #[cfg(windows)]
    pub(super) async fn before_it_has_hold(made: Option<u32>) {
        MADE.store(made.expect("it has just been made"), std::sync::atomic::Ordering::SeqCst);
        let takes = TAKES_HOLD_IN_MILLIS.load(std::sync::atomic::Ordering::SeqCst);
        tokio::time::sleep(std::time::Duration::from_millis(takes)).await;
    }

    // TEST25132: a cartridge that fails its greeting and leaves a program running
    // that holds its stderr and its stdout is done with at once, with what it
    // wrote; and the program it started ends with it. The same when it greets too
    // late.
    #[tokio::test]
    async fn test25132_what_a_cartridge_leaves_running_holds_no_greeting_open() {
        let limit = std::time::Duration::from_secs(2) * PACE;
        let late = format!("was started but did not greet its host within {} s", limit.as_secs());
        for (then, why) in [(Step::Print("this is no greeting"), "HELLO failed"), (Step::Sleep(300), late.as_str())] {
            let dir = tempfile::tempdir().unwrap();
            let left = dir.path().join("left");
            let entry = place(&dir.path().join("cart"), &[Step::Leave(&left), Step::Say("a library is missing"), then]);

            let began = std::time::Instant::now();
            let greeted = tokio::time::timeout(limit * 5, greeted_manifest(&entry, None, limit)).await;
            let said = greeted.expect("it is done with").expect_err("it does not greet").to_string();
            assert!(began.elapsed() < limit * 2, "{:?}", began.elapsed());
            assert!(said.contains(why) && said.contains("a library is missing"), "{said}");
            is_gone(&left).await;
        }
    }

    // TEST25266: a cartridge whose first act is to start a program does not leave it
    // running, even where its host takes long to get hold of the cartridge.
    #[tokio::test]
    async fn test25266_what_a_cartridge_starts_first_ends_with_it() {
        #[cfg(windows)]
        TAKES_HOLD_IN_MILLIS.store(3_000, std::sync::atomic::Ordering::SeqCst);
        let dir = tempfile::tempdir().unwrap();
        let left = dir.path().join("left");
        let entry = place(&dir.path().join("cart"), &[Step::LeaveQuietly(&left), Step::Sleep(300)]);
        let mut process = spawn(tokio_command(&entry, None)).await.expect("it starts");
        #[cfg(windows)]
        TAKES_HOLD_IN_MILLIS.store(0, std::sync::atomic::Ordering::SeqCst);
        assert!(!cfg!(windows) || !left.exists(), "it did not begin before its host had hold of it");
        while !left.exists() {
            tokio::time::sleep(REAP_POLL).await;
        }
        process.end().await;
        is_gone(&left).await;
    }

    // TEST25335: the connection of a host ends with the host's process, also where that
    // is killed in the moment in which it has made a cartridge and has not put it in a
    // job object yet: that cartridge is left, and holds nothing of the connection.
    #[cfg(windows)]
    #[tokio::test]
    async fn test25335_a_hosts_connection_ends_with_it_whatever_it_was_starting() {
        use crate::bifaci::local_socket::{LocalListener, UnixStream};
        use std::sync::atomic::Ordering::SeqCst;
        use std::time::Duration;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        const HOST_IN: &str = "TEST25335_HOST_IN";
        const LIMIT: Duration = Duration::from_secs(60);

        // This test's own program, run a second time, is the host.
        if let Some(dir) = std::env::var_os(HOST_IN).map(PathBuf::from) {
            TAKES_HOLD_IN_MILLIS.store(LIMIT.as_millis() as u64 * 2, SeqCst);
            let listener = LocalListener::bind(dir.join("host.sock")).expect("it listens");
            let (_read, mut write) = listener.accept().await.expect("its peer connects").into_split();
            let entry = place(&dir.join("cart"), &[Step::Sleep(300)]);
            let _starting = tokio::spawn(async move { spawn(tokio_command(&entry, None)).await.map(|_| ()) });
            while MADE.load(SeqCst) == 0 {
                tokio::time::sleep(REAP_POLL).await;
            }
            write.write_all(&MADE.load(SeqCst).to_le_bytes()).await.expect("its peer is told");
            write.flush().await.expect("its peer is told");
            tokio::time::sleep(LIMIT).await;
            panic!("nobody has ended this host");
        }

        /// The host, and the cartridge it leaves, which nothing else ends.
        struct Left(std::process::Child, Option<u32>);
        impl Drop for Left {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
                if let Some(pid) = self.1 {
                    let _ = std::process::Command::new("taskkill").args(["/F", "/PID", &pid.to_string()]).output();
                }
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let host = std::process::Command::new(std::env::current_exe().expect("this test's own program"))
            .args(["--exact", "--nocapture"])
            .arg("bifaci::launch::tests::test25335_a_hosts_connection_ends_with_it_whatever_it_was_starting")
            .env(HOST_IN, dir.path())
            .stdin(std::process::Stdio::null())
            .spawn()
            .expect("the host starts");
        let mut left = Left(host, None);
        let connected = async {
            loop {
                if let Ok(connection) = UnixStream::connect(dir.path().join("host.sock")).await {
                    return connection;
                }
                tokio::time::sleep(REAP_POLL).await;
            }
        };
        let (mut read, _write) = tokio::time::timeout(LIMIT, connected).await.expect("the host listens").into_split();
        let mut made = [0u8; 4];
        tokio::time::timeout(LIMIT, read.read_exact(&mut made)).await.expect("it makes a cartridge").expect("it says so");
        left.1 = Some(u32::from_le_bytes(made));

        left.0.kill().expect("the host runs");
        left.0.wait().expect("the host has ended");
        let said = tokio::time::timeout(Duration::from_secs(10), read.read(&mut made)).await;
        // A process that is killed may reset the connection rather than close it.
        let ends = said.expect("the connection is held open by what the host left").unwrap_or(0);
        assert_eq!(ends, 0, "nothing more is said");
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
