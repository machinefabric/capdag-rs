//! A `capdag run` line, as the model knows it, and the world
//! it is decided in.
//!
//! The model (`CapdagCli.Line`) names what a line gives by number: files,
//! live sources and machines by their place in the tables here, a machine's
//! inputs and step options by their place in it. This module reads a line
//! into those terms ([`Tables`], [`RunState`]), and builds the model's world
//! from what is known of the files, the fabric, the planner and the
//! cartridges.
//!
//! The world is built on demand. Detecting a file, resolving a machine,
//! planning, and asking the cartridge registry are done only when the model
//! asks for what they answer: each round, the model is asked with what is
//! known so far, every fact it asked for that is not known yet is recorded,
//! those are found, and it is asked again. A round in which it asked for
//! nothing unknown is its answer. So a line the model refuses before it looks
//! at a file never has a file detected, and one it settles without planning
//! is never planned.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use super::ctx::{self, Ctx};
use super::error::{then_report, unreadable, CliError, CliResult};
use super::formal::{self as f, index, list, nat};
use super::inputs;
use super::inspect::Inspection;
use super::names;
use super::ways::{self, LeftOut, Way};
use capdag::fabric::registry::{FabricRegistry, FabricRegistryError};
use capdag::orchestrator::FileEndings;
use capdag::orchestrator::installed::{self, FromDev, FromRegistry, Need, NotUsed};
use capdag::orchestrator::machine_plan::{MachineAnchor, ResolvedNotation, RunInputs, StrandPlan};
use capdag::planner as p;
use capdag::{CapUrn, MediaUrn};

// =============================================================================
// What a line names
// =============================================================================

/// A file a line names: by position, or after `@` in `--input`, or typed as
/// an answer.
#[derive(Debug, Clone)]
pub struct FileEntry {
    pub path: PathBuf,
    /// Whether it is there to read.
    pub there: bool,
}

/// A machine a line runs or plans: written in a file, written inline, or
/// planned.
#[derive(Debug, Clone)]
pub enum MachineEntry {
    /// A `.machine` file.
    File(PathBuf),
    /// Notation written on the line, or a planned machine in alias form.
    Inline(String),
}

impl MachineEntry {
    /// How the machine is written on a line that runs it.
    pub fn argument(&self) -> String {
        match self {
            MachineEntry::File(path) => path.display().to_string(),
            MachineEntry::Inline(notation) => notation.clone(),
        }
    }

    /// How a person names it in a message.
    pub fn shown(&self) -> String {
        match self {
            MachineEntry::File(path) => path.display().to_string(),
            MachineEntry::Inline(_) => "the machine".to_string(),
        }
    }
}

/// Everything a line names, by the numbers the model knows it by. Entries
/// are only ever added: a number keeps what it names for the whole command.
#[derive(Debug, Clone, Default)]
pub struct Tables {
    pub files: Vec<FileEntry>,
    /// Live sources, as their URNs were written.
    pub lives: Vec<String>,
    pub machines: Vec<MachineEntry>,
}

impl Tables {
    pub fn add_file(&mut self, path: PathBuf, there: bool) -> usize {
        self.files.push(FileEntry { path, there });
        self.files.len() - 1
    }

    pub fn add_live(&mut self, urn: String) -> usize {
        self.lives.push(urn);
        self.lives.len() - 1
    }

    pub fn add_machine(&mut self, machine: MachineEntry) -> usize {
        self.machines.push(machine);
        self.machines.len() - 1
    }
}

/// The files a path given on a line names: a file, each content file of a
/// directory, or each file a glob matches, sorted. A path that names nothing
/// is one file that is not there, for the model to refuse by name.
pub fn files_of(tables: &mut Tables, given: &str) -> CliResult<Vec<usize>> {
    let path = PathBuf::from(given);
    if given.contains('*') || given.contains('?') || path.is_dir() {
        match inputs::expand(given) {
            Ok(files) => return Ok(files.into_iter().map(|file| tables.add_file(file, true)).collect()),
            Err(error) if error.problem().starts_with("no file matches") => {
                return Ok(vec![tables.add_file(path, false)]);
            }
            Err(error) => return Err(error),
        }
    }
    let there = path.is_file();
    Ok(vec![tables.add_file(path, there)])
}

/// Whether an argument is a live source: a media URN of a live family.
pub fn is_live_urn(token: &str) -> bool {
    token.starts_with("media:") && MediaUrn::from_string(token).is_ok_and(|urn| urn.is_live_feed())
}

/// What a positional argument is spelled as: all that decides whether it is
/// the machine.
pub fn spelling(token: &str) -> f::Spelling {
    if token.starts_with('[') {
        f::Spelling::Bracket
    } else if token.ends_with(".machine") {
        f::Spelling::MachineFile
    } else if token == "-" {
        f::Spelling::Dash
    } else if is_live_urn(token) {
        f::Spelling::LiveUrn
    } else {
        f::Spelling::Other
    }
}

/// Whether a name, wrapped in `[` `]`, is machine notation: what a machine
/// written without its brackets reads as.
pub fn reads_as_notation(name: &str) -> bool {
    capdag::machine::syntax::parse_syntax(&format!("[{name}]")).is_ok_and(|statements| !statements.is_empty())
}

/// What a machine file a line names is called, as it was given.
fn machine_file_name(machine: &MachineEntry) -> Option<&str> {
    match machine {
        MachineEntry::File(path) => path.to_str(),
        MachineEntry::Inline(_) => None,
    }
}

/// What the world shows of a file a line names, beyond whether it is there:
/// for one that is there, whether it holds a machine; for one that is not,
/// what its name also is. The model decides which of these a refusal says.
#[derive(Debug, Clone, Default)]
pub struct FileClues {
    /// It is there, and holds machine notation.
    pub holds_machine: bool,
    /// Its name is a capability's.
    pub capability: bool,
    /// The files that are there closest to its name in spelling, when any is
    /// a typo away: every one at that distance.
    pub near: Vec<PathBuf>,
    /// Its name is a media type's.
    pub media_type: bool,
    /// It is written `~/…`, and under the home directory that path is there.
    pub home: Option<PathBuf>,
    /// It is a URL.
    pub url: bool,
}

/// The size past which a file is not read to see whether it holds a machine:
/// a machine's notation is text a person writes.
const MACHINE_TEXT_LIMIT: u64 = 1 << 20;

/// Whether a file holds machine notation.
fn holds_machine(path: &Path) -> bool {
    if path.metadata().map_or(true, |meta| meta.len() > MACHINE_TEXT_LIMIT) {
        return false;
    }
    match std::fs::read_to_string(path) {
        Ok(text) => capdag::machine::syntax::parse_syntax(&text).is_ok_and(|statements| !statements.is_empty()),
        Err(_) => false,
    }
}

/// The most edits a name is from what was meant for it to be a typo of it:
/// one in a short name, two in a longer one.
fn typo_edits(name: &str) -> usize {
    if name.chars().count() <= 6 {
        1
    } else {
        2
    }
}

/// The names of `candidates` a typo away from `name`: every one at the fewest
/// edits, sorted.
pub fn typos_of<'a>(name: &str, candidates: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut near: Vec<(usize, &str)> = candidates
        .into_iter()
        .filter(|candidate| *candidate != name)
        .map(|candidate| (strsim::damerau_levenshtein(name, candidate), candidate))
        .filter(|(edits, _)| *edits <= typo_edits(name))
        .collect();
    let Some(fewest) = near.iter().map(|(edits, _)| *edits).min() else {
        return Vec::new();
    };
    near.retain(|(edits, _)| *edits == fewest);
    let mut names: Vec<String> = near.into_iter().map(|(_, candidate)| candidate.to_string()).collect();
    names.sort();
    names.dedup();
    names
}

/// What a type a line names, that names none, may be instead: the media
/// type names a typo away, the type it names without its leading dot, and,
/// for a file's name, the type its extension names.
#[derive(Debug, Clone, Default)]
pub struct TypeClues {
    /// The flag that gives it: `--to`, `--from`, `--in` or `--out`.
    pub flag: String,
    /// The token, as the line gives it.
    pub token: String,
    pub near: Vec<String>,
    pub undotted: Option<String>,
    pub extension: Option<String>,
    /// The types whose names or titles say what the token says, looked for
    /// when it is nothing else.
    pub meant: Vec<String>,
}

impl TypeClues {
    pub fn cues(&self) -> Vec<f::TypeCue> {
        let mut cues = Vec::new();
        if !self.near.is_empty() {
            cues.push(f::TypeCue::Near);
        }
        if self.undotted.is_some() {
            cues.push(f::TypeCue::Dotted);
        }
        if self.extension.is_some() {
            cues.push(f::TypeCue::FileName);
        }
        cues
    }
}

/// What `token`, which names no media type, may be instead.
pub async fn type_clues(registry: &FabricRegistry, flag: &str, token: &str) -> CliResult<TypeClues> {
    let names = registry.alias_names().map_err(ctx::registry_failure)?;
    let mut near = Vec::new();
    for name in typos_of(token, names.iter().map(String::as_str)) {
        if media_type(registry, &name).await?.is_some() {
            near.push(name);
        }
    }
    let undotted = match token.strip_prefix('.') {
        Some(rest) if media_type(registry, rest).await?.is_some() => Some(rest.to_string()),
        _ => None,
    };
    let extension = match Path::new(token).extension().and_then(|e| e.to_str()) {
        Some(ext) if undotted.is_none() && media_type(registry, ext).await?.is_some() => Some(ext.to_string()),
        _ => None,
    };
    let mut meant = Vec::new();
    if near.is_empty() && undotted.is_none() && extension.is_none() {
        for name in super::search::types_meant(registry, token, matches!(flag, "--to" | "--out")).await? {
            if media_type(registry, &name).await?.is_some() {
                meant.push(name);
            }
        }
    }
    Ok(TypeClues { flag: flag.to_string(), token: token.to_string(), near, undotted, extension, meant })
}

/// The entries of `path`'s directory a typo away from its name, of those
/// `keep` admits: every one at the fewest edits, by name.
fn near_entries(path: &Path, keep: impl Fn(&Path) -> bool) -> Vec<PathBuf> {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return Vec::new();
    };
    let parent = path.parent().filter(|parent| !parent.as_os_str().is_empty());
    let dir = parent.map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut near: Vec<(usize, String)> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|candidate| keep(candidate))
        .filter_map(|candidate| candidate.file_name().and_then(|n| n.to_str()).map(str::to_string))
        .map(|candidate| (strsim::damerau_levenshtein(name, &candidate), candidate))
        .filter(|(edits, _)| *edits <= typo_edits(name))
        .collect();
    let Some(fewest) = near.iter().map(|(edits, _)| *edits).min() else {
        return Vec::new();
    };
    near.retain(|(edits, _)| *edits == fewest);
    near.sort();
    near.into_iter()
        .map(|(_, candidate)| parent.map_or_else(|| PathBuf::from(&candidate), |parent| parent.join(&candidate)))
        .collect()
}

/// A path written `~/…`, under the home directory, when it is there.
fn at_home(given: &str) -> Option<PathBuf> {
    let rest = given.strip_prefix("~/")?;
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    let path = PathBuf::from(home).join(rest);
    path.exists().then_some(path)
}

/// Whether stdin is data the shell gave the command: a pipe, or a file
/// redirected into it. A terminal, or nothing (`/dev/null`), is not.
#[cfg(unix)]
pub fn stdin_piped() -> bool {
    use std::os::fd::AsFd;
    use std::os::unix::fs::FileTypeExt;
    let Ok(fd) = std::io::stdin().as_fd().try_clone_to_owned() else {
        return false;
    };
    std::fs::File::from(fd).metadata().is_ok_and(|meta| meta.file_type().is_fifo() || meta.is_file())
}

/// Whether stdin is data the shell gave the command: on Windows, whatever
/// is not a console, the null device among them.
#[cfg(windows)]
pub fn stdin_piped() -> bool {
    use std::io::IsTerminal;
    !std::io::stdin().is_terminal()
}

/// Positional arguments, read: the machine when the first is spelled as one
/// and no `--` came before them, and every other as an input. A path is the
/// files it names, each an argument of its own, in the order given.
pub fn read_positionals(
    tables: &mut Tables,
    before: &[String],
    after: &[String],
) -> CliResult<(Option<f::Written>, Vec<f::Positional>)> {
    let separated = before.is_empty() && !after.is_empty();
    let mut args: Vec<f::Arg> = Vec::new();
    for (at, token) in before.iter().chain(after.iter()).enumerate() {
        let spelled = spelling(token);
        match spelled {
            f::Spelling::Bracket | f::Spelling::MachineFile if at == 0 && !separated => {
                let entry = if spelled == f::Spelling::Bracket {
                    MachineEntry::Inline(token.clone())
                } else {
                    MachineEntry::File(PathBuf::from(token))
                };
                args.push(f::Arg { spelling: spelled, names: nat(tables.add_machine(entry)) });
            }
            f::Spelling::Dash => args.push(f::Arg { spelling: spelled, names: nat(0) }),
            f::Spelling::LiveUrn => args.push(f::Arg { spelling: spelled, names: nat(tables.add_live(token.clone())) }),
            // A bracket or `.machine` anywhere else is an input: a path.
            _ => {
                for p in files_of(tables, token)? {
                    args.push(f::Arg { spelling: f::Spelling::Other, names: nat(p) });
                }
            }
        }
    }
    let (machine, positionals) = f::read_args(separated, list(args));
    Ok((machine, positionals.0))
}

// =============================================================================
// A machine, as the world knows it
// =============================================================================

/// A step option a machine leaves to the run: no constant in its notation,
/// no default, no per-cap setting.
#[derive(Debug, Clone)]
pub struct OpenOption {
    /// The step's name: the node its main output goes to, as the notation
    /// writes it.
    pub step: String,
    /// The option's name in its cap's definition.
    pub name: String,
    /// The step's capability, by its short name.
    pub cap: String,
    /// What the capability says it is.
    pub description: String,
    /// What it takes.
    pub media_urn: String,
    /// The values it can take, when its definition lists them.
    pub allowed: Option<Vec<String>>,
    /// The step's token in each strand's plan: where its value is given.
    pub strand: usize,
    pub token: String,
}

impl OpenOption {
    /// What the option is for, as a question: the capability that needs it,
    /// and what the capability says it is.
    pub fn asks(&self) -> String {
        match self.purpose() {
            Some(purpose) => format!("{} needs `{}`: {purpose}", self.cap, self.name),
            None => format!("{} needs `{}`", self.cap, self.name),
        }
    }

    /// What the capability says the option is, as it stands after its name;
    /// `None` where it says nothing.
    pub fn purpose(&self) -> Option<String> {
        let description = self.description.trim().trim_end_matches('.');
        if description.is_empty() {
            return None;
        }
        // A sentence in the definition, the end of one here: its first letter
        // is small, unless the word is an acronym's.
        let mut letters = description.chars();
        let first = letters.next().expect("it is not empty");
        let small = !letters.clone().next().is_some_and(char::is_uppercase);
        Some(if small { format!("{}{}", first.to_lowercase(), letters.as_str()) } else { description.to_string() })
    }

    /// How `--arg` names it: by its name alone when no other step has an
    /// option of that name, and `<step>.<option>` otherwise.
    pub fn flag_name(&self, shared: bool) -> String {
        if shared {
            format!("{}.{}", self.step, self.name)
        } else {
            self.name.clone()
        }
    }
}

/// A machine that resolves: what it takes, gives and leaves to the run.
pub struct Resolved {
    pub resolution: ResolvedNotation,
    pub inputs: Vec<MachineAnchor>,
    pub outputs: Vec<MachineAnchor>,
    pub options: Vec<OpenOption>,
    /// Every cap its steps run.
    pub caps: Vec<CapUrn>,
}

impl Resolved {
    /// Whether another option of the machine has the name option `j` has.
    pub fn shared(&self, j: usize) -> bool {
        let name = &self.options[j].name;
        self.options.iter().enumerate().any(|(k, other)| k != j && &other.name == name)
    }

    /// How `--arg` names option `j`.
    pub fn flag_name(&self, j: usize) -> String {
        self.options[j].flag_name(self.shared(j))
    }
}

/// What the world knows of one machine: it resolves, or why it does not.
pub enum MachineFacts {
    Resolves(Resolved),
    Unresolved(CliError),
}

impl MachineFacts {
    pub fn resolved(&self) -> Option<&Resolved> {
        match self {
            MachineFacts::Resolves(resolved) => Some(resolved),
            MachineFacts::Unresolved(_) => None,
        }
    }
}

/// What running a machine needs that is not on this machine: for each cap
/// no bundled, installed or dev cartridge provides, the registry's
/// cartridges that provide it.
#[derive(Debug, Clone, Default)]
pub struct Needs {
    pub missing: Vec<(CapUrn, Vec<String>)>,
    /// The cartridges that are installed and need an update for this capdag:
    /// one that provides a missing cap is brought up to date for the run.
    pub outdated: Vec<super::cartridge::Outdated>,
}

impl Needs {
    pub fn needs_cartridge(&self) -> bool {
        !self.missing.is_empty()
    }

    /// The ways the registry leaves: none when a cap has no provider, several
    /// when one has several, else one.
    pub fn providers(&self) -> f::Choices {
        if self.missing.iter().any(|(_, providers)| providers.is_empty()) {
            f::Choices::None
        } else if self.missing.iter().any(|(_, providers)| providers.len() > 1) {
            f::Choices::Many
        } else {
            f::Choices::One
        }
    }
}

/// What a machine makes of the values its inputs are given, against the name
/// with an extension `-o` gives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Made {
    pub results: f::Results,
    /// The extension of the one result, when there is one.
    pub extension: Option<String>,
    /// The folder results are written in instead: what `-o` gives, without the
    /// file's ending it has.
    pub folder: PathBuf,
}

/// What an input is given, as far as a plan is made of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum GivenValue {
    /// A file, by its place in the tables.
    File(usize),
    /// Text, or stdin: a value of the input's declared type.
    Untyped,
    Live,
}

/// A value given to an input, as a plan of the run reads it.
pub struct GivenTo {
    /// The input, by its place among the machine's.
    pub input: usize,
    /// What a file was detected to be; none for a value that is no file.
    pub media: Option<MediaUrn>,
    pub live: bool,
}

/// What a run binds to the inputs of strand `strand`: a sequence where an
/// input is given several values or a live source, and, for an input given
/// only files, what they are: one file's type, or the join of several files'.
pub fn run_inputs(inputs: &[MachineAnchor], strand: usize, given: &[GivenTo]) -> RunInputs {
    let mut bound = RunInputs::default();
    for (j, input) in inputs.iter().enumerate().filter(|(_, input)| input.strand == strand) {
        let values: Vec<&GivenTo> = given.iter().filter(|value| value.input == j).collect();
        if values.len() > 1 || values.iter().any(|value| value.live) {
            bound.sequences.insert(input.name.clone());
        }
        let files: Option<Vec<MediaUrn>> = values.iter().map(|value| value.media.clone()).collect();
        if let Some(files) = files.filter(|files| !files.is_empty()) {
            bound.media.insert(input.name.clone(), MediaUrn::least_upper_bound(&files));
        }
    }
    bound
}

/// What planning found for the line's inputs.
pub struct PlanFacts {
    /// What the inputs can become, when no `--to` says.
    pub targets: Vec<p::ConvergentTargetInfo>,
    /// The machines that make what `--to` names, in the order they are
    /// offered: each as the number of its entry in the tables.
    pub machines: Vec<usize>,
    /// How each machine is offered: those listed at once, the recommended one
    /// first, then the less direct ones.
    pub described: Vec<Way>,
    /// How many of `machines` are listed at once.
    pub first: usize,
    /// Whether the line settles on the only machine there is, asking nobody.
    pub settled: bool,
    /// Whether there are more ways than these: the search stopped at its limit.
    pub cut: bool,
    /// Machines that cannot run here, and why: not offered.
    pub left_out: Vec<LeftOut>,
    /// Ways the planner found and could not write as machines.
    pub excluded: Vec<p::ExcludedCandidate>,
    /// What the inputs are, said for a person: `2 pdf and 1 txt`.
    pub what: String,
    /// What a question calls the inputs: `report.pdf`, `these 3 files`.
    pub asked: String,
    /// What `--to` names, as it was given.
    pub made: String,
}

impl PlanFacts {
    /// What is said before a count of the ways that run here: a search that
    /// stopped at its limit found more, and whether they run here is known only
    /// when all it gave do.
    pub fn counted(&self) -> &'static str {
        match (self.cut, self.left_out.is_empty()) {
            (false, _) => "",
            (true, true) => "more than ",
            (true, false) => "at least ",
        }
    }

    /// How many ways the search gave, those that cannot run here with them.
    pub fn found(&self) -> usize {
        self.described.len() + self.left_out.len()
    }
}

/// The planning flags, as `run` and `plan` take them.
#[derive(Debug, Clone, Default, clap::Args)]
pub struct PlanningFlags {
    /// Where inputs of several types meet: combine them, or treat each on its own
    #[arg(long, value_name = "HOW", value_parser = ["auto", "combine", "independent"])]
    pub converge: Option<String>,
    /// Where converging paths meet: auto, earliest, latest, source, target or depth=<n>
    #[arg(long = "where", value_name = "WHERE")]
    pub location: Option<String>,
    /// How converging paths are joined
    #[arg(long, value_name = "HOW", value_parser = ["any", "generalize", "collect", "merge"])]
    pub mechanism: Option<String>,
    /// The order machines are listed in
    #[arg(long, value_name = "ORDER", value_parser = ["intent", "shortest", "cost"])]
    pub rank: Option<String>,
    /// How many steps a machine may have at most
    #[arg(long, value_name = "N")]
    pub depth: Option<usize>,
    /// How many paths are searched at most
    #[arg(long, value_name = "N")]
    pub max_paths: Option<usize>,
}

impl PlanningFlags {
    /// Whether any was given.
    pub fn given(&self) -> bool {
        self.converge.is_some()
            || self.location.is_some()
            || self.mechanism.is_some()
            || self.rank.is_some()
            || self.depth.is_some()
            || self.max_paths.is_some()
    }

    /// The planner's request for `sources` to make `targets`.
    pub fn request(&self, sources: Vec<p::SourceSpec>, targets: Vec<MediaUrn>) -> CliResult<p::PlanRequest> {
        let converge = self.converge.as_deref().unwrap_or("auto");
        let location = self.location.as_deref().unwrap_or("auto");
        let mechanism = self.mechanism.as_deref().unwrap_or("any");
        let presence = match converge {
            "combine" => p::ConvergencePresence::Converged,
            "independent" => p::ConvergencePresence::Independent,
            _ => p::ConvergencePresence::Auto,
        };
        let where_ = match location {
            "auto" => p::ConvergenceLocation::Auto,
            "earliest" => p::ConvergenceLocation::Earliest,
            "latest" => p::ConvergenceLocation::Latest,
            "source" => p::ConvergenceLocation::AtSource,
            "target" => p::ConvergenceLocation::AtTarget,
            other => match other.strip_prefix("depth=").map(str::parse::<usize>) {
                Some(Ok(depth)) => p::ConvergenceLocation::AtDepth(depth),
                _ => {
                    return Err(CliError::usage(format!("--where '{other}' is not a place converging paths meet"))
                        .context("it is auto, earliest, latest, source, target or depth=<n>")
                        .hint("give --where one of those, or leave it out: it is then auto"))
                }
            },
        };
        let how = match mechanism {
            "generalize" => p::ConvergenceMechanism::Generalize,
            "collect" => p::ConvergenceMechanism::Collect,
            "merge" => p::ConvergenceMechanism::Merge,
            _ => p::ConvergenceMechanism::Any,
        };
        let ranking = match self.rank.as_deref().unwrap_or("intent") {
            "shortest" => p::RankPolicy::Shortest,
            "cost" => p::RankPolicy::Cost,
            _ => p::RankPolicy::Intent,
        };
        let configured = converge != "auto" || location != "auto" || mechanism != "any";
        Ok(p::PlanRequest {
            sources,
            targets: p::TargetSpec::Exact(targets),
            convergence: p::ConvergencePolicy {
                presence,
                location: where_,
                mechanism: how,
                at_type: None,
                arity: p::ConvergenceArity::Auto,
            },
            divergence: p::DivergencePolicy::default(),
            ranking,
            search: p::SearchDirection::Auto,
            mode: if configured { p::PlanMode::Configured } else { p::PlanMode::Auto },
            max_depth: self.depth.unwrap_or(p::PlanRequest::DEFAULT_MAX_DEPTH),
            max_paths: self.max_paths.unwrap_or(p::PlanRequest::DEFAULT_MAX_PATHS),
            max_candidates: p::PlanRequest::DEFAULT_MAX_CANDIDATES,
        })
    }
}

/// What a type token names: text holding `:` is a media URN; otherwise a
/// media alias; otherwise an extension, which some file types of the fabric
/// list.
enum Named {
    Type(MediaUrn),
    Extension,
}

/// What `token` names, or `None` when it names none.
async fn named_type(registry: &FabricRegistry, token: &str) -> CliResult<Option<Named>> {
    if token.contains(':') {
        return Ok(MediaUrn::from_string(token).ok().map(Named::Type));
    }
    match registry
        .resolve_alias_typed(token, Some(capdag::fabric::alias::AliasTargetKind::Media))
        .await
    {
        Ok(target) => return Ok(MediaUrn::from_string(&target).ok().map(Named::Type)),
        Err(e) => ctx::nothing_by_that_name(e)?,
    }
    let defined = registry.file_media_for_extension(token).await.map_err(ctx::registry_failure)?;
    Ok((!defined.is_empty()).then_some(Named::Extension))
}

/// A type a line names to search by (`--to`, `--in`, `--out`): a media alias,
/// a media URN, or an extension a media type of the fabric has, which is
/// `media:ext=<extension>`, read open. `None` when it names none.
pub async fn media_type(registry: &FabricRegistry, token: &str) -> CliResult<Option<MediaUrn>> {
    Ok(match named_type(registry, token).await? {
        None => None,
        Some(Named::Type(media)) => Some(media),
        Some(Named::Extension) => MediaUrn::from_string(&format!("media:ext={token}")).ok(),
    })
}

/// What `--from` says `-` holds.
#[derive(Debug, Clone, PartialEq)]
pub enum FromType {
    /// A media type as it stands, a source when the planner admits it: the
    /// one a media URN is, or content a word names that no one file type holds.
    Type(MediaUrn),
    /// What a file the word names is, a source: a file type; what a file known
    /// only by an extension is, the join of its kinds
    /// ([`capdag::extension_type`]); or the file type that holds the content a
    /// word names ([`file_of`]).
    File(MediaUrn),
    /// An extension whose kinds join to a type with a shape that is no file
    /// type, which [`capdag::extension_type`] refuses: the join, and the
    /// kinds it names.
    NoSource { join: MediaUrn, kinds: Vec<MediaUrn> },
}

impl FromType {
    /// The type `-` is taken as.
    pub fn media(&self) -> &MediaUrn {
        match self {
            FromType::Type(media) | FromType::File(media) => media,
            FromType::NoSource { join, .. } => join,
        }
    }
}

/// What `--from` names. It says what `-` holds, so a word is read as a file
/// wherever it names one, where `--to` reads a media alias first: the file
/// type an alias names; else what a file with that extension is by its name;
/// else, for an alias of content, the file type that holds it. A media URN is
/// the type it is. `None` when it names none.
pub async fn from_type(registry: &FabricRegistry, token: &str) -> CliResult<Option<FromType>> {
    let named = match named_type(registry, token).await? {
        None => return Ok(None),
        Some(Named::Type(media)) if token.contains(':') => return Ok(Some(FromType::Type(media))),
        Some(Named::Type(media)) => {
            let files = registry.file_type_bookends().await.map_err(ctx::registry_failure)?;
            if media.ends_on(&files).is_some() {
                return Ok(Some(FromType::File(media)));
            }
            Some((media, files))
        }
        Some(Named::Extension) => None,
    };
    match (capdag::extension_type(token, registry).await, named) {
        (Ok(join), _) => Ok(Some(FromType::File(join))),
        (Err(capdag::InputResolverError::NamesNoSource { kinds, join, .. }), _) => Ok(Some(FromType::NoSource { join, kinds })),
        (Err(capdag::InputResolverError::UnknownExtension { .. }), Some((media, files))) => {
            let Some(file) = file_of(&media, &files) else { return Ok(Some(FromType::Type(media))) };
            let live = registry.live_source_defs().await.map_err(ctx::registry_failure)?;
            let delivered = live.iter().any(|(_, content, _)| {
                MediaUrn::from_string(content).is_ok_and(|content| content.is_equivalent(&media))
            });
            Ok(Some(if delivered { FromType::Type(media) } else { FromType::File(file) }))
        }
        (Err(capdag::InputResolverError::UnknownExtension { .. }), None) => Ok(None),
        (Err(capdag::InputResolverError::FileTypesNotCached { reason, .. }), _) => {
            Err(CliError::failed(format!("what a .{token} file is by its name could not be known"))
                .context(reason)
                .hint("connect, then run `capdag cache refresh`"))
        }
        (Err(e), _) => Err(CliError::failed(format!("what a .{token} file is by its name could not be known"))
            .context(e.to_string())
            .hint(then_report("run the command again"))),
    }
}

/// The file type that holds `content`: of the file types that are it, the one
/// every other is a narrower kind of. `json-list` is a JSON list file, which a
/// JSON list of records file is too. `None` when no file type is it, or
/// several are and none covers the others, as for prose.
fn file_of(content: &MediaUrn, files: &[MediaUrn]) -> Option<MediaUrn> {
    let holding: Vec<&MediaUrn> = files.iter().filter(|file| file.conforms_to(content)).collect();
    holding.iter().find(|file| holding.iter().all(|other| other.conforms_to(file))).map(|file| (*file).clone())
}

/// A file type as a person is told it: its title, and the word `--from` takes
/// for it, when there is one.
#[derive(Debug, Clone, PartialEq)]
pub struct FileKind {
    pub title: String,
    pub word: Option<String>,
}

impl std::fmt::Display for FileKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.word {
            Some(word) => write!(f, "{} ({word})", self.title),
            None => f.write_str(&self.title),
        }
    }
}

/// The file type `kind` as a person is told it. Its word is one `--from` reads
/// as that very type (`json-list`), else one it reads as a file that may be of
/// it (`json`): an alias, the shortest first, then an extension.
pub async fn file_kind(registry: &FabricRegistry, kind: &MediaUrn) -> CliResult<FileKind> {
    let def = registry.get_media_def(&kind.to_string()).await.map_err(ctx::registry_failure)?;
    let mut words: Vec<String> = Vec::new();
    for alias in registry.cached_aliases().map_err(ctx::registry_failure)? {
        if MediaUrn::from_string(&alias.target).is_ok_and(|target| kind.conforms_to(&target)) {
            words.push(alias.name);
        }
    }
    words.sort_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)));
    words.extend(def.extensions.iter().cloned());
    let mut word = None;
    for candidate in words {
        if let Some(FromType::File(read)) = from_type(registry, &candidate).await? {
            if read.is_equivalent(kind) {
                word = Some(candidate);
                break;
            }
            if word.is_none() && kind.conforms_to(&read) {
                word = Some(candidate);
            }
        }
    }
    Ok(FileKind { title: def.title, word })
}

/// What a line is told when what `--from` names is no source a plan begins on.
#[derive(Debug, Clone)]
pub struct FromRefused {
    pub problem: String,
    /// The files that hold the content it names, when it names content.
    pub holding: Option<String>,
    /// The first word that names one of the files told of.
    pub word: Option<String>,
    /// Whether it names files, and does not tell which.
    pub several: bool,
}

/// Why `--from <token>`, which names `from`, names no source: an extension by
/// the kinds of file it lists, any other type by its title and the files that
/// hold it, each with the word that names it.
pub async fn from_no_source(registry: &FabricRegistry, token: &str, from: &FromType) -> CliResult<FromRefused> {
    const TOLD: usize = 6;
    match from {
        FromType::NoSource { kinds, .. } => {
            let mut told = Vec::with_capacity(kinds.len());
            for kind in kinds {
                told.push(file_kind(registry, kind).await?);
            }
            let named: Vec<String> = told.iter().map(FileKind::to_string).collect();
            Ok(FromRefused {
                problem: format!("--from {token} names more than one kind of file: {}", named.join(" or ")),
                holding: None,
                word: told.into_iter().find_map(|kind| kind.word),
                several: true,
            })
        }
        FromType::Type(media) | FromType::File(media) => {
            let files = registry.file_type_bookends().await.map_err(ctx::registry_failure)?;
            let holding: Vec<&MediaUrn> = files.iter().filter(|file| file.conforms_to(media)).collect();
            // A narrower kind of a file told of is not told of.
            let mut widest: Vec<(bool, &MediaUrn)> = Vec::new();
            for file in &holding {
                let narrower = holding.iter().any(|other| file.conforms_to(other) && !other.conforms_to(file));
                if !narrower {
                    let alias = registry.display_alias_for_urn(&file.to_string()).map_err(ctx::registry_failure)?;
                    widest.push((alias.is_none(), file));
                }
            }
            // The files with a name of their own are the ones a person knows.
            widest.sort_by_key(|(unnamed, _)| *unnamed);
            let mut told = Vec::new();
            for (_, file) in widest.iter().take(TOLD) {
                told.push(file_kind(registry, file).await?);
            }
            let mut named: Vec<String> = told.iter().map(FileKind::to_string).collect();
            if widest.len() > TOLD {
                named.push(format!("and {} more", widest.len() - TOLD));
            }
            Ok(FromRefused {
                problem: format!(
                    "--from {token} is {}, which is {}",
                    title(registry, media)?,
                    f::refusal::says(f::Refusal::FromNoSource)
                ),
                holding: (!named.is_empty()).then(|| format!("files that hold it: {}", named.join(", "))),
                word: told.into_iter().find_map(|kind| kind.word),
                several: false,
            })
        }
    }
}

/// A media type's title, or, with none at hand, its name.
fn title(registry: &FabricRegistry, media: &MediaUrn) -> CliResult<String> {
    match registry.get_cached_media_title(&media.to_string()) {
        Ok(title) => Ok(title),
        Err(poisoned @ FabricRegistryError::LockPoisoned(_)) => Err(ctx::registry_failure(poisoned)),
        Err(_) => names::media(registry, media),
    }
}

/// What a line is told when a source it names is no source a plan begins on.
pub const NO_SOURCE_HINT: &str =
    "a plan begins on a media type that lists file extensions, or on what a live source delivers: see capdag caps";

/// What to do when the planner itself failed: it reads the fabric's
/// definitions, and a cache that lacks some, or holds a broken one, fails it.
const PLANNER_HINT: &str = "connect, run `capdag cache refresh`, then the command again";

/// The refusal of a machine's input that takes what only a device this release
/// withholds gives ([`capdag::capture::withheld_content`]), so nothing on a
/// line can be given to it: which input, and why. `None` for any other input.
fn input_withheld(name: &str, media: &MediaUrn) -> Option<CliError> {
    capdag::capture::withheld_content(media)
        .map(|why| {
            CliError::failed(format!("nothing can be given to the input {name}: {why}"))
                .context(format!("it takes {media}"))
                .hint("run a machine whose input is a file instead: `capdag run <file> --dry-run` shows what a file can become")
        })
}

/// The planner's refusal of sources no plan begins on, said as the model
/// says a `--from` that names one: each is neither a file type nor a live
/// source's content.
fn no_source(sources: &[String]) -> CliError {
    let named = sources.iter().map(|s| format!("'{s}'")).collect::<Vec<_>>().join(", ");
    let verb = if sources.len() == 1 { "is" } else { "are each" };
    CliError::usage(format!("{named} {verb} {}", f::refusal::says(f::Refusal::FromNoSource))).hint(NO_SOURCE_HINT)
}

/// The inputs a value fits most closely, by the signed specificity distance
/// between what it is and what each takes. A value — a detected file, a live
/// source's content — is a complete thing: what it does not mention it does
/// not have, so it fits an input it satisfies, and may fit one that says more
/// than it writes (a distance below zero). Several are returned only when
/// they tie.
pub fn nearest_inputs<'a, T>(media: &MediaUrn, inputs: impl IntoIterator<Item = (T, &'a MediaUrn)>) -> Vec<T> {
    let mut best: Vec<T> = Vec::new();
    let mut nearest: Option<i64> = None;
    for (input, takes) in inputs {
        if !media.satisfies(takes) {
            continue;
        }
        let distance = media.specificity() as i64 - takes.specificity() as i64;
        match nearest {
            Some(closest) if distance > closest => {}
            Some(closest) if distance == closest => best.push(input),
            _ => {
                nearest = Some(distance);
                best = vec![input];
            }
        }
    }
    best
}

// =============================================================================
// The world, built on demand
// =============================================================================

/// A fact the model asked for that is not known yet.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Want {
    /// Resolve machine `m`.
    Machine(usize),
    /// Detect what file `p` is.
    Detect(usize),
    /// What live source `r` gives.
    Live(usize),
    /// What running machine `m` needs.
    Needs(usize),
    /// What machine `m` makes of the values its inputs are given.
    Results(usize, Vec<(usize, GivenValue)>),
    /// Whether a plan begins on what `--from` names.
    FromSource,
    /// Plan the line's inputs.
    Plan,
}

/// What a line's planning is keyed by: what it plans to and from.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct PlanKey {
    to: Vec<String>,
    from: Option<String>,
    inputs: Vec<String>,
}

/// What is known so far.
#[derive(Default)]
struct Known {
    machines: HashMap<usize, Arc<MachineFacts>>,
    media: HashMap<usize, MediaUrn>,
    lives: HashMap<usize, Option<MediaUrn>>,
    needs: HashMap<usize, Needs>,
    results: HashMap<(usize, Vec<(usize, GivenValue)>), Made>,
    /// What was found last of what a machine makes: what `-o` is refused for.
    made: Option<Made>,
    plans: HashMap<PlanKey, Arc<PlanFacts>>,
}

/// What a line says beyond the model's terms: the values the model does not
/// carry, and what decides nothing but is used.
#[derive(Debug, Clone, Default)]
pub struct Extras {
    /// `--to`, as written.
    pub to: Vec<String>,
    /// `--from`, as written.
    pub from: Option<String>,
    /// `--selector`, as written.
    pub selector: Option<String>,
    /// Whether `-o` was given, and where it points.
    pub output: Option<PathBuf>,
}

/// A `run` line, as it stands: the model's line, and the values it does not
/// carry. `texts` holds the text of each `named` entry that is text, in
/// step with `named`; `arg_values` the value of each `--arg`, in step with
/// `args`.
#[derive(Debug, Clone)]
pub struct RunState {
    pub line: f::RunLine,
    pub texts: Vec<Option<String>>,
    pub arg_values: Vec<String>,
    /// Names `--input` and `--live` gave that are no input of the machine:
    /// `named` places past the machine's inputs, in order.
    pub unknown_inputs: Vec<String>,
    /// Names `--arg` gave that are no option the machine leaves to the run.
    pub unknown_options: Vec<String>,
}

/// One `capdag run` command's view of the world.
pub struct World<'a> {
    pub ctx: &'a Ctx,
    pub registry: Arc<FabricRegistry>,
    pub inspection: Inspection<'a>,
    pub tables: Tables,
    pub extras: Extras,
    pub planning: PlanningFlags,
    /// Whether every `--to` and `--from` names a media type.
    pub types_known: bool,
    /// Where `-o` points.
    pub output: f::OutputDir,
    /// What each live source's URN names, whether the fabric defines it.
    live_defined: Vec<bool>,
    /// `--dev-bin`: the cartridge binaries to use.
    dev_bins: Vec<PathBuf>,
    /// What each `--dev-bin` binary provides, once it was asked: it is
    /// started for it only when what a run needs is asked.
    dev_caps: Option<Vec<capdag::Cap>>,
    /// What `--from` names.
    from_type: Option<FromType>,
    /// Why what `--from` names is no source, once it was found to be none.
    from_refused: Option<FromRefused>,
    /// Whether a plan begins on what `--from` names, once it was asked.
    from_source: Option<bool>,
    /// The graph of the whole fabric, once it was read: what the planner
    /// plans on, and admits a source by.
    fabric_graph: Option<Arc<p::LiveCapFab>>,
    known: Known,
    /// What the world shows of each file the line names, by its place.
    pub file_clues: Vec<FileClues>,
    /// For each machine file that is not there, a `.machine` file close to
    /// its name in spelling.
    pub machine_near: Vec<Vec<PathBuf>>,
    /// Whether stdin is data the shell gave the command.
    pub stdin_piped: bool,
    /// What the first `--to` or `--from` that names no type may be instead.
    pub type_clues: TypeClues,
    /// Names `--input` and `--live` gave that are no input of the machine.
    pub unknown_inputs: Vec<String>,
    /// Names `--arg` gave that are no open option of the machine.
    pub unknown_options: Vec<String>,
    /// For each live source the fabric defines none for, those it defines a
    /// typo away.
    pub live_near: Vec<Vec<String>>,
    /// Every live source the fabric defines, once one it does not was given.
    pub live_known: Vec<String>,
}

impl<'a> World<'a> {
    pub fn new(
        ctx: &'a Ctx,
        registry: Arc<FabricRegistry>,
        inspection: Inspection<'a>,
        tables: Tables,
        extras: Extras,
        planning: PlanningFlags,
    ) -> Self {
        World {
            ctx,
            registry,
            inspection,
            tables,
            extras,
            planning,
            types_known: true,
            output: f::OutputDir::Ok,
            live_defined: Vec::new(),
            dev_bins: Vec::new(),
            dev_caps: None,
            from_type: None,
            from_refused: None,
            from_source: None,
            fabric_graph: None,
            known: Known::default(),
            file_clues: Vec::new(),
            machine_near: Vec::new(),
            stdin_piped: stdin_piped(),
            type_clues: TypeClues::default(),
            unknown_inputs: Vec::new(),
            unknown_options: Vec::new(),
            live_near: Vec::new(),
            live_known: Vec::new(),
        }
    }

    /// What the world shows of the files and machine files the line names:
    /// what a refusal of them may say they are instead.
    pub async fn learn_clues(&mut self) -> CliResult<()> {
        let mut clues = Vec::with_capacity(self.tables.files.len());
        for file in &self.tables.files {
            let mut clue = FileClues::default();
            if file.there {
                clue.holds_machine = holds_machine(&file.path);
            } else if let Some(word) = file.path.to_str() {
                clue.near = near_entries(&file.path, |candidate| candidate.is_file());
                clue.home = at_home(word);
                clue.url = word.starts_with("https://") || word.starts_with("http://");
                if capdag::is_alias_token(word) {
                    clue.capability = match self.registry.get_cap(word).await {
                        Ok(_) => true,
                        Err(e) => {
                            ctx::nothing_by_that_name(e)?;
                            false
                        }
                    };
                }
                if !word.contains('/') && !word.contains('\\') {
                    clue.media_type = media_type(&self.registry, word).await?.is_some();
                }
            }
            clues.push(clue);
        }
        self.file_clues = clues;
        self.machine_near = self
            .tables
            .machines
            .iter()
            .map(|machine| match machine {
                MachineEntry::File(path) if !path.is_file() => near_entries(path, |candidate| {
                    candidate.is_file() && candidate.extension().is_some_and(|ext| ext == "machine")
                }),
                _ => Vec::new(),
            })
            .collect();
        Ok(())
    }

    /// What the line names that is cheap to know: whether its types are
    /// types, where `-o` points, which live sources the fabric defines, and
    /// what the `--dev-bin` binaries provide.
    pub async fn learn_line(&mut self, dev_bins: &[PathBuf]) -> CliResult<()> {
        self.learn_types().await?;
        self.output = match &self.extras.output {
            Some(dir) => output_dir(dir),
            None => f::OutputDir::Ok,
        };
        self.learn_lives().await?;
        self.learn_clues().await?;
        self.dev_bins.extend(inputs::dev_binaries(dev_bins)?);
        Ok(())
    }

    /// What the `--dev-bin` binaries provide, as their manifests declare it:
    /// each is started once and asked.
    fn dev_cap_definitions(&mut self) -> CliResult<Vec<capdag::Cap>> {
        if let Some(caps) = &self.dev_caps {
            return Ok(caps.clone());
        }
        let mut caps = Vec::new();
        for binary in &self.dev_bins {
            // A bare binary given by path: a script among them runs under the
            // interpreter PATH holds, as it would from a shell.
            let manifest = self.ctx.host.dev_entry_manifest(binary, None).map_err(|e| {
                ctx::host_failure(
                    format!("--dev-bin {}: what it provides could not be read", binary.display()),
                    e,
                    format!("build it again, then see that it starts: {} manifest", super::shell_word(&binary.display().to_string())),
                )
            })?;
            caps.extend(manifest.cap_groups.iter().flat_map(|g| g.caps.iter().cloned()));
        }
        self.dev_caps = Some(caps.clone());
        Ok(caps)
    }

    /// The caps the `--dev-bin` binaries provide.
    fn dev_caps(&mut self) -> CliResult<Vec<CapUrn>> {
        Ok(self.dev_cap_definitions()?.into_iter().map(|cap| cap.urn).collect())
    }

    /// The types a cap a machine names are the fabric's, as the cartridge
    /// that runs it declares the cap: a `--dev-bin` binary's definition of a
    /// cap the machine names that names a media type the fabric does not
    /// publish is refused, naming each shape, before anything is planned.
    fn check_named_dev_caps(&mut self, m: usize) -> CliResult<()> {
        let Some(resolved) = self.machine(m).and_then(MachineFacts::resolved) else {
            return Ok(());
        };
        let named = resolved.caps.clone();
        let provided = self.dev_cap_definitions()?;
        super::dev::check_dev_media_published(
            &self.registry,
            provided.iter().filter(|cap| named.iter().any(|urn| urn.is_equivalent(&cap.urn))),
        )
    }

    /// Whether every `--to` and `--from` names a media type, as they stand.
    pub async fn learn_types(&mut self) -> CliResult<()> {
        let mut unknown: Option<(&str, String)> = None;
        for token in &self.extras.to {
            if media_type(&self.registry, token).await?.is_none() && unknown.is_none() {
                unknown = Some(("--to", token.clone()));
            }
        }
        if let Some(from) = &self.extras.from {
            let from_type = from_type(&self.registry, from).await?;
            if from_type != self.from_type {
                self.from_source = None;
                self.from_refused = None;
            }
            self.from_type = from_type;
            if self.from_type.is_none() && unknown.is_none() {
                unknown = Some(("--from", from.clone()));
            }
        }
        self.types_known = unknown.is_none();
        self.type_clues = match &unknown {
            Some((flag, token)) => type_clues(&self.registry, flag, token).await?,
            None => TypeClues::default(),
        };
        Ok(())
    }

    /// What `--from` names, when it names a type.
    pub fn from_type(&self) -> Option<&FromType> {
        self.from_type.as_ref()
    }

    /// The type `-` is taken as, when `--from` names one.
    fn from_media(&self) -> Option<MediaUrn> {
        self.from_type.as_ref().map(|from| from.media().clone())
    }

    /// Why what `--from` names is no source, once it was found to be none.
    pub fn from_refused(&self) -> Option<&FromRefused> {
        self.from_refused.as_ref()
    }

    /// Whether a plan begins on what `--from` names: a type, as the planner
    /// admits it ([`begins_on`](Self::begins_on)); a file, as [`from_type`]
    /// decided it.
    pub async fn from_begins_on(&mut self, from: &FromType) -> CliResult<bool> {
        match from {
            FromType::Type(media) => self.begins_on(media).await,
            FromType::File(_) => Ok(true),
            FromType::NoSource { .. } => Ok(false),
        }
    }

    /// The graph of the whole fabric, read once for the command.
    async fn fabric_graph(&mut self) -> CliResult<Arc<p::LiveCapFab>> {
        if let Some(fab) = &self.fabric_graph {
            return Ok(fab.clone());
        }
        let whole = self.ctx.fetching("the capabilities", p::LiveCapFab::from_fabric(&self.registry)).await;
        let fab = Arc::new(whole.map_err(|e| self.ctx.caps_unreadable(e))?);
        self.fabric_graph = Some(fab.clone());
        Ok(fab)
    }

    /// Whether a plan begins on `media`: a file type, or what a live source
    /// delivers. The planner's own admission of a source, on the graph it
    /// plans on, decides it.
    pub async fn begins_on(&mut self, media: &MediaUrn) -> CliResult<bool> {
        let fab = self.fabric_graph().await?;
        match fab.admits_source(media, false) {
            Ok(_) => Ok(true),
            Err(p::PlanError::SourceNotAFileType { .. }) => Ok(false),
            Err(e @ (p::PlanError::FileTypesUnavailable { .. } | p::PlanError::LiveFeedsUnavailable { .. })) => {
                let nothing_fetched = self.ctx.offline || self.ctx.registry().await?.unreachable().is_some();
                Err(CliError::failed(e.to_string()).hint(if nothing_fetched {
                    "they are not all cached: connect, then run `capdag cache refresh`".to_string()
                } else {
                    then_report("check the connection, then run the command again")
                }))
            }
            Err(e) => Err(CliError::failed(format!("whether a plan begins on '{media}' could not be known"))
                .context(e.to_string())
                .ours()),
        }
    }

    /// The values the model is given for whether a plan begins on what
    /// `--from` names: what it is, once known; both, while it is not. It is
    /// read only of a `--from` that names a type, so with none there is
    /// nothing to ask, and the model is given one value it does not read.
    fn from_source_values(&self) -> Vec<bool> {
        match (self.from_source, &self.from_type) {
            (Some(known), _) => vec![known],
            (None, Some(_)) => vec![true, false],
            (None, None) => vec![true],
        }
    }

    /// The content live source `r` gives, as the fabric pairs it; none when
    /// the fabric defines no such source. One this release withholds is
    /// refused, saying why.
    async fn live_content(&self, r: usize) -> CliResult<Option<String>> {
        let named = &self.tables.lives[r];
        let Ok(urn) = MediaUrn::from_string(named) else {
            return Ok(None);
        };
        self.registry.live_source_content_urn(&urn).await.map_err(|e| match e {
            FabricRegistryError::Withheld(why) => CliError::usage(format!("{named}: {why}")).hint("give the run a file recorded beforehand instead"),
            e => ctx::registry_failure(e).with_context(format!("the live source '{named}' could not be looked up")),
        })
    }

    /// Which live sources, added since the last time, the fabric defines.
    pub async fn learn_lives(&mut self) -> CliResult<()> {
        while self.live_defined.len() < self.tables.lives.len() {
            let r = self.live_defined.len();
            let defined = self.live_content(r).await?.is_some();
            self.live_defined.push(defined);
        }
        if self.live_defined.iter().any(|defined| !defined) {
            let sources = self.registry.live_source_defs().await.map_err(ctx::registry_failure)?;
            let urns: Vec<&str> = sources.iter().map(|(urn, _, _)| urn.as_str()).collect();
            self.live_known = urns.iter().map(|urn| urn.to_string()).collect();
            self.live_near = self
                .tables
                .lives
                .iter()
                .zip(&self.live_defined)
                .map(|(urn, defined)| if *defined { Vec::new() } else { typos_of(urn, urns.iter().copied()) })
                .collect();
        }
        Ok(())
    }

    /// The cartridge binaries `--dev-bin` gives the run.
    pub fn dev_binaries(&self) -> Vec<PathBuf> {
        self.dev_bins.clone()
    }

    /// What is known of machine `m`, once it is.
    pub fn machine(&self, m: usize) -> Option<&MachineFacts> {
        self.known.machines.get(&m).map(Arc::as_ref)
    }

    /// Resolve machine `m` now, when it is not known yet.
    pub async fn resolve_machine(&mut self, m: usize) -> CliResult<()> {
        if self.known.machines.contains_key(&m) {
            return Ok(());
        }
        let facts = resolve_entry(self.ctx, &self.registry, &self.tables.machines[m]).await?;
        self.known.machines.insert(m, Arc::new(facts));
        self.check_named_dev_caps(m)
    }

    /// Know machine `m` as it was resolved already.
    pub fn know_machine(&mut self, m: usize, facts: MachineFacts) {
        self.known.machines.insert(m, Arc::new(facts));
    }

    /// What file `p` is, once detected.
    pub fn media_of(&self, p: usize) -> Option<&MediaUrn> {
        self.known.media.get(&p)
    }

    /// What live source `r` gives, once known.
    pub fn live_media(&self, r: usize) -> Option<&MediaUrn> {
        self.known.lives.get(&r).and_then(Option::as_ref)
    }

    /// What the machine the line runs makes, once it was asked.
    pub fn made(&self) -> Option<&Made> {
        self.known.made.as_ref()
    }

    /// What running machine `m` needs, once known.
    pub fn needs(&self, m: usize) -> Option<&Needs> {
        self.known.needs.get(&m)
    }

    /// Forget what running machine `m` needs: a cartridge was installed.
    pub fn forget_needs(&mut self, m: usize) {
        self.known.needs.remove(&m);
    }

    fn plan_key(&self, inputs: &[f::Positional]) -> PlanKey {
        PlanKey {
            to: self.extras.to.clone(),
            from: self.extras.from.clone(),
            inputs: inputs.iter().map(|x| format!("{x:?}")).collect(),
        }
    }

    /// What planning found for `inputs`, once it is planned.
    pub fn plan(&self, inputs: &[f::Positional]) -> Option<&Arc<PlanFacts>> {
        self.known.plans.get(&self.plan_key(inputs))
    }

    /// Ask the model `ask` of the world as it is known, finding every fact it
    /// asks for that is not known, until it asks for nothing new. `inputs`
    /// is what the line gives by position, which planning plans from.
    ///
    /// What the planner finds is two fields of the model's world, not
    /// functions it calls, so asking for them cannot be recorded. Until the
    /// line is planned, the model is asked with every value they can take:
    /// an answer that is the same for all of them does not depend on what
    /// planning would find, and the line is not planned. Whether a plan
    /// begins on what `--from` names is a field too, asked the same way
    /// until it is known; while an answer depends on it, it is the one fact
    /// found, so a line the model refuses for it is never planned.
    pub async fn settle<T: PartialEq>(&mut self, inputs: &[f::Positional], ask: impl Fn(f::World) -> T) -> CliResult<T> {
        loop {
            let round: Arc<Mutex<Round>> = Arc::new(Mutex::new(Round::default()));
            let stand_ins: Vec<Option<(f::Choices, f::Choices)>> = if self.plan(inputs).is_some() {
                vec![None]
            } else {
                [f::Choices::None, f::Choices::Many]
                    .into_iter()
                    .flat_map(|targets| {
                        [f::Choices::None, f::Choices::One, f::Choices::Many]
                            .into_iter()
                            .map(move |machines| Some((targets.clone(), machines)))
                    })
                    .collect()
            };
            let mut answers: Vec<Vec<T>> = self
                .from_source_values()
                .into_iter()
                .map(|from_source| {
                    stand_ins
                        .iter()
                        .map(|stand_in| ask(self.model_world(inputs, &round, stand_in.clone(), from_source)))
                        .collect()
                })
                .collect();
            let by_source = answers.iter().any(|other| other != &answers[0]);
            let mut answers = answers.swap_remove(0);
            let by_plan = answers.iter().any(|other| other != &answers[0]);
            if by_source {
                // What the model asked of the world while `--from` was taken
                // to name a source may be asked only of such a line (planning
                // it, among them): whether it does is found first, alone.
                round.lock().expect("the round is not poisoned").wants = vec![Want::FromSource];
            } else if by_plan {
                round.lock().expect("the round is not poisoned").wants.push(Want::Plan);
            }
            let answer = answers.swap_remove(0);
            let Round { mut wants, faults } = std::mem::take(&mut *round.lock().expect("the round is not poisoned"));
            if let Some(fault) = faults.into_iter().next() {
                return Err(fault);
            }
            let mut seen = HashSet::new();
            wants.retain(|want| seen.insert(want.clone()));
            if wants.is_empty() {
                return Ok(answer);
            }
            for want in wants {
                self.find(want, inputs).await?;
            }
        }
    }

    async fn find(&mut self, want: Want, inputs: &[f::Positional]) -> CliResult<()> {
        match want {
            Want::Machine(m) => self.resolve_machine(m).await,
            Want::Detect(p) => {
                let media = inputs::detect(&self.tables.files[p].path, &self.inspection).await?;
                self.known.media.insert(p, media);
                Ok(())
            }
            Want::Live(r) => {
                let content = match self.live_content(r).await? {
                    Some(content) => Some(MediaUrn::from_string(&content).map_err(|e| {
                        CliError::failed(format!("the fabric's content for '{}' is no media URN", self.tables.lives[r]))
                            .context(e.to_string())
                            .ours()
                    })?),
                    None => None,
                };
                self.known.lives.insert(r, content);
                Ok(())
            }
            Want::Needs(m) => {
                let needs = self.find_needs(m).await?;
                self.known.needs.insert(m, needs);
                Ok(())
            }
            Want::Results(m, given) => {
                let made = self.find_results(m, &given).await?;
                self.known.made = Some(made.clone());
                self.known.results.insert((m, given), made);
                Ok(())
            }
            Want::FromSource => {
                let from = self
                    .from_type
                    .clone()
                    .expect("whether a plan begins on what --from names is asked only of a --from that names a type");
                let begins = self.from_begins_on(&from).await?;
                self.from_refused = if begins {
                    None
                } else {
                    let token = self.extras.from.clone().expect("a --from that names a type was given");
                    Some(from_no_source(&self.registry, &token, &from).await?)
                };
                self.from_source = Some(begins);
                Ok(())
            }
            Want::Plan => {
                let facts = self.find_plan(inputs).await?;
                let key = self.plan_key(inputs);
                self.known.plans.insert(key, Arc::new(facts));
                Ok(())
            }
        }
    }

    /// What machine `m` makes of the values its inputs are given, against the
    /// name `-o` gives: known from its plans, before anything runs.
    async fn find_results(&mut self, m: usize, given: &[(usize, GivenValue)]) -> CliResult<Made> {
        let mut values = Vec::with_capacity(given.len());
        for (input, value) in given {
            let media = match value {
                GivenValue::File(p) => {
                    if !self.known.media.contains_key(p) {
                        let media = inputs::detect(&self.tables.files[*p].path, &self.inspection).await?;
                        self.known.media.insert(*p, media);
                    }
                    self.known.media.get(p).cloned()
                }
                GivenValue::Untyped | GivenValue::Live => None,
            };
            values.push(GivenTo { input: *input, media, live: *value == GivenValue::Live });
        }
        let resolved = self
            .machine(m)
            .and_then(MachineFacts::resolved)
            .ok_or_else(|| CliError::failed("what a machine makes was asked of one that is not known").ours())?;
        let mut results = Vec::new();
        for strand in 0..resolved.resolution.strand_count() {
            results.extend(
                resolved
                    .resolution
                    .results(strand, &run_inputs(&resolved.inputs, strand, &values))
                    .await
                    .map_err(|e| CliError::failed("the machine could not be planned").context(e.to_string()).ours())?,
            );
        }
        let given = self.extras.output.clone().unwrap_or_default();
        let endings = FileEndings::new(self.registry.file_endings().await.map_err(ctx::registry_failure)?);
        let folder = match named_file(&given) {
            Some(name) => given.with_file_name(endings.without(&name)),
            None => given,
        };
        let one = match results.as_slice() {
            // Nothing is written, whatever -o says.
            [] => return Ok(Made { results: f::Results::Own, extension: None, folder }),
            [one] if !one.is_sequence => one,
            _ => return Ok(Made { results: f::Results::Several, extension: None, folder }),
        };
        let urn = one.media_urn.to_string();
        let extension = capdag::orchestrator::extension_for_media(&urn);
        let asked = self.extras.output.as_deref().and_then(named_file).and_then(|name| name_extension(&name).map(str::to_string));
        let Some(asked) = asked else {
            return Err(CliError::failed("what a machine makes was asked for an -o that names no file").ours());
        };
        // A type of several extensions (jpg, jpeg) has each its definition lists.
        let listed = match self.registry.get_media_def(&urn).await {
            Ok(definition) => definition.extensions,
            Err(e) => {
                ctx::nothing_by_that_name(e)?;
                Vec::new()
            }
        };
        let own = listed.iter().chain([&extension]).any(|known| known.eq_ignore_ascii_case(&asked));
        Ok(Made { results: if own { f::Results::Own } else { f::Results::Other }, extension: Some(extension), folder })
    }

    /// The caps a cartridge on this machine provides a run: the bundled
    /// cartridges, the `--dev-bin` binaries, and the cartridges installed for
    /// the user, from this capdag's registry or as dev cartridges. A cap none of
    /// them provides is one a run needs a cartridge download for: a copy from
    /// another registry is one no run uses.
    async fn caps_here(&mut self) -> CliResult<Vec<CapUrn>> {
        let mut here: Vec<CapUrn> = self.dev_caps()?;
        for copy in super::cartridge::copies(self.ctx).await? {
            if super::cartridge::first_to_serve([&copy]).is_some() {
                here.extend(copy.caps().cloned());
            }
        }
        Ok(here)
    }

    /// What running machine `m` needs: each cap of it no bundled cartridge,
    /// `--dev-bin` binary, dev cartridge or installed cartridge provides, and
    /// the registry's cartridges that do: those that are installed and need an
    /// update, where there are any. Without the network
    /// (`--offline`), no registry is asked: a cartridge installed from one
    /// runs as the registry's manifest kept on this machine lists it, which
    /// the run verifies it against before it runs. Who provides a cap is decided as a
    /// run decides it ([`capdag::orchestrator::installed`]): one whose cartridge is
    /// refused is an error here, before anything is asked or runs. A machine made for
    /// a device
    /// this release withholds is refused first: no cartridge makes it run, so
    /// none is asked for.
    async fn find_needs(&mut self, m: usize) -> CliResult<Needs> {
        self.resolve_machine(m).await?;
        let Some(resolved) = self.machine(m).and_then(MachineFacts::resolved) else {
            return Ok(Needs::default());
        };
        if let Some(refused) = resolved.inputs.iter().find_map(|input| input_withheld(&input.name, &input.media_urn)) {
            return Err(refused);
        }
        let caps = resolved.caps.clone();
        let given = [self.dev_caps()?];
        let here = super::cartridge::installed(self.ctx).await?;
        let bundled: Vec<CapUrn> = super::cartridge::bundled(self.ctx)
            .await?
            .iter()
            .flat_map(|cartridge| cartridge.cap_groups.iter().flat_map(|group| group.caps.iter().map(|cap| cap.urn.clone())))
            .collect();
        let registry_url = self.ctx.host.cartridge_registry();
        let stops = |refused: Box<NotUsed>| super::run::not_used(&self.registry, &refused);
        let mut missing_caps = Vec::new();
        for cap in caps {
            let need = Need::Cap(&cap);
            let from_dev = installed::from_dev(&given, &here, need).map_err(stops)?;
            if !matches!(from_dev, FromDev::Nobody) || bundled.iter().any(|provided| provided.is_equivalent(&cap)) {
                continue;
            }
            // Of the registry's, those here that say they provide it: where one is
            // used, the registry is not asked.
            let known = installed::known_of_registry(registry_url.as_deref(), &here, need);
            match installed::from_registry(&known, registry_url.as_deref(), &here, need) {
                Ok((FromRegistry::Installed(_), _)) => {}
                Err(refused) if self.ctx.offline || registry_url.is_none() => return Err(stops(refused)),
                Ok(_) | Err(_) => missing_caps.push(cap),
            }
        }
        if missing_caps.is_empty() {
            return Ok(Needs::default());
        }
        let outdated = super::cartridge::outdated(self.ctx).await?;
        let asks = !self.ctx.offline && registry_url.is_some();
        // With no network, what the registry lists is what is kept of it here.
        let store = match (asks, &registry_url) {
            (true, _) => Some(super::cartridge::manager(self.ctx).await?),
            (false, Some(_)) => self.ctx.host.cartridge_store(true).await.ok(),
            (false, None) => None,
        };
        let listing = match &store {
            Some(store) => asks || !store.ids().await.is_empty(),
            None => false,
        };
        let mut missing = Vec::with_capacity(missing_caps.len());
        for cap in missing_caps {
            let need = Need::Cap(&cap);
            let listed = match &store {
                Some(store) => store.providers_of(&cap.to_string()).await,
                None => Vec::new(),
            };
            if listed.is_empty() {
                let of_registry = match listing {
                    true => Vec::new(),
                    false => installed::unknown_of_registry(registry_url.as_deref(), &here, need),
                };
                if let Some(unknown) = installed::unknown_dev(&here, need).into_iter().chain(of_registry).next() {
                    return Err(stops(Box::new(unknown)));
                }
            }
            let from = match (installed::from_registry(&listed, registry_url.as_deref(), &here, need), &store) {
                // One that did not answer because its files are not what was published:
                // the run fetches it again before it uses it.
                (Err(refused), Some(store)) if asks && refused.is_of_its_start() && !store.is_as_published(&refused.id).await => {
                    FromRegistry::Installed(vec![refused.id])
                }
                (from, _) => from.map_err(stops)?.0,
            };
            let providers = match from {
                // Installed, and its version here does not say that it provides the cap.
                FromRegistry::Installed(ids) | FromRegistry::Outdated(ids) => ids,
                FromRegistry::Nobody => listed,
            };
            missing.push((cap, if asks { providers } else { Vec::new() }));
        }
        Ok(Needs { missing, outdated })
    }

    /// The sources planning plans from: files of one type are one sequence;
    /// `-` holds what `--from` says; a live source gives what the fabric says.
    async fn sources(&mut self, inputs: &[f::Positional]) -> CliResult<(Vec<p::SourceSpec>, String)> {
        let mut groups: Vec<(MediaUrn, usize, bool)> = Vec::new();
        for x in inputs {
            let (media, sequence) = match x {
                f::Positional::Path { p } => {
                    let p = index(p);
                    if !self.known.media.contains_key(&p) {
                        let media = inputs::detect(&self.tables.files[p].path, &self.inspection).await?;
                        self.known.media.insert(p, media);
                    }
                    (self.known.media[&p].clone(), false)
                }
                f::Positional::Stdin => match self.from_media() {
                    Some(media) => (media, false),
                    None => {
                        return Err(CliError::failed("planning from - was reached with no --from")
                            .ours())
                    }
                },
                f::Positional::Live { r } => {
                    let r = index(r);
                    if !self.known.lives.contains_key(&r) {
                        Box::pin(self.find(Want::Live(r), inputs)).await?;
                    }
                    let media = self.live_media(r).cloned().expect("a live source the fabric defines has content");
                    (media, true)
                }
            };
            match groups.iter_mut().find(|(m, _, _)| m.is_equivalent(&media)) {
                Some((_, count, _)) => *count += 1,
                None => groups.push((media, 1, sequence)),
            }
        }
        let what = groups
            .iter()
            .map(|(media, count, _)| Ok(format!("{count} {}", names::media(&self.registry, media)?)))
            .collect::<CliResult<Vec<_>>>()?
            .join(" and ");
        let sources = groups
            .into_iter()
            .map(|(media, count, sequence)| {
                if count > 1 || sequence {
                    p::SourceSpec::sequence(media)
                } else {
                    p::SourceSpec::single(media)
                }
            })
            .collect();
        Ok((sources, what))
    }

    async fn find_plan(&mut self, inputs: &[f::Positional]) -> CliResult<PlanFacts> {
        let (sources, what) = self.sources(inputs).await?;
        let nothing = PlanFacts {
            targets: Vec::new(),
            machines: Vec::new(),
            described: Vec::new(),
            first: 0,
            settled: false,
            cut: false,
            left_out: Vec::new(),
            excluded: Vec::new(),
            what: what.clone(),
            asked: ways::inputs_said(&self.tables, inputs),
            made: self.extras.to.join(" and "),
        };
        let fab = self.fabric_graph().await?;
        if self.extras.to.is_empty() {
            let max_depth = self.planning.depth.unwrap_or(p::PlanRequest::DEFAULT_MAX_DEPTH);
            let discovered = fab.discover_convergent_targets(&sources, max_depth).map_err(|e| match e {
                p::PlanError::SourceNotAFileType { sources } => no_source(&sources),
                e => CliError::failed(format!("what {what} can become could not be worked out")).context(e.to_string()).hint(PLANNER_HINT),
            })?;
            return Ok(PlanFacts { targets: discovered.targets, ..nothing });
        }
        let mut targets = Vec::new();
        for token in &self.extras.to {
            targets.push(media_type(&self.registry, token).await?.expect("the model refuses a --to that is no type"));
        }
        let mut request = self.planning.request(sources, targets)?;
        // One more than is offered is asked for, so that a search that stops
        // at its limit is known from one that found everything. The paths of
        // one source are its ways.
        let mut limit = request.max_candidates;
        request.max_candidates += 1;
        if request.sources.len() == 1 && request.max_paths < limit {
            limit = request.max_paths;
            request.max_paths += 1;
        }
        // No plan connecting the sources to what is asked is the answer that
        // no machine makes it, which the model says; any other failure of the
        // planner is a failure to plan at all.
        let mut outcome = match fab.plan(&request, self.registry.as_ref()) {
            Ok(outcome) => outcome,
            Err(p::PlanError::NoPlan { .. }) => return Ok(nothing),
            Err(p::PlanError::SourceNotAFileType { sources }) => return Err(no_source(&sources)),
            Err(e) => return Err(CliError::failed("no machine could be planned").context(e.to_string()).hint(PLANNER_HINT)),
        };
        let cut = outcome.candidates.len() > limit;
        outcome.candidates.truncate(limit);
        let here = self.caps_here().await?;
        // What a way downloads, and whether it can run here, is the cartridge
        // registry's to say. With none to ask, or one that does not answer, a
        // way that needs a cartridge says it needs a download, and the run
        // says why it cannot be had.
        let store = match self.ctx.host.cartridge_registry() {
            Some(_) if !self.ctx.offline => {
                self.ctx.fetching("the list of cartridges", self.ctx.host.cartridge_store(false)).await.ok()
            }
            _ => None,
        };
        let offered =
            ways::offer(self.ctx, &self.registry, &here, store.as_deref(), &outcome.candidates, &nothing.made, inputs.len()).await?;
        let described = offered.ways;
        let machines = described.iter().map(|way| self.tables.add_machine(MachineEntry::Inline(way.on_one_line()))).collect();
        Ok(PlanFacts {
            machines,
            described,
            first: offered.first,
            settled: offered.settled,
            cut,
            left_out: offered.left_out,
            excluded: outcome.excluded,
            ..nothing
        })
    }

    /// The model's world, as it is known: what is not known yet is recorded
    /// in `round` and answered with a stand-in, and the round's answer is not
    /// used. `stand_in` is what planning's two fields are taken to be while
    /// the line is not planned; `from_source`, whether a plan begins on what
    /// `--from` names, as it is taken to be.
    fn model_world(
        &self,
        inputs: &[f::Positional],
        round: &Arc<Mutex<Round>>,
        stand_in: Option<(f::Choices, f::Choices)>,
        from_source: bool,
    ) -> f::World {
        let plan = self.plan(inputs).cloned();
        let (targets, machines) = match (&plan, stand_in) {
            (Some(plan), _) => (
                if plan.targets.is_empty() { f::Choices::None } else { f::Choices::Many },
                match (plan.machines.is_empty(), plan.settled) {
                    (true, _) => f::Choices::None,
                    (false, true) => f::Choices::One,
                    (false, false) => f::Choices::Many,
                },
            ),
            (None, Some(stand_in)) => stand_in,
            (None, None) => unreachable!("a line not planned is asked with stand-ins"),
        };
        let s = Arc::new(Snapshot {
            machine_count: self.tables.machines.len(),
            files: self.tables.files.iter().map(|file| file.there).collect(),
            files_notation: self
                .tables
                .files
                .iter()
                .map(|file| file.path.to_str().is_some_and(reads_as_notation))
                .collect(),
            clues: self.file_clues.clone(),
            type_cues: self.type_clues.cues(),
            unknown_inputs: self.unknown_inputs.clone(),
            unknown_options: self.unknown_options.clone(),
            live_near: self.live_near.iter().map(|near| !near.is_empty()).collect(),
            machine_near: self.machine_near.iter().map(|near| !near.is_empty()).collect(),
            stdin_piped: self.stdin_piped,
            machines_notation: self
                .tables
                .machines
                .iter()
                .map(|machine| machine_file_name(machine).is_some_and(reads_as_notation))
                .collect(),
            machine_files: self
                .tables
                .machines
                .iter()
                .map(|machine| matches!(machine, MachineEntry::File(path) if path.is_file()))
                .collect(),
            live_defined: self.live_defined.clone(),
            machines: self.known.machines.clone(),
            media: self.known.media.clone(),
            lives: self.known.lives.clone(),
            needs: self.known.needs.clone(),
            results: self.known.results.clone(),
            plan,
            from_media: self.from_media(),
            round: round.clone(),
        });
        let c = s.clone();
        let file_there =
            lungo::LeanClosure::from_fn(move |p: lungo::Nat| c.files.get(index(&p)).copied().unwrap_or(false));
        let c = s.clone();
        let file_is_notation =
            lungo::LeanClosure::from_fn(move |p: lungo::Nat| c.files_notation.get(index(&p)).copied().unwrap_or(false));
        let c = s.clone();
        let file_holds_machine =
            lungo::LeanClosure::from_fn(move |p: lungo::Nat| c.clues.get(index(&p)).is_some_and(|clue| clue.holds_machine));
        let c = s.clone();
        let file_is_capability =
            lungo::LeanClosure::from_fn(move |p: lungo::Nat| c.clues.get(index(&p)).is_some_and(|clue| clue.capability));
        let c = s.clone();
        let file_near =
            lungo::LeanClosure::from_fn(move |p: lungo::Nat| c.clues.get(index(&p)).is_some_and(|clue| !clue.near.is_empty()));
        let c = s.clone();
        let file_is_type =
            lungo::LeanClosure::from_fn(move |p: lungo::Nat| c.clues.get(index(&p)).is_some_and(|clue| clue.media_type));
        let c = s.clone();
        let file_at_home =
            lungo::LeanClosure::from_fn(move |p: lungo::Nat| c.clues.get(index(&p)).is_some_and(|clue| clue.home.is_some()));
        let c = s.clone();
        let file_is_url =
            lungo::LeanClosure::from_fn(move |p: lungo::Nat| c.clues.get(index(&p)).is_some_and(|clue| clue.url));
        let c = s.clone();
        let machine_near =
            lungo::LeanClosure::from_fn(move |m: lungo::Nat| c.machine_near.get(index(&m)).copied().unwrap_or(false));
        let c = s.clone();
        let input_near = lungo::LeanClosure::from_fn(move |m: lungo::Nat, j: lungo::Nat| {
            let Some(resolved) = c.resolved(index(&m)) else { return false };
            let names: Vec<&str> = resolved.inputs.iter().map(|i| i.name.as_str()).collect();
            index(&j)
                .checked_sub(names.len())
                .and_then(|at| c.unknown_inputs.get(at))
                .is_some_and(|name| !typos_of(name, names.iter().copied()).is_empty())
        });
        let c = s.clone();
        let option_near = lungo::LeanClosure::from_fn(move |m: lungo::Nat, j: lungo::Nat| {
            let Some(resolved) = c.resolved(index(&m)) else { return false };
            let names: Vec<String> = (0..resolved.options.len()).map(|k| resolved.flag_name(k)).collect();
            index(&j)
                .checked_sub(names.len())
                .and_then(|at| c.unknown_options.get(at))
                .is_some_and(|name| !typos_of(name, names.iter().map(String::as_str)).is_empty())
        });
        let c = s.clone();
        let live_near =
            lungo::LeanClosure::from_fn(move |r: lungo::Nat| c.live_near.get(index(&r)).copied().unwrap_or(false));
        let c = s.clone();
        let machine_file =
            lungo::LeanClosure::from_fn(move |m: lungo::Nat| c.machine_files.get(index(&m)).copied().unwrap_or(false));
        let c = s.clone();
        let machine_is_notation = lungo::LeanClosure::from_fn(move |m: lungo::Nat| {
            c.machines_notation.get(index(&m)).copied().unwrap_or(false)
        });
        let c = s.clone();
        let live_there =
            lungo::LeanClosure::from_fn(move |r: lungo::Nat| c.live_defined.get(index(&r)).copied().unwrap_or(false));
        let c = s.clone();
        let resolves = lungo::LeanClosure::from_fn(move |m: lungo::Nat| match c.machine(index(&m)) {
            Some(facts) => facts.resolved().is_some(),
            None => true,
        });
        let c = s.clone();
        let inputs_of =
            lungo::LeanClosure::from_fn(move |m: lungo::Nat| nat(c.resolved(index(&m)).map(|r| r.inputs.len()).unwrap_or(0)));
        let c = s.clone();
        let fit = lungo::LeanClosure::from_fn(move |m: lungo::Nat, p: lungo::Nat| {
            list(c.fit(index(&m), index(&p)).into_iter().map(nat))
        });
        let c = s.clone();
        let live_fit = lungo::LeanClosure::from_fn(move |m: lungo::Nat, r: lungo::Nat| {
            list(c.live_fit(index(&m), index(&r)).into_iter().map(nat))
        });
        let c = s.clone();
        let options =
            lungo::LeanClosure::from_fn(move |m: lungo::Nat| nat(c.resolved(index(&m)).map(|r| r.options.len()).unwrap_or(0)));
        let c = s.clone();
        let option_shared = lungo::LeanClosure::from_fn(move |m: lungo::Nat, j: lungo::Nat| {
            let j = index(&j);
            c.resolved(index(&m)).is_some_and(|r| j < r.options.len() && r.shared(j))
        });
        let c = s.clone();
        let option_choices = lungo::LeanClosure::from_fn(move |m: lungo::Nat, j: lungo::Nat| {
            match c.resolved(index(&m)).and_then(|r| r.options.get(index(&j))) {
                Some(OpenOption { allowed: Some(values), .. }) => match values.len() {
                    0 => f::Choices::None,
                    1 => f::Choices::One,
                    _ => f::Choices::Many,
                },
                _ => f::Choices::Free,
            }
        });
        let c = s.clone();
        let needs_cartridge =
            lungo::LeanClosure::from_fn(move |m: lungo::Nat| c.needs(index(&m)).is_some_and(Needs::needs_cartridge));
        let c = s.clone();
        let providers = lungo::LeanClosure::from_fn(move |m: lungo::Nat| {
            c.needs(index(&m)).map(Needs::providers).unwrap_or(f::Choices::One)
        });
        let c = s.clone();
        let results = lungo::LeanClosure::from_fn(move |m: lungo::Nat, given: lungo::List<(lungo::Nat, f::Value)>| {
            c.results(index(&m), &given.0)
        });
        let c = s.clone();
        let planned = lungo::LeanClosure::from_fn(move |k: lungo::Nat| nat(c.planned(index(&k))));
        let c = s.clone();
        let planned_input =
            lungo::LeanClosure::from_fn(move |k: lungo::Nat, x: f::Positional| nat(c.planned_input(index(&k), &x)));
        f::World {
            terminal: self.ctx.term.model(),
            file_there,
            file_is_notation,
            file_holds_machine,
            file_is_capability,
            file_near,
            file_is_type,
            file_at_home,
            file_is_url,
            machine_file,
            machine_is_notation,
            machine_near,
            stdin_piped: s.stdin_piped,
            type_cues: f::list(s.type_cues.clone()),
            input_near,
            option_near,
            live_near,
            live_there,
            types_known: self.types_known,
            from_source,
            output: self.output.clone(),
            results,
            resolves,
            targets,
            machines,
            planned,
            planned_input,
            inputs: inputs_of,
            fit,
            live_fit,
            options,
            option_shared,
            option_choices,
            needs_cartridge,
            providers,
        }
    }
}

/// One round of asking the model: the facts it asked for that are not known,
/// and what went wrong finding what it asked.
#[derive(Default)]
struct Round {
    wants: Vec<Want>,
    faults: Vec<CliError>,
}

/// What is known, as one round of asking the model reads it.
struct Snapshot {
    /// How many machines the tables hold: a place past them names none.
    machine_count: usize,
    files: Vec<bool>,
    /// Whether each file's name, wrapped in brackets, is machine notation.
    files_notation: Vec<bool>,
    /// Whether each machine file's name, wrapped in brackets, is machine
    /// notation.
    machines_notation: Vec<bool>,
    clues: Vec<FileClues>,
    machine_near: Vec<bool>,
    stdin_piped: bool,
    type_cues: Vec<f::TypeCue>,
    unknown_inputs: Vec<String>,
    unknown_options: Vec<String>,
    live_near: Vec<bool>,
    machine_files: Vec<bool>,
    live_defined: Vec<bool>,
    machines: HashMap<usize, Arc<MachineFacts>>,
    media: HashMap<usize, MediaUrn>,
    lives: HashMap<usize, Option<MediaUrn>>,
    needs: HashMap<usize, Needs>,
    results: HashMap<(usize, Vec<(usize, GivenValue)>), Made>,
    plan: Option<Arc<PlanFacts>>,
    from_media: Option<MediaUrn>,
    round: Arc<Mutex<Round>>,
}

/// A place no table holds: what the model is given for a place asked of a
/// world that does not know it yet, so that it names nothing.
const NOWHERE: usize = usize::MAX >> 1;

impl Snapshot {
    fn want(&self, want: Want) {
        self.round.lock().expect("the round is not poisoned").wants.push(want);
    }

    fn fault(&self, fault: CliError) {
        self.round.lock().expect("the round is not poisoned").faults.push(fault);
    }

    fn machine(&self, m: usize) -> Option<&MachineFacts> {
        if m >= self.machine_count {
            return None;
        }
        match self.machines.get(&m) {
            Some(facts) => Some(facts),
            None => {
                self.want(Want::Machine(m));
                None
            }
        }
    }

    fn resolved(&self, m: usize) -> Option<&Resolved> {
        self.machine(m).and_then(MachineFacts::resolved)
    }

    fn needs(&self, m: usize) -> Option<&Needs> {
        if m >= self.machine_count {
            return None;
        }
        match self.needs.get(&m) {
            Some(needs) => Some(needs),
            None => {
                self.want(Want::Needs(m));
                None
            }
        }
    }

    /// What machine `m` makes of the values its inputs are given.
    fn results(&self, m: usize, given: &[(lungo::Nat, f::Value)]) -> f::Results {
        if self.resolved(m).is_none() {
            return f::Results::Own;
        }
        let given: Vec<(usize, GivenValue)> = given
            .iter()
            .map(|(j, value)| {
                let value = match value {
                    f::Value::File { p } => GivenValue::File(index(p)),
                    f::Value::Text | f::Value::Stdin => GivenValue::Untyped,
                    f::Value::Live { .. } => GivenValue::Live,
                };
                (index(j), value)
            })
            .collect();
        let key = (m, given);
        match self.results.get(&key) {
            Some(made) => made.results.clone(),
            None => {
                self.want(Want::Results(key.0, key.1));
                f::Results::Own
            }
        }
    }

    fn media(&self, p: usize) -> Option<&MediaUrn> {
        if p >= self.files.len() || !self.files[p] {
            return None;
        }
        match self.media.get(&p) {
            Some(media) => Some(media),
            None => {
                self.want(Want::Detect(p));
                None
            }
        }
    }

    /// The inputs of machine `m` file `p` fits most closely.
    fn fit(&self, m: usize, p: usize) -> Vec<usize> {
        let resolved = self.resolved(m);
        let media = self.media(p);
        let (Some(resolved), Some(media)) = (resolved, media) else {
            return Vec::new();
        };
        nearest_inputs(media, resolved.inputs.iter().enumerate().map(|(j, input)| (j, &input.media_urn)))
    }

    /// The inputs of machine `m` what live source `r` gives fits: those the
    /// content the fabric pairs with it satisfies.
    fn live_fit(&self, m: usize, r: usize) -> Vec<usize> {
        let Some(resolved) = self.resolved(m) else {
            return Vec::new();
        };
        let content = match self.lives.get(&r) {
            Some(Some(content)) => content,
            Some(None) => return Vec::new(),
            None => {
                self.want(Want::Live(r));
                return Vec::new();
            }
        };
        resolved
            .inputs
            .iter()
            .enumerate()
            .filter(|(_, input)| content.satisfies(&input.media_urn))
            .map(|(j, _)| j)
            .collect()
    }

    /// The `k`th machine planning found, by its number in the tables.
    fn planned(&self, k: usize) -> usize {
        match &self.plan {
            Some(plan) => plan.machines.get(k).copied().unwrap_or(NOWHERE),
            None => {
                self.want(Want::Plan);
                NOWHERE
            }
        }
    }

    /// The input of the `k`th planned machine the line's input `x` is
    /// planned into: the one input of it what `x` is fits most closely. A
    /// planned machine has one for each source it was planned from; one with
    /// none or several is a planner the placement disagrees with, and is
    /// said so.
    fn planned_input(&self, k: usize, x: &f::Positional) -> usize {
        let m = self.planned(k);
        if m == NOWHERE {
            return NOWHERE;
        }
        let Some(resolved) = self.resolved(m) else {
            return NOWHERE;
        };
        let media = match x {
            f::Positional::Path { p } => self.media(index(p)).cloned(),
            f::Positional::Stdin => self.from_media.clone(),
            f::Positional::Live { r } => {
                let r = index(r);
                match self.lives.get(&r) {
                    Some(content) => content.clone(),
                    None => {
                        self.want(Want::Live(r));
                        None
                    }
                }
            }
        };
        let Some(media) = media else {
            return NOWHERE;
        };
        let found = nearest_inputs(&media, resolved.inputs.iter().enumerate().map(|(j, input)| (j, &input.media_urn)));
        match found.as_slice() {
            [j] => *j,
            _ => {
                self.fault(
                    CliError::failed("a planned machine does not take what it was planned from")
                        .context(format!(
                            "{media} fits {} of its inputs ({})",
                            found.len(),
                            resolved.inputs.iter().map(|i| i.name.as_str()).collect::<Vec<_>>().join(", ")
                        ))
                        .ours(),
                );
                NOWHERE
            }
        }
    }
}

// =============================================================================
// Finding what the world answers
// =============================================================================

/// The file name a path given to `-o` ends in, when it reads as a file's: it
/// has an extension, and no separator follows it. `sound.m4a` and
/// `out/sound.m4a` do; `out`, `v1.2/`, `..` and `.cache` do not.
pub fn named_file(path: &Path) -> Option<String> {
    let last = path.to_str()?.rsplit(std::path::is_separator).next()?;
    name_extension(last).map(|_| last.to_string())
}

/// The extension of a file name, when it has one.
fn name_extension(name: &str) -> Option<&str> {
    Path::new(name).extension()?.to_str().filter(|extension| !extension.is_empty())
}

/// The directory `-o` gives and, where it is the name of the file the one
/// result is written as, that name. The directory is as given: none for a
/// name alone.
pub fn output_place(output: Option<&Path>, points: &f::OutputDir) -> (Option<PathBuf>, Option<String>) {
    match (output, points) {
        (Some(path), f::OutputDir::Named) => {
            let file = named_file(path).expect("-o points at a name only when it has one");
            let dir = path.parent().filter(|parent| !parent.as_os_str().is_empty()).map(Path::to_path_buf);
            (dir, Some(file))
        }
        (output, _) => (output.map(Path::to_path_buf), None),
    }
}

/// Where `-o` points: a directory a file can be written in, or a path where
/// one can be made (nothing is made until results are written); a file; the
/// name of a file to write, where nothing is; or none of them.
pub fn output_dir(dir: &Path) -> f::OutputDir {
    if dir.exists() {
        if !dir.is_dir() {
            return f::OutputDir::IsFile;
        }
        return if writable(dir) { f::OutputDir::Ok } else { f::OutputDir::Unwritable };
    }
    // The nearest directory that is there must be one a directory can be
    // made in.
    let mut at = dir.parent();
    while let Some(parent) = at {
        let parent = if parent.as_os_str().is_empty() { Path::new(".") } else { parent };
        if parent.exists() {
            return if !parent.is_dir() || !writable(parent) {
                f::OutputDir::Unwritable
            } else if named_file(dir).is_some() {
                f::OutputDir::Named
            } else {
                f::OutputDir::Ok
            };
        }
        at = parent.parent();
    }
    f::OutputDir::Unwritable
}

fn writable(dir: &Path) -> bool {
    tempfile::Builder::new().prefix(".capdag-check").tempfile_in(dir).is_ok()
}

/// The notation with each step named `name` written `meant`: the name between
/// two arrows, with the step's policy or without. An input, an output or an
/// option of the same name is left as it is.
fn step_named(notation: &str, name: &str, meant: &str) -> String {
    let of_a_name = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    let mut written = String::with_capacity(notation.len());
    let mut rest = 0;
    for (at, _) in notation.match_indices(name) {
        let (before, after) = (&notation[..at], &notation[at + name.len()..]);
        let whole = !before.ends_with(of_a_name) && !after.starts_with(of_a_name);
        let after = after.trim_start();
        let step = before.trim_end().ends_with("->") && (after.starts_with('-') || after.starts_with('{'));
        if whole && step {
            written.push_str(&notation[rest..at]);
            written.push_str(meant);
            rest = at + name.len();
        }
    }
    written.push_str(&notation[rest..]);
    written
}

/// The hint of a step whose name is no capability's: every capability it is a
/// typo of, or, being no typo, those that do what it says, with the line that runs the machine written so — for a machine
/// kept in a file, with the file to write it in. A machine that does not
/// resolve with the name put right has something else wrong with it too, and
/// no line is offered: written so, it says what. `None` when the fabric has
/// nothing of the kind.
async fn step_meant(
    ctx: &Ctx,
    registry: &Arc<FabricRegistry>,
    entry: &MachineEntry,
    path: Option<&Path>,
    declared: &str,
    notation: &str,
    name: &str,
) -> CliResult<Option<String>> {
    let aliases = registry.cached_cap_aliases().map_err(ctx::registry_failure)?;
    let near = typos_of(name, aliases.iter().map(|(alias, _)| alias.as_str()));
    let typo = !near.is_empty();
    let (near, more) = if typo {
        (near, 0)
    } else {
        let (caps, more) = super::search::capabilities_meant(ctx, registry, name).await?;
        (caps.iter().map(|cap| names::cap(registry, cap)).collect::<CliResult<Vec<_>>>()?, more)
    };
    if near.is_empty() {
        return Ok(None);
    }
    let mut fixes = Vec::new();
    for meant in &near {
        fixes.push(match entry {
            MachineEntry::File(file) => format!("did you mean {meant}? Write it in {}", file.display()),
            MachineEntry::Inline(written) => {
                let fixed = step_named(notation, name, meant);
                match super::explain::resolve_notation(registry, path, declared, &fixed).await {
                    Ok(_) => format!(
                        "did you mean {meant}: {}",
                        super::Retyped::of(&ctx.argv).replacing(written, &fixed).line()
                    ),
                    Err(_) => format!("did you mean {meant}?"),
                }
            }
        });
    }
    if more > 0 {
        fixes.push(format!("{more} more: {}", super::offer(ctx, &["caps", name])));
    }
    Ok(Some(fixes.join("; or ")))
}

/// Resolve a machine against the fabric: what it takes, gives and leaves to
/// the run, or why it does not resolve. A step whose name the fabric does not
/// define may be a dev cartridge's, run before it is published, when none of
/// its aliases means another cap upstream.
pub async fn resolve_entry(ctx: &Ctx, registry: &Arc<FabricRegistry>, entry: &MachineEntry) -> CliResult<MachineFacts> {
    let (notation, path) = match entry {
        MachineEntry::File(path) => {
            if !path.is_file() {
                return Ok(MachineFacts::Unresolved(
                    CliError::usage(format!("the machine file '{}' is not there", path.display()))
                        .hint(super::explain::NO_SUCH_MACHINE_HINT),
                ));
            }
            let notation = std::fs::read_to_string(path)
                .map_err(|e| unreadable(format!("the machine file '{}' could not be read", path.display()), path, &e))?;
            (notation, Some(path.as_path()))
        }
        MachineEntry::Inline(notation) => (notation.clone(), None),
    };
    // A name the fabric does not define may be a dev cartridge's cap. It is
    // declared ahead of the machine by its full URN, under that name
    // (`[shout-words cap:…]`), so the machine names it as it would a cap of
    // the fabric; the cap's definition is added to the registry's cache, where
    // the planner reads it.
    let mut declared = String::new();
    let mut found: HashSet<String> = HashSet::new();
    let resolution = loop {
        match super::explain::resolve_notation(registry, path, &declared, &notation).await {
            Ok(resolution) => break resolution,
            Err(super::explain::Unresolved::UndefinedAlias { alias, error, misplaced }) => {
                if !found.insert(alias.clone()) {
                    return Err(CliError::failed(format!(
                        "the dev cartridge's cap '{alias}' was declared, and the machine still does not name it"
                    ))
                    .ours());
                }
                let here = super::cartridge::installed(ctx).await?;
                match installed::dev_cap_named(&here, &alias) {
                    Some((cap, dir)) => {
                        capdag::dev::check_no_fabric_conflict(registry, cap)
                            .await
                            .map_err(|e| super::dev::dev_failure(format!("the dev cartridge's '{alias}' cannot be used"), e))?;
                        super::dev::check_dev_media_published(registry, [cap])?;
                        if ctx.term.verbosity >= 0 && !ctx.term.json {
                            eprintln!("'{alias}' is not in the fabric: running the dev cartridge at {}", dir.display());
                        }
                        declared.push_str(&format!("[{alias} {}]\n", cap.urn));
                        registry.add_caps_to_cache(vec![cap.clone()]).map_err(|e| {
                            CliError::failed(format!("the dev cartridge's cap '{alias}' cannot be added to the registry"))
                                .context(e.to_string())
                                .ours()
                        })?;
                    }
                    None => {
                        let hint = step_meant(ctx, registry, entry, path, &declared, &notation, &alias).await?;
                        let refused = installed::refused_dev(&here, &alias);
                        let error = match (&hint, refused.first()) {
                            (Some(hint), _) => error.hint(hint.clone()),
                            (None, Some(first)) => error.hint(first.hint.clone()),
                            (None, None) => misplaced.unwrap_or(error).context(super::propose()).hint(super::every_capability(ctx)),
                        };
                        // A dev cartridge that is not used may be the one that is meant.
                        let error = refused.iter().fold(error, |error, one| {
                            error.with_context(format!("the installed {} {} may have it, and is not used. {}", one.id, one.version, one.why_on_one_line()))
                        });
                        return Ok(MachineFacts::Unresolved(error));
                    }
                }
            }
            Err(super::explain::Unresolved::Other(error)) => return Ok(MachineFacts::Unresolved(error)),
            Err(super::explain::Unresolved::Unreadable(mistake)) => {
                return Ok(MachineFacts::Unresolved(super::explain::mistaken(ctx, entry, &notation, &mistake)));
            }
        }
    };
    let shown = entry.shown();
    let unrunnable = |e: capdag::orchestrator::ParseOrchestrationError| {
        super::explain::unrunnable(registry, &shown, e)
    };
    let inputs = resolution.inputs().map_err(unrunnable)?;
    let outputs = resolution.outputs().map_err(unrunnable)?;
    let caps: Vec<CapUrn> = resolution
        .machine()
        .strands()
        .iter()
        .flat_map(|strand| strand.edges().iter().map(|edge| edge.cap_urn.clone()))
        .collect();
    let mut options = Vec::new();
    for strand in 0..resolution.strand_count() {
        let plan = match resolution.plan(strand, &RunInputs::declared()).await {
            Ok(plan) => plan,
            Err(e) => return Ok(MachineFacts::Unresolved(unrunnable(e))),
        };
        options.extend(open_options(registry, &plan).await?);
    }
    Ok(MachineFacts::Resolves(Resolved { resolution, inputs, outputs, options, caps }))
}

/// The step options a strand's plan leaves to the run that it must be given:
/// required, with no constant in the machine and no default.
async fn open_options(registry: &Arc<FabricRegistry>, plan: &StrandPlan) -> CliResult<Vec<OpenOption>> {
    let requirements = p::MachinePlanBuilder::new(registry.clone())
        .analyze_plan_arguments(&plan.plan)
        .await
        .map_err(|e| CliError::failed("the machine's steps could not be read").context(e.to_string()).hint(PLANNER_HINT))?;
    let mut sinks: HashMap<String, usize> = HashMap::new();
    let mut options = Vec::new();
    for step in &requirements.steps {
        let node = plan
            .plan
            .nodes
            .iter()
            .find(|(_, node)| matches!(&node.node_type, p::ExecutionNodeType::Cap { token_id, .. } if token_id == &step.token_id))
            .map(|(id, _)| id.clone())
            .ok_or_else(|| CliError::failed(format!("the machine's plan has no step {}", step.token_id.as_str())).ours())?;
        let open: Vec<&p::ArgumentInfo> = step
            .slots
            .iter()
            .filter(|slot| slot.is_required && slot.resolution == p::ArgumentResolution::RequiresUserInput)
            .collect();
        if open.is_empty() {
            continue;
        }
        // A step is named by the node its main output goes to; a step that
        // gives nothing has no such name, and is named by its cap, numbered
        // among the steps of that cap that give nothing.
        let step_name = match plan.node_names.get(&node) {
            Some(name) => name.clone(),
            None => {
                let alias = names::cap_urn(registry, &step.cap_urn)?;
                let n = sinks.entry(alias.clone()).or_default();
                *n += 1;
                format!("{alias}#{n}")
            }
        };
        for slot in open {
            let allowed = allowed_values(&slot.validations);
            options.push(OpenOption {
                step: step_name.clone(),
                name: slot.name.clone(),
                cap: names::cap_urn(registry, &step.cap_urn)?,
                description: slot.description.clone(),
                media_urn: slot.media_urn.clone(),
                allowed,
                strand: plan.strand,
                token: step.token_id.as_str().to_string(),
            });
        }
    }
    Ok(options)
}

/// The values an option may be given, when its type lists them: a value is
/// the option's when some shape of its type takes it, so the values are those
/// every shape's definition allows, together, and none are listed when a shape
/// allows a value its rules do not list (no rules, or rules other than a list).
fn allowed_values(validations: &[p::ShapeValidation]) -> Option<Vec<String>> {
    if validations.is_empty() {
        return None;
    }
    let mut allowed = Vec::new();
    for shape in validations {
        let values = shape
            .validation
            .as_ref()
            .and_then(|validation| validation.get("allowed_values"))
            .and_then(serde_json::Value::as_array)?;
        for value in values {
            let value = value.as_str().map(str::to_string).unwrap_or_else(|| value.to_string());
            if !allowed.contains(&value) {
                allowed.push(value);
            }
        }
    }
    Some(allowed)
}

#[cfg(test)]
mod tests {
    use super::{f, file_kind, from_no_source, from_type, media_type, output_dir, output_place, FromType};
    use crate::scenario::world::Scenarios;
    use std::path::{Path, PathBuf};
    use capdag::{FabricRegistry, MediaUrn, StoredMediaDef};

    fn file_type(registry: &FabricRegistry, urn: &str, extensions: &[&str]) {
        registry
            .insert_cached_media_def_for_test(StoredMediaDef {
                dims: Vec::new(),
                version: 0,
                urn: urn.to_string(),
                media_type: "application/octet-stream".to_string(),
                title: urn.to_string(),
                profile_uri: None,
                schema: None,
                description: None,
                documentation: None,
                validation: None,
                metadata: None,
                extensions: extensions.iter().map(|e| e.to_string()).collect(),
            })
            .expect("the registry holds the file type");
    }

    fn urn(text: &str) -> MediaUrn {
        MediaUrn::from_string(text).unwrap()
    }

    // TEST24863: where -o points. A name with an extension, where nothing is, is
    // a file to write, in its folder; a slash at its end, a folder that is
    // there, or a name with no extension is a folder.
    #[test]
    fn test24863_a_name_with_an_extension_is_a_file_to_write() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("kept.d")).unwrap();
        std::fs::write(dir.path().join("there.json"), b"{}").unwrap();
        let points = |name: &str| {
            let path = PathBuf::from(format!("{}/{name}", dir.path().display()));
            let points = output_dir(&path);
            let place = output_place(Some(&path), &points);
            (points, place, path)
        };
        for (name, folder, file) in [("sound.m4a", "", "sound.m4a"), ("new/deep/sound.m4a", "new/deep", "sound.m4a")] {
            let (is, place, _) = points(name);
            assert_eq!(is, f::OutputDir::Named, "{name}");
            assert_eq!(place, (Some(dir.path().join(folder)), Some(file.to_string())), "{name}");
        }
        for name in ["out", "v1.2/", "sound.m4a/", "kept.d", "kept.d/", ".cache"] {
            let (is, place, path) = points(name);
            assert_eq!(is, f::OutputDir::Ok, "{name}");
            assert_eq!(place, (Some(path), None), "{name}");
        }
        assert_eq!(points("there.json").0, f::OutputDir::IsFile);
        assert_eq!(
            output_place(Some(Path::new("sound.m4a")), &f::OutputDir::Named),
            (None, Some("sound.m4a".to_string())),
            "a name alone gives no folder, so its path is printed as given"
        );
    }

    // TEST23438: `--from <extension>` is what a file known only by that
    // extension is: the join of the file types that list it. A YAML file is
    // YAML of any shape, every shape of which is a file type, so a plan
    // begins on it; a .ts file is TypeScript or a transport stream, whose
    // join has shapes no file type is, so it names no source, and is said by
    // its kinds. `--to`, `--in` and `--out` keep `media:ext=<extension>`.
    #[tokio::test]
    async fn test23438_from_an_extension_is_the_join_of_its_kinds() {
        let registry = FabricRegistry::new_for_test();
        let yaml = [
            "media:enc=utf8;ext=yaml;fmt=yaml",
            "media:enc=utf8;ext=yaml;fmt=yaml;list",
            "media:enc=utf8;ext=yaml;fmt=yaml;list;record",
            "media:enc=utf8;ext=yaml;fmt=yaml;record",
        ];
        for kind in yaml {
            file_type(&registry, kind, &["yaml", "yml"]);
        }
        file_type(&registry, "media:code;enc=utf8;ext=typescript;typescript", &["ts"]);
        file_type(&registry, "media:ext=ts;video", &["ts"]);

        let yml = from_type(&registry, "yml").await.unwrap().expect("yml is an extension of the fabric");
        let FromType::File(join) = &yml else { panic!("a YAML file by its name is a source: {yml:?}") };
        assert!(join.is_equivalent(&urn("media:enc=utf8;ext=yaml;fmt=yaml;?list;?record")), "{join}");
        let bookends: Vec<MediaUrn> = yaml.iter().map(|kind| urn(kind)).collect();
        assert!(join.ends_on(&bookends).is_some(), "every shape of a YAML file is a file type");

        let ts = from_type(&registry, "ts").await.unwrap().expect("ts is an extension of the fabric");
        let FromType::NoSource { join, kinds } = &ts else { panic!("a .ts file by its name is no source: {ts:?}") };
        assert_eq!(kinds, &vec![urn("media:code;enc=utf8;ext=typescript;typescript"), urn("media:ext=ts;video")]);
        assert!(join.ends_on(kinds).is_none(), "not knowing which a .ts file is, is no file type");
        let to = media_type(&registry, "yml").await.unwrap().expect("yml names a type");
        assert!(to.is_equivalent(&urn("media:ext=yml")), "--to searches by the extension, read open: {to}");
        assert!(from_type(&registry, "nosuch").await.unwrap().is_none());
    }

    /// The fabric the scenarios are played on, as it was published.
    fn published() -> std::sync::Arc<FabricRegistry> {
        Scenarios::bundled().fabric("capdag.json").expect("the snapshot is read").registry().expect("a registry holds it")
    }

    // TEST20305: `--from` says what `-` holds, so a word is read there as a
    // file wherever it names one, over the published fabric: an extension
    // that is also an alias of content is the join of the file types that list
    // it; an alias of a file type is that type, whatever else its extension
    // may be; and an alias of content is the file type that holds it, where one
    // does. `--to` reads the alias first, and a URN is the type it is.
    #[tokio::test]
    async fn test20305_from_a_word_is_a_file_where_the_word_names_one() {
        let registry = published();
        for (word, file, to) in [
            ("json", "media:enc=utf8;ext=json;fmt=json;?list;?record", "media:enc=utf8;fmt=json"),
            ("yaml", "media:enc=utf8;ext=yaml;fmt=yaml;?list;?record", "media:enc=utf8;fmt=yaml"),
            ("csv", "media:enc=utf8;ext=csv;fmt=csv;list;record", "media:enc=utf8;fmt=csv;list;record"),
            ("json-records", "media:enc=utf8;ext=json;fmt=json;list;record", "media:enc=utf8;fmt=json;list;record"),
            ("json-list", "media:enc=utf8;ext=json;fmt=json;list", "media:enc=utf8;fmt=json;list"),
            ("json-obj", "media:enc=utf8;ext=json;fmt=json;record", "media:enc=utf8;fmt=json;record"),
            ("txt", "media:enc=utf8;ext=txt;text=prose", "media:enc=utf8;ext=txt;text=prose"),
        ] {
            let read = from_type(&registry, word).await.unwrap().unwrap_or_else(|| panic!("{word} names a type"));
            assert!(matches!(&read, FromType::File(is) if is.is_equivalent(&urn(file))), "--from {word}: {read:?}");
            let read = media_type(&registry, word).await.unwrap().expect("--to names it too");
            assert!(read.is_equivalent(&urn(to)), "--to {word}: {read}");
        }
        for (word, content) in [
            ("prose", "media:enc=utf8;text=prose"),
            ("text", "media:enc=utf8"),
            ("record", "media:record"),
            ("media:enc=utf8;fmt=json", "media:enc=utf8;fmt=json"),
        ] {
            let read = from_type(&registry, word).await.unwrap().expect("it names a type");
            assert!(matches!(&read, FromType::Type(is) if is.is_equivalent(&urn(content))), "--from {word}: {read:?}");
        }
    }

    // TEST20306: what `--from` refuses is said by titles and words, never by a
    // URN: the kinds of file an extension does not tell apart, and the files
    // that hold content; and each word told of is one `--from` reads as a file
    // of that kind.
    #[tokio::test]
    async fn test20306_a_refused_from_names_the_files_and_their_words() {
        let registry = published();
        let refused = |word: &'static str| {
            let registry = registry.clone();
            async move {
                let from = from_type(&registry, word).await.unwrap().expect("it names a type");
                from_no_source(&registry, word, &from).await.unwrap()
            }
        };
        let ts = refused("ts").await;
        assert_eq!(ts.problem, "--from ts names more than one kind of file: TypeScript Source (mts) or MPEG Transport Stream");
        assert_eq!((ts.word.as_deref(), ts.several), (Some("mts"), true));

        let prose = refused("prose").await;
        assert_eq!(prose.problem, "--from prose is Prose, which is neither a file type nor a live source's content");
        let holding = prose.holding.expect("files hold prose");
        assert!(holding.contains("Prose Text File (txt)") && holding.contains("Markdown File (md)"), "{holding}");
        assert!(!holding.contains("media:"), "{holding}");

        let models = refused("model-list").await;
        assert_eq!((models.holding, models.word), (None, None), "no file holds a model list");

        for (kind, word) in [
            ("media:enc=utf8;ext=json;fmt=json", Some("json")),
            ("media:enc=utf8;ext=json;fmt=json;list", Some("json-list")),
            ("media:enc=utf8;ext=json;fmt=json;list;record", Some("json-records")),
            ("media:ext=ts;video", None),
        ] {
            assert_eq!(file_kind(&registry, &urn(kind)).await.unwrap().word.as_deref(), word, "{kind}");
        }
    }
}
