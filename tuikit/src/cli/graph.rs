//! A machine drawn: `capdag graph` prints it, `capdag view` shows it in the
//! terminal, `capdag edit` edits it there.
//!
//! The picture is the one the desktop clients draw — inputs, steps with their
//! arguments, maps, gathers, outputs, what each edge carries — laid out in
//! terminal cells ([`crate::tui`]). `view` and `edit` take the whole terminal
//! (the alternate screen), because a graph a person moves around in needs it;
//! without a terminal `view` prints the picture as `graph` does, and `edit`
//! says to edit the file and `capdag run <machine> --explain` it. Under
//! `--json`, `graph` and `view` print the machine as records instead: its
//! nodes, its steps with their caps and arguments, and the edges between them.

use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::sync::Arc;

use super::explain;
use super::ctx::Ctx;
use super::error::{
    machine_path_unusable, stdout_unwritable, unreadable, working_directory_unreadable, CliError, CliResult, Exit,
};
use super::formal::{self as f, index, list};
use super::line::{MachineEntry, MachineFacts, Resolved};
use super::names;
use crate::tui::app::edit::{edit_session, CatalogCap, EditorOutcome, EditorSpec};
use crate::tui::app::TuiSettings;
use crate::tui::layout::{self, Arrangement, LayoutOptions, Lod};
use crate::tui::theme::{Appearance, ColorDepth, GlyphSet, Theme};
use super::term::outln;

/// `capdag graph --format`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Format {
    /// The machine drawn in terminal cells
    Text,
    /// Mermaid flowchart source
    Mermaid,
    /// Graphviz source
    Dot,
}

#[derive(Debug, clap::Args)]
pub struct GraphArgs {
    /// The machine: a .machine file, or written inline
    #[arg(value_name = "MACHINE")]
    pub machine: String,
    /// What to print
    #[arg(long, value_enum, default_value_t = Format::Text)]
    pub format: Format,
    /// Columns to fit the picture in (default: the terminal's width; text only)
    #[arg(long, value_name = "COLUMNS")]
    pub width: Option<u16>,
}

#[derive(Debug, clap::Args)]
pub struct ViewArgs {
    /// The machine: a .machine file, or written inline
    #[arg(value_name = "MACHINE")]
    pub machine: String,
    /// Inputs to run the machine on from the view, as `capdag run` takes them
    #[arg(value_name = "INPUTS")]
    pub inputs: Vec<String>,
    /// Where a run from the view writes its results, as `capdag run` takes it
    #[arg(short, long, value_name = "PATH")]
    pub output: Option<PathBuf>,
}

#[derive(Debug, clap::Args)]
pub struct EditArgs {
    /// The machine file; a new one is made when it is saved
    #[arg(value_name = "MACHINE")]
    pub machine: String,
    /// Inputs to run the machine on from the editor, as `capdag run` takes them
    #[arg(value_name = "INPUTS")]
    pub inputs: Vec<String>,
    /// Where a run from the editor writes its results, as `capdag run` takes it
    #[arg(short, long, value_name = "PATH")]
    pub output: Option<PathBuf>,
}

pub async fn graph(ctx: &Ctx, args: GraphArgs) -> CliResult<Exit> {
    let (mut world, m) = explain::showing_world(ctx, &args.machine).await?;
    let (text, width) = (args.format == Format::Text, args.width.is_some());
    let verdict = world.settle(&[], |w| ctx.decide(f::Command::Graph { m: m.clone(), text, width, w }, false)).await?;
    match &verdict {
        f::CliVerdict::Is { v: f::Verdict::Answers } => {}
        f::CliVerdict::Refused { r: r @ f::CliRefusal::WidthWithoutText } => {
            return Err(super::say::with_exit(
                CliError::usage(f::says(r)).hint(format!(
                    "--width fits the text picture; drawn as asked: {}",
                    super::Retyped::of(&ctx.argv).without("--width").line()
                )),
                &verdict,
            ))
        }
        f::CliVerdict::Refused { r: r @ f::CliRefusal::DrawingWithJson } => {
            let typed = super::Retyped::of(&ctx.argv);
            let records = typed.clone().without("--format").without("--width").line();
            // --width fits the text picture only: beside another format it
            // would be refused next, so the line offered leaves it out.
            let drawing = typed.without_switch("--json");
            let drawing = if text { drawing } else { drawing.without("--width") }.line();
            return Err(super::say::with_exit(
                CliError::usage(f::says(r)).hint(format!("the machine as records: {records}; or a drawing: {drawing}")),
                &verdict,
            ));
        }
        other => return Err(explain::showing_error(&world, &m, other)),
    }
    let entry = world.tables.machines[index(&m.base)].clone();
    let resolved = world.machine(index(&m.base)).and_then(MachineFacts::resolved).expect("a machine shown resolves");
    // Under --json the model has refused --format other than text and
    // --width: what is printed is the machine's records.
    let shown = if ctx.term.json { Shown::Records } else { Shown::Drawing { format: args.format, width: args.width } };
    show(ctx, &world.registry, &entry, resolved, shown).await
}

/// How a machine that resolves is shown on stdout.
enum Shown {
    /// `--json`: the machine as records.
    Records,
    /// A picture of it, for a person or a drawing program.
    Drawing { format: Format, width: Option<u16> },
}

/// A machine that resolves, shown as `shown` says.
async fn show(
    ctx: &Ctx,
    registry: &Arc<capdag::FabricRegistry>,
    entry: &MachineEntry,
    resolved: &Resolved,
    shown: Shown,
) -> CliResult<Exit> {
    let (format, width) = match shown {
        Shown::Records => {
            print_records(ctx, registry, entry, resolved)?;
            return Ok(Exit::Ok);
        }
        Shown::Drawing { format, width } => (format, width),
    };
    match format {
        Format::Text => print_picture(ctx, registry, &resolved.resolution, width).await?,
        Format::Mermaid | Format::Dot => {
            let mut plans = Vec::with_capacity(resolved.resolution.strand_count());
            for strand in 0..resolved.resolution.strand_count() {
                plans.push(
                    resolved
                        .resolution
                        .plan(strand, &capdag::orchestrator::machine_plan::RunInputs::declared())
                        .await
                        .map_err(|e| CliError::failed("the machine could not be drawn").context(e.to_string()).ours())?
                        .plan,
                );
            }
            // By alias; by URN with `-v`. A name that cannot be had fails the
            // drawing, which is then not shown.
            let urns = ctx.term.verbosity >= 1;
            let unnamed = names::Unnamed::default();
            let cap = |urn: &str| if urns { urn.to_string() } else { unnamed.name(names::cap_urn(registry, urn), urn) };
            let media = |urn: &str| if urns { urn.to_string() } else { unnamed.name(names::media_urn(registry, urn), urn) };
            let names = capdag::planner::DiagramNames { cap: &cap, media: &media };
            let source = if format == Format::Dot {
                capdag::planner::plans_to_dot(&plans, &names)
            } else {
                capdag::planner::plans_to_mermaid(&plans, &names)
            };
            unnamed.check()?;
            outln!("{source}");
        }
    }
    Ok(Exit::Ok)
}

/// A machine's render payload, as `capdag::orchestrator::machine_plan::ResolvedNotation::render_payload_json`
/// writes it: what the desktop clients draw, and what `--json` prints of a
/// machine. A field it does not carry is a defect, said as one.
#[derive(serde::Deserialize)]
struct Payload {
    strands: Vec<PayloadStrand>,
}

#[derive(serde::Deserialize)]
struct PayloadStrand {
    nodes: Vec<PayloadNode>,
    edges: Vec<PayloadStep>,
    input_anchor_nodes: Vec<String>,
    output_anchor_nodes: Vec<String>,
}

#[derive(serde::Deserialize)]
struct PayloadNode {
    id: String,
    urn: String,
    title: String,
    name: String,
}

#[derive(serde::Deserialize)]
struct PayloadStep {
    alias: String,
    cap_urn: String,
    title: String,
    is_loop: bool,
    retry: u64,
    on_error: String,
    included_as: Vec<String>,
    assignment: Vec<PayloadBinding>,
    outputs: Vec<PayloadOutput>,
}

#[derive(serde::Deserialize)]
struct PayloadBinding {
    cap_arg_media_urn: String,
    arg_name: String,
    is_main_input: bool,
    source_node: Option<String>,
    constant: Option<serde_json::Value>,
}

#[derive(serde::Deserialize)]
struct PayloadOutput {
    output_media_urn: String,
    output_name: String,
    is_main_output: bool,
    node: String,
}

/// The machine as records on stdout, for `--json`: the `machine` record
/// `run --explain` gives, then for each strand its `node`, `step` and `edge`
/// records. A node is a data position, named as the machine's text names it;
/// a step applies a capability, its arguments fed by nodes or given as
/// constants; an edge goes from a node to the argument of a step it feeds, or
/// from a step's output to the node it goes to.
fn print_records(ctx: &Ctx, registry: &Arc<capdag::FabricRegistry>, entry: &MachineEntry, resolved: &Resolved) -> CliResult<()> {
    let undrawn = |e: String| CliError::failed(format!("{} could not be given as records", entry.shown())).context(e).ours();
    let payload = resolved.resolution.render_payload_json().map_err(|e| undrawn(e.to_string()))?;
    let payload: Payload = serde_json::from_str(&payload)
        .map_err(|e| undrawn(format!("the machine's render payload is not what it is declared to be: {e}")))?;
    explain::show(ctx, registry, entry, resolved)?;
    let mut records = Vec::new();
    for (strand, part) in payload.strands.iter().enumerate() {
        for node in &part.nodes {
            records.push(serde_json::json!({
                "type": "node",
                "strand": strand,
                "id": node.id,
                "name": node.name,
                "media": names::media_urn(registry, &node.urn)?,
                "title": node.title,
                "urn": node.urn,
                "input": part.input_anchor_nodes.contains(&node.id),
                "output": part.output_anchor_nodes.contains(&node.id),
            }));
        }
        for step in &part.edges {
            let mut arguments = Vec::with_capacity(step.assignment.len());
            for binding in &step.assignment {
                let mut argument = serde_json::json!({
                    "name": binding.arg_name,
                    "media": names::media_urn(registry, &binding.cap_arg_media_urn)?,
                    "urn": binding.cap_arg_media_urn,
                    "main": binding.is_main_input,
                });
                match (&binding.source_node, &binding.constant) {
                    (Some(node), None) => argument["node"] = serde_json::json!(node),
                    (None, Some(value)) => argument["value"] = value.clone(),
                    _ => {
                        return Err(undrawn(format!(
                            "argument {} of step {} is fed by neither a node nor a constant, or by both",
                            binding.arg_name, step.alias
                        )))
                    }
                }
                arguments.push(argument);
            }
            let mut outputs = Vec::with_capacity(step.outputs.len());
            for output in &step.outputs {
                outputs.push(serde_json::json!({
                    "name": output.output_name,
                    "media": names::media_urn(registry, &output.output_media_urn)?,
                    "urn": output.output_media_urn,
                    "main": output.is_main_output,
                    "node": output.node,
                }));
            }
            records.push(serde_json::json!({
                "type": "step",
                "strand": strand,
                "id": step.alias,
                "step": names::cap_urn(registry, &step.cap_urn)?,
                "title": step.title,
                "urn": step.cap_urn,
                "map": step.is_loop,
                "retry": step.retry,
                "on_error": step.on_error,
                "included_as": step.included_as,
                "arguments": arguments,
                "outputs": outputs,
            }));
        }
        for step in &part.edges {
            for binding in &step.assignment {
                if let Some(node) = &binding.source_node {
                    records.push(serde_json::json!({
                        "type": "edge", "strand": strand, "from": node, "to": step.alias,
                        "arg": binding.arg_name, "main": binding.is_main_input,
                    }));
                }
            }
            for output in &step.outputs {
                records.push(serde_json::json!({
                    "type": "edge", "strand": strand, "from": step.alias, "to": output.node,
                    "output": output.output_name, "main": output.is_main_output,
                }));
            }
        }
    }
    for record in &records {
        super::term::emit_record(record);
    }
    Ok(())
}

/// The picture of every strand of a machine, as text on stdout, in colour
/// when stdout is a terminal that wants it.
async fn print_picture(
    ctx: &Ctx,
    registry: &Arc<capdag::FabricRegistry>,
    resolved: &capdag::orchestrator::machine_plan::ResolvedNotation,
    width: Option<u16>,
) -> CliResult<()> {
    let terminal = std::io::stdout().is_terminal();
    let width = width
        .map(i32::from)
        .or_else(|| terminal.then(|| crossterm::terminal::size().ok().map(|(w, _)| w as i32)).flatten());
    let colour = terminal && ctx.term.style.is_colour();
    let theme = Theme::new(
        Appearance::Dark,
        if colour { ColorDepth::from_environment() } else { ColorDepth::None },
        GlyphSet::from_environment(),
    );
    let arrangement = match width {
        Some(width) => Arrangement::Wrapped { width },
        None => Arrangement::Rows,
    };
    // By alias; by URN with `-v`.
    let urns = ctx.term.verbosity >= 1;
    let unnamed = names::Unnamed::default();
    let cap_name = |urn: &str| if urns { urn.to_string() } else { unnamed.name(names::cap_urn(registry, urn), urn) };
    let scenes = crate::tui::scene::planned_scenes(resolved, registry, &cap_name)
        .await
        .map_err(|e| CliError::failed("the machine could not be drawn").context(e.to_string()).ours())?;
    unnamed.check()?;
    let mut stdout = std::io::stdout();
    for (strand, scene) in scenes.iter().enumerate() {
        let laid = match width {
            Some(width) => layout::fit(scene, width, i32::MAX, &[Arrangement::Rows, arrangement]),
            None => layout::layout(scene, &LayoutOptions { lod: Lod::Full, arrangement }),
        }
        .map_err(|e| CliError::failed("the machine could not be laid out").context(e.to_string()).ours())?;
        if scenes.len() > 1 {
            let _ = writeln!(stdout, "part {}", strand + 1);
        }
        let picture = crate::tui::canvas::to_text(&crate::tui::canvas::render_whole(scene, &laid, &theme), colour);
        stdout
            .write_all(picture.as_bytes())
            .map_err(|e| stdout_unwritable("the picture could not be written", &e))?;
    }
    Ok(())
}

fn settings(ctx: &Ctx) -> TuiSettings {
    TuiSettings {
        appearance: Appearance::Dark,
        glyphs: GlyphSet::from_environment(),
        depth: if ctx.term.style.is_colour() { ColorDepth::from_environment() } else { ColorDepth::None },
    }
}

/// A machine and the inputs to run it on from a view or editor, as the model
/// knows them.
async fn opened<'a>(ctx: &'a Ctx, machine: &str, inputs: &[String]) -> CliResult<(super::line::World<'a>, f::Written, Vec<f::Positional>)> {
    let (mut world, m) = explain::showing_world(ctx, machine).await?;
    let (_, positionals) = super::line::read_positionals(&mut world.tables, &[], inputs)?;
    world.learn_lives().await?;
    world.learn_clues().await?;
    Ok((world, m, positionals))
}

pub async fn view(ctx: &Ctx, args: ViewArgs) -> CliResult<Exit> {
    let (mut world, m, inputs) = opened(ctx, &args.machine, &args.inputs).await?;
    let screen = ctx.term.stdout_is_terminal;
    let verdict = world
        .settle(&[], |w| ctx.decide(f::Command::View { m: m.clone(), inputs: list(inputs.clone()), w }, screen))
        .await?;
    match &verdict {
        f::CliVerdict::Is { v: f::Verdict::Opens } => {}
        // Where nothing can be drawn and no inputs are given, the view is the
        // picture; it runs nothing.
        f::CliVerdict::Is { v: f::Verdict::Answers } => {
            let entry = world.tables.machines[index(&m.base)].clone();
            let resolved = world.machine(index(&m.base)).and_then(MachineFacts::resolved).expect("a machine shown resolves");
            let shown = if ctx.term.json { Shown::Records } else { Shown::Drawing { format: Format::Text, width: None } };
            return show(ctx, &world.registry, &entry, resolved, shown).await;
        }
        f::CliVerdict::Refused { r: f::CliRefusal::Line { r } }
            if !matches!(r, f::Refusal::NoSuchMachine | f::Refusal::BracketlessMachine | f::Refusal::NearMachine) =>
        {
            let state = super::explain::showing_state(&m);
            return Err(super::say::line_verdict_error(ctx, &mut world, &state, &inputs, &verdict).await);
        }
        f::CliVerdict::Refused { r: r @ (f::CliRefusal::AskingOff | f::CliRefusal::ViewInputsWithoutTerminal) } => {
            return Err(super::say::with_exit(CliError::usage(f::says(r)).hint(run_hint(&args.machine, &args.inputs)), &verdict));
        }
        other => return Err(explain::showing_error(&world, &m, other)),
    }
    let entry = world.tables.machines[index(&m.base)].clone();
    let text = match &entry {
        MachineEntry::File(path) => std::fs::read_to_string(path).map_err(|e| {
            unreadable(format!("the machine file '{}' could not be read", path.display()), path, &e)
        })?,
        MachineEntry::Inline(notation) => notation.clone(),
    };
    let path = match &entry {
        MachineEntry::File(path) => path.clone(),
        MachineEntry::Inline(_) => PathBuf::from("machine"),
    };
    let outcome = editor(ctx, path, text, true, !args.inputs.is_empty()).await?;
    match outcome {
        EditorOutcome::Closed { .. } => Ok(Exit::Ok),
        EditorOutcome::Run(_) => run_from_view(ctx, &args.machine, args.inputs, args.output).await,
    }
}

pub async fn edit(ctx: &Ctx, args: EditArgs) -> CliResult<Exit> {
    let (mut world, m, inputs) = opened(ctx, &args.machine, &args.inputs).await?;
    let screen = ctx.term.stdout_is_terminal;
    let verdict = world
        .settle(&[], |w| ctx.decide(f::Command::Edit { m: m.clone(), inputs: list(inputs.clone()), w }, screen))
        .await?;
    match &verdict {
        f::CliVerdict::Is { v: f::Verdict::Opens } => {}
        f::CliVerdict::Refused { r: f::CliRefusal::Line { .. } } => {
            let state = super::explain::showing_state(&m);
            return Err(super::say::line_verdict_error(ctx, &mut world, &state, &inputs, &verdict).await);
        }
        f::CliVerdict::Refused { r: r @ (f::CliRefusal::NeedsTerminal | f::CliRefusal::AskingOff) } => {
            return Err(super::say::with_exit(
                CliError::usage(f::says(r)).hint(format!(
                    "edit {} in any editor, then: {}",
                    super::shell_word(&args.machine),
                    super::offer(ctx, &["run", &args.machine, "--explain"])
                )),
                &verdict,
            ))
        }
        other => return Err(super::ends(ctx, other).expect("a verdict other than opens ends the command")),
    }
    let path = PathBuf::from(&args.machine);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => {
            return Err(unreadable(format!("the machine file '{}' could not be read", path.display()), &path, &e))
        }
    };
    let outcome = editor(ctx, path.clone(), text, false, !args.inputs.is_empty()).await?;
    match outcome {
        EditorOutcome::Closed { saved } => {
            if saved && !ctx.term.json {
                eprintln!("Saved {}", path.display());
            }
            Ok(Exit::Ok)
        }
        // The editor saved the file before asking: run what was saved.
        EditorOutcome::Run(_) => run_from_view(ctx, &args.machine, args.inputs, args.output).await,
    }
}

/// The line that runs a machine and its inputs, as a hint.
fn run_hint(machine: &str, inputs: &[String]) -> String {
    format!(
        "run it with: capdag run {}{}",
        super::shell_word(machine),
        inputs.iter().map(|i| format!(" {}", super::shell_word(i))).collect::<String>()
    )
}

/// Run a machine on the inputs given, from a view or editor: the `run` line of
/// its machine and inputs.
async fn run_from_view(ctx: &Ctx, machine: &str, inputs: Vec<String>, output: Option<PathBuf>) -> CliResult<Exit> {
    let mut args = vec![machine.to_string()];
    args.extend(inputs);
    super::run::run(
        ctx,
        super::run::Args {
            args,
            after: Vec::new(),
            inputs: Vec::new(),
            lives: Vec::new(),
            options: Vec::new(),
            to: Vec::new(),
            from: None,
            selector: None,
            output,
            force: false,
            progress: super::live::ProgressChoice::Auto,
            trace: None,
            dev_bins: Vec::new(),
            map_policy: super::run::MapPolicy::Fail,
            planning: super::line::PlanningFlags::default(),
            dry_run: false,
            explain: false,
        },
    )
    .await
}

async fn editor(ctx: &Ctx, path: PathBuf, text: String, read_only: bool, inputs_given: bool) -> CliResult<EditorOutcome> {
    let registry = ctx.registry().await?;
    let working = std::env::current_dir()
        .map_err(|e| working_directory_unreadable(&e))?;
    // A new machine is known by where it will be written, so the machines it
    // includes are read beside it from the start.
    let machine_id = if path.is_file() {
        capdag::FileMachineSource::id_of(&path)
            .map_err(|e| machine_path_unusable(&path, e))?
    } else {
        let parent = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
            _ => PathBuf::from("."),
        };
        let dir = std::fs::canonicalize(&parent).map_err(|e| {
            unreadable(format!("the directory of '{}' could not be read", path.display()), &parent, &e)
        })?;
        let name = path
            .file_name()
            .ok_or_else(|| {
                CliError::usage(format!("'{}' names no file", path.display()))
                    .hint(format!("end it in the file's name: capdag edit {}", super::shell_word(&path.join("<file>.machine").display().to_string())))
            })?;
        dir.join(name).to_string_lossy().into_owned()
    };
    let catalog = CatalogCap::from_registry(&registry)
        .await
        .map_err(|e| CliError::failed("the capabilities could not be listed for the editor")
            .context(e.to_string())
            .hint("connect, run `capdag cache refresh`, then the command again"))?;
    let machine = super::shell_word(&path.display().to_string());
    let (stopped, instead) = if read_only {
        ("the view stopped", "draw the machine as text instead: capdag graph <machine>".to_string())
    } else {
        ("the editor stopped", format!("edit it in any editor, then: capdag run {machine} --explain"))
    };
    let spec = EditorSpec {
        path,
        text,
        read_only,
        registry,
        machines: Arc::new(capdag::FileMachineSource::new(working)),
        machine_id: Some(machine_id),
        catalog,
        inputs_given,
    };
    edit_session(spec, settings(ctx))
        .await
        .map_err(|e| CliError::failed(stopped).context(e.to_string()).hint(instead))
}
