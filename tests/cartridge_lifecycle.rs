//! A hosted cartridge's life against its host's (docs 13.1, 14.1): it is in a
//! process group of its own, so a terminal's interrupt reaches only the host;
//! it ends when its stdin closes, whatever its handlers are reading; and it
//! ends when its host is killed, even with its stdin held open.
//!
//! The host here is this test binary, started again in a role
//! ([`HOST_ROLE`]): the test signals and kills that process, never its own
//! group. The cartridge is the real test cartridge, built against this capdag.

mod support;

use std::io::{BufRead as _, Write as _};
use std::process::Stdio;
use std::time::{Duration, Instant};

use capdag::{handshake, Frame, FrameReader, FrameType, FrameWriter, MessageId, SeqAssigner};

/// Set in a process this binary starts as a host: the role it is to play.
const HOST_ROLE: &str = "CAPDAG_TEST_HOST_ROLE";
/// The test cartridge the host role starts.
const HOST_CARTRIDGE: &str = "CAPDAG_TEST_HOST_CARTRIDGE";
/// What a host says, followed by its pids, once its cartridge runs. The host
/// runs under libtest, which writes `test <name> ... ` to the same stdout,
/// without a newline, before the test runs: the host's words follow it on
/// that line.
const HOST_READY: &str = "capdag test host ready:";

const SLOW_CONSUME_CAP: &str =
    "cap:in=\"media:enc=utf8;chunk-stream\";test-slow-consume;out=\"media:enc=utf8;consume-report\"";
const RANDOM_NUMBERS_CAP: &str =
    "cap:in=\"media:random-number\";test-random-numbers;out=\"media:random-number\"";

/// Start this test binary as a host, in a process group of its own, running
/// `test` in `role`. It says [`HOST_READY`] `<cartridge pid> [<other pid>]`
/// on its stdout once its cartridge runs.
fn start_host(test: &str, role: &str) -> (std::process::Child, Vec<u32>) {
    let mut command = std::process::Command::new(std::env::current_exe().expect("this test's own executable"));
    command
        .args([test, "--exact", "--nocapture", "--test-threads", "1"])
        .env(HOST_ROLE, role)
        .env(HOST_CARTRIDGE, support::testcartridge_bin("cartridge-lifecycle"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    let mut host = command.spawn().expect("the host starts");
    let stdout = host.stdout.take().expect("the host's stdout");
    let mut lines = std::io::BufReader::new(stdout).lines();
    let pids = loop {
        let line = lines
            .next()
            .expect("the host says it is ready before it ends")
            .expect("the host's stdout reads");
        if let Some((_, rest)) = line.split_once(HOST_READY) {
            break rest
                .split_whitespace()
                .map(|pid| pid.parse::<u32>().expect("a pid"))
                .collect::<Vec<u32>>();
        }
    };
    // The rest of what it says is libtest's, and not waited for.
    std::thread::spawn(move || for _ in lines {});
    (host, pids)
}

/// Whether `pid` names a running process (on Linux, a zombie is not one).
fn running(pid: u32) -> bool {
    #[cfg(unix)]
    {
        // SAFETY: signal 0 sends nothing.
        if unsafe { libc::kill(pid as libc::pid_t, 0) } != 0 {
            return std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH);
        }
        #[cfg(target_os = "linux")]
        if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            let state = stat.rsplit(')').next().and_then(|rest| rest.split_whitespace().next());
            return state != Some("Z");
        }
        true
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
        use windows_sys::Win32::System::Threading::{
            GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        // SAFETY: OpenProcess returns a handle or null.
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if process.is_null() {
            return false;
        }
        let mut code = 0u32;
        // SAFETY: an open handle with query access.
        let asked = unsafe { GetExitCodeProcess(process, &mut code) };
        // SAFETY: ours.
        unsafe { CloseHandle(process) };
        asked != 0 && code == STILL_ACTIVE as u32
    }
}

/// Wait up to `limit` for `pid` to end; whether it did.
fn ends_within(pid: u32, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if !running(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    !running(pid)
}

/// End a process this test started, by its pid.
fn end(pid: u32) {
    #[cfg(unix)]
    // SAFETY: a process this test started.
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGKILL);
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{OpenProcess, TerminateProcess, PROCESS_TERMINATE};
        // SAFETY: a process this test started.
        unsafe {
            let process = OpenProcess(PROCESS_TERMINATE, 0, pid);
            if !process.is_null() {
                TerminateProcess(process, 1);
                CloseHandle(process);
            }
        }
    }
}

/// The host roles: start the test cartridge as every capdag host does, say
/// so, and wait. Returns false when this process plays no role.
async fn play_host_role() -> bool {
    let Ok(role) = std::env::var(HOST_ROLE) else {
        return false;
    };
    let cartridge = std::env::var_os(HOST_CARTRIDGE).expect("the host role is given its cartridge");
    let mut command = capdag::bifaci::launch::tokio_command(std::path::Path::new(&cartridge), None);
    command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true);
    let mut cartridge = capdag::bifaci::launch::spawn(command).await.expect("the cartridge starts");
    let cartridge_pid = cartridge.id().expect("a running cartridge has a pid");
    match role.as_str() {
        "interrupted" => {
            // A handler, not SIG_IGN, which the cartridge would inherit: the
            // host lives through the interrupt as a CLI host does.
            #[cfg(unix)]
            {
                extern "C" fn interrupted(_: libc::c_int) {}
                // SAFETY: an empty handler is async-signal-safe.
                unsafe { libc::signal(libc::SIGINT, interrupted as *const () as libc::sighandler_t) };
            }
            println!("{HOST_READY} {cartridge_pid}");
            std::io::stdout().flush().unwrap();
            // Until the test closes this host's stdin. Then the host says, by
            // its exit status, whether its cartridge was still running: it
            // alone can tell (a cartridge that died is its zombie until it
            // collects it).
            let _ = tokio::task::spawn_blocking(|| std::io::stdin().lines().count()).await;
            match cartridge.try_wait() {
                Ok(None) => {
                    let _ = cartridge.kill().await;
                    std::process::exit(0);
                }
                Ok(Some(status)) => {
                    eprintln!("the cartridge ended while its host ran: {status}");
                    std::process::exit(1);
                }
                Err(e) => {
                    eprintln!("the cartridge's state could not be read: {e}");
                    std::process::exit(2);
                }
            }
        }
        "killed" => {
            // The cartridge's stdin is held open by another process, so its
            // closing cannot end the cartridge: only the backstop can.
            let stdin = cartridge.stdin.take().expect("the cartridge's stdin");
            #[cfg(unix)]
            let held: Stdio = stdin.into_owned_fd().expect("the cartridge's stdin as a descriptor").into();
            #[cfg(windows)]
            let held: Stdio = stdin.into_owned_handle().expect("the cartridge's stdin as a handle").into();
            let holder = if cfg!(windows) {
                std::process::Command::new("ping").args(["-n", "120", "127.0.0.1"]).stdin(held).stdout(Stdio::null()).spawn()
            } else {
                std::process::Command::new("sleep").arg("120").stdin(held).spawn()
            }
            .expect("the holder starts");
            println!("{HOST_READY} {cartridge_pid} {}", holder.id());
            std::io::stdout().flush().unwrap();
            tokio::time::sleep(Duration::from_secs(120)).await;
        }
        other => panic!("{HOST_ROLE} names no host role: {other}"),
    }
    true
}

// TEST7490: a terminal's interrupt goes to its foreground process group, the
// host's: the host lives through it, and so does its cartridge, which is in a
// group of its own and is not sent it.
#[cfg(unix)]
#[tokio::test]
async fn test7490_an_interrupt_to_the_hosts_group_does_not_reach_its_cartridge() {
    if play_host_role().await {
        return;
    }
    let (mut host, pids) = start_host(
        "test7490_an_interrupt_to_the_hosts_group_does_not_reach_its_cartridge",
        "interrupted",
    );
    let cartridge = pids[0];
    // SAFETY: the group of the host this test started, which leads it.
    assert_eq!(unsafe { libc::killpg(host.id() as libc::pid_t, libc::SIGINT) }, 0, "the interrupt is sent");
    std::thread::sleep(Duration::from_millis(500));
    let host_ran_on = host.try_wait().expect("the host's state reads").is_none();
    drop(host.stdin.take());
    let status = host.wait().expect("the host is collected");
    if running(cartridge) {
        end(cartridge);
    }
    assert!(host_ran_on, "the host lives through the interrupt");
    assert!(
        status.success(),
        "the cartridge was sent the interrupt meant for its host's terminal, which ended it: it is in its host's \
         process group ({status})"
    );
}

// TEST7492: a cartridge whose host is killed ends within 5 s, though its stdin
// is held open: by the parent-death signal on Linux, the watch of its host on
// macOS, and the job object on Windows.
#[tokio::test]
async fn test7492_a_cartridge_ends_when_its_host_is_killed() {
    if play_host_role().await {
        return;
    }
    let (mut host, pids) = start_host("test7492_a_cartridge_ends_when_its_host_is_killed", "killed");
    let (cartridge, holder) = (pids[0], pids[1]);
    // Its runtime is watching by now: the watch starts before its handshake.
    std::thread::sleep(Duration::from_millis(500));
    assert!(running(cartridge), "the cartridge runs while its host does");
    host.kill().expect("the host is killed");
    let _ = host.wait();
    let ended = ends_within(cartridge, Duration::from_secs(5));
    end(holder);
    if !ended {
        end(cartridge);
    }
    assert!(ended, "the cartridge outlived its killed host by 5 s");
}

/// Start the test cartridge as this test's own cartridge, and shake hands.
async fn start_cartridge() -> (
    tokio::process::Child,
    FrameReader<tokio::process::ChildStdout>,
    FrameWriter<tokio::process::ChildStdin>,
) {
    let mut child = tokio::process::Command::new(support::testcartridge_bin("cartridge-lifecycle"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .expect("the test cartridge starts");
    let mut reader = FrameReader::new(child.stdout.take().unwrap());
    let mut writer = FrameWriter::new(child.stdin.take().unwrap());
    handshake(&mut reader, &mut writer).await.expect("the cartridge shakes hands");
    // A runtime serves no routed request before its host's first policy.
    writer
        .write(&Frame::policy(&capdag::HostPolicy::new(capdag::NetworkPolicy::Offline)))
        .await
        .expect("the policy is sent");
    (child, reader, writer)
}

/// Send a request for `cap` whose one input stream, of `media_urn`, starts
/// and carries `items` and never ends, as a live feed's does.
async fn request_with_endless_input(
    writer: &mut FrameWriter<tokio::process::ChildStdin>,
    cap: &str,
    media_urn: &str,
    items: &[ciborium::Value],
) {
    let rid = MessageId::new_uuid();
    let mut seq = SeqAssigner::new();
    let mut send = |mut frame: Frame| {
        seq.assign(&mut frame);
        frame
    };
    writer.write(&send(Frame::req(rid.clone(), cap, vec![], "application/cbor"))).await.unwrap();
    let stream = "input".to_string();
    writer
        .write(&send(Frame::stream_start_unbounded(rid.clone(), stream.clone(), media_urn.to_string(), Some(true))))
        .await
        .unwrap();
    for (index, item) in items.iter().enumerate() {
        let mut payload = Vec::new();
        ciborium::into_writer(item, &mut payload).unwrap();
        let checksum = Frame::compute_checksum(&payload);
        writer
            .write(&send(Frame::chunk(rid.clone(), stream.clone(), index as u64, payload, index as u64, checksum)))
            .await
            .unwrap();
    }
}

/// Close the cartridge's stdin; how long it took to exit, and how.
async fn close_stdin_and_wait(
    mut child: tokio::process::Child,
    reader: FrameReader<tokio::process::ChildStdout>,
    writer: FrameWriter<tokio::process::ChildStdin>,
) -> Option<(Duration, std::process::ExitStatus)> {
    // Whatever it still writes is read, as a host that closed its side
    // reads to the end, so no write of the cartridge's blocks on a full pipe.
    let mut reader = reader;
    tokio::spawn(async move { while let Ok(Some(_)) = reader.read().await {} });
    drop(writer);
    let closed = Instant::now();
    match tokio::time::timeout(Duration::from_secs(3), child.wait()).await {
        Ok(status) => Some((closed.elapsed(), status.expect("the cartridge is collected"))),
        Err(_) => {
            let _ = child.kill().await;
            None
        }
    }
}

// TEST7491: a cartridge whose handler reads its input whole while the host
// streams a feed into it, with no end, exits within 3 s of its stdin closing,
// with status 0: the handler's input ends and it returns.
#[tokio::test]
async fn test7491_a_handler_reading_a_feed_whole_does_not_outlive_stdin() {
    let (child, reader, mut writer) = start_cartridge().await;
    let items: Vec<ciborium::Value> = (0..3).map(|i| ciborium::Value::Bytes(vec![i; 16])).collect();
    request_with_endless_input(&mut writer, SLOW_CONSUME_CAP, "media:enc=utf8;chunk-stream", &items).await;
    // The runtime takes the request before it sees its stdin end (frames are
    // taken in order); the pause lets the handler be reading when it does.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let exited = close_stdin_and_wait(child, reader, writer).await;
    let (took, status) = exited.expect("the cartridge outlived its closed stdin by 3 s");
    assert!(status.success(), "it exits with status 0 after {took:?}: {status}");
}

// TEST7493: a cartridge whose handler reads a live feed it opened itself (a
// family of its own, here endless random numbers) with no stop condition
// exits within 3 s of its stdin closing, with status 0: the feed is closed.
#[tokio::test]
async fn test7493_a_handler_reading_its_own_live_feed_does_not_outlive_stdin() {
    let (child, mut reader, mut writer) = start_cartridge().await;
    let rid = MessageId::new_uuid();
    let mut seq = SeqAssigner::new();
    let mut send = |mut frame: Frame| {
        seq.assign(&mut frame);
        frame
    };
    writer.write(&send(Frame::req(rid.clone(), RANDOM_NUMBERS_CAP, vec![], "application/cbor"))).await.unwrap();
    let mut selector = Vec::new();
    ciborium::into_writer(&ciborium::Value::Text(r#"{"params":{"seed":7,"interval_ms":5}}"#.into()), &mut selector)
        .unwrap();
    let checksum = Frame::compute_checksum(&selector);
    writer
        .write(&send(Frame::stream_start(rid.clone(), "ref".into(), "media:live;random-numbers".into(), None)))
        .await
        .unwrap();
    writer.write(&send(Frame::chunk(rid.clone(), "ref".into(), 0, selector, 0, checksum))).await.unwrap();
    writer.write(&send(Frame::stream_end(rid.clone(), "ref".into(), 1))).await.unwrap();
    writer.write(&send(Frame::end(rid.clone(), None))).await.unwrap();
    // The feed is open and the numbers come.
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let frame = reader.read().await.expect("the cartridge's frames read").expect("the cartridge runs");
            if frame.frame_type == FrameType::Chunk && frame.id == rid {
                return;
            }
        }
    })
    .await
    .expect("the feed's numbers come within 10 s");
    let exited = close_stdin_and_wait(child, reader, writer).await;
    let (took, status) = exited.expect("the cartridge outlived its closed stdin by 3 s");
    assert!(status.success(), "it exits with status 0 after {took:?}: {status}");
}
