//! `capdag cartridge list | install | remove`: the cartridges that provide
//! capabilities.
//!
//! A cartridge is bundled with capdag, installed from the cartridge registry
//! (on demand when a run needs it, or by `install`), or a dev cartridge
//! (`capdag dev install`). `list` says which are here and in what state.

use super::ask::{self, Answered, Choice, Question};
use super::ctx::{self, Ctx};
use super::error::{then_report, CliError, CliResult, Ended, Exit};
use super::formal as f;
use super::host::CartridgeStore;
use super::live::{Key, ProgressChoice, Shower};
use super::names;
use super::term::{emit_record, outln};
use capdag::bifaci::registry_verdict::registry_host;
use capdag::cartridge_discovery::{installed_source, serving, CartridgeSource, DiscoveredCartridge};
use capdag::orchestrator::executor::HostableCartridge;
use capdag::orchestrator::run_control::RunPhase;
use capdag::CapUrn;
use std::collections::BTreeSet;
use std::path::PathBuf;

#[derive(Debug, clap::Subcommand)]
pub enum Command {
    /// The cartridges bundled with capdag and those installed
    #[command(after_help = "Examples:\n  capdag cartridge list\n  capdag cartridge list --json")]
    List,
    /// Download and verify a cartridge, without running anything
    #[command(after_help = "Examples:\n  \
        capdag cartridge install pdfcartridge     by its id\n  \
        capdag cartridge install disbind-pdf      the cartridge that provides a capability")]
    Install {
        /// A cartridge id, or a capability whose cartridge to install
        #[arg(value_name = "CARTRIDGE|CAP")]
        name: String,
    },
    /// Remove an installed cartridge; a run downloads it again when it needs it
    #[command(after_help = "Examples:\n  capdag cartridge remove pdfcartridge\n  capdag cartridge remove pdfcartridge --from=dev")]
    Remove {
        /// The cartridge's id, as `capdag cartridge list` shows it
        #[arg(value_name = "CARTRIDGE")]
        id: String,
        /// Remove only the copy from here: `dev`, or the registry's folder, as
        /// `capdag cartridge list` shows it
        #[arg(long, value_name = "PLACE", conflicts_with = "all")]
        from: Option<String>,
        /// Remove every copy, wherever it is from
        #[arg(long)]
        all: bool,
    },
}

/// The command as the model knows it, before its own facts are known.
pub fn placeholder(command: &Command) -> f::Command {
    match command {
        Command::List => f::Command::CartridgeList,
        Command::Install { .. } => f::Command::CartridgeInstall { target: f::InstallTarget::Unknown { near: false } },
        Command::Remove { .. } => {
            f::Command::CartridgeRemove { installed: false, near: false, copies: f::Choices::None }
        },
    }
}

pub async fn cartridge(ctx: &Ctx, command: Command) -> CliResult<Exit> {
    match command {
        Command::List => list(ctx).await,
        Command::Install { name } => install(ctx, &name).await,
        Command::Remove { id, from, all } => remove(ctx, &id, from.as_deref(), all).await,
    }
}

/// The bundled cartridges could not be read.
fn bundle_unreadable(error: capdag::ExecutionError) -> CliError {
    let said = CliError::failed("the cartridges bundled with capdag could not be read").context(error.to_string());
    match error.failure_hint() {
        Some(hint) => said.hint(hint),
        None => said.hint(super::INSTALL_ANEW),
    }
}

/// Every bundled cartridge, as the host's discovery accepts it.
pub async fn bundled(ctx: &Ctx) -> CliResult<Vec<capdag::orchestrator::executor::HostableCartridge>> {
    ctx.host.bundled_cartridges().await.map_err(bundle_unreadable)
}

/// The bundled cartridges that declare a cap.
pub async fn bundled_providers(ctx: &Ctx, cap: &CapUrn) -> CliResult<Vec<capdag::orchestrator::executor::BundledProvider>> {
    ctx.host.bundled_providers(cap).await.map_err(bundle_unreadable)
}

/// The cartridges installed under the per-user root (registry and dev).
pub async fn installed(ctx: &Ctx) -> CliResult<Vec<DiscoveredCartridge>> {
    ctx.host
        .installed_cartridges()
        .await
        .map_err(|e| ctx::host_failure("the installed cartridges could not be read", e, then_report("run the command again")))
}

/// The dev cartridges a run is given: `named`, those its line names with
/// `--dev-bin`, and every dev cartridge installed for the user that discovery
/// admits, by its version directory. A cap's cartridge is taken from these
/// before the bundle and the registry, whether or not the fabric defines the
/// cap: by a run's steps, and by what capdag itself asks a cartridge. One that
/// is refused is gone without, and said once the command ends
/// ([`say_went_without`]).
pub async fn dev_binaries(ctx: &Ctx, named: &[PathBuf]) -> CliResult<Vec<PathBuf>> {
    let found = installed(ctx).await?;
    ctx.goes_without(found.iter().filter_map(refused_dev_said).collect());
    let installed = found.into_iter().filter_map(|found| match found {
        DiscoveredCartridge::Directory { registry_url: None, version_dir, .. } => Some(version_dir),
        _ => None,
    });
    Ok(named.iter().cloned().chain(installed).collect())
}

/// The dev cartridges on this machine that discovery refuses, each as it is
/// said where nothing else provides a capability: none is asked anything, not
/// even what it provides, and it may be the one that does.
pub async fn refused_dev(ctx: &Ctx) -> CliResult<Vec<String>> {
    Ok(installed(ctx).await?.iter().filter_map(refused_dev_said).collect())
}

/// How a dev cartridge that is refused is said; none for any other.
fn refused_dev_said(found: &DiscoveredCartridge) -> Option<String> {
    match found {
        DiscoveredCartridge::Incompatible { registry_url: None, id, version, error, .. } => {
            Some(format!("{} is not used, and not asked what it provides: {}", dev_said(id, version), error.message))
        }
        _ => None,
    }
}

/// Say, as the command ends, each refused dev cartridge it went on without,
/// and what to do: another cartridge may have served in its place. One the
/// command's own `error` says is not said again; `-q` says none.
pub fn say_went_without(ctx: &Ctx, error: Option<&CliError>) {
    let unsaid = ctx.unsaid(error);
    if unsaid.is_empty() || ctx.term.verbosity < 0 {
        return;
    }
    let style = &ctx.term.style;
    for refused in unsaid {
        eprintln!("{} {refused}", style.warning("warning:"));
    }
    eprintln!("{} {INSTALL_DEV_AGAIN}", style.hint("hint:"));
}

/// What a person who meets a dev cartridge that is refused does next.
pub const INSTALL_DEV_AGAIN: &str = "put it right, then install it again: capdag dev install <project>";

fn dev_said(id: &str, version: &str) -> String {
    format!("{id} {version} (a dev cartridge)")
}

/// A cartridge of this capdag's registry that is installed for another fabric
/// manifest alone: a run that needs it brings it up to date first, as it
/// downloads one that is missing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outdated {
    pub id: String,
    pub version: String,
}

/// What an outdated cartridge is said to need.
pub const NEEDS_UPDATE: &str = "needs an update for this capdag";

impl Outdated {
    /// The line that brings it up to date.
    pub fn update(&self, ctx: &Ctx) -> String {
        super::offer(ctx, &["cartridge", "install", &self.id])
    }
}

/// Whether `found` is outdated for this capdag. A copy from another registry is
/// never used, so it needs nothing.
fn as_outdated(ctx: &Ctx, found: &DiscoveredCartridge) -> Option<Outdated> {
    match found {
        DiscoveredCartridge::Incompatible { id, version, registry_url, .. }
            if found.needs_update()
                && installed_source(registry_url.as_deref(), ctx.host.cartridge_registry().as_deref())
                    == CartridgeSource::Registry =>
        {
            Some(Outdated { id: id.clone(), version: version.clone() })
        }
        _ => None,
    }
}

/// The outdated cartridges on this machine.
pub async fn outdated(ctx: &Ctx) -> CliResult<Vec<Outdated>> {
    Ok(installed(ctx).await?.iter().filter_map(|found| as_outdated(ctx, found)).collect())
}

/// Of the registry's cartridges that provide a capability, those a person has
/// installed already and that need an update, where there are any: they chose
/// them, and are not asked again among all.
pub fn chosen_before(providers: Vec<String>, outdated: &[Outdated]) -> Vec<String> {
    let here: Vec<String> =
        providers.iter().filter(|id| outdated.iter().any(|old| &&old.id == id)).cloned().collect();
    if here.is_empty() { providers } else { here }
}

/// What a bundled copy is said to be from, beside `dev` and the registries'
/// folders.
const BUNDLE: &str = "bundle";

/// One copy of a cartridge on this machine that a host would run: a cartridge
/// may be bundled, installed as a dev cartridge and installed from registries,
/// all at once.
#[derive(Debug, Clone)]
pub struct Copy {
    pub id: String,
    pub version: String,
    /// Where it came from: what decides which copy serves.
    pub source: CartridgeSource,
    /// The place it is from, as `--from` names it: `dev`, or its registry's
    /// folder; `bundle` for a bundled copy.
    pub from: String,
    pub hostable: HostableCartridge,
}

impl Copy {
    /// The caps it declares.
    pub fn caps(&self) -> impl Iterator<Item = &CapUrn> {
        self.hostable.cap_groups.iter().flat_map(|group| group.caps.iter().map(|cap| &cap.urn))
    }

    /// How it is named beside another copy: its version, and where it is from.
    fn said(&self) -> String {
        match self.source {
            CartridgeSource::Dev => dev_said(&self.id, &self.version),
            CartridgeSource::Bundle => format!("{} {} (bundled with capdag)", self.id, self.version),
            CartridgeSource::Registry | CartridgeSource::OtherRegistry => {
                format!("{} {} (installed from {})", self.id, self.version, self.from)
            }
        }
    }
}

/// Every copy of every cartridge on this machine, but those discovery refuses:
/// a refused cartridge is never run.
pub async fn copies(ctx: &Ctx) -> CliResult<Vec<Copy>> {
    let mut copies: Vec<Copy> = Vec::new();
    for hostable in bundled(ctx).await? {
        let (id, version, _) = hostable.identity.clone().expect("bundled discovery names every cartridge it returns");
        copies.push(Copy { id, version, source: CartridgeSource::Bundle, from: BUNDLE.to_string(), hostable });
    }
    let ours = ctx.host.cartridge_registry();
    for found in installed(ctx).await? {
        if let DiscoveredCartridge::Directory { entry_point, version_dir, id, version, registry_url, cap_groups, .. } = found {
            copies.push(Copy {
                id,
                version,
                source: installed_source(registry_url.as_deref(), ours.as_deref()),
                from: ctx.host.cartridge_folder(&version_dir),
                hostable: HostableCartridge {
                    entry_point,
                    version_dir: Some(version_dir),
                    identity: None,
                    cap_groups,
                    bundle_sha256: None,
                },
            });
        }
    }
    Ok(copies)
}

/// The one of `copies` a run takes a capability from, and that is asked what a
/// file is: the first by the rule every host follows ([`serving`]). None when
/// this capdag uses none of them.
pub fn first_to_serve<'a>(copies: impl IntoIterator<Item = &'a Copy>) -> Option<&'a Copy> {
    let copies: Vec<&Copy> = copies.into_iter().collect();
    let sources: Vec<CartridgeSource> = copies.iter().map(|copy| copy.source.clone()).collect();
    serving(&sources).map(|at| copies[at])
}

/// What is said of `copy`, which is not used for `what`: because `serving`, a
/// copy of the same cartridge, is, with the line that removes one of the two;
/// or because it is from a registry this capdag does not use.
pub fn unused_said(ctx: &Ctx, copy: &Copy, serving: Option<&Copy>, what: &str) -> String {
    let remove = |copy: &Copy| super::offer(ctx, &["cartridge", "remove", &copy.id, &format!("--from={}", copy.from)]);
    match (&copy.source, serving) {
        (CartridgeSource::OtherRegistry, _) | (_, None) => {
            let uses = match ctx.host.cartridge_registry() {
                Some(url) => format!("which uses {}", registry_host(&url)),
                None => "which uses no registry".to_string(),
            };
            format!("{} is not used by this capdag, {uses}.", copy.said())
        }
        // A bundled cartridge cannot be removed: the one before it can.
        (CartridgeSource::Bundle, Some(serving)) => format!(
            "{} is not used for {what} while {} is here; to use it, remove the other: {}",
            copy.said(),
            serving.said(),
            remove(serving)
        ),
        (_, Some(serving)) => format!(
            "{} is not used for {what} while {} is here; to remove it: {}",
            copy.said(),
            serving.said(),
            remove(copy)
        ),
    }
}

/// The cartridge registry's store, its manifest synced and verified.
pub async fn manager(ctx: &Ctx) -> CliResult<Box<dyn CartridgeStore>> {
    if ctx.host.cartridge_registry().is_none() {
        return Err(CliError::failed("this capdag is a development build, bound to no cartridge registry")
            .context("it runs bundled and dev cartridges only")
            .hint("install a release of capdag, or `capdag dev install <project>` a cartridge you build"));
    }
    ctx.fetching("the list of cartridges", ctx.host.cartridge_store()).await.map_err(registry_unreadable)
}

/// The cartridge registry could not be read: what it answered, or why it
/// could not be asked, and the next step its state warrants.
fn registry_unreadable(error: super::host::HostError) -> CliError {
    ctx::host_failure("the cartridge registry could not be read", error, "check the connection, then run the command again")
}

async fn list(ctx: &Ctx) -> CliResult<Exit> {
    if let Some(error) = super::ends(ctx, &ctx.decide(f::Command::CartridgeList, false)) {
        return Err(error);
    }
    let mut rows: Vec<serde_json::Value> = Vec::new();
    if ctx.host.has_bundle() {
        let registry = ctx.registry().await?;
        let bundled = ctx.host.bundled_adapter_groups(registry).await.map_err(bundle_unreadable)?;
        for cartridge in bundled {
            rows.push(serde_json::json!({
                "type": "cartridge",
                "id": cartridge.id,
                "version": cartridge.version,
                "state": "bundled",
                "from": BUNDLE,
                "warnings": cartridge.refused.iter().map(|r| r.statement(&cartridge.id)).collect::<Vec<_>>(),
            }));
        }
    }
    for found in installed(ctx).await? {
        let update = as_outdated(ctx, &found).map(|old| old.update(ctx));
        let mut row = match found {
            DiscoveredCartridge::Directory { id, version, registry_url, cap_groups, version_dir, .. } => serde_json::json!({
                "type": "cartridge",
                "id": id,
                "version": version,
                "state": if registry_url.is_some() { "installed" } else { "dev" },
                "from": ctx.host.cartridge_folder(&version_dir),
                "caps": cap_groups.iter().map(|g| g.caps.len()).sum::<usize>(),
                "dir": version_dir.display().to_string(),
                "warnings": Vec::<String>::new(),
            }),
            DiscoveredCartridge::Incompatible { id, version, error, version_dir, .. } => serde_json::json!({
                "type": "cartridge",
                "id": id,
                "version": version,
                "state": if update.is_some() { "outdated" } else { "refused" },
                "from": ctx.host.cartridge_folder(&version_dir),
                "dir": version_dir.display().to_string(),
                "warnings": match &update {
                    Some(_) => Vec::new(),
                    None => vec![error.message],
                },
            }),
        };
        if let Some(update) = update {
            row["update"] = serde_json::Value::String(update);
        }
        rows.push(row);
    }
    // What is said of each copy a run does not use, or uses only for what the
    // first copy of its cartridge lacks.
    let copies = copies(ctx).await?;
    let mut unused: Vec<(&Copy, String)> = Vec::new();
    for id in copies.iter().map(|copy| copy.id.as_str()).collect::<BTreeSet<_>>() {
        let of_it: Vec<&Copy> = copies.iter().filter(|copy| copy.id == id).collect();
        let first = first_to_serve(of_it.iter().copied());
        for copy in of_it {
            if first.is_some_and(|first| std::ptr::eq(first, copy)) {
                continue;
            }
            let what = first.map(|first| format!("what {} from {} provides", first.version, first.from)).unwrap_or_default();
            unused.push((copy, unused_said(ctx, copy, first, &what)));
        }
    }
    if ctx.term.json {
        for row in &mut rows {
            if row["state"] != "refused" && row["state"] != "outdated" {
                let note = unused.iter().find(|(copy, _)| {
                    row["id"] == copy.id.as_str() && row["from"] == copy.from.as_str() && row["version"] == copy.version.as_str()
                });
                row["serves"] = serde_json::json!(note.is_none());
                if let Some((_, said)) = note {
                    row["unused"] = serde_json::json!(said);
                }
            }
            emit_record(row);
        }
        return Ok(Exit::Ok);
    }
    if rows.is_empty() {
        outln!("No cartridges are bundled or installed. A run installs the ones it needs.");
        return Ok(Exit::Ok);
    }
    let style = &ctx.term.style;
    // Each column as wide as its widest entry, padded before it is painted:
    // the colour's escapes take no column on the screen.
    let widest = |key: &str| rows.iter().map(|row| row[key].as_str().unwrap_or("").chars().count()).max().unwrap_or(0);
    let (id_width, version_width) = (widest("id"), widest("version"));
    for row in &rows {
        let state = row["state"].as_str().unwrap_or("");
        outln!(
            "{}  {:<version_width$}  {}",
            style.name(&format!("{:<id_width$}", row["id"].as_str().unwrap_or(""))),
            row["version"].as_str().unwrap_or(""),
            match state {
                "refused" => style.bad("refused"),
                "outdated" => style.warning(&format!(
                    "{NEEDS_UPDATE}: {}",
                    row["update"].as_str().expect("an outdated cartridge has the line that updates it")
                )),
                other => other.to_string(),
            }
        );
        for warning in row["warnings"].as_array().into_iter().flatten() {
            outln!("  {} {}", style.warning("warning:"), warning.as_str().unwrap_or(""));
        }
    }
    if !unused.is_empty() {
        outln!();
        for (_, said) in &unused {
            outln!("{said}");
        }
    }
    Ok(Exit::Ok)
}

/// What `capdag cartridge install` was given, as the cartridge registry and
/// the fabric know it.
enum Target {
    Cartridge(String),
    /// A cartridge bundled with capdag, named by its id or by a cap it
    /// provides (`cap`): there is nothing to install.
    Bundled { cap: Option<String>, provider: capdag::orchestrator::executor::BundledProvider },
    Capability { alias: String, providers: Vec<String> },
    /// Nothing of that name: the names a typo away that can be installed, or
    /// are bundled already.
    Unknown { near: Vec<String> },
}

async fn install(ctx: &Ctx, name: &str) -> CliResult<Exit> {
    // A name with ':' is a cap URN. A bare name is the id of a cartridge
    // bundled with capdag, which a run hosts from the bundle; else a cartridge
    // id the registry knows; else a cap alias.
    let bundled = if name.contains(':') { None } else { bundled_by_id(ctx, name).await? };
    let target = match bundled {
        Some(provider) => Target::Bundled { cap: None, provider },
        None => {
            let store = manager(ctx).await?;
            if !name.contains(':') && store.has(name).await {
                Target::Cartridge(name.to_string())
            } else {
                match cap_target(ctx, store.as_ref(), name).await? {
                    Some(target) => target,
                    None => Target::Unknown { near: near_names(ctx, store.as_ref(), name).await? },
                }
            }
        }
    };
    let modelled = match &target {
        Target::Cartridge(_) => f::InstallTarget::Cartridge,
        Target::Bundled { .. } => f::InstallTarget::Bundled,
        Target::Capability { providers, .. } => f::InstallTarget::Capability {
            providers: match providers.len() {
                0 => f::Choices::None,
                1 => f::Choices::One,
                _ => f::Choices::Many,
            },
        },
        Target::Unknown { near } => f::InstallTarget::Unknown { near: !near.is_empty() },
    };
    let verdict = ctx.decide(f::Command::CartridgeInstall { target: modelled }, false);
    let cartridge_id = match (&verdict, &target) {
        (f::CliVerdict::Is { v: f::Verdict::Answers }, Target::Cartridge(id)) => id.clone(),
        (f::CliVerdict::Is { v: f::Verdict::Answers }, Target::Bundled { cap, provider }) => {
            if ctx.term.json {
                emit_record(&serde_json::json!({
                    "type": "cartridge", "id": provider.id, "version": provider.version, "state": "bundled",
                    "path": provider.entry_point.display().to_string(),
                }));
            } else {
                match cap {
                    Some(alias) => eprintln!(
                        "{alias} is provided by {} {}, bundled with capdag: nothing to install",
                        provider.id, provider.version
                    ),
                    None => eprintln!("{} {} is bundled with capdag: nothing to install", provider.id, provider.version),
                }
                // The cartridge's path on stdout, as an install prints the one it installed.
                outln!("{}", provider.entry_point.display());
            }
            return Ok(Exit::Ok);
        }
        (f::CliVerdict::Is { v: f::Verdict::Answers }, Target::Capability { providers, .. }) => providers[0].clone(),
        (f::CliVerdict::Is { v: f::Verdict::Asks { s: f::Stage::Provider } }, Target::Capability { alias, providers }) => {
            match ask::pick(ctx, &provider_question(alias), &provider_choices(alias, providers)).await? {
                Answered::Given(at) => providers[at].clone(),
                Answered::Declined => return Err(ask::declined()),
            }
        }
        (f::CliVerdict::Is { v: f::Verdict::Names { .. } }, Target::Capability { alias, providers }) => {
            return Err(super::say::with_exit(
                ask::named(ctx, &provider_question(alias), &provider_choices(alias, providers)),
                &verdict,
            ))
        }
        (f::CliVerdict::Is { v: f::Verdict::Nothing { .. } }, Target::Capability { alias, .. }) => {
            return Err(super::say::with_exit(CliError::failed(format!("no cartridge in the registry provides {alias}"))
                    .hint("`capdag dev install <project>` installs a cartridge you build that provides it"), &verdict))
        }
        (f::CliVerdict::Refused { r: r @ f::CliRefusal::NoSuchName { cues } }, Target::Unknown { near }) => {
            let error = CliError::usage(format!("'{name}': {}", f::says(r)));
            let error = if cues.0.contains(&f::InfoCue::Near) {
                error.hint(super::did_you_mean(ctx, name, near))
            } else {
                error.hint(format!(
                    "see the cartridges with: {}; find a capability with: {}",
                    super::offer(ctx, &["cartridge", "list"]),
                    super::offer(ctx, &["caps"])
                ))
            };
            return Err(super::say::with_exit(error, &verdict));
        }
        (other, _) => return Err(super::ends(ctx, other).expect("a verdict other than answers ends the command")),
    };
    let path = install_cartridge(ctx, &cartridge_id).await?;
    if ctx.term.json {
        emit_record(&serde_json::json!({
            "type": "cartridge", "id": cartridge_id, "state": "installed", "path": path.display().to_string(),
        }));
    } else {
        outln!("{}", path.display());
    }
    Ok(Exit::Ok)
}

/// The bundled cartridge whose id is `id`, as a run would host it.
async fn bundled_by_id(ctx: &Ctx, id: &str) -> CliResult<Option<capdag::orchestrator::executor::BundledProvider>> {
    Ok(bundled(ctx).await?.into_iter().find_map(|cartridge| match cartridge.identity {
        Some((found, version, _)) if found == id => {
            Some(capdag::orchestrator::executor::BundledProvider { id: found, version, entry_point: cartridge.entry_point })
        }
        _ => None,
    }))
}

/// What a name that is no cartridge id is: a cap a bundled cartridge
/// provides, a cap the registry's cartridges provide, or `None`: nothing of
/// that name.
async fn cap_target(ctx: &Ctx, store: &dyn CartridgeStore, name: &str) -> CliResult<Option<Target>> {
    let registry = ctx.registry().await?;
    match registry.get_cap(name).await {
        Ok(cap) => {
            let alias = names::cap(&registry, &cap)?;
            Ok(Some(match bundled_providers(ctx, &cap.urn).await?.into_iter().next() {
                Some(provider) => Target::Bundled { cap: Some(alias), provider },
                None => Target::Capability { alias, providers: store.providers_of(&cap.urn.to_string()).await },
            }))
        }
        Err(e) => {
            super::ctx::nothing_by_that_name(e)?;
            Ok(None)
        }
    }
}

/// What `name`, which is nothing `capdag cartridge install` knows, is a typo
/// of: a cartridge of the registry or the bundle, by its id, or a capability
/// one of them provides. A capability no cartridge provides is not offered:
/// there would be nothing to install.
async fn near_names(ctx: &Ctx, store: &dyn CartridgeStore, name: &str) -> CliResult<Vec<String>> {
    let mut known = store.ids().await;
    known.extend(bundled(ctx).await?.into_iter().filter_map(|cartridge| cartridge.identity.map(|(id, _, _)| id)));
    for alias in ctx.registry().await?.alias_names().map_err(ctx::registry_failure)? {
        if super::line::typos_of(name, [alias.as_str()]).is_empty() {
            continue;
        }
        match cap_target(ctx, store, &alias).await? {
            Some(Target::Bundled { .. }) => known.push(alias),
            Some(Target::Capability { providers, .. }) if !providers.is_empty() => known.push(alias),
            _ => {}
        }
    }
    Ok(super::line::typos_of(name, known.iter().map(String::as_str)))
}

fn provider_question(alias: &str) -> Question {
    Question::choose(format!("the cartridge to install for {alias}"), "capdag cartridge install ".into())
}

fn provider_choices(alias: &str, providers: &[String]) -> Vec<Choice> {
    providers
        .iter()
        .map(|id| Choice { label: id.clone(), detail: format!("provides {alias}"), urn: None, value: id.clone() })
        .collect()
}

/// Download, verify and install cartridge `id` from the registry: answers
/// its entry point. One Ctrl-C ends it at once, wherever it is, and leaves
/// nothing of it.
pub async fn install_cartridge(ctx: &Ctx, id: &str) -> CliResult<PathBuf> {
    let store = manager(ctx).await?;
    let (told, mut downloads) = tokio::sync::mpsc::unbounded_channel();
    store.downloads().tell(move |news| {
        // Nobody hears what is said once the install is over.
        let _ = told.send(news);
    });
    // Shown as a run shows the cartridges it downloads. Nothing runs, so what
    // is watched holds no run.
    let watch = super::watch::Watch::new(ctx.term.verbosity);
    let mut shower = Shower::new(&ctx.term, Some(ProgressChoice::Auto))?;
    // A key in the live view is Ctrl-C; otherwise the signal is.
    let mut interrupts = super::run::Interrupts::listen(!shower.reads_keys())?;
    let mut tick = tokio::time::interval(std::time::Duration::from_millis(100));
    let mut downloaded = false;
    let installed = {
        let install = store.install(id);
        tokio::pin!(install);
        loop {
            tokio::select! {
                biased;
                () = interrupts.next() => break None,
                key = shower.key() => match key {
                    Key::Interrupt => break None,
                    Key::View(_) => {}
                },
                Some(news) = downloads.recv() => {
                    downloaded = true;
                    shower.download(&news);
                }
                installed = &mut install => break Some(installed),
                _ = tick.tick() => shower.tick(&watch, RunPhase::Running)?,
            }
        }
    };
    // How the download ended was said as it was dropped, or is still to be.
    while let Ok(news) = downloads.try_recv() {
        downloaded = true;
        shower.download(&news);
    }
    if !downloaded && matches!(installed, Some(Ok(_))) {
        shower.say(
            &format!("{id} is installed already, and verified"),
            serde_json::json!({ "type": "already_installed", "cartridge": id }),
        );
    }
    shower.close()?;
    match installed {
        Some(installed) => installed.map_err(|e| install_failed(id, e)),
        None => Err(CliError::ended(Ended::Stopped, format!("stopped before {id} was installed"))),
    }
}

/// Installing cartridge `id` failed: why, and the next step the failure
/// gives — for one the registry could not bring, what its state warrants.
fn install_failed(id: &str, error: capdag::ExecutionError) -> CliError {
    match error.refused_cartridge() {
        // An install this capdag does not use is replaced only when the
        // person removes it: installing never overwrites one silently.
        Some((refused, dir)) => super::run::refused_cartridge(refused, dir, &error),
        None => {
            let what = match &error {
                capdag::ExecutionError::CartridgeNotUpdated { .. } => "brought up to date",
                _ => "installed",
            };
            let said = CliError::failed(format!("{id} could not be {what}")).context(error.to_string());
            match error.failure_hint() {
                Some(hint) => said.hint(hint),
                None => said.hint(then_report(&format!(
                    "check the connection and the room on the disk, then: capdag cartridge install {id}"
                ))),
            }
        }
    }
}

/// The question which copy of cartridge `id` to remove, and its choices: each
/// folder it is in, and all of them.
fn copy_question(id: &str, folders: &[String], found: &[DiscoveredCartridge], ctx: &Ctx) -> (Question, Vec<Choice>) {
    let version_in = |folder: &str| {
        found.iter().find_map(|found| match found {
            DiscoveredCartridge::Directory { id: have, version, version_dir, .. }
            | DiscoveredCartridge::Incompatible { id: have, version, version_dir, .. }
                if have == id && ctx.host.cartridge_folder(version_dir) == folder =>
            {
                Some(version.clone())
            }
            _ => None,
        })
    };
    let mut choices: Vec<Choice> = folders
        .iter()
        .map(|folder| Choice {
            label: folder.clone(),
            detail: match version_in(folder) {
                Some(version) => format!("{id} {version}"),
                None => format!("{id}, for another capdag"),
            },
            urn: None,
            value: format!("--from={folder}"),
        })
        .collect();
    choices.push(Choice { label: "all of them".into(), detail: String::new(), urn: None, value: "--all".into() });
    let question =
        Question::choose(format!("the copy of {id} to remove"), format!("capdag cartridge remove {} ", super::shell_word(id)));
    (question, choices)
}

async fn remove(ctx: &Ctx, id: &str, from: Option<&str>, all: bool) -> CliResult<Exit> {
    let found = installed(ctx).await?;
    let ids: Vec<String> = found
        .iter()
        .map(|found| match found {
            DiscoveredCartridge::Directory { id: have, .. } | DiscoveredCartridge::Incompatible { id: have, .. } => have.clone(),
        })
        .collect();
    let present = ids.iter().any(|have| have == id);
    let near = super::line::typos_of(id, ids.iter().map(String::as_str));
    let everywhere = if present {
        ctx.host.folders_of(id).map_err(|e| ctx::host_failure(format!("where {id} is installed could not be read"), e, then_report("run the command again")))?
    } else {
        Vec::new()
    };
    // The folders the line names: one place's, or every one.
    let named: Vec<String> = match from {
        Some(from) => everywhere.iter().filter(|folder| *folder == from).cloned().collect(),
        None => everywhere.clone(),
    };
    let copies = match named.len() {
        0 => f::Choices::None,
        1 => f::Choices::One,
        _ if all => f::Choices::One,
        _ => f::Choices::Many,
    };
    let verdict = ctx.decide(f::Command::CartridgeRemove { installed: present, near: !near.is_empty(), copies }, false);
    let folders = match &verdict {
        f::CliVerdict::Is { v: f::Verdict::Answers } => named,
        f::CliVerdict::Is { v: f::Verdict::Asks { s: f::Stage::Copy } } => {
            let (question, choices) = copy_question(id, &named, &found, ctx);
            match ask::pick(ctx, &question, &choices).await? {
                // The last choice is all of them.
                Answered::Given(at) => named.get(at).map(|folder| vec![folder.clone()]).unwrap_or(named),
                Answered::Declined => return Err(ask::declined()),
            }
        }
        f::CliVerdict::Is { v: f::Verdict::Names { s: f::Stage::Copy } } => {
            let (question, choices) = copy_question(id, &named, &found, ctx);
            return Err(super::say::with_exit(ask::named(ctx, &question, &choices), &verdict));
        }
        f::CliVerdict::Refused { r: r @ f::CliRefusal::NotInstalledFrom } => {
            let from = from.expect("only a line with --from names a place it is not installed from");
            let mut error = CliError::usage(format!("'{id}' from '{from}': {}", f::says(r)))
                .context(format!("{id} is installed from {}", everywhere.join(", ")));
            if from == BUNDLE {
                error = error.context("a bundled cartridge cannot be removed");
            }
            let fixes: Vec<String> = everywhere
                .iter()
                .filter(|place| place.as_str() != BUNDLE)
                .map(|place| {
                    let line = super::Retyped::of(&ctx.argv).without("--from").adding(&["--from", place]).line();
                    format!("the one from {place}: {line}")
                })
                .collect();
            let error = error.hint(if fixes.is_empty() {
                super::say::next_step(&ctx.argv, r)
            } else {
                fixes.join("; or ")
            });
            return Err(super::say::with_exit(error, &verdict));
        }
        f::CliVerdict::Refused { r: r @ f::CliRefusal::NotInstalled { near: typo } } => {
            let mut error = CliError::usage(format!("'{id}': {}", f::says(r)));
            if bundled(ctx).await?.iter().any(|b| b.identity.as_ref().is_some_and(|(name, _, _)| name == id)) {
                error = error.context(format!("{id} is bundled with capdag, and a bundled cartridge cannot be removed"));
            }
            let error = error.hint(match *typo {
                true => super::did_you_mean(ctx, id, &near),
                false => super::say::next_step(&ctx.argv, r),
            });
            return Err(super::say::with_exit(error, &verdict));
        }
        other => return Err(super::ends(ctx, other).expect("a verdict other than answers ends the command")),
    };
    let removed = ctx
        .host
        .remove_cartridge(id, &folders)
        .map_err(|e| ctx::host_failure(format!("{id} could not be removed"), e, "stop every run that uses it, then run the command again"))?;
    if removed.is_empty() {
        return Err(CliError::failed(format!("{id} was found installed, and nothing of it was removed"))
            .hint(format!("see the cartridges with: {}", super::offer(ctx, &["cartridge", "list"]))));
    }
    for dir in &removed {
        if ctx.term.json {
            emit_record(&serde_json::json!({ "type": "removed", "id": id, "dir": dir.display().to_string() }));
        } else {
            eprintln!("Removed {}", dir.display());
        }
    }
    Ok(Exit::Ok)
}

#[cfg(test)]
mod tests {
    use super::*;
    use capdag::bifaci::registry_verdict::RegistryVerdictState;
    use capdag::ExecutionError;

    const REGISTRY: &str = "https://cartridges.machinefabric.com";

    // TEST24404: what `capdag cartridge` says when the cartridge registry
    // answered its manifest with HTTP 404, and when it could not be reached
    // and the cartridge to install is not on this machine: each its own next
    // step, from the registry's state. The 404 is never told to check the
    // connection; the blocked connection is told to connect.
    #[test]
    fn test24404_a_404_and_a_blocked_connection_are_said_with_their_own_hints() {
        let style = super::super::term::Style::plain();
        let answered = registry_unreadable(super::super::host::HostError::Execution(
            ExecutionError::RegistryNotVerified {
                registry_url: REGISTRY.to_string(),
                state: RegistryVerdictState::HttpError,
                detail: format!("{REGISTRY}/v6/manifest answered HTTP 404"),
            },
        ));
        assert_eq!(
            answered.render(&style),
            format!(
                "error: the cartridge registry could not be read\n  \
                 {REGISTRY}/v6/manifest answered HTTP 404\n\
                 hint: run it again later, or with --offline to use the installed cartridges\n"
            )
        );
        // Machines read the state by its wire name, and the failure's code.
        let record = answered.record();
        assert_eq!(record["failure"]["code"], "CARTRIDGE_REGISTRY_UNAVAILABLE");
        assert_eq!(record["failure"]["registry"]["state"], "http_error");
        assert_eq!(record["failure"]["registry"]["url"], REGISTRY);
        let blocked = install_failed(
            "pdfcartridge",
            ExecutionError::CartridgeOffline {
                reason: format!(
                    "pdfcartridge cannot be verified: no manifest of {REGISTRY} is kept on this machine, and \
                     cartridges.machinefabric.com cannot be reached"
                ),
                hint: RegistryVerdictState::Unreachable
                    .remedy()
                    .hint_bringing("capdag cartridge install pdfcartridge")
                    .unwrap(),
            },
        );
        assert_eq!(blocked.hint(), Some("connect, then run `capdag cartridge install pdfcartridge`"));
        assert!(blocked.render(&style).starts_with("error: pdfcartridge could not be installed\n"));
        assert!(!answered.hint().unwrap().contains("connect"));
    }
}
