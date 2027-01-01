//! `capdag dev new | install`: making a cartridge, and running it before it is
//! published. `hash-dir`, `bundle-manifest` and `bundle-rehash` are the build's
//! own tools, hidden from the help.

use std::path::PathBuf;
use capdag::FabricRegistry;

use super::ctx::{self, Ctx};
use super::error::{unreadable, unwritable, CliError, CliResult, Exit};
use super::formal as f;
use super::term::{emit_record, outln};

#[derive(Debug, clap::Subcommand)]
pub enum Command {
    /// Start a cartridge project in any language capdag scaffolds
    #[command(after_help = "Examples:\n  \
        capdag dev new sentiment --lang python     a Python project in ./sentiment\n  \
        capdag dev new carts/sentiment --lang rust")]
    New {
        /// Where to make it; its last part is the cartridge's name
        #[arg(value_name = "PATH")]
        path: PathBuf,
        /// The language to write it in
        ///
        /// Required, with no default: a default would make one command mean
        /// different projects as the languages grow. Optional to the parser
        /// so that a line without it is told which languages there are.
        #[arg(long, value_name = "LANGUAGE", value_parser = languages())]
        lang: Option<String>,
    },
    /// Install a cartridge project for local runs, under the `dev` slot
    #[command(after_help = "Examples:\n  \
        capdag dev install                 the project in the working directory\n  \
        capdag dev install ./sentiment\n\n\
        Run it again after each build: it replaces what it installed.")]
    Install {
        /// The project's directory
        #[arg(value_name = "DIR", default_value = ".")]
        dir: PathBuf,
    },
    /// The content hash of a cartridge version directory (the build uses it)
    #[command(hide = true, after_help = "Examples:\n  capdag dev hash-dir <version-dir>")]
    HashDir {
        #[arg(value_name = "DIR")]
        dir: PathBuf,
    },
    /// Record the manifest a build ships beside its bundled cartridges, before
    /// they are signed for their platform
    #[command(hide = true, after_help = "Examples:\n  capdag dev bundle-manifest --root <dir> --environment <env>")]
    BundleManifest {
        #[arg(long, value_name = "DIR")]
        root: PathBuf,
        #[arg(long, value_name = "ENV")]
        environment: String,
    },
    /// Hash the recorded manifest's cartridges again, after a step rewrote them
    #[command(hide = true, after_help = "Examples:\n  capdag dev bundle-rehash --root <dir> --environment <env>")]
    BundleRehash {
        #[arg(long, value_name = "DIR")]
        root: PathBuf,
        #[arg(long, value_name = "ENV")]
        environment: String,
    },
}

/// The languages a project can be started in, from the vendored stubs.
fn languages() -> clap::builder::PossibleValuesParser {
    clap::builder::PossibleValuesParser::new(capdag::dev::stub_languages().iter().map(|l| l.id))
}

/// The command as the model knows it, before its own facts are known.
pub fn placeholder(command: &Command) -> f::Command {
    match command {
        Command::New { .. } => f::Command::DevNew { nameable: true },
        Command::Install { .. } => f::Command::DevInstall,
        Command::HashDir { .. } => f::Command::DevHashDir { dir_there: true },
        Command::BundleManifest { .. } => f::Command::DevBundleManifest { root_there: true },
        Command::BundleRehash { .. } => f::Command::DevBundleRehash { root_there: true },
    }
}

/// What the model decides of a `dev` command with its facts.
fn decided(ctx: &Ctx, command: &Command) -> CliResult<()> {
    let modelled = match command {
        Command::New { path, .. } => f::Command::DevNew { nameable: path.file_name().is_some() },
        Command::Install { .. } => f::Command::DevInstall,
        Command::HashDir { dir } => f::Command::DevHashDir { dir_there: dir.is_dir() },
        Command::BundleManifest { root, .. } => f::Command::DevBundleManifest { root_there: root.is_dir() },
        Command::BundleRehash { root, .. } => f::Command::DevBundleRehash { root_there: root.is_dir() },
    };
    let verdict = ctx.decide(modelled, false);
    let subject = match command {
        Command::New { path, .. } => path.display().to_string(),
        Command::Install { dir } | Command::HashDir { dir } => dir.display().to_string(),
        Command::BundleManifest { root, .. } | Command::BundleRehash { root, .. } => format!("--root {}", root.display()),
    };
    match &verdict {
        f::CliVerdict::Refused { r } => {
            let error = CliError::usage(format!("{subject}: {}", f::says(r))).hint(super::say::next_step(&ctx.argv, r));
            Err(super::say::with_exit(error, &verdict))
        }
        other => match super::ends(ctx, other) {
            Some(error) => Err(error),
            None => Ok(()),
        },
    }
}

pub async fn dev(ctx: &Ctx, command: Command) -> CliResult<Exit> {
    decided(ctx, &command)?;
    match command {
        Command::New { path, lang } => new(ctx, &path, lang.as_deref()),
        Command::Install { dir } => install(ctx, &dir).await,
        Command::HashDir { dir } => {
            let hash = capdag::hash_cartridge_directory(&dir).map_err(|e| {
                unreadable(format!("{} could not be hashed", dir.display()), &dir, &e)
            })?;
            if ctx.term.json {
                emit_record(&serde_json::json!({ "type": "hash", "dir": dir.display().to_string(), "hash": hash }));
            } else {
                outln!("{hash}");
            }
            Ok(Exit::Ok)
        }
        Command::BundleManifest { root, environment } => bundle_manifest(ctx, &root, &environment).await,
        Command::BundleRehash { root, environment } => bundle_rehash(ctx, &root, &environment),
    }
}

fn new(ctx: &Ctx, path: &std::path::Path, lang: Option<&str>) -> CliResult<Exit> {
    let Some(lang) = lang else {
        let ids: Vec<&str> = capdag::dev::stub_languages().iter().map(|l| l.id).collect();
        return Err(CliError::usage(format!(
            "dev new needs the language to write {} in: --lang <LANGUAGE> [possible values: {}]",
            path.display(),
            ids.join(", ")
        ))
        .hint(super::offer(ctx, &["dev", "new", &path.display().to_string(), "--lang", ids[0]])));
    };
    let language = capdag::dev::stub_language(lang).expect("clap admits only the languages the stubs declare");
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .expect("the model refuses a path with no last part to name the directory after");
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let project = capdag::dev::scaffold_cartridge(&name, language, &parent)
        .map_err(|e| dev_failure(format!("the project {} could not be made", path.display()), e))?;
    if ctx.term.json {
        emit_record(&serde_json::json!({ "type": "project", "dir": project.display().to_string(), "language": language.id }));
        return Ok(Exit::Ok);
    }
    eprintln!("Made the {} cartridge '{name}' at {}", language.display, project.display());
    eprintln!("Next:");
    eprintln!("  cd {}", project.display());
    for step in capdag::dev::stub_setup(language).iter().chain(language.build) {
        eprintln!("  {}", step.replace(capdag::dev::stubs_generated::STUB_PLACEHOLDER, &name));
    }
    eprintln!("  capdag dev install");
    eprintln!("  echo \"I love this\" | capdag run '[in -> {name} -> out]' -");
    outln!("{}", project.display());
    Ok(Exit::Ok)
}

async fn install(ctx: &Ctx, dir: &std::path::Path) -> CliResult<Exit> {
    let entry = ctx.host.dev_project_entry(dir).map_err(|e| {
        ctx::host_failure(format!("{} is not a cartridge project that is built", dir.display()), e, BUILD_FIRST)
    })?;
    let interpreter = ctx
        .host
        .dev_project_interpreter(dir, &entry)
        .map_err(|e| ctx::host_failure("the cartridge's interpreter could not be found", e, BUILD_FIRST))?;
    let manifest = ctx
        .host
        .dev_entry_manifest(&entry, interpreter.as_deref())
        .map_err(|e| ctx::host_failure("the cartridge's manifest could not be read", e, BUILD_FIRST))?;
    // A dev cartridge may declare caps the fabric does not know, but none of
    // its aliases may mean another cap upstream, and the types its caps name
    // are the fabric's: each must be published there before it is installed.
    let registry = ctx.registry().await?;
    for group in &manifest.cap_groups {
        for cap in &group.caps {
            capdag::dev::check_no_fabric_conflict(&registry, cap)
                .await
                .map_err(|e| dev_failure("the cartridge's caps conflict with the fabric", e))?;
        }
    }
    check_dev_media_published(&registry, manifest.cap_groups.iter().flat_map(|group| group.caps.iter()))?;
    let version_dir = ctx
        .host
        .install_dev_cartridge(dir, &manifest)
        .map_err(|e| ctx::host_failure("the cartridge could not be installed", e, BUILD_FIRST))?;
    let runnable = manifest
        .cap_groups
        .iter()
        .flat_map(|g| g.caps.iter())
        .filter(|c| !c.get_aliases().iter().any(|a| a == "identity"))
        .find_map(|c| c.get_aliases().first().cloned().map(|alias| (alias, c.clone())));
    if ctx.term.json {
        emit_record(&serde_json::json!({
            "type": "cartridge", "id": manifest.name, "version": manifest.version, "state": "dev",
            "dir": version_dir.display().to_string(),
        }));
        return Ok(Exit::Ok);
    }
    eprintln!("Installed the dev cartridge '{}' {} at {}", manifest.name, manifest.version, version_dir.display());
    if let Some((alias, cap)) = runnable {
        let machine = capdag::orchestrator::one_step_machine(&cap, &alias)
            .map_err(|e| CliError::failed(format!("the machine of {alias}'s one step could not be written")).context(e).ours())?;
        eprintln!("Run it: capdag run {} <input>", super::shell_word(&machine));
    }
    outln!("{}", version_dir.display());
    Ok(Exit::Ok)
}

/// What to do where a project is not built, or was not set up.
const BUILD_FIRST: &str = "build it first, as `capdag dev new` said; then run this again";

/// What to do where a capability names a type the fabric does not have.
const PUBLISHED_TYPE: &str = "a type a cartridge names is published in the fabric first; name a published type";

/// A cartridge being developed is not what the command takes: what the
/// command was doing (`what`), why, and what its developer does about it.
pub(crate) fn dev_failure(what: impl Into<String>, error: capdag::dev::DevError) -> CliError {
    use capdag::dev::DevError;
    let shown = |path: &std::path::Path| super::shell_word(&path.display().to_string());
    let hint = match &error {
        DevError::Io(_) => "see that you may write the folder and that its disk has room, then run this again".to_string(),
        DevError::InvalidName(_) => "for example: capdag dev new sentiment-tagger --lang rust".to_string(),
        DevError::AlreadyExists(path) => format!("give another name, or first remove {}", shown(path)),
        DevError::NoEntry(_) => BUILD_FIRST.to_string(),
        DevError::AmbiguousEntry { found, .. } => {
            let others: Vec<String> = found.iter().skip(1).map(|path| shown(path)).collect();
            format!("keep one of them: to keep the first, remove {}", others.join(" and "))
        }
        DevError::ManifestSpawn { entry, .. }
        | DevError::ManifestFailed { entry, .. }
        | DevError::ManifestLate { entry, .. }
        | DevError::ManifestParse { entry, .. }
        | DevError::ManifestInvalid { entry, .. } => {
            format!("put right what {} prints when it is run with the word manifest, build it, then run this again", shown(entry))
        }
        DevError::NotDev { .. } => {
            "set registry_url to null in the cartridge's manifest, build it, then run this again".to_string()
        }
        DevError::FabricConflict { alias, .. } => {
            format!("give the capability another alias than {alias}, build it, then run this again")
        }
        DevError::FabricUnavailable { .. } | DevError::MediaUnchecked { .. } => {
            "check the connection, then run the command again".to_string()
        }
        DevError::UnpublishedMedia { .. } => PUBLISHED_TYPE.to_string(),
        DevError::VenvWithoutInterpreter { venv, .. } => {
            format!("remove {}, set the project up again as `capdag dev new` said, then run this again", shown(venv))
        }
        DevError::NoInterpreter { interpreter, .. } => format!("install {interpreter}, on PATH, then run this again"),
    };
    CliError::failed(what).context(error.to_string()).hint(hint)
}

/// Refuse dev caps that name media the host's fabric publishes no
/// definition of, one line for each such shape of every cap, before anything
/// is installed or planned.
pub(crate) fn check_dev_media_published<'a>(
    registry: &FabricRegistry,
    caps: impl IntoIterator<Item = &'a capdag::Cap>,
) -> CliResult<()> {
    let mut lines = Vec::new();
    for cap in caps {
        match capdag::dev::check_media_published(registry, cap) {
            Ok(()) => {}
            Err(capdag::dev::DevError::UnpublishedMedia { lines: shapes }) => lines.extend(shapes),
            Err(e) => return Err(dev_failure("the types the cartridge's capabilities name could not be checked", e)),
        }
    }
    if lines.is_empty() {
        return Ok(());
    }
    Err(CliError::failed(lines.join("\n"))
        .hint(PUBLISHED_TYPE))
}

/// Record what a build ships: every cartridge staged under `root`, with the
/// hash of its directory, the fabric manifest version it was built against,
/// and the cap groups it advertises, in `bundle.json` there. Each cartridge is
/// started once here, for its HELLO, so that no host has to start every
/// bundled cartridge to learn its caps.
///
/// A build runs this as soon as the tree is staged, before it signs the
/// cartridges for their platform: one signed into the macOS app sandbox traps
/// when anything but its app starts it. After the last step that rewrites a
/// byte, `bundle-rehash` takes the hashes again, and that is what is signed.
async fn bundle_manifest(ctx: &Ctx, root: &std::path::Path, environment: &str) -> CliResult<Exit> {
    let mut asked = std::collections::BTreeMap::new();
    for (key, dir) in staged_dirs(root)? {
        let record = cartridge_record(&dir)?;
        let entry = record.resolve_entry_point(&dir);
        let cap_groups = ctx.host.probe_cap_groups(&entry, record.interpreter_path().as_deref()).await.map_err(|e| {
            CliError::failed(format!("{} {} could not be asked for its caps", record.name, record.version))
                .context(e.to_string())
                .hint("the manifest is recorded before the cartridges are signed for their platform; a cartridge signed into the macOS app sandbox cannot be started outside its app")
        })?;
        asked.insert(key, capdag::AskedCartridge { staged: staged_cartridge(&dir, &record), cap_groups });
    }
    let manifest = capdag::bundle_manifest_for(environment, &asked)
        .map_err(|e| CliError::failed("the bundle manifest could not be made").context(e.to_string()).hint(STAGE_AGAIN))?;
    write_bundle_manifest(ctx, root, &manifest, "recorded")?;
    if !ctx.term.json {
        eprintln!("next: sign the cartridges for their platform, then run `capdag dev bundle-rehash` and sign what it writes");
    }
    Ok(Exit::Ok)
}

/// Take the hashes of the cartridges `root`'s recorded manifest lists again,
/// after a step that rewrote their bytes, keeping the caps the record asked of
/// them. Starts nothing: a cartridge signed for its platform may not start
/// outside its app. The staged tree must be the set the record lists.
fn bundle_rehash(ctx: &Ctx, root: &std::path::Path, environment: &str) -> CliResult<Exit> {
    let mut staged = std::collections::BTreeMap::new();
    for (key, dir) in staged_dirs(root)? {
        let record = cartridge_record(&dir)?;
        staged.insert(key, staged_cartridge(&dir, &record));
    }
    let (path, _) = capdag::bundle_manifest_paths(root);
    let bytes = std::fs::read(&path).map_err(|e| {
        CliError::failed(format!("{} could not be read", path.display()))
            .context(e.to_string())
            .hint(RECORD_AGAIN)
    })?;
    let recorded: capdag::BundleManifest = serde_json::from_slice(&bytes)
        .map_err(|e| {
            CliError::failed(format!("{} is not a bundle manifest", path.display())).context(e.to_string()).hint(RECORD_AGAIN)
        })?;
    if recorded.format != capdag::BUNDLE_MANIFEST_FORMAT {
        return Err(CliError::failed(format!("{} is not a bundle manifest", path.display())).context(format!(
            "its format is '{}', and this capdag writes '{}'",
            recorded.format,
            capdag::BUNDLE_MANIFEST_FORMAT
        ))
        .hint(RECORD_AGAIN));
    }
    let manifest = capdag::bundle_manifest_rehashed(&recorded, environment, &staged)
        .map_err(|e| CliError::failed("the bundle manifest could not be hashed again").context(e.to_string()).hint(RECORD_AGAIN))?;
    write_bundle_manifest(ctx, root, &manifest, "rehashed")?;
    if !ctx.term.json {
        eprintln!("next: sign it, and put the envelope at {}", capdag::bundle_manifest_paths(root).1.display());
    }
    Ok(Exit::Ok)
}

/// Write `manifest` as `root`'s bundle manifest, say what it lists, and put its
/// path alone on stdout, for the build to capture what to sign; under `--json`
/// a `bundle_manifest` record says both.
fn write_bundle_manifest(ctx: &Ctx, root: &std::path::Path, manifest: &capdag::BundleManifest, done: &str) -> CliResult<()> {
    let bytes = manifest
        .to_bytes()
        .map_err(|e| CliError::failed("the bundle manifest could not be written").context(e.to_string()).ours())?;
    let (path, signature) = capdag::bundle_manifest_paths(root);
    std::fs::write(&path, &bytes)
        .map_err(|e| unwritable(format!("{} could not be written", path.display()), &path, &e))?;
    // A signature of earlier bytes describes bytes that are gone: left, it
    // would be found, fail verification and read as tampering.
    let _ = std::fs::remove_file(&signature);
    if ctx.term.json {
        emit_record(&serde_json::json!({
            "type": "bundle_manifest",
            "state": done,
            "path": path.display().to_string(),
            "environment": manifest.environment,
            "cartridges": manifest.cartridges.iter().map(|one| serde_json::json!({
                "name": one.name, "version": one.version, "channel": one.channel, "sha256": one.sha256,
            })).collect::<Vec<_>>(),
        }));
        return Ok(());
    }
    eprintln!(
        "{done} {} — {} cartridge(s), environment {}",
        path.display(),
        manifest.cartridges.len(),
        manifest.environment
    );
    for one in &manifest.cartridges {
        eprintln!("  {} {} [{}] {}", one.name, one.version, one.channel, one.sha256);
    }
    outln!("{}", path.display());
    Ok(())
}

/// What to do where what is staged under a bundle's root is not whole.
const STAGE_AGAIN: &str = "stage the built cartridges under --root again, then run this again";

/// What to do where a bundle's record is missing, or is not of what is staged.
const RECORD_AGAIN: &str =
    "record it first, before the cartridges are signed: capdag dev bundle-manifest --root <dir> --environment <env>";

/// A staged cartridge's `cartridge.json`.
fn cartridge_record(dir: &std::path::Path) -> CliResult<capdag::CartridgeJson> {
    let path = dir.join("cartridge.json");
    let bytes = std::fs::read(&path)
        .map_err(|e| unreadable(format!("{} could not be read", path.display()), &path, &e))?;
    serde_json::from_slice(&bytes)
        .map_err(|e| {
        CliError::failed(format!("{} is not a cartridge.json", path.display())).context(e.to_string()).hint(STAGE_AGAIN)
    })
}

/// A staged cartridge, as its `cartridge.json` describes it.
fn staged_cartridge(dir: &std::path::Path, record: &capdag::CartridgeJson) -> capdag::StagedCartridge {
    capdag::StagedCartridge { dir: dir.to_path_buf(), fabric_manifest_version: record.fabric_manifest_version }
}

/// Every cartridge staged under a bundled-cartridges root, by what its
/// directory path says it is. A root holding none is refused: a manifest
/// listing nothing would describe a bundle that verifies and hosts nothing.
fn staged_dirs(root: &std::path::Path) -> CliResult<std::collections::BTreeMap<capdag::StagedKey, PathBuf>> {
    let mut dirs = std::collections::BTreeMap::new();
    collect_staged(root, &mut dirs)?;
    if dirs.is_empty() {
        return Err(CliError::failed(format!("{} holds no staged cartridges", root.display()))
            .context("a manifest listing nothing would describe a bundle that verifies and hosts nothing")
            .hint(STAGE_AGAIN));
    }
    Ok(dirs)
}

/// Every `{slug}/v{n}/{channel}/{name}/{version}/` directory under a staged
/// bundled-cartridges root that holds a cartridge.
fn collect_staged(
    root: &std::path::Path,
    found: &mut std::collections::BTreeMap<capdag::StagedKey, PathBuf>,
) -> CliResult<()> {
    let dirs = |at: &std::path::Path| -> CliResult<Vec<PathBuf>> {
        let entries = std::fs::read_dir(at)
            .map_err(|e| unreadable(format!("{} could not be read", at.display()), at, &e))?;
        let mut out: Vec<PathBuf> = entries.filter_map(Result::ok).map(|e| e.path()).filter(|p| p.is_dir()).collect();
        out.sort();
        Ok(out)
    };
    let name_of = |p: &std::path::Path| p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    for slug in dirs(root)? {
        for version_level in dirs(&slug)? {
            for channel in dirs(&version_level)? {
                for name in dirs(&channel)? {
                    for version in dirs(&name)? {
                        if version.join("cartridge.json").is_file() {
                            found.insert((name_of(&name), name_of(&version), name_of(&channel)), version);
                        }
                    }
                }
            }
        }
    }
    Ok(())
}
