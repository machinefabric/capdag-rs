//! A cartridge's own log, as the runtime under a real cartridge handles it
//! (`capdag::bifaci::cartridge_log`).

mod support;

use capdag::bifaci::cartridge_log::LOG_LEVEL_ENV;

// TEST7290: a cartridge started with a level the variable does not name
// stops before its handshake: it exits failing and sends no frame.
#[test]
fn test7290_an_unknown_level_stops_the_cartridge_before_its_handshake() {
    let cartridge = support::testcartridge_bin("cartridge-log");
    let refused = std::process::Command::new(&cartridge)
        .env(LOG_LEVEL_ENV, "loud")
        .stdin(std::process::Stdio::null())
        .output()
        .expect("the test cartridge starts");
    assert!(
        !refused.status.success(),
        "a cartridge given no level it knows does not run: {}",
        String::from_utf8_lossy(&refused.stderr)
    );
    assert!(refused.stdout.is_empty(), "it sends no frame: {} bytes on stdout", refused.stdout.len());
}
