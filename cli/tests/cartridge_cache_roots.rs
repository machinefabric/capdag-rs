//! The capdag command hosts its cartridges as the engines do: a cartridge that
//! keeps a cache finds the folder for it in its environment.
//!
//! fetchcartridge and marketcartridge refuse a request that needs their cache
//! when `FETCHCARTRIDGE_CACHE_DIR` or `MARKETCARTRIDGE_CACHE_DIR` is unset, so
//! a host that leaves them out has a fetchcartridge that answers no lookup.
//! These tests run the REAL `capdag` binary with a stand-in cartridge given by
//! `--dev-bin`: the host starts it to read its manifest, the stand-in writes
//! the environment it was started with and exits, and the test reads what a
//! cartridge of this host is given. The run planned around it fails, as it
//! should: the stand-in provides nothing. Planning needs the fabric the build
//! is bound to, as `dev_cartridge_e2e` does.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const CAPDAG_BIN: &str = env!("CARGO_BIN_EXE_capdag");

/// Where the stand-in writes its environment, one file per start.
const RECORD: &str = "CAPDAG_TEST_CARTRIDGE_ENV";

/// A scratch home for one test: the command's per-user folders are under it.
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("capdag-cache-roots-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("home")).unwrap();
    dir
}

/// The per-user cache folder the command finds under `home`, as the
/// platform places it.
fn os_cache(home: &Path) -> PathBuf {
    if cfg!(target_os = "macos") {
        home.join("Library").join("Caches")
    } else {
        home.join(".cache")
    }
}

/// Run `capdag run` with the stand-in as its only cartridge, under `dir`'s
/// home, with `extra` added to its environment, and return the environment
/// the stand-in was started with.
fn cartridge_environment(dir: &Path, extra: &[(&str, &Path)]) -> BTreeMap<String, String> {
    let standin = dir.join("standin");
    std::fs::write(&standin, format!("#!/bin/sh\nenv > \"${RECORD}.$$\"\nexit 3\n")).unwrap();
    std::fs::set_permissions(&standin, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(dir.join("people.csv"), "name,age\nAda,36\n").unwrap();
    let home = dir.join("home");
    let record = dir.join("env");

    let mut command = Command::new(CAPDAG_BIN);
    command
        .current_dir(dir)
        .args(["run", "[table -> convert-csv-to-json-list-records -> records]", "people.csv", "--progress", "none"])
        .arg("--dev-bin")
        .arg(&standin)
        .env("HOME", &home)
        .env("XDG_CACHE_HOME", os_cache(&home))
        .env_remove("FETCHCARTRIDGE_CACHE_DIR")
        .env_remove("MARKETCARTRIDGE_CACHE_DIR")
        .env(RECORD, &record);
    for (name, value) in extra {
        command.env(name, value);
    }
    let output = command.output().expect("capdag runs");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "a run whose only cartridge provides nothing fails: {stderr}");

    let started: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.file_name().unwrap().to_string_lossy().starts_with("env."))
        .collect();
    assert!(!started.is_empty(), "the host started the stand-in cartridge; it said: {stderr}");
    let text = std::fs::read_to_string(&started[0]).unwrap();
    text.lines()
        .filter_map(|line| line.split_once('='))
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect()
}

/// TEST8525: A cartridge the capdag command starts is given the cache folders
/// fetchcartridge and marketcartridge keep, each its own under the command's
/// per-user cache, and the folder exists.
#[test]
fn test8525_cartridges_are_given_their_cache_roots() {
    let dir = scratch("given");
    let environment = cartridge_environment(&dir, &[]);
    let cartridges = os_cache(&dir.join("home")).join("capdag").join("cartridges");
    for (variable, id) in [("FETCHCARTRIDGE_CACHE_DIR", "fetchcartridge"), ("MARKETCARTRIDGE_CACHE_DIR", "marketcartridge")] {
        let given = environment
            .get(variable)
            .unwrap_or_else(|| panic!("a cartridge of the capdag command is started without {variable}"));
        assert_eq!(Path::new(given), cartridges.join(id), "{variable}");
        assert!(Path::new(given).is_dir(), "{variable} names a folder that exists: {given}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// TEST8526: A cache folder named in the command's own environment is the one
/// its cartridges are given.
#[test]
fn test8526_a_named_cache_root_is_kept() {
    let dir = scratch("named");
    let named = dir.join("my-fetch-cache");
    let environment = cartridge_environment(&dir, &[("FETCHCARTRIDGE_CACHE_DIR", &named)]);
    assert_eq!(environment.get("FETCHCARTRIDGE_CACHE_DIR").map(PathBuf::from), Some(named));
    let market = os_cache(&dir.join("home")).join("capdag").join("cartridges").join("marketcartridge");
    assert_eq!(environment.get("MARKETCARTRIDGE_CACHE_DIR").map(PathBuf::from), Some(market));
    let _ = std::fs::remove_dir_all(&dir);
}
