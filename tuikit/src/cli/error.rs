//! What went wrong, said the one way every command says it.
//!
//! An error names the problem in one sentence — the file, the step, the
//! argument — then what was expected and what was found, then the next command
//! to type:
//!
//! ```text
//! error: people.csv is not a PDF
//!   disbind-pdf takes a PDF; pdfium could not read people.csv as one (format error)
//! hint: see what people.csv can become: capdag run people.csv --dry-run
//! ```
//!
//! The shape is rustc's and cargo's (`error:` and `help:`/`hint:`). Under
//! `--json` the same error is one record on stdout, so a program reading the
//! command's output learns why it stopped without parsing prose.
//!
//! Every error says what to do next. [`CliError::failed`] and
//! [`CliError::usage`] start an [`Unhinted`] error, which no command can
//! return: its [`hint`](Unhinted::hint) makes it a [`CliError`], and so does
//! [`ours`](Unhinted::ours) when what went wrong is capdag's own mistake.
//!
//! ```
//! use capdag_tuikit::cli::error::CliError;
//! let error: CliError = CliError::failed("people.csv is not a PDF")
//!     .context("disbind-pdf takes a PDF")
//!     .hint("see what people.csv can become: capdag run people.csv --dry-run");
//! assert_eq!(error.hint(), Some("see what people.csv can become: capdag run people.csv --dry-run"));
//! ```
//!
//! An error without its next step is not one:
//!
//! ```compile_fail
//! use capdag_tuikit::cli::error::CliError;
//! let error: CliError = CliError::failed("people.csv is not a PDF").context("disbind-pdf takes a PDF");
//! ```
//!
//! A command the person ended — a question declined, a run stopped — failed
//! at nothing, and there is nothing to do about it: [`CliError::ended`] says
//! so, for those two reasons and no other.

use std::fmt;
use std::io::ErrorKind;
use std::path::Path;

use capdag::orchestrator::run_control::{exit_status, RunOutcome};

/// How a command ended, as its exit status says it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Exit {
    /// The command did what it was asked.
    Ok,
    /// It could not: a failure.
    Failed,
    /// It was not asked properly: an unknown command or flag, a missing or
    /// malformed value, a choice that was not made.
    Usage,
    /// A person declined a question the command asked: it ends as an
    /// interrupted command.
    Declined,
    /// A run ended as it did.
    Run(RunOutcome),
}

impl Exit {
    /// The process's exit status: 0, 1, 2, 130 for a question declined, and
    /// for a run the model's
    /// (`capdag/formal` `Run.Control.exitStatus`): 3 tolerated, 130 stopped or
    /// aborted.
    pub fn code(&self) -> i32 {
        match self {
            Exit::Ok => 0,
            Exit::Failed => 1,
            Exit::Usage => 2,
            Exit::Declined => 130,
            Exit::Run(outcome) => exit_status(outcome.clone()),
        }
    }
}

/// Where a mistake of capdag's is reported.
pub const REPORTS: &str = "https://github.com/machinefabric/capdag-rs/issues";

/// What there is to do about an error.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Next {
    /// The next command to type, or what to change.
    Do(String),
    /// The person ended the command: there is nothing to put right.
    Nothing,
}

/// How a person ended a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ended {
    /// They declined a question it asked.
    Declined,
    /// They stopped what it was doing.
    Stopped,
}

/// Why a command ended without doing what it was asked: what is wrong, what
/// was expected and found, and what to type next. Made only by
/// [`Unhinted::hint`], [`Unhinted::ours`] and [`CliError::ended`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliError {
    /// One sentence: what is wrong, naming the file, step or argument.
    problem: String,
    /// What was expected and what was found, a line each.
    context: Vec<String>,
    /// What to do next.
    next: Next,
    /// How the process exits.
    pub exit: Exit,
    /// When the command failed because a run's step failed: that failure as
    /// its source declared it (step, code, class, message, argument), which
    /// the `--json` record carries.
    failure: Option<serde_json::Value>,
}

/// An error still missing what to do next. [`hint`](Unhinted::hint) or
/// [`ours`](Unhinted::ours) completes it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use = "an error says what to do next: complete it with .hint(…)"]
pub struct Unhinted {
    problem: String,
    context: Vec<String>,
    exit: Exit,
    failure: Option<serde_json::Value>,
}

impl Unhinted {
    /// One more line of what was expected and what was found.
    pub fn context(mut self, line: impl Into<String>) -> Self {
        add_line(&mut self.context, line.into());
        self
    }

    /// The failure of a run's step this error is, for the `--json` record.
    pub fn failure(mut self, failure: serde_json::Value) -> Self {
        self.failure = Some(failure);
        self
    }

    /// The next thing to do — the command to type, or the change to make —
    /// which makes this an error a command can return. A hint that says
    /// nothing is a defect of the command that gives it.
    pub fn hint(self, hint: impl Into<String>) -> CliError {
        let hint = hint.into();
        assert!(
            !hint.trim().is_empty(),
            "the error '{}' was given an empty hint",
            self.problem
        );
        CliError {
            problem: self.problem,
            context: self.context,
            next: Next::Do(hint),
            exit: self.exit,
            failure: self.failure,
        }
    }

    /// This is capdag's own mistake. A report is public, so the person is told to
    /// leave out of the line what is private. Something that cannot be has been, and
    /// nothing the person can change in what they typed puts it right.
    pub fn ours(self) -> CliError {
        self.hint(format!(
            "this is a mistake in capdag, not in what you typed: report it at {REPORTS} with the line you ran (leave out anything private)"
        ))
    }
}

/// What is said of a failure that may be capdag's or a cartridge's, once
/// `first` has been tried.
pub fn then_report(first: &str) -> String {
    format!("{first}; if it fails the same way, report it at {REPORTS}")
}

fn add_line(context: &mut Vec<String>, line: String) {
    if !line.is_empty() {
        context.push(line);
    }
}

impl CliError {
    /// A failure: the command could not do what it was asked.
    pub fn failed(problem: impl Into<String>) -> Unhinted {
        Unhinted {
            problem: problem.into(),
            context: Vec::new(),
            exit: Exit::Failed,
            failure: None,
        }
    }

    /// A usage error: the command was not asked properly.
    pub fn usage(problem: impl Into<String>) -> Unhinted {
        Unhinted {
            exit: Exit::Usage,
            ..Self::failed(problem)
        }
    }

    /// The person ended the command: `said` says so, and nothing more is
    /// asked of them.
    pub fn ended(how: Ended, said: impl Into<String>) -> CliError {
        CliError {
            problem: said.into(),
            context: Vec::new(),
            next: Next::Nothing,
            exit: match how {
                Ended::Declined => Exit::Declined,
                Ended::Stopped => Exit::Run(RunOutcome::Stopped),
            },
            failure: None,
        }
    }

    /// The same error with one more line of what was expected and what was
    /// found; what to do next stays.
    pub fn with_context(mut self, line: impl Into<String>) -> Self {
        add_line(&mut self.context, line.into());
        self
    }

    /// The same, being the failure of a run's step, for the `--json` record.
    pub fn with_failure(mut self, failure: serde_json::Value) -> Self {
        self.failure = Some(failure);
        self
    }

    /// What is wrong, in one sentence.
    pub fn problem(&self) -> &str {
        &self.problem
    }

    /// What was expected and what was found, a line each.
    pub fn context(&self) -> &[String] {
        &self.context
    }

    /// What to do next; `None` when the person ended the command, and there
    /// is nothing to do.
    pub fn hint(&self) -> Option<&str> {
        match &self.next {
            Next::Do(hint) => Some(hint),
            Next::Nothing => None,
        }
    }

    /// The error as a person reads it, on stderr.
    pub fn render(&self, style: &super::term::Style) -> String {
        let mut out = match self.next {
            Next::Do(_) => format!("{} {}\n", style.error("error:"), self.problem),
            Next::Nothing => format!("{}\n", self.problem),
        };
        for line in &self.context {
            for part in line.lines() {
                out.push_str("  ");
                out.push_str(part);
                out.push('\n');
            }
        }
        if let Some(hint) = self.hint() {
            out.push_str(&format!("{} {hint}\n", style.hint("hint:")));
        }
        out
    }

    /// The error as one JSON record, for `--json`. `hint` is null when the
    /// person ended the command.
    pub fn record(&self) -> serde_json::Value {
        let mut record = serde_json::json!({
            "type": "error",
            "problem": self.problem,
            "context": self.context,
            "hint": self.hint(),
            "exit": self.exit.code(),
        });
        if let Some(failure) = &self.failure {
            record["failure"] = failure.clone();
        }
        record
    }
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.render(&super::term::Style::plain()))
    }
}

impl std::error::Error for CliError {}

pub type CliResult<T> = Result<T, CliError>;

/// `path` could not be read: `problem`, why, and what to do about it.
pub fn unreadable(problem: impl Into<String>, path: &Path, error: &std::io::Error) -> CliError {
    CliError::failed(problem)
        .context(error.to_string())
        .hint(read_hint(path, error))
}

/// `path` could not be written: `problem`, why, and what to do about it.
pub fn unwritable(problem: impl Into<String>, path: &Path, error: &std::io::Error) -> CliError {
    CliError::failed(problem)
        .context(error.to_string())
        .hint(write_hint(path, error))
}

/// The directory the command was started in could not be read: it was
/// removed, or may not be listed.
pub fn working_directory_unreadable(error: &std::io::Error) -> CliError {
    CliError::failed("the working directory could not be read")
        .context(error.to_string())
        .hint("cd to a directory that is there and that you may read, then run the command again")
}

/// A machine file whose path could not be made absolute, which is how the
/// machines it includes are found: it is not there, or its path is not UTF-8.
pub fn machine_path_unusable(path: &Path, error: impl fmt::Display) -> CliError {
    CliError::failed(format!("the machine file '{}' could not be read", path.display()))
        .context(error.to_string())
        .hint(format!(
            "check that '{}' is there, and that its path is UTF-8 text",
            path.display()
        ))
}

/// Stdout did not take what the command prints: `problem` says what.
pub fn stdout_unwritable(problem: impl Into<String>, error: &std::io::Error) -> CliError {
    CliError::failed(problem)
        .context(error.to_string())
        .hint("run it in a terminal, or send what it prints to a file on a disk with room: … > <file>")
}

/// What to do about a path that could not be read, by why it could not.
pub fn read_hint(path: &Path, error: &std::io::Error) -> String {
    let path = path.display();
    match error.kind() {
        ErrorKind::NotFound => format!("check the path: nothing is at '{path}'"),
        ErrorKind::PermissionDenied => {
            format!("you may not read '{path}': change its permissions, or copy it somewhere you can read it")
        }
        ErrorKind::InvalidData => format!("'{path}' is not UTF-8 text: check that it is the file you meant"),
        ErrorKind::IsADirectory => format!("'{path}' is a directory: name a file in it"),
        _ => format!("copy '{path}' somewhere else, and give the copy: the disk or drive it is on could not be read"),
    }
}

/// What to do about a path that could not be written, by why it could not.
pub fn write_hint(path: &Path, error: &std::io::Error) -> String {
    let path = path.display();
    match error.kind() {
        ErrorKind::NotFound => format!("the folder '{path}' goes in is not there: make it, or write somewhere else"),
        ErrorKind::PermissionDenied => {
            format!("you may not write '{path}': change the folder's permissions, or write somewhere else")
        }
        ErrorKind::StorageFull => "the disk is full: free some room, then run the command again".to_string(),
        ErrorKind::IsADirectory => format!("'{path}' is a directory: name a file to write"),
        _ => format!("write somewhere else than '{path}': the disk or drive it is on could not be written"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // TEST20110: an error reads as its problem, its context indented under it,
    // and its hint last — and as the same three parts in its JSON record.
    #[test]
    fn test20110_an_error_names_the_problem_its_context_and_the_next_step() {
        let error = CliError::failed("people.csv is not a PDF")
            .context("disbind-pdf takes a PDF; pdfium could not read people.csv as one")
            .hint("see what people.csv can become: capdag run people.csv --dry-run");
        assert_eq!(
            error.render(&super::super::term::Style::plain()),
            "error: people.csv is not a PDF\n  disbind-pdf takes a PDF; pdfium could not read \
             people.csv as one\nhint: see what people.csv can become: capdag run people.csv --dry-run\n"
        );
        let record = error.record();
        assert_eq!(record["type"], "error");
        assert_eq!(record["problem"], "people.csv is not a PDF");
        assert_eq!(
            record["hint"],
            "see what people.csv can become: capdag run people.csv --dry-run"
        );
        assert_eq!(record["exit"], 1);
    }

    // TEST20111: every usage error exits 2, a failure 1, and a run as the
    // model says its outcome exits.
    #[test]
    fn test20111_exit_statuses() {
        assert_eq!(CliError::usage("x").hint("y").exit.code(), 2);
        assert_eq!(CliError::failed("x").hint("y").exit.code(), 1);
        assert_eq!(Exit::Ok.code(), 0);
        assert_eq!(Exit::Run(RunOutcome::Tolerated).code(), 3);
        assert_eq!(Exit::Run(RunOutcome::Stopped).code(), 130);
    }

    // TEST20248: a hint that says nothing is refused where it is given,
    // naming the error: it would be a way round saying what to do.
    #[test]
    #[should_panic(expected = "the error 'people.csv is not a PDF' was given an empty hint")]
    fn test20248_an_empty_hint_is_refused() {
        let _ = CliError::failed("people.csv is not a PDF").hint("  ");
    }

    // TEST20249: a command the person ended is no error: it says that it
    // ended, asks nothing more, exits 130, and its record's hint is null.
    #[test]
    fn test20249_a_command_the_person_ended_asks_nothing_more() {
        for how in [Ended::Declined, Ended::Stopped] {
            let ended = CliError::ended(how, "nothing was chosen, and the command ends here");
            assert_eq!(
                ended.render(&super::super::term::Style::plain()),
                "nothing was chosen, and the command ends here\n"
            );
            assert_eq!(ended.exit.code(), 130);
            assert_eq!(ended.record()["hint"], serde_json::Value::Null);
        }
    }

    // TEST20250: a mistake of capdag's own says that it is, and where to
    // report it, whichever command came to it.
    #[test]
    fn test20250_a_mistake_of_capdags_says_where_to_report_it() {
        let ours = CliError::failed("the machine that ran is not known").ours();
        let hint = ours.hint().expect("it says what to do");
        assert!(hint.contains("a mistake in capdag, not in what you typed"), "{hint}");
        assert!(hint.contains("(leave out anything private)"), "a report is public: {hint}");
        assert!(
            hint.contains("report it at https://github.com/machinefabric/capdag-rs/issues with the line you ran"),
            "{hint}"
        );
    }

    // TEST20251: a file that could not be read or written is answered by why.
    #[test]
    fn test20251_a_file_that_could_not_be_read_or_written_is_answered_by_why() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("pages.machine");
        let error = std::fs::read(&missing).unwrap_err();
        assert_eq!(
            read_hint(&missing, &error),
            format!("check the path: nothing is at '{}'", missing.display())
        );
        let garbled = dir.path().join("garbled.machine");
        std::fs::write(&garbled, [0xff, 0xfe]).unwrap();
        let error = std::fs::read_to_string(&garbled).unwrap_err();
        assert!(read_hint(&garbled, &error).contains("is not UTF-8 text"));
        let nowhere = dir.path().join("no-such-folder").join("out.machine");
        let error = std::fs::write(&nowhere, "x").unwrap_err();
        assert!(write_hint(&nowhere, &error).contains("is not there: make it"));
        let denied = std::io::Error::from(ErrorKind::PermissionDenied);
        assert!(read_hint(&missing, &denied).contains("change its permissions"));
        assert!(write_hint(&missing, &denied).contains("write somewhere else"));
        let full = std::io::Error::from(ErrorKind::StorageFull);
        assert_eq!(
            write_hint(&missing, &full),
            "the disk is full: free some room, then run the command again"
        );
    }
}
