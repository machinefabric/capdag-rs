//! A cartridge's own log, as the runtime under a real cartridge handles it
//! (`capdag::bifaci::cartridge_log`).

mod support;

use std::io::Write as _;
use std::process::Stdio;

use capdag::bifaci::cartridge_log::LOG_LEVEL_ENV;
use capdag::bifaci::frame::{Frame, Limits};
use capdag::bifaci::io::write_frame_sync;

// TEST7290: a cartridge started with a level the variable does not name
// stops before its handshake: sent a host's HELLO, it answers nothing on
// stdout and exits failing.
#[test]
fn test7290_an_unknown_level_stops_the_cartridge_before_its_handshake() {
    let cartridge = support::testcartridge_bin("cartridge-log");
    let mut child = std::process::Command::new(&cartridge)
        .env(LOG_LEVEL_ENV, "loud")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the test cartridge starts");
    {
        // The host speaks first. A cartridge that went on to its handshake
        // answers this HELLO with its own; one that stopped never reads it,
        // so the write may find the pipe closed.
        let mut stdin = child.stdin.take().expect("the cartridge's stdin");
        let _ = write_frame_sync(&mut stdin, &Frame::hello(&Limits::default()), &Limits::default());
        let _ = stdin.flush();
    }
    let refused = child.wait_with_output().expect("the test cartridge ends");
    assert!(
        refused.stdout.is_empty(),
        "it answers no HELLO: {} bytes on stdout",
        refused.stdout.len()
    );
    assert!(
        !refused.status.success(),
        "a cartridge given no level it knows does not run: {}",
        String::from_utf8_lossy(&refused.stderr)
    );
}

// TEST8080: a cartridge that dies while it handles a request is reported
// with what it wrote on stderr as it went: here one that ends its process as
// a native library's abort would.
#[tokio::test]
async fn test8080_a_cartridges_death_quotes_its_stderr() {
    let machines = support::Machines::new("cartridge-log-death");
    let shout = r#"cap:in="media:enc=utf8";test-dag-shout;out="media:dag-shout;enc=utf8""#;
    let notation = format!("[shout {shout}][(doc, crash=\"the native library aborted\") -> shout -> loud]");
    let ran = machines.run(&notation, &[("doc", support::Given::One(b"hello"))]).await;
    let said = match &ran {
        Err(error) => error.to_string(),
        Ok(ran) => format!("{:?}", ran.result),
    };
    assert!(said.contains("the native library aborted"), "the death quotes the cartridge's stderr: {said}");
}
