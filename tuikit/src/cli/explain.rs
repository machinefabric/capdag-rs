//! `capdag run <machine> --explain`: the machine shown — its inputs, its
//! steps in alias form, its outputs and the options it leaves to the run —
//! or what is wrong with it and where. The commands that show a machine
//! (`graph`, `view`, `edit`) name and resolve it the same way.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::ctx::Ctx;
use super::error::{working_directory_unreadable, CliError, CliResult, Exit, Unhinted};
use super::formal::{self as f, index, nat};
use super::inspect::Inspection;
use super::line::{Extras, MachineEntry, MachineFacts, PlanningFlags, Resolved, RunState, Tables, World};
use super::names;
use super::term::{emit_record, outln};
use capdag::fabric::registry::FabricRegistry;
use capdag::machine::mistake::{self, Mistake};
use capdag::machine::{MachineAbstractionError, MachineParseError, MachineSyntaxError};
use capdag::orchestrator::machine_plan::ResolvedNotation;
use capdag::orchestrator::ParseOrchestrationError;

/// A machine named on a line that shows it: a file, or written inline when
/// it starts with `[`.
pub fn machine_entry(tables: &mut Tables, given: &str) -> f::Written {
    let inline = given.starts_with('[');
    let entry = if inline { MachineEntry::Inline(given.to_string()) } else { MachineEntry::File(PathBuf::from(given)) };
    f::Written { base: nat(tables.add_machine(entry)), inline }
}

/// A world of one machine named for showing, for `graph`, `view` and
/// `edit`.
pub async fn showing_world<'a>(ctx: &'a Ctx, given: &str) -> CliResult<(World<'a>, f::Written)> {
    let registry = ctx.registry().await?;
    let mut tables = Tables::default();
    let m = machine_entry(&mut tables, given);
    let inspection = Inspection::new(ctx, super::run::inspection_runtime(ctx, &registry).await?, registry.clone());
    let mut world = World::new(ctx, registry, inspection, tables, Extras::default(), PlanningFlags::default());
    world.learn_clues().await?;
    Ok((world, m))
}

/// The verdict of a command that shows a machine, said: the machine is not
/// there, or does not resolve.
pub fn showing_error(world: &World<'_>, m: &f::Written, verdict: &f::CliVerdict) -> CliError {
    let base = index(&m.base);
    match verdict {
        f::CliVerdict::Is { v: f::Verdict::Unresolved } => match world.machine(base) {
            Some(MachineFacts::Unresolved(error)) => super::say::with_exit(error.clone(), verdict),
            _ => super::say::with_exit(CliError::failed("the machine does not resolve").ours(), verdict),
        },
        f::CliVerdict::Refused { r: f::CliRefusal::Line { r: f::Refusal::NoSuchMachine } } => super::say::with_exit(
            CliError::usage(format!(
                "{}: {}",
                world.tables.machines[base].shown(),
                f::refusal::says(f::Refusal::NoSuchMachine)
            ))
            .hint(NO_SUCH_MACHINE_HINT),
            verdict,
        ),
        f::CliVerdict::Refused { r: f::CliRefusal::Line { r: f::Refusal::NearMachine } } => {
            super::say::with_exit(super::say::near_machine(world, base), verdict)
        }
        f::CliVerdict::Refused { r: f::CliRefusal::Line { r: f::Refusal::BracketlessMachine } } => super::say::with_exit(
            super::say::bracketless(
                world.ctx,
                &world.tables.machines[base].shown(),
                &f::refusal::says(f::Refusal::BracketlessMachine),
            ),
            verdict,
        ),
        other => super::ends(world.ctx, other)
            .unwrap_or_else(|| CliError::failed("a machine was shown, and said to have failed").ours()),
    }
}

/// What a machine file that is not there is answered with: the line that
/// writes one.
pub const NO_SUCH_MACHINE_HINT: &str = "write one: capdag run <files> --to <type> --dry-run > <file>.machine";

/// `capdag run <machine> --explain`: the line is the machine alone, or it is
/// refused; the machine is shown when it resolves, and what is wrong with it
/// is said when it does not.
pub async fn explain(ctx: &Ctx, world: &mut World<'_>, state: &RunState, planning_flags: bool) -> CliResult<Exit> {
    let line = state.line.clone();
    let cli_world = ctx.cli_world(false);
    let globals = ctx.globals();
    let verdict = world
        .settle(&[], |w| {
            f::cli(
                cli_world.clone(),
                f::Invocation::Command {
                    g: globals.clone(),
                    c: f::Command::Run { l: line.clone(), planning_flags, mode: f::RunMode::Explain, w },
                },
            )
        })
        .await?;
    match (&verdict, &state.line.machine) {
        (f::CliVerdict::Is { v: f::Verdict::Answers }, Some(m)) => {
            let base = index(&m.base);
            let resolved = world.machine(base).and_then(MachineFacts::resolved).expect("a machine shown resolves");
            show(ctx, &world.registry, &world.tables.machines[base], resolved)?;
            Ok(Exit::Ok)
        }
        (f::CliVerdict::Is { v: f::Verdict::Unresolved }, Some(m))
        | (f::CliVerdict::Refused { r: f::CliRefusal::Line { r: f::Refusal::NoSuchMachine } }, Some(m))
        | (f::CliVerdict::Refused { r: f::CliRefusal::Line { r: f::Refusal::BracketlessMachine } }, Some(m))
        | (f::CliVerdict::Refused { r: f::CliRefusal::Line { r: f::Refusal::NearMachine } }, Some(m)) => {
            Err(showing_error(world, m, &verdict))
        }
        _ => Err(super::say::line_verdict_error(ctx, world, state, &[], &verdict).await),
    }
}

/// Why a machine does not resolve: a name the fabric does not define (which a
/// dev cartridge may), a text that does not read as a machine, or anything
/// else. What to do about the first two is known where the machine was given.
pub enum Unresolved {
    /// A step is no capability. Where the machine also gives one of its values
    /// that name, `misplaced` says so, for a name near no capability.
    UndefinedAlias { alias: String, error: Unhinted, misplaced: Option<Unhinted> },
    Unreadable(Mistake),
    Other(CliError),
}

/// Resolve a machine's notation against the fabric, or say what is wrong and
/// where. `declared` names the caps of dev cartridges the machine uses, ahead
/// of it. Machines it includes are read relative to its file, or to the
/// working directory for one written inline.
pub async fn resolve_notation(
    registry: &Arc<FabricRegistry>,
    path: Option<&Path>,
    declared: &str,
    notation: &str,
) -> Result<ResolvedNotation, Unresolved> {
    let shown = path.map(|p| p.display().to_string()).unwrap_or_else(|| "the machine".to_string());
    // What is wrong with the text is said of the text as it was given, so a
    // place in it is a place the person can find.
    if let Some(mistake) = mistake::find(notation) {
        return Err(Unresolved::Unreadable(mistake));
    }
    let working = std::env::current_dir().map_err(|e| {
        Unresolved::Other(working_directory_unreadable(&e))
    })?;
    let id = match path {
        Some(path) => Some(capdag::FileMachineSource::id_of(path).map_err(|e| {
            Unresolved::Other(super::error::machine_path_unusable(path, e))
        })?),
        None => None,
    };
    let machines = capdag::FileMachineSource::new(working);
    let whole = format!("{declared}{notation}");
    // Parsed first on its own, so a mistake in it is told by what it is — a
    // name that is no capability, an option a step does not have — not by
    // the message it would be flattened into.
    if let Err(error) = capdag::machine::parse_machine_with_sources_async(&whole, registry, &machines, id.as_deref()).await
    {
        return Err(not_a_machine(registry, path, notation, &error));
    }
    ResolvedNotation::resolve_from(&whole, registry.clone(), &machines, id.as_deref()).await.map_err(|e| {
        Unresolved::Other(unrunnable(registry, &shown, e))
    })
}

/// A machine that reads, and that is none: what is wrong, each step and type
/// by its short name. What a name that is no capability was meant to be is
/// said where the machine was written (`line::resolve_entry`).
fn not_a_machine(registry: &FabricRegistry, path: Option<&Path>, notation: &str, error: &MachineParseError) -> Unresolved {
    let unnamed = names::Unnamed::default();
    let said = error.said(&|urn| unnamed.name(names::urn(registry, urn), urn));
    if let MachineParseError::Syntax(MachineSyntaxError::UndefinedAlias { alias }) = error {
        // An included machine's step is in another text: it has no place in
        // this one.
        let at = mistake::step_named(notation, alias);
        let placed = |problem: &str| match at {
            Some((at, _)) => in_lines(problem).context(mistake::place(notation, at)),
            None => in_lines(problem),
        };
        let misplaced = at.is_some_and(|(_, a_value)| a_value).then(|| {
            placed(&format!("{alias} is a value of this machine, and stands where a step belongs: [input -> step -> output]"))
        });
        return Unresolved::UndefinedAlias { alias: alias.clone(), error: placed(&said), misplaced };
    }
    if let MachineParseError::Syntax(MachineSyntaxError::AliasNotACap { alias, .. }) = error {
        let mut refused = in_lines(&said);
        if let Some((at, _)) = mistake::step_named(notation, alias) {
            refused = refused.context(mistake::place(notation, at));
        }
        return Unresolved::Other(unnamed.said_in(refused.hint(format!("find the step you mean: capdag caps {alias}"))));
    }
    if let MachineParseError::Resolution(MachineAbstractionError::DefinitionUnavailable { error, .. }) = error {
        let why = super::ctx::registry_failure(error.clone());
        return Unresolved::Other(in_lines(&said).hint(why.hint().unwrap_or(NOTATION_HINT)));
    }
    let hint = match error {
        MachineParseError::Resolution(MachineAbstractionError::InvalidIncludedMachine { reference, .. }) => {
            format!("put it right in {reference}")
        }
        MachineParseError::Resolution(error) => match error.step() {
            Some(step) => {
                let info = format!("see what the step takes and gives: capdag info {}", unnamed.name(names::urn(registry, step), step));
                match path {
                    Some(path) => format!("{info}; then put it right in {}", path.display()),
                    None => info,
                }
            }
            None => NOTATION_HINT.to_string(),
        },
        MachineParseError::Syntax(_) => NOTATION_HINT.to_string(),
    };
    Unresolved::Other(unnamed.said_in(in_lines(&said).hint(hint)))
}

/// What a library's error says, as an error of a command: its first line is
/// what is wrong, and the rest, which shows the place, comes under it.
fn in_lines(said: &str) -> Unhinted {
    let mut lines = said.lines();
    let mut error = CliError::failed(lines.next().unwrap_or_default());
    let rest: Vec<&str> = lines.collect();
    if !rest.is_empty() {
        error = error.context(rest.join("\n"));
    }
    error
}

/// Where how a machine is written is said.
pub const NOTATION_HINT: &str =
    "how a machine is written: https://machinefabric.com/capdag/docs/09-machine-notation/";

/// A mistake in the text of a machine, said: what is wrong, the line with a
/// mark under the place, and what to write. For a machine on the line, that
/// is the line as it should be; for one in a file, the statement as it should
/// read, and where.
pub fn mistaken(ctx: &Ctx, entry: &MachineEntry, notation: &str, mistake: &Mistake) -> CliError {
    let mut error = CliError::failed(mistake.said.clone()).context(mistake::place(notation, mistake.at));
    if let (MachineEntry::Inline(written), Some(corrected)) = (entry, &mistake.corrected) {
        let line = super::Retyped::of(&ctx.argv).replacing(written, corrected).line();
        return error.hint(format!("write it so: {line}"));
    }
    if let Some(reads) = &mistake.reads {
        error = error.context(format!("it should read: {reads}"));
    } else if let Some(form) = mistake.form {
        error = error.context(form);
    }
    match entry {
        MachineEntry::File(path) => {
            let line = notation[..mistake.at].lines().count().max(1);
            let line = if notation[..mistake.at].ends_with(['\n', '\r']) { line + 1 } else { line };
            let fix = format!("put it right in {}, line {line}", path.display());
            error.hint(if mistake.reads.is_some() { fix } else { format!("{fix}; {NOTATION_HINT}") })
        }
        MachineEntry::Inline(_) => error.hint(NOTATION_HINT),
    }
}

/// A machine that reads as one, and that cannot be run.
pub fn unrunnable(registry: &FabricRegistry, shown: &str, error: ParseOrchestrationError) -> CliError {
    let unnamed = names::Unnamed::default();
    let name = |urn: &str| unnamed.name(names::urn(registry, urn), urn);
    let said = match &error {
        ParseOrchestrationError::CapNotFound { cap_urn } => format!("there is no capability {}", name(cap_urn)),
        ParseOrchestrationError::DefinitionUnavailable { urn, error } => {
            format!("the definition of {} could not be read from the fabric: {error}", name(urn))
        }
        ParseOrchestrationError::NotADag { .. } => {
            "its steps go round in a circle: one waits for what comes after it".to_string()
        }
        ParseOrchestrationError::MachineSyntaxParseFailed(said) => said.clone(),
        ParseOrchestrationError::InvalidGraph { message } => message.clone(),
    };
    unnamed.said_in(
        CliError::failed(format!("{shown} cannot be run: {said}"))
            .hint("see what a step takes and gives, by the name the machine gives it: capdag info <step>"),
    )
}

/// A machine, shown: its inputs, its steps in alias form, its outputs, and
/// the options it leaves to the run, as `--arg` gives them.
pub fn show(ctx: &Ctx, registry: &Arc<FabricRegistry>, entry: &MachineEntry, resolved: &Resolved) -> CliResult<()> {
    let shown = entry.shown();
    let aliased = names::resolved(&resolved.resolution)
        .map_err(|e| CliError::failed(format!("{shown} could not be written in alias form")).context(e).ours())?;
    let option_names: Vec<String> = (0..resolved.options.len()).map(|j| resolved.flag_name(j)).collect();
    let input_media = resolved.inputs.iter().map(|i| names::media(registry, &i.media_urn)).collect::<CliResult<Vec<_>>>()?;
    let output_media = resolved.outputs.iter().map(|o| names::media(registry, &o.media_urn)).collect::<CliResult<Vec<_>>>()?;
    let option_media =
        resolved.options.iter().map(|o| names::media_urn(registry, &o.media_urn)).collect::<CliResult<Vec<_>>>()?;
    if ctx.term.json {
        emit_record(&serde_json::json!({
            "type": "machine",
            "file": match entry { MachineEntry::File(path) => Some(path.display().to_string()), MachineEntry::Inline(_) => None },
            "notation": aliased,
            "canonical": resolved.resolution.machine().to_machine_notation().ok(),
            "strands": resolved.resolution.strand_count(),
            "steps": resolved.resolution.machine().strands().iter().map(|strand| strand.edges().len()).sum::<usize>(),
            "inputs": resolved.inputs.iter().zip(&input_media).map(|(i, media)| serde_json::json!({
                "name": i.name, "media": media, "urn": i.media_urn.to_string(), "strand": i.strand,
            })).collect::<Vec<_>>(),
            "outputs": resolved.outputs.iter().zip(&output_media).map(|(o, media)| serde_json::json!({
                "name": o.name, "media": media, "urn": o.media_urn.to_string(), "strand": o.strand,
            })).collect::<Vec<_>>(),
            "options": resolved.options.iter().zip(&option_names).zip(&option_media).map(|((o, flag), media)| serde_json::json!({
                "arg": flag, "step": o.step, "name": o.name, "media": media,
                "urn": o.media_urn, "values": o.allowed, "description": o.description,
            })).collect::<Vec<_>>(),
        }));
        return Ok(());
    }
    let style = &ctx.term.style;
    outln!("{} {}", style.good("✓"), style.name(&shown));
    let anchor = |(a, media): (&capdag::orchestrator::machine_plan::MachineAnchor, &String)| {
        let mut line = format!("{} ({media})", a.name);
        if ctx.term.verbosity >= 1 {
            line.push_str(&format!("  {}", style.dim(&a.media_urn.to_string())));
        }
        line
    };
    let listed = |anchors: &[capdag::orchestrator::machine_plan::MachineAnchor], media: &[String]| {
        if anchors.is_empty() {
            "none".to_string()
        } else {
            anchors.iter().zip(media).map(anchor).collect::<Vec<_>>().join(", ")
        }
    };
    outln!("  inputs:  {}", listed(&resolved.inputs, &input_media));
    outln!("  outputs: {}", listed(&resolved.outputs, &output_media));
    if !resolved.options.is_empty() {
        outln!("  left to the run:");
        for (option, flag) in resolved.options.iter().zip(&option_names) {
            let values = option.allowed.as_ref().map(|values| format!("one of {}", values.join(", ")));
            let about: Vec<String> = option.purpose().into_iter().chain(values).collect();
            let about = if about.is_empty() { String::new() } else { format!("  {}", about.join(": ")) };
            outln!("    --arg {flag}={}{about}", super::ask::stands_for(option)?);
        }
    }
    outln!();
    for line in aliased.lines() {
        outln!("  {line}");
    }
    if ctx.term.verbosity >= 1 {
        if let Ok(canonical) = resolved.resolution.machine().to_machine_notation() {
            outln!("\n  canonical: {}", style.dim(&canonical));
        }
    }
    let example: String = resolved.inputs.iter().map(|i| format!(" <{}>", i.name)).collect();
    outln!("\nRun it: capdag run {}{example}", super::shell_word(&entry.argument()));
    Ok(())
}

/// The state of a line that gives nothing but its machine: what a command
/// that shows a machine says its verdict with.
pub fn showing_state(m: &f::Written) -> super::line::RunState {
    super::line::RunState {
        line: f::RunLine { machine: Some(m.clone()), ..f::no_run_line() },
        texts: Vec::new(),
        arg_values: Vec::new(),
        unknown_inputs: Vec::new(),
        unknown_options: Vec::new(),
    }
}
