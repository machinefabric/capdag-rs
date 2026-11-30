//! A cartridge's own log, as the runtime under a real cartridge writes it
//! (`capdag::bifaci::cartridge_log`).

mod support;

use capdag::bifaci::cartridge_log::LOG_LEVEL_ENV;

// TEST7285: a cartridge started with a level the variable does not name
// stops at once, naming the variable.
#[test]
fn test7285_an_unknown_level_stops_the_cartridge() {
    let cartridge = support::testcartridge_bin("cartridge-log");
    let refused = std::process::Command::new(&cartridge)
        .env(LOG_LEVEL_ENV, "loud")
        .stdin(std::process::Stdio::null())
        .output()
        .expect("the test cartridge starts");
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(!refused.status.success(), "a cartridge given no level it knows does not run: {stderr}");
    assert!(stderr.contains(LOG_LEVEL_ENV), "the refusal names the variable: {stderr}");
}
