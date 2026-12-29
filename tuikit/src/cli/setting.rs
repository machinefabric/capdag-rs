//! `capdag setting list | set | unset`: values set once, given to every step
//! that takes them.
//!
//! A setting is an argument a capability takes with a default, other than its
//! main input (`Cap::setting_args`), and is one setting for each media type:
//! every capability that takes an argument of that type takes the one value.
//! A value set is kept on this machine (the host's settings file) and given
//! to every step of every run whose capability takes the setting and that
//! nothing else gives a value: the machine binds no constant or wire to it,
//! and the line gives it no `--arg`. Left unset, the capability's default
//! holds.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Arc;

use capdag::cap::validation::InputValidator;
use capdag::orchestrator::cli_session::PlannedStrand;
use capdag::planner::{ArgumentResolution, ExecutionNodeType, MachinePlanBuilder};
use capdag::{Cap, CapArg, FabricRegistry, MediaUrn};

use super::ctx::{self, Ctx};
use super::error::{then_report, unwritable, CliError, CliResult, Exit};
use super::formal as f;
use super::names;
use super::term::{emit_record, outln};

#[derive(Debug, clap::Subcommand)]
pub enum Command {
    /// Every setting the fabric's capabilities take, and the value each has here
    #[command(after_help = "Examples:\n  capdag setting list\n  capdag setting list --json")]
    List,
    /// Set a setting once: every run gives it to each step that takes it
    #[command(after_help = "Examples:\n  \
        capdag setting set sec-contact 'Jane Doe jane@example.com'\n  \
        capdag setting set 'media:enc=utf8;sec-contact' 'Jane Doe jane@example.com'\n\n\
        A setting is named by the name its capabilities give the argument, or by its media\n\
        type's URN where several settings share a name. A machine that writes a value for\n\
        the argument, and --arg on a run, still give that run their own.")]
    Set {
        /// The setting: its name, or its media type's URN
        #[arg(value_name = "NAME")]
        name: String,
        /// Its value
        #[arg(value_name = "VALUE")]
        value: String,
    },
    /// Unset a setting: the capabilities' own default holds again
    #[command(after_help = "Examples:\n  capdag setting unset sec-contact")]
    Unset {
        /// The setting: its name, or its media type's URN
        #[arg(value_name = "NAME")]
        name: String,
    },
}

/// The command as the model knows it, before its own facts are known.
pub fn placeholder(command: &Command) -> f::Command {
    match command {
        Command::List => f::Command::SettingList,
        Command::Set { .. } => f::Command::SettingSet { found: f::Choices::One, valid: true },
        Command::Unset { .. } => f::Command::SettingUnset { found: f::Choices::One },
    }
}

pub async fn setting(ctx: &Ctx, command: Command) -> CliResult<Exit> {
    match command {
        Command::List => list(ctx).await,
        Command::Set { name, value } => set(ctx, &name, &value).await,
        Command::Unset { name } => unset(ctx, &name).await,
    }
}

// =============================================================================
// The fabric's settings
// =============================================================================

/// One setting of the fabric: a media type some capabilities take as a
/// setting, with the names they give the argument and the default each
/// declares.
struct Setting {
    media: MediaUrn,
    /// The names the capabilities give the argument, each once, sorted.
    names: Vec<String>,
    /// Each capability that takes it, and its argument.
    takers: Vec<(Cap, CapArg)>,
}

impl Setting {
    fn name(&self) -> &str {
        &self.names[0]
    }
}

/// Every setting the fabric's capabilities take, one per media type, by name.
async fn fabric_settings(ctx: &Ctx, registry: &FabricRegistry) -> CliResult<Vec<Setting>> {
    let mut settings: Vec<Setting> = Vec::new();
    for cap in ctx.fabric_caps(registry).await? {
        for arg in cap.setting_args() {
            let media = MediaUrn::from_string(&arg.media_urn).map_err(|e| {
                CliError::failed(format!("the capability {} takes a setting of no media type", cap.urn_string()))
                    .context(format!("'{}': {e}", arg.media_urn))
                    .ours()
            })?;
            match settings.iter_mut().find(|s| s.media.is_equivalent(&media)) {
                Some(setting) => {
                    if !setting.names.contains(&arg.name) {
                        setting.names.push(arg.name.clone());
                        setting.names.sort();
                    }
                    setting.takers.push((cap.clone(), arg.clone()));
                }
                None => settings.push(Setting { media, names: vec![arg.name.clone()], takers: vec![(cap.clone(), arg.clone())] }),
            }
        }
    }
    settings.sort_by(|a, b| a.name().cmp(b.name()).then_with(|| a.media.to_string().cmp(&b.media.to_string())));
    Ok(settings)
}

/// The settings `word` names: those an argument of that name is, or the one
/// of that media type when it is a media URN.
fn named<'a>(settings: &'a [Setting], word: &str) -> Vec<&'a Setting> {
    let media = MediaUrn::from_string(word).ok();
    settings
        .iter()
        .filter(|s| s.names.iter().any(|n| n == word) || media.as_ref().is_some_and(|m| m.is_equivalent(&s.media)))
        .collect()
}

/// A name that is no setting's, or the name of several: refused as the model
/// says, naming what is there to name.
fn not_one(ctx: &Ctx, word: &str, found: &[&Setting], verdict: &f::CliVerdict) -> CliError {
    let f::CliVerdict::Refused { r } = verdict else {
        return super::ends(ctx, verdict).unwrap_or_else(|| CliError::failed("a setting's name came to nothing").ours());
    };
    let mut error = CliError::usage(format!("'{word}': {}", f::says(r)));
    if found.len() > 1 {
        error = error.context(format!(
            "it names {}",
            found.iter().map(|s| format!("'{}'", s.media)).collect::<Vec<_>>().join(", ")
        ));
    }
    let typed = super::Retyped::of(&ctx.argv);
    let fixes: Vec<String> = found.iter().map(|s| typed.clone().replacing(word, &s.media.to_string()).line()).collect();
    let error = error.hint(if fixes.is_empty() { super::say::next_step(&ctx.argv, r) } else { fixes.join("; or ") });
    super::say::with_exit(error, verdict)
}

// =============================================================================
// The values kept on this machine
// =============================================================================

/// The settings set on this machine: each media type's value, as text, as a
/// value given with `--arg` is.
#[derive(Debug, Default)]
struct Kept {
    values: Vec<(MediaUrn, String)>,
}

impl Kept {
    /// The settings kept in `path`; none when there is no such file.
    fn read(path: &Path) -> CliResult<Self> {
        let unreadable = |detail: String| {
            CliError::failed(format!("the settings in {} could not be read", path.display()))
                .context(detail)
                .hint(format!("remove {}, then set them again: capdag setting set <name> <value>", path.display()))
        };
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(unreadable(e.to_string())),
        };
        let held: BTreeMap<String, String> = serde_json::from_str(&text).map_err(|e| unreadable(e.to_string()))?;
        let mut values = Vec::with_capacity(held.len());
        for (urn, value) in held {
            let media = MediaUrn::from_string(&urn).map_err(|e| unreadable(format!("'{urn}' is no media URN: {e}")))?;
            values.push((media, value));
        }
        Ok(Self { values })
    }

    /// Keep these settings in `path`: written whole beside it, then put in
    /// its place, so a write that fails leaves the settings as they were.
    fn write(&self, path: &Path) -> CliResult<()> {
        let failed = |e: std::io::Error| {
            unwritable(format!("the settings could not be written to {}", path.display()), path, &e)
        };
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(failed)?;
        }
        let held: BTreeMap<String, &str> = self.values.iter().map(|(m, v)| (m.to_string(), v.as_str())).collect();
        let text = serde_json::to_string_pretty(&held).expect("a map of strings is JSON");
        let staged = path.with_extension("json.new");
        std::fs::write(&staged, format!("{text}\n")).map_err(failed)?;
        std::fs::rename(&staged, path).map_err(failed)
    }

    /// The value set for a media type.
    fn value_of(&self, media: &MediaUrn) -> Option<&str> {
        self.values.iter().find(|(m, _)| m.is_equivalent(media)).map(|(_, v)| v.as_str())
    }

    fn set(&mut self, media: &MediaUrn, value: &str) {
        self.unset(media);
        self.values.push((media.clone(), value.to_string()));
    }

    /// Unset a media type's value: whether one was set.
    fn unset(&mut self, media: &MediaUrn) -> bool {
        let before = self.values.len();
        self.values.retain(|(m, _)| !m.is_equivalent(media));
        self.values.len() != before
    }

    fn is_empty(&self) -> bool {
        self.values.is_empty()
    }
}

fn kept(ctx: &Ctx) -> CliResult<(std::path::PathBuf, Kept)> {
    let path = ctx.host.settings_file().map_err(|e| ctx::host_failure("the settings could not be found", e, then_report("run the command again")))?;
    let kept = Kept::read(&path)?;
    Ok((path, kept))
}

// =============================================================================
// The commands
// =============================================================================

async fn list(ctx: &Ctx) -> CliResult<Exit> {
    if let Some(error) = super::ends(ctx, &ctx.decide(f::Command::SettingList, false)) {
        return Err(error);
    }
    let registry = ctx.registry().await?;
    let settings = fabric_settings(ctx, &registry).await?;
    let (_, kept) = kept(ctx)?;
    let mut rows = Vec::with_capacity(settings.len());
    for setting in &settings {
        let mut caps = Vec::with_capacity(setting.takers.len());
        for (cap, _) in &setting.takers {
            caps.push(names::cap(&registry, cap)?);
        }
        caps.sort();
        caps.dedup();
        let defaults: Vec<serde_json::Value> = {
            let mut d: Vec<serde_json::Value> = Vec::new();
            for (_, arg) in &setting.takers {
                let value = arg.default_value.clone().expect("a setting argument has a default");
                if !d.contains(&value) {
                    d.push(value);
                }
            }
            d
        };
        rows.push(serde_json::json!({
            "type": "setting",
            "name": setting.name(),
            "names": setting.names,
            "media_urn": setting.media.to_string(),
            "value": kept.value_of(&setting.media),
            "defaults": defaults,
            "caps": caps,
        }));
    }
    if ctx.term.json {
        for row in &rows {
            emit_record(row);
        }
        return Ok(Exit::Ok);
    }
    if rows.is_empty() {
        outln!("The fabric's capabilities take no setting.");
        return Ok(Exit::Ok);
    }
    let style = &ctx.term.style;
    for row in &rows {
        let value = match row["value"].as_str() {
            Some(value) => format!("= {value}"),
            None => {
                let defaults: Vec<String> = row["defaults"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|d| match d.as_str() {
                        Some(s) => format!("{s:?}"),
                        None => d.to_string(),
                    })
                    .collect();
                style.dim(&format!("not set (default {})", defaults.join(" or ")))
            }
        };
        outln!("{} {}", style.name(row["name"].as_str().unwrap_or("")), value);
        outln!("  {}", row["media_urn"].as_str().unwrap_or(""));
        let caps: Vec<&str> = row["caps"].as_array().into_iter().flatten().filter_map(|c| c.as_str()).collect();
        outln!("  taken by {}", caps.join(", "));
    }
    Ok(Exit::Ok)
}

/// The value `text` is, held to a setting's media type as an argument's value
/// is: a number for a numeric type, `true` or `false` for a boolean one, and
/// text otherwise. A value of no such shape is none of the setting's.
fn typed_value(media: &MediaUrn, text: &str) -> Option<serde_json::Value> {
    if media.is_numeric() {
        match serde_json::from_str::<serde_json::Value>(text.trim()) {
            Ok(number @ serde_json::Value::Number(_)) => Some(number),
            _ => None,
        }
    } else if media.is_bool() {
        match text.trim() {
            "true" => Some(serde_json::Value::Bool(true)),
            "false" => Some(serde_json::Value::Bool(false)),
            _ => None,
        }
    } else {
        Some(serde_json::Value::String(text.to_string()))
    }
}

async fn set(ctx: &Ctx, word: &str, value: &str) -> CliResult<Exit> {
    let registry = ctx.registry().await?;
    let settings = fabric_settings(ctx, &registry).await?;
    let found = named(&settings, word);
    let choices = f::choices::of_count(f::nat(found.len()));
    let (valid, refusal) = match found.as_slice() {
        [setting] => {
            let (cap, arg) = &setting.takers[0];
            match typed_value(&setting.media, value) {
                None => (false, Some(format!("'{}' takes a value of {}, and '{value}' is none", setting.name(), setting.media))),
                Some(typed) => match InputValidator::new(registry.clone()).validate_single_argument(cap, arg, &typed).await {
                    Ok(()) => (true, None),
                    Err(e) => (false, Some(e.to_string())),
                },
            }
        }
        _ => (true, None),
    };
    let verdict = ctx.decide(f::Command::SettingSet { found: choices, valid }, false);
    let [setting] = found.as_slice() else {
        return Err(not_one(ctx, word, &found, &verdict));
    };
    if let f::CliVerdict::Refused { r: r @ f::CliRefusal::NotASettingValue } = &verdict {
        let mut error = CliError::usage(format!("'{word}': {}", f::says(r)));
        if let Some(why) = refusal {
            error = error.context(why);
        }
        let takes = super::offer(ctx, &["info", &setting.media.to_string()]);
        return Err(super::say::with_exit(error.hint(format!("see what it takes: {takes}")), &verdict));
    }
    if let Some(error) = super::ends(ctx, &verdict) {
        return Err(error);
    }
    let (path, mut kept) = kept(ctx)?;
    kept.set(&setting.media, value);
    kept.write(&path)?;
    if ctx.term.json {
        emit_record(&serde_json::json!({
            "type": "setting",
            "name": setting.name(),
            "media_urn": setting.media.to_string(),
            "value": value,
        }));
    } else {
        eprintln!("{} is set: every run gives it to each step that takes it", setting.name());
    }
    Ok(Exit::Ok)
}

async fn unset(ctx: &Ctx, word: &str) -> CliResult<Exit> {
    let registry = ctx.registry().await?;
    let settings = fabric_settings(ctx, &registry).await?;
    let found = named(&settings, word);
    let verdict = ctx.decide(f::Command::SettingUnset { found: f::choices::of_count(f::nat(found.len())) }, false);
    let [setting] = found.as_slice() else {
        return Err(not_one(ctx, word, &found, &verdict));
    };
    if let Some(error) = super::ends(ctx, &verdict) {
        return Err(error);
    }
    let (path, mut kept) = kept(ctx)?;
    let was_set = kept.unset(&setting.media);
    if was_set {
        kept.write(&path)?;
    }
    if ctx.term.json {
        emit_record(&serde_json::json!({
            "type": "setting",
            "name": setting.name(),
            "media_urn": setting.media.to_string(),
            "value": serde_json::Value::Null,
        }));
    } else if was_set {
        eprintln!("{} is unset: each capability's default holds", setting.name());
    } else {
        eprintln!("{} was not set: each capability's default holds", setting.name());
    }
    Ok(Exit::Ok)
}

// =============================================================================
// What a run is given
// =============================================================================

/// The value kept on this machine for an argument of the type `media`, which
/// every step that takes one, and is given none, takes.
pub fn kept_for(ctx: &Ctx, media: &MediaUrn) -> CliResult<Option<String>> {
    match ctx.host.settings_file() {
        Ok(path) => Ok(Kept::read(&path)?.value_of(media).map(str::to_string)),
        Err(super::host::HostError::NoHome) => Ok(None),
        Err(e) => Err(ctx::host_failure("the settings could not be found", e, then_report("run the command again"))),
    }
}

/// Give each strand the settings kept on this machine: every step's argument
/// the machine leaves unbound and with a default (`HasDefault`) whose media
/// type has a value set takes that value, unless the line already gives the
/// step one for it.
pub async fn give(ctx: &Ctx, registry: &Arc<FabricRegistry>, strands: &mut [PlannedStrand]) -> CliResult<()> {
    // With no home folder there is nowhere a setting could have been set, so
    // none is; `capdag setting set` says why it cannot keep one.
    let kept = match ctx.host.settings_file() {
        Ok(path) => Kept::read(&path)?,
        Err(super::host::HostError::NoHome) => Kept::default(),
        Err(e) => return Err(ctx::host_failure("the settings could not be found", e, then_report("run the command again"))),
    };
    if kept.is_empty() {
        return Ok(());
    }
    for planned in strands {
        let requirements = MachinePlanBuilder::new(registry.clone())
            .analyze_plan_arguments(&planned.strand.plan)
            .await
            .map_err(|e| CliError::failed("the machine's steps could not be read").context(e.to_string()).hint("connect, run `capdag cache refresh`, then the command again"))?;
        let mut given: HashMap<String, Vec<(String, Vec<u8>)>> = HashMap::new();
        for step in &requirements.steps {
            let node = planned
                .strand
                .plan
                .nodes
                .iter()
                .find(|(_, node)| matches!(&node.node_type, ExecutionNodeType::Cap { token_id, .. } if token_id == &step.token_id))
                .map(|(id, _)| id.clone())
                .ok_or_else(|| CliError::failed(format!("the machine's plan has no step {}", step.token_id.as_str())).ours())?;
            let already = planned.cap_arguments.get(&node).map(Vec::as_slice).unwrap_or_default();
            for slot in step.slots.iter().filter(|slot| slot.resolution == ArgumentResolution::HasDefault) {
                let media = MediaUrn::from_string(&slot.media_urn).map_err(|e| {
                    CliError::failed(format!("the step {} takes an argument of no media type", step.token_id.as_str()))
                        .context(format!("'{}': {e}", slot.media_urn))
                        .ours()
                })?;
                let Some(value) = kept.value_of(&media) else {
                    continue;
                };
                let given_by_line = already
                    .iter()
                    .any(|(urn, _)| MediaUrn::from_string(urn).is_ok_and(|have| have.is_equivalent(&media)));
                if !given_by_line {
                    given.entry(node.clone()).or_default().push((slot.media_urn.clone(), value.as_bytes().to_vec()));
                }
            }
        }
        for (node, values) in given {
            planned.cap_arguments.entry(node).or_default().extend(values);
        }
    }
    Ok(())
}
