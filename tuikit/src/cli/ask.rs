//! Asking a person: one of several, or a value.
//!
//! The model of the command line decides when a person is asked
//! ([`super::formal`]); this is how. A choice shows the options by their
//! names, with the URN only on request (`-v`), in an inline picker — type to
//! filter, ↑ ↓ to move, Enter to choose, Esc or Ctrl-C to decline — drawn
//! under the command, as tall as its options need, and cleared when it is
//! done, so what the command prints next starts on the row it began on. A
//! value is typed on one line, Enter to give it. Declining ends the command
//! as an interrupted one (exit 130).
//!
//! Where nobody can be asked, the command fails naming the choices, or the
//! value, and the flag that gives it ([`named`]); under `--json` each option
//! is first written as a `choice` record, so a program can read the options
//! and run the line again with the flag.

use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::style::{Color, Modifier, Style as Paint};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use super::ctx::Ctx;
use super::error::{CliError, CliResult, Ended, Unhinted};
use super::inline::Surface;
use super::line::OpenOption;
use super::term::emit_record;
use capdag::MediaUrn;

/// One option.
#[derive(Debug, Clone)]
pub struct Choice {
    /// What a person reads and types: a name.
    pub label: String,
    /// What it is: a title, `pdf → txt`, a step count.
    pub detail: String,
    /// The URN behind the label, shown on request.
    pub urn: Option<String>,
    /// What the flag takes to choose it.
    pub value: String,
}

/// The question, and the flag that answers it without asking.
pub struct Question {
    /// The question as a person reads it: "What should report.pdf become?".
    pub heading: String,
    /// What is being chosen or given: "what to make", "a model".
    pub what: String,
    /// The flag, as typed, up to the value: `--to `, `--input doc=`.
    pub flag: String,
    /// How many of the options are listed at once, when the rest are listed
    /// only when asked for (`more ways…`) or typed for.
    pub first: Option<usize>,
    /// What is said before the count of the options kept back when a search
    /// that stopped at its limit gave them: "more than ". Empty when they are all.
    pub counted: &'static str,
}

impl Question {
    /// The choice of a step option's value among the few it takes, asked by
    /// what the option is for.
    pub fn option(option: &OpenOption, flag: &str) -> Self {
        Question {
            heading: option.asks(),
            ..Question::choose(format!("`{}` of {}", option.name, option.cap), format!("--arg {flag}="))
        }
    }

    /// A choice of one of the options, all of them listed: "Choose a model".
    pub fn choose(what: String, flag: String) -> Self {
        Question { heading: format!("Choose {what}"), what, flag, first: None, counted: "" }
    }
}

/// A value asked for: what it is for, the flag that gives it, and the forms
/// it takes.
pub struct ValueQuestion {
    /// The question as a person reads it: "A value for the input doc (pdf)".
    pub heading: String,
    /// What it is for: "the input doc (pdf)".
    pub what: String,
    /// What is wrong where it is not given and nobody can be asked.
    pub lacking: String,
    /// The flag, as typed, up to the value.
    pub flag: String,
    /// The forms it takes: "@<file>, - for stdin, or text".
    pub forms: String,
}

/// What a person did with a question.
pub enum Answered<T> {
    Given(T),
    /// Esc or Ctrl-C.
    Declined,
}

/// The error a declined question ends the command with: exit 130, as an
/// interrupted command.
pub fn declined() -> CliError {
    CliError::ended(Ended::Declined, "nothing was chosen, and the command ends here")
}

/// A question the terminal could not show: it is answered by its flag, or,
/// for one no flag answers, by asking nothing.
fn undrawn(problem: &str, error: &std::io::Error, flag: &str) -> CliError {
    CliError::failed(problem).context(error.to_string()).hint(if flag.is_empty() {
        "run the command again with --no-input: it then lists the choices and asks nothing".to_string()
    } else {
        format!("answer it on the line instead: {flag}<value>")
    })
}

/// Ask a person to choose one of `choices`.
pub async fn pick(ctx: &Ctx, question: &Question, choices: &[Choice]) -> CliResult<Answered<usize>> {
    if choices.is_empty() {
        return Err(CliError::failed(format!("there is nothing to choose {} from", question.what))
            .ours());
    }
    picker(question, choices, ctx.term.verbosity >= 1, ctx.term.style).await
}

/// Ask a person to type a value.
pub async fn value(ctx: &Ctx, question: &ValueQuestion) -> CliResult<Answered<String>> {
    let failed = |e: std::io::Error| undrawn("the question could not be drawn", &e, &question.flag);
    let width = crossterm::terminal::size().map_err(failed)?.0;
    let heading = wrapped(&question.heading, usize::from(width), 0);
    let rows = u16::try_from(heading.len()).unwrap_or(u16::MAX).saturating_add(2);
    let mut surface = Surface::open(rows).map_err(failed)?;
    let mut typed = String::new();
    let style = ctx.term.style;
    let answered = loop {
        let drawn = surface.draw(|frame| {
            let area = frame.area();
            let colour = style.is_colour();
            let strong = if colour { Paint::default().add_modifier(Modifier::BOLD) } else { Paint::default() };
            let dim = if colour { Paint::default().fg(Color::DarkGray) } else { Paint::default() };
            let keys = if gives(&typed) {
                style.glyph(" · Enter give · Esc cancel · next time: ", "; Enter give, Esc cancel; next time: ")
            } else {
                style.glyph(" · Esc cancel · next time: ", "; Esc cancel; next time: ")
            };
            let mut lines: Vec<Line> =
                heading.iter().map(|row| Line::from(Span::styled(row.clone(), strong))).collect();
            lines.push(Line::from(vec![Span::styled("> ", strong), Span::raw(typed.clone())]));
            lines.push(Line::from(Span::styled(format!("{}{keys}{}<value>", question.forms, question.flag), dim)));
            frame.render_widget(Paragraph::new(lines), area);
        });
        if let Err(e) = drawn {
            break Err(failed(e));
        }
        let KeyEvent { code, modifiers, .. } = match next_key().await {
            Ok(key) => key,
            Err(e) => break Err(failed(e)),
        };
        match (code, modifiers) {
            (KeyCode::Enter, _) if gives(&typed) => break Ok(Answered::Given(typed.clone())),
            (KeyCode::Esc, _) => break Ok(Answered::Declined),
            (KeyCode::Char('c'), m) if m.contains(KeyModifiers::CONTROL) => break Ok(Answered::Declined),
            (KeyCode::Char('z'), m) if m.contains(KeyModifiers::CONTROL) => {
                if let Err(e) = surface.suspend() {
                    break Err(failed(e));
                }
            }
            (KeyCode::Backspace, _) => {
                typed.pop();
            }
            (KeyCode::Char(c), m) if !m.contains(KeyModifiers::CONTROL) => typed.push(c),
            _ => {}
        }
    };
    surface.close().map_err(failed)?;
    answered
}

/// Whether Enter gives what was typed: something was. Enter is offered only
/// then.
fn gives(typed: &str) -> bool {
    !typed.is_empty()
}

/// Say why what was typed is not taken, before the question is asked again.
pub fn say_retry(ctx: &Ctx, why: &str) {
    eprintln!("{} {why}", ctx.term.style.warning("not taken:"));
}

/// Where nobody can be asked: the command fails naming the choices and the
/// flag that gives one. Under `--json` each is a `choice` record first.
pub fn named(ctx: &Ctx, question: &Question, choices: &[Choice]) -> CliError {
    named_with(ctx, question, choices, &format!("give one with {}<value>", question.flag))
}

/// The same, where something else than the flag is what to do next.
pub fn named_with(ctx: &Ctx, question: &Question, choices: &[Choice], next: &str) -> CliError {
    choice_records(ctx, question, choices);
    unasked(question, choices).hint(next)
}

/// Under `--json`, each choice as a `choice` record.
fn choice_records(ctx: &Ctx, question: &Question, choices: &[Choice]) {
    if ctx.term.json {
        for (index, choice) in choices.iter().enumerate() {
            emit_record(&serde_json::json!({
                "type": "choice",
                "of": question.what,
                "flag": question.flag,
                "index": index + 1,
                "value": choice.value,
                "label": choice.label,
                "detail": choice.detail,
                "urn": choice.urn,
            }));
        }
    }
}

/// Where nobody can be asked for a step option that takes one of a few
/// values: the command fails saying what the option is for, with the values.
pub fn named_option(ctx: &Ctx, option: &OpenOption, flag: &str, choices: &[Choice]) -> CliError {
    let question = Question::option(option, flag);
    choice_records(ctx, &question, choices);
    option_unasked(option, &question, choices)
}

/// That refusal: what the option is for, and the values it takes.
fn option_unasked(option: &OpenOption, question: &Question, choices: &[Choice]) -> CliError {
    listed(option.asks(), question, choices).hint(format!("give one with {}<value>", question.flag))
}

/// The choices nobody could be asked to make.
fn unasked(question: &Question, choices: &[Choice]) -> Unhinted {
    listed(format!("{} options for {}, and nobody to ask", choices.len(), question.what), question, choices)
}

/// `problem`, and under it the choices, as many as are shown.
fn listed(problem: String, question: &Question, choices: &[Choice]) -> Unhinted {
    const SHOWN: usize = 12;
    let mut error = CliError::usage(problem);
    for choice in choices.iter().take(SHOWN) {
        let detail = if choice.detail.is_empty() { String::new() } else { format!("  {}", choice.detail) };
        error = error.context(format!("{}{}{detail}", question.flag, super::shell_word(&choice.value)));
    }
    if choices.len() > SHOWN {
        error = error.context(format!("… and {} more", choices.len() - SHOWN));
    }
    error
}

/// Where nobody can be asked: the command fails naming the value it needs and
/// the flag that gives it. Under `--json` it is a `choice` record first, with
/// no options.
pub fn named_value(ctx: &Ctx, question: &ValueQuestion) -> CliError {
    if ctx.term.json {
        emit_record(&serde_json::json!({
            "type": "choice", "of": question.what, "flag": question.flag, "forms": question.forms, "value": null,
        }));
    }
    CliError::usage(question.lacking.clone())
        .hint(format!("give it: {}<value>, where the value is {}", question.flag, question.forms))
}

impl ValueQuestion {
    /// A question about `what`, which nothing on the line gives.
    fn about(what: String, flag: String, forms: String) -> Self {
        ValueQuestion {
            heading: format!("A value for {what}"),
            lacking: format!("{what} is given nothing, and nobody to ask"),
            what,
            flag,
            forms,
        }
    }

    /// What `-` holds.
    pub fn stdin_type() -> Self {
        Self::about(
            "what - holds".into(),
            "--from ".into(),
            "a media type: an alias, an extension or a media URN".into(),
        )
    }

    /// A value for an input of a machine, by its name.
    pub fn input(name: &str, media: &str) -> Self {
        Self::about(
            format!("the input {name} ({media})"),
            format!("--input {name}="),
            "@<file>, - for stdin, or text".into(),
        )
    }

    /// A value for a step option a machine leaves to the run: which
    /// capability needs it, and what the capability says it is for.
    pub fn option(option: &OpenOption, flag: &str) -> CliResult<Self> {
        let media = option_media(option)?;
        let asks = option.asks();
        let read = "@<file> to read it from a file";
        Ok(ValueQuestion {
            lacking: asks.clone(),
            heading: asks,
            what: format!("the option {} of {}", option.name, option.cap),
            flag: format!("--arg {flag}="),
            forms: match kind_of_value(&media) {
                Some((kind, _)) => format!("{kind}, or {read}"),
                None => read.to_string(),
            },
        })
    }
}

/// What stands for the value of a step option where `--arg` is shown giving
/// it: `<text>`, `<number>`, and `<value>` for one of a few that are listed.
pub fn stands_for(option: &OpenOption) -> CliResult<&'static str> {
    if option.allowed.is_some() {
        return Ok("<value>");
    }
    Ok(kind_of_value(&option_media(option)?).map_or("@<file>", |(_, stands)| stands))
}

/// The type of a step option.
fn option_media(option: &OpenOption) -> CliResult<MediaUrn> {
    MediaUrn::from_string(&option.media_urn)
        .map_err(|e| CliError::failed(format!("the type of the option {} could not be read", option.name)).context(e.to_string()).ours())
}

/// What a person types for a value of the type `media`, in words and as it
/// stands on a line: `a number`, `<number>`. `None` for one that is not typed,
/// and only a file holds.
fn kind_of_value(media: &MediaUrn) -> Option<(&'static str, &'static str)> {
    if media.is_bool() {
        Some(("true or false", "<true|false>"))
    } else if media.is_numeric() {
        Some(("a number", "<number>"))
    } else if media.is_json() {
        Some(("JSON", "<json>"))
    } else if media.exact_value("enc").is_some() {
        Some(("text", "<text>"))
    } else {
        None
    }
}

/// What the picker's rows show: an option, or the row that lists the rest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Row {
    Option(usize),
    More { n: usize, counted: &'static str },
}

/// The rows a picker shows: every option that matches what was typed; with
/// nothing typed, those listed at once and the row that lists the rest, until
/// it is taken (`all`).
fn rows_of(question: &Question, choices: &[Choice], filter: &str, all: bool) -> Vec<Row> {
    let matching = choices.iter().enumerate().filter(|(_, c)| matches(filter, c)).map(|(i, _)| Row::Option(i));
    match question.first {
        Some(first) if first < choices.len() && filter.trim().is_empty() && !all => {
            matching.take(first).chain([Row::More { n: choices.len() - first, counted: question.counted }]).collect()
        }
        _ => matching.collect(),
    }
}

/// Draw the picker, and take the answer.
async fn picker(question: &Question, choices: &[Choice], show_urn: bool, style: super::term::Style) -> CliResult<Answered<usize>> {
    let failed = |e: std::io::Error| undrawn("the picker could not be drawn", &e, &question.flag);
    let width = crossterm::terminal::size().map_err(failed)?.0;
    let mut filter = String::new();
    let mut all = false;
    let mut selected = 0usize;
    let every: Vec<Row> = (0..choices.len()).map(Row::Option).collect();
    let height = picker_height(question, choices, &every, show_urn, style, width);
    let mut surface = Surface::open(height).map_err(failed)?;
    let answered = loop {
        let rows = rows_of(question, choices, &filter, all);
        selected = selected.min(rows.len().saturating_sub(1));
        let height = surface.height();
        let drawn = surface.draw(|frame| {
            let area = frame.area();
            let lines = picker_lines(question, choices, &rows, &filter, selected, show_urn, style, area.width, height);
            frame.render_widget(Paragraph::new(lines), area);
        });
        if let Err(e) = drawn {
            break Err(failed(e));
        }
        let KeyEvent { code, modifiers, .. } = match next_key().await {
            Ok(key) => key,
            Err(e) => break Err(failed(e)),
        };
        match (code, modifiers) {
            (KeyCode::Enter, _) => match rows.get(selected) {
                Some(Row::Option(index)) => break Ok(Answered::Given(*index)),
                // The rest are listed where the row was: the first of them is
                // where the person is.
                Some(Row::More { .. }) => all = true,
                None => continue,
            },
            (KeyCode::Esc, _) => break Ok(Answered::Declined),
            (KeyCode::Char('c'), m) if m.contains(KeyModifiers::CONTROL) => break Ok(Answered::Declined),
            (KeyCode::Char('z'), m) if m.contains(KeyModifiers::CONTROL) => {
                if let Err(e) = surface.suspend() {
                    break Err(failed(e));
                }
            }
            (KeyCode::Up, _) => selected = up(selected),
            (KeyCode::Down, _) => selected = down(selected, rows.len()),
            (KeyCode::Backspace, _) => {
                filter.pop();
                selected = 0;
            }
            (KeyCode::Char(c), m) if !m.contains(KeyModifiers::CONTROL) => {
                filter.push(c);
                selected = 0;
            }
            _ => {}
        }
    };
    // What the command prints next starts on the row the picker began on.
    surface.close().map_err(failed)?;
    answered
}

/// The row ↑ moves to from `selected`.
fn up(selected: usize) -> usize {
    selected.saturating_sub(1)
}

/// The row ↓ moves to from `selected`, among `rows` of them.
fn down(selected: usize, rows: usize) -> usize {
    (selected + 1).min(rows.saturating_sub(1))
}

/// The picker's keys that do something, `rows` what it lists and `selected`
/// the one among them Enter takes: ↑ and ↓ where they move, Enter while a row
/// is there to take, as the picker's keys do them.
fn picker_keys(question: &Question, rows: &[Row], selected: usize, style: super::term::Style) -> String {
    let some_kept_back = rows.iter().any(|row| matches!(row, Row::More { .. }));
    let mut keys = vec![if question.first.is_some() && some_kept_back { "type to filter, more ways included" } else { "type to filter" }];
    match (up(selected) != selected, down(selected, rows.len()) != selected) {
        (true, true) => keys.push(style.glyph("↑↓ move", "up/down move")),
        (true, false) => keys.push(style.glyph("↑ move", "up move")),
        (false, true) => keys.push(style.glyph("↓ move", "down move")),
        (false, false) => {}
    }
    match rows.get(selected) {
        Some(Row::Option(_)) => keys.push("Enter choose"),
        Some(Row::More { .. }) => keys.push("Enter list them"),
        None => {}
    }
    keys.push("Esc cancel");
    keys.join(style.glyph(" · ", ", "))
}

/// The next key pressed. Keys are read here, between draws, and never by a
/// thread of their own: a thread left reading the terminal would take the
/// answer the surface waits for when it asks where the cursor is.
async fn next_key() -> std::io::Result<KeyEvent> {
    const EVERY: std::time::Duration = std::time::Duration::from_millis(20);
    loop {
        while crossterm::event::poll(std::time::Duration::ZERO)? {
            if let Event::Key(key) = crossterm::event::read()? {
                if key.kind == KeyEventKind::Press {
                    return Ok(key);
                }
            }
        }
        tokio::time::sleep(EVERY).await;
    }
}

/// `text` in lines of at most `width` columns, broken between words, and
/// inside one only where it is wider than a line; every line after the first
/// starts `indent` columns in. Nothing is ever left out.
fn wrapped(text: &str, width: usize, indent: usize) -> Vec<String> {
    let width = width.max(1);
    let indent = if indent < width { indent } else { 0 };
    let mut lines: Vec<String> = Vec::new();
    let mut line = String::new();
    let mut empty = true;
    for word in text.split_whitespace() {
        let mut word: Vec<char> = word.chars().collect();
        if !empty && line.chars().count() + 1 + word.len() > width {
            lines.push(std::mem::replace(&mut line, " ".repeat(indent)));
            empty = true;
        }
        if !empty {
            line.push(' ');
        }
        while line.chars().count() + word.len() > width {
            let rest = word.split_off(width - line.chars().count());
            line.extend(word);
            lines.push(std::mem::replace(&mut line, " ".repeat(indent)));
            word = rest;
        }
        line.extend(word);
        empty = false;
    }
    if !empty || lines.is_empty() {
        lines.push(line);
    }
    lines
}

/// How wide the names and what is said of them are, in `width` columns: each
/// as wide as its widest where they fit side by side, else the names in what
/// is left beside the rest, else the rest under the names.
struct Columns {
    label: usize,
    /// `None` when what is said of an option is under its name.
    detail: Option<usize>,
}

/// The columns before a name: the mark of the selected row.
const MARK: usize = 2;
/// The columns between a name and what is said of it.
const GAP: usize = 3;

fn columns(choices: &[Choice], width: usize) -> Columns {
    let room = width.saturating_sub(MARK).max(1);
    let widest = |of: fn(&Choice) -> &str| choices.iter().map(|c| of(c).chars().count()).max().unwrap_or(0);
    let (label, detail) = (widest(|c| &c.label), widest(|c| &c.detail));
    if label + GAP + detail <= room {
        Columns { label, detail: Some(detail) }
    } else if detail + GAP + room / 2 <= room {
        Columns { label: room - GAP - detail, detail: Some(detail) }
    } else {
        Columns { label: room, detail: None }
    }
}

/// One row's lines: its name and what is said of it beside each other or one
/// under the other, each line in two parts, the name's and the rest.
fn row_lines(row: Row, choices: &[Choice], columns: &Columns, show_urn: bool, style: super::term::Style) -> Vec<(String, String)> {
    let index = match row {
        Row::More { n, counted } => {
            let more = style.glyph("more ways…", "more ways...");
            return vec![(more.to_string(), format!("{}longer or less direct: {counted}{n} found", " ".repeat(GAP)))];
        }
        Row::Option(index) => index,
    };
    let choice = &choices[index];
    let names = wrapped(&choice.label, columns.label, 2);
    let mut lines: Vec<(String, String)> = match columns.detail {
        Some(width) => {
            let said = wrapped(&choice.detail, width, 0);
            (0..names.len().max(said.len()))
                .map(|k| {
                    let name = names.get(k).map_or("", String::as_str);
                    let rest = said.get(k).map_or("", String::as_str);
                    if rest.is_empty() {
                        (name.to_string(), String::new())
                    } else {
                        (format!("{name:<wide$}", wide = columns.label), format!("{}{rest}", " ".repeat(GAP)))
                    }
                })
                .collect()
        }
        None => {
            let under = columns.label.saturating_sub(MARK).max(1);
            names
                .into_iter()
                .map(|name| (name, String::new()))
                .chain(wrapped(&choice.detail, under, 0).into_iter().map(|said| (String::new(), format!("{}{said}", " ".repeat(MARK)))))
                .collect()
        }
    };
    if let (true, Some(urn)) = (show_urn, &choice.urn) {
        let width = columns.detail.map_or(columns.label, |detail| columns.label + GAP + detail).saturating_sub(MARK).max(1);
        lines.extend(wrapped(urn, width, 0).into_iter().map(|part| (String::new(), format!("{}{part}", " ".repeat(MARK)))));
    }
    lines
}

/// The rows a picker takes in a terminal `width` columns wide: its question,
/// its options and its keys, up to sixteen.
fn picker_height(question: &Question, choices: &[Choice], rows: &[Row], show_urn: bool, style: super::term::Style, width: u16) -> u16 {
    const MOST: usize = 16;
    let width = width as usize;
    let columns = columns(choices, width);
    let options: usize = rows.iter().map(|row| row_lines(*row, choices, &columns, show_urn, style).len()).sum();
    let kept_back = usize::from(question.first.is_some_and(|first| first < choices.len()));
    let around = wrapped(&question.heading, width, 0).len() + wrapped(&picker_keys(question, rows, 1, style), width, 0).len();
    (options + kept_back + around).min(MOST) as u16
}

/// Whether an option matches what was typed: every word of it appears in the
/// label, the detail or the URN, case aside.
fn matches(filter: &str, choice: &Choice) -> bool {
    let haystack = format!(
        "{} {} {}",
        choice.label.to_lowercase(),
        choice.detail.to_lowercase(),
        choice.urn.as_deref().unwrap_or("").to_lowercase()
    );
    filter
        .to_lowercase()
        .split_whitespace()
        .all(|word| haystack.contains(word))
}

#[allow(clippy::too_many_arguments)]
fn picker_lines(
    question: &Question,
    choices: &[Choice],
    rows: &[Row],
    filter: &str,
    selected: usize,
    show_urn: bool,
    style: super::term::Style,
    width: u16,
    height: u16,
) -> Vec<Line<'static>> {
    let colour = style.is_colour();
    let dim = if colour { Paint::default().fg(Color::DarkGray) } else { Paint::default() };
    let strong = if colour { Paint::default().add_modifier(Modifier::BOLD) } else { Paint::default() };
    let marked = if colour {
        Paint::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)
    } else {
        Paint::default()
    };
    let wide = width as usize;
    let mut lines: Vec<Line<'static>> = if filter.is_empty() {
        wrapped(&question.heading, wide, 0).into_iter().map(|line| Line::from(Span::styled(line, strong))).collect()
    } else {
        vec![Line::from(vec![
            Span::styled(format!("{} ", question.heading), strong),
            Span::raw(filter.to_string()),
            Span::styled(format!("  {}/{}", rows.len(), choices.len()), dim),
        ])]
    };
    let keys = wrapped(&picker_keys(question, rows, selected, style), wide, 0);
    let room = (height as usize).saturating_sub(lines.len() + keys.len()).max(1);
    let columns = columns(choices, wide);
    let blocks: Vec<Vec<(String, String)>> = rows.iter().map(|row| row_lines(*row, choices, &columns, show_urn, style)).collect();
    // The first row shown: the selected one is shown whole.
    let mut first = 0;
    while first < selected && blocks[first..=selected].iter().map(Vec::len).sum::<usize>() > room {
        first += 1;
    }
    let shown = blocks.iter().enumerate().skip(first).flat_map(|(row, block)| {
        block.iter().enumerate().map(move |(k, (name, rest))| (row, k == 0, name.clone(), rest.clone()))
    });
    for (row, opens, name, rest) in shown.take(room) {
        let mark = if row == selected && opens { style.glyph("› ", "> ") } else { "  " };
        lines.push(Line::from(vec![
            Span::styled(format!("{mark}{name}"), if row == selected { marked } else { Paint::default() }),
            Span::styled(rest, dim),
        ]));
    }
    lines.extend(keys.into_iter().map(|line| Line::from(Span::styled(line, dim))));
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn choice(label: &str, detail: &str) -> Choice {
        Choice { label: label.into(), detail: detail.into(), urn: None, value: label.into() }
    }

    // TEST20119: typing filters by every word, in the label or the detail.
    #[test]
    fn test20119_typing_filters_by_every_word() {
        let c = choice("disbind-pdf", "Extract Text from PDF Pages");
        assert!(matches("pdf pages", &c));
        assert!(matches("DISBIND", &c));
        assert!(!matches("pdf png", &c));
    }

    // TEST20274: the question of an option says which capability needs it and
    // what for in the capability's words, and how it is given; an acronym that
    // begins them keeps its capitals.
    #[test]
    fn test20274_an_option_is_asked_for_in_the_capabilitys_words() {
        let option = |description: &str, media_urn: &str| OpenOption {
            step: "summary".into(),
            name: "for".into(),
            cap: "summarize-en".into(),
            description: description.into(),
            media_urn: media_urn.into(),
            allowed: None,
            strand: 0,
            token: "t".into(),
        };
        let asked = |description: &str, media_urn: &str| {
            ValueQuestion::option(&option(description, media_urn), "for").unwrap_or_else(|e| panic!("{e}"))
        };
        let text = asked("The purpose the summary serves.", "media:criterion;enc=utf8");
        assert_eq!(text.heading, "summarize-en needs `for`: the purpose the summary serves");
        assert_eq!(text.lacking, text.heading);
        assert_eq!((text.flag.as_str(), text.forms.as_str()), ("--arg for=", "text, or @<file> to read it from a file"));
        assert_eq!(asked("JSON schema of the answer", "media:enc=utf8").heading, "summarize-en needs `for`: JSON schema of the answer");
        assert_eq!(asked("", "media:enc=utf8").heading, "summarize-en needs `for`");
        assert_eq!(asked("How many", "media:integer;numeric").forms, "a number, or @<file> to read it from a file");
        assert_eq!(asked("The picture", "media:image").forms, "@<file> to read it from a file");
    }

    // TEST20301: an option that takes one of a few values is asked for by what
    // it is for, at a terminal and where nobody can be asked, with each value
    // as --arg gives it.
    #[test]
    fn test20301_an_option_of_a_few_values_is_said_with_them() {
        let option = OpenOption {
            step: "figure".into(),
            name: "summary".into(),
            cap: "summarize-series".into(),
            description: "Which summary to take".into(),
            media_urn: "media:enc=utf8;summary-kind".into(),
            allowed: Some(vec!["last".into(), "mean".into()]),
            strand: 0,
            token: "t".into(),
        };
        let asked = Question::option(&option, "summary");
        assert_eq!(asked.heading, "summarize-series needs `summary`: which summary to take");
        let refused = option_unasked(&option, &asked, &[choice("last", ""), choice("mean", "")]);
        assert_eq!(refused.problem(), asked.heading);
        assert_eq!(refused.context(), ["--arg summary=last", "--arg summary=mean"]);
        assert_eq!(refused.hint(), Some("give one with --arg summary=<value>"));
    }

    fn question(first: Option<usize>) -> Question {
        Question { heading: "How should people.csv become yaml?".into(), what: "the way".into(), flag: String::new(), first, counted: "" }
    }

    /// The picker as it is drawn, a line a row, without colour.
    fn drawn(question: &Question, choices: &[Choice], rows: &[Row], selected: usize, width: u16, height: u16) -> Vec<String> {
        picker_lines(question, choices, rows, "", selected, false, super::super::term::Style::plain(), width, height)
            .iter()
            .map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect::<String>().trim_end().to_string())
            .collect()
    }

    // TEST20237: no row is ever cut. Whatever the width, every word of every
    // option is on the screen, and no line is wider than it.
    #[test]
    fn test20237_a_row_wraps_and_is_never_cut() {
        let choices = [
            choice("Convert CSV to YAML List of Mappings", "2 steps · recommended"),
            choice("Convert CSV to JSON Array of Objects, then Convert JSON to YAML", "3 steps · uses a model · downloads 962 MB"),
        ];
        let rows = rows_of(&question(None), &choices, "", false);
        for width in [140u16, 100, 80, 60, 40, 24] {
            let lines = drawn(&question(None), &choices, &rows, 0, width, 60);
            assert!(lines.iter().all(|line| line.chars().count() <= width as usize), "{width}: {lines:#?}");
            let words: Vec<&str> = lines.iter().flat_map(|line| line.split_whitespace()).collect();
            for word in choices.iter().flat_map(|c| c.label.split_whitespace().chain(c.detail.split_whitespace())) {
                assert!(words.contains(&word), "{width}: '{word}' is not on the screen: {lines:#?}");
            }
        }
    }

    // TEST20238: a word wider than a line is broken, not dropped.
    #[test]
    fn test20238_a_long_word_is_broken() {
        assert_eq!(wrapped("abcdefgh ij", 4, 0), ["abcd", "efgh", "ij"]);
        assert_eq!(wrapped("one two three", 7, 2), ["one two", "  three"]);
        assert_eq!(wrapped("", 10, 0), [""]);
    }

    // TEST20239: the options kept back are listed when their row is taken, or
    // when what is typed matches them.
    #[test]
    fn test20239_the_rest_are_listed_when_asked_for_or_typed_for() {
        let choices = [choice("Extract Text", "1 step"), choice("Extract Text, then Summarize", "2 steps")];
        let question = question(Some(1));
        assert_eq!(rows_of(&question, &choices, "", false), [Row::Option(0), Row::More { n: 1, counted: "" }]);
        assert_eq!(rows_of(&question, &choices, "", true), [Row::Option(0), Row::Option(1)]);
        assert_eq!(rows_of(&question, &choices, "summar", false), [Row::Option(1)]);
        let lines = drawn(&question, &choices, &rows_of(&question, &choices, "", false), 1, 100, 10);
        assert!(lines.iter().any(|line| line.contains("more ways") && line.contains("1 found")), "{lines:#?}");
        let cut = Question { counted: "more than ", ..question };
        let lines = drawn(&cut, &choices, &rows_of(&cut, &choices, "", false), 1, 100, 10);
        assert!(lines.iter().any(|line| line.contains("more than 1 found")), "a search that stopped at its limit is said: {lines:#?}");
        assert!(lines.last().is_some_and(|keys| keys.contains("Enter list them")), "{lines:#?}");
    }

    // TEST20124: a declined question ends the command as an interrupted one.
    #[test]
    fn test20124_a_declined_question_exits_130() {
        assert_eq!(declined().exit.code(), 130);
    }
}
