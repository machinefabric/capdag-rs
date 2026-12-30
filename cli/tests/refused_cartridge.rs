//! A cartridge capdag refuses is said once, in the command's own words: the
//! real `capdag` binary, on a home that holds a dev cartridge installed for
//! another fabric manifest.

#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

/// Install a dev cartridge for another fabric manifest under `home`.
fn install_refused(home: &Path) {
    let dir = home
        .join(".capdag/cartridges/dev")
        .join(format!("v{}", capdag::CARTRIDGE_REGISTRY_VERSION))
        .join(capdag_cli::engine::BUILD_CHANNEL.as_str())
        .join("oldcartridge/0.1.0");
    std::fs::create_dir_all(&dir).unwrap();
    let entry = dir.join("oldcartridge");
    std::fs::write(&entry, "#!/bin/sh\nexit 1\n").unwrap();
    std::fs::set_permissions(&entry, std::fs::Permissions::from_mode(0o755)).unwrap();
    let declared = serde_json::json!({
        "name": "oldcartridge",
        "version": "0.1.0",
        "channel": capdag_cli::engine::BUILD_CHANNEL.as_str(),
        "registry_url": null,
        "entry": "oldcartridge",
        "installed_at": "2026-01-01T00:00:00Z",
        "installed_from": "dev",
        "fabric_manifest_version": capdag::FABRIC_MANIFEST_VERSION + 1,
    });
    std::fs::write(dir.join("cartridge.json"), declared.to_string()).unwrap();
}

/// What `capdag <args>` writes on stdout and on stderr.
fn capdag(home: &Path, args: &[&str]) -> (String, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_capdag"))
        .args(args)
        .env("HOME", home)
        .output()
        .expect("capdag runs");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(output.status.success(), "capdag {args:?}: {stderr}");
    (String::from_utf8_lossy(&output.stdout).into_owned(), stderr)
}

// TEST25089: `capdag cartridge list` says a refused cartridge and why in its
// list, and logs nothing of it; with -v the log's line stands too, once,
// however often the command reads the cartridges.
#[test]
fn test25089_a_refused_cartridge_is_said_in_the_list_and_not_logged_beside_it() {
    let home = tempfile::tempdir().unwrap();
    install_refused(home.path());
    let why = format!("oldcartridge 0.1.0 was installed for fabric manifest {}", capdag::FABRIC_MANIFEST_VERSION + 1);

    let (listed, logged) = capdag(home.path(), &["cartridge", "list"]);
    assert_eq!(listed.matches(&why).count(), 1, "{listed}");
    assert_eq!(logged, "");

    let (listed, logged) = capdag(home.path(), &["-v", "cartridge", "list"]);
    assert_eq!(listed.matches(&why).count(), 1, "{listed}");
    assert_eq!(logged.matches("error: capdag: cartridge refused").count(), 1, "{logged}");
    assert_eq!(logged.matches(&why).count(), 1, "{logged}");
}
