//! `capdag run [MACHINE] [INPUT…]`.
//!
//! What runs is always a machine: written inline (`'[doc -> disbind-pdf ->
//! pages]'`) or in a `.machine` file, or planned from the inputs to what
//! `--to` names. A line runs its machine once; an input given several values
//! takes them as one sequence, and the machine decides, step by step, whether
//! a step runs once per item or takes them all.
//!
//! Whatever the line leaves open — what to make, which machine, which input a
//! file goes to, a value for an input or a step option, which cartridge to
//! install — is decided by the model of the command line ([`super::formal`]):
//! at a terminal a person is asked; in a script the command fails, naming the
//! choices and the flag that gives each. A run that settled anything prints
//! the line that runs the same machine again, asking nothing.
//!
//! While the run goes it is shown ([`super::live`]); Ctrl-C stops it (nothing
//! new starts, what started finishes and is written), Ctrl-C again aborts (the
//! cartridges are cancelled and given [`ABORT_GRACE`] to end), and a third
//! Ctrl-C during the grace ends them at once. What each does is the model's
//! decision ([`RunControl`]).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use super::ask::{self, Answered, Choice, Question};
use super::ctx::{self, Ctx};
use super::error::{then_report, CliError, CliResult, Ended, Exit};
use super::formal::{self as f, index, nat};
use super::host::{RunHost, RunSetup};
use super::inputs;
use super::inspect::Inspection;
use super::line::{self, Extras, MachineEntry, MachineFacts, PlanningFlags, RunState, Tables, World};
use super::live::{Key, ProgressChoice, Shower};
use super::names;
use super::watch::Watch;
use super::ways;
use capdag::bifaci::live_feed::{StopInputsError, StopInputsOutcome};
use capdag::fabric::registry::FabricRegistry;
use capdag::orchestrator::executor::DownloadNews;
use capdag::orchestrator::installed::NotUsed;
use capdag::orchestrator::cli_cap::{synthesize_single_cap_notation, SINGLE_CAP_INPUT_NODE};
use capdag::orchestrator::cli_session::{
    EmitTarget, EmittedOutput, PlannedStrand, StrandFailure, StrandNote, StrandReport,
};
use capdag::orchestrator::machine_plan::{ResolvedNotation, RunInputs, StrandPlan};
use capdag::orchestrator::observe::{RunKey, RunObserver};
use capdag::orchestrator::run_control::{join_outcomes, RunAct, RunAsk, RunControl, RunOutcome, RunPhase, ABORT_GRACE};
use capdag::orchestrator::{FileEndings, PlanInput};
use capdag::planner::ExecutionNodeType;
use capdag::ExecutionError;
use super::term::emit_record;

#[derive(Debug, clap::Args)]
pub struct Args {
    /// The machine — written inline, or a .machine file — and then its inputs; or only
    /// inputs, to plan a machine to what --to names. An input is a file, a directory or
    /// glob (its files, sorted), a live source, or - (stdin)
    #[arg(value_name = "MACHINE|INPUT")]
    pub args: Vec<String>,
    /// Inputs: after --, no argument is taken for the machine
    #[arg(last = true, value_name = "INPUT")]
    pub after: Vec<String>,
    /// An input of the machine by its name: @<file|glob|directory>, - (stdin), or text
    /// (==<text> for text that starts with @ or =, or is -) (repeatable)
    #[arg(long = "input", value_name = "NAME=VALUE")]
    pub inputs: Vec<String>,
    /// A live source for an input of the machine, by the input's name (repeatable)
    #[arg(long = "live", value_name = "NAME=URN")]
    pub lives: Vec<String>,
    /// A step option the machine leaves to the run: <option>=<value> when one step has an
    /// option of that name, <step>.<option>=<value> otherwise; @<file> reads a file (repeatable)
    #[arg(long = "arg", value_name = "[STEP.]OPTION=VALUE")]
    pub options: Vec<String>,
    /// What to make, when no machine is given: a media alias, an extension or a media URN;
    /// several name what one machine makes together (repeatable)
    #[arg(long, value_name = "TYPE")]
    pub to: Vec<String>,
    /// What - holds, when no machine is given
    #[arg(long, value_name = "TYPE")]
    pub from: Option<String>,
    /// What a live source captures, as JSON ('{"stop":{"duration_ms":5000}}')
    #[arg(long, value_name = "JSON")]
    pub selector: Option<String>,
    /// Write every result as a file in this folder, made if it is not there. A name with an extension, where nothing is, is the file to write the one result as (`-o sound.m4a`); a slash at its end makes it a folder (`-o v1.2/`). Without it, a single result goes to stdout (on a terminal, only text) and the rest are written in the working directory
    #[arg(short, long, value_name = "PATH")]
    pub output: Option<PathBuf>,
    /// Overwrite result files that exist
    #[arg(long)]
    pub force: bool,
    /// How the run is shown while it goes
    #[arg(long, value_enum, default_value_t = ProgressChoice::Auto, value_name = "HOW")]
    pub progress: ProgressChoice,
    /// Write each segment's protocol trace to this file (JSON Lines)
    #[arg(long, value_name = "FILE")]
    pub trace: Option<PathBuf>,
    /// Use this cartridge binary, or every binary in this directory (repeatable)
    #[arg(long = "dev-bin", value_name = "PATH")]
    pub dev_bins: Vec<PathBuf>,
    /// What an item of a map that fails does: fails the run, or is dropped
    #[arg(long = "map-policy", value_enum, default_value_t = MapPolicy::Fail, value_name = "POLICY")]
    pub map_policy: MapPolicy,
    /// Decide everything the run would, asking what it would ask, and run nothing: print the
    /// machine it would run (stdout) and the line that runs it, or what is still open
    #[arg(long, conflicts_with = "explain")]
    pub dry_run: bool,
    /// Show the machine: its inputs, steps, outputs and the options it leaves to the run
    #[arg(long, conflicts_with_all = ["output", "force", "trace", "map_policy"])]
    pub explain: bool,
    #[command(flatten)]
    pub planning: PlanningFlags,
}

/// `--map-policy`: what a run of a map's body that fails does to the run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum MapPolicy {
    /// The item fails the map, and the run
    Fail,
    /// The item is dropped, the other items are kept, and the run exits 3
    Drop,
}

impl MapPolicy {
    fn policy(self) -> capdag::MapFailurePolicy {
        match self {
            MapPolicy::Fail => capdag::MapFailurePolicy::Fail,
            MapPolicy::Drop => capdag::MapFailurePolicy::DropItem,
        }
    }
}

impl Args {
    /// Whether the line reads stdin as data: `-` by position or by name.
    pub fn reads_stdin(&self) -> bool {
        self.args.iter().chain(self.after.iter()).any(|a| a == "-")
            || self.inputs.iter().any(|given| given.split_once('=').is_some_and(|(_, value)| value == "-"))
    }
}

/// What a run does with what it makes, beyond the machine.
pub struct RunSettings {
    /// The directory `-o` gives.
    pub output: Option<PathBuf>,
    /// The file in it the one result is written as, when `-o` names one.
    pub file: Option<String>,
    pub force: bool,
}

/// One run: what it is of, its strands, planned, and what its outputs are
/// named after — what each source it was given is named and how it was
/// given, what each strand's input slots were given, and the machine's name
/// for an output that reads no input.
struct PlannedRun {
    /// The model it downloads, by its spec, when that is all it does.
    downloads: Option<String>,
    label: String,
    strands: Vec<PlannedStrand>,
    sources: Vec<String>,
    given: Vec<String>,
    slots: Vec<Vec<(String, Vec<usize>)>>,
    machine_name: String,
}

/// A line read: the tables of what it names, its state, and its extras.
pub struct ReadLine {
    pub tables: Tables,
    pub state: RunState,
    pub extras: Extras,
}

/// Read a `run` line into the model's terms. The names `--input`, `--live` and
/// `--arg` give are a machine's, so a written machine is resolved first to
/// know them; a name it does not have is a place past its own, for the model
/// to refuse by name.
async fn read_line(world_ctx: &Ctx, registry: &Arc<FabricRegistry>, args: &Args) -> CliResult<(ReadLine, Option<MachineFacts>)> {
    let mut tables = Tables::default();
    let (machine, positionals) = line::read_positionals(&mut tables, &args.args, &args.after)?;
    let facts = match (&machine, args.inputs.is_empty() && args.lives.is_empty() && args.options.is_empty()) {
        (Some(m), false) => Some(line::resolve_entry(world_ctx, registry, &tables.machines[index(&m.base)]).await?),
        _ => None,
    };
    let resolved = facts.as_ref().and_then(MachineFacts::resolved);
    let input_names: Vec<String> = resolved.map(|r| r.inputs.iter().map(|i| i.name.clone()).collect()).unwrap_or_default();
    let mut unknown_inputs: Vec<String> = Vec::new();
    let place = |name: &str, unknown: &mut Vec<String>| -> usize {
        match input_names.iter().position(|known| known == name) {
            Some(j) => j,
            None => {
                let at = match unknown.iter().position(|u| u == name) {
                    Some(at) => at,
                    None => {
                        unknown.push(name.to_string());
                        unknown.len() - 1
                    }
                };
                input_names.len() + at
            }
        }
    };
    let mut named: Vec<(lungo::Nat, f::Value)> = Vec::new();
    let mut texts: Vec<Option<String>> = Vec::new();
    for given in &args.inputs {
        let (name, value) = inputs::pair("--input", given)?;
        let j = place(name, &mut unknown_inputs);
        if value == "-" {
            named.push((nat(j), f::Value::Stdin));
            texts.push(None);
        } else if let Some(text) = value.strip_prefix('=') {
            named.push((nat(j), f::Value::Text));
            texts.push(Some(text.to_string()));
        } else if let Some(path) = value.strip_prefix('@') {
            for p in line::files_of(&mut tables, path)? {
                named.push((nat(j), f::Value::File { p: nat(p) }));
                texts.push(None);
            }
        } else {
            named.push((nat(j), f::Value::Text));
            texts.push(Some(value.to_string()));
        }
    }
    for given in &args.lives {
        let (name, urn) = inputs::pair("--live", given)?;
        let j = place(name, &mut unknown_inputs);
        let r = tables.add_live(urn.to_string());
        named.push((nat(j), f::Value::Live { r: nat(r) }));
        texts.push(None);
    }
    let mut unknown_options: Vec<String> = Vec::new();
    let mut given_args: Vec<f::ArgGiven> = Vec::new();
    let mut arg_values: Vec<String> = Vec::new();
    for given in &args.options {
        let (name, value) = inputs::pair("--arg", given)?;
        let (option, qualified) = match resolved {
            Some(r) => option_place(r, name, &mut unknown_options),
            None => {
                unknown_options.push(name.to_string());
                (unknown_options.len() - 1, name.contains('.'))
            }
        };
        given_args.push(f::ArgGiven { option: nat(option), qualified });
        arg_values.push(value.to_string());
    }
    let selector_reads = match &args.selector {
        Some(raw) => capdag::bifaci::live_feed::LiveFeedSelector::parse(raw.as_bytes()).is_ok(),
        None => true,
    };
    let state = RunState {
        line: f::RunLine {
            machine,
            inputs: f::list(positionals),
            named: f::list(named),
            args: f::list(given_args),
            targets: nat(args.to.len()),
            has_from: args.from.is_some(),
            has_selector: args.selector.is_some(),
            selector_reads,
        },
        texts,
        arg_values,
        unknown_inputs,
        unknown_options,
    };
    let extras = Extras {
        to: args.to.clone(),
        from: args.from.clone(),
        selector: args.selector.clone(),
        output: args.output.clone(),
    };
    Ok((ReadLine { tables, state, extras }, facts))
}

/// Which open option of a resolved machine `--arg <name>` binds, and whether
/// it names the step: `<step>.<option>` when the part before the first dot
/// names a step that leaves an option of the rest's name to the run. A name
/// that is no open option is a place past the machine's own options.
fn option_place(resolved: &line::Resolved, name: &str, unknown: &mut Vec<String>) -> (usize, bool) {
    if let Some((step, option)) = name.split_once('.') {
        if resolved.options.iter().any(|o| o.step == step) {
            return match resolved.options.iter().position(|o| o.step == step && o.name == option) {
                Some(j) => (j, true),
                None => {
                    unknown.push(name.to_string());
                    (resolved.options.len() + unknown.len() - 1, true)
                }
            };
        }
    }
    match resolved.options.iter().position(|o| o.name == name) {
        Some(j) => (j, false),
        None => {
            unknown.push(name.to_string());
            (resolved.options.len() + unknown.len() - 1, false)
        }
    }
}

pub async fn run(ctx: &Ctx, args: Args) -> CliResult<Exit> {
    let registry = ctx.registry().await?;
    let (read, machine_facts) = read_line(ctx, &registry, &args).await?;
    let ReadLine { tables, mut state, extras } = read;
    let inspection = Inspection::new(ctx, inspection_runtime(ctx, &registry).await?, registry.clone());
    let mut world = World::new(ctx, registry.clone(), inspection, tables, extras, args.planning.clone());
    world.unknown_inputs = state.unknown_inputs.clone();
    world.unknown_options = state.unknown_options.clone();
    if let (Some(facts), Some(m)) = (machine_facts, &state.line.machine) {
        world.know_machine(index(&m.base), facts);
    }
    world.learn_line(&args.dev_bins).await?;
    let mut planning_flags = args.planning.given();
    if args.explain {
        return super::explain::explain(ctx, &mut world, &state, planning_flags).await;
    }
    let mode = if args.dry_run { f::RunMode::DryRun } else { f::RunMode::Run };
    let typed = state.line.clone();
    let positionals: Vec<f::Positional> = state.line.inputs.0.clone();
    loop {
        let line_now = state.line.clone();
        let cli_world = ctx.cli_world(false);
        let globals = ctx.globals();
        let verdict = world
            .settle(&positionals, |w| {
                f::cli(
                    cli_world.clone(),
                    f::Invocation::Command {
                        g: globals.clone(),
                        c: f::Command::Run { l: line_now.clone(), planning_flags, mode: mode.clone(), w },
                    },
                )
            })
            .await?;
        match verdict {
            f::CliVerdict::Is { v: f::Verdict::Runs } => break,
            f::CliVerdict::Is { v: f::Verdict::Answers } if args.dry_run => {
                return super::dry_run::report(ctx, &mut world, &state, &positionals, planning_flags, &args).await;
            }
            f::CliVerdict::Is { v: f::Verdict::Asks { s } } => {
                state = answer(ctx, &mut world, &positionals, state, s).await?;
                // The machine chosen was planned with the flags: they are not
                // beside a machine the line gave, which is refused before
                // anything is asked.
                planning_flags &= state.line.machine.is_none();
            }
            other => {
                // A dry run that lists the ways says what it took the inputs as.
                if args.dry_run && matches!(other, f::CliVerdict::Is { v: f::Verdict::Names { .. } }) {
                    super::dry_run::say_inputs(ctx, &world, &positionals)?;
                }
                return Err(super::say::line_verdict_error(ctx, &mut world, &state, &positionals, &other).await);
            }
        }
    }
    let settled = state.line.clone();
    let rerun = world.settle(&positionals, |w| f::rerun(w, settled.clone())).await?;
    let prints = world.settle(&positionals, |w| f::prints_rerun(w, typed.clone(), settled.clone())).await?;
    let rerun_state = carried(&world, &state, rerun)?;
    let running_line = {
        let line = rerun_state.line.clone();
        world.settle(&positionals, |w| f::freeze(w, line.clone())).await?
    };
    let running = carried(&world, &rerun_state, running_line)?;
    if !running.line.inputs.is_empty() {
        return Err(CliError::failed("the run was settled with an input given by position")
            .ours());
    }
    if prints {
        say_rerun(ctx, &world, &rerun_state, &args, "Run it again with")?;
    }
    let (output, file) = line::output_place(args.output.as_deref(), &world.output);
    let persist_dir = output.clone().unwrap_or_else(|| PathBuf::from("."));
    let runtime = runtime(ctx, &registry, &args, world.dev_binaries(), persist_dir).await?;
    let (run, single_scalar) = planned_run(&world, &running, args.selector.as_deref()).await?;
    let settings = RunSettings { output, file, force: args.force };
    if ctx.term.json {
        // Under --json stdout is records only: every result is written as a
        // file, a single value too, and the files are named in each run's
        // `run_finished` record rather than listed.
        return execute(ctx, &registry, &settings, Some(args.progress), runtime, vec![run], false, Results::Into(&mut std::io::sink())).await;
    }
    execute(ctx, &registry, &settings, Some(args.progress), runtime, vec![run], single_scalar, Results::Stdout).await
}

/// The state a model line carries, from the state it came from: the text of
/// each `named` entry and the value of each `--arg` follow their entries. An
/// entry the line kept keeps its value; an `--arg` the model added for an
/// option with one value takes that value.
pub fn carried(world: &World<'_>, from: &RunState, line: f::RunLine) -> CliResult<RunState> {
    let mut texts = Vec::with_capacity(line.named.len());
    for (at, entry) in line.named.iter().enumerate() {
        if at < from.line.named.len() && from.line.named[at] == *entry {
            texts.push(from.texts[at].clone());
        } else if matches!(entry.1, f::Value::Text) {
            return Err(CliError::failed("a value of the line was lost settling it")
                .ours());
        } else {
            texts.push(None);
        }
    }
    let mut arg_values = Vec::with_capacity(line.args.len());
    for (at, given) in line.args.iter().enumerate() {
        if at < from.line.args.len() && from.line.args[at] == *given {
            arg_values.push(from.arg_values[at].clone());
            continue;
        }
        let m = index(&line.machine.as_ref().expect("a line with --arg writes its machine").base);
        let option = world
            .machine(m)
            .and_then(MachineFacts::resolved)
            .and_then(|r| r.options.get(index(&given.option)))
            .ok_or_else(|| CliError::failed("the model bound an option the machine does not leave to the run").ours())?;
        match option.allowed.as_deref() {
            Some([only]) => arg_values.push(only.clone()),
            _ => {
                return Err(CliError::failed(format!("the option {} was bound without a value", option.name))
                    .ours())
            }
        }
    }
    Ok(RunState {
        line,
        texts,
        arg_values,
        unknown_inputs: from.unknown_inputs.clone(),
        unknown_options: from.unknown_options.clone(),
    })
}

/// Ask a person the stage the model asks, and give the answer to the line as
/// the flag that gives it.
async fn answer(ctx: &Ctx, world: &mut World<'_>, positionals: &[f::Positional], state: RunState, s: f::Stage) -> CliResult<RunState> {
    let line_now = state.line.clone();
    let (given, text): (f::Answer, Option<String>) = match &s {
        f::Stage::StdinType => {
            let typed = loop {
                match ask::value(ctx, &ask::ValueQuestion::stdin_type()).await? {
                    Answered::Declined => return Err(ask::declined()),
                    Answered::Given(text) => match line::from_type(&world.registry, &text).await? {
                        Some(from) if world.from_begins_on(&from).await? => break text,
                        Some(from) => {
                            let refused = line::from_no_source(&world.registry, &text, &from).await?;
                            let next = match (&refused.word, refused.holding) {
                                (Some(word), Some(holding)) => format!("{holding}: name one, such as {word}"),
                                (Some(word), None) => format!("name one, such as {word}"),
                                (None, _) => line::NO_SOURCE_HINT.to_string(),
                            };
                            ask::say_retry(ctx, &format!("{}: {next}", refused.problem))
                        }
                        None => ask::say_retry(ctx, &format!("'{text}' names no media type: see capdag caps")),
                    },
                }
            };
            world.extras.from = Some(typed);
            world.learn_types().await?;
            (f::Answer::Pick { k: nat(0) }, None)
        }
        f::Stage::Target => {
            let plan = world.plan(positionals).cloned().expect("what to make is asked once the inputs are planned");
            let choices = ways::form_choices(&ways::forms(&world.registry, &plan).await?);
            let k = pick(ctx, &ways::form_question(&plan), &choices).await?;
            world.extras.to = vec![choices[k].value.clone()];
            world.learn_types().await?;
            (f::Answer::Pick { k: nat(0) }, None)
        }
        f::Stage::Machine => {
            let plan = world.plan(positionals).cloned().expect("the machine is asked once it is planned");
            let k = pick(ctx, &ways::way_question(&plan), &ways::way_choices(&plan)).await?;
            (f::Answer::Pick { k: nat(k) }, None)
        }
        f::Stage::Path { p } => {
            let (m, written) = running_machine(world, positionals, &line_now).await?;
            let machine = written.machine.clone().expect("the line that runs a machine writes it");
            let candidates: Vec<usize> = world
                .settle(positionals, |w| f::path_candidates(w, machine.clone(), written.clone(), p.clone()))
                .await?
                .iter()
                .map(index)
                .collect();
            let resolved = world.machine(m).and_then(MachineFacts::resolved).expect("asked of a machine that resolves");
            let file = world.tables.files[index(p)].path.display().to_string();
            let choices: Vec<Choice> = candidates
                .iter()
                .map(|&j| {
                    Ok(Choice {
                        label: resolved.inputs[j].name.clone(),
                        detail: names::media(&world.registry, &resolved.inputs[j].media_urn)?,
                        urn: Some(resolved.inputs[j].media_urn.to_string()),
                        value: format!("{}=@{file}", resolved.inputs[j].name),
                    })
                })
                .collect::<CliResult<_>>()?;
            let at = pick(ctx, &Question::choose(format!("the input {file} goes to"), "--input ".into()), &choices).await?;
            (f::Answer::Pick { k: nat(candidates[at]) }, None)
        }
        f::Stage::Stdin => {
            let (m, written) = running_machine(world, positionals, &line_now).await?;
            let machine = written.machine.clone().expect("the line that runs a machine writes it");
            let candidates: Vec<usize> = world
                .settle(positionals, |w| f::stdin_candidates(w, machine.clone(), written.clone()))
                .await?
                .iter()
                .map(index)
                .collect();
            let resolved = world.machine(m).and_then(MachineFacts::resolved).expect("asked of a machine that resolves");
            let choices: Vec<Choice> = candidates
                .iter()
                .map(|&j| {
                    Ok(Choice {
                        label: resolved.inputs[j].name.clone(),
                        detail: names::media(&world.registry, &resolved.inputs[j].media_urn)?,
                        urn: Some(resolved.inputs[j].media_urn.to_string()),
                        value: format!("{}=-", resolved.inputs[j].name),
                    })
                })
                .collect::<CliResult<_>>()?;
            let at = pick(ctx, &Question::choose("the input - goes to".into(), "--input ".into()), &choices).await?;
            (f::Answer::Pick { k: nat(candidates[at]) }, None)
        }
        f::Stage::Input { j } => {
            let (m, _) = running_machine(world, positionals, &line_now).await?;
            let resolved = world.machine(m).and_then(MachineFacts::resolved).expect("asked of a machine that resolves");
            let input = resolved.inputs[index(j)].clone();
            let question = ask::ValueQuestion::input(&input.name, &names::media(&world.registry, &input.media_urn)?);
            loop {
                let typed = match ask::value(ctx, &question).await? {
                    Answered::Declined => return Err(ask::declined()),
                    Answered::Given(typed) => typed,
                };
                if typed == "-" {
                    break (f::Answer::Value { v: f::Value::Stdin }, None);
                }
                if let Some(text) = typed.strip_prefix('=') {
                    break (f::Answer::Value { v: f::Value::Text }, Some(text.to_string()));
                }
                if let Some(path) = typed.strip_prefix('@') {
                    let path = PathBuf::from(path);
                    if !path.is_file() {
                        ask::say_retry(ctx, &format!("{} is no file: give one file, or several with --input <name>=@<glob>", path.display()));
                        continue;
                    }
                    let p = world.tables.add_file(path, true);
                    break (f::Answer::Value { v: f::Value::File { p: nat(p) } }, None);
                }
                break (f::Answer::Value { v: f::Value::Text }, Some(typed));
            }
        }
        f::Stage::Option { j } => {
            let (m, _) = running_machine(world, positionals, &line_now).await?;
            let resolved = world.machine(m).and_then(MachineFacts::resolved).expect("asked of a machine that resolves");
            let option = resolved.options[index(j)].clone();
            let flag = resolved.flag_name(index(j));
            let value = match &option.allowed {
                Some(values) => {
                    let choices: Vec<Choice> = values
                        .iter()
                        .map(|value| Choice { label: value.clone(), detail: String::new(), urn: None, value: value.clone() })
                        .collect();
                    let at = pick(ctx, &Question::option(&option, &flag), &choices).await?;
                    values[at].clone()
                }
                None => match ask::value(
                    ctx,
                    &ask::ValueQuestion::option(&option, &flag)?,
                )
                .await?
                {
                    Answered::Declined => return Err(ask::declined()),
                    Answered::Given(value) => value,
                },
            };
            (f::Answer::Value { v: f::Value::Text }, Some(value))
        }
        f::Stage::Provider => {
            let (m, _) = running_machine(world, positionals, &line_now).await?;
            let needs = world.needs(m).cloned().expect("a provider is asked once what the run needs is known");
            let (cap, providers) = needs
                .missing
                .iter()
                .find(|(_, providers)| providers.len() > 1)
                .cloned()
                .expect("a provider is asked only when a cap has several");
            let cap_name = names::cap_urn(&world.registry, &cap.to_string())?;
            let choices: Vec<Choice> = providers
                .iter()
                .map(|id| Choice { label: id.clone(), detail: format!("provides {cap_name}"), urn: None, value: id.clone() })
                .collect();
            let at = pick(
                ctx,
                &Question::choose(format!("the cartridge to install for {cap_name}"), "capdag cartridge install ".into()),
                &choices,
            )
            .await?;
            super::cartridge::install_cartridge(ctx, &providers[at]).await?;
            world.forget_needs(m);
            return Ok(state);
        }
        f::Stage::Capability | f::Stage::Model | f::Stage::Copy => {
            return Err(CliError::failed("a run was asked a question of another command")
                .ours())
        }
        f::Stage::Live { .. } => {
            return Err(CliError::failed("a run was asked about a live source its input does not take")
                .ours())
        }
    };
    let option_answer = matches!(s, f::Stage::Option { .. });
    let given_line = {
        let (line, stage, given) = (line_now.clone(), s.clone(), given.clone());
        world.settle(positionals, |w| f::give(w, line.clone(), stage.clone(), given.clone())).await?
    };
    let mut next = carried_answer(&state, given_line, if option_answer { None } else { text.clone() })?;
    if option_answer {
        next.arg_values.push(text.expect("an option's answer is a value"));
    }
    Ok(next)
}

/// The state after an answer: entries the line kept keep their values; the
/// one entry the answer added that is text holds what was typed.
fn carried_answer(from: &RunState, line: f::RunLine, mut text: Option<String>) -> CliResult<RunState> {
    let mut texts = Vec::with_capacity(line.named.len());
    for (at, entry) in line.named.iter().enumerate() {
        if at < from.line.named.len() && from.line.named[at] == *entry {
            texts.push(from.texts[at].clone());
        } else if matches!(entry.1, f::Value::Text) {
            texts.push(Some(text.take().ok_or_else(|| {
                CliError::failed("an answer added text that was not typed").ours()
            })?));
        } else {
            texts.push(None);
        }
    }
    let kept = line.args.len().min(from.line.args.len());
    if line.args[..kept] != from.line.args[..kept] {
        return Err(CliError::failed("an answer changed an --arg the line gave").ours());
    }
    let mut arg_values = from.arg_values.clone();
    arg_values.truncate(kept);
    Ok(RunState {
        line,
        texts,
        arg_values,
        unknown_inputs: from.unknown_inputs.clone(),
        unknown_options: from.unknown_options.clone(),
    })
}

/// Pick one of `choices`, or end the command when the person declines.
async fn pick(ctx: &Ctx, question: &Question, choices: &[Choice]) -> CliResult<usize> {
    match ask::pick(ctx, question, choices).await? {
        Answered::Given(at) => Ok(at),
        Answered::Declined => Err(ask::declined()),
    }
}

/// The machine a line runs — the one it writes, or the one planning settled
/// on — and the line that runs it, the way the model reads it
/// (`RunLine.written`). A question about a machine's inputs or options is
/// about this machine.
async fn running_machine(world: &mut World<'_>, positionals: &[f::Positional], line: &f::RunLine) -> CliResult<(usize, f::RunLine)> {
    let written = world.settle(positionals, |w| f::run_line::written(w, line.clone())).await?;
    let m = index(&written.machine.as_ref().expect("the line that runs a machine writes it").base);
    world.resolve_machine(m).await?;
    if world.machine(m).and_then(MachineFacts::resolved).is_none() {
        return Err(CliError::failed("a question was asked about a machine that does not resolve").ours());
    }
    Ok((m, written))
}

/// The line to run the same machine, asking nothing, as words a shell reads
/// back: on stderr after `lead`, and under `--json` as a `rerun` record.
pub fn say_rerun(ctx: &Ctx, world: &World<'_>, rerun: &RunState, args: &Args, lead: &str) -> CliResult<()> {
    let words = rerun_words(ctx, world, rerun, args)?;
    if ctx.term.json {
        emit_record(&serde_json::json!({ "type": "rerun", "argv": words }));
    } else if ctx.term.verbosity >= 0 {
        eprintln!("{lead}: {}", super::shell_line(&words));
    }
    Ok(())
}

/// The words of the line to run the same machine again.
pub fn rerun_words(ctx: &Ctx, world: &World<'_>, rerun: &RunState, args: &Args) -> CliResult<Vec<String>> {
    let line = &rerun.line;
    let m = index(&line.machine.as_ref().expect("the line to run again writes its machine").base);
    let resolved = world
        .machine(m)
        .and_then(MachineFacts::resolved)
        .ok_or_else(|| CliError::failed("the machine that ran is not known").ours())?;
    let mut words: Vec<String> = vec!["capdag".into()];
    words.extend(ctx.global_words());
    words.push("run".into());
    words.push(world.tables.machines[m].argument());
    let mut after: Vec<String> = Vec::new();
    for x in line.inputs.iter() {
        let word = match x {
            f::Positional::Path { p } => world.tables.files[index(p)].path.display().to_string(),
            f::Positional::Stdin => "-".to_string(),
            f::Positional::Live { r } => world.tables.lives[index(r)].clone(),
        };
        // A path that would be read as a flag, the machine or stdin goes
        // after `--`.
        if word.starts_with('-') && word != "-" {
            after.push(word);
        } else {
            words.push(word);
        }
    }
    for ((j, value), text) in line.named.iter().zip(&rerun.texts) {
        let name = &resolved.inputs[index(j)].name;
        match value {
            f::Value::File { p } => {
                words.push("--input".into());
                words.push(format!("{name}=@{}", world.tables.files[index(p)].path.display()));
            }
            f::Value::Stdin => {
                words.push("--input".into());
                words.push(format!("{name}=-"));
            }
            f::Value::Text => {
                let text = text.as_deref().expect("text is carried with its entry");
                let escaped = if text.starts_with('@') || text.starts_with('=') || text == "-" { "=" } else { "" };
                words.push("--input".into());
                words.push(format!("{name}={escaped}{text}"));
            }
            f::Value::Live { r } => {
                words.push("--live".into());
                words.push(format!("{name}={}", world.tables.lives[index(r)]));
            }
        }
    }
    for (given, value) in line.args.iter().zip(&rerun.arg_values) {
        let j = index(&given.option);
        let name = if given.qualified { resolved.options[j].flag_name(true) } else { resolved.options[j].name.clone() };
        words.push("--arg".into());
        words.push(format!("{name}={value}"));
    }
    if let Some(selector) = &args.selector {
        words.push("--selector".into());
        words.push(selector.clone());
    }
    if let Some(dir) = &args.output {
        words.push("-o".into());
        words.push(dir.display().to_string());
    }
    if args.force {
        words.push("--force".into());
    }
    if let Some(trace) = &args.trace {
        words.push("--trace".into());
        words.push(trace.display().to_string());
    }
    for dev in &args.dev_bins {
        words.push("--dev-bin".into());
        words.push(dev.display().to_string());
    }
    if args.map_policy == MapPolicy::Drop {
        words.push("--map-policy".into());
        words.push("drop".into());
    }
    if !after.is_empty() {
        words.push("--".into());
        words.extend(after);
    }
    Ok(words)
}

/// The run of a settled line: every value it gives each input of its machine,
/// in the order given — one value, or several as one sequence — and every
/// option it binds, given to its step.
async fn planned_run(world: &World<'_>, running: &RunState, selector: Option<&str>) -> CliResult<(PlannedRun, bool)> {
    let m = index(&running.line.machine.as_ref().expect("a line that runs writes its machine").base);
    let resolved = world
        .machine(m)
        .and_then(MachineFacts::resolved)
        .ok_or_else(|| CliError::failed("the machine that runs is not known").ours())?;
    let selector = selector_bytes(selector)?;
    let mut stdin: Option<Vec<u8>> = None;
    let mut values: HashMap<String, Vec<Vec<u8>>> = HashMap::new();
    let mut live: HashMap<String, String> = HashMap::new();
    let mut files_given: Vec<PathBuf> = Vec::new();
    // What each value given to an input is, in the order given: a file what
    // detection makes of it, so each item of a sequence of files keeps its
    // own label, the input holding their join (decision 53). A value that is
    // no file has no label of its own: the input's declared type holds it.
    let mut labels: HashMap<String, Vec<Option<capdag::MediaUrn>>> = HashMap::new();
    // Each value given is a source of the run, in the order given; what it
    // is named names what descends from it, and how it was given is what a
    // refusal names it by. A file is named by its name as given; what is no
    // file by the machine's own names: the input it was given to.
    let mut sources: Vec<String> = Vec::new();
    let mut given: Vec<String> = Vec::new();
    let mut positions: HashMap<String, Vec<usize>> = HashMap::new();
    let mut given_to: Vec<line::GivenTo> = Vec::new();
    for ((j, value), text) in running.line.named.iter().zip(&running.texts) {
        let name = resolved.inputs[index(j)].name.clone();
        let mut file_media = None;
        positions.entry(name.clone()).or_default().push(sources.len());
        match value {
            f::Value::File { p } => {
                let path = &world.tables.files[index(p)].path;
                let media = match world.media_of(index(p)) {
                    Some(media) => media.clone(),
                    None => inputs::detect(path, &world.inspection).await?,
                };
                file_media = Some(media.clone());
                labels.entry(name.clone()).or_default().push(Some(media));
                let (named, as_given) = source_naming(Given::File(path), &name)?;
                values.entry(name).or_default().push(inputs::read(path)?);
                sources.push(named);
                given.push(as_given);
                files_given.push(path.clone());
            }
            f::Value::Text => {
                labels.entry(name.clone()).or_default().push(None);
                let (named, as_given) = source_naming(Given::Text, &name)?;
                values.entry(name).or_default().push(text.clone().expect("text is carried with its entry").into_bytes());
                sources.push(named);
                given.push(as_given);
            }
            f::Value::Stdin => {
                if stdin.is_none() {
                    stdin = Some(read_stdin()?);
                }
                labels.entry(name.clone()).or_default().push(None);
                let (named, as_given) = source_naming(Given::Stdin, &name)?;
                values.entry(name).or_default().push(stdin.clone().expect("read just above"));
                sources.push(named);
                given.push(as_given);
            }
            f::Value::Live { r } => {
                let reference = world.tables.lives[index(r)].clone();
                let (named, as_given) = source_naming(Given::Live(&reference), &name)?;
                sources.push(named);
                given.push(as_given);
                live.insert(name, reference);
            }
        }
        given_to.push(line::GivenTo { input: index(j), media: file_media, live: matches!(value, f::Value::Live { .. }) });
    }
    let mut strands = Vec::with_capacity(resolved.resolution.strand_count());
    let mut slots = Vec::with_capacity(resolved.resolution.strand_count());
    for strand_index in 0..resolved.resolution.strand_count() {
        let strand = resolved
            .resolution
            .plan(strand_index, &line::run_inputs(&resolved.inputs, strand_index, &given_to))
            .await
            .map_err(|e| CliError::failed("the machine could not be planned")
                    .context(e.to_string())
                    .hint(format!("see how its inputs bind, running nothing: {}", super::Retyped::of(&world.ctx.argv).adding(&["--dry-run"]).line())))?;
        let mut plan_inputs = HashMap::new();
        let mut is_sequence = HashMap::new();
        slots.push(
            strand
                .input_slots()
                .iter()
                .map(|(name, slot)| (slot.clone(), positions.get(name).cloned().unwrap_or_default()))
                .collect::<Vec<_>>(),
        );
        for (name, slot) in &strand.input_slots() {
            let (value, sequence) = match (values.get(name), live.get(name)) {
                (_, Some(reference)) => (
                    PlanInput::LiveReference { reference_urn: reference.clone(), selector: selector.clone() },
                    true,
                ),
                (Some(given), None) if given.len() == 1 => (PlanInput::Bytes(given[0].clone()), false),
                // Several files, each item with what it is.
                (Some(given), None) if labels.get(name).is_some_and(|l| l.iter().all(Option::is_some)) => (
                    PlanInput::Items {
                        items: given.clone(),
                        labels: labels[name].iter().cloned().map(|l| l.expect("every item is a file")).collect(),
                    },
                    true,
                ),
                (Some(given), None) => (
                    PlanInput::Bytes(capdag::orchestrator::cbor_util::wrap_raw_items_as_cbor_sequence(given).map_err(|e| {
                        CliError::failed(format!("the {} values for input '{name}' could not be put together", given.len()))
                            .context(e.to_string())
                            .ours()
                    })?),
                    true,
                ),
                (None, None) => {
                    return Err(CliError::failed(format!("the input '{name}' was given nothing"))
                        .ours())
                }
            };
            plan_inputs.insert(slot.clone(), value);
            is_sequence.insert(slot.clone(), sequence);
        }
        let mut cap_arguments: HashMap<String, Vec<(String, Vec<u8>)>> = HashMap::new();
        for (given, value) in running.line.args.iter().zip(&running.arg_values) {
            let option = &resolved.options[index(&given.option)];
            if option.strand != strand_index {
                continue;
            }
            let node = strand
                .plan
                .nodes
                .iter()
                .find(|(_, node)| matches!(&node.node_type, ExecutionNodeType::Cap { token_id, .. } if token_id.as_str() == option.token))
                .map(|(id, _)| id.clone())
                .ok_or_else(|| CliError::failed(format!("the step {} is not in the machine's plan", option.step)).ours())?;
            let bytes = match value.strip_prefix('@') {
                Some(path) => inputs::read(Path::new(path))?,
                None => value.clone().into_bytes(),
            };
            cap_arguments.entry(node).or_default().push((option.media_urn.clone(), bytes));
        }
        strands.push(PlannedStrand { strand, inputs: plan_inputs, is_sequence, cap_arguments });
    }
    let entry = &world.tables.machines[m];
    // What an output that reads no input is named: the machine file's name,
    // or for a machine written inline, its first step as the notation writes
    // it.
    let machine_name = match entry {
        MachineEntry::File(path) => inputs::stem(path)?,
        MachineEntry::Inline(notation) => first_step(notation)?,
    };
    let label = match files_given.as_slice() {
        [one] => one.display().to_string(),
        _ => entry.shown(),
    };
    let single_scalar = strands.len() == 1;
    Ok((PlannedRun { downloads: None, label, strands, sources, given, slots, machine_name }, single_scalar))
}

/// A value given to an input of a machine, as the line gave it.
enum Given<'a> {
    File(&'a Path),
    Text,
    Stdin,
    Live(&'a str),
}

/// What results made of a value given to `input` are named, and what the
/// value is called where a person is told of it. A file is named by its name
/// as given, without its last extension; what came on stdin `stdin`; what is
/// no file by the machine's own names: the input it was given to.
fn source_naming(given: Given<'_>, input: &str) -> CliResult<(String, String)> {
    Ok(match given {
        Given::File(path) => (inputs::stem(path)?, path.display().to_string()),
        Given::Text => (input.to_string(), format!("the text given to {input}")),
        Given::Stdin => ("stdin".to_string(), "stdin".to_string()),
        Given::Live(reference) => (input.to_string(), format!("the live source {reference} given to {input}")),
    })
}

/// The first step of a machine written inline, as its notation writes it:
/// the alias token of its first wiring (`disbind-pdf` in `[cv -> disbind-pdf
/// -> text]`). Notation gives every step one.
fn first_step(notation: &str) -> CliResult<String> {
    use capdag::machine::syntax::{parse_syntax, SyntaxStatementKind};
    let statements = parse_syntax(notation)
        .map_err(|e| CliError::failed("the machine's notation could not be read again").context(e.to_string()).ours())?;
    statements
        .into_iter()
        .find_map(|statement| match statement.kind {
            SyntaxStatementKind::Wiring(wiring) => Some(wiring.step.value),
            _ => None,
        })
        .ok_or_else(|| CliError::failed("the machine has no step").ours())
}

fn read_stdin() -> CliResult<Vec<u8>> {
    use std::io::Read;
    let mut bytes = Vec::new();
    std::io::stdin()
        .read_to_end(&mut bytes)
        .map_err(|e| CliError::failed("stdin could not be read")
            .context(e.to_string())
            .hint("write what it gives to a file, and give the run that file in place of -"))?;
    Ok(bytes)
}

/// What a refused `--selector` is answered with, wherever it is refused.
pub(super) const SELECTOR_HINT: &str = "for example: --selector '{\"stop\":{\"duration_ms\":5000}}'";

/// What a live source captures: `--selector`, or everything it gives.
fn selector_bytes(given: Option<&str>) -> CliResult<Vec<u8>> {
    match given {
        None => Ok(b"{}".to_vec()),
        Some(raw) => {
            capdag::bifaci::live_feed::LiveFeedSelector::parse(raw.as_bytes()).map_err(|e| {
                CliError::usage("--selector is not a valid live-feed selector")
                    .context(e.to_string())
                    .hint(SELECTOR_HINT)
            })?;
            Ok(raw.as_bytes().to_vec())
        }
    }
}

/// The cartridge-hosting runtime of one command: its dev binaries, its trace,
/// and where it writes what it makes.
async fn runtime(
    ctx: &Ctx,
    registry: &Arc<FabricRegistry>,
    args: &Args,
    dev_binaries: Vec<PathBuf>,
    persist_dir: PathBuf,
) -> CliResult<Arc<dyn RunHost>> {
    let trace = match &args.trace {
        Some(path) => Some(capdag::ProtocolTraceSink::open(&path.display().to_string()).await.map_err(|e| {
            CliError::failed(format!("the trace file {} could not be opened", path.display()))
                .context(e.to_string())
                .hint("give --trace a file in a folder that is there and that you may write to")
        })?),
        None => None,
    };
    new_runtime(
        ctx,
        registry,
        dev_binaries,
        trace,
        persist_dir,
        args.map_policy.policy(),
    )
    .await
}

/// A runtime that only inspects files: it runs nothing, so it has no dev
/// binaries, no trace and nowhere to write.
pub async fn inspection_runtime(ctx: &Ctx, registry: &Arc<FabricRegistry>) -> CliResult<Arc<dyn RunHost>> {
    new_runtime(ctx, registry, Vec::new(), None, PathBuf::from("."), capdag::MapFailurePolicy::Fail).await
}

async fn new_runtime(
    ctx: &Ctx,
    registry: &Arc<FabricRegistry>,
    dev_binaries: Vec<PathBuf>,
    trace: Option<Arc<capdag::ProtocolTraceSink>>,
    persist_dir: PathBuf,
    map_policy: capdag::MapFailurePolicy,
) -> CliResult<Arc<dyn RunHost>> {
    let installed = super::cartridge::installed(ctx).await?.to_vec();
    ctx.host
        .runtime(RunSetup { registry: registry.clone(), offline: ctx.offline, dev_binaries, installed, trace, persist_dir, map_policy })
        .map_err(|e| ctx::host_failure("the cartridges could not be hosted", e, then_report("run the command again")))
}

/// Run one cap on one value, with `args` given to its other arguments by
/// their media URNs, and return what it gave: how the model commands drive
/// the model cartridge's own caps. The run is shown as any run is.
pub async fn cap_value(
    ctx: &Ctx,
    alias: &str,
    input: Option<Vec<u8>>,
    args: Vec<(String, Vec<u8>)>,
    progress: Option<ProgressChoice>,
    downloads: Option<&str>,
) -> CliResult<Vec<u8>> {
    let registry = ctx.registry().await?;
    let cap = registry.get_cap(alias).await.map_err(|e| match e {
        capdag::FabricRegistryError::NotFound(_) => {
            let said = CliError::failed(format!("the capability {alias} is not in this fabric")).context(e.to_string());
            if ctx.argv.iter().any(|word| word == "--fabric" || word.starts_with("--fabric=")) {
                let line = super::Retyped::of(&ctx.argv).without("--fabric").line();
                said.hint(format!("leave --fabric out, and capdag reads the fabric it was made for: {line}"))
            } else {
                said.ours()
            }
        }
        e => ctx::registry_failure(e),
    })?;
    let notation = synthesize_single_cap_notation(&cap)
        .map_err(|e| CliError::failed(format!("'{alias}' cannot be run on its own")).context(e).ours())?;
    let resolved = ResolvedNotation::resolve(&notation, registry.clone())
        .await
        .map_err(|e| CliError::failed(format!("'{alias}' could not be planned")).context(e.to_string()).ours())?;
    let strand = resolved
        .plan(0, &RunInputs::declared())
        .await
        .map_err(|e| CliError::failed(format!("'{alias}' could not be planned")).context(e.to_string()).ours())?;
    let mut cap_arguments: HashMap<String, Vec<(String, Vec<u8>)>> = HashMap::new();
    if !args.is_empty() {
        let step = strand
            .plan
            .nodes
            .iter()
            .find(|(_, node)| matches!(node.node_type, ExecutionNodeType::Cap { .. }))
            .map(|(id, _)| id.clone())
            .ok_or_else(|| CliError::failed(format!("the machine of '{alias}' has no step")).ours())?;
        cap_arguments.insert(step, args);
    }
    let mut plan_inputs = HashMap::new();
    let mut is_sequence = HashMap::new();
    let mut slots = Vec::new();
    if let (Some(slot), Some(value)) = (strand.input_slots().get(SINGLE_CAP_INPUT_NODE).cloned(), input) {
        plan_inputs.insert(slot.clone(), PlanInput::Bytes(value));
        is_sequence.insert(slot.clone(), false);
        slots.push((slot, vec![0]));
    }
    let run = PlannedRun {
        downloads: downloads.map(str::to_string),
        label: downloads.unwrap_or(alias).to_string(),
        strands: vec![PlannedStrand { strand, inputs: plan_inputs, is_sequence, cap_arguments }],
        sources: if slots.is_empty() { Vec::new() } else { vec![alias.to_string()] },
        given: if slots.is_empty() { Vec::new() } else { vec![format!("the value given to {alias}")] },
        slots: vec![slots],
        machine_name: alias.to_string(),
    };
    let runtime = new_runtime(ctx, &registry, Vec::new(), None, PathBuf::from("."), capdag::MapFailurePolicy::Fail).await?;
    let settings = RunSettings { output: None, file: None, force: false };
    let mut value: Vec<u8> = Vec::new();
    match execute(ctx, &registry, &settings, progress, runtime, vec![run], true, Results::Into(&mut value)).await? {
        Exit::Run(RunOutcome::Completed) => Ok(value),
        Exit::Run(RunOutcome::Stopped | RunOutcome::Aborted) => {
            Err(CliError::ended(Ended::Stopped, match downloads {
                Some(spec) => format!(
                    "stopped before {spec} was downloaded; the next try begins again: {}",
                    super::offer(ctx, &["model", "pull", spec])
                ),
                None => format!("stopped before {alias} completed"),
            }))
        }
        other => {
            let mut error = CliError::failed(format!("{alias} did not complete")).ours();
            error.exit = other;
            Err(error)
        }
    }
}

/// Where a run's results go.
enum Results<'a> {
    /// To stdout; on the terminal the live view is drawn on, above the block.
    Stdout,
    /// Into what the command reads them from, never shown: a lookup's value,
    /// or nowhere under `--json`, whose records name the files written.
    Into(&'a mut dyn std::io::Write),
}

/// Run every planned run, one after another, its strands side by side,
/// shown as `showing` says (`None`: a lookup's run, not shown).
#[allow(clippy::too_many_arguments)]
async fn execute(
    ctx: &Ctx,
    registry: &Arc<FabricRegistry>,
    settings: &RunSettings,
    showing: Option<ProgressChoice>,
    runtime: Arc<dyn RunHost>,
    mut runs: Vec<PlannedRun>,
    single_scalar: bool,
    results: Results<'_>,
) -> CliResult<Exit> {
    // What is set once on this machine goes to every step that takes it and
    // that the line leaves without a value.
    for run in &mut runs {
        super::setting::give(ctx, registry, &mut run.strands).await?;
    }
    let output_dir = settings.output.clone();
    let control = Arc::new(RunControl::new());
    let (observer, mut events) = RunObserver::new();
    let (told, mut downloads) = tokio::sync::mpsc::unbounded_channel();
    runtime.downloads().tell(move |news| {
        // Nobody hears what is said once the runs are over.
        let _ = told.send(news);
    });
    let mut watch = Watch::new(ctx.term.verbosity);
    let mut shower = Shower::new(&ctx.term, showing)?;
    // A key in the live view is Ctrl-C; otherwise the signal is.
    let mut interrupts = Interrupts::listen(!shower.reads_keys())?;
    // A lookup made before the runs is still part of preparing them.
    if let Some(preparing) = ctx.preparing.as_ref().filter(|_| showing.is_some()) {
        preparing.over();
    }
    // On the terminal the live view is drawn on, a run's results are printed
    // above the block rather than into it.
    // Whether what is written for stdout is read on a terminal: binary is
    // not dumped there.
    let results_on_terminal = matches!(results, Results::Stdout) && ctx.term.stdout_is_terminal;
    let mut stdout = std::io::stdout();
    let (holds_results, out): (bool, &mut dyn std::io::Write) = match results {
        Results::Stdout => (shower.holds_results(&ctx.term), &mut stdout),
        Results::Into(into) => (false, into),
    };
    // The summary names the files written only where stdout does not: when
    // stdout is the terminal, they are printed there already.
    let names_outputs = ctx.term.json || !ctx.term.stdout_is_terminal;
    // Several runs, or several strands, never interleave raw results on stdout.
    let to_stdout = single_scalar && output_dir.is_none() && settings.file.is_none();
    // Two results of this invocation never share a path, whichever of its
    // strands and runs wrote them: each strand is written as it ends, and what
    // the earlier ones wrote is carried to the later ones.
    let written_paths = capdag::orchestrator::WrittenPaths::new();

    // What a folder is never called, and which names are an ending: a lookup
    // writes no file.
    let endings = match showing {
        Some(_) => FileEndings::new(registry.file_endings().await.map_err(ctx::registry_failure)?),
        None => FileEndings::default(),
    };

    let total = runs.len();
    let mut outcomes: Vec<RunOutcome> = Vec::with_capacity(total);
    let mut not_started: Vec<String> = Vec::new();
    let mut failures: Vec<CliError> = Vec::new();
    let mut grace_deadline: Option<tokio::time::Instant> = None;
    let mut stop_verdict: Option<tokio::task::JoinHandle<Result<StopInputsOutcome, StopInputsError>>> = None;
    let mut killed = false;
    let mut tick = tokio::time::interval(Duration::from_millis(100));

    for (run_index, run) in runs.into_iter().enumerate() {
        if !control.admits() || killed {
            not_started.push(run.label);
            continue;
        }
        let alone = total == 1 && run.strands.len() == 1;
        let mut aborts: Vec<tokio::task::AbortHandle> = Vec::new();
        let mut joining = futures_util::stream::FuturesUnordered::new();
        for (strand_index, planned) in run.strands.into_iter().enumerate() {
            let key = RunKey { run: run_index, strand: strand_index };
            let label = if strand_index > 0 { format!("{} (part {})", run.label, strand_index + 1) } else { run.label.clone() };
            if let Err(e) = watch.add_run(key, label, &planned.strand, registry) {
                failures.push(e);
                outcomes.push(RunOutcome::Failed);
                continue;
            }
            // Several values given to one input are the items of the map over
            // it: each is called what the line gave. One value may itself
            // hold several items, which it does not name.
            if let Some(watched) = watch.runs.get_mut(&key) {
                watched.downloads = run.downloads.clone();
                for (slot, positions) in run.slots.get(strand_index).into_iter().flatten().filter(|(_, at)| at.len() > 1) {
                    let names: Vec<String> = positions.iter().filter_map(|at| run.given.get(*at).cloned()).collect();
                    watched.name_items(slot, &names);
                }
            }
            match runtime.spawn(&observer, key, planned, control.clone()) {
                Ok(handle) => {
                    aborts.push(handle.task.abort_handle());
                    joining.push(async move { (handle.key, handle.task.await) });
                }
                Err((strand, error)) => {
                    failures.push(explain(registry, &strand, &error, ctx.term.verbosity >= 1));
                    let _ = watch.end_run(key, RunOutcome::Failed);
                    outcomes.push(RunOutcome::Failed);
                }
            }
        }
        while !joining.is_empty() {
            use futures_util::StreamExt;
            tokio::select! {
                biased;
                // Before the events: a feed that is never short of them holds
                // no stop up.
                () = interrupts.next() => {
                    act(&control, &runtime, &mut shower, &mut watch, RunAsk::Interrupt, &mut grace_deadline, &mut stop_verdict, &mut killed, &aborts);
                }
                Some(event) = events.recv() => {
                    match watch.apply(&event) {
                        Ok(changed) => shower.changed(&watch, event.key, changed),
                        Err(e) => failures.push(CliError::failed("the run reported something this command cannot show").context(e.to_string()).ours()),
                    }
                }
                Some(news) = downloads.recv() => hear(registry, &mut shower, &news),
                key = shower.key() => match key {
                    Key::Interrupt => {
                        act(&control, &runtime, &mut shower, &mut watch, RunAsk::Interrupt, &mut grace_deadline, &mut stop_verdict, &mut killed, &aborts);
                    }
                    Key::View(key) => {
                        shower.press(&watch, key);
                        shower.tick(&watch, control.phase())?;
                    }
                },
                _ = async { tokio::time::sleep_until(grace_deadline.expect("guarded")).await }, if grace_deadline.is_some() => {
                    grace_deadline = None;
                    act(&control, &runtime, &mut shower, &mut watch, RunAsk::GraceOver, &mut grace_deadline, &mut stop_verdict, &mut killed, &aborts);
                }
                verdict = async { stop_verdict.as_mut().expect("guarded").await }, if stop_verdict.is_some() => {
                    stop_verdict = None;
                    say_verdict(&mut shower, verdict);
                }
                _ = tick.tick() => {
                    shower.tick(&watch, control.phase())?;
                }
                Some((key, joined)) = joining.next() => {
                    while let Ok(news) = downloads.try_recv() {
                        hear(registry, &mut shower, &news);
                    }
                    // Everything the strand said reaches the watch before its end.
                    while let Ok(event) = events.try_recv() {
                        if let Ok(changed) = watch.apply(&event) {
                            shower.changed(&watch, event.key, changed);
                        }
                    }
                    let (outcome, outputs) = match joined {
                        Ok((strand, result)) => {
                            let failed_at = result.as_ref().err().and_then(|e| e.step_token_id().map(|t| t.as_str().to_string()));
                            let target = EmitTarget {
                                output_dir: output_dir.clone(),
                                file: settings.file.clone(),
                                to_stdout,
                                force: settings.force,
                                stdout_is_terminal: results_on_terminal,
                                slots: run.slots[key.strand].clone(),
                                sources: run.sources.clone(),
                                given: run.given.clone(),
                                machine_name: run.machine_name.clone(),
                                endings: endings.clone(),
                                alone,
                                written: written_paths.clone(),
                            };
                            let report = if holds_results {
                                let mut held = Vec::new();
                                let report = runtime.finish(&strand, result, &target, &mut held);
                                shower.results(held);
                                report
                            } else {
                                runtime.finish(&strand, result, &target, out)
                            };
                            if let Some(token) = failed_at {
                                if let Err(e) = watch.failed_at(key, &token) {
                                    failures.push(CliError::failed("the run reported something this command cannot show").context(e.to_string()).ours());
                                }
                            }
                            let outcome = if killed {
                                RunOutcome::Aborted
                            } else {
                                control.outcome(report.failure.is_some(), report.tolerated)
                            };
                            // What could not be written where it was asked is
                            // given to the person another way, before the
                            // summary and the error that says why.
                            let delivered = match &report.failure {
                                Some(StrandFailure::Emit(refusal)) => {
                                    let sink = if holds_results { Stdout::Held } else { Stdout::Out(&mut *out) };
                                    deliver_unsaved(ctx, refusal, &mut shower, sink, results_on_terminal)
                                }
                                _ => Vec::new(),
                            };
                            if let Err(e) = say_notes(ctx, registry, &mut shower, &report) {
                                failures.push(e);
                            }
                            if let Some(mut failure) = report_failure(registry, &strand, &report, ctx.term.verbosity >= 1) {
                                for line in delivered {
                                    failure = failure.with_context(line);
                                }
                                if outcome != RunOutcome::Aborted {
                                    failures.push(failure);
                                }
                            }
                            (outcome, written(&report))
                        }
                        Err(join) if join.is_cancelled() => (RunOutcome::Aborted, Vec::new()),
                        Err(join) => {
                            failures.push(CliError::failed("a run ended unexpectedly").context(join.to_string()).ours());
                            (RunOutcome::Failed, Vec::new())
                        }
                    };
                    if let Err(e) = watch.end_run(key, outcome.clone()) {
                        failures.push(CliError::failed("the run reported something this command cannot show").context(e.to_string()).ours());
                    }
                    shower.run_ended(&watch, key, &outputs, names_outputs);
                    outcomes.push(outcome);
                }
            }
        }
    }
    // While the stop's verdict is awaited the block is still up: the view's
    // keys go on doing what they offer.
    let interrupted = async {
        loop {
            tokio::select! {
                key = shower.key() => match key {
                    Key::Interrupt => return Ok(()),
                    Key::View(key) => {
                        shower.press(&watch, key);
                        shower.tick(&watch, control.phase())?;
                    }
                },
                () = interrupts.next() => return Ok(()),
            }
        }
    };
    let verdict = last_verdict(stop_verdict.take(), killed, interrupted).await?;
    if let Some(verdict) = verdict {
        say_verdict(&mut shower, verdict);
    }
    let _ = control.ask(RunAsk::Drained);
    shower.tick(&watch, control.phase())?;
    if !not_started.is_empty() {
        let line = format!("{} not started: {}", not_started.len(), not_started.join(", "));
        shower.say(&line, serde_json::json!({ "type": "not_started", "runs": not_started }));
        outcomes.push(RunOutcome::Stopped);
    }
    shower.close()?;
    let outcome = join_outcomes(outcomes);
    // A lookup's run is not the command's: its records are what it found.
    if ctx.term.json && showing.is_some() {
        super::term::emit_record(&serde_json::json!({
            "type": "finished",
            "outcome": super::live::outcome_word(&outcome),
            "exit": Exit::Run(outcome.clone()).code(),
        }));
    }
    let style = ctx.term.style;
    let last = failures.pop();
    for failure in failures {
        if ctx.term.json {
            super::term::emit_record(&failure.record());
        }
        eprint!("{}", failure.render(&style));
    }
    match last {
        Some(mut failure) => {
            failure.exit = Exit::Run(outcome);
            Err(failure)
        }
        None => Ok(Exit::Run(outcome)),
    }
}

/// `capdag run` before its runs start: the capabilities are fetched, the inputs
/// read and the machine planned. A Ctrl-C then ends the command at once, as it
/// ends any program, and says so: there is nothing to finish, and nothing was
/// written.
pub struct Preparing(tokio::task::AbortHandle);

impl Preparing {
    pub fn until_the_runs(json: bool) -> Self {
        let task = tokio::spawn(async move {
            // Where Ctrl-C cannot be listened for it is left to end the command.
            let Ok(mut interrupts) = Interrupts::listen(true) else { return };
            interrupts.next().await;
            let stopped = CliError::ended(Ended::Stopped, "stopped before the run began: nothing was written");
            if json {
                emit_record(&stopped.record());
            }
            eprint!("{}", stopped.render(&super::term::Style::plain()));
            std::process::exit(stopped.exit.code());
        });
        Self(task.abort_handle())
    }

    /// The runs start, and take Ctrl-C from here.
    fn over(&self) {
        self.0.abort();
    }
}

impl Drop for Preparing {
    fn drop(&mut self) {
        self.over();
    }
}

/// The Ctrl-C signals this process is sent, from [`Interrupts::listen`] on.
///
/// One listener is kept for as long as the runs go: it holds a signal that
/// comes while something else is being handled until it is asked for the next.
/// `tokio::signal::ctrl_c()` made anew each time it is waited on hears only
/// what comes during that wait, and a Ctrl-C between two waits is lost.
pub(super) struct Interrupts(Option<InterruptListener>);

#[cfg(unix)]
type InterruptListener = tokio::signal::unix::Signal;
#[cfg(windows)]
type InterruptListener = tokio::signal::windows::CtrlC;

impl Interrupts {
    /// Listen from now on; or, when Ctrl-C is not a signal here
    /// (`by_signal` is false), never hear one.
    pub(super) fn listen(by_signal: bool) -> CliResult<Self> {
        if !by_signal {
            return Ok(Self(None));
        }
        #[cfg(unix)]
        let listener = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt());
        #[cfg(windows)]
        let listener = tokio::signal::windows::ctrl_c();
        listener
            .map(|listener| Self(Some(listener)))
            .map_err(|e| CliError::failed("Ctrl-C could not be listened for, so the run could not be stopped")
                .context(e.to_string())
                .hint("run it in a terminal with --progress live, which reads Ctrl-C as a key"))
    }

    /// The next signal not yet taken. Dropped before it resolves, it takes
    /// none.
    pub(super) async fn next(&mut self) {
        match &mut self.0 {
            Some(listener) => {
                listener.recv().await;
            }
            None => std::future::pending().await,
        }
    }
}

/// How long the cartridge that downloads a model has to end once a person
/// stopped it. Part of a model is of no use, so there is nothing to finish.
const DOWNLOAD_GRACE: Duration = Duration::from_secs(1);

/// What a person, or the grace running out, asks of the runs: the model
/// decides, and this does what it decided.
#[allow(clippy::too_many_arguments)]
fn act(
    control: &Arc<RunControl>,
    runtime: &Arc<dyn RunHost>,
    shower: &mut Shower,
    watch: &mut Watch,
    ask: RunAsk,
    grace_deadline: &mut Option<tokio::time::Instant>,
    stop_verdict: &mut Option<tokio::task::JoinHandle<Result<StopInputsOutcome, StopInputsError>>>,
    killed: &mut bool,
    aborts: &[tokio::task::AbortHandle],
) {
    // A model's download has nothing that started and could finish soon: the
    // first Ctrl-C asks for the abort too, and the command says at its end
    // what is kept.
    if ask == RunAsk::Interrupt && control.phase() == RunPhase::Running && watch.runs.values().any(|run| run.downloads.is_some()) {
        control.ask(RunAsk::Interrupt);
        if control.ask(RunAsk::Interrupt) == RunAct::Cancel {
            watch.close_live_inputs();
            *grace_deadline = Some(tokio::time::Instant::now() + DOWNLOAD_GRACE);
        }
        return;
    }
    match control.ask(ask) {
        RunAct::None | RunAct::Finish => {}
        RunAct::Stop => {
            watch.close_live_inputs();
            shower.say(
                "Stopping: nothing new starts; what started finishes and is written. Ctrl-C again aborts.",
                serde_json::json!({ "type": "stopping" }),
            );
            // The live feeds are closed and their end awaited off the loop: the
            // run goes on meanwhile, and an abort is not held up by it. The
            // run's admission is already closed (by the ask above).
            let runtime = runtime.clone();
            *stop_verdict = Some(tokio::spawn(async move {
                match runtime.stop_live_inputs().await {
                    Err(StopInputsError::NothingToStop) => Ok(StopInputsOutcome::default()),
                    verdict => verdict,
                }
            }));
        }
        RunAct::Cancel => {
            watch.close_live_inputs();
            shower.say(
                &format!(
                    "Aborting: the cartridges are cancelled and have {} s to end. Ctrl-C again ends them now.",
                    ABORT_GRACE.as_secs()
                ),
                serde_json::json!({ "type": "aborting", "grace_seconds": ABORT_GRACE.as_secs() }),
            );
            *grace_deadline = Some(tokio::time::Instant::now() + ABORT_GRACE);
        }
        RunAct::Kill => {
            *grace_deadline = None;
            *killed = true;
            for abort in aborts {
                abort.abort();
            }
            shower.say("Aborted.", serde_json::json!({ "type": "aborted" }));
        }
    }
}

/// The stop's verdict on the live feeds once the runs have ended: they can end
/// before it is in, and it is still said. An aborted run's feeds may never end
/// cleanly, so there is nothing to wait for; and `interrupted` ends the wait.
async fn last_verdict(
    pending: Option<tokio::task::JoinHandle<Result<StopInputsOutcome, StopInputsError>>>,
    killed: bool,
    interrupted: impl std::future::Future<Output = CliResult<()>>,
) -> CliResult<Option<Result<Result<StopInputsOutcome, StopInputsError>, tokio::task::JoinError>>> {
    let Some(mut pending) = pending else { return Ok(None) };
    if killed {
        pending.abort();
        return Ok(None);
    }
    tokio::select! {
        verdict = &mut pending => Ok(Some(verdict)),
        interrupted = interrupted => {
            pending.abort();
            interrupted.map(|()| None)
        }
    }
}

/// The stop's verdict on the live feeds, once they have ended.
fn say_verdict(
    shower: &mut Shower,
    verdict: Result<Result<StopInputsOutcome, StopInputsError>, tokio::task::JoinError>,
) {
    match verdict {
        Ok(Ok(outcome)) if outcome == StopInputsOutcome::default() => {}
        Ok(Ok(outcome)) => shower.say(
            &format!(
                "Live input stopped: {} tap(s) closed, {} feed(s) stopped, {} ended.",
                outcome.host_taps_closed, outcome.feed_requests_stopped, outcome.feeds_ended
            ),
            serde_json::json!({
                "type": "stopped_input",
                "taps_closed": outcome.host_taps_closed,
                "feeds_stopped": outcome.feed_requests_stopped,
                "feeds_ended": outcome.feeds_ended,
            }),
        ),
        Ok(Err(error)) => shower.say(
            &format!("The live input did not stop cleanly: {error}"),
            serde_json::json!({ "type": "stop_failed", "message": error.to_string() }),
        ),
        Err(join) => shower.say(
            &format!("The stop did not finish: {join}"),
            serde_json::json!({ "type": "stop_failed", "message": join.to_string() }),
        ),
    }
}

fn written(report: &StrandReport) -> Vec<String> {
    report
        .outputs
        .values()
        .flat_map(|output| match output {
            EmittedOutput::Files(files) => files.iter().map(|f| f.display().to_string()).collect(),
            EmittedOutput::Stdout | EmittedOutput::NotProduced => Vec::new(),
        })
        .collect()
}

/// What a finished strand did other than simply complete, said with names.
fn say_notes(ctx: &Ctx, registry: &FabricRegistry, shower: &mut Shower, report: &StrandReport) -> CliResult<()> {
    for note in &report.notes {
        let item = |item: &Option<usize>| item.map(|i| format!(" (item {})", i + 1)).unwrap_or_default();
        let (line, record) = match note {
            StrandNote::NotProduced { output, media_urn } => (
                format!("not produced: {output} ({}) — the branch that makes it did not fire", names::media_urn(registry, media_urn)?),
                serde_json::json!({ "type": "not_produced", "output": output, "urn": media_urn }),
            ),
            StrandNote::Skipped { cap_urn, item: at, absent } => (
                format!("skipped: {}{} — it needs {}, which was not produced", names::cap_urn(registry, cap_urn)?, item(at), absent.join(", ")),
                serde_json::json!({ "type": "skipped", "step": names::cap_urn(registry, cap_urn)?, "urn": cap_urn, "item": at, "absent": absent }),
            ),
            StrandNote::Retried { cap_urn, item: at, attempt, failure } => (
                format!(
                    "retried: {}{}, attempt {attempt} failed {}: {}",
                    names::cap_urn(registry, cap_urn)?,
                    item(at),
                    failure_identity(failure),
                    one_line(&failure.message)
                ),
                serde_json::json!({
                    "type": "retried", "step": names::cap_urn(registry, cap_urn)?, "urn": cap_urn, "item": at,
                    "attempt": attempt, "class": failure.class.to_string(), "code": failure.code, "message": failure.message,
                    "arg_urn": failure.arg_urn,
                }),
            ),
            StrandNote::Tolerated { cap_urn, item: at, failure, earlier_attempts } => (
                format!(
                    "failed: {}{} {} — {}{}; the run went on without it",
                    names::cap_urn(registry, cap_urn)?,
                    item(at),
                    failure_identity(failure),
                    one_line(&failure.message),
                    if *earlier_attempts > 0 { format!(" (after {earlier_attempts} earlier attempts)") } else { String::new() }
                ),
                serde_json::json!({
                    "type": "tolerated", "step": names::cap_urn(registry, cap_urn)?, "urn": cap_urn, "item": at,
                    "class": failure.class.to_string(), "code": failure.code, "message": failure.message,
                    "arg_urn": failure.arg_urn,
                }),
            ),
            StrandNote::Stopped { cap_urn } => (
                format!("{}: the run was stopped before it finished", names::cap_urn(registry, cap_urn)?),
                serde_json::json!({ "type": "step_stopped", "step": names::cap_urn(registry, cap_urn)?, "urn": cap_urn }),
            ),
            StrandNote::Dropped { cap_urn, item: at, message } => (
                format!(
                    "dropped: item {} — {} failed: {}; the other items were kept",
                    at + 1,
                    names::cap_urn(registry, cap_urn)?,
                    one_line(message)
                ),
                serde_json::json!({
                    "type": "dropped", "step": names::cap_urn(registry, cap_urn)?, "urn": cap_urn, "item": at,
                    "message": message,
                }),
            ),
        };
        // The summary names the items that failed, the first of them, and
        // counts the rest: each is said on its own line with -v.
        let of_an_item =
            matches!(note, StrandNote::Dropped { .. } | StrandNote::Tolerated { item: Some(_), .. });
        let asked = if of_an_item { 1 } else { 0 };
        if ctx.term.verbosity >= asked || ctx.term.json {
            shower.say(&line, record);
        }
    }
    Ok(())
}

/// The failure a finished strand ended with, as an error a person can act on.
fn report_failure(registry: &FabricRegistry, strand: &StrandPlan, report: &StrandReport, verbose: bool) -> Option<CliError> {
    match report.failure.as_ref()? {
        StrandFailure::Run(error) => Some(explain(registry, strand, error, verbose)),
        StrandFailure::Emit(refusal) => Some(
            CliError::failed("the run's results could not be written")
                .context(refusal.reason.clone())
                .hint(if refusal.reason.contains("--force") {
                    "pass --force to overwrite them, or -o <dir> to write them elsewhere".to_string()
                } else {
                    "write them elsewhere: -o <dir>, a folder you may write to on a disk with room".to_string()
                }),
        ),
    }
}

/// Where what a command writes for stdout goes from a run.
enum Stdout<'a> {
    /// Held by the live view, drawn on the terminal stdout is: printed above
    /// its block.
    Held,
    /// Written here.
    Out(&'a mut dyn std::io::Write),
}

/// Give the person what a run made and could not write where it was asked,
/// and say how each was given, for the error to name. Text is written to
/// stdout, each under its name when stdout is a terminal; anything else is
/// written to stdout when stdout is a pipe or a file, and kept in a directory
/// of its own when stdout is a terminal, where its bytes would be noise.
/// Under `--json` stdout is records only: everything is kept, and each kept
/// file is named in an `unsaved` record.
fn deliver_unsaved(
    ctx: &Ctx,
    refusal: &capdag::orchestrator::EmitRefusal,
    shower: &mut Shower,
    mut stdout: Stdout<'_>,
    to_terminal: bool,
) -> Vec<String> {
    use capdag::orchestrator::{is_text_media, UnsavedContent};
    let mut printed: Vec<String> = Vec::new();
    let mut said: Vec<String> = Vec::new();
    let mut kept_in: Option<PathBuf> = None;
    for item in &refusal.unsaved {
        let printable = !ctx.term.json && (is_text_media(&item.media_urn) || !to_terminal);
        if printable {
            if to_terminal {
                shower.say(&format!("{}, not saved:", item.file_name), serde_json::Value::Null);
            }
            let given = match &item.content {
                UnsavedContent::Bytes(data) => Ok(data.clone()),
                UnsavedContent::Part(part) => std::fs::read(part),
            }
            .and_then(|mut data| {
                // On a terminal the next name starts a line of its own.
                if to_terminal && !data.ends_with(b"\n") {
                    data.push(b'\n');
                }
                match &mut stdout {
                    Stdout::Held => {
                        shower.results(data);
                        Ok(())
                    }
                    Stdout::Out(out) => out.write_all(&data).and_then(|()| out.flush()),
                }
            })
            .and_then(|()| match &item.content {
                UnsavedContent::Part(part) => std::fs::remove_file(part),
                UnsavedContent::Bytes(_) => Ok(()),
            });
            match given {
                Ok(()) => printed.push(item.file_name.clone()),
                Err(e) => said.push(format!("{} could not be written to stdout either: {e}", item.file_name)),
            }
            continue;
        }
        let dir = match &kept_in {
            Some(dir) => dir.clone(),
            None => match tempfile::Builder::new().prefix("capdag-kept-").tempdir() {
                Ok(dir) => {
                    let dir = dir.keep();
                    kept_in = Some(dir.clone());
                    dir
                }
                Err(e) => {
                    said.push(match &item.content {
                        UnsavedContent::Part(part) => {
                            format!("{} could not be kept ({e}); it is at {}", item.file_name, part.display())
                        }
                        UnsavedContent::Bytes(_) => format!("{} could not be kept, and is lost: {e}", item.file_name),
                    });
                    continue;
                }
            },
        };
        // An item of a sequence is kept in its directory, as it would have
        // been written.
        let path = dir.join(&item.file_name);
        let folder = path.parent().expect("a name joined to a directory has one").to_path_buf();
        let kept = std::fs::create_dir_all(&folder).and_then(|()| match &item.content {
            UnsavedContent::Bytes(data) => std::fs::write(&path, data),
            // Across file systems a rename cannot move it: it is copied.
            UnsavedContent::Part(part) => std::fs::rename(part, &path)
                .or_else(|_| std::fs::copy(part, &path).and_then(|_| std::fs::remove_file(part))),
        });
        match kept {
            Ok(()) => {
                said.push(format!("kept instead: {}", path.display()));
                if ctx.term.json {
                    shower.say(
                        "",
                        serde_json::json!({ "type": "unsaved", "output": item.file_name, "kept": path.display().to_string() }),
                    );
                }
            }
            Err(e) => said.push(match &item.content {
                UnsavedContent::Part(part) => format!("{} could not be kept ({e}); it is at {}", item.file_name, part.display()),
                UnsavedContent::Bytes(_) => format!("{} could not be kept, and is lost: {e}", item.file_name),
            }),
        }
    }
    if !printed.is_empty() {
        said.insert(0, format!("written to stdout instead: {}", printed.join(", ")));
    }
    said
}

/// A run's failure, named by the step's alias and what its cartridge said.
/// With `verbose`, the URNs behind the names are said too.
pub fn explain(registry: &FabricRegistry, strand: &StrandPlan, error: &ExecutionError, verbose: bool) -> CliError {
    if let Some((id, dir)) = error.refused_cartridge() {
        return refused_cartridge(id, dir, error);
    }
    if let Some(refused) = error.not_used() {
        return not_used(registry, refused);
    }
    let step = error
        .step_token_id()
        .and_then(|token| {
            strand.plan.nodes.values().find_map(|node| match &node.node_type {
                ExecutionNodeType::Cap { token_id, cap_urn, .. } if token_id == token => Some(cap_urn.clone()),
                _ => None,
            })
        })
        .or_else(|| error.failure_cap_urn().map(str::to_string));
    let unnamed = names::Unnamed::default();
    let name = step.as_deref().map(|urn| unnamed.name(names::cap_urn(registry, urn), urn));
    // The longest first: one URN may begin another.
    let mut urns = error.urns();
    urns.sort_by_key(|urn| std::cmp::Reverse(urn.len()));
    let reason = urns
        .into_iter()
        .filter(|urn| !urn.is_empty())
        .fold(one_line(&error.failure_reason()), |said, urn| said.replace(urn, &unnamed.name(names::urn(registry, urn), urn)));
    let class = error.attribution_class();
    let said = super::failure::said_of(error.failure_code(), class, name.as_deref());
    // The failure's own next step, when its emit source said one — a peer's
    // refusal its step forwarded names the command that installs what is
    // missing — and otherwise the one its code points to. A step the person
    // cancelled has neither.
    let mut cli = match error.failure_hint().map(str::to_string).or(said.hint) {
        Some(hint) => CliError::failed(said.problem).context(reason).hint(hint),
        None => CliError::ended(Ended::Stopped, said.problem).with_context(reason),
    };
    // Under --json the record carries the failure as its source declared it:
    // the run's one record of it.
    let mut failure = serde_json::json!({
        "step": name,
        "urn": step,
        "class": class.to_string(),
        "code": error.failure_code(),
        "message": error.failure_reason(),
        "arg_urn": error.failure_arg_urn(),
        "hint": error.failure_hint(),
    });
    if let Some(registry) = super::ctx::registry_record(error) {
        failure["registry"] = registry;
    }
    cli = cli.with_failure(failure);
    if let Some(arg) = error.failure_arg_urn() {
        cli = cli.with_context(format!("about its argument {}", unnamed.name(names::media_urn(registry, arg), arg)));
        if verbose {
            cli = cli.with_context(format!("argument: {arg}"));
        }
    }
    if verbose {
        if let Some(urn) = &step {
            cli = cli.with_context(format!("step: {urn}"));
        }
        if let Some(code) = error.failure_code() {
            cli = cli.with_context(format!("code: {code} ({class})"));
        }
    }
    unnamed.said_in(cli)
}

/// An installed cartridge the run needs, and does not use: which one, why,
/// and the commands that replace it with the one the registry has for this
/// capdag.
pub fn refused_cartridge(id: &str, dir: &Path, error: &ExecutionError) -> CliError {
    let reason = match error {
        ExecutionError::StepFailed { source, .. } => source.to_string(),
        other => other.to_string(),
    };
    CliError::failed(format!("the installed {id} cannot be used"))
        .context(one_line(&reason))
        .context(format!("it is in {}", dir.display()))
        .hint(format!(
            "replace it with the registry's: {}",
            capdag::orchestrator::executor::replace_refused_cartridge(id, dir)
        ))
}

/// An installed cartridge that is not used, for want of which nothing runs: what it
/// provides, or may, why it is not used, and what to do about it.
pub fn not_used(registry: &FabricRegistry, refused: &NotUsed) -> CliError {
    let unnamed = names::Unnamed::default();
    let cap = unnamed.name(names::cap_urn(registry, &refused.cap_urn), &refused.cap_urn);
    let NotUsed { id, version, hint, .. } = refused;
    let why = refused.why_on_one_line();
    let error = match refused.known {
        true => CliError::failed(format!("the installed {id} cannot be used")).context(format!("{id} {version} provides {cap}. {why}")),
        false => CliError::failed(format!("nothing in use here provides {cap}"))
            .context(format!("the installed {id} {version} may, and is not used. {why}")),
    };
    unnamed.said_in(error.context(format!("it is in {}", refused.version_dir.display())).hint(hint.clone()))
}

/// Show what the run fetches, or goes on without, before its steps can start. `-q`
/// says nothing of it, and a lookup's run is not shown.
fn hear(registry: &FabricRegistry, shower: &mut Shower, news: &DownloadNews) {
    match (news, &shower) {
        (DownloadNews::Without(_), Shower::Quiet(_) | Shower::Silent) => {}
        (DownloadNews::Without(refused), _) => {
            let (line, record) = without_said(registry, refused);
            shower.say(&line, record);
        }
        _ => shower.download(news),
    }
}

/// What is said of an installed cartridge a run goes on without: a line, and a
/// record.
pub fn without_said(registry: &FabricRegistry, refused: &NotUsed) -> (String, serde_json::Value) {
    let cap = names::cap_urn(registry, &refused.cap_urn).unwrap_or_else(|_| refused.cap_urn.clone());
    let NotUsed { id, version, .. } = refused;
    let why = refused.why_on_one_line();
    let line = match refused.known {
        true => format!("Running without {id} {version}, which provides {cap} too: {why}"),
        false => format!("Running without {id} {version}, which may be the one you meant for {cap}: {why}"),
    };
    let record = serde_json::json!({
        "type": "without",
        "cartridge": id,
        "version": version,
        "from": refused.from(),
        "cap": refused.cap_urn,
        "known": refused.known,
        "why": why,
    });
    (line, record)
}

/// A failure's declared identity: `[class/CODE]`, or `[class]` with no code.
fn failure_identity(failure: &capdag::orchestrator::StepFailure) -> String {
    match &failure.code {
        Some(code) => format!("[{}/{code}]", failure.class),
        None => format!("[{}]", failure.class),
    }
}

/// A message on one line: a cartridge's multi-line debug text, flattened.
fn one_line(message: &str) -> String {
    message.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    // TEST8985: every example of a `--selector` the command shows — in the
    // option's help, in the refusal of one that is no selector, and in the hint
    // of one that is no live feed's — is a selector that stops the capture.
    #[test]
    fn test8985_every_selector_the_command_shows_is_one_it_takes() {
        use clap::CommandFactory;
        let command = super::super::Cli::command();
        let run = command.find_subcommand("run").expect("the command has run");
        let help = run
            .get_arguments()
            .find(|arg| arg.get_id() == "selector")
            .and_then(|arg| arg.get_help())
            .expect("--selector has a help text")
            .to_string();
        let hint = selector_bytes(Some("{not a selector")).err().and_then(|e| e.hint().map(str::to_string)).expect("a refused selector has a hint");
        for shown in [help, f::refusal::says(f::Refusal::SelectorUnread), hint] {
            let example = shown.split('\'').nth(1).unwrap_or_else(|| panic!("no quoted example in: {shown}"));
            let selector = capdag::bifaci::live_feed::LiveFeedSelector::parse(example.as_bytes())
                .unwrap_or_else(|e| panic!("the example {example} is refused: {e}"));
            assert_eq!(selector.stop.duration_ms, Some(5000), "{example}");
        }
    }

    // TEST8570: a live source's results are named by the machine input it was
    // given to, as the notation names it, never by its media URN made into a
    // file name; a file's by its name as given, spaces and all; stdin's
    // `stdin`. Each is called what the line gave where a person is told.
    #[test]
    fn test8570_a_live_source_is_named_by_its_machine_input() {
        assert_eq!(
            source_naming(Given::Live("media:audio;live;microphone"), "speech").unwrap(),
            ("speech".to_string(), "the live source media:audio;live;microphone given to speech".to_string())
        );
        assert_eq!(
            source_naming(Given::File(Path::new("cvs/Ana Souza.pdf")), "cv").unwrap(),
            ("Ana Souza".to_string(), "cvs/Ana Souza.pdf".to_string())
        );
        assert_eq!(source_naming(Given::Stdin, "doc").unwrap(), ("stdin".to_string(), "stdin".to_string()));
        assert_eq!(
            source_naming(Given::Text, "question").unwrap(),
            ("question".to_string(), "the text given to question".to_string())
        );
        assert!(source_naming(Given::File(Path::new("/")), "doc").is_err(), "a path with no file name is refused");
    }

    // TEST8568: what a machine written inline makes and reads no input is
    // named by its first step as the notation writes it: the alias the
    // wiring gives the step, not the cap's alias in the fabric nor its URN.
    #[test]
    fn test8568_an_inline_machine_is_named_by_its_first_steps_alias() {
        let notation = "[say cap:in=\"media:void\";test-dag-say;out=\"media:dag-said;enc=utf8\"]\
                        [words cap:in=\"media:enc=utf8\";test-dag-words;out=\"media:dag-word;enc=utf8\"]\
                        [(text=\"hello\") -> say -> s][s -> words -> w]";
        assert_eq!(first_step(notation).unwrap(), "say");
        assert_eq!(first_step("[cv -> disbind-pdf -> text] [text -> make-multiple-decisions-en -> answers]").unwrap(), "disbind-pdf");
    }

    // TEST20152: a step whose cartridge's ERR carried a hint — a peer's
    // refusal it forwarded, naming the command that installs the cartridge
    // the peer call needed — ends with that hint as its `hint:` line, not the
    // one its code would point to. Without a hint, the code's says it.
    #[test]
    fn test20152_a_failure_that_carries_a_hint_is_shown_with_it() {
        let registry = FabricRegistry::new_for_test();
        let strand = StrandPlan {
            strand: 0,
            plan: capdag::planner::MachinePlan::new("summarize"),
            node_names: std::collections::HashMap::new(),
        };
        let failure = |hint: Option<&str>| ExecutionError::CartridgeExecutionFailed {
            cap_urn: r#"cap:in="media:enc=utf8";summarize;out="media:enc=utf8""#.to_string(),
            code: Some("CARTRIDGE_INSTALL_FAILED".to_string()),
            class: capdag::failure::AttributionClass::Environment,
            details: "ggufcartridge provides the inference cap and is not installed, and installing it failed"
                .to_string(),
            arg_urn: None,
            hint: hint.map(str::to_string),
        };

        let hinted = explain(&registry, &strand, &failure(Some("capdag cartridge install ggufcartridge")), false);
        assert_eq!(hinted.hint(), Some("capdag cartridge install ggufcartridge"));
        let shown = hinted.render(&super::super::term::Style::plain());
        assert!(shown.ends_with("\nhint: capdag cartridge install ggufcartridge\n"), "{shown}");
        assert!(shown.contains("ggufcartridge provides the inference cap"), "{shown}");

        let plain = explain(&registry, &strand, &failure(None), false);
        let hint = plain.hint().expect("CARTRIDGE_INSTALL_FAILED points somewhere");
        assert!(hint.starts_with("check the connection, then see which cartridge it is and install it: "), "{hint}");
    }

    // TEST20280: what a run says of a step that failed calls the capability
    // and what it was sent by their names, never by their URNs.
    #[test]
    fn test20280_a_failed_step_is_said_without_a_urn() {
        use capdag::machine::test_fixtures::{build_cap, registry_with};
        const URN: &str = r#"cap:in="media:document";disbind;out="media:enc=utf8""#;
        let mut disbind = build_cap(URN, "Extract Text", &["media:document"], "media:enc=utf8");
        disbind.aliases = vec!["disbind".to_string()];
        let urn = disbind.urn.to_string();
        let registry = registry_with(vec![disbind]);
        capdag::machine::test_fixtures::seed_media_titles(&registry, &["media:enc=utf8;ext=txt"]);
        let strand = StrandPlan {
            strand: 0,
            plan: capdag::planner::MachinePlan::new("disbind"),
            node_names: std::collections::HashMap::new(),
        };
        for error in [
            ExecutionError::CartridgeNotFound { cap_urn: urn.clone() },
            ExecutionError::CartridgeNotChosen { cap_urn: urn.clone(), providers: vec!["a".into(), "b".into()] },
            ExecutionError::AbstractCapNotNarrowed {
                cap_urn: urn.clone(),
                input: "media:enc=utf8;ext=txt".to_string(),
                detail: "no concrete cap specializes 'disbind' for input 'media:enc=utf8;ext=txt'".to_string(),
            },
        ] {
            let shown = explain(&registry, &strand, &error, false).render(&super::super::term::Style::plain());
            assert!(shown.contains("disbind"), "{shown}");
            assert!(!shown.contains("cap:"), "{shown}");
        }
    }

    fn feeds_stopped() -> StopInputsOutcome {
        StopInputsOutcome { host_taps_closed: 1, feed_requests_stopped: 1, feeds_ended: 1 }
    }

    // TEST20122: the runs end before the stop's verdict on their live feeds is
    // in, and the verdict is still what is said. The verdict is held back on a
    // channel until the runs have ended, so the order is fixed, not timed.
    #[tokio::test]
    async fn test20122_a_stop_verdict_still_out_when_the_runs_end_is_said() {
        let (send, receive) = tokio::sync::oneshot::channel();
        let pending = tokio::spawn(async move { receive.await.expect("the verdict is sent") });
        assert!(!pending.is_finished(), "the verdict is not in when the runs end");
        let (said, ()) = tokio::join!(last_verdict(Some(pending), false, std::future::pending::<CliResult<()>>()), async {
            send.send(Ok(feeds_stopped())).expect("the verdict is awaited");
        });
        match said.expect("waiting for the verdict does not fail") {
            Some(Ok(Ok(outcome))) => assert_eq!(outcome, feeds_stopped()),
            other => panic!("the verdict that came in after the runs ended is said: {other:?}"),
        }
        assert!(last_verdict(None, false, std::future::pending::<CliResult<()>>()).await.unwrap().is_none(), "no stop, no verdict");
    }

    // TEST20123: an aborted run's verdict is not waited for, nor is one an
    // interrupt cuts short: neither is said, and the stop is abandoned.
    #[tokio::test]
    async fn test20123_an_aborted_or_interrupted_wait_says_no_verdict() {
        let never = || tokio::spawn(std::future::pending::<Result<StopInputsOutcome, StopInputsError>>());
        let aborted = never();
        let watched = aborted.abort_handle();
        assert!(last_verdict(Some(aborted), true, std::future::pending::<CliResult<()>>()).await.unwrap().is_none());
        tokio::task::yield_now().await;
        assert!(watched.is_finished(), "the abandoned stop is ended");
        let interrupted = never();
        let watched = interrupted.abort_handle();
        assert!(last_verdict(Some(interrupted), false, std::future::ready(Ok(()))).await.unwrap().is_none());
        tokio::task::yield_now().await;
        assert!(watched.is_finished(), "the abandoned stop is ended");
    }

    /// One Ctrl-C, sent to this process while the loop that shows the runs is
    /// at work on something else.
    #[cfg(unix)]
    mod interrupted {
        use super::*;
        use crate::cli::host::HostError;
        use crate::cli::term::{ColorChoice, Term};
        use crate::scenario::host::ScenarioHost;
        use crate::scenario::world::{FabricSnapshot, World};
        use capdag::orchestrator::cli_session::StrandHandle;
        use capdag::orchestrator::executor::HostableCartridge;
        use capdag::orchestrator::RunArgumentLedger;
        use capdag::{CapProgressFn, PipelineResult};
        use std::sync::Mutex;
        use tokio::signal::unix::{signal, SignalKind};

        /// A signal is the whole process's: one test sends them at a time.
        static SIGNALS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

        /// How many events wait to be handled when the Ctrl-C comes: handling
        /// them takes far longer than a signal takes to arrive.
        const WAITING_EVENTS: usize = 200_000;

        fn send_interrupt() {
            assert_eq!(unsafe { libc::raise(libc::SIGINT) }, 0, "the interrupt is sent");
        }

        fn ended(strand: StrandPlan) -> capdag::orchestrator::cli_session::StrandRun {
            (strand, Err(ExecutionError::HostError("the test's strand makes nothing".to_string())))
        }

        fn nothing_made() -> StrandReport {
            StrandReport { failure: None, tolerated: false, notes: Vec::new(), outputs: Default::default() }
        }

        /// Run `strands` empty strands on `host`, whose Ctrl-C is a signal.
        async fn run_on(host: Arc<dyn RunHost>, strands: usize) -> Exit {
            let world: World = serde_json::from_value(serde_json::json!({ "description": "no cartridge", "fabric": "none" }))
                .expect("a world with nothing in it");
            let fabric = FabricSnapshot {
                anchor: "https://fabric.invalid".to_string(),
                manifest_version: 1,
                caps: Vec::new(),
                media: Vec::new(),
                aliases: Vec::new(),
            };
            let root = tempfile::tempdir().expect("a folder for the world");
            let engine = Arc::new(ScenarioHost::new("interrupted", world, fabric, root.path(), 1.0).expect("the world is served"));
            let registry = engine.registry();
            let term = Term::decide(false, true, ColorChoice::Never, 0, false, false);
            let ctx = Ctx::new(term, true, engine, Vec::new(), vec!["capdag".to_string()]);
            let planned = |strand| PlannedStrand {
                strand: StrandPlan { strand, plan: capdag::planner::MachinePlan::new("feed"), node_names: HashMap::new() },
                inputs: HashMap::new(),
                is_sequence: HashMap::new(),
                cap_arguments: HashMap::new(),
            };
            let run = PlannedRun {
                downloads: None,
                label: "feed".to_string(),
                strands: (0..strands).map(planned).collect(),
                sources: Vec::new(),
                given: Vec::new(),
                slots: vec![Vec::new(); strands],
                machine_name: "feed".to_string(),
            };
            let settings = RunSettings { output: None, file: None, force: false };
            let mut value = Vec::new();
            execute(&ctx, &registry, &settings, None, host, vec![run], false, Results::Into(&mut value))
                .await
                .expect("a stopped run is no failure")
        }

        /// Two strands: one that ends at once, and a feed that gives until it
        /// is stopped. While the end of the first is handled the feed's events
        /// pile up, and the Ctrl-C comes as they are being handled.
        struct BusyFeed {
            feed: Mutex<Option<CapProgressFn>>,
            handling: Arc<tokio::sync::Notify>,
        }

        #[async_trait::async_trait]
        impl RunHost for BusyFeed {
            fn downloads(&self) -> Arc<capdag::orchestrator::executor::Downloads> {
                Arc::default()
            }

            fn spawn(
                &self,
                observer: &RunObserver,
                key: RunKey,
                planned: PlannedStrand,
                control: Arc<RunControl>,
            ) -> Result<StrandHandle, (StrandPlan, ExecutionError)> {
                let strand = planned.strand;
                let ledger = Arc::new(RunArgumentLedger::new(&strand.plan, HashMap::new()).expect("no arguments"));
                let task = if key.strand == 0 {
                    tokio::spawn(async move { ended(strand) })
                } else {
                    *self.feed.lock().unwrap() = observer.callbacks(key).progress;
                    let handling = self.handling.clone();
                    tokio::spawn(async move {
                        handling.notified().await;
                        send_interrupt();
                        control.admission_closed().await;
                        ended(strand)
                    })
                };
                Ok(StrandHandle { key, ledger, task })
            }

            fn finish(
                &self,
                strand: &StrandPlan,
                _result: Result<PipelineResult, ExecutionError>,
                _target: &EmitTarget,
                _stdout: &mut dyn std::io::Write,
            ) -> StrandReport {
                if strand.strand == 0 {
                    let feed = self.feed.lock().unwrap();
                    let give = feed.as_ref().expect("both strands were started");
                    for _ in 0..WAITING_EVENTS {
                        give(0.0, "cap:count", "an item");
                    }
                    self.handling.notify_one();
                }
                nothing_made()
            }

            async fn stop_live_inputs(&self) -> Result<StopInputsOutcome, StopInputsError> {
                Ok(feeds_stopped())
            }

            async fn inspect(&self, _: &str, _: HostableCartridge, _: &Path) -> Result<Option<Vec<String>>, HostError> {
                unreachable!("a run inspects no file")
            }
        }

        // TEST24880: one Ctrl-C that comes while the loop is busy with a
        // feed's events stops the run: it is held until the loop takes it, and
        // no second one is needed.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn test24880_one_ctrl_c_stops_a_run_busy_with_a_feeds_events() {
            let _alone = SIGNALS.lock().await;
            // Before any is sent: an interrupt nothing listens for ends the process.
            let _caught = signal(SignalKind::interrupt()).expect("interrupts are listened for");
            let host = Arc::new(BusyFeed { feed: Mutex::new(None), handling: Arc::new(tokio::sync::Notify::new()) });
            let exit = tokio::time::timeout(Duration::from_secs(30), run_on(host, 2))
                .await
                .expect("the Ctrl-C was lost: the run went on");
            assert_eq!(exit, Exit::Run(RunOutcome::Stopped));
        }

        /// A strand stopped by one Ctrl-C, whose feed never says it ended, and
        /// a second Ctrl-C that comes while what the strand made is written.
        struct UnendingStop {
            /// Told once the second interrupt has reached every listener.
            arrived: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
            written: Arc<std::sync::atomic::AtomicBool>,
        }

        #[async_trait::async_trait]
        impl RunHost for UnendingStop {
            fn downloads(&self) -> Arc<capdag::orchestrator::executor::Downloads> {
                Arc::default()
            }

            fn spawn(
                &self,
                _observer: &RunObserver,
                key: RunKey,
                planned: PlannedStrand,
                control: Arc<RunControl>,
            ) -> Result<StrandHandle, (StrandPlan, ExecutionError)> {
                let strand = planned.strand;
                let ledger = Arc::new(RunArgumentLedger::new(&strand.plan, HashMap::new()).expect("no arguments"));
                let (tell, arrived) = std::sync::mpsc::channel();
                *self.arrived.lock().unwrap() = Some(arrived);
                let task = tokio::spawn(async move {
                    // The first comes while the loop is idle.
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    send_interrupt();
                    control.admission_closed().await;
                    let mut second = signal(SignalKind::interrupt()).expect("interrupts are listened for");
                    tokio::spawn(async move {
                        second.recv().await;
                        let _ = tell.send(());
                    });
                    ended(strand)
                });
                Ok(StrandHandle { key, ledger, task })
            }

            fn finish(
                &self,
                _strand: &StrandPlan,
                _result: Result<PipelineResult, ExecutionError>,
                _target: &EmitTarget,
                _stdout: &mut dyn std::io::Write,
            ) -> StrandReport {
                send_interrupt();
                let arrived = self.arrived.lock().unwrap().take().expect("the strand was started");
                arrived.recv_timeout(Duration::from_secs(10)).expect("the second interrupt arrives");
                self.written.store(true, std::sync::atomic::Ordering::SeqCst);
                nothing_made()
            }

            async fn stop_live_inputs(&self) -> Result<StopInputsOutcome, StopInputsError> {
                std::future::pending().await
            }

            async fn inspect(&self, _: &str, _: HostableCartridge, _: &Path) -> Result<Option<Vec<String>>, HostError> {
                unreachable!("a run inspects no file")
            }
        }

        // TEST24881: a second Ctrl-C that comes while a stopped run's results
        // are written ends the wait for a feed that never says it ended.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn test24881_a_ctrl_c_while_results_are_written_ends_the_wait_for_the_feeds() {
            let _alone = SIGNALS.lock().await;
            let _caught = signal(SignalKind::interrupt()).expect("interrupts are listened for");
            let written = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let host = Arc::new(UnendingStop { arrived: Mutex::new(None), written: written.clone() });
            let exit = tokio::time::timeout(Duration::from_secs(30), run_on(host, 1)).await;
            assert!(written.load(std::sync::atomic::Ordering::SeqCst), "the first Ctrl-C stopped the run");
            assert_eq!(exit.expect("the second Ctrl-C was lost: the wait went on"), Exit::Run(RunOutcome::Stopped));
        }
    }
}
