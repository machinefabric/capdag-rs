//! A cartridge that is being started is waited for, and what ends a start is
//! said at once: a cartridge that ends while it starts, and a cap that the
//! started cartridge does not announce.
//!
//! The cartridges are shell scripts in front of the test cartridge, so these
//! tests run where a script is a program.
#![cfg(unix)]

mod support;

use capdag::bifaci::manifest::CapGroup;
use capdag::{Cap, CapManifest, CapUrn, ExecutionContext, HostableCartridge, NotReady};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const TAG: &str = "CartridgeStartTest";

/// A cap the test cartridge serves.
const SERVED: &str = r#"cap:in="media:enc=utf8;count-spec";test-stream-n-chunks;out="media:enc=utf8;chunk-stream""#;

/// A cap the test cartridge does not serve.
const UNSERVED: &str = r#"cap:in="media:enc=utf8;count-spec";test-never-served;out="media:enc=utf8;chunk-stream""#;

/// How long the slow cartridge takes to start: longer than the 10 s the
/// switch's identity probe gave a start, and than the 15 s a run gave a cap.
const SLOW_START: Duration = Duration::from_secs(16);

/// What a wait is given in these tests: well past the slow start, so that a
/// wait that ends sooner ends on what it saw.
const WAIT: Duration = Duration::from_secs(90);

/// A failure that is known at once is said within this, the start of the test
/// cartridge included.
const AT_ONCE: Duration = Duration::from_secs(8);

fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("the script is written");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("the script is executable");
    path
}

/// The test cartridge's manifest, as it prints it.
fn testcartridge_manifest() -> CapManifest {
    let bin = support::testcartridge_bin(TAG);
    let output = std::process::Command::new(&bin)
        .arg("manifest")
        .output()
        .unwrap_or_else(|e| panic!("{} manifest: {e}", bin.display()));
    assert!(output.status.success(), "{} manifest failed", bin.display());
    CapManifest::from_advertised(&output.stdout).expect("the test cartridge prints a valid manifest")
}

/// The test cartridge started through `entry`, declared with its own caps,
/// and with `declared_too` beside them when given: a cap its registration
/// says it has and the cartridge itself does not announce.
fn hostable(entry: PathBuf, declared_too: Option<&str>) -> HostableCartridge {
    let manifest = testcartridge_manifest();
    let mut cap_groups = manifest.cap_groups;
    if let Some(urn) = declared_too {
        cap_groups.push(CapGroup {
            name: "declared-only".to_string(),
            caps: vec![Cap::new(cap(urn), "Declared only".to_string(), vec!["declared-only".to_string()])],
            adapter_urns: Vec::new(),
        });
    }
    HostableCartridge {
        entry_point: entry,
        version_dir: None,
        identity: Some((manifest.name, manifest.version, manifest.channel)),
        cap_groups,
        bundle_sha256: None,
    }
}

fn cap(urn: &str) -> CapUrn {
    CapUrn::from_string(urn).unwrap_or_else(|e| panic!("'{urn}' is a cap URN: {e}"))
}

/// A run's context hosting `cartridge`, as a run hosts the cartridges of its
/// machine.
async fn hosting(cartridge: HostableCartridge) -> ExecutionContext {
    let mut ctx = ExecutionContext::new(
        support::testcartridge_registry(TAG, vec![]),
        capdag::HostPolicy::new(capdag::NetworkPolicy::Full),
    )
    .await
    .expect("the context is made");
    ctx.add_cartridge_host(vec![cartridge]).await.expect("the cartridge is hosted");
    ctx
}

/// A cartridge that starts slowly, in front of the test cartridge.
fn slow_cartridge(dir: &Path) -> PathBuf {
    let bin = support::testcartridge_bin(TAG);
    script(
        dir,
        "slowcartridge",
        &format!("sleep {}\nexec '{}' \"$@\"", SLOW_START.as_secs(), bin.display()),
    )
}

/// A cartridge that says why on stderr and ends before it greets its host.
fn ending_cartridge(dir: &Path) -> PathBuf {
    script(dir, "endingcartridge", "echo 'the model file is missing' >&2\nexit 3")
}

fn assert_ended_while_starting(outcome: Result<usize, NotReady>, waited: Duration) {
    match outcome {
        Err(NotReady::CartridgeFailed { reason, .. }) => {
            assert!(reason.contains("ended while starting (exit code 3)"), "the end is said as such: {reason}");
            assert!(reason.contains("the model file is missing"), "what it wrote is quoted: {reason}");
        }
        other => panic!("a cartridge that ended while starting is said to have, not {other:?}"),
    }
    assert!(waited < AT_ONCE, "the end is said at once, not after {waited:?}");
}

// TEST8174: A cartridge whose process is alive and still starting, past the
// bounds a start once had, is waited for, and its cap is then served.
#[tokio::test]
async fn test8174_a_cap_whose_cartridge_starts_slowly_is_waited_for() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = hosting(hostable(slow_cartridge(dir.path()), None)).await;
    let asked = Instant::now();
    let outcome = ctx.switch().wait_for_cap(&cap(SERVED), WAIT).await;
    assert!(outcome.is_ok(), "the slow cartridge's cap is served once it has started: {outcome:?}");
    assert!(asked.elapsed() >= SLOW_START, "the cap was served only once the cartridge started");
}

// TEST8175: A cartridge started to inspect a file, alive and still starting
// past the bounds a start once had, is waited for until it is ready.
#[tokio::test]
async fn test8175_a_cartridge_that_starts_slowly_is_waited_for() {
    let dir = tempfile::tempdir().unwrap();
    let cartridge = hostable(slow_cartridge(dir.path()), None);
    let id = cartridge.identity.clone().expect("the cartridge has an identity").0;
    let ctx = hosting(cartridge).await;
    let outcome = ctx.switch().wait_for_cartridge(&id, WAIT).await;
    assert!(outcome.is_ok(), "the slow cartridge is ready once it has started: {outcome:?}");
}

// TEST8176: A cartridge that ends while it starts is said to have, with how it
// ended and what it wrote, as soon as it has: by a run waiting for its cap and
// by one waiting for it to inspect a file.
#[tokio::test]
async fn test8176_a_cartridge_that_ends_while_starting_is_said_to_at_once() {
    let dir = tempfile::tempdir().unwrap();

    let ctx = hosting(hostable(ending_cartridge(dir.path()), None)).await;
    let asked = Instant::now();
    let outcome = ctx.switch().wait_for_cap(&cap(SERVED), WAIT).await;
    assert_ended_while_starting(outcome, asked.elapsed());

    let cartridge = hostable(ending_cartridge(dir.path()), None);
    let id = cartridge.identity.clone().expect("the cartridge has an identity").0;
    let ctx = hosting(cartridge).await;
    let asked = Instant::now();
    let outcome = ctx.switch().wait_for_cartridge(&id, WAIT).await;
    assert_ended_while_starting(outcome, asked.elapsed());
}

// TEST8177: A cartridge that starts and does not announce the cap asked for —
// though its registration declared it — leaves the cap unprovided, said as
// soon as the cartridge has started.
#[tokio::test]
async fn test8177_a_cap_the_started_cartridge_does_not_announce_is_said_unprovided_at_once() {
    let ctx = hosting(hostable(support::testcartridge_bin(TAG), Some(UNSERVED))).await;
    let asked = Instant::now();
    let outcome = ctx.switch().wait_for_cap(&cap(UNSERVED), WAIT).await;
    assert_eq!(outcome, Err(NotReady::NotProvided), "the cap is said unprovided");
    assert!(asked.elapsed() < AT_ONCE, "it is said at once, not after {:?}", asked.elapsed());
    assert!(
        ctx.switch().wait_for_cap(&cap(SERVED), WAIT).await.is_ok(),
        "the cartridge serves what it announces"
    );
}
