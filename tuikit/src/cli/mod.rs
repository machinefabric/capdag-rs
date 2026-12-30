//! The `capdag` command.
//!
//! Verbs for the daily loop — find a capability, run a machine, see what
//! files can become — and nouns for what is managed — cartridges, models, the
//! fabric cache, cartridge development — as cargo and gh arrange theirs. What
//! every line comes to is the model's decision ([`formal`]): the argument
//! definitions here name exactly the commands and flags its table names, and
//! a test holds them to it. Every command has help with an example
//! (`capdag help <command>`, `-h` short, `--help` long), takes the same global
//! flags, prints what a person reads on stderr and what a program reads on
//! stdout, and fails with what is wrong and what to type next ([`error`]).

pub mod ask;
pub mod caps;
pub mod cartridge;
pub mod ctx;
pub mod dev;
pub mod dry_run;
pub mod error;
pub mod explain;
pub mod failure;
pub mod formal;
pub mod graph;
pub mod host;
pub mod info;
pub mod inline;
pub mod inputs;
pub mod inspect;
pub mod line;
pub mod log;
pub mod live;
pub mod model;
pub mod names;
pub mod run;
pub mod say;
pub mod search;
pub mod setting;
pub mod term;
mod unread;
pub mod watch;
pub mod ways;

use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};

use capdag::fabric::registry::FabricRegistryError;

use self::ctx::Ctx;
use self::error::{CliError, CliResult, Exit};
use self::formal as f;
use self::host::Host;
use self::term::{ColorChoice, Term};

/// Run machines of capabilities on files, find capabilities, and see what files can become.
#[derive(Debug, Parser)]
#[command(
    name = "capdag",
    version = ctx::VERSION,
    disable_help_subcommand = true,
    // A bare `capdag` shows the overview, as git does, and exits 2.
    arg_required_else_help = true,
    propagate_version = true,
    max_term_width = 100,
    after_help = "Start here:\n  \
        capdag caps pdf                                        find capabilities that take or give PDF\n  \
        capdag run report.pdf --dry-run                        what report.pdf can become\n  \
        capdag run report.pdf --to txt                         make text of it, choosing a machine\n  \
        capdag run '[doc -> disbind-pdf -> pages]' report.pdf  run a machine of one step\n  \
        capdag run pages.machine report.pdf                    run a machine saved in a file\n\n\
        `capdag help <command>` shows a command's help with examples."
)]
pub struct Cli {
    #[command(flatten)]
    pub global: Global,
    #[command(subcommand)]
    pub command: Command,
}

/// Flags every command takes.
#[derive(Debug, clap::Args)]
pub struct Global {
    /// Resolve caps, media and aliases against this fabric instead of the built-in one
    /// (env: CDG_FABRIC_REGISTRY_URL)
    #[arg(long, global = true, value_name = "URL", action = clap::ArgAction::Append)]
    pub fabric: Vec<String>,
    /// Use the network for nothing: what is not cached or bundled is an error that names it
    #[arg(long, global = true)]
    pub offline: bool,
    /// Print JSON Lines on stdout — one record per line — instead of text for a person
    #[arg(long, global = true)]
    pub json: bool,
    /// Never ask: what a line leaves open is an error naming the choices and the flag that gives each
    #[arg(long, global = true)]
    pub no_input: bool,
    /// When to colour the output
    #[arg(long, global = true, value_enum, default_value_t = ColorChoice::Auto, value_name = "WHEN")]
    pub color: ColorChoice,
    /// Say more: -v adds info logs and URNs, -vv debug logs
    #[arg(short, long, global = true, action = clap::ArgAction::Count)]
    pub verbose: u8,
    /// Say only what failed: errors, no cartridge logs
    #[arg(short, long, global = true, conflicts_with = "verbose")]
    pub quiet: bool,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// List and search capabilities
    #[command(
        visible_alias = "search",
        after_help = "Examples:\n  \
            capdag caps                       every capability\n  \
            capdag caps pdf                   capabilities that do something with pdf\n  \
            capdag caps pdf to text           capabilities that make text of pdf\n  \
            capdag caps --in pdf --out png    capabilities that make PNG of PDF\n  \
            capdag caps --pick pdf            choose one; the machine of its one step is printed\n  \
            capdag run \"$(capdag caps --pick pdf)\" report.pdf"
    )]
    Caps(caps::Args),
    /// Show a capability or a media type: what it takes, gives and needs
    #[command(after_help = "Examples:\n  \
        capdag info disbind-pdf           a capability: input, options, output, cartridge, example\n  \
        capdag info pdf                   a media type: its URN, extensions, the caps that take it\n  \
        capdag info disbind-pdf --json    the capability's definition, as the fabric publishes it")]
    Info(info::Args),
    /// Run a machine on inputs: one written inline or in a file, or one planned to --to
    #[command(after_help = "Examples:\n  \
        # a machine of one step\n  \
        capdag run '[doc -> disbind-pdf -> pages]' report.pdf -o pages\n  \
        # a step's option, written in the machine\n  \
        capdag run '[(doc, index-range=\"1-5\") -> disbind-pdf -> pages]' report.pdf\n  \
        # a machine saved in a file, and an input given by its name in it\n  \
        capdag run pages.machine report.pdf\n  \
        capdag run pages.machine --input pdf=@report.pdf\n  \
        # stdin as an input\n  \
        cat notes.txt | capdag run summary.machine -\n  \
        # convert it: plan a machine that makes text of it, and run it\n  \
        capdag run report.pdf --to txt\n  \
        # what it can become, and the machine that makes text of it, running nothing\n  \
        capdag run report.pdf --dry-run\n  \
        capdag run report.pdf --to txt --dry-run\n  \
        # keep the machine chosen in a file\n  \
        capdag run report.pdf --to txt --dry-run > pages.machine\n  \
        # a machine's inputs, steps and the options it leaves to the run\n  \
        capdag run pages.machine --explain\n\n\
        What a line leaves open is asked at a terminal, and named with the flag that gives it\n\
        in a script. A run that settled anything prints the line to run it again, asking nothing.\n\n\
        A single result goes to stdout; several results are written as files in the\n\
        working directory, whose paths are listed on stdout. With -o <dir>, every result,\n\
        a single one too, is written as a file in <dir>. With -o sound.m4a, where nothing of\n\
        that name is, the one result is that file; a slash at the end (-o v1.2/) makes any\n\
        name a folder. The items a step gives for one\n\
        input are a folder of numbered files (report/01.txt ...); inputs a result\n\
        is made of are joined with + (letter+invoice.report.md). Paths are listed as -o\n\
        was given. Progress, logs and errors go to stderr.\n\n\
        Ctrl-C stops the run: nothing new starts, what started finishes and is written.\n\
        Ctrl-C again aborts it.\n\n\
        --dry-run decides what the run would, asking what it would ask, and runs and installs\n\
        nothing: the machine it would run goes to stdout, and the line that runs it to stderr.\n\
        Where nobody can be asked it says what is still open and exits 0; asked for a machine\n\
        (--to) that several ways make, it prints none and exits 2.\n\n\
        `capdag info <cap>` shows a capability's own options.")]
    Run(run::Args),
    /// Draw a machine: as text, Mermaid or Graphviz
    #[command(after_help = "Examples:\n  \
        capdag graph pages.machine                    as text, in the terminal\n  \
        capdag graph pages.machine --format mermaid   for a Markdown page\n  \
        capdag graph pages.machine --format dot | dot -Tsvg > pages.svg")]
    Graph(graph::GraphArgs),
    /// Look at a machine in the terminal: its graph, steps and arguments
    #[command(after_help = "Examples:\n  \
        capdag view pages.machine\n  \
        capdag view pages.machine report.pdf      run it from the view\n\n\
        Needs a terminal; without one it prints the machine as `capdag graph` does.")]
    View(graph::ViewArgs),
    /// Edit a machine file in the terminal, checking every change against the fabric
    #[command(after_help = "Examples:\n  \
        capdag edit pages.machine\n\n\
        Needs a terminal. Without one, edit the file in any editor, then: capdag run pages.machine --explain")]
    Edit(graph::EditArgs),
    /// The cartridges that provide capabilities: list, install, remove
    #[command(subcommand)]
    Cartridge(cartridge::Command),
    /// The models capabilities run: list, search, download, remove
    #[command(subcommand)]
    Model(model::Command),
    /// The local copy of the fabric: refresh or clear it
    #[command(subcommand)]
    Cache(CacheCommand),
    /// Values set once, given to every step that takes them: list, set, unset
    #[command(subcommand)]
    Setting(setting::Command),
    /// Develop cartridges: start a project, install it for local runs
    #[command(subcommand)]
    Dev(dev::Command),
    /// This capdag itself
    #[command(name = "self", subcommand)]
    SelfCmd(SelfCommand),
    /// Show help for a command
    #[command(after_help = "Examples:\n  capdag help run\n  capdag help cartridge install")]
    Help {
        /// The command, and its subcommand
        command: Vec<String>,
    },
    /// Anything else: answered with what it most likely meant.
    #[command(external_subcommand)]
    Unknown(Vec<String>),
}

#[derive(Debug, Subcommand)]
pub enum CacheCommand {
    /// Fetch the fabric's manifest and everything it pins afresh
    #[command(after_help = "Examples:\n  capdag cache refresh")]
    Refresh,
    /// Remove the local copy; the next command fetches what it needs
    #[command(after_help = "Examples:\n  capdag cache clear")]
    Clear,
}

#[derive(Debug, Subcommand)]
pub enum SelfCommand {
    /// Replace this capdag with its channel's latest release
    #[command(after_help = "Examples:\n  capdag self update")]
    Update,
}

/// Run the command line this process was given on `host`, and return the
/// process's exit status.
pub async fn run(host: std::sync::Arc<dyn Host>) -> i32 {
    run_command_line(std::env::args().collect(), host).await
}

/// Run `argv` as the command line on `host`, and return the process's exit
/// status.
pub async fn run_command_line(argv: Vec<String>, host: std::sync::Arc<dyn Host>) -> i32 {
    let parsed = Cli::command()
        .try_get_matches_from(&argv)
        .and_then(|matches| Cli::from_arg_matches(&matches));
    let cli = match parsed {
        Ok(cli) => cli,
        Err(error) => return parse_outcome(&argv, error),
    };
    let reads_stdin = match &cli.command {
        Command::Run(args) => args.reads_stdin(),
        _ => false,
    };
    let term = Term::decide(
        cli.global.json || asks_for_json(&argv),
        cli.global.no_input,
        cli.global.color,
        cli.global.verbose,
        cli.global.quiet,
        reads_stdin,
    );
    let style = term.style;
    let json = term.json;
    if let Err(error) = log::install(&term) {
        if json {
            term::emit_record(&error.record());
        }
        eprint!("{}", error.render(&style));
        return error.exit.code();
    }
    // Until its runs start and take Ctrl-C themselves.
    let preparing = match cli.command {
        Command::Run(_) => Some(run::Preparing::until_the_runs(json)),
        _ => None,
    };
    let outcome = match ctx::bind_fabric(host.as_ref(), cli.global.fabric.first().map(String::as_str)) {
        Ok(()) => {
            let mut ctx = Ctx::new(term, cli.global.offline, host, cli.global.fabric.clone(), argv.clone());
            ctx.preparing = preparing;
            ctx.answers = answers(&cli.command);
            let outcome = dispatch(&ctx, cli.command).await;
            cartridge::say_went_without(&ctx, outcome.as_ref().err());
            outcome
        }
        Err(error) => Err(error),
    };
    match outcome {
        Ok(exit) => exit.code(),
        Err(error) => {
            if json {
                term::emit_record(&error.record());
            }
            eprint!("{}", error.render(&style));
            error.exit.code()
        }
    }
}

/// Whether a command answers a question, and does nothing: a script reads what
/// it prints under `--json` as the answer, from its first line on.
fn answers(command: &Command) -> bool {
    match command {
        Command::Caps(_) | Command::Info(_) | Command::Graph(_) | Command::View(_) | Command::Help { .. } | Command::Unknown(_) => true,
        Command::Run(args) => args.dry_run || args.explain,
        Command::Cartridge(command) => matches!(command, cartridge::Command::List),
        Command::Model(command) => matches!(command, model::Command::List | model::Command::Search { .. }),
        Command::Setting(command) => matches!(command, setting::Command::List),
        Command::Edit(_) | Command::Cache(_) | Command::Dev(_) | Command::SelfCmd(_) => false,
    }
}

/// A line the argument parser did not hand over as a command: help or the
/// version asked for, no command named, or a line it could not read. clap
/// says what, and the model what it comes to. A line it could not read that
/// is said as every refusal is ([`unread`]), and where it asks for `--json` is
/// also the `error` record, on stdout; help and the version are text.
fn parse_outcome(argv: &[String], error: clap::Error) -> i32 {
    let invocation = invocation_of(argv, error.kind());
    let unreadable = matches!(invocation, f::Invocation::Unreadable);
    let verdict = f::cli(ctx_free_world(), invocation);
    let code = f::exit_of(&verdict).expect("help, the version and a line not read each end the command");
    if !unreadable {
        let _ = error.print();
        return code;
    }
    let style = Term::decide(false, true, ColorChoice::Auto, 0, false, false).style;
    let refused = say::with_exit(unread::answer(argv, &error), &verdict);
    if asks_for_json(argv) {
        term::emit_record(&refused.record());
    }
    eprint!("{}", refused.render(&style));
    code
}

/// Whether a line gives `--json`: the word `--json` anywhere before `--`.
/// No option of the command takes a value that starts with `-`, so wherever
/// the parser reads that word it reads the flag; this reads it also where the
/// parser does not: after a word it could not read, where it stops, and among
/// the words after a first word that is no command, which it hands over
/// unread. After `--` every word is an input.
fn asks_for_json(argv: &[String]) -> bool {
    argv.iter().skip(1).take_while(|word| *word != "--").any(|word| word == "--json")
}

/// What a line the parser did not hand over is, as the model knows it.
fn invocation_of(argv: &[String], kind: clap::error::ErrorKind) -> f::Invocation {
    use clap::error::ErrorKind;
    match kind {
        ErrorKind::DisplayVersion => f::Invocation::Version,
        ErrorKind::DisplayHelp => f::Invocation::HelpFlag {
            topic: if command_words(argv).is_empty() { f::HelpTopic::Overview } else { f::HelpTopic::Command },
        },
        ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand => match command_words(argv).first().map(String::as_str) {
            None => f::Invocation::Bare,
            Some("cartridge") => f::Invocation::Group { g: f::Group::Cartridge },
            Some("model") => f::Invocation::Group { g: f::Group::Model },
            Some("cache") => f::Invocation::Group { g: f::Group::Cache },
            Some("setting") => f::Invocation::Group { g: f::Group::Setting },
            Some("dev") => f::Invocation::Group { g: f::Group::Dev },
            Some("self") => f::Invocation::Group { g: f::Group::Self_ },
            Some(_) => f::Invocation::Unreadable,
        },
        _ => f::Invocation::Unreadable,
    }
}

/// The exit status of a line decided before any command runs: the model
/// reads nothing of the world for help, the version, a line with no command,
/// a help command, or a line the parser could not read.
fn exit_without_world(invocation: f::Invocation) -> i32 {
    f::exit_of(&f::cli(ctx_free_world(), invocation)).expect("help, the version and a line not read each end the command")
}

/// The line as typed, with `token` written as a machine in brackets where a
/// machine goes: first after the command's name, the rest of the line as it
/// was. None when `token` is no argument after the command's name.
pub fn with_brackets(argv: &[String], token: &str) -> Option<String> {
    let mut words: Vec<String> = argv.iter().skip(1).cloned().collect();
    let command = command_word_at(&words)?;
    let at = words.iter().skip(command + 1).position(|word| word == token)? + command + 1;
    words.remove(at);
    words.insert(command + 1, format!("[{token}]"));
    Some(format!("capdag {}", shell_line(&words)))
}

/// The hint of a name that is no capability's, nor a typo of one: a search for
/// the name itself would find nothing.
pub fn every_capability(ctx: &Ctx) -> String {
    format!("see every capability with: {}", offer(ctx, &["caps"]))
}

/// Where a capability there is not yet is proposed, said.
pub fn propose() -> String {
    format!("no capability of the fabric does it; one can be proposed at {}", search::PROPOSE)
}

/// Another line than the one typed, offered in its place: `words`, with the
/// options every command takes as the line typed gave them, so it reads the
/// same fabric, and says what it says as the person asked.
pub fn offer(ctx: &Ctx, words: &[&str]) -> String {
    Retyped::anew(&ctx.argv).adding(words).line()
}

/// The hint of a name that is none, and is a typo of each of `near`: every one
/// with the line typed, `name` written as it.
pub fn did_you_mean(ctx: &Ctx, name: &str, near: &[String]) -> String {
    let typed = Retyped::of(&ctx.argv);
    let fixes: Vec<String> =
        near.iter().map(|meant| format!("did you mean {meant}: {}", typed.clone().replacing(name, meant).line())).collect();
    fixes.join("; or ")
}

/// The line as typed, after the program's name, to be written again changed:
/// what a fix offers is this line with what was wrong in it put right.
#[derive(Debug, Clone)]
pub struct Retyped {
    words: Vec<String>,
}

impl Retyped {
    pub fn of(argv: &[String]) -> Self {
        Retyped { words: argv.iter().skip(1).cloned().collect() }
    }

    /// Of the line, only the options every command takes ([`Global`]), each as
    /// it was typed: what a line of another command starts from.
    pub fn anew(argv: &[String]) -> Self {
        let command = Cli::command();
        let global: Vec<&clap::Arg> = command.get_arguments().filter(|arg| arg.is_global_set()).collect();
        let long = |name: &str| global.iter().find(|arg| arg.get_long() == Some(name));
        let short = |c: char| global.iter().any(|arg| arg.get_short() == Some(c));
        let mut words = Vec::new();
        let mut typed = argv.iter().skip(1).take_while(|word| *word != "--");
        while let Some(word) = typed.next() {
            if let Some(flag) = word.strip_prefix("--") {
                let (name, value) = flag.split_once('=').map_or((flag, None), |(name, value)| (name, Some(value)));
                if let Some(arg) = long(name) {
                    words.push(word.clone());
                    if arg.get_action().takes_values() && value.is_none() {
                        words.extend(typed.next().cloned());
                    }
                }
            } else if let Some(cluster) = word.strip_prefix('-') {
                let flags: String = cluster.chars().take_while(|c| short(*c)).collect();
                if !flags.is_empty() {
                    words.push(format!("-{flags}"));
                }
            }
        }
        Retyped { words }
    }

    /// Where the command's name is.
    fn command(&self) -> usize {
        command_word_at(&self.words).expect("a line a command was run from names the command")
    }

    /// Without `flag` and its value, each time it is given (`--to x`, `--to=x`).
    pub fn without(mut self, flag: &str) -> Self {
        let mut kept = Vec::with_capacity(self.words.len());
        let mut words = self.words.into_iter();
        while let Some(word) = words.next() {
            if word == flag {
                words.next();
            } else if !word.starts_with(&format!("{flag}=")) {
                kept.push(word);
            }
        }
        self.words = kept;
        self
    }

    /// With the value of `flag` written `to`, the first time it is given
    /// (`--from x`, `--from=x`).
    pub fn valuing(mut self, flag: &str, to: &str) -> Self {
        let attached = format!("{flag}=");
        for at in 0..self.words.len() {
            if self.words[at] == flag && at + 1 < self.words.len() {
                self.words[at + 1] = to.to_string();
                break;
            } else if self.words[at].starts_with(&attached) {
                self.words[at] = format!("{attached}{to}");
                break;
            }
        }
        self
    }

    /// Without the flag `flag`, which takes no value.
    pub fn without_switch(mut self, flag: &str) -> Self {
        self.words.retain(|word| word != flag);
        self
    }

    /// With the first argument after the command's name that is `from`
    /// written `to` instead.
    /// A file given by name (`--input <name>=@<file>`) is written again with
    /// the same name.
    pub fn replacing(mut self, from: &str, to: &str) -> Self {
        let at = self.command();
        let named = format!("=@{from}");
        if let Some(found) = self.words.iter().skip(at + 1).position(|word| word == from || word.ends_with(&named)) {
            let word = &mut self.words[at + 1 + found];
            *word = if *word == from { to.to_string() } else { format!("{}=@{to}", &word[..word.len() - named.len()]) };
        }
        self
    }

    /// With the name `from` given to `flags` (`--input <name>=…`) written
    /// `to`, the first time it is given.
    pub fn renaming(mut self, flags: &[&str], from: &str, to: &str) -> Self {
        let named = format!("{from}=");
        let mut after_flag = false;
        for word in self.words.iter_mut() {
            if after_flag && word.starts_with(&named) {
                *word = format!("{to}={}", &word[named.len()..]);
                return self;
            }
            if let Some(flag) = flags.iter().find(|flag| word.starts_with(&format!("{flag}={named}"))) {
                *word = format!("{flag}={to}={}", &word[flag.len() + 1 + named.len()..]);
                return self;
            }
            after_flag = flags.contains(&word.as_str());
        }
        self
    }

    /// With the first argument after the command's name that is `from`, or
    /// that ends in `=from` (a value given by name), written `to` there.
    pub fn replacing_value(mut self, from: &str, to: &str) -> Self {
        let at = self.command();
        let named = format!("={from}");
        if let Some(found) = self.words.iter().skip(at + 1).position(|word| word == from || word.ends_with(&named)) {
            let word = &mut self.words[at + 1 + found];
            *word = if *word == from { to.to_string() } else { format!("{}={to}", &word[..word.len() - named.len()]) };
        }
        self
    }

    /// Without the first argument after the command's name that is `word`.
    pub fn removing(mut self, word: &str) -> Self {
        let at = self.command();
        if let Some(found) = self.words.iter().skip(at + 1).position(|w| w == word) {
            self.words.remove(at + 1 + found);
        }
        self
    }

    /// With the command's name written `to`.
    pub fn naming_command(mut self, to: &str) -> Self {
        let at = self.command();
        self.words[at] = to.to_string();
        self
    }

    /// With the value of `-o`, `from`, written `to`, however it is attached
    /// (`-o x`, `-ox`, `-o=x`, `--output x`, `--output=x`).
    pub fn writing_to(mut self, from: &str, to: &str) -> Self {
        let end = self.words.iter().position(|word| word == "--").unwrap_or(self.words.len());
        for at in 0..end {
            let word = self.words[at].clone();
            let short = word.starts_with('-') && !word.starts_with("--");
            if (word == "--output" || (short && word.ends_with('o'))) && self.words.get(at + 1).is_some_and(|next| next == from) {
                self.words[at + 1] = to.to_string();
                break;
            }
            if let Some(flag) = word.strip_suffix(from) {
                if flag == "--output=" || (short && (flag.ends_with('o') || flag.ends_with("o="))) {
                    self.words[at] = format!("{flag}{to}");
                    break;
                }
            }
        }
        self
    }

    /// With the result written at `path` (`-o`), where the line says nothing of
    /// where it goes.
    pub fn written_at(mut self, path: &str) -> Self {
        let end = self.words.iter().position(|word| word == "--").unwrap_or(self.words.len());
        let said = self.words[..end].iter().any(|word| {
            word == "--output" || word.starts_with("--output=") || (word.starts_with("-o") && !word.starts_with("--"))
        });
        if !said {
            self.words.splice(end..end, ["-o".to_string(), path.to_string()]);
        }
        self
    }

    /// With `word` first after the command's name.
    pub fn first(mut self, word: &str) -> Self {
        let at = self.command();
        self.words.insert(at + 1, word.to_string());
        self
    }

    /// With `words` at the end.
    pub fn adding(mut self, words: &[&str]) -> Self {
        self.words.extend(words.iter().map(|w| w.to_string()));
        self
    }

    /// The line, as a shell reads it back.
    pub fn line(&self) -> String {
        format!("capdag {}", shell_line(&self.words))
    }
}

/// The command's name, as the line gives it.
pub fn command_name(argv: &[String]) -> Option<String> {
    let words: Vec<String> = argv.iter().skip(1).cloned().collect();
    command_word_at(&words).map(|at| words[at].clone())
}

/// Where the command's name is among a line's words (the program's name left
/// out): the first word that is no flag, nor the value of a flag every command
/// takes.
fn command_word_at(words: &[String]) -> Option<usize> {
    let mut at = 0;
    while at < words.len() {
        let word = &words[at];
        if word == "--fabric" || word == "--color" {
            at += 2;
            continue;
        }
        if !word.starts_with('-') {
            return Some(at);
        }
        at += 1;
    }
    None
}

/// The words of a line that name its command: every word before the first
/// flag, after the program's name, skipping the values of the flags every
/// command takes.
fn command_words(argv: &[String]) -> Vec<String> {
    let mut words = Vec::new();
    let mut tokens = argv.iter().skip(1);
    while let Some(token) = tokens.next() {
        if token == "--fabric" || token == "--color" {
            tokens.next();
            continue;
        }
        if token.starts_with('-') {
            continue;
        }
        words.push(token.clone());
    }
    words
}

async fn dispatch(ctx: &Ctx, command: Command) -> CliResult<Exit> {
    let none = || f::no_world(ctx.term.model());
    let placeholder = match &command {
        Command::Caps(args) => {
            Some(f::Command::Caps { pick: args.pick, types_known: true, type_cues: f::list(Vec::new()), found: f::Choices::None })
        }
        Command::Info(args) => Some(f::Command::Info { all_known: true, no_cache: args.no_cache, cues: f::list(Vec::new()) }),
        Command::Run(_) => {
            Some(f::Command::Run { l: f::no_run_line(), planning_flags: false, mode: f::RunMode::Run, w: none() })
        }
        Command::Graph(_) => {
            Some(f::Command::Graph { m: f::Written { base: f::nat(0), inline: false }, text: true, width: false, w: none() })
        }
        Command::View(_) => {
            Some(f::Command::View { m: f::Written { base: f::nat(0), inline: false }, inputs: f::list(Vec::new()), w: none() })
        }
        Command::Edit(_) => {
            Some(f::Command::Edit { m: f::Written { base: f::nat(0), inline: false }, inputs: f::list(Vec::new()), w: none() })
        }
        Command::Cartridge(command) => Some(cartridge::placeholder(command)),
        Command::Model(command) => Some(model::placeholder(command)),
        Command::Cache(CacheCommand::Refresh) => Some(f::Command::CacheRefresh),
        Command::Cache(CacheCommand::Clear) => Some(f::Command::CacheClear),
        Command::Setting(command) => Some(setting::placeholder(command)),
        Command::Dev(command) => Some(dev::placeholder(command)),
        Command::SelfCmd(SelfCommand::Update) => Some(f::Command::SelfUpdate),
        Command::Help { .. } | Command::Unknown(_) => None,
    };
    if let Some(placeholder) = placeholder {
        ctx.preflight(placeholder).await?;
    }
    match command {
        Command::Caps(args) => caps::caps(ctx, args).await,
        Command::Info(args) => info::info(ctx, args).await,
        Command::Run(args) => run::run(ctx, args).await,
        Command::Graph(args) => graph::graph(ctx, args).await,
        Command::View(args) => graph::view(ctx, args).await,
        Command::Edit(args) => graph::edit(ctx, args).await,
        Command::Cartridge(command) => cartridge::cartridge(ctx, command).await,
        Command::Model(command) => model::model(ctx, command).await,
        Command::Cache(command) => cache(ctx, command).await,
        Command::Setting(command) => setting::setting(ctx, command).await,
        Command::Dev(command) => dev::dev(ctx, command).await,
        Command::SelfCmd(SelfCommand::Update) => self_update(ctx).await,
        Command::Help { command } => help(ctx, &command),
        Command::Unknown(words) => unknown(ctx, words).await,
    }
}

/// What a command's own verdict comes to, when it is not to go on: the error
/// it ends with. `answers` and `opens` go on, and are the caller's.
pub fn ends(ctx: &Ctx, verdict: &f::CliVerdict) -> Option<CliError> {
    match verdict {
        f::CliVerdict::Is { v: f::Verdict::Answers } | f::CliVerdict::Is { v: f::Verdict::Opens } => None,
        f::CliVerdict::Refused { r } => Some(say::with_exit(say::cli_refusal(&ctx.argv, r), verdict)),
        f::CliVerdict::Is { v } => Some(say::with_exit(
            CliError::failed(format!("the command came to {v:?}")).ours(),
            verdict,
        )),
    }
}

/// The command `path` names, as clap knows it.
fn command_at(path: &[&str]) -> Option<clap::Command> {
    let mut command = Cli::command();
    command.build();
    let mut at = command;
    for name in path {
        at = at.find_subcommand(name)?.clone();
    }
    Some(at)
}

/// A command's long help, on stdout.
pub fn print_command_help(path: &[&str]) -> CliResult<()> {
    let mut command = command_at(path).ok_or_else(|| CliError::failed(format!("there is no command {}", path.join(" "))).ours())?;
    command
        .print_long_help()
        .map_err(help_unwritten)
}

/// The help is printed on stdout, which did not take it.
fn help_unwritten(e: std::io::Error) -> CliError {
    error::stdout_unwritable("the help could not be written", &e)
}

/// `capdag help <command> [<subcommand>]`: that command's long help.
fn help(ctx: &Ctx, path: &[String]) -> CliResult<Exit> {
    let words: Vec<&str> = path.iter().map(String::as_str).collect();
    let known = command_at(&words).is_some();
    let verdict = f::cli(ctx_free_world(), f::Invocation::HelpCommand { known });
    if let f::CliVerdict::Is { v: f::Verdict::Help } = verdict {
        if words.is_empty() {
            Cli::command()
                .print_long_help()
                .map_err(help_unwritten)?;
        } else {
            print_command_help(&words)?;
        }
        return Ok(Exit::Ok);
    }
    let f::CliVerdict::Refused { r } = &verdict else {
        return Err(CliError::failed(format!("the help of '{}' came to {verdict:?}", words.join(" "))).ours());
    };
    let error = CliError::usage(format!("'{}': {}", words.join(" "), f::says(r)));
    let depth = (1..=words.len()).rev().find(|n| command_at(&words[..n - 1]).is_some()).unwrap_or(1);
    let every = say::next_step(&ctx.argv, r);
    let error = if let Some(parent) = command_at(&words[..depth - 1]) {
        let known: Vec<String> = parent.get_subcommands().filter(|c| !c.is_hide_set()).map(|c| c.get_name().to_string()).collect();
        let near = line::typos_of(words[depth - 1], known.iter().map(String::as_str));
        if near.is_empty() {
            error.context(format!("the commands are: {}", known.join(", "))).hint(every)
        } else {
            let fixes: Vec<String> = near
                .iter()
                .map(|meant| {
                    let mut meant_words = vec!["help"];
                    meant_words.extend(&words);
                    meant_words[depth] = meant;
                    format!("did you mean {meant}: {}", offer(ctx, &meant_words))
                })
                .collect();
            error.hint(fixes.join("; or "))
        }
    } else {
        error.hint(every)
    };
    Err(say::with_exit(error, &verdict))
}

/// A first word that is no command: a machine, a file, a word close to a
/// command, a capability, or nothing.
async fn unknown(ctx: &Ctx, words: Vec<String>) -> CliResult<Exit> {
    let word = words.first().cloned().unwrap_or_default();
    let alone = words.len() == 1;
    let commands: Vec<String> = Cli::command()
        .get_subcommands()
        .filter(|c| !c.is_hide_set())
        .map(|c| c.get_name().to_string())
        .collect();
    let near_commands = line::typos_of(&word, commands.iter().map(String::as_str));
    let mut near_capabilities: Vec<String> = Vec::new();
    let mut capability: Option<capdag::Cap> = None;
    let kind = if word.ends_with(".machine") {
        f::WordKind::MachineFile
    } else if word.starts_with('[') {
        f::WordKind::InlineMachine
    } else if std::path::Path::new(&word).is_file() {
        f::WordKind::File
    } else if line::reads_as_notation(&word) {
        f::WordKind::BracketlessMachine
    } else if !near_commands.is_empty() {
        f::WordKind::NearCommand
    } else {
        // Whether it names a capability is the registry's to say: when the
        // registry cannot be asked, that is said, not "no capability".
        let registry = ctx.registry().await?;
        match registry.get_cap(&word).await {
            Ok(cap) => {
                capability = Some(cap);
                f::WordKind::Capability
            }
            Err(e) => {
                ctx::nothing_by_that_name(e)?;
                let aliases = registry.cached_cap_aliases().map_err(ctx::registry_failure)?;
                near_capabilities = line::typos_of(&word, aliases.iter().map(|(alias, _)| alias.as_str()));
                if near_capabilities.is_empty() { f::WordKind::Unknown } else { f::WordKind::NearCapability }
            }
        }
    };
    let verdict = f::cli(ctx_free_world(), f::Invocation::Unknown { kind: kind.clone() });
    let f::CliVerdict::Refused { r } = &verdict else {
        return Err(CliError::failed(format!("the word '{word}' came to {verdict:?}")).ours());
    };
    let error = CliError::usage(format!("'{word}': {}", f::says(r)));
    let error = match kind {
        f::WordKind::MachineFile | f::WordKind::InlineMachine => {
            error.hint(Retyped::of(&ctx.argv).first(&word).naming_command("run").line())
        }
        f::WordKind::BracketlessMachine => error.hint(format!(
            "write it in brackets: {}",
            Retyped::of(&ctx.argv).first(&format!("[{word}]")).naming_command("run").line()
        )),
        f::WordKind::File => {
            error.hint(format!("what it can become: {}", offer(ctx, &["run", &word, "--dry-run"])))
        }
        f::WordKind::NearCommand => {
            let typed = Retyped::of(&ctx.argv);
            let fixes: Vec<String> =
                near_commands.iter().map(|near| format!("did you mean {near}: {}", typed.clone().naming_command(near).line())).collect();
            error.hint(fixes.join("; or "))
        }
        f::WordKind::Capability => {
            let cap = capability.expect("a capability was found above");
            let registry = ctx.registry().await?;
            let alias = names::cap(&registry, &cap)?;
            error.context(format!("{alias} — {}", cap.title)).hint(one_step_line(ctx, &registry, &cap, alone)?)
        }
        f::WordKind::NearCapability => {
            let registry = ctx.registry().await?;
            let mut fixes = Vec::new();
            for near in &near_capabilities {
                let cap = registry.get_cap(near).await.map_err(ctx::registry_failure)?;
                fixes.push(format!("did you mean {near}: {}", one_step_line(ctx, &registry, &cap, alone)?));
            }
            error.hint(fixes.join("; or "))
        }
        f::WordKind::Unknown => {
            let (mut fixes, named) = commands_doing(ctx, &words);
            // A command with the word in its name or in what it is for is
            // what was meant; one that only says it in its help may not be.
            if !named {
                let registry = ctx.registry().await?;
                let (caps, more) = search::capabilities_meant(ctx, &registry, &word).await?;
                if more > 0 && !fixes.is_empty() {
                    fixes.push(format!("the {} capabilities that do it: {}", caps.len() + more, offer(ctx, &["caps", &word])));
                } else {
                    for cap in &caps {
                        fixes.push(format!("{} does it: {}", names::cap(&registry, cap)?, one_step_line(ctx, &registry, cap, alone)?));
                    }
                    if more > 0 {
                        fixes.push(format!("{more} more: {}", offer(ctx, &["caps", &word])));
                    }
                }
            }
            if fixes.is_empty() {
                error.context(format!("the commands are: {}", commands.join(", "))).context(propose()).hint(every_capability(ctx))
            } else {
                error.hint(fixes.join("; or "))
            }
        }
    };
    Err(say::with_exit(error, &verdict))
}

/// The lines of the commands that do what the first of `words`, which is no
/// command, says: with what followed it on the line, or what each must be
/// given where nothing did; and whether they are named or described by it, and
/// do not only say it in their help.
fn commands_doing(ctx: &Ctx, words: &[String]) -> (Vec<String>, bool) {
    let (word, rest) = words.split_first().expect("a line that is no command has a first word");
    let meant = search::commands_meant(&Cli::command(), word);
    let lines = meant
        .lines
        .into_iter()
        .map(|(path, wants)| {
            let mut line: Vec<&str> = path.iter().map(String::as_str).collect();
            // `run` wants a type too, which the line did not give.
            let given = !rest.is_empty();
            line.extend(rest.iter().map(String::as_str));
            let mut said = offer(ctx, &line);
            for want in wants.iter().filter(|want| !given || (path == ["run"] && *want != "<file>")) {
                said.push_str(&format!(" {want}"));
            }
            said
        })
        .collect();
    (lines, meant.named)
}

/// The line typed, whose first word names capability `cap` or was meant to,
/// written to run it as a machine of one step: on what follows that word, or
/// on an input to name when nothing does (`alone`).
fn one_step_line(ctx: &Ctx, registry: &capdag::FabricRegistry, cap: &capdag::Cap, alone: bool) -> CliResult<String> {
    let machine = names::one_step_machine(registry, cap).map_err(|e| {
        CliError::failed(format!("the machine of one step of {} could not be written", cap.title)).context(e).ours()
    })?;
    let line = Retyped::of(&ctx.argv).first(&machine).naming_command("run").line();
    Ok(if alone { format!("{line} <input>") } else { line })
}

/// The world the model decides a line on that reads nothing of it: help, the
/// version, a line with no command, one the parser could not read, and a
/// first word that is no command.
fn ctx_free_world() -> f::CliWorld {
    f::CliWorld {
        terminal: f::Terminal { reachable: false, no_input: true, json: false, ci: false, dumb: false },
        screen: false,
        fabric_cached: true,
    }
}

/// A word as a shell reads it back: quoted when it holds anything a shell
/// would read otherwise.
pub fn shell_word(word: &str) -> String {
    if word.is_empty() || word.chars().any(|c| c.is_whitespace() || "'\"$`\\|&;<>()*?[]{}#~!".contains(c)) {
        format!("'{}'", word.replace('\'', "'\\''"))
    } else {
        word.to_string()
    }
}

/// Words as a shell reads them back, on one line.
pub fn shell_line(words: &[String]) -> String {
    words.iter().map(|w| shell_word(w)).collect::<Vec<_>>().join(" ")
}

async fn cache(ctx: &Ctx, command: CacheCommand) -> CliResult<Exit> {
    let decided = match command {
        CacheCommand::Refresh => f::Command::CacheRefresh,
        CacheCommand::Clear => f::Command::CacheClear,
    };
    if let Some(error) = ends(ctx, &ctx.decide(decided, false)) {
        return Err(error);
    }
    // Neither opens a registry on the cache: a cache holding a corrupt entry
    // is one a registry refuses to open, and clearing or refreshing it is
    // what that refusal says to do.
    let (dir, refreshed) = match command {
        CacheCommand::Clear => {
            let dir = ctx.host.clear_fabric_cache().await.map_err(|e| {
                CliError::failed(format!("the fabric cache of {} could not be cleared", ctx.host.fabric_anchor()))
                    .context(e.to_string())
                    .hint(match e {
                        FabricRegistryError::Charter(_)
                        | FabricRegistryError::Unreachable(_)
                        | FabricRegistryError::FetchFailed(_) => {
                            "check the connection, then run the command again".to_string()
                        }
                        _ => error::then_report("stop every other capdag that is running, then run the command again"),
                    })
            })?;
            (dir, None)
        }
        // The manifest and everything it pins, fetched afresh, so the renewal
        // is complete rather than lazy, and put in place of the cache only
        // once it is: a refresh that fails, the network lost part way among
        // its causes, keeps the cache, and says why on one line.
        CacheCommand::Refresh => {
            let (dir, manifest) = ctx.host.refresh_fabric_cache().await.map_err(|e| {
                CliError::failed(format!(
                    "the fabric cache of {} was not refreshed, and is kept as it was: {e}",
                    ctx.host.fabric_anchor()
                ))
                .hint("check the connection, then run it again: until then every command uses the cache as it was")
            })?;
            (dir, Some(manifest))
        }
    };
    let dir = dir.display().to_string();
    if ctx.term.json {
        term::emit_record(&serde_json::json!({
            "type": "cache",
            "dir": dir,
            "refreshed": refreshed.is_some(),
            "manifest": refreshed,
        }));
    } else if ctx.term.verbosity >= 0 {
        match refreshed {
            Some(manifest) => eprintln!("Fabric cache refreshed at {dir}: manifest {manifest}"),
            None => eprintln!("Fabric cache cleared at {dir}; the next command fetches what it needs."),
        }
    }
    Ok(Exit::Ok)
}

/// What to do where this capdag cannot replace itself.
pub const INSTALL_ANEW: &str = "install the latest release, as https://machinefabric.com/capdag/docs/18.0-installing/ says for your system";

/// `capdag self update`: replace this capdag, and the cartridges bundled
/// beside it, with its channel's latest release — installed only when the
/// release's manifest chains to this build's roots ([`capdag::self_update`]).
async fn self_update(ctx: &Ctx) -> CliResult<Exit> {
    if let Some(error) = ends(ctx, &ctx.decide(f::Command::SelfUpdate, false)) {
        return Err(error);
    }
    let updated = ctx
        .host
        .self_update(ctx::VERSION)
        .await
        .map_err(|e| ctx::host_failure("capdag was not updated", e, INSTALL_ANEW))?;
    if ctx.term.json {
        term::emit_record(&serde_json::json!({
            "type": "self_update",
            "from": updated.from,
            "to": updated.to,
        }));
    } else if updated.from == updated.to {
        eprintln!("capdag {} is the latest release", updated.to);
    } else {
        eprintln!("capdag {} -> {}", updated.from, updated.to);
    }
    Ok(Exit::Ok)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    // TEST20113: the command tree is well formed: clap's own checks pass, and
    // every command a person sees has help with at least one example.
    #[test]
    fn test20113_every_command_has_help_with_an_example() {
        let mut command = Cli::command();
        command.build();
        command.clone().debug_assert();
        fn walk(command: &clap::Command, path: &str, missing: &mut Vec<String>) {
            for sub in command.get_subcommands() {
                if sub.is_hide_set() || sub.get_name() == "help" {
                    continue;
                }
                let here = format!("{path} {}", sub.get_name());
                if sub.has_subcommands() {
                    walk(sub, &here, missing);
                    continue;
                }
                let help = sub.get_after_help().map(|h| h.to_string()).unwrap_or_default();
                if sub.get_about().is_none() || !help.contains("capdag ") {
                    missing.push(here);
                }
            }
        }
        let mut missing = Vec::new();
        walk(&command, "capdag", &mut missing);
        assert!(missing.is_empty(), "commands without help and an example: {missing:?}");
    }

    // TEST20114: a mistyped command is answered with the one it meant.
    #[test]
    fn test20114_a_mistyped_command_is_answered_with_the_one_meant() {
        let commands = ["caps", "info", "run", "graph", "view", "edit", "cartridge"];
        assert_eq!(line::typos_of("cpas", commands), ["caps"]);
        assert_eq!(line::typos_of("rnu", commands), ["run"]);
        assert_eq!(line::typos_of("cartrige", commands), ["cartridge"]);
        assert!(line::typos_of("summarize-en", commands).is_empty());
    }

    /// Every command the argument definitions have, by the words that name
    /// it, with the long flags it takes beside the global ones; and whether
    /// it is hidden.
    fn defined() -> (BTreeSet<(Vec<String>, BTreeSet<String>)>, BTreeSet<Vec<String>>, BTreeSet<String>, BTreeSet<(String, String)>, Vec<(String, Vec<String>)>) {
        let mut command = Cli::command();
        command.build();
        let globals: BTreeSet<String> = command
            .get_arguments()
            .filter(|a| a.is_global_set())
            .filter_map(|a| a.get_long().map(|l| format!("--{l}")))
            .chain(["--help".to_string(), "--version".to_string()])
            .collect();
        let mut commands = BTreeSet::new();
        let mut hidden = BTreeSet::new();
        let mut shorts = BTreeSet::new();
        let mut aliases = Vec::new();
        fn walk(
            at: &clap::Command,
            path: Vec<String>,
            globals: &BTreeSet<String>,
            commands: &mut BTreeSet<(Vec<String>, BTreeSet<String>)>,
            hidden: &mut BTreeSet<Vec<String>>,
            shorts: &mut BTreeSet<(String, String)>,
            aliases: &mut Vec<(String, Vec<String>)>,
        ) {
            for arg in at.get_arguments() {
                if let (Some(short), Some(long)) = (arg.get_short(), arg.get_long()) {
                    shorts.insert((format!("-{short}"), format!("--{long}")));
                }
            }
            for sub in at.get_subcommands() {
                let mut here = path.clone();
                here.push(sub.get_name().to_string());
                for alias in sub.get_visible_aliases() {
                    aliases.push((alias.to_string(), here.clone()));
                }
                if sub.is_hide_set() {
                    hidden.insert(here.clone());
                }
                if sub.has_subcommands() {
                    walk(sub, here, globals, commands, hidden, shorts, aliases);
                    continue;
                }
                for arg in sub.get_arguments() {
                    if let (Some(short), Some(long)) = (arg.get_short(), arg.get_long()) {
                        shorts.insert((format!("-{short}"), format!("--{long}")));
                    }
                }
                let flags: BTreeSet<String> = sub
                    .get_arguments()
                    .filter_map(|a| a.get_long().map(|l| format!("--{l}")))
                    .filter(|flag| !globals.contains(flag))
                    .collect();
                commands.insert((here, flags));
            }
        }
        walk(&command, Vec::new(), &globals, &mut commands, &mut hidden, &mut shorts, &mut aliases);
        (commands, hidden, globals, shorts, aliases)
    }

    // TEST20131: the argument definitions name exactly the commands and flags
    // the model's table names: every command by its words with the flags it
    // takes, the flags every command takes, the hidden commands, the aliases,
    // and the short forms. A command or flag the model does not decide is a
    // line the model never saw.
    #[test]
    fn test20131_the_argument_definitions_are_the_models_table() {
        let (commands, hidden, globals, shorts, aliases) = defined();
        let table: BTreeSet<(Vec<String>, BTreeSet<String>)> = f::command_table()
            .0
            .into_iter()
            .map(|(words, flags)| (words.0, flags.0.into_iter().collect()))
            .collect();
        assert_eq!(commands, table, "the commands and their flags");
        let model_hidden: BTreeSet<Vec<String>> = f::hidden_commands().0.into_iter().map(|words| words.0).collect();
        assert_eq!(hidden, model_hidden, "the hidden commands");
        let model_globals: BTreeSet<String> = f::global_flags().0.into_iter().collect();
        assert_eq!(globals, model_globals, "the flags every command takes");
        let model_shorts: BTreeSet<(String, String)> = f::short_flags().0.into_iter().collect();
        assert_eq!(shorts, model_shorts, "the short forms");
        let model_aliases: Vec<(String, Vec<String>)> =
            f::command_aliases().0.into_iter().map(|(alias, words)| (alias, words.0)).collect();
        assert_eq!(aliases, model_aliases, "the aliases");
    }

    // TEST20133: no option of the command takes a value that starts with
    // `-`, so the word `--json` before `--` is the flag wherever the parser
    // reads it: what lets a line the parser stops reading, and the words it
    // hands over unread after a first word that is no command, be read for it.
    #[test]
    fn test20133_the_word_json_before_the_separator_is_the_flag() {
        fn walk(command: &clap::Command, path: &str, takes_hyphens: &mut Vec<String>) {
            for arg in command.get_arguments() {
                if arg.is_allow_hyphen_values_set() && !arg.is_last_set() {
                    takes_hyphens.push(format!("{path} {}", arg.get_id()));
                }
            }
            for sub in command.get_subcommands() {
                walk(sub, &format!("{path} {}", sub.get_name()), takes_hyphens);
            }
        }
        let mut command = Cli::command();
        command.build();
        let mut takes_hyphens = Vec::new();
        walk(&command, "capdag", &mut takes_hyphens);
        assert!(takes_hyphens.is_empty(), "these take a value that starts with -: {takes_hyphens:?}");
        let words = |line: &str| line.split(' ').map(str::to_string).collect::<Vec<_>>();
        assert!(asks_for_json(&words("capdag caps --nope --json")));
        assert!(asks_for_json(&words("capdag cpas --json")));
        assert!(!asks_for_json(&words("capdag run m.machine -- --json")));
        assert!(!asks_for_json(&words("capdag caps --nope")));
        let parsed = Cli::try_parse_from(words("capdag --fabric --json caps"));
        assert!(parsed.is_err(), "a flag's value is not read from --json");
    }

    // TEST20132: a line the parser hands over as no command ends as the model
    // says: help and the version 0, no command or a group without its command
    // 2, a line it could not read 2.
    #[test]
    fn test20132_lines_the_parser_decides_exit_as_the_model_says() {
        let status = |line: &str| {
            let argv: Vec<String> = line.split(' ').map(str::to_string).collect();
            let error = Cli::command().try_get_matches_from(&argv).expect_err("the parser does not hand it over");
            exit_without_world(invocation_of(&argv, error.kind()))
        };
        assert_eq!(status("capdag --help"), 0);
        assert_eq!(status("capdag run --version"), 0);
        assert_eq!(status("capdag caps --help"), 0);
        assert_eq!(status("capdag"), 2);
        assert_eq!(status("capdag cartridge"), 2);
        assert_eq!(status("capdag caps --bogus"), 2);
        assert_eq!(status("capdag -v -q caps"), 2);
    }
}
