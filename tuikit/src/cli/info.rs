//! `capdag info <name>…`: a capability — what it takes, gives and needs,
//! which cartridge provides it and whether that is here — or a media type.
//!
//! `--json` prints each capability's definition as the fabric publishes it,
//! with the media definitions it is held with (each shape of every media URN
//! it names), one record per line: what cartridges' builds read to snapshot
//! the caps they implement (`--no-cache` reads the fabric afresh).

use super::cartridge::Copy;
use super::ctx::Ctx;
use super::error::{CliError, CliResult, Exit};
use super::names;
use super::term::emit_record;
use super::formal as f;
use capdag::cartridge_discovery::CartridgeSource;
use capdag::orchestrator::cli_cap::{render_cap_interface, InterfaceNames};
use capdag::Cap;
use super::term::{out, outln};

#[derive(Debug, clap::Args)]
pub struct Args {
    /// Capabilities or media types, by alias or URN
    #[arg(value_name = "NAME", required = true)]
    pub names: Vec<String>,
    /// Read the fabric afresh rather than from the local cache
    #[arg(long)]
    pub no_cache: bool,
}

/// What a name an `info` line gives is.
enum Named {
    Cap(Cap),
    Media(capdag::MediaUrn),
    Nothing,
}

pub async fn info(ctx: &Ctx, args: Args) -> CliResult<Exit> {
    let registry = if args.no_cache { ctx.fresh_registry().await? } else { ctx.registry().await? };
    let mut named = Vec::with_capacity(args.names.len());
    for name in &args.names {
        // A cap, a media type, or neither.
        named.push(match registry.get_cap(name).await {
            Ok(cap) => Named::Cap(cap),
            Err(e) => {
                super::ctx::nothing_by_that_name(e)?;
                match media_named(&registry, name).await? {
                    Some(media) => Named::Media(media),
                    None => Named::Nothing,
                }
            }
        });
    }
    let all_known = !named.iter().any(|n| matches!(n, Named::Nothing));
    let unknown = args.names.iter().zip(&named).find(|(_, n)| matches!(n, Named::Nothing)).map(|(name, _)| name.clone());
    let (near, cues) = match &unknown {
        Some(name) => name_clues(&registry, name)?,
        None => (Vec::new(), Vec::new()),
    };
    let verdict = ctx.decide(f::Command::Info { all_known, no_cache: args.no_cache, cues: f::list(cues) }, false);
    if let f::CliVerdict::Refused { r: r @ f::CliRefusal::NoSuchName { cues } } = &verdict {
        let name = unknown.expect("a name nothing has was found above");
        let meant = if near.is_empty() && cues.0.is_empty() {
            let (caps, _) = super::search::capabilities_meant(ctx, &registry, &name).await?;
            caps.iter().map(|cap| super::names::cap(&registry, cap)).collect::<CliResult<Vec<_>>>()?
        } else {
            Vec::new()
        };
        return Err(super::say::with_exit(unknown_name(ctx, &name, &near, &meant, &cues.0, &f::says(r)), &verdict));
    }
    if let Some(error) = super::ends(ctx, &verdict) {
        return Err(error);
    }
    for (index, found) in named.iter().enumerate() {
        if index > 0 && !ctx.term.json {
            outln!();
        }
        match found {
            Named::Cap(cap) => show_cap(ctx, &registry, cap).await?,
            Named::Media(media) => show_media(ctx, &registry, media).await?,
            Named::Nothing => unreachable!("the model refuses a name nothing has"),
        }
    }
    Ok(Exit::Ok)
}

/// What a name nothing has may be instead: the capability and media type
/// names a typo away, and a file that is there.
fn name_clues(registry: &capdag::FabricRegistry, token: &str) -> CliResult<(Vec<String>, Vec<f::InfoCue>)> {
    let names = registry.alias_names().map_err(super::ctx::registry_failure)?;
    let near = super::line::typos_of(token, names.iter().map(String::as_str));
    let mut cues = Vec::new();
    if !near.is_empty() {
        cues.push(f::InfoCue::Near);
    }
    if std::path::Path::new(token).is_file() {
        cues.push(f::InfoCue::File);
    }
    Ok((near, cues))
}

/// No capability or media type has this name: said with what it may be
/// instead, and with the capabilities that do what it says (`meant`), each with the line that does what was meant.
fn unknown_name(ctx: &Ctx, token: &str, near: &[String], meant: &[String], cues: &[f::InfoCue], says: &str) -> CliError {
    let mut error = CliError::usage(format!("'{token}': {says}"));
    let typed = super::Retyped::of(&ctx.argv);
    let mut fixes: Vec<String> = Vec::new();
    for cue in cues {
        match cue {
            f::InfoCue::Near => {
                for name in near {
                    fixes.push(format!("did you mean {name}: {}", typed.clone().replacing(token, name).line()));
                }
            }
            f::InfoCue::File => {
                error = error.context(format!("{token} is a file: info names capabilities and media types"));
                fixes.push(format!("what it can become: {}", super::offer(ctx, &["run", token, "--dry-run"])));
            }
        }
    }
    for name in meant {
        fixes.push(format!("{name} does it: {}", typed.clone().replacing(token, name).line()));
    }
    if fixes.is_empty() {
        error.context(super::propose()).hint(super::every_capability(ctx))
    } else {
        error.hint(fixes.join("; or "))
    }
}

/// The media type `name` names, `None` when the registry has none by that
/// name, and the registry's failure when it could not be asked.
async fn media_named(registry: &capdag::FabricRegistry, name: &str) -> CliResult<Option<capdag::MediaUrn>> {
    let urn = if name.contains(':') {
        name.to_string()
    } else {
        match registry
            .resolve_alias_typed(name, Some(capdag::fabric::alias::AliasTargetKind::Media))
            .await
        {
            Ok(urn) => urn,
            Err(e) => {
                super::ctx::nothing_by_that_name(e)?;
                return Ok(None);
            }
        }
    };
    let Ok(media) = capdag::MediaUrn::from_string(&urn) else {
        return Ok(None);
    };
    match registry.get_media_def(&media.to_string()).await {
        Ok(_) => Ok(Some(media)),
        Err(e) => {
            super::ctx::nothing_by_that_name(e)?;
            Ok(None)
        }
    }
}

/// Where a cap's cartridge is: bundled with capdag, installed, in the
/// registry, or nowhere.
enum Provider {
    /// The cartridge on this machine a run takes it from.
    Here(Copy),
    /// None bundled or installed, and the registry is not asked offline.
    NotLookedUpOffline,
    /// The registry's cartridge that declares it, installed, and in need of an
    /// update for this capdag: with the line that brings it up to date.
    Outdated(super::cartridge::Outdated, String),
    /// The registry's cartridge that declares it, the likeliest of them.
    Registry(String),
    /// No cartridge in the registry declares it.
    Nowhere,
    /// The registry could not be read: its problem.
    Unknown(String),
}

impl Provider {
    /// The sentence `info` says it in.
    fn sentence(&self) -> String {
        match self {
            Provider::Here(copy) => {
                let (id, version) = (&copy.id, &copy.version);
                match copy.source {
                    CartridgeSource::Dev => format!("Provided by {id} {version}, a dev cartridge."),
                    CartridgeSource::Bundle => format!("Provided by {id} {version}, bundled with capdag."),
                    CartridgeSource::Registry | CartridgeSource::OtherRegistry => {
                        format!("Provided by {id} {version}, installed.")
                    }
                }
            }
            Provider::NotLookedUpOffline => {
                "Provided by a cartridge that is not installed; it is not looked up offline.".to_string()
            }
            Provider::Outdated(old, update) => format!(
                "Provided by {} {}, which {}: the first run that needs it brings it up to date (or: {update}).",
                old.id,
                old.version,
                super::cartridge::NEEDS_UPDATE
            ),
            Provider::Registry(id) => format!(
                "Provided by {id}, which is downloaded the first time a run needs it (or: capdag cartridge install {id})."
            ),
            Provider::Nowhere => "No cartridge in the registry provides it.".to_string(),
            Provider::Unknown(problem) => format!("Its cartridge could not be looked up: {problem}"),
        }
    }
}

/// The cartridges a cap's provider is looked for among: every copy on this
/// machine, read once for every cap one `info` names, and the registry's,
/// opened the first time a cap neither declares is looked up.
struct Cartridges {
    copies: Vec<Copy>,
    outdated: Vec<super::cartridge::Outdated>,
    store: tokio::sync::OnceCell<Result<Box<dyn super::host::CartridgeStore>, String>>,
}

impl Cartridges {
    async fn read(ctx: &Ctx) -> CliResult<Self> {
        Ok(Cartridges {
            copies: super::cartridge::copies(ctx).await?,
            outdated: super::cartridge::outdated(ctx).await?,
            store: tokio::sync::OnceCell::new(),
        })
    }

    /// The copies on this machine that declare `urn` itself (`is_equivalent`, the
    /// relation a run resolves a cap to a cartridge by).
    fn declaring(&self, urn: &capdag::CapUrn) -> Vec<&Copy> {
        self.copies.iter().filter(|copy| copy.caps().any(|cap| cap.is_equivalent(urn))).collect()
    }

    /// The copy a run takes `urn` from, when one on this machine provides it.
    fn serving(&self, urn: &capdag::CapUrn) -> Option<&Copy> {
        super::cartridge::first_to_serve(self.declaring(urn))
    }

    /// The bundled cartridges that declare `urn` itself, as `<id> <version>`.
    fn bundled_declaring(&self, urn: &capdag::CapUrn) -> Vec<String> {
        self.declaring(urn)
            .into_iter()
            .filter(|copy| matches!(copy.source, CartridgeSource::Bundle))
            .map(|copy| format!("{} {}", copy.id, copy.version))
            .collect()
    }

    /// The installed cartridges that declare `urn` itself, as `<id> <version>`.
    fn installed_declaring(&self, urn: &capdag::CapUrn) -> Vec<String> {
        self.declaring(urn)
            .into_iter()
            .filter(|copy| !matches!(copy.source, CartridgeSource::Bundle))
            .map(|copy| format!("{} {}", copy.id, copy.version))
            .collect()
    }

    /// The copies that declare `urn` as `info` records them: where each is from,
    /// and whether it is the one a run takes the cap from.
    fn copies_recorded(&self, urn: &capdag::CapUrn) -> Vec<serde_json::Value> {
        let serving = self.serving(urn);
        self.declaring(urn)
            .into_iter()
            .map(|copy| {
                serde_json::json!({
                    "id": copy.id,
                    "version": copy.version,
                    "from": copy.from,
                    "serves": serving.is_some_and(|serving| std::ptr::eq(serving, copy)),
                })
            })
            .collect()
    }

    /// What is said of the other copies of the cartridge that serves `urn`, and
    /// of the copies no run of this capdag uses: a sentence each.
    fn others_said(&self, ctx: &Ctx, urn: &capdag::CapUrn) -> Vec<String> {
        let serving = self.serving(urn);
        self.declaring(urn)
            .into_iter()
            .filter(|copy| match serving {
                Some(serving) => !std::ptr::eq(serving, *copy) && serving.id == copy.id,
                None => true,
            })
            .map(|copy| super::cartridge::unused_said(ctx, copy, serving, "it"))
            .collect()
    }

    /// Where the cartridge that declares `urn` is.
    async fn provider(&self, ctx: &Ctx, urn: &capdag::CapUrn) -> Provider {
        if let Some(copy) = self.serving(urn) {
            return Provider::Here(copy.clone());
        }
        if ctx.offline {
            return Provider::NotLookedUpOffline;
        }
        let store = self
            .store
            .get_or_init(|| async { super::cartridge::manager(ctx).await.map_err(|e| e.problem().to_string()) })
            .await;
        match store {
            Ok(store) => {
                let providers = super::cartridge::chosen_before(store.providers_of(&urn.to_string()).await, &self.outdated);
                match providers.into_iter().next() {
                    Some(id) => match self.outdated.iter().find(|old| old.id == id) {
                        Some(old) => Provider::Outdated(old.clone(), old.update(ctx)),
                        None => Provider::Registry(id),
                    },
                    None => Provider::Nowhere,
                }
            }
            Err(problem) => Provider::Unknown(problem.clone()),
        }
    }
}

/// The fabric's concrete caps that specialize the abstract cap `cap`, by
/// name: those a step that names it can run in its place.
async fn specializations(ctx: &Ctx, registry: &capdag::FabricRegistry, cap: &Cap) -> CliResult<Vec<(String, Cap)>> {
    let mut found: Vec<(String, Cap)> = ctx
        .fabric_caps(registry)
        .await?
        .into_iter()
        .filter(|concrete| !concrete.is_abstract() && concrete.urn.specializes(&cap.urn))
        .map(|concrete| Ok((names::cap(registry, &concrete)?, concrete)))
        .collect::<CliResult<_>>()?;
    found.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(found)
}

async fn show_cap(ctx: &Ctx, registry: &capdag::FabricRegistry, cap: &Cap) -> CliResult<()> {
    let alias = names::cap(registry, cap)?;
    let cartridges = Cartridges::read(ctx).await?;
    let specialized_by = if cap.is_abstract() { Some(specializations(ctx, registry, cap).await?) } else { None };
    if ctx.term.json {
        // The definition is written as the fabric publishes it, its fields in
        // their declared order: cartridges' builds embed it as it is.
        let definition = serde_json::to_string(cap)
            .map_err(|e| CliError::failed(format!("{alias} could not be written as JSON")).context(e.to_string()).ours())?;
        // What the cap is held with: the definition of each shape of every
        // media URN it names, as the registry holds them at the manifest's
        // versions. A cartridge embeds them beside the cap.
        let held_with = registry
            .media_defs_held_with(cap)
            .map_err(|e| CliError::failed(format!("the media definitions {alias} is held with are not at hand"))
                .context(e.to_string())
                .hint("connect, then run `capdag cache refresh`"))?;
        let media = serde_json::to_string(&held_with)
            .map_err(|e| CliError::failed(format!("{alias}'s media definitions could not be written as JSON")).context(e.to_string()).ours())?;
        let mut head = serde_json::json!({
            "type": "cap",
            "alias": alias,
            "urn": cap.urn.to_string(),
            "bundled": cartridges.bundled_declaring(&cap.urn),
            "installed": cartridges.installed_declaring(&cap.urn),
            "copies": cartridges.copies_recorded(&cap.urn),
        });
        if let Some(specialized_by) = &specialized_by {
            head["specialized_by"] = specialized_by
                .iter()
                .map(|(name, concrete)| {
                    serde_json::json!({
                        "alias": name,
                        "urn": concrete.urn.to_string(),
                        "bundled": cartridges.bundled_declaring(&concrete.urn),
                        "installed": cartridges.installed_declaring(&concrete.urn),
                    })
                })
                .collect();
        }
        let head = head.to_string();
        let record = format!("{},\"definition\":{definition},\"media\":{media}}}", head.trim_end_matches('}'));
        super::term::emit_line(&record);
        return Ok(());
    }
    let unnamed = names::Unnamed::default();
    let media = |urn: &str| unnamed.name(names::media_urn(registry, urn), urn);
    let interface = InterfaceNames { cap: alias.clone(), media: &media, urns: ctx.term.verbosity >= 1 };
    let text = render_cap_interface(cap, &interface)
        .map_err(|e| CliError::failed(format!("{alias} could not be shown")).context(e).ours())?;
    unnamed.check()?;
    out!("{text}");
    if let Some(description) = cap.cap_description.as_deref().filter(|d| !d.trim().is_empty()) {
        outln!("\n{}", description.trim());
    }
    let default_model = cap
        .default_model_spec()
        .map_err(|e| CliError::failed(format!("{alias} could not be shown")).context(e.to_string()).ours())?;
    if let Some(model) = default_model {
        let option = cap
            .model_spec_arg()
            .map_err(|e| CliError::failed(format!("{alias} could not be shown")).context(e.to_string()).ours())?
            .map(|arg| arg.name.clone())
            .unwrap_or_default();
        outln!("\nRuns a model: {model} by default; another is written in the machine as {option}=\"<spec>\"");
    }
    outln!();
    match &specialized_by {
        None => {
            outln!("{}", cartridges.provider(ctx, &cap.urn).await.sentence());
            for said in cartridges.others_said(ctx, &cap.urn) {
                outln!("{said}");
            }
        }
        // An abstract cap is never a cartridge's: each call of a step that
        // names it runs the concrete cap that specializes it for what the
        // step is sent, from that cap's cartridge.
        Some(specialized_by) if specialized_by.is_empty() => {
            outln!("Abstract: no concrete capability specializes it, so a step that names it cannot run.")
        }
        Some(specialized_by) => {
            outln!(
                "Abstract: a step that names it runs the concrete capability that specializes it for what the step is sent. Its {} concrete capabilit{}:",
                specialized_by.len(),
                if specialized_by.len() == 1 { "y" } else { "ies" }
            );
            for (name, concrete) in specialized_by {
                outln!("  {name} — {}", cartridges.provider(ctx, &concrete.urn).await.sentence());
            }
        }
    }
    let machine = names::one_step_machine(registry, cap)
        .map_err(|e| CliError::failed(format!("the machine of {alias}'s one step could not be written")).context(e).ours())?;
    let input = if machine.starts_with("[()") { "" } else { " <input>" };
    outln!("\nRun it as a machine of one step:\n  capdag run {}{input} -o <dir>", super::shell_word(&machine));
    Ok(())
}

async fn show_media(ctx: &Ctx, registry: &capdag::FabricRegistry, media: &capdag::MediaUrn) -> CliResult<()> {
    let alias = names::media(registry, media)?;
    let def = registry
        .get_media_def(&media.to_string())
        .await
        .map_err(|e| super::ctx::registry_failure(e).with_context(format!("the media type {alias} could not be read")))?;
    let caps = ctx.fabric_caps(registry).await?;
    let takes: Vec<String> = caps
        .iter()
        .filter(|cap| !cap.aliases.is_empty())
        .filter(|cap| cap.urn.in_media_urn().is_ok_and(|input| media.conforms_to(&input)))
        .map(|cap| names::cap(registry, cap))
        .collect::<CliResult<_>>()?;
    // A device family this release withholds is a type of the fabric like any
    // other, and nothing here runs on it.
    let withheld = capdag::capture::withheld(media);
    if ctx.term.json {
        let mut record = serde_json::json!({
            "type": "media",
            "alias": alias,
            "title": def.title,
            "urn": def.urn,
            "extensions": def.extensions,
            "taken_by": takes,
        });
        if let Some(why) = withheld {
            record["withheld"] = why.into();
        }
        emit_record(&record);
        return Ok(());
    }
    outln!("{alias} — {}", def.title);
    outln!("{}", ctx.term.style.dim(&def.urn));
    if !def.extensions.is_empty() {
        outln!("Files: .{}", def.extensions.join(", ."));
    }
    if let Some(description) = def.description.as_deref().filter(|d| !d.trim().is_empty()) {
        outln!("\n{}", description.trim());
    }
    if let Some(why) = withheld {
        outln!("\nNothing runs on it: {why}.");
        return Ok(());
    }
    if takes.is_empty() {
        outln!("\nNo capability takes it.");
    } else {
        outln!("\nTaken by {} capabilit{}: {}", takes.len(), if takes.len() == 1 { "y" } else { "ies" }, takes.join(", "));
        outln!("\nWhat a file of it can become: capdag run <file> --dry-run");
    }
    Ok(())
}
