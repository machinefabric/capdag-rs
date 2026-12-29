//! A line the argument parser could not read, said as every other mistake in a
//! line is: what is wrong, and the whole line to type instead — the likely
//! command or option in place of the one mistyped, or, for an option or an
//! argument left out, an example of it.

use clap::error::{ContextKind, ContextValue, ErrorKind};
use clap::{Arg, Command, CommandFactory};

use super::error::CliError;
use super::line::typos_of;
use super::{command_words, shell_word, Cli, Retyped};

/// What a line that `error` refused is answered with.
pub fn answer(argv: &[String], error: &clap::Error) -> CliError {
    let mut root = Cli::command();
    root.build();
    let (path, command) = command_of(&root, argv);
    let typed = Retyped::of(argv);
    let said = |kind: ContextKind| match error.get(kind) {
        Some(ContextValue::String(text)) => Some(text.clone()),
        Some(ContextValue::Strings(texts)) => texts.first().cloned(),
        _ => None,
    };
    // clap names an option with its value, `--to <TYPE>`, and an argument
    // `<SPEC>`.
    let option = said(ContextKind::InvalidArg).and_then(|name| option_named(command, &name));
    let problem = CliError::usage(problem_of(error));
    let help = format!("see what it takes: capdag help{}", path.iter().map(|word| format!(" {word}")).collect::<String>());
    match error.kind() {
        ErrorKind::InvalidSubcommand => {
            let word = said(ContextKind::InvalidSubcommand).unwrap_or_default();
            let known: Vec<&str> = command.get_subcommands().filter(|sub| !sub.is_hide_set()).map(Command::get_name).collect();
            let near = typos_of(&word, known.iter().copied());
            let error = CliError::usage(format!("'{word}': capdag {} has no command of that name", path.join(" ")));
            if near.is_empty() {
                error.context(format!("its commands are: {}", known.join(", "))).hint(help)
            } else {
                error.hint(did_you_mean(&near, |meant| typed.clone().renaming_word(&word, meant)))
            }
        }
        ErrorKind::UnknownArgument => {
            let word = said(ContextKind::InvalidArg).unwrap_or_default();
            let known: Vec<String> = command.get_arguments().filter_map(|arg| arg.get_long().map(|long| format!("--{long}"))).collect();
            let near = if word.starts_with("--") { typos_of(&word, known.iter().map(String::as_str)) } else { Vec::new() };
            if near.is_empty() {
                problem.hint(help)
            } else {
                problem.hint(did_you_mean(&near, |meant| typed.clone().renaming_word(&word, meant)))
            }
        }
        // An option whose value is not there: the parser reads it as empty.
        ErrorKind::InvalidValue if option.is_some() && said(ContextKind::InvalidValue).unwrap_or_default().is_empty() => {
            let option = option.expect("checked by the arm");
            let flag = format!("--{}", option.get_long().unwrap_or_default());
            let example = example_of(option);
            let mut line = typed.giving(option, &example);
            if path == ["run"] && !line.names_an_input() {
                line = line.first("<file>");
            }
            CliError::usage(format!("{flag} is given no value")).hint(format!("for example: {}", line.line_with_places()))
        }
        ErrorKind::InvalidValue => {
            let value = said(ContextKind::InvalidValue).unwrap_or_default();
            let known: Vec<String> = match error.get(ContextKind::ValidValue) {
                Some(ContextValue::Strings(values)) => values.clone(),
                _ => Vec::new(),
            };
            let near = typos_of(&value, known.iter().map(String::as_str));
            let problem = if known.is_empty() { problem } else { problem.context(format!("it takes: {}", known.join(", "))) };
            match (option.and_then(Arg::get_long), near.is_empty()) {
                (Some(long), false) => problem.hint(did_you_mean(&near, |meant| typed.clone().valuing(&format!("--{long}"), meant))),
                (Some(long), true) if !known.is_empty() => problem.hint(format!(
                    "for example: {}",
                    typed.valuing(&format!("--{long}"), &known[0]).line()
                )),
                _ => problem.hint(help),
            }
        }
        ErrorKind::MissingRequiredArgument => match example_line(command) {
            Some(line) => problem.hint(format!("for example: {line}")),
            None => problem.hint(help),
        },
        _ => problem.hint(help),
    }
}

/// The command the line names, as far as its words name one, and those words.
fn command_of<'a>(root: &'a Command, argv: &[String]) -> (Vec<String>, &'a Command) {
    let (mut path, mut at) = (Vec::new(), root);
    for word in command_words(argv) {
        match at.find_subcommand(&word) {
            Some(sub) => {
                path.push(sub.get_name().to_string());
                at = sub;
            }
            None => break,
        }
    }
    (path, at)
}

/// clap's first line, and those under it that name what is missing.
fn problem_of(error: &clap::Error) -> String {
    let text = error.render().to_string();
    let said: Vec<&str> = text.lines().take_while(|line| !line.trim().is_empty()).map(str::trim).collect();
    let said = said.join(" ");
    // The values it takes are said on a line of their own.
    let said = said.split(" [possible values").next().unwrap_or(&said);
    said.trim_start_matches("error: ").to_string()
}

fn option_named<'a>(command: &'a Command, name: &str) -> Option<&'a Arg> {
    let long = name.split_whitespace().find_map(|word| word.strip_prefix("--"))?;
    command.get_arguments().find(|arg| arg.get_long() == Some(long))
}

fn did_you_mean(near: &[String], line: impl Fn(&str) -> Retyped) -> String {
    let fixes: Vec<String> = near.iter().map(|meant| format!("did you mean {meant}: {}", line(meant).line())).collect();
    fixes.join("; or ")
}

/// A value an option takes: the first of those it lists, else one a person
/// would give it, with `<…>` where only they know it.
fn example_of(option: &Arg) -> String {
    if let Some(value) = option.get_possible_values().first() {
        return value.get_name().to_string();
    }
    match option.get_long().unwrap_or_default() {
        "to" | "in" => "txt",
        "from" => "pdf",
        "out" => "png",
        "output" => "out",
        "input" => "<name>=@<file>",
        "live" => "<name>=<source>",
        "arg" => "<option>=<value>",
        "selector" => r#"{"stop":{"duration_ms":5000}}"#,
        "trace" => "trace.jsonl",
        "where" => "auto",
        "depth" | "limit" => "5",
        "max-paths" => "50",
        "width" => "100",
        "fabric" => "<url>",
        _ => return format!("<{}>", option.get_value_names().and_then(|names| names.first()).map_or("value", |name| name.as_str()).to_lowercase()),
    }
    .to_string()
}

/// The first line of a command's help that shows it used.
fn example_line(command: &Command) -> Option<String> {
    let help = command.get_after_help()?.to_string();
    let line = help.lines().map(str::trim).find(|line| line.starts_with("capdag "))?.to_string();
    // What the example does is written after it, across a gap.
    Some(line.split("   ").next().unwrap_or(&line).trim_end().to_string())
}

impl Retyped {
    /// With the first word that is `from`, or `from=<value>`, written `to`.
    fn renaming_word(mut self, from: &str, to: &str) -> Self {
        let attached = format!("{from}=");
        if let Some(word) = self.words.iter_mut().find(|word| *word == from || word.starts_with(&attached)) {
            *word = format!("{to}{}", &word[from.len()..]);
        }
        self
    }

    /// With `value` given to `option`, which is there without one.
    fn giving(mut self, option: &Arg, value: &str) -> Self {
        let long = option.get_long().map(|long| format!("--{long}"));
        let short = option.get_short();
        let at = self.words.iter().position(|word| {
            Some(word.trim_end_matches('=')) == long.as_deref()
                || (word.starts_with('-') && !word.starts_with("--") && word.chars().last() == short)
        });
        if let Some(at) = at {
            self.words[at] = self.words[at].trim_end_matches('=').to_string();
            self.words.insert(at + 1, value.to_string());
        }
        self
    }

    /// Whether the line gives its command anything but options.
    fn names_an_input(&self) -> bool {
        let root = Cli::command();
        let argv: Vec<String> = std::iter::once("capdag".to_string()).chain(self.words.iter().cloned()).collect();
        let given = root.try_get_matches_from(argv).ok();
        given
            .as_ref()
            .and_then(|matches| matches.subcommand())
            .is_some_and(|(_, sub)| ["args", "after", "inputs", "lives"].iter().any(|id| sub.try_contains_id(id).unwrap_or(false)))
    }

    /// The line, with the places a person fills in, `<file>`, written as they
    /// are: they are no words for a shell.
    fn line_with_places(&self) -> String {
        let word = |word: &String| if word.contains('<') && !word.contains(' ') { word.clone() } else { shell_word(word) };
        format!("capdag {}", self.words.iter().map(word).collect::<Vec<_>>().join(" "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused(line: &str) -> CliError {
        let argv: Vec<String> = line.split(' ').map(str::to_string).collect();
        let error = Cli::command().try_get_matches_from(&argv).expect_err("the parser refuses it");
        answer(&argv, &error)
    }

    // TEST20322: a mistyped command of a group, a mistyped option and a mistyped
    // choice are each answered with the likely one in the whole line typed; an
    // option without its value with the line and a value; and an argument left
    // out with an example. None leaves a person with the parser's usage alone.
    #[test]
    fn test20322_a_line_the_parser_refuses_is_answered_with_a_line_to_type() {
        for (typed, problem, hint) in [
            (
                "capdag cartridge instal imagecartridge",
                "'instal': capdag cartridge has no command of that name",
                "did you mean install: capdag cartridge install imagecartridge",
            ),
            ("capdag --offline model lst", "'lst': capdag model has no command of that name", "did you mean list: capdag --offline model list"),
            ("capdag self version", "'version': capdag self has no command of that name", "see what it takes: capdag help self"),
            ("capdag run --to", "--to is given no value", "for example: capdag run <file> --to txt"),
            ("capdag run report.pdf --to", "--to is given no value", "for example: capdag run report.pdf --to txt"),
            ("capdag run report.pdf --to txt -o", "--output is given no value", "for example: capdag run report.pdf --to txt -o out"),
            ("capdag run a.pdf --offlin", "unexpected argument '--offlin' found", "did you mean --offline: capdag run a.pdf --offline"),
            (
                "capdag run a.pdf --progress=plan",
                "invalid value 'plan' for '--progress <HOW>'",
                "did you mean plain: capdag run a.pdf --progress=plain",
            ),
            ("capdag caps --nope", "unexpected argument '--nope' found", "see what it takes: capdag help caps"),
        ] {
            let said = refused(typed);
            assert_eq!((said.problem(), said.hint()), (problem, Some(hint)), "{typed}");
        }
        let pull = refused("capdag model pull");
        assert!(pull.hint().unwrap().starts_with("for example: capdag model pull 'hf:"), "{pull:?}");
        assert!(pull.problem().contains("<SPEC>"), "{pull:?}");
    }

    // TEST20323: every option of every command that takes a value has an
    // example of one the parser reads.
    #[test]
    fn test20323_every_option_has_an_example_the_parser_reads() {
        fn walk(command: &Command, path: &[String], wrong: &mut Vec<String>) {
            for sub in command.get_subcommands().filter(|sub| sub.get_name() != "help") {
                walk(sub, &[path, &[sub.get_name().to_string()]].concat(), wrong);
            }
            for option in command.get_arguments().filter(|arg| arg.get_long().is_some() && arg.get_action().takes_values()) {
                let argv: Vec<String> = ["capdag".to_string()]
                    .into_iter()
                    .chain(path.iter().cloned())
                    .chain([format!("--{}", option.get_long().unwrap()), example_of(option)])
                    .collect();
                if let Err(error) = Cli::command().try_get_matches_from(&argv) {
                    let unread = [ErrorKind::InvalidValue, ErrorKind::ValueValidation, ErrorKind::UnknownArgument];
                    if unread.contains(&error.kind()) {
                        wrong.push(format!("{}: {}", argv.join(" "), problem_of(&error)));
                    }
                }
            }
        }
        let mut root = Cli::command();
        root.build();
        let mut wrong = Vec::new();
        walk(&root, &[], &mut wrong);
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }
}
