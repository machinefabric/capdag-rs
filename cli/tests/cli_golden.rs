//! The capdag command, recorded: what each command prints and draws in each of
//! its modes, held to a record kept beside this test (`golden/`).
//!
//! Every case runs the real command line in a process of its own, against a
//! fabric registry holding the test cartridge's caps, with the test cartridge
//! itself as the cartridge that runs them (`--dev-bin`): nothing is mocked but
//! where the fabric comes from. A case runs in one of three modes:
//!
//! - **pipes**: stdin, stdout and stderr are pipes, as in a script or CI; the
//!   record holds stdout and stderr byte for byte.
//! - **inline**: stdin and stderr are a terminal and stdout a file, as
//!   `capdag run … > out` is typed at one: the live view and the pickers draw
//!   on stderr, and keys are typed at them.
//! - **full screen**: all three are the terminal, as `capdag view` and
//!   `capdag edit` are typed.
//!
//! What a terminal shows is read through a terminal emulator, the way a person
//! reads it: the record holds the screen at each point a case marks, and once
//! the command has ended. The terminal answers what it is asked (where its
//! cursor is, what it is) as a terminal does.
//!
//! What differs between two runs of the same command is taken out of the
//! record and nothing else: the scratch directories' paths, the test
//! cartridge's path, and how long a run took. `CAPDAG_GOLDEN_UPDATE=1` writes
//! the record afresh from what the commands do now.
#![cfg(unix)]

#[path = "../../tests/support/mod.rs"]
mod support;

use std::io::{Read, Seek, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const TAG: &str = "cli-golden";

/// Set in a case's own process: the command line it runs, as JSON.
const CHILD_ARGV: &str = "CAPDAG_GOLDEN_ARGV";
/// Set in a case's own process: the test cartridge, whose caps the registry
/// holds.
const CHILD_CARTRIDGE: &str = "CAPDAG_GOLDEN_CARTRIDGE";
/// Set in a case's own process when the case binds the engine to a
/// cartridge registry: its URL.
const CHILD_BOUND: &str = "CAPDAG_GOLDEN_BOUND";
/// Set in a case's own process when it plays a world's journey on the
/// engine: the world, whose fabric snapshot the commands resolve against in
/// place of the test cartridge's own registry.
const CHILD_WORLD: &str = "CAPDAG_GOLDEN_WORLD";
/// The descriptor a case's process finds its real stdout on: the test
/// harness writes its own lines on descriptor 1 before the case runs, so the
/// command's stdout is handed over apart and put in place by the case.
const STDOUT_FD: i32 = 3;

/// The terminal a case draws on.
const COLUMNS: u16 = 100;
const ROWS: u16 = 32;

// =============================================================================
// The fabric the commands resolve against
// =============================================================================

/// Aliases a person types for the test cartridge's caps: `test-dag-shout` is
/// `shout`.
const CAP_ALIASES: &[(&str, &str)] = &[
    ("say", "test-dag-say"),
    ("words", "test-dag-words"),
    ("shout", "test-dag-shout"),
    ("join", "test-dag-join"),
    ("pair", "test-dag-pair"),
    ("flaky", "test-dag-flaky"),
    ("fail", "test-dag-fail"),
    ("ask", "test-dag-ask"),
];

/// A text file, as the fabric defines it: what `.txt` is detected as.
const TEXT_FILE: &str = "media:enc=utf8;ext=txt";

/// The test cartridge's results the fabric defines as files, by the
/// extension each is saved with: what a machine can be planned to make.
const RESULT_FILES: &[(&str, &str)] = &[
    ("media:dag-said;enc=utf8", "said"),
    ("media:dag-word;enc=utf8", "word"),
    ("media:dag-shout;enc=utf8", "shout"),
    ("media:dag-joined;enc=utf8", "joined"),
];

fn media_def(urn: &str, title: &str, extensions: Vec<String>) -> capdag::StoredMediaDef {
    capdag::StoredMediaDef {
        version: 1,
        urn: urn.to_string(),
        media_type: "text/plain".to_string(),
        title: title.to_string(),
        profile_uri: None,
        schema: None,
        description: None,
        documentation: None,
        dims: Vec::new(),
        validation: None,
        metadata: None,
        extensions,
    }
}

/// The registry every case resolves against: the test cartridge's caps as
/// its manifest declares them, a media definition for each shape of every
/// type they name (as a fabric publishes every type a cap names: their sides,
/// each argument and what it accepts, each output, `media:` among them), a
/// text file type, and an alias for each cap.
fn golden_registry(cartridge: &Path) -> Arc<capdag::FabricRegistry> {
    let output = Command::new(cartridge)
        .arg("manifest")
        .output()
        .expect("the test cartridge prints its manifest");
    assert!(output.status.success(), "`testcartridge manifest` failed");
    let manifest = capdag::CapManifest::from_advertised(&output.stdout)
        .expect("the test cartridge's manifest is valid cap definitions");
    let caps: Vec<capdag::Cap> = manifest.all_caps().into_iter().cloned().collect();
    let registry = capdag::FabricRegistry::new_for_test();
    let mut named: Vec<String> = Vec::new();
    for cap in &caps {
        named.push(cap.urn.in_spec().to_string());
        named.push(cap.urn.out_spec().to_string());
        for arg in cap.get_args() {
            named.push(arg.media_urn.clone());
            named.push(arg.accepted_urn().to_string());
        }
        named.extend(cap.get_outputs().iter().map(|output| output.media_urn.clone()));
    }
    let mut urns: Vec<String> = named
        .iter()
        .flat_map(|urn| capdag::MediaUrn::from_string(urn).unwrap().reference_base().splits())
        .map(|shape| shape.to_string())
        .collect();
    urns.sort();
    urns.dedup();
    for urn in urns {
        if registry.get_cached_media_def(&urn).is_ok() {
            continue;
        }
        let title = if urn == "media:" { "Any Media".to_string() } else { urn.trim_start_matches("media:").to_string() };
        let extensions = RESULT_FILES
            .iter()
            .filter(|(result, _)| capdag::MediaUrn::from_string(result).unwrap().is_equivalent(&capdag::MediaUrn::from_string(&urn).unwrap()))
            .map(|(_, extension)| extension.to_string())
            .collect();
        registry.insert_cached_media_def_for_test(media_def(&urn, &title, extensions)).expect("the registry cache holds the test media def");
        registry.list_media_in_manifest_for_test(&urn, 1).expect("the test manifest lists the media");
    }
    registry.insert_cached_media_def_for_test(media_def(TEXT_FILE, "Text file", vec!["txt".to_string()])).expect("the registry cache holds the test media def");
    registry.list_media_in_manifest_for_test(TEXT_FILE, 1).expect("the test manifest lists the media");
    registry.insert_cached_alias_for_test(capdag::StoredAlias {
        name: "txt".to_string(),
        target: TEXT_FILE.to_string(),
        version: 1,
    }).expect("the registry cache holds the test alias");
    for (alias, tag) in CAP_ALIASES {
        let cap = caps
            .iter()
            .find(|cap| cap.urn.to_string().contains(tag))
            .unwrap_or_else(|| panic!("the test cartridge serves no cap tagged {tag}"));
        registry.insert_cached_alias_for_test(capdag::StoredAlias {
            name: alias.to_string(),
            target: cap.urn.to_string(),
            version: 1,
        }).expect("the registry cache holds the test alias");
    }
    registry.add_caps_to_cache(caps).expect("the registry cache holds the test caps");
    Arc::new(registry)
}

// =============================================================================
// A case's own process
// =============================================================================

/// In a case's own process: run the command line it was given and end with
/// its status. Elsewhere: nothing.
fn run_child_if_asked() {
    let Ok(argv) = std::env::var(CHILD_ARGV) else {
        return;
    };
    let argv: Vec<String> = serde_json::from_str(&argv).expect("the case's command line is JSON");
    let cartridge = PathBuf::from(std::env::var(CHILD_CARTRIDGE).expect("the case names the test cartridge"));
    // SAFETY: descriptor 3 was opened for this process by the case that
    // started it; dup2 replaces descriptor 1 with it.
    unsafe {
        assert_eq!(libc::dup2(STDOUT_FD, libc::STDOUT_FILENO), libc::STDOUT_FILENO);
        libc::close(STDOUT_FD);
    }
    let code = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .expect("a runtime for the command")
        .block_on(async move {
            let registry = match std::env::var(CHILD_WORLD) {
                Ok(world) => {
                    let scenarios = capdag_tuikit::scenario::world::Scenarios::bundled();
                    let world = scenarios.world(&world).expect("the journey's world");
                    scenarios
                        .fabric(&world.fabric)
                        .and_then(|snapshot| snapshot.registry())
                        .expect("the world's fabric snapshot opens as a registry")
                }
                Err(_) => golden_registry(&cartridge),
            };
            let host = capdag_cli::engine::EngineHost::on_registry(registry);
            let host = match std::env::var(CHILD_BOUND) {
                Ok(url) => host.bound_to(url),
                Err(_) => host,
            };
            capdag_tuikit::cli::run_command_line(argv, Arc::new(host)).await
        });
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    std::process::exit(code);
}

// =============================================================================
// Cases
// =============================================================================

/// Where a case's streams go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Pipes,
    Inline,
    FullScreen,
}

/// What a case does at a terminal, in order.
#[derive(Debug, Clone, Copy)]
enum Step {
    /// Wait until the screen shows this text.
    Wait(&'static str),
    /// Type these bytes.
    Press(&'static str),
    /// Record the screen as it stands, under this name.
    Look(&'static str),
}

struct Case {
    /// The test's name: its record is `golden/<name>.txt`.
    name: &'static str,
    mode: Mode,
    /// The command line after `capdag`. `{cartridge}` is the test
    /// cartridge's path.
    args: &'static [&'static str],
    /// Bytes piped on stdin (pipes only).
    stdin: Option<&'static str>,
    steps: &'static [Step],
    /// The cartridge registry the engine is bound to, in place of the
    /// build's (which is none).
    bound: Option<&'static str>,
}

impl Case {
    const fn pipes(name: &'static str, args: &'static [&'static str]) -> Self {
        Case { name, mode: Mode::Pipes, args, stdin: None, steps: &[], bound: None }
    }

    /// This case with the engine bound to the cartridge registry at `url`.
    const fn bound_to(self, url: &'static str) -> Self {
        Case { bound: Some(url), ..self }
    }
}

/// The files every case starts with, in its working directory.
const FILES: &[(&str, &str)] = &[
    ("in.txt", "hello brave world\n"),
    ("other.txt", "quiet small things\n"),
    ("loud.machine", "[words cap:in=\"media:enc=utf8\";test-dag-words;out=\"media:dag-word;enc=utf8\"]\n[shout cap:in=\"media:enc=utf8\";test-dag-shout;out=\"media:dag-shout;enc=utf8\"]\n[doc -> words -> w]\n[w -> shout -> loud]\n"),
    // Three steps, two of them in the map over the words: each word paired
    // with itself, and the pair shouted.
    ("paired.machine", "[words cap:in=\"media:enc=utf8\";test-dag-words;out=\"media:dag-word;enc=utf8\"]\n[pair cap:in=\"media:enc=utf8\";test-dag-pair;out=\"media:dag-pair;enc=utf8\"]\n[shout cap:in=\"media:enc=utf8\";test-dag-shout;out=\"media:dag-shout;enc=utf8\"]\n[doc -> words -> w]\n[(w, right=w) -> pair -> p]\n[p -> shout -> loud]\n"),
    ("say.machine","[say cap:in=\"media:void\";test-dag-say;out=\"media:dag-said;enc=utf8\"]\n[words cap:in=\"media:enc=utf8\";test-dag-words;out=\"media:dag-word;enc=utf8\"]\n[(text=\"hello brave world\") -> say -> s]\n[s -> words -> w]\n"),
    ("refuses.machine", "[words cap:in=\"media:enc=utf8\";test-dag-words;out=\"media:dag-word;enc=utf8\"]\n[shout cap:in=\"media:enc=utf8\";test-dag-shout;out=\"media:dag-shout;enc=utf8\"]\n[doc -> words -> w]\n[(w, fail-on=\"brave\") -> shout -> loud]\n"),
    // A map whose last item is refused while the items before it are still
    // running: each of those takes far longer than any run takes to refuse,
    // so the refusal ends the map with them in flight, and only a refusal
    // that fails to cancel them lets them end.
    ("refuses-last.machine", "[words cap:in=\"media:enc=utf8\";test-dag-words;out=\"media:dag-word;enc=utf8\"]\n[shout cap:in=\"media:enc=utf8\";test-dag-shout;out=\"media:dag-shout;enc=utf8\"]\n[doc -> words -> w]\n[(w, fail-on=\"world\", delay-ms=30000) -> shout -> loud]\n"),
    ("brave.txt", "brave"),
    // A file whose name, wrapped in brackets, is machine notation: an input,
    // as any file that is there.
    ("notes -> shout -> loud", "hello brave world\n"),
    ("refuses-one.machine", "[shout cap:in=\"media:enc=utf8\";test-dag-shout;out=\"media:dag-shout;enc=utf8\"]\n[(doc, fail-on=\"brave\") -> shout -> loud]\n"),
    ("tolerates.machine", "[words cap:in=\"media:enc=utf8\";test-dag-words;out=\"media:dag-word;enc=utf8\"]\n[shout cap:in=\"media:enc=utf8\";test-dag-shout;out=\"media:dag-shout;enc=utf8\"]\n[doc -> words -> w]\n[(w, fail-on=\"brave\") -> shout{on_error=absent} -> loud]\n"),
    ("upper.machine", "[shout cap:in=\"media:enc=utf8\";test-dag-shout;out=\"media:dag-shout;enc=utf8\"]\n[doc -> shout -> loud]\n"),
    ("tolerates-one.machine", "[shout cap:in=\"media:enc=utf8\";test-dag-shout;out=\"media:dag-shout;enc=utf8\"]\n[(doc, fail-on=\"brave\") -> shout{on_error=absent} -> loud]\n"),
    // Logs a warning and a note through the cartridge's own log, then takes a
    // moment: the host has said what was logged before the step ends.
    ("warns.machine", "[shout cap:in=\"media:enc=utf8\";test-dag-shout;out=\"media:dag-shout;enc=utf8\"]\n[(doc, warn=\"the shout is loud\", note=\"shouting now\", delay-ms=500) -> shout -> loud]\n"),
    ("faults.machine", "[shout cap:in=\"media:enc=utf8\";test-dag-shout;out=\"media:dag-shout;enc=utf8\"]\n[(doc, fault=\"the shout went wrong\", delay-ms=500) -> shout -> loud]\n"),
    ("slow.machine", "[shout cap:in=\"media:enc=utf8\";test-dag-shout;out=\"media:dag-shout;enc=utf8\"]\n[(doc, delay-ms=4000) -> shout -> loud]\n"),
    // A machine kept in a file not named .machine.
    ("loud.notes", "[words cap:in=\"media:enc=utf8\";test-dag-words;out=\"media:dag-word;enc=utf8\"]\n[shout cap:in=\"media:enc=utf8\";test-dag-shout;out=\"media:dag-shout;enc=utf8\"]\n[doc -> words -> w]\n[w -> shout -> loud]\n"),
    ("broken.machine", "[words cap:in=\"media:enc=utf8\";test-dag-words;out=\"media:dag-word;enc=utf8\"]\n[doc -> words -> w\n"),
    ("unknown.machine", "[doc -> nosuch -> w]\n"),
    // A cap that asks another for its answer, and fails as that one does: a
    // model cartridge's download that failed, and a cap no cartridge provides.
    ("download-fails.machine", "[ask cap:in=\"media:enc=utf8\";test-dag-ask;out=\"media:dag-asked;enc=utf8\"]\n[(doc, code=\"MODEL_DOWNLOAD_FAILED\", class=\"environment\", message=\"the connection was reset after 1.0 of 2.5 GB\") -> ask -> answer]\n"),
    ("asks-nobody.machine", "[ask cap:in=\"media:enc=utf8\";test-dag-ask;out=\"media:dag-asked;enc=utf8\"]\n[(doc, whom=\"test-dag-nobody\") -> ask -> answer]\n"),
    // A handler's failure nobody classified.
    ("fails.machine", "[fail cap:in=\"media:enc=utf8\";test-dag-fail;out=\"media:dag-failed;enc=utf8\"]\n[(doc, message=\"the page table is corrupt\") -> fail -> nothing]\n"),
];

const DEV: &str = "--dev-bin";
const CARTRIDGE: &str = "{cartridge}";

/// The keys a terminal sends.
const ENTER: &str = "\r";
const DOWN: &str = "\x1b[B";
const RIGHT: &str = "\x1b[C";
const CTRL_C: &str = "\x03";
const CTRL_S: &str = "\x13";

fn case(name: &str) -> &'static Case {
    CASES
        .iter()
        .find(|case| case.name == name)
        .unwrap_or_else(|| panic!("no case is named {name}"))
}

static CASES: &[Case] = &[
    // ── The command tree ──
    Case::pipes("bare", &[]),
    Case::pipes("help", &["--help"]),
    Case::pipes("help_run", &["help", "run"]),
    Case::pipes("help_unknown", &["help", "rnu"]),
    Case::pipes("run_help_flag", &["run", "--help"]),
    Case::pipes("unknown_command", &["cpas"]),
    Case::pipes("cap_as_command", &["shout", "in.txt"]),
    Case::pipes("machine_as_command", &["loud.machine"]),
    Case::pipes("unknown_word", &["zzzqqq"]),
    Case::pipes("unknown_flag", &["caps", "--nope"]),
    Case::pipes("unknown_flag_json", &["caps", "--nope", "--json"]),
    Case::pipes("unknown_subcommand_json", &["--json", "self", "version"]),
    Case::pipes("fabric_twice", &["--fabric", "https://a.example", "--fabric", "https://b.example", "caps"]),
    Case::pipes("fabric_not_a_url", &["--fabric", "ftp://a.example", "caps"]),
    // ── caps ──
    Case::pipes("caps", &["caps"]),
    Case::pipes("caps_json", &["--json", "caps"]),
    Case::pipes("caps_search", &["caps", "shout"]),
    Case::pipes("caps_search_verbose", &["-v", "caps", "words"]),
    Case::pipes("caps_none", &["caps", "nothingmatches"]),
    Case::pipes("caps_pick_no_input", &["--no-input", "caps", "--pick", "dag"]),
    Case {
        name: "caps_pick_inline",
        mode: Mode::Inline,
        bound: None,
        args: &["caps", "--pick", "dag"],
        stdin: None,
        steps: &[Step::Wait("shout"), Step::Look("the picker"), Step::Press(DOWN), Step::Press(ENTER)],
    },
    // ── info ──
    Case::pipes("info_cap", &["info", "shout"]),
    Case::pipes("info_cap_json", &["--json", "info", "shout"]),
    Case::pipes("info_media", &["info", "txt"]),
    Case::pipes("info_unknown", &["info", "nosuch"]),
    // ── run --explain, graph, view, edit ──
    Case::pipes("explain", &["run", "loud.machine", "--explain"]),
    Case::pipes("explain_json", &["--json", "run", "loud.machine", "--explain"]),
    Case::pipes("explain_broken", &["run", "broken.machine", "--explain"]),
    Case::pipes("explain_unknown_cap", &["run", "unknown.machine", "--explain"]),
    Case::pipes("explain_missing", &["run", "absent.machine", "--explain"]),
    Case::pipes("explain_with_inputs", &["run", "loud.machine", "in.txt", "--explain", DEV, CARTRIDGE]),
    Case::pipes("explain_bracketless", &["run", "doc -> shout -> loud", "--explain"]),
    Case::pipes("graph_bracketless", &["graph", "doc -> shout -> loud", "--format", "dot"]),
    Case::pipes("graph_bracketless_json", &["--json", "graph", "doc -> shout -> loud"]),
    Case::pipes("edit_bracketless", &["edit", "doc -> shout -> loud"]),
    Case::pipes("graph", &["graph", "loud.machine"]),
    Case::pipes("graph_width", &["graph", "say.machine", "--width", "60"]),
    Case::pipes("graph_mermaid", &["graph", "loud.machine", "--format", "mermaid"]),
    Case::pipes("graph_dot", &["graph", "loud.machine", "--format", "dot"]),
    Case::pipes("graph_dot_verbose", &["-v", "graph", "loud.machine", "--format", "dot"]),
    Case {
        name: "graph_terminal",
        mode: Mode::FullScreen,
        bound: None,
        args: &["graph", "say.machine"],
        stdin: None,
        steps: &[],
    },
    Case::pipes("graph_json", &["--json", "graph", "loud.machine"]),
    Case::pipes("graph_json_format", &["--json", "graph", "loud.machine", "--format", "dot"]),
    Case::pipes("graph_json_width", &["--json", "graph", "loud.machine", "--width", "60"]),
    Case::pipes("view_without_terminal", &["view", "loud.machine"]),
    Case::pipes("view_json", &["--json", "view", "say.machine"]),
    Case::pipes("edit_without_terminal", &["edit", "loud.machine"]),
    Case {
        name: "view_full_screen",
        mode: Mode::FullScreen,
        bound: None,
        args: &["view", "loud.machine"],
        stdin: None,
        steps: &[
            Step::Wait("resolves"),
            Step::Look("the machine"),
            Step::Press(RIGHT),
            Step::Look("a node focused"),
            Step::Press(RIGHT),
            Step::Look("the next one focused"),
            Step::Press("q"),
        ],
    },
    Case {
        name: "edit_full_screen",
        mode: Mode::FullScreen,
        bound: None,
        args: &["edit", "loud.machine"],
        stdin: None,
        steps: &[
            Step::Wait("resolves · 2 steps"),
            Step::Look("the machine"),
            Step::Press(RIGHT),
            Step::Press(RIGHT),
            Step::Look("its last step focused"),
            Step::Press("d"),
            Step::Wait("resolves · 1 step"),
            Step::Look("the step deleted"),
            Step::Press(CTRL_S),
            Step::Press("q"),
        ],
    },
    // ── run ──
    // A run's progress lines and --json records are recorded of machines of
    // one step. A map's items run side by side on the cartridge, and the
    // order its signals arrive in — an item's outcome, the map's own
    // progress — is the order they happen to end in, so of a map run only
    // what does not depend on it is recorded: its results, its summary and
    // its errors (`--progress none`, `-q`).
    Case::pipes("run_machine", &["run", "upper.machine", "in.txt", DEV, CARTRIDGE]),
    Case::pipes("run_machine_json", &["--json", "run", "upper.machine", "in.txt", DEV, CARTRIDGE]),
    Case::pipes("run_machine_quiet", &["-q", "run", "loud.machine", "in.txt", DEV, CARTRIDGE]),
    Case::pipes("run_machine_two_files", &["run", "loud.machine", "in.txt", "other.txt", "--progress", "none", DEV, CARTRIDGE]),
    Case::pipes("run_machine_progress_plain", &["run", "upper.machine", "in.txt", "--progress", "plain", DEV, CARTRIDGE]),
    Case::pipes("run_machine_refused", &["run", "refuses-one.machine", "brave.txt", DEV, CARTRIDGE]),
    Case::pipes("run_machine_refused_json", &["--json", "run", "refuses-one.machine", "brave.txt", DEV, CARTRIDGE]),
    Case::pipes("run_machine_tolerated", &["run", "tolerates-one.machine", "brave.txt", DEV, CARTRIDGE]),
    Case::pipes("run_machine_map", &["run", "loud.machine", "in.txt", "--progress", "none", DEV, CARTRIDGE]),
    Case::pipes("run_machine_map_two_steps", &["run", "paired.machine", "in.txt", "--progress", "none", DEV, CARTRIDGE]),
    Case::pipes("run_machine_map_refused", &["run", "refuses-last.machine", "in.txt", "--progress", "none", DEV, CARTRIDGE]),
    Case::pipes(
        "run_machine_map_dropped",
        &["run", "refuses.machine", "in.txt", "--map-policy", "drop", "--progress", "none", DEV, CARTRIDGE],
    ),
    Case::pipes("run_machine_map_tolerated", &["run", "tolerates.machine", "in.txt", "--progress", "none", DEV, CARTRIDGE]),
    // A cartridge's own log: its warning on stderr in every mode, its info
    // at -v, nothing of it at -q, and stdout as it is without it.
    Case::pipes("run_cartridge_warning", &["run", "warns.machine", "in.txt", DEV, CARTRIDGE]),
    Case::pipes("run_cartridge_warning_plain", &["run", "warns.machine", "in.txt", "--progress", "plain", DEV, CARTRIDGE]),
    Case::pipes("run_cartridge_warning_json", &["--json", "run", "warns.machine", "in.txt", DEV, CARTRIDGE]),
    Case::pipes("run_cartridge_warning_quiet", &["-q", "run", "faults.machine", "in.txt", DEV, CARTRIDGE]),
    // ── A step's failure: one sentence, its cause, and the next step ──
    Case::pipes("run_failed_model_download", &["run", "download-fails.machine", "in.txt", DEV, CARTRIDGE]),
    Case::pipes("run_failed_cartridge_missing", &["run", "asks-nobody.machine", "in.txt", DEV, CARTRIDGE]),
    Case::pipes("run_failed_offline", &["--offline", "run", "asks-nobody.machine", "in.txt", DEV, CARTRIDGE])
        .bound_to("https://cartridges.golden.invalid"),
    Case::pipes("run_failed_handler", &["run", "fails.machine", "in.txt", DEV, CARTRIDGE]),
    Case::pipes("run_failed_model_download_json", &["--json", "run", "download-fails.machine", "in.txt", DEV, CARTRIDGE]),
    Case::pipes("run_machine_constant", &["run", "say.machine", DEV, CARTRIDGE]),
    Case::pipes("run_machine_missing_input", &["run", "loud.machine", DEV, CARTRIDGE]),
    Case::pipes("run_machine_bad_option", &["run", "loud.machine", "in.txt", "--shout", DEV, CARTRIDGE]),
    Case::pipes("run_one_step", &["run", "[doc -> shout -> loud]", "in.txt", DEV, CARTRIDGE]),
    Case::pipes("run_option_unknown", &["run", "[doc -> shout -> loud]", "in.txt", "--arg", "fail-on=x", DEV, CARTRIDGE]),
    Case::pipes("explain_inline", &["run", "[doc -> shout -> loud]", "--explain"]),
    Case::pipes("run_unknown_flag", &["run", "[doc -> shout -> loud]", "in.txt", "--loudness", "9", DEV, CARTRIDGE]),
    Case::pipes("run_unknown_step", &["run", "[doc -> shuot -> loud]", "in.txt", DEV, CARTRIDGE]),
    Case::pipes("run_missing_machine_file", &["run", "absent.machine", "in.txt"]),
    // A machine written without its brackets, as a pipe gives it data.
    Case {
        name: "run_bracketless",
        mode: Mode::Pipes,
        bound: None,
        args: &["run", "doc -> shout -> loud", "-"],
        stdin: Some("from a pipe"),
        steps: &[],
    },
    Case::pipes("run_bracketless_json", &["--json", "run", "doc -> shout -> loud", "in.txt", "--arg", "fail-on=x"]),
    Case::pipes("run_notation_named_file", &["run", "notes -> shout -> loud", "--dry-run"]),
    Case {
        name: "run_stdin",
        mode: Mode::Pipes,
        bound: None,
        args: &["run", "[doc -> shout -> loud]", "-", DEV, CARTRIDGE],
        stdin: Some("from a pipe"),
        steps: &[],
    },
    Case {
        name: "run_machine_inline",
        mode: Mode::Inline,
        bound: None,
        args: &["run", "loud.machine", "in.txt", DEV, CARTRIDGE],
        stdin: None,
        steps: &[],
    },
    Case {
        name: "run_machine_inline_refused",
        mode: Mode::Inline,
        bound: None,
        args: &["run", "refuses-last.machine", "in.txt", DEV, CARTRIDGE],
        stdin: None,
        steps: &[],
    },
    Case {
        name: "run_cartridge_warning_inline",
        mode: Mode::Inline,
        bound: None,
        args: &["run", "warns.machine", "in.txt", DEV, CARTRIDGE],
        stdin: None,
        steps: &[Step::Wait("the shout is loud")],
    },
    Case {
        name: "run_stopped_inline",
        mode: Mode::Inline,
        bound: None,
        args: &["run", "slow.machine", "in.txt", "other.txt", DEV, CARTRIDGE],
        stdin: None,
        steps: &[Step::Wait("shout"), Step::Press(CTRL_C)],
    },
    Case {
        name: "run_aborted_inline",
        mode: Mode::Inline,
        bound: None,
        args: &["run", "slow.machine", "in.txt", DEV, CARTRIDGE],
        stdin: None,
        steps: &[Step::Wait("shout"), Step::Press(CTRL_C), Step::Wait("Stopping"), Step::Press(CTRL_C)],
    },
    // ── planning, and run --dry-run ──
    Case::pipes("dry_run_targets", &["run", "in.txt", "--dry-run"]),
    Case::pipes("dry_run_targets_json", &["--json", "run", "in.txt", "--dry-run"]),
    Case::pipes("dry_run_machines", &["run", "in.txt", "--to", "media:dag-shout;enc=utf8", "--dry-run"]),
    Case::pipes("dry_run_settled", &["run", "loud.machine", "in.txt", "--dry-run", DEV, CARTRIDGE]),
    Case::pipes("dry_run_open_input", &["run", "loud.machine", "--dry-run", DEV, CARTRIDGE]),
    Case::pipes("run_planned_no_input", &["--no-input", "run", "in.txt"]),
    Case::pipes("dry_run_machines_json", &["--json", "run", "in.txt", "--to", "media:dag-shout;enc=utf8", "--dry-run"]),
    Case::pipes("run_planned_named", &["run", "in.txt", "--to", "media:dag-shout;enc=utf8", DEV, CARTRIDGE]),
    Case::pipes("dry_run_unknown_extension", &["run", "in.unknown", "--dry-run"]),
    Case {
        name: "dry_run_inline",
        mode: Mode::Inline,
        bound: None,
        args: &["run", "in.txt", "--dry-run", DEV, CARTRIDGE],
        stdin: None,
        steps: &[
            Step::Wait("What should in.txt become?"),
            Step::Look("what to make"),
            Step::Press(ENTER),
            Step::Wait("How should in.txt become"),
            Step::Press(ENTER),
        ],
    },
    Case {
        name: "run_planned_inline",
        mode: Mode::Inline,
        bound: None,
        args: &["run", "in.txt", "-o", "out", DEV, CARTRIDGE],
        stdin: None,
        steps: &[
            Step::Wait("What should in.txt become?"),
            Step::Look("what to make"),
            Step::Press(ENTER),
            Step::Wait("How should in.txt become"),
            Step::Look("the machine"),
            Step::Press(ENTER),
        ],
    },
    // ── cartridges, models, the cache, development, the command itself ──
    Case::pipes("cartridge_list", &["cartridge", "list"]),
    Case::pipes("cartridge_list_json", &["--json", "cartridge", "list"]),
    Case::pipes("cartridge_install_offline", &["--offline", "cartridge", "install", "nosuch"]),
    Case::pipes("model_list", &["--offline", "model", "list"]),
    Case::pipes("cache_clear", &["cache", "clear"]),
    Case::pipes("cache_clear_json", &["--json", "cache", "clear"]),
    Case::pipes("cache_refresh_offline", &["--offline", "cache", "refresh"]),
    Case::pipes("dev_new", &["dev", "new", "made-cartridge", "--lang", "python"]),
    Case::pipes("self_update_offline", &["--offline", "self", "update"]),
    // ── a refusal says what the person did, and the line that does what was meant ──
    Case { name: "run_stdin_unread", mode: Mode::Pipes, bound: None, args: &["run", "--from", "txt", "--to", "media:dag-shout;enc=utf8", "--dry-run", DEV, CARTRIDGE], stdin: Some("hello brave world"), steps: &[] },
    Case { name: "run_stdin_unread_json", mode: Mode::Pipes, bound: None, args: &["--json", "run", "--from", "txt", "--to", "media:dag-shout;enc=utf8", "--dry-run", DEV, CARTRIDGE], stdin: Some("hello brave world"), steps: &[] },
    Case::pipes("run_from_for_file", &["run", "in.txt", "--from", "txt", "--to", "media:dag-shout;enc=utf8", "--dry-run", DEV, CARTRIDGE]),
    Case::pipes("run_from_for_file_json", &["--json", "run", "in.txt", "--from", "txt", "--to", "media:dag-shout;enc=utf8", "--dry-run", DEV, CARTRIDGE]),
    Case { name: "run_unquoted", mode: Mode::Pipes, bound: None, args: &["run", "doc", "-", "-"], stdin: Some("hello"), steps: &[] },
    Case { name: "run_unquoted_json", mode: Mode::Pipes, bound: None, args: &["--json", "run", "doc", "-", "-"], stdin: Some("hello"), steps: &[] },
    Case::pipes("run_machine_in_file", &["run", "loud.notes", "--input", "doc=@in.txt", DEV, CARTRIDGE]),
    Case::pipes("run_machine_in_file_json", &["--json", "run", "loud.notes", "--input", "doc=@in.txt", DEV, CARTRIDGE]),
    Case::pipes("explain_machine_in_file", &["run", "loud.notes", "--explain"]),
    Case::pipes("explain_machine_in_file_json", &["--json", "run", "loud.notes", "--explain"]),
    Case::pipes("run_near_file", &["run", "upper.machine", "in.tx", DEV, CARTRIDGE]),
    Case::pipes("run_near_file_json", &["--json", "run", "upper.machine", "in.tx", DEV, CARTRIDGE]),
    Case::pipes("run_cap_by_position", &["run", "shout", "in.txt", DEV, CARTRIDGE]),
    Case::pipes("run_cap_by_position_json", &["--json", "run", "shout", "in.txt", DEV, CARTRIDGE]),
    Case::pipes("run_type_by_position", &["run", "in.txt", "media:dag-shout;enc=utf8", "--dry-run", DEV, CARTRIDGE]),
    Case::pipes("run_type_by_position_json", &["--json", "run", "in.txt", "media:dag-shout;enc=utf8", "--dry-run", DEV, CARTRIDGE]),
    Case::pipes("run_home", &["run", "~/notes.txt", "--to", "media:dag-shout;enc=utf8", "--dry-run", DEV, CARTRIDGE]),
    Case::pipes("run_home_json", &["--json", "run", "~/notes.txt", "--to", "media:dag-shout;enc=utf8", "--dry-run", DEV, CARTRIDGE]),
    Case::pipes("run_near_machine", &["run", "lod.machine", "in.txt", DEV, CARTRIDGE]),
    Case::pipes("run_near_machine_json", &["--json", "run", "lod.machine", "in.txt", DEV, CARTRIDGE]),
    Case::pipes("run_to_with_machine", &["run", "upper.machine", "in.txt", "--to", "txt", DEV, CARTRIDGE]),
    Case::pipes("run_to_with_machine_json", &["--json", "run", "upper.machine", "in.txt", "--to", "txt", DEV, CARTRIDGE]),
    Case { name: "run_from_with_machine", mode: Mode::Pipes, bound: None, args: &["run", "[doc -> shout -> loud]", "-", "--from", "txt", DEV, CARTRIDGE], stdin: Some("from a pipe"), steps: &[] },
    Case { name: "run_from_with_machine_json", mode: Mode::Pipes, bound: None, args: &["--json", "run", "[doc -> shout -> loud]", "-", "--from", "txt", DEV, CARTRIDGE], stdin: Some("from a pipe"), steps: &[] },
    Case::pipes("run_output_is_file", &["run", "upper.machine", "in.txt", "-o", "other.txt", DEV, CARTRIDGE]),
    Case::pipes("run_output_is_file_json", &["--json", "run", "upper.machine", "in.txt", "-o", "other.txt", DEV, CARTRIDGE]),
    // -o with an extension, where nothing of that name is: the one result's
    // file, refused where the run makes another type or several results.
    Case::pipes("run_output_names_file", &["run", "upper.machine", "in.txt", "-o", "loud.txt", DEV, CARTRIDGE]),
    Case::pipes("run_output_names_file_json", &["--json", "run", "upper.machine", "in.txt", "-o", "loud.txt", DEV, CARTRIDGE]),
    Case::pipes("run_output_other_extension", &["run", "upper.machine", "in.txt", "-o", "loud.m4a", DEV, CARTRIDGE]),
    Case::pipes("run_output_other_extension_json", &["--json", "run", "upper.machine", "in.txt", "-o", "loud.m4a", DEV, CARTRIDGE]),
    Case::pipes("run_output_several", &["run", "loud.machine", "in.txt", "--progress", "none", "--output=loud.txt", DEV, CARTRIDGE]),
    Case::pipes("run_output_several_json", &["--json", "run", "loud.machine", "in.txt", "--progress", "none", "--output=loud.txt", DEV, CARTRIDGE]),
    Case::pipes("run_output_other_extension_there", &["run", "upper.machine", "in.txt", "-o", "other.m4a", DEV, CARTRIDGE]),
    Case::pipes("run_output_is_input", &["run", "upper.machine", "in.txt", "-o", "in.txt", DEV, CARTRIDGE]),
    Case::pipes("run_output_dotted_folder", &["run", "upper.machine", "in.txt", "-o", "v1.2/", DEV, CARTRIDGE]),
    Case::pipes("run_output_named_as_type", &["run", "[doc -> shout -> txt]", "--input", "doc=hello", "-o", "out", DEV, CARTRIDGE]),
    Case::pipes("run_planning_with_machine", &["run", "upper.machine", "in.txt", "--depth", "3", DEV, CARTRIDGE]),
    Case::pipes("run_planning_with_machine_json", &["--json", "run", "upper.machine", "in.txt", "--depth", "3", DEV, CARTRIDGE]),
    Case::pipes("explain_of_inputs", &["run", "in.txt", "--explain"]),
    Case::pipes("explain_of_inputs_json", &["--json", "run", "in.txt", "--explain"]),
    Case::pipes("graph_width_text", &["graph", "loud.machine", "--format", "dot", "--width", "60"]),
    Case::pipes("graph_width_text_json", &["--json", "graph", "loud.machine", "--format", "dot", "--width", "60"]),
    Case { name: "run_from_typo", mode: Mode::Pipes, bound: None, args: &["run", "-", "--from", "tx", "--to", "media:dag-shout;enc=utf8", "--dry-run", DEV, CARTRIDGE], stdin: Some("hello brave world"), steps: &[] },
    Case { name: "run_from_typo_json", mode: Mode::Pipes, bound: None, args: &["--json", "run", "-", "--from", "tx", "--to", "media:dag-shout;enc=utf8", "--dry-run", DEV, CARTRIDGE], stdin: Some("hello brave world"), steps: &[] },
    Case { name: "run_from_dotted", mode: Mode::Pipes, bound: None, args: &["run", "-", "--from", ".txt", "--to", "media:dag-shout;enc=utf8", "--dry-run", DEV, CARTRIDGE], stdin: Some("hello brave world"), steps: &[] },
    Case { name: "run_from_dotted_json", mode: Mode::Pipes, bound: None, args: &["--json", "run", "-", "--from", ".txt", "--to", "media:dag-shout;enc=utf8", "--dry-run", DEV, CARTRIDGE], stdin: Some("hello brave world"), steps: &[] },
    Case { name: "run_from_file_name", mode: Mode::Pipes, bound: None, args: &["run", "-", "--from", "in.txt", "--to", "media:dag-shout;enc=utf8", "--dry-run", DEV, CARTRIDGE], stdin: Some("hello brave world"), steps: &[] },
    Case { name: "run_from_file_name_json", mode: Mode::Pipes, bound: None, args: &["--json", "run", "-", "--from", "in.txt", "--to", "media:dag-shout;enc=utf8", "--dry-run", DEV, CARTRIDGE], stdin: Some("hello brave world"), steps: &[] },
    Case::pipes("run_input_typo", &["run", "upper.machine", "--input", "dc=@in.txt", DEV, CARTRIDGE]),
    Case::pipes("run_input_typo_json", &["--json", "run", "upper.machine", "--input", "dc=@in.txt", DEV, CARTRIDGE]),
    Case::pipes("run_input_only", &["run", "upper.machine", "--input", "text=@in.txt", DEV, CARTRIDGE]),
    Case::pipes("run_input_only_json", &["--json", "run", "upper.machine", "--input", "text=@in.txt", DEV, CARTRIDGE]),
    Case::pipes("caps_in_typo", &["caps", "--in", "tx"]),
    Case::pipes("caps_in_typo_json", &["--json", "caps", "--in", "tx"]),
    Case::pipes("bracketless_as_command", &["doc -> shout -> loud", "in.txt", DEV, CARTRIDGE]),
    Case::pipes("bracketless_as_command_json", &["--json", "doc -> shout -> loud", "in.txt", DEV, CARTRIDGE]),
    Case::pipes("run_arrow_misspelled", &["run", "[doc => shout => loud]", "in.txt", DEV, CARTRIDGE]),
    Case::pipes("run_arrow_misspelled_json", &["--json", "run", "[doc => shout => loud]", "in.txt", DEV, CARTRIDGE]),
    Case::pipes("run_input_file_unnamed", &["run", "upper.machine", "--input", "in.txt", DEV, CARTRIDGE]),
    Case::pipes("run_input_file_unnamed_json", &["--json", "run", "upper.machine", "--input", "in.txt", DEV, CARTRIDGE]),
    Case::pipes("info_near", &["info", "shuot"]),
    Case::pipes("info_near_json", &["--json", "info", "shuot"]),
    Case::pipes("info_file", &["info", "in.txt"]),
    Case::pipes("info_file_json", &["--json", "info", "in.txt"]),
    Case::pipes("model_pull_without_hf", &["model", "pull", "owner/repo"]),
    Case::pipes("model_pull_without_hf_json", &["--json", "model", "pull", "owner/repo"]),
    Case::pipes("model_pull_page", &["model", "pull", "https://huggingface.co/owner/repo"]),
    Case::pipes("model_pull_page_json", &["--json", "model", "pull", "https://huggingface.co/owner/repo"]),
    Case { name: "run_input_unread", mode: Mode::Pipes, bound: None, args: &["run", "upper.machine", DEV, CARTRIDGE], stdin: Some("hello brave world"), steps: &[] },
    Case { name: "run_input_unread_json", mode: Mode::Pipes, bound: None, args: &["--json", "run", "upper.machine", DEV, CARTRIDGE], stdin: Some("hello brave world"), steps: &[] },
    Case::pipes("run_url", &["run", "https://example.com/report.txt", "--to", "media:dag-shout;enc=utf8", "--dry-run"]),
    Case::pipes("run_url_json", &["--json", "run", "https://example.com/report.txt", "--to", "media:dag-shout;enc=utf8", "--dry-run"]),
];

/// The cases whose refusal offers lines that need the network, a model or a
/// further choice to succeed: each gets past the refusal it was offered by.
const OFFERED_PAST: &[&str] = &[
    "model_pull_without_hf",
    "model_pull_page",
    "run_from_typo",
    "run_from_dotted",
    "run_from_file_name",
    "run_stdin_unread",
    "run_from_for_file",
    "run_type_by_position",
    "run_home",
];

/// The cases whose refusal offers lines to type, each of which runs.
const OFFERED: &[&str] = &[
    "unknown_command",
    "unknown_word",
    "help_unknown",
    "run_unknown_step",
    "explain_unknown_cap",
    "info_unknown",
    "info_near",
    "info_file",
    "run_input_unread",
    "run_input_typo",
    "run_input_only",
    "caps_in_typo",
    "bracketless_as_command",
    "run_arrow_misspelled",
    "run_machine_in_file",
    "explain_machine_in_file",
    "run_near_file",
    "run_cap_by_position",
    "run_near_machine",
    "run_to_with_machine",
    "run_from_with_machine",
    "run_output_is_file",
    "run_output_other_extension",
    "run_output_other_extension_there",
    "run_output_several",
    "run_planning_with_machine",
    "explain_of_inputs",
    "graph_width_text",
    "graph_width_text_json",
    "graph_json_format",
    "graph_json_width",
];

// =============================================================================
// Running a case
// =============================================================================

/// What a case did: its command line, its exit status, stdout, stderr (on
/// pipes) and the screens it marked, as they were; and the scratch directory
/// and the test cartridge's path, which [`normalised`] names.
struct Done {
    root: PathBuf,
    cartridge: PathBuf,
    argv: Vec<String>,
    code: Option<i32>,
    stdout: String,
    stderr: Option<String>,
    looks: Vec<(String, String)>,
}

/// The files a home directory starts with.
const HOME_FILES: &[(&str, &str)] = &[("notes.txt", "hello brave world\n")];

/// Where a command runs: a scratch directory of its own, holding the working
/// directory with every case's files and the home directory.
struct Scratch {
    _dir: tempfile::TempDir,
    root: PathBuf,
    work: PathBuf,
    home: PathBuf,
    cartridge: PathBuf,
}

impl Scratch {
    fn new() -> Self {
        let cartridge = support::testcartridge_bin(TAG);
        let dir = tempfile::TempDir::new().expect("a scratch directory");
        // Paths are said as the command sees them: through any link in the
        // scratch directory's own path.
        let root = std::fs::canonicalize(dir.path()).expect("the scratch directory's real path");
        let work = root.join("work");
        let home = root.join("home");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        for (name, content) in FILES {
            std::fs::write(work.join(name), content).unwrap();
        }
        for (name, content) in HOME_FILES {
            std::fs::write(home.join(name), content).unwrap();
        }
        Scratch { _dir: dir, root, work, home, cartridge }
    }

    /// The command line `args` (after `capdag`), `{cartridge}` written as the
    /// test cartridge's path.
    fn argv(&self, args: &[&str]) -> Vec<String> {
        let cartridge_path = self.cartridge.display().to_string();
        let mut argv = vec!["capdag".to_string()];
        argv.extend(args.iter().map(|arg| arg.replace(CARTRIDGE, &cartridge_path)));
        argv
    }

    /// The process that runs `argv` as the command, in test `test`'s own
    /// process.
    fn command(&self, test: &str, argv: &[String]) -> Command {
        let mut command = Command::new(std::env::current_exe().expect("this test's own executable"));
        command
            .args([test, "--exact", "--nocapture", "--test-threads", "1"])
            .current_dir(&self.work)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", &self.home)
            .env("TMPDIR", &self.root)
            .env("LANG", "C.UTF-8")
            .env("LC_ALL", "C.UTF-8")
            // A fabric of its own name, whatever fabric the build is bound to: the
            // commands resolve against the registry the case gives them, and what
            // they say of the fabric names this one.
            .env("CDG_FABRIC_REGISTRY_URL", "https://fabric.golden.invalid")
            // Nothing is fetched: every request goes to a port nothing listens on.
            .env("HTTPS_PROXY", "http://127.0.0.1:9")
            .env("HTTP_PROXY", "http://127.0.0.1:9")
            .env(CHILD_ARGV, serde_json::to_string(argv).unwrap())
            .env(CHILD_CARTRIDGE, &self.cartridge);
        command
    }
}

/// What a case did, as its record holds it.
fn record(case: &Case, test: &str) -> String {
    let done = execute(case, test);
    let mut out = format!("$ {}\n", shown(&done.argv));
    out.push_str(&format!("exit: {}\n", done.code.map_or("signal".to_string(), |c| c.to_string())));
    out.push_str("--- stdout ---\n");
    out.push_str(&done.stdout);
    if let Some(stderr) = done.stderr {
        out.push_str("--- stderr ---\n");
        out.push_str(&stderr);
    }
    for (name, screen) in done.looks {
        out.push_str(&format!("--- screen: {name} ---\n"));
        out.push_str(&screen);
        if !screen.ends_with('\n') {
            out.push('\n');
        }
    }
    normalised(&out, &done.root, &done.cartridge)
}

/// Run a case in a process of its own, in a scratch directory holding
/// [`FILES`]: what it did.
fn execute(case: &Case, test: &str) -> Done {
    let scratch = Scratch::new();
    let (root, cartridge) = (scratch.root.clone(), scratch.cartridge.clone());
    let argv = scratch.argv(case.args);
    let mut command = scratch.command(test, &argv);
    if let Some(url) = case.bound {
        command.env(CHILD_BOUND, url);
    }
    if case.mode != Mode::Pipes {
        command.env("TERM", "xterm-256color");
    }
    let (code, stdout, stderr, looks) = match case.mode {
        Mode::Pipes => run_on_pipes(command, case.stdin),
        Mode::Inline | Mode::FullScreen => run_on_terminal(command, case),
    };
    Done { root, cartridge, argv, code, stdout, stderr, looks }
}

/// A command line as it is typed.
fn shown(argv: &[String]) -> String {
    argv.iter()
        .map(|word| {
            if word.is_empty() || word.chars().any(|c| c.is_whitespace() || "'\"$`\\|&;<>()*?".contains(c)) {
                format!("'{}'", word.replace('\'', "'\\''").replace('\n', "\\n"))
            } else {
                word.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The case's record with what differs between runs named instead: the
/// scratch directory, the cartridge's path, and times.
fn normalised(text: &str, root: &Path, cartridge: &Path) -> String {
    let text = text
        .replace(&cartridge.display().to_string(), "<cartridge>")
        .replace(&root.join("work").display().to_string(), "<work>")
        .replace(&root.join("home").display().to_string(), "<home>")
        .replace(&root.display().to_string(), "<tmp>");
    let times = regex::Regex::new(r"\b\d+(\.\d+)? ?(s|ms)\b").unwrap();
    let text = times.replace_all(&text, "<time>");
    let seconds = regex::Regex::new(r#""seconds":\d+(\.\d+)?"#).unwrap();
    let text = seconds.replace_all(&text, r#""seconds":"<time>""#);
    // A step's token is made afresh for each run.
    let tokens = regex::Regex::new(r"\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b").unwrap();
    let text = tokens.replace_all(&text, "<token>");
    // A fetch is made with the time as a cache-buster.
    let busters = regex::Regex::new(r"\bcb=\d+").unwrap();
    let text = busters.replace_all(&text, "cb=<time>");
    // A screen's lines end where its text does.
    text.lines().map(str::trim_end).collect::<Vec<_>>().join("\n") + "\n"
}

/// Held while a case's descriptors are made and its process started: cases
/// run side by side, and a process started between the moment a terminal is
/// opened and the moment it is marked close-on-exec would hold that terminal
/// open, so its case would never see it end.
static STARTING: Mutex<()> = Mutex::new(());

/// A pipe, closed in every process started from here: its read end and its
/// write end.
fn pipe() -> (OwnedFd, OwnedFd) {
    let (read, write) = std::io::pipe().expect("a pipe");
    (OwnedFd::from(read), OwnedFd::from(write))
}

/// Give the case's process `stdout` as descriptor [`STDOUT_FD`], and
/// nothing on descriptor 1 but where the test harness's own lines are
/// dropped.
fn hand_stdout(command: &mut Command, stdout: &OwnedFd) {
    let fd = stdout.as_raw_fd();
    command.stdout(Stdio::null());
    // SAFETY: only async-signal-safe calls, between fork and exec.
    unsafe {
        command.pre_exec(move || {
            if fd == STDOUT_FD {
                // Already in place: only keep it open across exec.
                if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
            } else if libc::dup2(fd, STDOUT_FD) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

fn read_all(fd: OwnedFd) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = std::fs::File::from(fd).read_to_end(&mut bytes);
        bytes
    })
}

type Ran = (Option<i32>, String, Option<String>, Vec<(String, String)>);

fn run_on_pipes(mut command: Command, stdin: Option<&str>) -> Ran {
    let (stdout_read, stdout_write) = pipe();
    hand_stdout(&mut command, &stdout_write);
    command
        .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stderr(Stdio::piped());
    let mut child = {
        let _starting = STARTING.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        command.spawn().expect("start the case")
    };
    drop(command);
    drop(stdout_write);
    let stdout = read_all(stdout_read);
    if let Some(text) = stdin {
        let mut pipe = child.stdin.take().expect("stdin is a pipe");
        pipe.write_all(text.as_bytes()).expect("write the case's stdin");
    }
    let mut stderr = Vec::new();
    child.stderr.take().expect("stderr is a pipe").read_to_end(&mut stderr).unwrap();
    let status = wait(&mut child, Duration::from_secs(120));
    let stdout = stdout.join().expect("stdout was read");
    (
        status,
        String::from_utf8_lossy(&stdout).into_owned(),
        Some(String::from_utf8_lossy(&stderr).into_owned()),
        Vec::new(),
    )
}

fn wait(child: &mut std::process::Child, timeout: Duration) -> Option<i32> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait().expect("ask whether the case runs") {
            return status.code();
        }
        if Instant::now() >= deadline {
            // Ended by its own handle: the process this test started.
            let _ = child.kill();
            let _ = child.wait();
            panic!("the case did not end within {timeout:?}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A new pseudo-terminal, closed in every process started from here: its far
/// end and its near end. Opened while [`STARTING`] is held.
fn open_pty() -> (OwnedFd, OwnedFd) {
    let mut far: libc::c_int = -1;
    let mut near: libc::c_int = -1;
    let mut size = libc::winsize { ws_row: ROWS, ws_col: COLUMNS, ws_xpixel: 0, ws_ypixel: 0 };
    // SAFETY: openpty writes the two descriptors it opens; the size is read.
    let opened = unsafe { libc::openpty(&mut far, &mut near, std::ptr::null_mut(), std::ptr::null_mut(), &mut size) };
    assert_eq!(opened, 0, "openpty: {}", std::io::Error::last_os_error());
    for fd in [far, near] {
        // SAFETY: fd was just opened here; F_SETFD sets its descriptor flags.
        assert_ne!(unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) }, -1, "close-on-exec");
    }
    // SAFETY: both were just opened and are owned here.
    unsafe { (OwnedFd::from_raw_fd(far), OwnedFd::from_raw_fd(near)) }
}

/// The terminal a case draws on, as a person sees it.
struct Screen {
    parser: vt100::Parser,
    /// When something was last drawn.
    drawn_at: Instant,
}

/// Read what is drawn on the terminal into the screen, answering what a
/// terminal is asked: where its cursor is, and what it is (a terminal that
/// speaks the legacy keyboard protocol).
fn read_terminal(far: std::fs::File, mut answers: std::fs::File, screen: Arc<Mutex<Screen>>) {
    let mut far = far;
    let mut buffer = [0u8; 8192];
    let mut pending: Vec<u8> = Vec::new();
    loop {
        let read = match far.read(&mut buffer) {
            Ok(0) | Err(_) => return,
            Ok(read) => read,
        };
        pending.extend_from_slice(&buffer[..read]);
        let mut screen = screen.lock().unwrap();
        // Each question is answered once the bytes before it are drawn, so the
        // cursor it is told is the one those bytes left.
        loop {
            let asked = [b"\x1b[6n".as_slice(), b"\x1b[c".as_slice()]
                .iter()
                .filter_map(|question| find(&pending, question).map(|at| (at, *question)))
                .min_by_key(|(at, _)| *at);
            let Some((at, question)) = asked else { break };
            screen.parser.process(&pending[..at + question.len()]);
            pending.drain(..at + question.len());
            let answer = if question == b"\x1b[6n" {
                let (row, column) = screen.parser.screen().cursor_position();
                format!("\x1b[{};{}R", row + 1, column + 1).into_bytes()
            } else {
                b"\x1b[?1;2c".to_vec()
            };
            if answers.write_all(&answer).is_err() {
                return;
            }
        }
        // A question can arrive split: keep a tail that could begin one.
        let keep = pending.len().min(3);
        let drawable = pending.len() - keep;
        screen.parser.process(&pending[..drawable]);
        pending.drain(..drawable);
        if pending.first() != Some(&0x1b) {
            screen.parser.process(&pending);
            pending.clear();
        }
        screen.drawn_at = Instant::now();
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|window| window == needle)
}

fn contents(screen: &Arc<Mutex<Screen>>) -> String {
    screen.lock().unwrap().parser.screen().contents()
}

/// The screen once nothing has been drawn on it for a while: a frame whole.
fn settled(screen: &Arc<Mutex<Screen>>) -> String {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let quiet = screen.lock().unwrap().drawn_at.elapsed();
        if quiet >= Duration::from_millis(400) || Instant::now() >= deadline {
            return contents(screen);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn run_on_terminal(mut command: Command, case: &Case) -> Ran {
    let starting = STARTING.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let (far, near) = open_pty();
    let terminal = |what: &str| -> OwnedFd {
        near.try_clone().unwrap_or_else(|e| panic!("the terminal as {what}: {e}"))
    };
    let mut stdout_file = tempfile::tempfile().expect("a file for stdout");
    let stdout_fd = match case.mode {
        Mode::FullScreen => terminal("stdout"),
        _ => OwnedFd::from(stdout_file.try_clone().expect("the file as stdout")),
    };
    hand_stdout(&mut command, &stdout_fd);
    command.stdin(Stdio::from(terminal("stdin"))).stderr(Stdio::from(terminal("stderr")));
    // SAFETY: only async-signal-safe calls, between fork and exec.
    unsafe {
        command.pre_exec(|| {
            // A session of its own, with the terminal as its controlling
            // terminal: what a full-screen surface reads its keys from.
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY as _, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn().expect("start the case on a terminal");
    drop(command);
    drop(near);
    drop(stdout_fd);
    drop(starting);
    let far = std::fs::File::from(far);
    let mut keys = far.try_clone().unwrap();
    let answers = far.try_clone().unwrap();
    let screen = Arc::new(Mutex::new(Screen { parser: vt100::Parser::new(ROWS, COLUMNS, 0), drawn_at: Instant::now() }));
    let reader = {
        let screen = screen.clone();
        std::thread::spawn(move || read_terminal(far, answers, screen))
    };
    let mut looks: Vec<(String, String)> = Vec::new();
    for step in case.steps {
        match step {
            Step::Wait(text) => {
                let deadline = Instant::now() + Duration::from_secs(60);
                while !contents(&screen).contains(text) {
                    if let Some(status) = child.try_wait().unwrap() {
                        panic!("{}: the command ended ({status}) before it showed '{text}'\n{}", case.name, contents(&screen));
                    }
                    assert!(Instant::now() < deadline, "{}: '{text}' was never shown\n{}", case.name, contents(&screen));
                    std::thread::sleep(Duration::from_millis(30));
                }
            }
            Step::Press(bytes) => {
                keys.write_all(bytes.as_bytes()).unwrap();
                keys.flush().unwrap();
                std::thread::sleep(Duration::from_millis(150));
            }
            Step::Look(name) => looks.push((name.to_string(), settled(&screen))),
        }
    }
    let code = wait(&mut child, Duration::from_secs(120));
    let grace = Instant::now() + Duration::from_secs(5);
    while !reader.is_finished() && Instant::now() < grace {
        std::thread::sleep(Duration::from_millis(20));
    }
    looks.push(("at the end".to_string(), contents(&screen)));
    let mut stdout = Vec::new();
    stdout_file.rewind().and_then(|()| stdout_file.read_to_end(&mut stdout)).expect("stdout was read");
    (code, String::from_utf8_lossy(&stdout).into_owned(), None, looks)
}

/// The test `test` of case `name`: in the case's own process, the case's
/// command; otherwise the case held to its record, or the record written
/// afresh.
fn golden(test: &str, name: &str) {
    run_child_if_asked();
    let case = case(name);
    let got = record(case, test);
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden").join(format!("{name}.txt"));
    if std::env::var_os("CAPDAG_GOLDEN_UPDATE").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &got).unwrap();
        return;
    }
    let want = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{name} has no record at {}: {e}; write one with CAPDAG_GOLDEN_UPDATE=1", path.display()));
    if got != want {
        let first = got
            .lines()
            .zip(want.lines())
            .position(|(g, w)| g != w)
            .unwrap_or_else(|| got.lines().count().min(want.lines().count()));
        panic!(
            "{name} differs from its record {} from line {}\n--- recorded ---\n{want}\n--- now ---\n{got}",
            path.display(),
            first + 1
        );
    }
}

// TEST22200: every case has exactly one test, which names itself and its
// case, and every test names a case.
#[test]
fn test22200_every_case_has_one_test() {
    run_child_if_asked();
    let source = include_str!("cli_golden.rs");
    let call = regex::Regex::new(r#"fn (test\d+_\w+)\(\) \{\s*golden\("(test\d+_\w+)", "(\w+)"\)"#).unwrap();
    let mut tested: Vec<&str> = Vec::new();
    for found in call.captures_iter(source) {
        assert_eq!(&found[1], &found[2], "{} names itself as {}", &found[1], &found[2]);
        let name = found.get(3).unwrap().as_str();
        assert!(CASES.iter().any(|case| case.name == name), "{} names no case: {name}", &found[1]);
        assert!(!tested.contains(&name), "case {name} has two tests");
        tested.push(name);
    }
    for case in CASES {
        assert!(tested.contains(&case.name), "case {} has no test", case.name);
    }
}

// TEST22201: `capdag` alone shows the overview of the commands and exits 2.
#[test]
fn test22201_bare() { golden("test22201_bare", "bare") }

// TEST22202: `--help` shows every command, the global flags and where to start.
#[test]
fn test22202_help() { golden("test22202_help", "help") }

// TEST22203: `help run` shows run's long help with its examples.
#[test]
fn test22203_help_run() { golden("test22203_help_run", "help_run") }

// TEST22204: `help` of a command that does not exist names the one meant.
#[test]
fn test22204_help_unknown() { golden("test22204_help_unknown", "help_unknown") }

// TEST22205: `run --help` shows run's own help.
#[test]
fn test22205_run_help_flag() { golden("test22205_run_help_flag", "run_help_flag") }

// TEST22206: a mistyped command is answered with the command it meant.
#[test]
fn test22206_unknown_command() { golden("test22206_unknown_command", "unknown_command") }

// TEST22207: a capability typed as a command says how to run it.
#[test]
fn test22207_cap_as_command() { golden("test22207_cap_as_command", "cap_as_command") }

// TEST22208: a machine file typed as a command says how to run it.
#[test]
fn test22208_machine_as_command() { golden("test22208_machine_as_command", "machine_as_command") }

// TEST22209: a word that is neither a command nor a capability lists the commands.
#[test]
fn test22209_unknown_word() { golden("test22209_unknown_word", "unknown_word") }

// TEST22210: an unknown flag is clap's usage error, exit 2.
#[test]
fn test22210_unknown_flag() { golden("test22210_unknown_flag", "unknown_flag") }

// TEST22211: two different --fabric values are refused.
#[test]
fn test22211_fabric_twice() { golden("test22211_fabric_twice", "fabric_twice") }

// TEST22212: a --fabric that is no http(s) URL is refused.
#[test]
fn test22212_fabric_not_a_url() { golden("test22212_fabric_not_a_url", "fabric_not_a_url") }

// TEST22213: `caps` lists every capability by its alias.
#[test]
fn test22213_caps() { golden("test22213_caps", "caps") }

// TEST22214: `caps --json` gives one record per capability.
#[test]
fn test22214_caps_json() { golden("test22214_caps_json", "caps_json") }

// TEST22215: `caps <word>` lists the capabilities that mention it.
#[test]
fn test22215_caps_search() { golden("test22215_caps_search", "caps_search") }

// TEST22216: `-v caps <word>` shows each capability's URN as well.
#[test]
fn test22216_caps_search_verbose() { golden("test22216_caps_search_verbose", "caps_search_verbose") }

// TEST22217: `caps` of a word nothing mentions says so.
#[test]
fn test22217_caps_none() { golden("test22217_caps_none", "caps_none") }

// TEST22218: `caps --pick` with --no-input and several matches names the flag to choose with.
#[test]
fn test22218_caps_pick_no_input() { golden("test22218_caps_pick_no_input", "caps_pick_no_input") }

// TEST22219: `caps --pick` on a terminal opens the picker inline and prints the alias chosen.
#[test]
fn test22219_caps_pick_inline() { golden("test22219_caps_pick_inline", "caps_pick_inline") }

// TEST22220: `info <cap>` shows what the capability takes, gives and needs.
#[test]
fn test22220_info_cap() { golden("test22220_info_cap", "info_cap") }

// TEST22221: `info <cap> --json` gives the capability's definition.
#[test]
fn test22221_info_cap_json() { golden("test22221_info_cap_json", "info_cap_json") }

// TEST22222: `info <media>` shows the media type and the capabilities that take it.
#[test]
fn test22222_info_media() { golden("test22222_info_media", "info_media") }

// TEST22223: `info` of a name nothing has says so.
#[test]
fn test22223_info_unknown() { golden("test22223_info_unknown", "info_unknown") }

// TEST22224: `run <machine> --explain` names the machine's inputs, steps and outputs.
#[test]
fn test22224_explain() { golden("test22224_explain", "explain") }

// TEST22225: `run <machine> --explain --json` gives the machine's record.
#[test]
fn test22225_explain_json() { golden("test22225_explain_json", "explain_json") }

// TEST22226: `--explain` of a machine that does not parse says where.
#[test]
fn test22226_explain_broken() { golden("test22226_explain_broken", "explain_broken") }

// TEST22227: `--explain` of a machine naming a cap no header declares says which.
#[test]
fn test22227_explain_unknown_cap() { golden("test22227_explain_unknown_cap", "explain_unknown_cap") }

// TEST22228: `--explain` of a machine file that does not exist says so, and how to write one.
#[test]
fn test22228_explain_missing() { golden("test22228_explain_missing", "explain_missing") }

// TEST22229: `graph` prints the machine's picture as text.
#[test]
fn test22229_graph() { golden("test22229_graph", "graph") }

// TEST22230: `graph --width` fits the picture into that many columns.
#[test]
fn test22230_graph_width() { golden("test22230_graph_width", "graph_width") }

// TEST22231: `graph --format mermaid` prints Mermaid source, the same on every
// run: each step labelled by its cap's alias, the nodes in the plan's order.
#[test]
fn test22231_graph_mermaid() { golden("test22231_graph_mermaid", "graph_mermaid") }

// TEST22232: `graph --format dot` prints Graphviz source by alias, the same on
// every run.
#[test]
fn test22232_graph_dot() { golden("test22232_graph_dot", "graph_dot") }

// TEST22233: `-v graph --format dot` names caps and media by URN.
#[test]
fn test22233_graph_dot_verbose() { golden("test22233_graph_dot_verbose", "graph_dot_verbose") }

// TEST22234: `graph` on a terminal draws the picture at the terminal's width.
#[test]
fn test22234_graph_terminal() { golden("test22234_graph_terminal", "graph_terminal") }

// TEST22235: `view` without a terminal prints the picture as `graph` does.
#[test]
fn test22235_view_without_terminal() { golden("test22235_view_without_terminal", "view_without_terminal") }

// TEST22236: `edit` without a terminal says to edit the file and explain it.
#[test]
fn test22236_edit_without_terminal() { golden("test22236_edit_without_terminal", "edit_without_terminal") }

// TEST22237: `view` on a terminal shows the machine full screen, moves focus with Tab, and quits with q.
#[test]
fn test22237_view_full_screen() { golden("test22237_view_full_screen", "view_full_screen") }

// TEST22238: `edit` on a terminal shows the machine, deletes its last step, saves with Ctrl-S,
// quits with q and says what it saved.
#[test]
fn test22238_edit_full_screen() { golden("test22238_edit_full_screen", "edit_full_screen") }

// TEST22239: `run` of a machine on a file shows the run on stderr and writes its result.
#[test]
fn test22239_run_machine() { golden("test22239_run_machine", "run_machine") }

// TEST22240: `run --json` of a machine gives the run's records on stdout.
#[test]
fn test22240_run_machine_json() { golden("test22240_run_machine_json", "run_machine_json") }

// TEST22241: `-q run` of a map says its run's summary and what failed, and no progress.
#[test]
fn test22241_run_machine_quiet() { golden("test22241_run_machine_quiet", "run_machine_quiet") }

// TEST22242: `run` of a one-input machine on two files is two runs, each with its results and summary.
#[test]
fn test22242_run_machine_two_files() { golden("test22242_run_machine_two_files", "run_machine_two_files") }

// TEST22243: `run --progress plain` says the run in plain lines.
#[test]
fn test22243_run_machine_progress_plain() { golden("test22243_run_machine_progress_plain", "run_machine_progress_plain") }

// TEST22244: a step that refuses its input fails the run, named by the step.
#[test]
fn test22244_run_machine_refused() { golden("test22244_run_machine_refused", "run_machine_refused") }

// TEST22245: a refused input under --json is the run's records and the error's.
#[test]
fn test22245_run_machine_refused_json() { golden("test22245_run_machine_refused_json", "run_machine_refused_json") }

// TEST22246: a machine of constants runs on nothing and gives its result on stdout.
#[test]
fn test22246_run_machine_constant() { golden("test22246_run_machine_constant", "run_machine_constant") }

// TEST22247: a machine given nothing for an input names the input.
#[test]
fn test22247_run_machine_missing_input() { golden("test22247_run_machine_missing_input", "run_machine_missing_input") }

// TEST22248: a machine run given an option it has not is refused.
#[test]
fn test22248_run_machine_bad_option() { golden("test22248_run_machine_bad_option", "run_machine_bad_option") }

// TEST22249: `run <cap> <file>` runs one capability on the file.
#[test]
fn test22249_run_one_step() { golden("test22249_run_one_step", "run_one_step") }

// TEST22250: a cap's own option, by its name, reaches the cap.
#[test]
fn test22250_run_option_unknown() { golden("test22250_run_option_unknown", "run_option_unknown") }

// TEST22251: `run <machine> --explain` of a machine written inline shows its own interface.
#[test]
fn test22251_explain_inline() { golden("test22251_explain_inline", "explain_inline") }

// TEST22252: a cap given an option it has not is refused, naming where its options are.
#[test]
fn test22252_run_unknown_flag() { golden("test22252_run_unknown_flag", "run_unknown_flag") }

// TEST22253: `run` of a name no cap has offers the names near it.
#[test]
fn test22253_run_unknown_step() { golden("test22253_run_unknown_step", "run_unknown_step") }

// TEST22254: `run` of a machine file that does not exist says so.
#[test]
fn test22254_run_missing_machine_file() { golden("test22254_run_missing_machine_file", "run_missing_machine_file") }

// TEST22255: `run <cap>` reads its input from a pipe.
#[test]
fn test22255_run_stdin() { golden("test22255_run_stdin", "run_stdin") }

// TEST22256: a run on a terminal draws the live view inline and leaves its summary.
#[test]
fn test22256_run_machine_inline() { golden("test22256_run_machine_inline", "run_machine_inline") }

// TEST22257: a failing run on a terminal leaves its summary and the error: the
// map's refused item, and its other items cancelled while they ran.
#[test]
fn test22257_run_machine_inline_refused() { golden("test22257_run_machine_inline_refused", "run_machine_inline_refused") }

// TEST22258: Ctrl-C in the live view stops the runs: what started finishes, the rest does not start.
#[test]
fn test22258_run_stopped_inline() { golden("test22258_run_stopped_inline", "run_stopped_inline") }

// TEST22259: Ctrl-C twice in the live view aborts the run.
#[test]
fn test22259_run_aborted_inline() { golden("test22259_run_aborted_inline", "run_aborted_inline") }

// TEST22260: `run <file> --dry-run` without a terminal lists what the file can become, and exits 0.
#[test]
fn test22260_dry_run_targets() { golden("test22260_dry_run_targets", "dry_run_targets") }

// TEST22261: `run <file> --dry-run --json` gives the file's type and the targets as records.
#[test]
fn test22261_dry_run_targets_json() { golden("test22261_dry_run_targets_json", "dry_run_targets_json") }

// TEST22262: `run <file> --to <type> --dry-run` without a terminal lists the machines that make it.
#[test]
fn test22262_dry_run_machines() { golden("test22262_dry_run_machines", "dry_run_machines") }

// TEST22263: a dry run of a settled line prints the machine alone on stdout and the line that runs it on stderr.
#[test]
fn test22263_dry_run_settled() { golden("test22263_dry_run_settled", "dry_run_settled") }

// TEST22264: a dry run of a machine given no input prints the machine and names the input still open, exit 0.
#[test]
fn test22264_dry_run_open_input() { golden("test22264_dry_run_open_input", "dry_run_open_input") }

// TEST22265: `run <file>` without --to and with nobody to ask names what it can become, exit 2.
#[test]
fn test22265_run_planned_no_input() { golden("test22265_run_planned_no_input", "run_planned_no_input") }

// TEST22266: `run --to --dry-run --json` gives each machine that makes it as a record.
#[test]
fn test22266_dry_run_machines_json() { golden("test22266_dry_run_machines_json", "dry_run_machines_json") }

// TEST22267: `run <file> --to <type>` where several machines make it and nobody can be asked names them, exit 2.
#[test]
fn test22267_run_planned_named() { golden("test22267_run_planned_named", "run_planned_named") }

// TEST22268: a dry run of a file whose extension no type has says so.
#[test]
fn test22268_dry_run_unknown_extension() { golden("test22268_dry_run_unknown_extension", "dry_run_unknown_extension") }

// TEST24016: a machine written without its brackets, given stdin, is refused
// as that, with the line written with them, where it was refused as no file.
#[test]
fn test24016_run_bracketless() { golden("test24016_run_bracketless", "run_bracketless") }

// TEST24017: a machine written without its brackets is said as that under
// --json too, before what else the line gives it (--arg).
#[test]
fn test24017_run_bracketless_json() { golden("test24017_run_bracketless_json", "run_bracketless_json") }

// TEST24018: a file that is there, whose name reads as a machine, is the file
// it is: detected as any input is, and not refused as a machine.
#[test]
fn test24018_run_notation_named_file() { golden("test24018_run_notation_named_file", "run_notation_named_file") }

// TEST24019: `--explain` of a machine written without its brackets says so.
#[test]
fn test24019_explain_bracketless() { golden("test24019_explain_bracketless", "explain_bracketless") }

// TEST24020: `graph` of a machine written without its brackets says so, with
// the line written with them.
#[test]
fn test24020_graph_bracketless() { golden("test24020_graph_bracketless", "graph_bracketless") }

// TEST24021: `graph --json` of a machine written without its brackets says so
// as a record.
#[test]
fn test24021_graph_bracketless_json() { golden("test24021_graph_bracketless_json", "graph_bracketless_json") }

// TEST24022: `edit` of a machine written without its brackets is refused, not
// made a new file of that name.
#[test]
fn test24022_edit_bracketless() { golden("test24022_edit_bracketless", "edit_bracketless") }

// TEST24023: stdin piped and no `-` on the line is said so, with the line that reads it.
#[test]
fn test24023_run_stdin_unread() { golden("test24023_run_stdin_unread", "run_stdin_unread") }

// TEST24024: stdin piped and no `-` on the line is said so, with the line that reads it (--json).
#[test]
fn test24024_run_stdin_unread_json() { golden("test24024_run_stdin_unread_json", "run_stdin_unread_json") }

// TEST24025: `--from` beside a file is said to be meant for stdin, with the line that gives the file as stdin.
#[test]
fn test24025_run_from_for_file() { golden("test24025_run_from_for_file", "run_from_for_file") }

// TEST24026: `--from` beside a file is said to be meant for stdin, with the line that gives the file as stdin (--json).
#[test]
fn test24026_run_from_for_file_json() { golden("test24026_run_from_for_file_json", "run_from_for_file_json") }

// TEST24027: `-` twice beside a word that names no file names both: a machine typed without quotes, and stdin given twice.
#[test]
fn test24027_run_unquoted() { golden("test24027_run_unquoted", "run_unquoted") }

// TEST24028: `-` twice beside a word that names no file names both: a machine typed without quotes, and stdin given twice (--json).
#[test]
fn test24028_run_unquoted_json() { golden("test24028_run_unquoted_json", "run_unquoted_json") }

// TEST24029: a machine kept in a file not named .machine, with --input, is said so, with the line that keeps it as one and runs it.
#[test]
fn test24029_run_machine_in_file() { golden("test24029_run_machine_in_file", "run_machine_in_file") }

// TEST24030: a machine kept in a file not named .machine, with --input, is said so, with the line that keeps it as one and runs it (--json).
#[test]
fn test24030_run_machine_in_file_json() { golden("test24030_run_machine_in_file_json", "run_machine_in_file_json") }

// TEST24031: `--explain` of a machine kept in a file not named .machine is said so, with the line that keeps it as one.
#[test]
fn test24031_explain_machine_in_file() { golden("test24031_explain_machine_in_file", "explain_machine_in_file") }

// TEST24032: `--explain` of a machine kept in a file not named .machine is said so, with the line that keeps it as one (--json).
#[test]
fn test24032_explain_machine_in_file_json() { golden("test24032_explain_machine_in_file_json", "explain_machine_in_file_json") }

// TEST24033: a file not there, close to one that is, is said so, with the line naming that one.
#[test]
fn test24033_run_near_file() { golden("test24033_run_near_file", "run_near_file") }

// TEST24034: a file not there, close to one that is, is said so, with the line naming that one (--json).
#[test]
fn test24034_run_near_file_json() { golden("test24034_run_near_file_json", "run_near_file_json") }

// TEST24035: a capability's name by position is said to be one, with its machine of one step.
#[test]
fn test24035_run_cap_by_position() { golden("test24035_run_cap_by_position", "run_cap_by_position") }

// TEST24036: a capability's name by position is said to be one, with its machine of one step (--json).
#[test]
fn test24036_run_cap_by_position_json() { golden("test24036_run_cap_by_position_json", "run_cap_by_position_json") }

// TEST24037: a media type by position is said to be what to make, with the line giving it as --to.
#[test]
fn test24037_run_type_by_position() { golden("test24037_run_type_by_position", "run_type_by_position") }

// TEST24038: a media type by position is said to be what to make, with the line giving it as --to (--json).
#[test]
fn test24038_run_type_by_position_json() { golden("test24038_run_type_by_position_json", "run_type_by_position_json") }

// TEST24039: a path whose ~ the shell did not expand is said so, with the path expanded.
#[test]
fn test24039_run_home() { golden("test24039_run_home", "run_home") }

// TEST24040: a path whose ~ the shell did not expand is said so, with the path expanded (--json).
#[test]
fn test24040_run_home_json() { golden("test24040_run_home_json", "run_home_json") }

// TEST24041: a machine file not there, close to one that is, is said so, with the line naming that one.
#[test]
fn test24041_run_near_machine() { golden("test24041_run_near_machine", "run_near_machine") }

// TEST24042: a machine file not there, close to one that is, is said so, with the line naming that one (--json).
#[test]
fn test24042_run_near_machine_json() { golden("test24042_run_near_machine_json", "run_near_machine_json") }

// TEST24043: `--to` beside a machine is answered with the line without it.
#[test]
fn test24043_run_to_with_machine() { golden("test24043_run_to_with_machine", "run_to_with_machine") }

// TEST24044: `--to` beside a machine is answered with the line without it (--json).
#[test]
fn test24044_run_to_with_machine_json() { golden("test24044_run_to_with_machine_json", "run_to_with_machine_json") }

// TEST24045: `--from` beside a machine is answered with the line without it.
#[test]
fn test24045_run_from_with_machine() { golden("test24045_run_from_with_machine", "run_from_with_machine") }

// TEST24046: `--from` beside a machine is answered with the line without it (--json).
#[test]
fn test24046_run_from_with_machine_json() { golden("test24046_run_from_with_machine_json", "run_from_with_machine_json") }

// TEST24047: `-o` naming a file is answered with the line that writes the result to it.
#[test]
fn test24047_run_output_is_file() { golden("test24047_run_output_is_file", "run_output_is_file") }

// TEST24048: `-o` naming a file is answered with the line that writes the result to it (--json).
#[test]
fn test24048_run_output_is_file_json() { golden("test24048_run_output_is_file_json", "run_output_is_file_json") }

// TEST24865: `-o` with the result's extension, where nothing of that name is, is the file
// the one result is written as.
#[test]
fn test24865_run_output_names_file() { golden("test24865_run_output_names_file", "run_output_names_file") }

// TEST24866: `-o` with the result's extension, where nothing of that name is, is the file
// the one result is written as (--json).
#[test]
fn test24866_run_output_names_file_json() { golden("test24866_run_output_names_file_json", "run_output_names_file_json") }

// TEST24867: `-o` with an extension the result does not have is refused with the line
// that writes the result, and the one that names a folder.
#[test]
fn test24867_run_output_other_extension() { golden("test24867_run_output_other_extension", "run_output_other_extension") }

// TEST24868: `-o` with an extension the result does not have is refused with the line
// that writes the result, and the one that names a folder (--json).
#[test]
fn test24868_run_output_other_extension_json() { golden("test24868_run_output_other_extension_json", "run_output_other_extension_json") }

// TEST24869: `-o` with an extension, on a run of several results, is refused with the
// line that names a folder.
#[test]
fn test24869_run_output_several() { golden("test24869_run_output_several", "run_output_several") }

// TEST24870: `-o` with an extension, on a run of several results, is refused with the
// line that names a folder (--json).
#[test]
fn test24870_run_output_several_json() { golden("test24870_run_output_several_json", "run_output_several_json") }

// TEST24871: `-o` with a slash at its end is a folder, whatever its name.
#[test]
fn test24871_run_output_dotted_folder() { golden("test24871_run_output_dotted_folder", "run_output_dotted_folder") }

// TEST24872: a result whose output is named as its extension does not repeat it.
#[test]
fn test24872_run_output_named_as_type() { golden("test24872_run_output_named_as_type", "run_output_named_as_type") }

// TEST24873: what `-o` leaves on disk: `-o loud.txt` a file that holds the
// result, and nothing else beside it; a refused name nothing; `-o v1.2/`, and a
// folder that is there, a folder that holds it.
#[test]
fn test24873_output_leaves_a_file_or_a_folder() {
    run_child_if_asked();
    let test = "test24873_output_leaves_a_file_or_a_folder";
    let run = |scratch: &Scratch, out: &str| {
        let argv = scratch.argv(&["run", "upper.machine", "in.txt", "-o", out, DEV, CARTRIDGE]);
        let (code, _, stderr, _) = run_on_pipes(scratch.command(test, &argv), None);
        (code, stderr.unwrap_or_default())
    };
    let listed = |scratch: &Scratch| {
        let mut names: Vec<_> = std::fs::read_dir(&scratch.work).unwrap().map(|entry| entry.unwrap().file_name()).collect();
        names.sort();
        names
    };
    let scratch = Scratch::new();
    let before = listed(&scratch);
    let (code, stderr) = run(&scratch, "loud.m4a");
    assert_eq!(code, Some(2), "{stderr}");
    assert_eq!(listed(&scratch), before, "a refused line makes nothing");

    let (code, stderr) = run(&scratch, "loud.txt");
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(std::fs::read_to_string(scratch.work.join("loud.txt")).unwrap(), "HELLO BRAVE WORLD\n");
    assert_eq!(listed(&scratch).len(), before.len() + 1, "the file alone is made");

    std::fs::create_dir(scratch.work.join("kept.txt")).unwrap();
    for folder in ["v1.2/", "kept.txt"] {
        let (code, stderr) = run(&scratch, folder);
        assert_eq!(code, Some(0), "{folder}: {stderr}");
        assert!(scratch.work.join(folder).join("in.loud.txt").is_file(), "{folder} is a folder that holds the result");
    }
}

// TEST24874: `-o` with an extension the result does not have, where a file with the
// right one is already there, offers no line that would be refused in its turn.
#[test]
fn test24874_run_output_other_extension_there() { golden("test24874_run_output_other_extension_there", "run_output_other_extension_there") }

// TEST24875: `-o` naming the run's own input is refused, and no line is offered that
// writes to it: the shell would empty it before it is read.
#[test]
fn test24875_run_output_is_input() { golden("test24875_run_output_is_input", "run_output_is_input") }

// TEST24049: a planning flag beside a machine is answered with the line without it.
#[test]
fn test24049_run_planning_with_machine() { golden("test24049_run_planning_with_machine", "run_planning_with_machine") }

// TEST24050: a planning flag beside a machine is answered with the line without it (--json).
#[test]
fn test24050_run_planning_with_machine_json() { golden("test24050_run_planning_with_machine_json", "run_planning_with_machine_json") }

// TEST24051: `--explain` of inputs alone is answered with their dry run.
#[test]
fn test24051_explain_of_inputs() { golden("test24051_explain_of_inputs", "explain_of_inputs") }

// TEST24052: `--explain` of inputs alone is answered with their dry run (--json).
#[test]
fn test24052_explain_of_inputs_json() { golden("test24052_explain_of_inputs_json", "explain_of_inputs_json") }

// TEST24053: `--width` with a picture that is not text is answered with the line without it.
#[test]
fn test24053_graph_width_text() { golden("test24053_graph_width_text", "graph_width_text") }

// TEST24054: `graph --json` with a format and a width is answered with the line for the
// records and the line for the drawing, which leaves out the width that format refuses.
#[test]
fn test24054_graph_width_text_json() { golden("test24054_graph_width_text_json", "graph_width_text_json") }

// TEST24056: a type a typo away from a media type's name is said so, with the line naming it.
#[test]
fn test24056_run_from_typo() { golden("test24056_run_from_typo", "run_from_typo") }

// TEST24057: a type a typo away from a media type's name is said so, with the line naming it (--json).
#[test]
fn test24057_run_from_typo_json() { golden("test24057_run_from_typo_json", "run_from_typo_json") }

// TEST24058: a type written with an extension's dot is said so, with the line without it.
#[test]
fn test24058_run_from_dotted() { golden("test24058_run_from_dotted", "run_from_dotted") }

// TEST24059: a type written with an extension's dot is said so, with the line without it (--json).
#[test]
fn test24059_run_from_dotted_json() { golden("test24059_run_from_dotted_json", "run_from_dotted_json") }

// TEST24060: a file's name given to --from is said to be one, with the line that reads it as stdin.
#[test]
fn test24060_run_from_file_name() { golden("test24060_run_from_file_name", "run_from_file_name") }

// TEST24061: a file's name given to --from is said to be one, with the line that reads it as stdin (--json).
#[test]
fn test24061_run_from_file_name_json() { golden("test24061_run_from_file_name_json", "run_from_file_name_json") }

// TEST24062: an input name a typo of the machine's is said so, with the line naming it.
#[test]
fn test24062_run_input_typo() { golden("test24062_run_input_typo", "run_input_typo") }

// TEST24063: an input name a typo of the machine's is said so, with the line naming it (--json).
#[test]
fn test24063_run_input_typo_json() { golden("test24063_run_input_typo_json", "run_input_typo_json") }

// TEST24064: an input name the machine of one input does not have is said to mean that one, with the line naming it.
#[test]
fn test24064_run_input_only() { golden("test24064_run_input_only", "run_input_only") }

// TEST24065: an input name the machine of one input does not have is said to mean that one, with the line naming it (--json).
#[test]
fn test24065_run_input_only_json() { golden("test24065_run_input_only_json", "run_input_only_json") }

// TEST24066: caps --in a typo away from a media type's name is said so, with the line naming it.
#[test]
fn test24066_caps_in_typo() { golden("test24066_caps_in_typo", "caps_in_typo") }

// TEST24067: caps --in a typo away from a media type's name is said so, with the line naming it (--json).
#[test]
fn test24067_caps_in_typo_json() { golden("test24067_caps_in_typo_json", "caps_in_typo_json") }

// TEST24068: a machine written without its brackets where a command goes is said so, with the run line that brackets it.
#[test]
fn test24068_bracketless_as_command() { golden("test24068_bracketless_as_command", "bracketless_as_command") }

// TEST24069: a machine written without its brackets where a command goes is said so, with the run line that brackets it (--json).
#[test]
fn test24069_bracketless_as_command_json() { golden("test24069_bracketless_as_command_json", "bracketless_as_command_json") }

// TEST24070: a machine whose arrows are spelled otherwise is answered with the line spelling them ->.
#[test]
fn test24070_run_arrow_misspelled() { golden("test24070_run_arrow_misspelled", "run_arrow_misspelled") }

// TEST24071: a machine whose arrows are spelled otherwise is answered with the line spelling them -> (--json).
#[test]
fn test24071_run_arrow_misspelled_json() { golden("test24071_run_arrow_misspelled_json", "run_arrow_misspelled_json") }

// TEST24072: a file given to --input without a name is said to be one, with how it is given.
#[test]
fn test24072_run_input_file_unnamed() { golden("test24072_run_input_file_unnamed", "run_input_file_unnamed") }

// TEST24073: a file given to --input without a name is said to be one, with how it is given (--json).
#[test]
fn test24073_run_input_file_unnamed_json() { golden("test24073_run_input_file_unnamed_json", "run_input_file_unnamed_json") }

// TEST24075: info of a name a typo away from a capability's is said so, with the line naming it.
#[test]
fn test24075_info_near() { golden("test24075_info_near", "info_near") }

// TEST24076: info of a name a typo away from a capability's is said so, with the line naming it (--json).
#[test]
fn test24076_info_near_json() { golden("test24076_info_near_json", "info_near_json") }

// TEST24077: info of a file is said to be one, with its dry run.
#[test]
fn test24077_info_file() { golden("test24077_info_file", "info_file") }

// TEST24078: info of a file is said to be one, with its dry run (--json).
#[test]
fn test24078_info_file_json() { golden("test24078_info_file_json", "info_file_json") }

// TEST24079: a model spec written without hf: is said so, with the line naming the spec.
#[test]
fn test24079_model_pull_without_hf() { golden("test24079_model_pull_without_hf", "model_pull_without_hf") }

// TEST24080: a model spec written without hf: is said so, with the line naming the spec (--json).
#[test]
fn test24080_model_pull_without_hf_json() { golden("test24080_model_pull_without_hf_json", "model_pull_without_hf_json") }

// TEST24081: a model's page given as a spec is said so, with the line naming the spec it is.
#[test]
fn test24081_model_pull_page() { golden("test24081_model_pull_page", "model_pull_page") }

// TEST24082: a model's page given as a spec is said so, with the line naming the spec it is (--json).
#[test]
fn test24082_model_pull_page_json() { golden("test24082_model_pull_page_json", "model_pull_page_json") }

// TEST24083: an input given nothing while stdin is piped and unread is answered with the line giving it stdin.
#[test]
fn test24083_run_input_unread() { golden("test24083_run_input_unread", "run_input_unread") }

// TEST24084: an input given nothing while stdin is piped and unread is answered with the line giving it stdin (--json).
#[test]
fn test24084_run_input_unread_json() { golden("test24084_run_input_unread_json", "run_input_unread_json") }

// TEST24087: a URL given where a file goes is said to be one: capdag reads
// files, and a page is downloaded first.
#[test]
fn test24087_run_url() { golden("test24087_run_url", "run_url") }

// TEST24088: a URL given where a file goes is said to be one (--json).
#[test]
fn test24088_run_url_json() { golden("test24088_run_url_json", "run_url_json") }

/// A cartridge `capdag dev install` installed from the test cartridge, as a
/// build leaves a project, in `scratch`'s home: its id.
fn dev_installed(test: &str, scratch: &Scratch) -> String {
    let project = scratch.root.join("testcartridge");
    let built = project.join("target/release/testcartridge");
    std::fs::create_dir_all(built.parent().unwrap()).unwrap();
    std::fs::copy(&scratch.cartridge, &built).expect("the test cartridge is copied where a build puts it");
    let install = scratch.argv(&["dev", "install", project.to_str().unwrap()]);
    let (code, _, stderr, _) = run_on_pipes(scratch.command(test, &install), None);
    assert_eq!(code, Some(0), "the test cartridge is dev-installed\n{}", stderr.unwrap_or_default());
    let list = scratch.argv(&["--json", "cartridge", "list"]);
    let (code, stdout, stderr, _) = run_on_pipes(scratch.command(test, &list), None);
    assert_eq!(code, Some(0), "the cartridges are listed\n{}", stderr.unwrap_or_default());
    stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find_map(|record| (record["type"] == "cartridge").then(|| record["id"].as_str().map(str::to_string)).flatten())
        .unwrap_or_else(|| panic!("the dev-installed cartridge is listed\n{stdout}"))
}

/// `capdag cartridge remove` of a typo of the dev-installed cartridge's id,
/// plain or with --json: the hint, said and recorded, is the line removing
/// that cartridge, and it runs.
fn removes_the_near_one(test: &str, json: bool) {
    run_child_if_asked();
    let scratch = Scratch::new();
    let id = dev_installed(test, &scratch);
    let typo: String = id.chars().take(id.chars().count() - 1).collect();
    let mut args = vec!["cartridge", "remove", typo.as_str()];
    if json {
        args.insert(0, "--json");
    }
    let argv = scratch.argv(&args);
    let (code, stdout, stderr, _) = run_on_pipes(scratch.command(test, &argv), None);
    let stderr = stderr.unwrap_or_default();
    assert_eq!(code, Some(2), "a typo of an installed id is refused\n{stderr}");
    let line = if json { format!("capdag --json cartridge remove {id}") } else { format!("capdag cartridge remove {id}") };
    let hint = format!("did you mean {id}: {line}");
    assert!(stderr.contains(&format!("hint: {hint}")), "the hint is the line removing {id}\n{stderr}");
    if json {
        let record: serde_json::Value = serde_json::from_str(stdout.lines().last().unwrap_or_default()).expect("an error record");
        assert_eq!(record["hint"], hint.as_str(), "the record's hint is the line removing {id}\n{stdout}");
    }
    runs_as_printed(test, &scratch, &line, None);
    let list = scratch.argv(&["--json", "cartridge", "list"]);
    let (_, listed, _, _) = run_on_pipes(scratch.command(test, &list), None);
    assert!(!listed.contains(&format!("\"id\":\"{id}\"")), "the line offered removed {id}\n{listed}");
}

// TEST24085: `cartridge remove` of an id a typo away from an installed
// cartridge's is said with the line removing that one, which removes it.
#[test]
fn test24085_cartridge_remove_near() {
    removes_the_near_one("test24085_cartridge_remove_near", false)
}

// TEST24086: `cartridge remove` of an id a typo away from an installed
// cartridge's is said so under --json, the record's hint the line removing it.
#[test]
fn test24086_cartridge_remove_near_json() {
    removes_the_near_one("test24086_cartridge_remove_near_json", true)
}

/// The words of a line as a POSIX shell reads them: bare words, and words in
/// single quotes, `'\\''` putting a quote inside one, as capdag quotes them.
fn shell_words(line: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                let word = word.get_or_insert_with(String::new);
                for q in chars.by_ref() {
                    if q == '\'' {
                        break;
                    }
                    word.push(q);
                }
            }
            '\\' => word.get_or_insert_with(String::new).extend(chars.next()),
            c if c.is_whitespace() => words.extend(word.take()),
            c => word.get_or_insert_with(String::new).push(c),
        }
    }
    words.extend(word);
    words
}

/// The lines a refusal's hint offers to type: each after its label,
/// `<label>: <line>`, several apart by `; or `.
fn offered(stderr: &str) -> Vec<String> {
    let hint = stderr
        .lines()
        .find_map(|line| line.strip_prefix("hint: "))
        .unwrap_or_else(|| panic!("the refusal gives a hint\n{stderr}"));
    hint.split("; or ")
        .map(|part| {
            let at = part.find(": ").unwrap_or_else(|| panic!("each line offered is <label>: <line>: {part}"));
            part[at + 2..].to_string()
        })
        .collect()
}

/// Run `line`, a line a refusal offered, as a person types it next, where the
/// refused command ran: `cp`, then `capdag`, with `< file` and `> file` as a
/// shell reads them. Each part but the last succeeds; what the last came to.
fn type_line(test: &str, scratch: &Scratch, line: &str, stdin: Option<&str>) -> (Option<i32>, String, String) {
    let mut last = None;
    for part in line.split(" && ") {
        if let Some((code, _, stderr)) = &last {
            assert_eq!(*code, Some(0), "each part of `{line}` runs\n{stderr}");
        }
        let mut words = shell_words(part);
        last = Some(match words[0].as_str() {
            "cp" => {
                std::fs::copy(scratch.work.join(&words[1]), scratch.work.join(&words[2]))
                    .unwrap_or_else(|e| panic!("`{part}` copies: {e}"));
                (Some(0), String::new(), String::new())
            }
            "capdag" => {
                let mut input = stdin.map(str::to_string);
                if let Some(at) = words.iter().position(|w| w == "<") {
                    input = Some(std::fs::read_to_string(scratch.work.join(&words[at + 1])).unwrap());
                    words.drain(at..at + 2);
                }
                let mut output = None;
                if let Some(at) = words.iter().position(|w| w == ">") {
                    output = Some(words[at + 1].clone());
                    words.drain(at..at + 2);
                }
                let (code, stdout, stderr, _) = run_on_pipes(scratch.command(test, &words), input.as_deref());
                if let Some(file) = output {
                    std::fs::write(scratch.work.join(file), &stdout).unwrap();
                }
                (code, stdout, stderr.unwrap_or_default())
            }
            other => panic!("a line offered runs capdag or cp, and this one runs {other}: {line}"),
        });
    }
    last.unwrap_or_else(|| panic!("a line offered runs something: {line}"))
}

/// Run `line`, a line a refusal offered. It succeeds.
fn runs_as_printed(test: &str, scratch: &Scratch, line: &str, stdin: Option<&str>) {
    let (code, stdout, stderr) = type_line(test, scratch, line, stdin);
    assert_eq!(code, Some(0), "`{line}` runs as printed\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}");
}

// TEST24055: every line a refusal offers to type runs as printed where the
// refused command ran, and succeeds.
#[test]
fn test24055_every_line_a_refusal_offers_runs() {
    run_child_if_asked();
    for name in OFFERED {
        let case = case(name);
        let scratch = Scratch::new();
        let argv = scratch.argv(case.args);
        let (code, _, stderr, _) = run_on_pipes(scratch.command("test24055_every_line_a_refusal_offers_runs", &argv), case.stdin);
        let stderr = stderr.unwrap_or_default();
        assert!(matches!(code, Some(1) | Some(2)), "{name} is refused\n{stderr}");
        for line in offered(&stderr) {
            runs_as_printed("test24055_every_line_a_refusal_offers_runs", &scratch, &line, case.stdin);
        }
    }
    for name in OFFERED_PAST {
        let case = case(name);
        let scratch = Scratch::new();
        let argv = scratch.argv(case.args);
        let (code, _, stderr, _) = run_on_pipes(scratch.command("test24055_every_line_a_refusal_offers_runs", &argv), case.stdin);
        let stderr = stderr.unwrap_or_default();
        assert_eq!(code, Some(2), "{name} is refused\n{stderr}");
        let refused = stderr.lines().next().unwrap_or_default().to_string();
        for line in offered(&stderr) {
            let (_, _, after) = type_line("test24055_every_line_a_refusal_offers_runs", &scratch, &line, case.stdin);
            assert!(!after.contains(&refused), "`{line}` gets past `{refused}`\n{after}");
        }
    }
}

// TEST22269: `run <file>` on a terminal asks what to make and which machine, then runs it.
#[test]
fn test22269_run_planned_inline() { golden("test22269_run_planned_inline", "run_planned_inline") }

// TEST22270: `cartridge list` with none installed says so.
#[test]
fn test22270_cartridge_list() { golden("test22270_cartridge_list", "cartridge_list") }

// TEST22271: `cartridge list --json` gives the cartridges as records.
#[test]
fn test22271_cartridge_list_json() { golden("test22271_cartridge_list_json", "cartridge_list_json") }

// TEST22272: `cartridge install` offline says what it cannot fetch.
#[test]
fn test22272_cartridge_install_offline() { golden("test22272_cartridge_install_offline", "cartridge_install_offline") }

// TEST22273: `model list` with no model cartridge says what is missing.
#[test]
fn test22273_model_list() { golden("test22273_model_list", "model_list") }

// TEST22274: `cache clear` says which cache it cleared.
#[test]
fn test22274_cache_clear() { golden("test22274_cache_clear", "cache_clear") }

// TEST22275: `cache clear --json` gives the cache's record.
#[test]
fn test22275_cache_clear_json() { golden("test22275_cache_clear_json", "cache_clear_json") }

// TEST22276: `cache refresh` offline is refused.
#[test]
fn test22276_cache_refresh_offline() { golden("test22276_cache_refresh_offline", "cache_refresh_offline") }

// TEST22277: `dev new` scaffolds a cartridge project and says what to do next.
#[test]
fn test22277_dev_new() { golden("test22277_dev_new", "dev_new") }

// TEST22278: `self update` offline is refused.
#[test]
fn test22278_self_update_offline() { golden("test22278_self_update_offline", "self_update_offline") }

// TEST22279: a failure its step's policy tolerates completes the run, and the run says so.
#[test]
fn test22279_run_machine_tolerated() { golden("test22279_run_machine_tolerated", "run_machine_tolerated") }

// TEST22281: `run` of a map writes a result for each item and says the run's summary.
#[test]
fn test22281_run_machine_map() { golden("test22281_run_machine_map", "run_machine_map") }

// TEST8109: a run's summary counts every step of its machine: a machine of
// three caps, two of them in the map over the first one's items, says
// `3 steps`, not one for the map and one for the step outside it.
#[test]
fn test8109_run_machine_map_two_steps() { golden("test8109_run_machine_map_two_steps", "run_machine_map_two_steps") }

// TEST22282: an item of a map that refuses its input fails the run, named by the
// step, and cancels the map's other items still running: all three were
// started, only the refused one ended, and nothing of the map is written.
#[test]
fn test22282_run_machine_map_refused() { golden("test22282_run_machine_map_refused", "run_machine_map_refused") }

// TEST23437: under `--map-policy drop` an item of a map that refuses its input
// is dropped, said with the item and the step's words, and the others are
// written: the run completes tolerated, exit 3.
#[test]
fn test23437_run_machine_map_dropped() { golden("test23437_run_machine_map_dropped", "run_machine_map_dropped") }

// TEST22292: `--explain` beside inputs is refused, saying a dry run shows how they bind.
#[test]
fn test22292_explain_with_inputs() { golden("test22292_explain_with_inputs", "explain_with_inputs") }

// TEST22293: a dry run at a terminal asks what the run would ask, in the same pickers, and then prints the machine it settled on.
#[test]
fn test22293_dry_run_inline() { golden("test22293_dry_run_inline", "dry_run_inline") }

// TEST22283: an item of a map whose failure its step's policy tolerates is left out, and the run completes tolerated.
#[test]
fn test22283_run_machine_map_tolerated() { golden("test22283_run_machine_map_tolerated", "run_machine_map_tolerated") }

// TEST22294: a warning the cartridge's handler logs with tracing reaches the
// command as a LOG frame of its request, and is said on stderr, named by the
// step.
#[test]
fn test22294_run_cartridge_warning() { golden("test22294_run_cartridge_warning", "run_cartridge_warning") }

// TEST22295: with progress as lines, a cartridge's warning is said between them.
#[test]
fn test22295_run_cartridge_warning_plain() { golden("test22295_run_cartridge_warning_plain", "run_cartridge_warning_plain") }

// TEST22296: under --json a cartridge's warning is the run's log record on
// stdout, and nothing is said on stderr.
#[test]
fn test22296_run_cartridge_warning_json() { golden("test22296_run_cartridge_warning_json", "run_cartridge_warning_json") }

// TEST22297: -q says nothing a cartridge logs, an error included: the
// cartridge, started at error, sends it, and the command does not say it.
#[test]
fn test22297_run_cartridge_warning_quiet() { golden("test22297_run_cartridge_warning_quiet", "run_cartridge_warning_quiet") }

// TEST22298: in the live view a cartridge's warning is printed above the
// block, as an ordinary line of the scrollback.
#[test]
fn test22298_run_cartridge_warning_inline() { golden("test22298_run_cartridge_warning_inline", "run_cartridge_warning_inline") }

// TEST22299: what a cartridge logs at info is said at -v and not without it;
// its warning is said either way.
#[test]
fn test22299_cartridge_info_at_verbose() {
    run_child_if_asked();
    let warning = "warning: shout: the shout is loud";
    let note = "info: shout: shouting now";
    let plain = record(case("run_cartridge_warning"), "test22299_cartridge_info_at_verbose");
    assert!(plain.contains(warning), "the warning is said by default:\n{plain}");
    assert!(!plain.contains(note), "info is not said by default:\n{plain}");
    let verbose = record(&VERBOSE_WARNING, "test22299_cartridge_info_at_verbose");
    assert!(verbose.contains(warning), "the warning is said at -v:\n{verbose}");
    assert!(verbose.contains(note), "info is said at -v:\n{verbose}");
    // The error -q is silent about (TEST22297) is one the cartridge sends: it
    // is said without -q.
    let fault = record(&FAULT, "test22299_cartridge_info_at_verbose");
    assert!(fault.contains("error: shout: the shout went wrong"), "an error LOG is said by default:\n{fault}");
}

/// `faults.machine` without -q: read for the cartridge's error, kept as no
/// record.
static FAULT: Case = Case::pipes("run_cartridge_fault", &["run", "faults.machine", "in.txt", DEV, CARTRIDGE]);

/// `run_cartridge_warning` at -v: its record holds the library's own info,
/// which differs from run to run, so it is read for the cartridge's lines and
/// kept as no record.
static VERBOSE_WARNING: Case = Case::pipes("run_cartridge_warning_verbose", &["-v", "run", "warns.machine", "in.txt", DEV, CARTRIDGE]);

// TEST24006: a step whose model download failed is said as that, with what
// the download said, and the next step is to check the connection: a
// failure the cap it asked gave is the step's failure, its code kept.
#[test]
fn test24006_run_failed_model_download() { golden("test24006_run_failed_model_download", "run_failed_model_download") }

// TEST24007: a step that needs a cap no cartridge provides says so, naming
// the cap, and the next step is to see what the step needs.
#[test]
fn test24007_run_failed_cartridge_missing() { golden("test24007_run_failed_cartridge_missing", "run_failed_cartridge_missing") }

// TEST24008: offline, a step that needs a cartridge this machine knows of no
// provider for says it cannot be run offline, and why: no manifest of the
// registry the engine is bound to is kept here, and the registry was not
// asked; the next step is to drop --offline.
#[test]
fn test24008_run_failed_offline() { golden("test24008_run_failed_offline", "run_failed_offline") }

// TEST24009: a handler's failure nobody classified is the cartridge's, said
// in its own words, and only it asks to be reported.
#[test]
fn test24009_run_failed_handler() { golden("test24009_run_failed_handler", "run_failed_handler") }

// TEST24010: under --json the failure record carries the code and the
// message the cap that failed gave, and the problem the person is told.
#[test]
fn test24010_run_failed_model_download_json() {
    golden("test24010_run_failed_model_download_json", "run_failed_model_download_json")
}

// TEST24011: every failure a run's step ends with is said in one form: an
// `error:` line naming the step, at most two lines of context, and a `hint:`
// line with the next step, which asks to report it only for a failure that
// is ours. Held for a model download that failed, a cartridge missing, a
// handler's failure, input refused and an offline run.
#[test]
fn test24011_a_failure_is_one_sentence_its_cause_and_the_next_step() {
    run_child_if_asked();
    for (name, step, ours) in [
        ("run_failed_model_download", "ask", false),
        ("run_failed_cartridge_missing", "ask", false),
        ("run_failed_handler", "fail", true),
        ("run_machine_refused", "shout", false),
        ("run_failed_offline", "ask", false),
    ] {
        let got = record(case(name), "test24011_a_failure_is_one_sentence_its_cause_and_the_next_step");
        let said: Vec<&str> = got
            .split("--- stderr ---\n")
            .nth(1)
            .unwrap_or_else(|| panic!("{name} says nothing on stderr:\n{got}"))
            .lines()
            .skip_while(|line| !line.starts_with("error: "))
            .collect();
        let (error, rest) = said.split_first().unwrap_or_else(|| panic!("{name} says no error:\n{got}"));
        assert!(error.starts_with(&format!("error: {step} ")), "{name}: the error names the step {step}: {error}");
        let (hint, context) = rest.split_last().unwrap_or_else(|| panic!("{name} gives no next step:\n{got}"));
        assert!(hint.starts_with("hint: "), "{name}: the last line is the next step:\n{got}");
        assert!(
            !context.is_empty() && context.len() <= 2,
            "{name}: one or two lines of context, not {}:\n{got}",
            context.len()
        );
        assert!(context.iter().all(|line| line.starts_with("  ")), "{name}: the context is indented:\n{got}");
        assert_eq!(hint.contains("report it"), ours, "{name}: only a failure that is ours asks to be reported: {hint}");
        for chain in ["Remote error", "Handler error", "Op execution failed", "asking cap:"] {
            assert!(!got.contains(chain), "{name}: no chain is said without -v ({chain}):\n{got}");
        }
    }
}

// TEST24012: what a step was doing when the cap it asked failed — the chain
// down to that cap's failure — is said at -v, as the step's info, and not
// without it.
#[test]
fn test24012_the_chain_is_said_at_verbose_only() {
    run_child_if_asked();
    let chain = "info: ask: asking cap:";
    let cause = "Remote error [MODEL_DOWNLOAD_FAILED]: the connection was reset after 1.0 of 2.5 GB";
    let plain = record(case("run_failed_model_download"), "test24012_the_chain_is_said_at_verbose_only");
    assert!(!plain.contains(chain) && !plain.contains(cause), "no chain without -v:\n{plain}");
    let verbose = record(&VERBOSE_DOWNLOAD, "test24012_the_chain_is_said_at_verbose_only");
    let line = verbose
        .lines()
        .find(|line| line.starts_with(chain))
        .unwrap_or_else(|| panic!("the chain is said at -v:\n{verbose}"));
    assert!(line.contains("test-dag-fail") && line.ends_with(cause), "the chain reaches the failure: {line}");
    assert!(verbose.contains("error: ask could not download its model"), "the error is said the same:\n{verbose}");
}

/// `run_failed_model_download` at -v: read for the chain, kept as no record.
static VERBOSE_DOWNLOAD: Case =
    Case::pipes("run_failed_model_download_verbose", &["-v", "run", "download-fails.machine", "in.txt", DEV, CARTRIDGE]);

// TEST24015: a world's failures are the engine's. Every journey of the `dag`
// world — the test cartridge's caps failing — is played on the real engine
// too, running the test cartridge against the world's own fabric snapshot,
// in each mode it declares on pipes, and comes to what it says there: the
// same exit, the same error, context and next step. A world whose failure
// text drifted from the engine's fails here.
#[test]
fn test24015_the_dag_worlds_journeys_come_to_the_same_on_the_engine() {
    run_child_if_asked();
    use capdag_tuikit::scenario::journey::Mode as JourneyMode;
    use capdag_tuikit::scenario::play::{unmet, Played};
    let scenarios = capdag_tuikit::scenario::world::Scenarios::bundled();
    let world = scenarios.world("dag").expect("the dag world");
    let journeys: Vec<_> = scenarios
        .journeys()
        .expect("the journeys are listed")
        .into_iter()
        .map(|id| (id.clone(), scenarios.journey(&id).expect("every journey is valid")))
        .filter(|(_, journey)| journey.world == "dag")
        .collect();
    assert!(journeys.len() >= 2, "the dag world has its journeys");
    let cartridge = support::testcartridge_bin(TAG);
    let mut failures = Vec::new();
    for (id, journey) in journeys {
        for (mode, leg) in &journey.modes {
            assert!(
                matches!(mode, JourneyMode::Plain | JourneyMode::Json),
                "{id}: a journey played on the engine is played on pipes, not in {} mode",
                mode.name()
            );
            let scratch = tempfile::TempDir::new().expect("a scratch directory");
            let root = std::fs::canonicalize(scratch.path()).expect("the scratch directory's real path");
            let (work, home) = (root.join("work"), root.join("home"));
            std::fs::create_dir_all(&work).unwrap();
            std::fs::create_dir_all(&home).unwrap();
            world.write_files(&work).expect("the world's files are written");
            let mut argv = vec!["capdag".to_string()];
            if *mode == JourneyMode::Json {
                argv.push("--json".to_string());
            }
            argv.extend(journey.args.iter().cloned());
            argv.extend([DEV.to_string(), cartridge.display().to_string()]);
            let mut command = Command::new(std::env::current_exe().expect("this test's own executable"));
            command
                .args(["test24015_the_dag_worlds_journeys_come_to_the_same_on_the_engine", "--exact", "--nocapture", "--test-threads", "1"])
                .current_dir(&work)
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap_or_default())
                .env("HOME", &home)
                .env("TMPDIR", &root)
                .env("LANG", "C.UTF-8")
                .env("LC_ALL", "C.UTF-8")
                .env("CI", "1")
                .env("HTTPS_PROXY", "http://127.0.0.1:9")
                .env("HTTP_PROXY", "http://127.0.0.1:9")
                .env(CHILD_ARGV, serde_json::to_string(&argv).unwrap())
                .env(CHILD_CARTRIDGE, &cartridge)
                .env(CHILD_WORLD, "dag");
            let (code, stdout, stderr, _) = run_on_pipes(command, None);
            let played = Played { code, stdout, shown: stderr.unwrap_or_default() };
            let unmet = unmet(&leg.expect, &played, &work);
            if !unmet.is_empty() {
                failures.push(format!(
                    "{id} in {} mode, on the engine: {}\n--- stdout ---\n{}\n--- shown ---\n{}",
                    mode.name(),
                    unmet.join("; "),
                    played.stdout,
                    played.shown
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

// TEST22307: `graph --json` prints the machine as records: the `machine`
// record `run --explain` gives, then each node (its name in the machine, its
// media), each step (its cap, its arguments and what feeds each, its outputs)
// and each edge between them.
#[test]
fn test22307_graph_json() { golden("test22307_graph_json", "graph_json") }

// TEST22308: `graph --json` with a drawing's format is refused, exit 2, as an
// `error` record: --json prints records, not a drawing.
#[test]
fn test22308_graph_json_format() { golden("test22308_graph_json_format", "graph_json_format") }

// TEST22309: `graph --json` with a text picture's width is refused, exit 2,
// and the drawing offered keeps the width.
#[test]
fn test22309_graph_json_width() { golden("test22309_graph_json_width", "graph_json_width") }

// TEST22302: `view --json` with nothing to draw on prints the machine as
// `graph --json` does: a constant a step's argument is given is its value.
#[test]
fn test22302_view_json() { golden("test22302_view_json", "view_json") }

// TEST22303: a flag the parser does not know, under --json given after it,
// is one `error` record on stdout, clap's text on stderr, exit 2.
#[test]
fn test22303_unknown_flag_json() { golden("test22303_unknown_flag_json", "unknown_flag_json") }

// TEST22304: a group's command the parser does not know, under --json, is
// one `error` record on stdout naming it, with the group's usage, exit 2.
#[test]
fn test22304_unknown_subcommand_json() { golden("test22304_unknown_subcommand_json", "unknown_subcommand_json") }

/// What stdout holds for a line run under `--json`.
#[derive(Debug, Clone, Copy)]
enum Holds {
    /// Records, among them one of each of these types, and exit 0.
    Records(&'static [&'static str]),
    /// One `error` record, which says the exit status the process ends with.
    Error,
    /// Help, which is text.
    Help,
}

/// A line run under `--json`, for the command it runs: the command's words as
/// `capdag --help` and its groups' help list them, the line after `capdag`,
/// and what stdout holds.
struct JsonLine {
    command: &'static [&'static str],
    args: &'static [&'static str],
    holds: Holds,
}

const fn json_line(command: &'static [&'static str], args: &'static [&'static str], holds: Holds) -> JsonLine {
    JsonLine { command, args, holds }
}

/// Every command, run under `--json`: what it answers, and a line it refuses.
static JSON_LINES: &[JsonLine] = &[
    json_line(&["caps"], &["--json", "caps"], Holds::Records(&["cap"])),
    json_line(&["caps"], &["--json", "caps", "--in", "nosuchtype"], Holds::Error),
    json_line(&["info"], &["--json", "info", "shout", "txt"], Holds::Records(&["cap", "media"])),
    json_line(&["info"], &["--json", "info", "nosuch"], Holds::Error),
    json_line(&["run"], &["--json", "run", "upper.machine", "in.txt", DEV, CARTRIDGE], Holds::Records(&["step", "run_finished", "finished"])),
    json_line(&["run"], &["--json", "run", "in.txt", "--dry-run"], Holds::Records(&["input", "target"])),
    json_line(&["run"], &["--json", "run", "loud.machine", "--explain"], Holds::Records(&["machine"])),
    json_line(&["run"], &["--json", "run", "absent.machine", "in.txt"], Holds::Error),
    json_line(&["graph"], &["--json", "graph", "loud.machine"], Holds::Records(&["machine", "node", "step", "edge"])),
    json_line(&["graph"], &["--json", "graph", "loud.machine", "--width", "60"], Holds::Error),
    json_line(&["view"], &["--json", "view", "loud.machine"], Holds::Records(&["machine", "node", "step", "edge"])),
    json_line(&["view"], &["--json", "view", "loud.machine", "in.txt"], Holds::Error),
    json_line(&["edit"], &["--json", "edit", "loud.machine"], Holds::Error),
    // The test fabric bundles no cartridge, and no model and no cache can be
    // read from it: each says so as an error record.
    json_line(&["cartridge", "list"], &["--json", "cartridge", "list"], Holds::Records(&[])),
    json_line(&["cartridge", "install"], &["--json", "--offline", "cartridge", "install", "nosuch"], Holds::Error),
    json_line(&["cartridge", "remove"], &["--json", "cartridge", "remove", "nosuch"], Holds::Error),
    json_line(&["model", "list"], &["--json", "--offline", "model", "list"], Holds::Error),
    json_line(&["model", "search"], &["--json", "--offline", "model", "search", "llama"], Holds::Error),
    json_line(&["model", "pull"], &["--json", "model", "pull", "not-a-spec"], Holds::Error),
    json_line(&["model", "remove"], &["--json", "model", "remove", "not-a-spec"], Holds::Error),
    json_line(&["cache", "refresh"], &["--json", "--offline", "cache", "refresh"], Holds::Error),
    json_line(&["cache", "clear"], &["--json", "cache", "clear"], Holds::Error),
    json_line(&["setting", "list"], &["--json", "setting", "list"], Holds::Records(&["setting"])),
    json_line(&["setting", "set"], &["--json", "setting", "set", "prefix", "Note: "], Holds::Records(&["setting"])),
    json_line(&["setting", "set"], &["--json", "setting", "set", "nosuch", "value"], Holds::Error),
    json_line(&["setting", "unset"], &["--json", "setting", "unset", "prefix"], Holds::Records(&["setting"])),
    json_line(&["setting", "unset"], &["--json", "setting", "unset", "nosuch"], Holds::Error),
    json_line(&["dev", "new"], &["--json", "dev", "new", "made-cartridge", "--lang", "python"], Holds::Records(&["project"])),
    json_line(&["dev", "install"], &["--json", "dev", "install", "absent"], Holds::Error),
    json_line(&["dev", "hash-dir"], &["--json", "dev", "hash-dir", "."], Holds::Records(&["hash"])),
    json_line(&["dev", "hash-dir"], &["--json", "dev", "hash-dir", "absent"], Holds::Error),
    json_line(&["dev", "bundle-manifest"], &["--json", "dev", "bundle-manifest", "--root", "absent", "--environment", "dev"], Holds::Error),
    json_line(&["dev", "bundle-rehash"], &["--json", "dev", "bundle-rehash", "--root", "absent", "--environment", "dev"], Holds::Error),
    json_line(&["self", "update"], &["--json", "--offline", "self", "update"], Holds::Error),
    json_line(&["help"], &["--json", "help", "run"], Holds::Help),
    json_line(&["help"], &["--json", "help", "rnu"], Holds::Error),
    // A word that is no command, and --json among the words after it.
    json_line(&[], &["--json", "cpas"], Holds::Error),
    json_line(&[], &["cpas", "--json"], Holds::Error),
    // Lines the argument parser cannot read: a group's unknown command, an
    // unknown flag, a flag's missing value, a value outside its list, a
    // missing argument, and flags that conflict.
    json_line(&[], &["--json", "self", "version"], Holds::Error),
    json_line(&[], &["--json", "caps", "--nope"], Holds::Error),
    json_line(&[], &["caps", "--nope", "--json"], Holds::Error),
    json_line(&[], &["--json", "graph", "loud.machine", "--format"], Holds::Error),
    json_line(&[], &["--json", "graph", "loud.machine", "--format", "png"], Holds::Error),
    json_line(&[], &["--json", "--color", "sometimes", "caps"], Holds::Error),
    json_line(&[], &["--json", "graph"], Holds::Error),
    json_line(&[], &["--json", "-v", "-q", "caps"], Holds::Error),
    // Help asked for is text.
    json_line(&[], &["--json", "--help"], Holds::Help),
    json_line(&[], &["--json", "run", "--help"], Holds::Help),
];

/// Every command the CLI has, by its words: each command `capdag --help`
/// lists, and each command of a group.
fn every_command() -> Vec<Vec<String>> {
    fn walk(command: &clap::Command, path: &[String], out: &mut Vec<Vec<String>>) {
        for sub in command.get_subcommands() {
            let mut here = path.to_vec();
            here.push(sub.get_name().to_string());
            if sub.has_subcommands() {
                walk(sub, &here, out);
            } else {
                out.push(here);
            }
        }
    }
    let mut cli = <capdag_tuikit::cli::Cli as clap::CommandFactory>::command();
    cli.build();
    let mut out = Vec::new();
    walk(&cli, &[], &mut out);
    out
}

/// What is wrong with what a line under `--json` did, if anything.
fn json_line_faults(line: &JsonLine, code: Option<i32>, stdout: &str) -> Vec<String> {
    let mut faults = Vec::new();
    if let Holds::Help = line.holds {
        if code != Some(0) {
            faults.push(format!("help ends with exit {code:?}, not 0"));
        }
        if !stdout.contains("Usage:") {
            faults.push("help is not on stdout".to_string());
        }
        return faults;
    }
    let mut records = Vec::new();
    for text in stdout.lines() {
        match serde_json::from_str::<serde_json::Value>(text) {
            Ok(record) if record.get("type").and_then(serde_json::Value::as_str).is_some() => records.push(record),
            _ => faults.push(format!("stdout holds a line that is no JSON record with a type: {text}")),
        }
    }
    let errors: Vec<&serde_json::Value> = records.iter().filter(|r| r["type"] == "error").collect();
    match line.holds {
        Holds::Records(types) => {
            if code != Some(0) {
                faults.push(format!("ends with exit {code:?}, not 0"));
            }
            if !errors.is_empty() {
                faults.push(format!("says errors: {errors:?}"));
            }
            for wanted in types {
                if !records.iter().any(|r| r["type"] == *wanted) {
                    faults.push(format!("has no `{wanted}` record"));
                }
            }
        }
        Holds::Error => match errors.as_slice() {
            [error] => {
                let shape = error["problem"].as_str().is_some_and(|p| !p.is_empty())
                    && error["context"].is_array()
                    && (error["hint"].is_null() || error["hint"].is_string())
                    && error["exit"].is_i64();
                if !shape {
                    faults.push(format!("its error record is not problem, context, hint and exit: {error}"));
                }
                if code.is_none_or(|code| code == 0 || error["exit"] != code) {
                    faults.push(format!("ends with exit {code:?}, and its error record says {}", error["exit"]));
                }
                if records.last() != Some(*error) {
                    faults.push("its error record is not its last".to_string());
                }
            }
            _ => faults.push(format!("says {} error records, not one", errors.len())),
        },
        Holds::Help => unreachable!("help is checked above"),
    }
    faults
}

// TEST22305: every command — each `capdag --help` lists and each of a group —
// under --json writes nothing on stdout but JSON Lines, a record with a type
// per line: what it answers is records, and what it refuses is one `error`
// record (problem, context, hint, exit) saying the exit status it ends with.
// So is a line the argument parser cannot read: a group's unknown command, an
// unknown flag before or after --json, a flag's missing value or one outside
// its list, a missing argument, flags that conflict. Help asked for is text.
#[test]
fn test22305_every_command_under_json_writes_json_lines() {
    run_child_if_asked();
    let commands = every_command();
    for command in &commands {
        assert!(
            JSON_LINES.iter().any(|line| line.command == command.as_slice()),
            "capdag {} is run under --json by no line of this test",
            command.join(" ")
        );
    }
    let mut failures = Vec::new();
    for line in JSON_LINES {
        assert!(
            line.command.is_empty() || commands.iter().any(|command| command.as_slice() == line.command),
            "{:?} is no command of the CLI",
            line.command
        );
        let case = Case::pipes("json", line.args);
        let done = execute(&case, "test22305_every_command_under_json_writes_json_lines");
        let faults = json_line_faults(line, done.code, &done.stdout);
        if !faults.is_empty() {
            failures.push(format!(
                "$ {}: {}\n--- stdout ---\n{}--- stderr ---\n{}",
                shown(&done.argv),
                faults.join("; "),
                done.stdout,
                done.stderr.unwrap_or_default()
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}
