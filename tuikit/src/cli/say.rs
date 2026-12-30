//! What a `run` line that does not run is told: the model's verdict,
//! said with the file, input, option or machine it is about, and what to type
//! next. The exit status is the model's (`CliVerdict.exit`).

use super::ask::{self, Choice, Question};
use super::ctx::Ctx;
use super::error::{CliError, Exit};
use super::formal::{self as f, index};
use super::line::{MachineEntry, MachineFacts, RunState, World};
use super::names;
use super::ways;

/// The error a verdict that ends a line ends the command with.
pub async fn line_verdict_error(
    ctx: &Ctx,
    world: &mut World<'_>,
    state: &RunState,
    positionals: &[f::Positional],
    verdict: &f::CliVerdict,
) -> CliError {
    let error = match verdict {
        f::CliVerdict::Refused { r: f::CliRefusal::Line { r: f::Refusal::NoSuchFile { p, cues } } } => {
            match missing_file(world, index(p), cues).await {
                Ok(error) => error,
                Err(error) => error,
            }
        }
        f::CliVerdict::Refused { r: f::CliRefusal::Line { r } } => line_refusal(world, state, r),
        f::CliVerdict::Refused { r } => cli_refusal(&ctx.argv, r),
        f::CliVerdict::Is { v } => match v {
            f::Verdict::Unresolved => unresolved(world, state, positionals),
            f::Verdict::OutputUnwritable => {
                let dir = world.extras.output.as_ref().map(|d| d.display().to_string()).unwrap_or_default();
                CliError::failed(format!("the output directory '{dir}' cannot be made or written in"))
                    .hint("give -o a directory you can write to")
            }
            f::Verdict::Names { s } => named(ctx, world, state, positionals, s).await,
            f::Verdict::Extra { s } => extra(world, state, positionals, s).await,
            f::Verdict::Nothing { s } => nothing(world, state, positionals, s),
            f::Verdict::Declined => ask::declined(),
            other => CliError::failed(format!("a line came to {other:?}, which ends nothing"))
                .ours(),
        },
    };
    with_exit(error, verdict)
}

/// An error with the exit status the model gives its verdict.
pub fn with_exit(mut error: CliError, verdict: &f::CliVerdict) -> CliError {
    error.exit = match f::exit_of(verdict) {
        Some(0) => Exit::Ok,
        Some(2) => Exit::Usage,
        Some(130) => Exit::Declined,
        Some(1) | None => Exit::Failed,
        Some(other) => panic!("the model ended a line with exit {other}, which no verdict has"),
    };
    error
}

/// A refusal of the whole command: the model's sentence, and what to do about
/// it. A command that knows more of what was meant says that instead.
pub fn cli_refusal(argv: &[String], refusal: &f::CliRefusal) -> CliError {
    CliError::usage(f::says(refusal)).hint(next_step(argv, refusal))
}

/// The flags that shape a planned machine, each with its value.
const PLANNING_FLAGS: &[&str] = &["--converge", "--where", "--mechanism", "--rank", "--depth", "--max-paths"];

/// What to do about a refusal, from the line alone: every refusal has its
/// next step here.
pub fn next_step(argv: &[String], refusal: &f::CliRefusal) -> String {
    // What a person fills in is shown as it is, not quoted as a word is.
    const BLANKS: [&str; 7] =
        ["<file>.machine", "<machine>", "<file>", "<files>", "<inputs>", "<type>", "<words>"];
    BLANKS.iter().fold(quoted_next_step(argv, refusal), |step, blank| step.replace(&format!("'{blank}'"), blank))
}

fn quoted_next_step(argv: &[String], refusal: &f::CliRefusal) -> String {
    let typed = super::Retyped::of(argv);
    let offer = |words: &[&str]| super::Retyped::anew(argv).adding(words).line();
    match refusal {
        f::CliRefusal::Unreadable | f::CliRefusal::NoSuchCommand => {
            format!("see every command with: {}", offer(&["help"]))
        }
        f::CliRefusal::TwoFabrics => "give --fabric once".to_string(),
        f::CliRefusal::Offline => format!("connect, then: {}", typed.without_switch("--offline").line()),
        f::CliRefusal::FabricNotCached => {
            format!("run it once while connected, which caches the fabric: {}", typed.without_switch("--offline").line())
        }
        f::CliRefusal::PlanningWithMachine => {
            let line = PLANNING_FLAGS.iter().fold(typed, |line, flag| line.without(flag)).line();
            format!("the machine is run as written: {line}")
        }
        f::CliRefusal::ExplainWithoutMachine => format!("give the machine first: {}", typed.first("<file>.machine").line()),
        f::CliRefusal::ExplainWithLine | f::CliRefusal::ExplainOfInputs => {
            let line = typed.without_switch("--explain").adding(&["--dry-run"]).line();
            format!("see how it comes out, running nothing: {line}")
        }
        f::CliRefusal::NoSuchType { .. } | f::CliRefusal::NoSuchName { .. } | f::CliRefusal::UnknownWord => {
            format!("see every capability with: {}", offer(&["caps"]))
        }
        f::CliRefusal::WidthWithoutText => format!("leave --width out: {}", typed.without("--width").line()),
        f::CliRefusal::DrawingWithJson => {
            format!("the machine as records: {}", typed.without("--format").without("--width").line())
        }
        f::CliRefusal::ViewInputsWithoutTerminal | f::CliRefusal::AskingOff | f::CliRefusal::NeedsTerminal => {
            "run it in a terminal, without --no-input or --json".to_string()
        }
        f::CliRefusal::EditInline => {
            format!("write it to a .machine file, then: {}", offer(&["edit", "<file>.machine"]))
        }
        f::CliRefusal::NoSuchDirectory => "check the path: give a folder that is there".to_string(),
        f::CliRefusal::NoSuchRoot => "give --root the folder that holds the staged cartridges".to_string(),
        f::CliRefusal::NoDirectoryToMake => {
            format!("end the path in the new folder's name: {}", offer(&["dev", "new", "<path>/<name>"]))
        }
        f::CliRefusal::NotInstalled { .. } | f::CliRefusal::NotInstalledFrom => {
            format!("see what is installed, and from where: {}", offer(&["cartridge", "list"]))
        }
        f::CliRefusal::NotAModelSpec { .. } => {
            format!("find a model, with its spec: {}", offer(&["model", "search", "<words>"]))
        }
        f::CliRefusal::NotOnMachine { .. } => {
            format!("see the models on this machine: {}", offer(&["model", "list"]))
        }
        f::CliRefusal::NoSuchSetting | f::CliRefusal::SeveralSettings | f::CliRefusal::NotASettingValue => {
            format!("see every setting, and its media type: {}", offer(&["setting", "list"]))
        }
        f::CliRefusal::MachineFileIsNoCommand | f::CliRefusal::InlineMachineIsNoCommand => {
            format!("run it: {}", offer(&["run", "<machine>"]))
        }
        f::CliRefusal::BracketlessIsNoCommand => {
            format!("write it in brackets: {}", offer(&["run", "[<machine>]"]))
        }
        f::CliRefusal::FileIsNoCommand => format!("see what it can become: {}", offer(&["run", "<file>", "--dry-run"])),
        f::CliRefusal::NearCommand | f::CliRefusal::NearCapability => {
            format!("see every command with: {}; every capability with: {}", offer(&["help"]), offer(&["caps"]))
        }
        f::CliRefusal::CapabilityIsNoCommand => {
            format!("run it as a machine of one step: {}", offer(&["run", "[in -> <capability> -> out]", "<input>"]))
        }
        f::CliRefusal::Line { r } => line_next_step(argv, r),
    }
}

/// What to do about a refusal of what a `run` line gives, from the line
/// alone.
fn line_next_step(argv: &[String], refusal: &f::Refusal) -> String {
    let typed = super::Retyped::of(argv);
    let offer = |words: &[&str]| super::Retyped::anew(argv).adding(words).line();
    let inputs_named = || format!("see the machine's inputs by name: {}", offer(&["run", "<machine>", "--explain"]));
    match refusal {
        f::Refusal::NothingToRun => format!(
            "see what a file can become: {}; or run a machine: {}",
            offer(&["run", "<file>", "--dry-run"]),
            offer(&["run", "<file>.machine", "<inputs>"])
        ),
        f::Refusal::ToWithMachine => format!("the machine says what it makes: {}", typed.without("--to").line()),
        f::Refusal::FromWithMachine => format!("the machine's input says what - is: {}", typed.without("--from").line()),
        f::Refusal::FromWithoutStdin => {
            format!("pipe the data in, and read it as -: <command> | {}", typed.first("-").line())
        }
        f::Refusal::StdinTwice => {
            "give - to one input, and the others a file: --input <name>=@<file>".to_string()
        }
        f::Refusal::NamedWithoutMachine => format!(
            "give the machine first: {}; or, with no machine, give the files by position: {}",
            typed.first("<file>.machine").line(),
            offer(&["run", "<files>", "--to", "<type>"])
        ),
        f::Refusal::ArgWithoutMachine => format!(
            "write the planned machine to a file, then give it first: {} > <file>.machine",
            typed.without("--arg").adding(&["--dry-run"]).line()
        ),
        f::Refusal::LiveByPosition | f::Refusal::LiveFor { .. } => {
            format!("name the input it goes to: --live <input>=<urn>; {}", inputs_named())
        }
        f::Refusal::LiveShared => {
            "give that input the live source alone: leave out the --input or --live beside it".to_string()
        }
        f::Refusal::SelectorWithoutLive => format!("leave it out: {}", typed.without("--selector").line()),
        f::Refusal::SelectorAmbiguous => {
            format!("run each live source on its own, or leave --selector out: {}", typed.without("--selector").line())
        }
        f::Refusal::SelectorUnread => super::run::SELECTOR_HINT.to_string(),
        f::Refusal::NoSuchType { .. } => format!("see the types capabilities take and give: {}", offer(&["caps"])),
        f::Refusal::FromNoSource => super::line::NO_SOURCE_HINT.to_string(),
        f::Refusal::OutputIsFile => "give -o a name nothing has, or a folder: the results are written in it".to_string(),
        f::Refusal::OutputOther => {
            "give -o a name with the result's extension; or, for a folder of that name, end it with a slash: -o <name>/".to_string()
        }
        f::Refusal::OutputSeveral => "for a folder of that name, end it with a slash: -o <name>/".to_string(),
        f::Refusal::NoSuchInput { .. } | f::Refusal::NoSuchOption { .. } => inputs_named(),
        f::Refusal::OptionShared { .. } => "say which step's it is: --arg <step>.<option>=<value>".to_string(),
        f::Refusal::NoSuchFile { .. } => "check the path; inputs are files, directories or globs".to_string(),
        f::Refusal::NoSuchLive { .. } => "`capdag info <type>` shows a media type".to_string(),
        f::Refusal::NoSuchMachine | f::Refusal::NearMachine => super::explain::NO_SUCH_MACHINE_HINT.to_string(),
        f::Refusal::StdinUnread => format!("read it as -: {}", typed.first("-").line()),
        f::Refusal::FromForFile => {
            format!("leave --from out, and the file's type is detected: {}", typed.without("--from").line())
        }
        f::Refusal::UnquotedMachine { .. } | f::Refusal::Bracketless { .. } | f::Refusal::BracketlessMachine => {
            "write the machine in brackets and quotes: capdag run '[<input> -> <step> -> <output>]' <inputs>".to_string()
        }
        f::Refusal::MachineInFile { .. } => "give the file a name that ends in .machine, then run that".to_string(),
        f::Refusal::Offline => {
            format!("connect, and its cartridge is downloaded: {}", typed.without_switch("--offline").line())
        }
    }
}

/// The machine a line runs, as far as it is known: the one it writes, or the
/// first one planning found.
fn machine_of(world: &World<'_>, state: &RunState, positionals: &[f::Positional]) -> Option<usize> {
    match &state.line.machine {
        Some(machine) => Some(index(&machine.base)),
        None => world.plan(positionals).and_then(|plan| plan.machines.first().copied()),
    }
}

fn unresolved(world: &World<'_>, state: &RunState, positionals: &[f::Positional]) -> CliError {
    match machine_of(world, state, positionals).and_then(|m| world.machine(m)) {
        Some(MachineFacts::Unresolved(error)) => {
            let mut error = error.clone();
            error.exit = Exit::Failed;
            error
        }
        _ => CliError::failed("the machine does not resolve").ours(),
    }
}

/// The inputs of a resolved machine, said: `doc (pdf), pages (txt)`.
fn inputs_said(world: &World<'_>, m: usize, unnamed: &names::Unnamed) -> String {
    match world.machine(m).and_then(MachineFacts::resolved) {
        Some(resolved) if !resolved.inputs.is_empty() => resolved
            .inputs
            .iter()
            .map(|i| format!("{} ({})", i.name, unnamed.name(names::media(&world.registry, &i.media_urn), &i.media_urn.to_string())))
            .collect::<Vec<_>>()
            .join(", "),
        _ => "it has none".to_string(),
    }
}

/// The options a resolved machine leaves to the run, as `--arg` names them.
fn options_said(world: &World<'_>, m: usize, unnamed: &names::Unnamed) -> String {
    match world.machine(m).and_then(MachineFacts::resolved) {
        Some(resolved) if !resolved.options.is_empty() => (0..resolved.options.len())
            .map(|j| {
                let option = &resolved.options[j];
                let value = unnamed.name(ask::stands_for(option).map(str::to_string), "<value>");
                let purpose = option.purpose().map(|purpose| format!(", {purpose}")).unwrap_or_default();
                format!("--arg {}={value}{purpose}", resolved.flag_name(j))
            })
            .collect::<Vec<_>>()
            .join("; "),
        _ => "it leaves none".to_string(),
    }
}

/// A file that is not there, said with what its name also is (the model's
/// cues) and, for each, the line that does what was meant. Several are said
/// together: none is taken for the person.
async fn missing_file(world: &World<'_>, p: usize, cues: &[f::FileCue]) -> Result<CliError, CliError> {
    let word = world.tables.files[p].path.display().to_string();
    let clues = world.file_clues.get(p).cloned().unwrap_or_default();
    let typed = super::Retyped::of(&world.ctx.argv);
    let mut error = CliError::usage(format!("{word}: {}", f::refusal::says(f::Refusal::NoSuchFile { p: f::nat(p), cues: f::list(cues.to_vec()) })));
    let mut fixes: Vec<String> = Vec::new();
    for cue in cues {
        match cue {
            f::FileCue::Capability => {
                let cap = world.registry.get_cap(&word).await.map_err(super::ctx::registry_failure)?;
                let alias = names::cap(&world.registry, &cap)?;
                let machine = names::one_step_machine(&world.registry, &cap).map_err(|e| {
                    CliError::failed(format!("the machine of {alias}'s one step could not be written")).context(e).ours()
                })?;
                error = error.context(format!("{alias} is a capability; a capability runs as a machine of one step"));
                fixes.push(format!("run it as one: {}", typed.clone().removing(&word).first(&machine).line()));
            }
            f::FileCue::NearFile => {
                for near in &clues.near {
                    let near = near.display().to_string();
                    error = error.context(format!("{near} is there"));
                    fixes.push(format!("did you mean {near}: {}", typed.clone().replacing(&word, &near).line()));
                }
            }
            f::FileCue::MediaType => {
                error = error.context(format!("{word} is a media type, and what to make is said with --to"));
                fixes.push(format!("make it: {}", typed.clone().removing(&word).adding(&["--to", &word]).line()));
            }
            f::FileCue::Url => {
                error = error.context(format!("{word} is a URL: capdag reads files, so a page is downloaded first and the file given"));
            }
            f::FileCue::Home => {
                let home = clues.home.clone().expect("the model says a home path only of one the world found").display().to_string();
                error = error.context(format!("the shell did not expand the ~, and {home} is there"));
                fixes.push(format!("the path: {}", typed.clone().replacing(&word, &home).line()));
            }
        }
    }
    Ok(if fixes.is_empty() && cues.contains(&f::FileCue::Url) {
        error.hint("download it, then give the file it was saved as")
    } else if fixes.is_empty() {
        error.hint("check the path; inputs are files, directories or globs")
    } else {
        error.hint(fixes.join("; or "))
    })
}

/// A machine file that is not there, close in spelling to one that is, said
/// with the line that names that one.
pub fn near_machine(world: &World<'_>, m: usize) -> CliError {
    let shown = world.tables.machines[m].shown();
    let mut error = CliError::usage(format!("{shown}: {}", f::refusal::says(f::Refusal::NearMachine)));
    let mut fixes = Vec::new();
    for near in world.machine_near.get(m).into_iter().flatten() {
        let near = near.display().to_string();
        error = error.context(format!("{near} is there"));
        fixes.push(format!("did you mean {near}: {}", super::Retyped::of(&world.ctx.argv).replacing(&shown, &near).line()));
    }
    error.hint(fixes.join("; or "))
}

/// Whether the line's run reads the file `path`: one of its inputs, or the
/// file its machine is in.
fn reads(world: &World<'_>, path: &std::path::Path) -> bool {
    let Ok(path) = path.canonicalize() else { return false };
    let same = |read: &std::path::Path| read.canonicalize().is_ok_and(|read| read == path);
    world.tables.files.iter().any(|file| same(&file.path))
        || world.tables.machines.iter().any(|machine| matches!(machine, MachineEntry::File(file) if same(file)))
}

fn line_refusal(world: &World<'_>, state: &RunState, refusal: &f::Refusal) -> CliError {
    let unnamed = names::Unnamed::default();
    let says = f::refusal::says(refusal.clone());
    let m = state.line.machine.as_ref().map(|machine| index(&machine.base));
    let error = match refusal {
        f::Refusal::NoSuchType { cues } => type_refusal(world.ctx, &world.type_clues, cues, &says),
        f::Refusal::FromNoSource => {
            let named = world.from_type().expect("a --from that names no source names a type");
            let refused = world.from_refused().expect("why a --from names no source is known once it is refused");
            let mut error = CliError::usage(refused.problem.clone());
            if let Some(holding) = &refused.holding {
                error = error.context(holding.clone());
            }
            let error = error.hint(match &refused.word {
                Some(word) => {
                    let line = super::Retyped::of(&world.ctx.argv).valuing("--from", word).line();
                    if refused.several {
                        format!("name the kind of file it is: {line}; or give the file by its name, and what it is is detected from what it holds")
                    } else {
                        format!("name the kind of file it is, such as {word}: {line}")
                    }
                }
                None => super::line::NO_SOURCE_HINT.to_string(),
            });
            match named {
                super::line::FromType::Type(media) => error.with_context(capdag::capture::withheld_content(media).unwrap_or_default()),
                _ => error,
            }
        }
        f::Refusal::OutputIsFile => {
            let file = world.extras.output.as_ref().map(|d| d.display().to_string()).unwrap_or_default();
            let error = CliError::usage(format!("{file}: {says}"));
            // A shell empties the file > names before the run reads it.
            if world.extras.output.as_deref().is_some_and(|output| reads(world, output)) {
                return error
                    .context("the run reads that file, and a result never replaces what it is made of")
                    .hint("give -o another name, or a folder");
            }
            // Under --json stdout is records, and never the result.
            let line = super::Retyped::of(&world.ctx.argv).without("-o").without("--output").without_switch("--json").line();
            error.hint(format!("to keep the one result in {file}: {line} > {}", super::shell_word(&file)))
        }
        f::Refusal::OutputOther | f::Refusal::OutputSeveral => {
            let given = world.extras.output.as_ref().map(|path| path.display().to_string()).unwrap_or_default();
            let writing_to = |to: &str| super::Retyped::of(&world.ctx.argv).writing_to(&given, to).line();
            // A folder never bears a file's ending.
            let name = world.made().map_or(given.clone(), |made| made.folder.display().to_string());
            let folder = format!("for a folder: {}", writing_to(&format!("{name}/")));
            let error = CliError::usage(format!("{given}: {says}"));
            match world.made().and_then(|made| made.extension.as_ref()) {
                Some(extension) => {
                    let file = std::path::Path::new(&given).with_extension(extension);
                    // A name something has would be refused in its turn.
                    if file.exists() {
                        return error
                            .context(format!("the result is written as .{extension}, and {} is already there", file.display()))
                            .hint(folder);
                    }
                    error.context(format!("the result is written as .{extension}")).hint(format!("to write it: {}; or {folder}", writing_to(&file.display().to_string())))
                }
                None => error.hint(folder),
            }
        }
        f::Refusal::NearMachine => match m {
            Some(m) => near_machine(world, m),
            None => CliError::failed("a machine file was said to be close to another, and the line names none").ours(),
        },
        f::Refusal::StdinUnread => {
            CliError::usage(says).hint(format!("read it as -: {}", super::Retyped::of(&world.ctx.argv).first("-").line()))
        }
        f::Refusal::FromForFile => match state.line.inputs.0.iter().find_map(|x| match x {
            f::Positional::Path { p } => Some(world.tables.files[index(p)].path.display().to_string()),
            _ => None,
        }) {
            Some(file) => CliError::usage(says)
                .context(format!("{file} is given by position, and what it is is detected from it"))
                .hint(format!(
                    "to say what {file} is, give it as stdin: {} < {}",
                    super::Retyped::of(&world.ctx.argv).replacing(&file, "-").line(),
                    super::shell_word(&file)
                )),
            None => CliError::failed("--from was said to be meant for a file, and the line gives none").ours(),
        },
        f::Refusal::UnquotedMachine { p } => {
            let word = world.tables.files[index(p)].path.display().to_string();
            CliError::usage(format!("- was given twice, and {word} names no file"))
                .context(format!(
                    "a machine typed without quotes, {word} -> <step> -> <output>, reaches capdag as {word} - -: the shell reads each > as a redirect, and writes a file named for what follows it"
                ))
                .hint(format!(
                    "quote the machine: capdag run '[{word} -> <step> -> <output>]' <inputs>; or, if - was meant twice: stdin is read once, so give it to one input: --input <name>=-"
                ))
        }
        f::Refusal::MachineInFile { p } => {
            let file = world.tables.files[index(p)].path.clone();
            let kept = machine_file_for(&file);
            let (file, kept) = (file.display().to_string(), kept.display().to_string());
            CliError::usage(format!("{file}: {says}")).hint(format!(
                "keep it as a machine file, and run that: cp {} {} && {}",
                super::shell_word(&file),
                super::shell_word(&kept),
                super::Retyped::of(&world.ctx.argv).replacing(&file, &kept).line()
            ))
        }
        f::Refusal::ToWithMachine => CliError::usage(says)
            .hint(format!("the machine says what it makes: {}", super::Retyped::of(&world.ctx.argv).without("--to").line())),
        f::Refusal::FromWithMachine => CliError::usage(says)
            .hint(format!("the machine's input says what - is: {}", super::Retyped::of(&world.ctx.argv).without("--from").line())),
        f::Refusal::NoSuchLive { r, near } => {
            let urn = world.tables.lives[index(r)].clone();
            let mut error = CliError::usage(format!("{urn}: {says}"));
            let typos = if *near { world.live_near.get(index(r)).cloned().unwrap_or_default() } else { Vec::new() };
            if typos.is_empty() {
                if world.live_known.is_empty() {
                    error.context("the fabric defines no live source").hint("give the run a file instead")
                } else {
                    error = error.context(format!("the live sources are: {}", world.live_known.join(", ")));
                    let line = rename_live(super::Retyped::of(&world.ctx.argv), &urn, &world.live_known[0]).line();
                    error.hint(format!("give one of them, for example: {line}"))
                }
            } else {
                let typed = super::Retyped::of(&world.ctx.argv);
                let fixes: Vec<String> = typos
                    .iter()
                    .map(|near| format!("did you mean {near}: {}", rename_live(typed.clone(), &urn, near).line()))
                    .collect();
                error.hint(fixes.join("; or "))
            }
        }
        f::Refusal::LiveFor { r, inputs } => {
            let urn = world.tables.lives[index(r)].clone();
            let resolved = m.and_then(|m| world.machine(m)).and_then(MachineFacts::resolved);
            let names: Vec<String> = match resolved {
                Some(resolved) => inputs.0.iter().map(|j| resolved.inputs[index(j)].name.clone()).collect(),
                None => Vec::new(),
            };
            let mut error = CliError::usage(format!("{urn}: {says}"));
            if let Some(m) = m {
                error = error.context(format!("its inputs: {}", inputs_said(world, m, &unnamed)));
            }
            let typed = super::Retyped::of(&world.ctx.argv);
            if names.is_empty() {
                let machine = m.map(|m| world.tables.machines[m].argument()).unwrap_or_default();
                error
                    .context(format!("no input of the machine takes what {urn} gives"))
                    .hint(format!("see what each input takes: {}", super::offer(world.ctx, &["run", &machine, "--explain"])))
            } else {
                let fixes: Vec<String> = names
                    .iter()
                    .map(|name| {
                        format!(
                            "to {name}: {}",
                            typed.clone().removing(&urn).adding(&["--live", &format!("{name}={urn}")]).line()
                        )
                    })
                    .collect();
                error.hint(fixes.join("; or "))
            }
        }
        f::Refusal::NoSuchMachine => {
            let shown = m.map(|m| world.tables.machines[m].shown()).unwrap_or_default();
            CliError::usage(format!("{shown}: {says}")).hint(super::explain::NO_SUCH_MACHINE_HINT)
        }
        f::Refusal::Bracketless { p } => {
            bracketless(world.ctx, &world.tables.files[index(p)].path.display().to_string(), &says)
        }
        f::Refusal::BracketlessMachine => {
            let shown = m.map(|m| world.tables.machines[m].shown()).unwrap_or_default();
            bracketless(world.ctx, &shown, &says)
        }
        f::Refusal::NoSuchInput { j, cues } => {
            let resolved = m.and_then(|m| world.machine(m)).and_then(MachineFacts::resolved);
            let known: Vec<String> = resolved.map(|r| r.inputs.iter().map(|i| i.name.clone()).collect()).unwrap_or_default();
            let name = state.unknown_inputs.get(index(j).saturating_sub(known.len())).cloned().unwrap_or_default();
            let mut error = CliError::usage(format!("'{name}': {says}"));
            if let Some(m) = m {
                error = error.context(format!("its inputs: {}", inputs_said(world, m, &unnamed)));
            }
            let meant = names_meant(cues, &name, &known);
            if meant.is_empty() {
                let machine = m.map(|m| world.tables.machines[m].argument()).unwrap_or_default();
                error.hint(match known.is_empty() {
                    true => format!(
                        "the machine takes no input: {}",
                        super::Retyped::of(&world.ctx.argv).without("--input").without("--live").line()
                    ),
                    false => format!(
                        "use one of its names; see each: {}",
                        super::offer(world.ctx, &["run", &machine, "--explain"])
                    ),
                })
            } else {
                let typed = super::Retyped::of(&world.ctx.argv);
                let fixes: Vec<String> = meant
                    .iter()
                    .map(|(why, input)| format!("{why} {input}: {}", typed.clone().renaming(&["--input", "--live"], &name, input).line()))
                    .collect();
                error.hint(fixes.join("; or "))
            }
        }
        f::Refusal::NoSuchOption { j, cues } => {
            let resolved = m.and_then(|m| world.machine(m)).and_then(MachineFacts::resolved);
            let known: Vec<String> = resolved.map(|r| (0..r.options.len()).map(|k| r.flag_name(k)).collect()).unwrap_or_default();
            let name = state.unknown_options.get(index(j).saturating_sub(known.len())).cloned().unwrap_or_default();
            let mut error = CliError::usage(format!("'{name}': {says}"));
            if let Some(m) = m {
                error = error.context(format!("what it leaves to the run: {}", options_said(world, m, &unnamed)));
            }
            let meant = names_meant(cues, &name, &known);
            if meant.is_empty() {
                error.hint(format!(
                    "an option a step has a default for, or may go without, is written in the machine: [(<input>, {name}=<value>) -> <step> -> <output>]"
                ))
            } else {
                let typed = super::Retyped::of(&world.ctx.argv);
                let fixes: Vec<String> = meant
                    .iter()
                    .map(|(why, option)| format!("{why} {option}: {}", typed.clone().renaming(&["--arg"], &name, option).line()))
                    .collect();
                error.hint(fixes.join("; or "))
            }
        }
        f::Refusal::OptionShared { j } => {
            let error = CliError::usage(says);
            match m.and_then(|m| world.machine(m)).and_then(MachineFacts::resolved) {
                Some(resolved) => {
                    let name = &resolved.options[index(j)].name;
                    let steps: Vec<&str> =
                        resolved.options.iter().filter(|o| &o.name == name).map(|o| o.step.as_str()).collect();
                    let typed = super::Retyped::of(&world.ctx.argv);
                    let fixes: Vec<String> = steps
                        .iter()
                        .map(|step| {
                            format!("{step}'s: {}", typed.clone().renaming(&["--arg"], name, &format!("{step}.{name}")).line())
                        })
                        .collect();
                    error.context(format!("'{name}' is an option of: {}", steps.join(", "))).hint(fixes.join("; or "))
                }
                None => error.hint(next_step(&world.ctx.argv, &f::CliRefusal::Line { r: refusal.clone() })),
            }
        }
        f::Refusal::Offline => {
            let mut error = CliError::usage(says);
            if let Some(needs) = m.and_then(|m| world.needs(m)) {
                for (cap, _) in &needs.missing {
                    error = error.context(format!("{} is provided by no cartridge here", unnamed.name(names::cap_urn(&world.registry, &cap.to_string()), &cap.to_string())));
                }
                // What an outdated cartridge provides is not known offline.
                for old in &needs.outdated {
                    error = error.context(format!("{} {} is here, and {}", old.id, old.version, super::cartridge::NEEDS_UPDATE));
                }
                for refused in &needs.refused_dev {
                    error = error.context(refused);
                }
            }
            error.hint(next_step(&world.ctx.argv, &f::CliRefusal::Line { r: refusal.clone() }))
        }
        f::Refusal::NothingToRun
        | f::Refusal::FromWithoutStdin
        | f::Refusal::StdinTwice
        | f::Refusal::NamedWithoutMachine
        | f::Refusal::ArgWithoutMachine
        | f::Refusal::LiveByPosition
        | f::Refusal::LiveShared
        | f::Refusal::SelectorWithoutLive
        | f::Refusal::SelectorAmbiguous
        | f::Refusal::SelectorUnread
        | f::Refusal::NoSuchFile { .. } => CliError::usage(says).hint(next_step(&world.ctx.argv, &f::CliRefusal::Line { r: refusal.clone() })),
    };
    unnamed.said_in(error)
}

/// A machine written without its brackets, said: the name the line gave, what
/// it reads as, and the line written with the brackets — or, for `edit`, which
/// edits a file and not a machine written inline, the view of the machine and
/// how to edit it.
pub fn bracketless(ctx: &Ctx, name: &str, says: &str) -> CliError {
    let error = CliError::usage(format!("{name}: {says}"))
        .context("a machine on the command line is written in brackets; without them it is a file's name");
    let Some(line) = super::with_brackets(&ctx.argv, name) else {
        return CliError::failed(format!("{name} reads as a machine written without its brackets, and is not on the line"))
            .ours();
    };
    if super::command_name(&ctx.argv).as_deref() == Some("edit") {
        let view = super::offer(ctx, &["view", &format!("[{name}]")]);
        error.hint(format!("view it: {view}; to edit it, write it to a .machine file first"))
    } else {
        error.hint(format!("write it in brackets: {line}"))
    }
}

/// What a name the machine has none of was meant to be, as the model's cues
/// say: each with why — a typo of it, or the machine's only one.
fn names_meant(cues: &[f::NameCue], name: &str, known: &[String]) -> Vec<(&'static str, String)> {
    let mut meant: Vec<(&'static str, String)> = Vec::new();
    for cue in cues {
        match cue {
            f::NameCue::Near => {
                for near in super::line::typos_of(name, known.iter().map(String::as_str)) {
                    meant.push(("did you mean", near));
                }
            }
            f::NameCue::OnlyOne => {
                if let [only] = known {
                    if !meant.iter().any(|(_, already)| already == only) {
                        meant.push(("its one is", only.clone()));
                    }
                }
            }
        }
    }
    meant
}

/// The line with a live source's URN, given by name (`--live <name>=<urn>`)
/// or by position, written as another.
fn rename_live(typed: super::Retyped, from: &str, to: &str) -> super::Retyped {
    typed.replacing_value(from, to)
}

/// A type a line names that names none, said with what it may be instead,
/// each with the line that names what was meant.
pub fn type_refusal(ctx: &Ctx, clues: &super::line::TypeClues, cues: &[f::TypeCue], says: &str) -> CliError {
    let token = &clues.token;
    let typed = super::Retyped::of(&ctx.argv);
    let mut error = CliError::usage(format!("'{token}': {says}"));
    let mut fixes: Vec<String> = Vec::new();
    for cue in cues {
        match cue {
            f::TypeCue::Near => {
                for near in &clues.near {
                    fixes.push(format!("did you mean {near}: {}", typed.clone().replacing(token, near).line()));
                }
            }
            f::TypeCue::Dotted => {
                let undotted = clues.undotted.clone().expect("the model says a dotted type only of one the world found");
                error = error.context(format!("a type is named without the extension's dot: {undotted}"));
                fixes.push(format!("{undotted}: {}", typed.clone().replacing(token, &undotted).line()));
            }
            f::TypeCue::FileName => {
                let extension = clues.extension.clone().expect("the model says a file's name only of one the world found");
                let line = typed.clone().replacing(token, &extension).line();
                match clues.flag.as_str() {
                    "--from" => {
                        error = error.context(format!("{token} is a file's name: --from says what stdin holds, and a file is given to it with <"));
                        fixes.push(format!("to read {token} as {extension}: {line} < {}", super::shell_word(token)));
                    }
                    "--to" => {
                        error = error.context(format!(
                            "{token} is a file's name: --to says what to make, and -o where it is written"
                        ));
                        let line = typed.clone().replacing(token, &extension).written_at(token).line();
                        fixes.push(format!("to write {extension} into {token}: {line}"));
                    }
                    _ => {
                        error = error.context(format!("{token} is a file's name: {} names a type", clues.flag));
                        fixes.push(format!("{extension}: {line}"));
                    }
                }
            }
        }
    }
    for name in &clues.meant {
        fixes.push(format!("did you mean {name}: {}", typed.clone().replacing(token, name).line()));
    }
    // A line two cues both lead to is offered once.
    let mut seen: Vec<String> = Vec::new();
    fixes.retain(|fix| {
        let line = fix.split_once(": ").map_or(fix.as_str(), |(_, line)| line).to_string();
        let new = !seen.contains(&line);
        seen.push(line);
        new
    });
    if fixes.is_empty() {
        error.hint("give a media alias such as txt or png, an extension, or a media URN: see capdag caps")
    } else {
        error.hint(fixes.join("; or "))
    }
}

/// The `.machine` file a machine kept in `file` is copied to: its name with
/// `.machine` for its extension, or added when that file is there already.
fn machine_file_for(file: &std::path::Path) -> std::path::PathBuf {
    let renamed = file.with_extension("machine");
    if renamed.exists() {
        std::path::PathBuf::from(format!("{}.machine", file.display()))
    } else {
        renamed
    }
}

/// The inputs a line gave by position, as a line that runs a machine on them
/// gives them: files and `-` where they were, and a live source by the name of
/// the input it feeds, which a machine gives it by.
fn same_inputs(world: &World<'_>, positionals: &[f::Positional]) -> String {
    positionals
        .iter()
        .map(|p| match p {
            f::Positional::Path { p } => format!(" {}", super::shell_word(&world.tables.files[index(p)].path.display().to_string())),
            f::Positional::Stdin => " -".to_string(),
            f::Positional::Live { r } => format!(" --live <input>={}", super::shell_word(&world.tables.lives[index(r)])),
        })
        .collect()
}

/// What a stage that nobody can be asked is: its choices or the value it
/// needs, and the flag that gives it.
async fn named(ctx: &Ctx, world: &mut World<'_>, state: &RunState, positionals: &[f::Positional], stage: &f::Stage) -> CliError {
    let unnamed = names::Unnamed::default();
    let error = match stage {
        f::Stage::StdinType => {
            ask::named_value(ctx, &ask::ValueQuestion::stdin_type())
        }
        f::Stage::Target => {
            let Some(plan) = world.plan(positionals).cloned() else {
                return CliError::failed("the choices were named before the line was planned").ours();
            };
            match ways::forms_unsettled(ctx, world, &plan, &same_inputs(world, positionals)).await {
                Ok(error) => error,
                Err(error) => return error,
            }
        }
        f::Stage::Machine => {
            let Some(plan) = world.plan(positionals).cloned() else {
                return CliError::failed("the choices were named before the line was planned").ours();
            };
            for excluded in &plan.excluded {
                super::dry_run::say_excluded(ctx, excluded);
            }
            ways::ways_unsettled(ctx, &plan, &same_inputs(world, positionals))
        }
        f::Stage::Path { p } => match candidates(world, state, positionals, Some(index(p))).await {
            Ok((m, js)) => {
                let file = world.tables.files[index(p)].path.display().to_string();
                let choices = input_choices(world, m, &js, &format!("=@{file}"), &unnamed);
                ask::named(ctx, &Question::choose(format!("the input {file} goes to"), "--input ".into()), &choices)
            }
            Err(error) => error,
        },
        f::Stage::Stdin => match candidates(world, state, positionals, None).await {
            Ok((m, js)) => {
                let choices = input_choices(world, m, &js, "=-", &unnamed);
                ask::named(ctx, &Question::choose("the input - goes to".into(), "--input ".into()), &choices)
            }
            Err(error) => error,
        },
        f::Stage::Input { j } => match written_machine(world, state, positionals).await {
            Ok(m) => {
                let resolved = world.machine(m).and_then(MachineFacts::resolved).expect("asked of a machine that resolves");
                let input = &resolved.inputs[index(j)];
                let error = ask::named_value(ctx, &ask::ValueQuestion::input(&input.name, &unnamed.name(names::media(&world.registry, &input.media_urn), &input.media_urn.to_string())));
                // Data piped in that nothing on the line reads is what the
                // input was most likely meant to be given.
                let reads_stdin = state.line.inputs.0.contains(&f::Positional::Stdin)
                    || state.line.named.0.iter().any(|(_, value)| *value == f::Value::Stdin);
                if world.stdin_piped && !reads_stdin {
                    let given = error.hint().unwrap_or_default().to_string();
                    CliError::usage(error.problem())
                        .context("stdin is piped, and nothing on the line reads it")
                        .context(given)
                        .hint(format!(
                            "give it stdin: {}",
                            super::Retyped::of(&world.ctx.argv).adding(&["--input", &format!("{}=-", input.name)]).line()
                        ))
                } else {
                    error
                }
            }
            Err(error) => error,
        },
        f::Stage::Option { j } => match written_machine(world, state, positionals).await {
            Ok(m) => {
                let resolved = world.machine(m).and_then(MachineFacts::resolved).expect("asked of a machine that resolves");
                let option = &resolved.options[index(j)];
                let flag = resolved.flag_name(index(j));
                match &option.allowed {
                    Some(values) => {
                        let choices: Vec<Choice> = values
                            .iter()
                            .map(|value| Choice { label: value.clone(), detail: String::new(), urn: None, value: value.clone() })
                            .collect();
                        ask::named_option(ctx, option, &flag, &choices)
                    }
                    None => match ask::ValueQuestion::option(option, &flag) {
                        Ok(question) => ask::named_value(ctx, &question),
                        Err(error) => error,
                    },
                }
            }
            Err(error) => error,
        },
        f::Stage::Provider => match written_machine(world, state, positionals).await {
            Ok(m) => match world.needs(m).and_then(|needs| needs.missing.iter().find(|(_, p)| p.len() > 1).cloned()) {
                Some((cap, providers)) => {
                    let cap_name = unnamed.name(names::cap_urn(&world.registry, &cap.to_string()), &cap.to_string());
                    let choices: Vec<Choice> = providers
                        .iter()
                        .map(|id| Choice { label: id.clone(), detail: format!("provides {cap_name}"), urn: None, value: id.clone() })
                        .collect();
                    ask::named(
                        ctx,
                        &Question::choose(format!("the cartridge to install for {cap_name}"), "capdag cartridge install ".into()),
                        &choices,
                    )
                }
                None => CliError::failed("a cartridge was to be chosen and none was known").ours(),
            },
            Err(error) => error,
        },
        f::Stage::Capability | f::Stage::Model | f::Stage::Copy => {
            CliError::failed("a line named a choice of another command").ours()
        }
        f::Stage::Live { .. } => CliError::failed("a live source its input does not take was named as a choice")
            .ours(),
    };
    unnamed.said_in(error)
}

/// What has nowhere left to go at a stage.
async fn extra(world: &mut World<'_>, state: &RunState, positionals: &[f::Positional], stage: &f::Stage) -> CliError {
    let unnamed = names::Unnamed::default();
    let error = match stage {
        f::Stage::Path { p } => {
            let file = world.tables.files[index(p)].path.display().to_string();
            let mut error = CliError::usage(format!("{file} fits only inputs a live source feeds"));
            if let Ok(m) = written_machine(world, state, positionals).await {
                error = error.context(format!("its inputs: {}", inputs_said(world, m, &unnamed)));
            }
            error.hint(format!("give it by name: --input <name>=@{file}, or leave it out"))
        }
        f::Stage::Stdin => CliError::usage("- has nowhere to go: every input it could go to is given something")
            .hint("give it by name: --input <name>=-, or leave it out"),
        other => CliError::usage(format!("what the line gives at {other:?} has nowhere to go")).ours(),
    };
    unnamed.said_in(error)
}

/// A stage with no way.
fn nothing(world: &World<'_>, state: &RunState, positionals: &[f::Positional], stage: &f::Stage) -> CliError {
    let unnamed = names::Unnamed::default();
    let what = world.plan(positionals).map(|plan| plan.what.clone()).unwrap_or_default();
    let error = match stage {
        f::Stage::Target => CliError::failed(format!("nothing can be made of {what}"))
            .hint(super::every_capability(world.ctx)),
        f::Stage::Machine => {
            if let Some(plan) = world.plan(positionals) {
                for excluded in &plan.excluded {
                    super::dry_run::say_excluded(world.ctx, excluded);
                }
            }
            let mut error = CliError::failed(format!("no machine makes {} of {what}", world.extras.to.join(", ")));
            if let Some(plan) = world.plan(positionals) {
                if !plan.excluded.is_empty() {
                    error = error.context(match plan.excluded.len() {
                        1 => "a way was found and not offered: it is named above".to_string(),
                        n => format!("{n} ways were found and not offered: each is named above"),
                    });
                }
                // The ways found that cannot run here, each reason once.
                let mut reasons: Vec<&str> = Vec::new();
                for left in &plan.left_out {
                    if !reasons.contains(&left.reason.as_str()) {
                        reasons.push(&left.reason);
                    }
                }
                if !reasons.is_empty() {
                    let ways = plan.left_out.len();
                    let s = if ways == 1 { "" } else { "s" };
                    error = error.context(if plan.cut {
                        format!("more than {ways} way{s} were found, and the first {ways} cannot run on this machine:")
                    } else {
                        format!("{ways} way{s} cannot run on this machine:")
                    });
                    for reason in reasons {
                        error = error.context(format!("  {reason}"));
                    }
                }
            }
            let line = super::Retyped::of(&world.ctx.argv).without("--to").without_switch("--dry-run").adding(&["--dry-run"]);
            error.hint(format!("see what can be made of it: {}", line.line()))
        }
        f::Stage::Path { p } => {
            let file = &world.tables.files[index(p)].path;
            let kind = world
                .media_of(index(p))
                .map(|media| format!(" ({})", unnamed.name(names::media(&world.registry, media), &media.to_string())))
                .unwrap_or_default();
            let mut error = CliError::failed(format!("{}{kind} is not what this machine takes", file.display()));
            if let Some(m) = machine_of(world, state, positionals) {
                error = error.context(format!("its inputs: {}", inputs_said(world, m, &unnamed)));
            }
            error.hint(format!("see what it can become: {}", super::offer(world.ctx, &["run", &file.display().to_string(), "--dry-run"])))
        }
        f::Stage::Option { j } => {
            let mut error = CliError::failed("a step option the machine leaves to the run has no value it can take");
            if let Some(resolved) = machine_of(world, state, positionals).and_then(|m| world.machine(m)).and_then(MachineFacts::resolved) {
                if let Some(option) = resolved.options.get(index(j)) {
                    error = CliError::failed(format!("{} of step {} has no value it can take", option.name, option.step));
                }
            }
            error.ours()
        }
        f::Stage::Live { r } => {
            let r = index(r);
            let reference = &world.tables.lives[r];
            let content =
                world.live_media(r).map(|media| format!(" ({})", unnamed.name(names::media(&world.registry, media), &media.to_string()))).unwrap_or_default();
            let named_to = state.line.named.iter().find_map(|(j, value)| match value {
                f::Value::Live { r: given } if index(given) == r => Some(index(j)),
                _ => None,
            });
            let resolved = machine_of(world, state, positionals).and_then(|m| world.machine(m)).and_then(MachineFacts::resolved);
            let input = match (named_to, resolved) {
                (Some(j), Some(resolved)) => resolved.inputs.get(j).map(|input| input.name.clone()),
                _ => None,
            };
            let mut error = CliError::failed(match input {
                Some(name) => format!("the live source {reference}{content} is not what the input {name} takes"),
                None => format!("the live source {reference}{content} is not what this machine takes"),
            });
            if let Some(m) = machine_of(world, state, positionals) {
                error = error.context(format!("its inputs: {}", inputs_said(world, m, &unnamed)));
            }
            error.hint("name it to an input that takes what it gives: --live <input>=<urn>; capdag run <machine> --explain shows what each input takes")
        }
        f::Stage::Provider => {
            let mut error = CliError::failed("the run needs a cartridge no registry provides");
            let needs = machine_of(world, state, positionals).and_then(|m| world.needs(m));
            let refused_dev = needs.map(|needs| needs.refused_dev.as_slice()).unwrap_or_default();
            if let Some(needs) = needs {
                let by = if refused_dev.is_empty() { "no cartridge" } else { "no cartridge this capdag uses" };
                for (cap, providers) in &needs.missing {
                    if providers.is_empty() {
                        error = error.context(format!("{} is provided by {by}", unnamed.name(names::cap_urn(&world.registry, &cap.to_string()), &cap.to_string())));
                    }
                }
            }
            if world.ctx.host.cartridge_registry().is_none() {
                error = error.context("this capdag is a development build, bound to no cartridge registry");
            }
            if !refused_dev.is_empty() {
                return unnamed.said_in(
                    refused_dev.iter().fold(error, |error, refused| error.context(refused)).hint(super::cartridge::INSTALL_DEV_AGAIN),
                );
            }
            error.hint("`capdag dev install <project>` installs a cartridge you build; --dev-bin runs one")
        }
        other => CliError::failed(format!("there is no way at {other:?}")).ours(),
    };
    unnamed.said_in(error)
}

/// The machine the line runs, written as the model reads it.
async fn written_machine(world: &mut World<'_>, state: &RunState, positionals: &[f::Positional]) -> Result<usize, CliError> {
    let line = state.line.clone();
    let written = world.settle(positionals, |w| f::run_line::written(w, line.clone())).await?;
    Ok(index(&written.machine.as_ref().expect("the line that runs a machine writes it").base))
}

/// The inputs a file given by position (`p`), or `-` (`None`), can go to.
async fn candidates(
    world: &mut World<'_>,
    state: &RunState,
    positionals: &[f::Positional],
    p: Option<usize>,
) -> Result<(usize, Vec<usize>), CliError> {
    let line = state.line.clone();
    let written = world.settle(positionals, |w| f::run_line::written(w, line.clone())).await?;
    let machine = written.machine.clone().expect("the line that runs a machine writes it");
    let js = match p {
        Some(p) => {
            world
                .settle(positionals, |w| f::path_candidates(w, machine.clone(), written.clone(), f::nat(p)))
                .await?
        }
        None => world.settle(positionals, |w| f::stdin_candidates(w, machine.clone(), written.clone())).await?,
    };
    Ok((index(&machine.base), js.iter().map(index).collect()))
}

fn input_choices(world: &World<'_>, m: usize, js: &[usize], suffix: &str, unnamed: &names::Unnamed) -> Vec<Choice> {
    let resolved = world.machine(m).and_then(MachineFacts::resolved).expect("asked of a machine that resolves");
    js.iter()
        .map(|&j| Choice {
            label: resolved.inputs[j].name.clone(),
            detail: unnamed.name(names::media(&world.registry, &resolved.inputs[j].media_urn), &resolved.inputs[j].media_urn.to_string()),
            urn: Some(resolved.inputs[j].media_urn.to_string()),
            value: format!("{}{suffix}", resolved.inputs[j].name),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    // TEST24074: a name that is no input or step option of the machine is said
    // to mean every name a typo away, and, for a machine of one, that one, each
    // once; a name nothing is near is said to mean nothing.
    #[test]
    fn test24074_a_name_the_machine_lacks_means_its_typos_and_its_only_one() {
        let one = vec!["prompt".to_string()];
        assert_eq!(
            names_meant(&[f::NameCue::Near, f::NameCue::OnlyOne], "promt", &one),
            vec![("did you mean", "prompt".to_string())]
        );
        assert_eq!(names_meant(&[f::NameCue::OnlyOne], "text", &one), vec![("its one is", "prompt".to_string())]);
        let two = vec!["max-tokens".to_string(), "max-token".to_string(), "temperature".to_string()];
        assert_eq!(
            names_meant(&[f::NameCue::Near], "max-tokenz", &two),
            vec![("did you mean", "max-token".to_string()), ("did you mean", "max-tokens".to_string())]
        );
        assert!(names_meant(&[], "seed", &two).is_empty());
    }

    /// What a person who typed `line` and is refused so reads.
    fn refused(line: &str, refusal: f::CliRefusal) -> String {
        let argv: Vec<String> = line.split(' ').map(str::to_string).collect();
        cli_refusal(&argv, &refusal).render(&super::super::term::Style::plain())
    }

    // TEST20252: `capdag run` with nothing after it says what it can be given,
    // each with its line, the parts to fill in unquoted.
    #[test]
    fn test20252_a_run_of_nothing_says_what_to_give_it() {
        assert_eq!(
            refused("capdag run", f::CliRefusal::Line { r: f::Refusal::NothingToRun }),
            "error: nothing to run: give a machine, or the inputs to plan one from\n\
             hint: see what a file can become: capdag run <file> --dry-run; or run a machine: capdag run <file>.machine <inputs>\n"
        );
    }

    // TEST20253: the first command run offline, before the fabric was ever
    // cached, gives the same line to run once while connected.
    #[test]
    fn test20253_offline_before_the_fabric_is_cached_says_to_run_it_once_connected() {
        assert_eq!(
            refused("capdag --offline caps pdf", f::CliRefusal::FabricNotCached),
            "error: the fabric is not cached on this machine, and --offline was given: run once without it\n\
             hint: run it once while connected, which caches the fabric: capdag caps pdf\n"
        );
    }

    // TEST20254: a run that needs a cartridge that is not here, offline, gives
    // the line that downloads it.
    #[test]
    fn test20254_a_missing_cartridge_offline_gives_the_line_that_downloads_it() {
        assert_eq!(
            refused("capdag --offline run pages.machine report.pdf", f::CliRefusal::Line { r: f::Refusal::Offline }),
            "error: the run needs a cartridge that has to be downloaded, and --offline was given\n\
             hint: connect, and its cartridge is downloaded: capdag run pages.machine report.pdf\n"
        );
    }

    // TEST20255: --from with no - gives the line that reads what is piped.
    #[test]
    fn test20255_from_without_stdin_gives_the_line_that_reads_it() {
        assert_eq!(
            refused("capdag run --from txt --to json", f::CliRefusal::Line { r: f::Refusal::FromWithoutStdin }),
            "error: --from says what - holds, and no - was given\n\
             hint: pipe the data in, and read it as -: <command> | capdag run - --from txt --to json\n"
        );
    }

    // TEST20256: --input with no machine says where the machine goes, and how
    // files are given without one.
    #[test]
    fn test20256_a_named_input_with_no_machine_says_where_the_machine_goes() {
        assert_eq!(
            refused("capdag run --input doc=@a.pdf", f::CliRefusal::Line { r: f::Refusal::NamedWithoutMachine }),
            "error: --input and --live name a machine's inputs, and no machine was given\n\
             hint: give the machine first: capdag run <file>.machine --input doc=@a.pdf; or, with no machine, give the \
             files by position: capdag run <files> --to <type>\n"
        );
    }
}
