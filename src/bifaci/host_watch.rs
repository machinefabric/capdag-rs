//! The watch a hosted cartridge keeps on its host (docs 13.1, "When the host
//! goes").
//!
//! A host names its process id in [`HOST_PID_ENV`] for every cartridge it
//! starts (`bifaci::launch::spawn`). The cartridge's runtime watches that
//! process and, when it ends, stops as it does when its stdin closes. That is
//! what ends a cartridge whose host was killed or crashed without closing its
//! stdin cleanly: on macOS there is no parent-death signal, and on every
//! system a handler that never reads stdin would otherwise run on.
//!
//! How the process is watched, by system:
//!
//! - Linux: a pidfd (`pidfd_open`), readable when the process ends;
//! - macOS and the BSDs: `kqueue` with `EVFILT_PROC`/`NOTE_EXIT`;
//! - Windows: `OpenProcess` and `WaitForSingleObject`;
//! - where the system refuses those (an old kernel, a sandbox), a poll of the
//!   process every second.
//!
//! A cartridge started from a command line has no host and no variable, and
//! watches nothing.

pub use crate::bifaci::launch::HOST_PID_ENV;

/// How often the fallback poll asks whether the host is still running.
const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

/// The host process this cartridge was started by, as [`HOST_PID_ENV`]
/// names it: `None` when it names none (a cartridge run from a command line),
/// an error naming the variable when its value is no process id.
pub fn host_pid_from_env() -> Result<Option<u32>, String> {
    let Some(value) = std::env::var_os(HOST_PID_ENV) else {
        return Ok(None);
    };
    let text = value
        .to_str()
        .ok_or_else(|| format!("{HOST_PID_ENV} is not text: {value:?}"))?;
    match text.parse::<u32>() {
        Ok(pid) if pid > 0 => Ok(Some(pid)),
        _ => Err(format!(
            "{HOST_PID_ENV} must be the host's process id, a positive whole number; it is {text:?}"
        )),
    }
}

/// Call `ended` once the process `pid` has ended, from a thread of its own.
/// A process that has already ended is reported at once.
pub fn watch(pid: u32, ended: impl FnOnce() + Send + 'static) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("capdag-host-watch".into())
        .spawn(move || {
            wait_for_exit(pid);
            ended();
        })
        .map(|_| ())
}

/// Block until `pid` has ended.
fn wait_for_exit(pid: u32) {
    match wait_natively(pid) {
        Native::Ended => {}
        Native::Unavailable => poll_until_gone(pid),
    }
}

enum Native {
    /// The process has ended (or had already).
    Ended,
    /// The system offers no way to wait on it here: poll instead.
    Unavailable,
}

#[cfg(target_os = "linux")]
fn wait_natively(pid: u32) -> Native {
    // SAFETY: pidfd_open takes a pid and flags and returns a descriptor or -1.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) };
    if fd < 0 {
        return match std::io::Error::last_os_error().raw_os_error() {
            Some(libc::ESRCH) => Native::Ended,
            _ => Native::Unavailable,
        };
    }
    let fd = fd as libc::c_int;
    let mut poll = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    loop {
        // SAFETY: one valid pollfd; -1 waits without a time limit.
        let ready = unsafe { libc::poll(&mut poll, 1, -1) };
        if ready > 0 {
            break;
        }
        if ready < 0 && std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
            // SAFETY: fd is ours.
            unsafe { libc::close(fd) };
            return Native::Unavailable;
        }
    }
    // SAFETY: fd is ours.
    unsafe { libc::close(fd) };
    Native::Ended
}

#[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd", target_os = "netbsd", target_os = "openbsd", target_os = "dragonfly"))]
fn wait_natively(pid: u32) -> Native {
    // SAFETY: kqueue takes nothing and returns a descriptor or -1.
    let queue = unsafe { libc::kqueue() };
    if queue < 0 {
        return Native::Unavailable;
    }
    // SAFETY: a zeroed kevent is valid; the fields that matter are set.
    let mut change: libc::kevent = unsafe { std::mem::zeroed() };
    change.ident = pid as _;
    change.filter = libc::EVFILT_PROC as _;
    change.flags = (libc::EV_ADD | libc::EV_ONESHOT) as _;
    change.fflags = libc::NOTE_EXIT as _;
    // SAFETY: a zeroed kevent is valid output space.
    let mut event: libc::kevent = unsafe { std::mem::zeroed() };
    let outcome = loop {
        // SAFETY: one change in, room for one event out, no time limit.
        let got = unsafe { libc::kevent(queue, &change, 1, &mut event, 1, std::ptr::null()) };
        if got > 0 {
            // A registration the kernel refused comes back as an EV_ERROR event.
            if event.flags as u32 & libc::EV_ERROR as u32 != 0 {
                break if event.data as i32 == libc::ESRCH { Native::Ended } else { Native::Unavailable };
            }
            break Native::Ended;
        }
        match std::io::Error::last_os_error().raw_os_error() {
            Some(libc::EINTR) => {
                // The registration is in place once a call has got as far as
                // waiting; registering again is harmless (EV_ADD).
                continue;
            }
            Some(libc::ESRCH) => break Native::Ended,
            _ => break Native::Unavailable,
        }
    };
    // SAFETY: queue is ours.
    unsafe { libc::close(queue) };
    outcome
}

#[cfg(windows)]
fn wait_natively(pid: u32) -> Native {
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_INVALID_PARAMETER, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{OpenProcess, WaitForSingleObject, INFINITE, PROCESS_SYNCHRONIZE};
    // SAFETY: OpenProcess returns a handle or null.
    let process = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if process.is_null() {
        // No process has this id: it has ended.
        return if std::io::Error::last_os_error().raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
            Native::Ended
        } else {
            Native::Unavailable
        };
    }
    // SAFETY: process is an open handle with SYNCHRONIZE access.
    let waited = unsafe { WaitForSingleObject(process, INFINITE) };
    // SAFETY: process is ours.
    unsafe { CloseHandle(process) };
    if waited == WAIT_OBJECT_0 {
        Native::Ended
    } else {
        Native::Unavailable
    }
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly",
    windows
)))]
fn wait_natively(_pid: u32) -> Native {
    Native::Unavailable
}

/// Ask every [`POLL_INTERVAL`] whether `pid` still names a process.
fn poll_until_gone(pid: u32) {
    while process_exists(pid) {
        std::thread::sleep(POLL_INTERVAL);
    }
}

#[cfg(unix)]
fn process_exists(pid: u32) -> bool {
    // SAFETY: signal 0 checks for the process and sends nothing.
    if unsafe { libc::kill(pid as libc::pid_t, 0) } == 0 {
        return true;
    }
    // EPERM: it exists, and this process may not signal it.
    std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

#[cfg(windows)]
fn process_exists(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ACCESS_DENIED, STILL_ACTIVE};
    use windows_sys::Win32::System::Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    // SAFETY: OpenProcess returns a handle or null.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        return std::io::Error::last_os_error().raw_os_error() == Some(ERROR_ACCESS_DENIED as i32);
    }
    let mut code = 0u32;
    // SAFETY: process is open with query access; code is valid output space.
    let asked = unsafe { GetExitCodeProcess(process, &mut code) };
    // SAFETY: process is ours.
    unsafe { CloseHandle(process) };
    asked == 0 || code == STILL_ACTIVE as u32
}

#[cfg(not(any(unix, windows)))]
fn process_exists(_pid: u32) -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    /// TEST12925: the watch reports a process's end, and reports at once a
    /// process that has already ended.
    #[test]
    fn test12925_the_watch_reports_the_end_of_the_process() {
        let mut child = crate::bifaci::launch::command(
            std::path::Path::new(if cfg!(windows) { "cmd" } else { "sleep" }),
            None,
        );
        if cfg!(windows) {
            child.args(["/C", "ping -n 2 127.0.0.1 >NUL"]);
        } else {
            child.arg("1");
        }
        let mut child = child.spawn().expect("the watched process starts");
        let pid = child.id();
        let (told, heard) = std::sync::mpsc::channel();
        let began = std::time::Instant::now();
        watch(pid, move || {
            let _ = told.send(());
        })
        .expect("the watch starts");
        // Collected by the test, so the pid names nothing once it has ended.
        let _ = child.wait();
        heard
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the watch reports the process's end");
        assert!(began.elapsed() >= std::time::Duration::from_millis(500), "not before it ended");

        let (told, heard) = std::sync::mpsc::channel();
        watch(pid, move || {
            let _ = told.send(());
        })
        .expect("the watch starts");
        heard
            .recv_timeout(std::time::Duration::from_secs(3))
            .expect("a process that has already ended is reported at once");
    }
}
