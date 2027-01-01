//! End-to-end test of the `capdag` cartridge-development flow:
//! `dev new` → `dev install` → `run` → edit → `dev install` (update) → `run`.
//!
//! This drives the REAL `capdag` binary and the REAL scaffolded Python cartridge
//! through the full bifaci host, against the real fabric the run selected
//! (`CDG_FABRIC_REGISTRY_URL`, else the one the build baked). A fabric exists
//! only through its charter, verified against the MachineFabric roots the
//! binary carries, so no local stand-in can be one. The custom cap is in no
//! fabric, so `capdag run <alias>` misses it and falls back to the locally
//! installed dev cartridge's own manifest (the local-manifest dev path).
//!
//! The scaffolded cartridge does no inference itself — it PEER-CALLS
//! `classify-en`. In a real install that call is answered by a BUNDLED model
//! cartridge sitting beside the capdag binary; a `cargo test` build has no
//! bundled tree, and a real model cartridge would download weights and want a
//! GPU, so neither is usable here. The test supplies a stand-in through
//! `--dev-bin`, the same affordance a developer uses to substitute a local
//! cartridge binary — so the host is assembled exactly as production assembles
//! it, with one participant swapped rather than the routing rules changed.
//!
//! That makes the flow this exercises strictly larger than before: the peer call
//! itself, with arguments addressed by media URN and the peer's progress
//! forwarded through the caller.
//!
//! It REQUIRES a Python runtime with `capdag`, `cbor2`, and `ops` importable —
//! the scaffolded cartridge is launched via its `#!/usr/bin/env python3` shebang,
//! so `python3` on PATH must have them. Under a workspace test run the machinefabric conda
//! env provides all three; the test fails loudly (never silently skips) if they
//! are missing.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const CAPDAG_BIN: &str = env!("CARGO_BIN_EXE_capdag");

/// This crate's own directory. Fixtures under `tests/` are resolved from here
/// rather than from a parent, so moving the crate cannot silently break them.
fn crate_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// True if the interpreter the runtime starts a cartridge with can import the
/// cartridge's dependencies.
///
/// All of them from that interpreter's own site-packages, and nothing from a
/// source tree: capdag-py compiles the program generated from capdag's proved
/// model when it is installed, so its `src/` cannot be imported by path. The
/// workspace's `requirements.txt` installs capdag-py and tagged-urn-py editable,
/// which builds that program and keeps imports reading the LIVE source. An
/// inherited PYTHONPATH is removed so it cannot shadow the installation.
fn python_runtime_available() -> bool {
    // The interpreter the runtime will actually start the cartridge with, asked
    // of the runtime. This named `python3`, which a Windows install does not
    // have — it ships `python.exe` — so the check failed there while the
    // launcher, which knows that, would have run the cartridge perfectly well.
    let (interpreter, _) = capdag::bifaci::launch::launcher(Path::new("cartridge.py"), None);
    Command::new(interpreter)
        .args(["-c", "import capdag, cbor2, tagged_urn; from ops import Op"])
        .env_remove("PYTHONPATH")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Run the capdag binary with `args` (and optional piped stdin), returning
/// `(trimmed stdout, success, stderr)`. PATH is inherited so the cartridge's
/// launcher resolves the same interpreter the runtime check used.
fn run_capdag(home: &Path, args: &[&str], stdin: Option<&str>) -> (String, bool, String) {
    let mut cmd = Command::new(CAPDAG_BIN);
    cmd.args(args)
        .env("HOME", home)
        .env_remove("PYTHONPATH")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd.stdin(if stdin.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    let mut child = cmd.spawn().expect("spawn capdag");
    if let Some(s) = stdin {
        child
            .stdin
            .take()
            .expect("stdin piped")
            .write_all(s.as_bytes())
            .expect("write stdin");
    }
    let out = child.wait_with_output().expect("capdag output");
    (
        String::from_utf8_lossy(&out.stdout).trim().to_string(),
        out.status.success(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

// TEST8110: the full cartridge-development loop through the real CLI and a real
// Python cartridge — scaffold, install under the dev slug, run the custom cap
// (never published to the fabric), edit its logic, re-install to update, and
// observe the changed behavior.
#[test]
fn test8110_dev_cartridge_create_install_run_update() {
    assert!(
        python_runtime_available(),
        "this e2e requires the interpreter the runtime launches cartridges with to have \
         capdag, tagged-urn, cbor2 and ops installed: install the workspace's \
         requirements.txt with it (`python -m pip install -r requirements.txt`)"
    );
    let tmp = std::env::temp_dir().join(format!("capdag-dev-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let home = tmp.join("home");
    let projects = tmp.join("projects");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&projects).unwrap();

    let name = "e2e-tagger";

    // The stand-in for the model cartridge that answers `classify-en`. Passed
    // with `--dev-bin` on every run of the tagger: it is standing in for a
    // BUNDLED cartridge, not a dev cartridge, and `--dev-bin` is the
    // affordance that substitutes a local cartridge binary without changing how
    // the host resolves anything else.
    let classifier = crate_dir()
        .join("tests/fixtures/e2e_classify_standin/cartridge.py")
        .display()
        .to_string();
    // A capability runs as a machine of one step; its input is stdin (`-`).
    let machine = format!("[in -> {name} -> out]");
    let run_tagger: Vec<&str> = vec!["run", &machine, "-", "--dev-bin", &classifier];

    // 1. Scaffold a new Python cartridge.
    let project_path = projects.join(name);
    let (proj_out, ok, err) = run_capdag(
        &home,
        &["dev", "new", project_path.to_str().unwrap(), "--lang", "python"],
        None,
    );
    assert!(ok, "`dev new` failed: {err}");
    let proj = PathBuf::from(&proj_out);
    assert!(
        proj.join("cartridge.py").is_file(),
        "scaffold wrote cartridge.py"
    );

    // 2. Install it under the local `dev` slug.
    let (_, ok, err) = run_capdag(
        &home,
        &["dev", "install", proj.to_str().unwrap()],
        None,
    );
    assert!(ok, "`dev install` failed: {err}");

    // 3. Run the custom cap through the capdag host — it is NOT in the fabric,
    //    so this exercises the local-manifest dev path end to end, including the
    //    peer call out to the classifier.
    let (out, ok, err) = run_capdag(&home, &run_tagger, Some("I love this good great"));
    assert!(ok, "run failed: {err}");
    assert_eq!(out, "positive", "positive input; stderr:\n{err}");

    let (out, _, err) = run_capdag(
        &home,
        &run_tagger,
        Some("awful terrible bad hate"),
    );
    assert_eq!(out, "negative", "negative input; stderr:\n{err}");

    let (out, _, _) = run_capdag(&home, &run_tagger, Some("the sky is blue"));
    assert_eq!(out, "neutral", "neutral input before the edit");

    // 4. Edit the cartridge — shout the label instead of returning it plain —
    //    then update the install by running `dev install` again.
    //
    //    The edit is on the OUTPUT rather than on the judgment, because the
    //    judgment is the peer's to make: this cartridge owns what it does with
    //    the answer, and that is what a developer edits here.
    let src_path = proj.join("cartridge.py");
    let src = std::fs::read_to_string(&src_path).unwrap();
    let edited = src.replace("emitter.emit_cbor(label)", "emitter.emit_cbor(label.upper())");
    assert_ne!(
        src, edited,
        "the edit anchor `emitter.emit_cbor(label)` is no longer in the scaffolded \
         cartridge — the stub changed, so update this test with it"
    );
    std::fs::write(&src_path, &edited).unwrap();

    let (_, ok, err) = run_capdag(
        &home,
        &["dev", "install", proj.to_str().unwrap()],
        None,
    );
    assert!(ok, "update `dev install` failed: {err}");

    // 5. The same input now renders differently — the update took effect.
    let (out, _, err) = run_capdag(&home, &run_tagger, Some("the sky is blue"));
    assert_eq!(
        out, "NEUTRAL",
        "update did not take effect; stderr:\n{err}"
    );

    let _ = std::fs::remove_dir_all(&tmp);
}

// TEST8172: `capdag dev new` says how to install the project it made, and that
// runs as printed: `cd` into the project, then `capdag dev install`, with no
// path, in the project's own folder. The install takes the cartridge's name
// from the folder's canonical path; read from `.` as given, the folder had no
// name and was "not a cartridge project". The Python steps between them (the
// project's venv, and capdag installed in it) are run as printed, in a fresh
// environment, by the stub suite's TEST9408; with no venv here, the install
// records the interpreter PATH holds, which has the runtime.
#[test]
fn test8172_dev_install_runs_as_dev_new_prints_it() {
    assert!(
        python_runtime_available(),
        "this e2e requires the interpreter the runtime launches cartridges with to have \
         capdag, tagged-urn, cbor2 and ops installed: install the workspace's \
         requirements.txt with it (`python -m pip install -r requirements.txt`)"
    );
    let tmp = std::env::temp_dir().join(format!("capdag-printed-steps-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let home = tmp.join("home");
    let projects = tmp.join("projects");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&projects).unwrap();
    let capdag_in = |dir: &Path, args: &[&str]| {
        let out = Command::new(CAPDAG_BIN)
            .args(args)
            .current_dir(dir)
            .env("HOME", &home)
            .env_remove("PYTHONPATH")
            .stdin(Stdio::null())
            .output()
            .expect("spawn capdag");
        (
            String::from_utf8_lossy(&out.stdout).trim().to_string(),
            out.status.success(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };

    let (_, ok, shown) = capdag_in(&projects, &["dev", "new", "printed-tagger", "--lang", "python"]);
    assert!(ok, "`dev new` failed: {shown}");
    let steps: Vec<&str> = shown
        .lines()
        .skip_while(|line| *line != "Next:")
        .skip(1)
        .map(str::trim)
        .collect();
    let cd = steps
        .first()
        .and_then(|step| step.strip_prefix("cd "))
        .unwrap_or_else(|| panic!("the first next step is not a `cd`:\n{shown}"));
    let install = steps
        .iter()
        .find(|step| step.starts_with("capdag dev install"))
        .unwrap_or_else(|| panic!("no `capdag dev install` among the next steps:\n{shown}"));
    let args: Vec<&str> = install.split_whitespace().skip(1).collect();
    assert_eq!(args, ["dev", "install"], "it is printed with no path: {install}");

    let project = projects.join(cd);
    let (installed, ok, err) = capdag_in(&project, &args);
    assert!(ok, "`{install}` run in {} as printed failed: {err}", project.display());
    let record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(Path::new(&installed).join("cartridge.json")).unwrap()).unwrap();
    assert_eq!(record["name"], "printed-tagger", "{record}");
    let on_path = capdag::bifaci::launch::path_interpreter(Path::new("cartridge.py"))
        .expect("the interpreter PATH holds, which python_runtime_available ran");
    assert_eq!(record["interpreter"], on_path.display().to_string(), "{record}");

    let _ = std::fs::remove_dir_all(&tmp);
}

/// The media a `capdag run <file> --dry-run --json` took each file as, from its `input`
/// records, by file.
fn planned_inputs(stdout: &str) -> std::collections::BTreeMap<String, String> {
    stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|record| record["type"] == "input")
        .map(|record| {
            let file = record["file"].as_str().expect("an input record names its file");
            let urn = record["urn"].as_str().expect("an input record names its media URN");
            (Path::new(file).file_name().unwrap().to_string_lossy().into_owned(), urn.to_string())
        })
        .collect()
}

// TEST8107: the capdag command tells what a file is the way the desktop
// clients do: when a file's candidates fall under a cartridge's content
// adapter, it starts that cartridge and asks it. A dev-installed cartridge that
// inspects JSON proves the one kind each file is: an object a record, an array
// of objects a list of records, an array of numbers a list. Without it nothing
// proves which of `.json`'s kinds a file is, and the command refuses it rather
// than guess, naming two of them.
#[test]
fn test8107_the_command_asks_the_cartridge_that_inspects_a_file() {
    assert!(
        python_runtime_available(),
        "this e2e requires the interpreter the runtime launches cartridges with to have \
         capdag, tagged-urn, cbor2 and ops installed: install the workspace's \
         requirements.txt with it (`python -m pip install -r requirements.txt`)"
    );
    const RECORD: &str = "media:enc=utf8;ext=json;fmt=json;record";
    const LIST: &str = "media:enc=utf8;ext=json;fmt=json;list";
    const LIST_OF_RECORDS: &str = "media:enc=utf8;ext=json;fmt=json;list;record";

    let tmp = std::env::temp_dir().join(format!("capdag-inspect-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let home = tmp.join("home");
    let files = tmp.join("files");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&files).unwrap();
    for (name, content) in [
        ("person.json", r#"{"name": "ann"}"#),
        ("people.json", r#"[{"name": "ann"}, {"name": "bo"}]"#),
        ("numbers.json", "[1, 2, 3]"),
    ] {
        std::fs::write(files.join(name), content).unwrap();
    }
    let plan = |file: &str| -> std::collections::BTreeMap<String, String> {
        let path = files.join(file).display().to_string();
        let (out, _, err) = run_capdag(&home, &["--json", "--no-input", "run", &path, "--dry-run"], None);
        let found = planned_inputs(&out);
        assert!(found.contains_key(file), "`capdag run {file} --dry-run` named no input for it; stdout:\n{out}\nstderr:\n{err}");
        found
    };

    // No cartridge inspects JSON: nothing proves which kind a file is.
    for file in ["person.json", "people.json", "numbers.json"] {
        let path = files.join(file).display().to_string();
        let (out, ok, _) = run_capdag(&home, &["--json", "--no-input", "run", &path, "--dry-run"], None);
        assert!(!ok, "{file} with no inspecting cartridge installed is refused");
        let error = out
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .find(|record| record["type"] == "error")
            .unwrap_or_else(|| panic!("{file}: no error record; stdout:\n{out}"));
        assert_eq!(error["problem"], format!("capdag cannot tell which kind of file '{path}' is"), "{error}");
        assert!(
            error["context"][0].as_str().is_some_and(|line| line.ends_with("nothing in its bytes proves either, and no file is both")),
            "{error}"
        );
    }

    // The project directory is named for the cartridge, as `dev install` reads it.
    let project = tmp.join("json-inspector");
    std::fs::create_dir_all(&project).unwrap();
    let fixture = crate_dir().join("tests/fixtures/json-inspector/cartridge.py");
    let entry = project.join("cartridge.py");
    std::fs::copy(&fixture, &entry).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&entry, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let (_, ok, err) = run_capdag(&home, &["dev", "install", project.to_str().unwrap()], None);
    assert!(ok, "`dev install` of the inspecting cartridge failed: {err}");

    // Installed, it is asked, and what it proves is what each file is.
    assert_eq!(plan("person.json")["person.json"], RECORD, "an object, asked of the inspecting cartridge");
    assert_eq!(plan("people.json")["people.json"], LIST_OF_RECORDS, "an array of objects, asked of it");
    assert_eq!(plan("numbers.json")["numbers.json"], LIST, "an array of numbers, which it says is a list");

    let _ = std::fs::remove_dir_all(&tmp);
}

// TEST8510: a cartridge `capdag dev install` installs from a compiled project
// keeps its binary where its build put it, under the version directory
// (`target/release/<name>` for Rust), with its cartridge.json at the version
// directory's top. The command finds it there with the identity its
// cartridge.json records: it asks it what a file is, and a run of a fabric cap
// it serves (`identity`) is served by it, though nothing named its alias. The
// entry is the inspecting fixture, put where a Rust build puts its binary: the
// layout is what is under test, and a script stands in for the compiled binary
// so the test builds no cartridge. A script cannot be a Windows `.exe`, so the
// test is Unix's.
#[cfg(unix)]
#[test]
fn test8510_a_dev_install_whose_entry_is_under_its_build_directory_is_found_with_its_identity() {
    use std::os::unix::fs::PermissionsExt;
    assert!(
        python_runtime_available(),
        "this e2e requires the interpreter the runtime launches cartridges with to have \
         capdag, tagged-urn, cbor2 and ops installed: install the workspace's \
         requirements.txt with it (`python -m pip install -r requirements.txt`)"
    );
    const RECORD: &str = "media:enc=utf8;ext=json;fmt=json;record";

    let tmp = std::env::temp_dir().join(format!("capdag-dev-build-dir-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let home = tmp.join("home");
    let files = tmp.join("files");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&files).unwrap();
    std::fs::write(files.join("person.json"), r#"{"name": "ann"}"#).unwrap();

    // A Rust project as its build leaves it: the binary under target/release/.
    let project = tmp.join("json-inspector");
    let built = project.join("target/release/json-inspector");
    std::fs::create_dir_all(built.parent().unwrap()).unwrap();
    std::fs::copy(crate_dir().join("tests/fixtures/json-inspector/cartridge.py"), &built).unwrap();
    std::fs::set_permissions(&built, std::fs::Permissions::from_mode(0o755)).unwrap();
    let (_, ok, err) = run_capdag(&home, &["dev", "install", project.to_str().unwrap()], None);
    assert!(ok, "`dev install` of the built project failed: {err}");

    // Installed as dev install lays it out: cartridge.json at the version
    // directory's top, the binary where the build put it.
    let version_dir = home
        .join(".capdag/cartridges/dev")
        .join(format!("v{}", capdag::CARTRIDGE_REGISTRY_VERSION))
        .join("nightly/json-inspector/0.1.0");
    assert!(version_dir.join("cartridge.json").is_file(), "no cartridge.json at {}", version_dir.display());
    assert!(version_dir.join("target/release/json-inspector").is_file(), "the binary is not under {}", version_dir.display());
    assert!(!version_dir.join("json-inspector").exists(), "the binary was moved out of its build directory");

    // Detection asks it, so it was hosted with its identity.
    let path = files.join("person.json").display().to_string();
    let (out, _, err) = run_capdag(&home, &["--json", "--no-input", "run", &path, "--dry-run"], None);
    assert_eq!(
        planned_inputs(&out).get("person.json").map(String::as_str),
        Some(RECORD),
        "the dev-installed cartridge was not asked what person.json is; stdout:\n{out}\nstderr:\n{err}"
    );

    // A fabric cap it serves runs on it.
    let (out, ok, err) = run_capdag(&home, &["run", "[in -> identity -> out]", "-"], Some("unchanged"));
    assert!(ok, "the run of identity, served by the dev-installed cartridge, failed: {err}");
    assert_eq!(out, "unchanged", "identity echoes its input; stderr:\n{err}");

    let _ = std::fs::remove_dir_all(&tmp);
}

// TEST8511: a run whose step two installed cartridges serve runs to the end:
// both are attached and the router chooses one for each call. Two dev-installed
// cartridges serve the same cap, `stamp-test`, and each stamps its own name on
// what it is given, so the output says which one ran.
// One of them that no longer answers, and may provide anything, is said in one line,
// or in a record under --json, and the run goes on with the other; where it is the
// only one, nothing runs, and the command names it and says what to do. One known to
// provide the cap, and refused, is not passed over for the other.
#[test]
fn test8511_a_step_two_installed_cartridges_serve_runs_on_the_one_the_router_chooses() {
    assert!(
        python_runtime_available(),
        "this e2e requires the interpreter the runtime launches cartridges with to have \
         capdag, tagged-urn, cbor2 and ops installed: install the workspace's \
         requirements.txt with it (`python -m pip install -r requirements.txt`)"
    );
    let tmp = std::env::temp_dir().join(format!("capdag-several-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let home = tmp.join("home");
    std::fs::create_dir_all(&home).unwrap();

    let fixture = std::fs::read_to_string(crate_dir().join("tests/fixtures/stamper/cartridge.py")).unwrap();
    for name in ["stamper-a", "stamper-b"] {
        // The project directory is named for the cartridge, as `dev install` reads it.
        let project = tmp.join(name);
        std::fs::create_dir_all(&project).unwrap();
        let entry = project.join("cartridge.py");
        let source = fixture.replace("__STAMPER_NAME__", name);
        assert_ne!(source, fixture, "the fixture no longer carries the name anchor `__STAMPER_NAME__`");
        std::fs::write(&entry, source).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&entry, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let (_, ok, err) = run_capdag(&home, &["dev", "install", project.to_str().unwrap()], None);
        assert!(ok, "`dev install` of {name} failed: {err}");
    }

    let mut ran_on = Vec::new();
    for text in ["one", "two", "three"] {
        let (out, ok, err) = run_capdag(&home, &["run", "[in -> stamp-test -> out]", "-"], Some(text));
        assert!(ok, "the run of a cap two installed cartridges serve failed: {err}");
        let (name, stamped) = out
            .split_once(':')
            .unwrap_or_else(|| panic!("the output is not `<name>:<text>`: {out:?}; stderr:\n{err}"));
        assert_eq!(stamped, text, "the step's output is its input, stamped; stderr:\n{err}");
        ran_on.push(name.to_string());
    }
    // The router's rule chooses the first attached of equal providers, and
    // the run attaches its cartridges in the order of their entry points.
    assert_eq!(ran_on, ["stamper-a", "stamper-a", "stamper-a"], "every call goes to the provider the router's rule picks");

    let installed = |name: &str| {
        let root = home.join(".capdag/cartridges/dev").join(format!("v{}", capdag::CARTRIDGE_REGISTRY_VERSION)).join("nightly");
        root.join(name).join("0.1.0")
    };
    let stamp = ["run", "[in -> stamp-test -> out]", "-"];
    let json = [&stamp[..], &["--json", "-o", "out"]].concat();
    let json: Vec<String> = json.iter().map(|arg| if *arg == "out" { tmp.join("out").display().to_string() } else { arg.to_string() }).collect();
    let json: Vec<&str> = json.iter().map(String::as_str).collect();

    std::fs::write(installed("stamper-b").join("cartridge.py"), "import sys\nprint('no model here', file=sys.stderr)\nsys.exit(3)\n").unwrap();
    let said = "Running without stamper-b 0.1.0, which may be the one you meant for stamp-test: It did not answer when it was \
                started. `capdag cartridge list` tries it again.";
    let (out, ok, err) = run_capdag(&home, &stamp, Some("four"));
    assert!(ok && out == "stamper-a:four", "{out}; stderr:\n{err}");
    let lines: Vec<&str> = err.lines().filter(|line| line.contains("stamper-b")).collect();
    assert!(matches!(lines[..], [line] if line.starts_with(said) && line.ends_with("no model here")), "{err}");
    let (out, ok, err) = run_capdag(&home, &json, Some("five"));
    assert!(ok, "{out}; stderr:\n{err}");
    let records: Vec<serde_json::Value> = out.lines().map(|line| serde_json::from_str(line).expect("a record")).collect();
    let without: Vec<&serde_json::Value> = records.iter().filter(|record| record["type"] == "without").collect();
    let [record] = without[..] else { panic!("{out}") };
    assert_eq!(
        (&record["cartridge"], &record["version"], &record["from"], &record["known"]),
        (&"stamper-b".into(), &"0.1.0".into(), &"dev".into(), &false.into()),
        "{record}"
    );
    assert!(record["cap"].as_str().unwrap().contains("stamp-test") && record["why"].as_str().unwrap().starts_with("It did not answer"), "{record}");

    // Its bytes are as they were, and its record is for another fabric.
    let of_a = installed("stamper-a").join("cartridge.json");
    let mut changed: serde_json::Value = serde_json::from_slice(&std::fs::read(&of_a).unwrap()).unwrap();
    changed["fabric_manifest_version"] = 1.into();
    std::fs::write(&of_a, changed.to_string()).unwrap();
    let identity = ["run", "[in -> identity -> out]", "-"];
    let (out, ok, err) = run_capdag(&home, &identity, Some("six"));
    assert!(!ok && out.is_empty(), "{out}; stderr:\n{err}");
    assert!(err.contains("the installed stamper-a cannot be used") && err.contains("stamper-a 0.1.0 provides identity."), "{err}");
    assert!(err.contains("to run without it: capdag cartridge remove stamper-a --from=dev"), "{err}");

    std::fs::remove_dir_all(installed("stamper-a").parent().unwrap()).unwrap();
    let (out, ok, err) = run_capdag(&home, &identity, Some("seven"));
    assert!(!ok && out.is_empty(), "{out}; stderr:\n{err}");
    assert!(err.contains("nothing in use here provides identity") && err.contains("the installed stamper-b 0.1.0 may, and is not used."), "{err}");
    assert!(err.contains("hint: capdag cartridge list, which tries it again"), "{err}");
    let (out, ok, err) = run_capdag(&home, &stamp, Some("eight"));
    assert!(!ok && out.is_empty(), "{out}; stderr:\n{err}");
    assert!(err.contains("the installed stamper-b 0.1.0 may have it, and is not used. It did not answer"), "{err}");

    let _ = std::fs::remove_dir_all(&tmp);
}

/// The `bundle.json` under a bundled-cartridges root.
fn read_bundle_manifest(root: &Path) -> serde_json::Value {
    let bytes = std::fs::read(root.join("bundle.json")).expect("bundle.json was written");
    serde_json::from_slice(&bytes).expect("bundle.json is JSON")
}

// TEST8056: a build records its bundle manifest before it signs the bundled
// cartridges for their platform, and hashes it again afterwards without
// starting them. On macOS the build phase signs each bundled cartridge into the
// app sandbox, and a cartridge signed so traps when anything but its app starts
// it: asking it for its caps then fails, and the build stopped there. The
// stand-in here is a cartridge whose entry is rewritten, after the record, into
// one that aborts as soon as it is started.
#[test]
fn test8056_a_bundle_signed_for_its_platform_is_hashed_again_without_starting_a_cartridge() {
    assert!(
        python_runtime_available(),
        "this e2e requires the interpreter the runtime launches cartridges with to have \
         capdag, tagged-urn, cbor2 and ops installed: install the workspace's \
         requirements.txt with it (`python -m pip install -r requirements.txt`)"
    );
    let tmp = std::env::temp_dir().join(format!("capdag-bundle-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let home = tmp.join("home");
    std::fs::create_dir_all(&home).unwrap();

    // Staged as a build stages a bundled cartridge:
    // `{slug}/v{n}/{channel}/{name}/{version}/`, its cartridge.json beside it.
    let root = tmp.join("bundled-cartridges");
    let fabric = capdag::FABRIC_MANIFEST_VERSION;
    let dir = root.join(format!("dev/v{fabric}/nightly/json-inspector/0.1.0"));
    std::fs::create_dir_all(&dir).unwrap();
    let entry = dir.join("cartridge.py");
    std::fs::copy(crate_dir().join("tests/fixtures/json-inspector/cartridge.py"), &entry).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&entry, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let record = serde_json::json!({
        "name": "json-inspector", "version": "0.1.0", "channel": "nightly", "registry_url": null,
        "entry": "cartridge.py", "installed_at": "2026-11-16T00:00:00Z", "installed_from": "bundle",
        "fabric_manifest_version": fabric,
    });
    std::fs::write(dir.join("cartridge.json"), serde_json::to_vec_pretty(&record).unwrap()).unwrap();
    let root_arg = root.to_str().unwrap();

    // Recorded as soon as it is staged: the cartridge is started once and its
    // HELLO gives the caps.
    let (_, ok, err) = run_capdag(&home, &["dev", "bundle-manifest", "--root", root_arg, "--environment", "dev"], None);
    assert!(ok, "recording the staged bundle failed: {err}");
    let recorded = read_bundle_manifest(&root);
    let recorded_entry = &recorded["cartridges"][0];
    assert_eq!(recorded_entry["name"], "json-inspector");
    let groups = recorded_entry["cap_groups"].as_array().expect("cap_groups is a list");
    assert_eq!(groups.len(), 1, "the HELLO's one cap group: {recorded_entry}");
    assert_eq!(groups[0]["adapter_urns"][0], "media:enc=utf8;fmt=json", "{recorded_entry}");

    // Signed for the platform: its bytes change, and it no longer starts.
    std::fs::write(&entry, "#!/usr/bin/env python3\nimport os\nos.abort()\n").unwrap();
    let (_, ok, err) = run_capdag(&home, &["dev", "bundle-manifest", "--root", root_arg, "--environment", "dev"], None);
    assert!(!ok, "a cartridge that cannot start cannot be asked for its caps");
    assert!(err.contains("json-inspector 0.1.0 could not be asked for its caps"), "{err}");

    // Hashed again: nothing is started, the caps are the recorded ones, and
    // the hash is the signed bytes'.
    let (_, ok, err) = run_capdag(&home, &["dev", "bundle-rehash", "--root", root_arg, "--environment", "dev"], None);
    assert!(ok, "hashing the signed bundle again failed: {err}");
    let sealed = read_bundle_manifest(&root);
    let sealed_entry = &sealed["cartridges"][0];
    assert_eq!(sealed_entry["cap_groups"], recorded_entry["cap_groups"], "the caps are carried from the record");
    assert_eq!(sealed_entry["fabric_manifest_version"], fabric);
    let (hash, ok, err) = run_capdag(&home, &["dev", "hash-dir", dir.to_str().unwrap()], None);
    assert!(ok, "{err}");
    assert_eq!(sealed_entry["sha256"], hash.as_str(), "the hash is the signed directory's");
    assert_ne!(sealed_entry["sha256"], recorded_entry["sha256"]);
    assert!(!root.join("bundle.json.sig").exists(), "no signature of earlier bytes is left beside it");

    let _ = std::fs::remove_dir_all(&tmp);
}

// TEST22306: under --json, `capdag dev bundle-rehash` says the manifest it
// wrote as one `bundle_manifest` record (its state, path, environment, and
// each cartridge with the hash of its directory as staged now) and nothing
// else on stdout, where without --json it prints the manifest's path alone
// for a build to capture. `bundle-manifest` writes and says its manifest the
// same way. Nothing is started: the record is taken through the library.
#[test]
fn test22306_bundle_rehash_under_json_is_one_bundle_manifest_record() {
    let tmp = tempfile::TempDir::new().expect("a scratch directory");
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let root = tmp.path().join("bundled-cartridges");
    let fabric = capdag::FABRIC_MANIFEST_VERSION;
    let dir = root.join(format!("dev/v{fabric}/nightly/stamper/0.1.0"));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("stamper"), "#!/bin/sh\nexit 1\n").unwrap();
    let record = serde_json::json!({
        "name": "stamper", "version": "0.1.0", "channel": "nightly", "registry_url": null,
        "entry": "stamper", "installed_at": "2026-12-19T00:00:00Z", "installed_from": "bundle",
        "fabric_manifest_version": fabric,
    });
    std::fs::write(dir.join("cartridge.json"), serde_json::to_vec_pretty(&record).unwrap()).unwrap();
    let mut asked = std::collections::BTreeMap::new();
    asked.insert(
        ("stamper".to_string(), "0.1.0".to_string(), "nightly".to_string()),
        capdag::AskedCartridge {
            staged: capdag::StagedCartridge { dir: dir.clone(), fabric_manifest_version: fabric },
            cap_groups: Vec::new(),
        },
    );
    let recorded = capdag::bundle_manifest_for("dev", &asked).expect("the staged bundle is recorded");
    let (path, _) = capdag::bundle_manifest_paths(&root);
    std::fs::write(&path, recorded.to_bytes().unwrap()).unwrap();
    // Signed for its platform: its bytes change.
    std::fs::write(dir.join("stamper"), "#!/bin/sh\nexit 2\n").unwrap();

    let root_arg = root.to_str().unwrap();
    let (stdout, ok, err) =
        run_capdag(&home, &["--json", "dev", "bundle-rehash", "--root", root_arg, "--environment", "dev"], None);
    assert!(ok, "hashing the bundle again failed: {err}");
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 1, "one record and nothing else: {stdout}");
    let said: serde_json::Value = serde_json::from_str(lines[0]).expect("the line is a JSON record");
    let hash = capdag::hash_cartridge_directory(&dir).unwrap();
    assert_ne!(recorded.cartridges[0].sha256, hash, "the staged bytes changed after the record");
    assert_eq!(
        said,
        serde_json::json!({
            "type": "bundle_manifest",
            "state": "rehashed",
            "path": path.display().to_string(),
            "environment": "dev",
            "cartridges": [{ "name": "stamper", "version": "0.1.0", "channel": "nightly", "sha256": hash }],
        })
    );
    let (stdout, ok, err) = run_capdag(&home, &["--json", "dev", "hash-dir", dir.to_str().unwrap()], None);
    assert!(ok, "{err}");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&stdout).expect("one JSON record"),
        serde_json::json!({ "type": "hash", "dir": dir.display().to_string(), "hash": hash })
    );
}
