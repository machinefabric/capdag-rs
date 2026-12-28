//! What is wrong with a text the notation's grammar refused, in words a
//! person knows: what is missing and where, and how the statement should read
//! when that is certain.
//!
//! The grammar's own error names the rules it was trying (`expected
//! target_group`), which are nobody's words but the grammar's. Here the
//! statement that does not read is found, each sign of the notation is tried
//! at each place in it and taken away from each, and the grammar reads the
//! result: a mistake is *certain* when one sign put in at one place, or else
//! one taken away, makes the statement read, and no other such change makes it
//! say another machine. When several do, or none, what was expected is said
//! with an example, and nothing is guessed.
//!
//! Every mistake shows its line with a mark under the place, headed by
//! ` --> line:column`, which editors read the place from.

use pest::error::{ErrorVariant, InputLocation};
use pest::Parser;

use super::parser::{MachineParser, Rule};

/// How a machine is written, for a mistake whose correction is not certain.
pub const FORM: &str = "a step reads [input -> step -> output], and with more given to it [(input, option=\"value\") -> step -> output]";

/// Where the step `name` stands in `text`, a machine the grammar reads, and
/// whether the machine also gives one of its values that name.
pub fn step_named(text: &str, name: &str) -> Option<(usize, bool)> {
    use super::syntax::{parse_syntax, SyntaxStatementKind, SyntaxValue};
    let statements = parse_syntax(text).ok()?;
    let wirings: Vec<_> = statements
        .iter()
        .filter_map(|statement| match &statement.kind {
            SyntaxStatementKind::Wiring(wiring) => Some(wiring),
            _ => None,
        })
        .collect();
    let at = wirings.iter().find(|wiring| wiring.step.value == name)?.step.start;
    let a_value = wirings.iter().any(|wiring| {
        wiring.targets.iter().any(|target| target.node.value == name)
            || wiring.sources.iter().any(|source| matches!(&source.value, SyntaxValue::Node(node) if node.value == name))
    });
    Some((at, a_value))
}

/// The longest statement whose corrections are tried, in signs and words.
const TRIED: usize = 200;

/// A mistake in a machine's text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mistake {
    /// What is wrong, in one sentence.
    pub said: String,
    /// The byte of the text it is at.
    pub at: usize,
    /// The statement as it should read, when that is certain.
    pub reads: Option<String>,
    /// The whole text with that statement so written.
    pub corrected: Option<String>,
    /// How a machine is written, where the sentence does not say it already.
    pub form: Option<&'static str>,
}

impl Mistake {
    /// A mistake whose correction is not certain.
    fn uncertain(said: String, at: usize) -> Self {
        Mistake { said, at, reads: None, corrected: None, form: Some(FORM) }
    }

    /// One whose sentence says what to write.
    fn told(said: String, at: usize) -> Self {
        Mistake { form: None, ..Self::uncertain(said, at) }
    }

    /// The mistake as it is shown for `text`, the text it is in: the
    /// sentence, the line with a mark under the place, and how the statement
    /// should read, or how a machine is written.
    pub fn shown(&self, text: &str) -> String {
        let mut shown = format!("{}\n{}", self.said, place(text, self.at));
        if let Some(reads) = &self.reads {
            shown.push_str(&format!("\nit should read: {reads}"));
        } else if let Some(form) = self.form {
            shown.push_str(&format!("\n{form}"));
        }
        shown
    }
}

/// The line of `text` that holds the byte `at`, with a mark under it.
pub fn place(text: &str, at: usize) -> String {
    let (line, column) = line_column(text, at);
    let start = text[..at].rfind(['\n', '\r']).map_or(0, |end| end + 1);
    let end = text[at..].find(['\n', '\r']).map_or(text.len(), |end| at + end);
    // A tab is as wide as a terminal makes it: shown as one space, the mark
    // stands under its place.
    let shown = text[start..end].replace('\t', " ");
    let number = line.to_string();
    let margin = " ".repeat(number.len());
    format!(
        "{margin}--> {line}:{column}\n{margin} |\n{number} | {shown}\n{margin} | {}^",
        " ".repeat(column - 1)
    )
}

/// The line and column of the byte `offset` of `text`, both counted from 1,
/// the column in characters. `\r\n`, `\n` and `\r` each end a line.
pub(super) fn line_column(text: &str, offset: usize) -> (usize, usize) {
    let before = &text[..offset];
    let line_start = before.rfind(['\n', '\r']).map_or(0, |at| at + 1);
    let lines = before.matches('\n').count() + before.matches('\r').count() - before.matches("\r\n").count();
    (lines + 1, before[line_start..].chars().count() + 1)
}

/// What a piece of the text is, as far as its mistakes go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sign {
    Open(char),
    Close(char),
    Comma,
    Equals,
    Colon,
    Arrow,
    /// What was typed for an arrow: `>`, `=>`, `- >`, `→`, a typographic dash,
    /// or an arrow against the name before it.
    NearArrow,
    Word,
    /// A quoted value or a number.
    Value,
    /// A `cap:` URN, which runs to the end of its statement.
    Cap,
    Other,
}

#[derive(Debug, Clone, Copy)]
struct Token {
    sign: Sign,
    start: usize,
    end: usize,
}

fn is_dash(c: char) -> bool {
    matches!(c, '-' | '\u{2010}'..='\u{2015}' | '\u{2212}')
}

/// The text's pieces, in order, whatever it says: nothing is refused here.
/// Every quoted value in it is closed (`quoted_fault` has seen to it).
fn tokens(text: &str) -> Vec<Token> {
    let mut found = Vec::new();
    let mut at = 0;
    while let Some(c) = text[at..].chars().next() {
        let rest = &text[at..];
        if c.is_whitespace() {
            at += c.len_utf8();
            continue;
        }
        let (sign, length) = match c {
            '(' | '[' | '{' => (Sign::Open(c), 1),
            ')' | ']' | '}' => (Sign::Close(c), 1),
            ',' => (Sign::Comma, 1),
            ':' => (Sign::Colon, 1),
            '=' if rest[1..].starts_with('>') => (Sign::NearArrow, 2),
            '=' => (Sign::Equals, 1),
            '>' => (Sign::NearArrow, 1),
            '\u{2192}' | '\u{27F6}' | '\u{21D2}' | '\u{279C}' => (Sign::NearArrow, c.len_utf8()),
            '"' => (Sign::Value, quoted_length(rest)),
            '-' if rest[1..].starts_with(|d: char| d.is_ascii_digit()) => (Sign::Value, 1 + number_length(&rest[1..])),
            _ if is_dash(c) => dashes(rest),
            _ if c.is_ascii_digit() => (Sign::Value, number_length(rest)),
            _ if c.is_ascii_alphabetic() || c == '_' => word(rest),
            _ => (Sign::Other, c.len_utf8()),
        };
        // A name may end in dashes, so the grammar reads an arrow against a
        // name as the name's.
        let against_a_name = found.last().is_some_and(|before: &Token| before.sign == Sign::Word && before.end == at);
        let sign = if sign == Sign::Arrow && against_a_name { Sign::NearArrow } else { sign };
        found.push(Token { sign, start: at, end: at + length });
        at += length;
    }
    found
}

/// The length of the quoted value `rest` begins with, its quotes included.
fn quoted_length(rest: &str) -> usize {
    let mut escaped = false;
    for (offset, c) in rest.char_indices().skip(1) {
        match c {
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            '"' => return offset + 1,
            _ => {}
        }
    }
    rest.len()
}

fn number_length(rest: &str) -> usize {
    rest.find(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '_')).unwrap_or(rest.len())
}

/// Dashes: an arrow when a `>` follows them at once and all are `-`, and
/// otherwise what was typed for one.
fn dashes(rest: &str) -> (Sign, usize) {
    let run = rest.find(|c: char| !is_dash(c)).unwrap_or(rest.len());
    let after = &rest[run..];
    let space = after.len() - after.trim_start_matches([' ', '\t']).len();
    if !after[space..].starts_with('>') {
        return (Sign::NearArrow, run);
    }
    let plain = space == 0 && rest[..run].chars().all(|c| c == '-');
    (if plain { Sign::Arrow } else { Sign::NearArrow }, run + space + 1)
}

/// A name, or a `cap:` URN. A name may hold dashes, so `a->b` begins with the
/// name `a-`: the dashes before a `>` are left to the arrow.
fn word(rest: &str) -> (Sign, usize) {
    let end = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
        .unwrap_or(rest.len());
    if &rest[..end] == "cap" && rest[end..].starts_with(':') {
        return (Sign::Cap, urn_length(rest));
    }
    if rest[end..].starts_with('>') {
        return (Sign::Word, rest[..end].trim_end_matches('-').len());
    }
    (Sign::Word, end)
}

/// A URN runs to the `]` or the line end that is outside its quoted values.
fn urn_length(rest: &str) -> usize {
    let mut at = 0;
    while let Some(c) = rest[at..].chars().next() {
        match c {
            ']' | '\n' | '\r' => break,
            '"' => at += quoted_length(&rest[at..]),
            _ => at += c.len_utf8(),
        }
    }
    rest[..at].trim_end().len()
}

/// Where each statement begins, among `tokens`.
fn statement_starts(text: &str, tokens: &[Token]) -> Vec<usize> {
    let mut starts = Vec::new();
    for (i, token) in tokens.iter().enumerate() {
        let begins = match i.checked_sub(1).map(|before| tokens[before]) {
            None => true,
            Some(before) => {
                let ended = matches!(before.sign, Sign::Word | Sign::Value | Sign::Cap | Sign::Close(_));
                let new_line = text[before.end..token.start].contains(['\n', '\r']);
                match token.sign {
                    Sign::Open('[') => ended,
                    Sign::Word | Sign::Open('(') => ended && (new_line || before.sign == Sign::Close(']')),
                    _ => false,
                }
            }
        };
        if begins {
            starts.push(i);
        }
    }
    starts
}

fn reads(text: &str) -> bool {
    MachineParser::parse(Rule::program, text).is_ok()
}

/// `text` with `sign` written before the piece `gap` of `tokens`, or after
/// the last one, and the byte it is written at.
fn with_sign(text: &str, tokens: &[Token], gap: usize, sign: &str) -> (String, usize) {
    // An opening sign stands against what it opens, and every other against
    // what is before it.
    let opens = matches!(sign, "(" | "[" | "{");
    let at = match gap.checked_sub(1) {
        Some(before) if !opens || gap == tokens.len() => tokens[before].end,
        _ => tokens[gap].start,
    };
    let written = match sign {
        "->" => " ->".to_string(),
        "," if !text[at..].starts_with(char::is_whitespace) => ", ".to_string(),
        _ => sign.to_string(),
    };
    let space = if sign == "->" && !text[at..].starts_with(char::is_whitespace) { " " } else { "" };
    (format!("{}{written}{space}{}", &text[..at], &text[at..]), at)
}

/// `text` with every near arrow written `->`.
fn with_arrows(text: &str, tokens: &[Token]) -> String {
    let mut out = String::with_capacity(text.len() + 4);
    let mut from = 0;
    for token in tokens.iter().filter(|token| token.sign == Sign::NearArrow) {
        out.push_str(&text[from..token.start]);
        if !out.is_empty() && !out.ends_with(char::is_whitespace) {
            out.push(' ');
        }
        out.push_str("->");
        if text[token.end..].starts_with(|c: char| !c.is_whitespace()) {
            out.push(' ');
        }
        from = token.end;
    }
    out.push_str(&text[from..]);
    out
}

/// One change that makes a statement read.
struct Correction {
    said: String,
    at: usize,
    reads: String,
    sign: &'static str,
}

/// A sign as it is said to be expected.
fn a_sign(sign: &str) -> String {
    match sign {
        "->" => "an arrow, ->,".to_string(),
        "," => "a ,".to_string(),
        "=" => "an =".to_string(),
        other => format!("a {other}"),
    }
}

/// The first piece at or after the byte `at`, as it stands in the text.
fn piece_from<'t>(text: &'t str, tokens: &[Token], at: usize) -> Option<&'t str> {
    tokens.iter().find(|token| token.start >= at).map(|token| &text[token.start..token.end])
}

/// The last piece that ends at or before the byte `at`.
fn piece_before<'t>(text: &'t str, tokens: &[Token], at: usize) -> Option<&'t str> {
    tokens.iter().rev().find(|token| token.end <= at).map(|token| &text[token.start..token.end])
}

/// What stands at the byte `at`, where `wanted` was expected.
fn stands_for(text: &str, tokens: &[Token], at: usize, wanted: &str) -> String {
    match piece_from(text, tokens, at) {
        Some(piece) => format!("`{piece}` stands where {wanted} was expected"),
        None => format!("the machine ends where {wanted} was expected"),
    }
}

/// Every single sign that, written in at one place, makes `statement` read.
fn missing_signs(statement: &str, tokens: &[Token]) -> Vec<Correction> {
    let mut found = Vec::new();
    for sign in ["->", ")", "(", "]", "[", "}", "{", ",", "="] {
        for gap in 0..=tokens.len() {
            let (text, at) = with_sign(statement, tokens, gap, sign);
            if reads(&text) {
                found.push(Correction { said: missing(statement, tokens, sign, at), at, reads: text, sign });
            }
        }
    }
    found
}

/// What is said of a `sign` missing at the byte `at`: with what it was to
/// close or open, or what it was to stand between.
fn missing(text: &str, tokens: &[Token], sign: &str, at: usize) -> String {
    let pair = [('(', ')'), ('[', ']'), ('{', '}')];
    let lead = format!("the machine is missing {}", if sign == "->" { "an arrow, ->".to_string() } else { a_sign(sign) });
    let mut signs = sign.chars();
    let one = signs.next().filter(|_| signs.next().is_none());
    if let Some((open, _)) = pair.iter().find(|(_, close)| Some(*close) == one) {
        // The one left open: closed ones are passed over.
        let mut closed = 0;
        for (i, token) in tokens.iter().enumerate().rev().filter(|(_, token)| token.end <= at) {
            if token.sign == Sign::Close(one.expect("a bracket is one sign")) {
                closed += 1;
            } else if token.sign == Sign::Open(*open) {
                if closed == 0 {
                    return match tokens.get(i + 1).filter(|next| next.start < at) {
                        Some(next) => format!("{lead}: the {open} before `{}` is not closed", &text[next.start..next.end]),
                        None => format!("{lead}: the {open} is not closed"),
                    };
                }
                closed -= 1;
            }
        }
        return lead;
    }
    if let Some((open, close)) = pair.iter().find(|(open, _)| Some(*open) == one) {
        let mut opened = 0;
        for (i, token) in tokens.iter().enumerate().filter(|(_, token)| token.start >= at) {
            if token.sign == Sign::Open(*open) {
                opened += 1;
            } else if token.sign == Sign::Close(*close) {
                if opened == 0 {
                    return match i.checked_sub(1).map(|before| tokens[before]) {
                        Some(before) => format!("{lead}: the {close} after `{}` closes nothing", &text[before.start..before.end]),
                        None => format!("{lead}: the {close} closes nothing"),
                    };
                }
                opened -= 1;
            }
        }
        return lead;
    }
    match (piece_before(text, tokens, at), piece_from(text, tokens, at)) {
        (Some(before), Some(after)) => {
            let comma = if sign == "->" { "," } else { "" };
            format!("{lead}{comma} between `{before}` and `{after}`")
        }
        _ => lead,
    }
}

/// Every single sign that, taken out, makes `statement` read. Two signs side
/// by side of which either may go are one correction.
fn needless_signs(statement: &str, tokens: &[Token]) -> Vec<Correction> {
    let mut found: Vec<Correction> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for token in tokens {
        if matches!(token.sign, Sign::Word | Sign::Value | Sign::Cap) {
            continue;
        }
        let before = &statement[..token.start];
        let after = &statement[token.end..];
        let after = if before.ends_with(char::is_whitespace) { after.trim_start_matches(' ') } else { after };
        let text = format!("{before}{after}").trim().to_string();
        let same: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
        if reads(&text) && !seen.contains(&same) {
            seen.push(same);
            let sign = &statement[token.start..token.end];
            let said = match piece_before(statement, tokens, token.start) {
                Some(before) => format!("the machine has a {sign} too many, after `{before}`"),
                None => format!("the machine has a {sign} too many"),
            };
            found.push(Correction { said, at: token.start, reads: text, sign: "" });
        }
    }
    found
}

/// Whether two texts the grammar reads say the same machine, wherever their
/// parts stand and whichever brackets are around them.
fn same_machine(one: &str, other: &str) -> bool {
    use super::syntax::{parse_syntax, SyntaxStatementKind, SyntaxValue};
    let (Ok(one), Ok(other)) = (parse_syntax(one), parse_syntax(other)) else { return false };
    let name = |name: &Option<super::syntax::Spanned<String>>| name.as_ref().map(|name| name.value.clone());
    one.len() == other.len()
        && one.iter().zip(&other).all(|(one, other)| match (&one.kind, &other.kind) {
            (
                SyntaxStatementKind::CapHeader { alias: a, cap_urn: one },
                SyntaxStatementKind::CapHeader { alias: b, cap_urn: other },
            ) => a.value == b.value && one.value == other.value,
            (
                SyntaxStatementKind::MachineHeader { alias: a, reference: one },
                SyntaxStatementKind::MachineHeader { alias: b, reference: other },
            ) => a.value == b.value && one.value == other.value,
            (SyntaxStatementKind::Wiring(a), SyntaxStatementKind::Wiring(b)) => {
                a.step.value == b.step.value
                    && a.policy == b.policy
                    && a.sources.len() == b.sources.len()
                    && a.sources.iter().zip(&b.sources).all(|(a, b)| {
                        name(&a.name) == name(&b.name)
                            && match (&a.value, &b.value) {
                                (SyntaxValue::Node(a), SyntaxValue::Node(b)) => a.value == b.value,
                                (SyntaxValue::Constant(a), SyntaxValue::Constant(b)) => a.value == b.value,
                                _ => false,
                            }
                    })
                    && a.targets.len() == b.targets.len()
                    && a.targets.iter().zip(&b.targets).all(|(a, b)| name(&a.name) == name(&b.name) && a.node.value == b.node.value)
            }
            _ => false,
        })
}

/// Whether the statement is steps in a row: `a -> f -> b -> g -> c`.
fn is_chain(tokens: &[Token]) -> bool {
    let inner: Vec<&Token> = tokens.iter().filter(|t| !matches!(t.sign, Sign::Open('[') | Sign::Close(']'))).collect();
    inner.len() >= 7
        && inner.len() % 2 == 1
        && inner.iter().enumerate().all(|(i, t)| t.sign == if i % 2 == 0 { Sign::Word } else { Sign::Arrow })
}

/// What is wrong with the one statement `statement`, which does not read. The
/// places it gives are in the statement.
fn in_statement(statement: &str) -> Mistake {
    let pieces = tokens(statement);
    let certain = |correction: Correction| Mistake {
        said: correction.said,
        at: correction.at,
        reads: Some(correction.reads.clone()),
        corrected: Some(correction.reads),
        form: None,
    };

    if let Some(near) = pieces.iter().find(|token| token.sign == Sign::NearArrow) {
        let said = match &statement[near.start..near.end] {
            "->" => "an arrow in a machine has a space before it, or its - is read as the name's".to_string(),
            typed => format!("an arrow in a machine is written ->, not {typed}"),
        };
        let text = with_arrows(statement, &pieces);
        return if reads(&text) {
            certain(Correction { said, at: near.start, reads: text, sign: "->" })
        } else {
            Mistake::told(said, near.start)
        };
    }
    if let Some(pair) = pieces.windows(2).find(|pair| pair[0].sign == Sign::Arrow && pair[1].sign == Sign::Cap) {
        return Mistake::told(
            "a step of a machine is written by its name, not by a cap: URN: name the URN first, [name cap:…], and write the name here".to_string(),
            pair[1].start,
        );
    }
    if is_chain(&pieces) {
        let third = pieces.iter().filter(|token| token.sign == Sign::Arrow).nth(2).expect("a chain has three arrows");
        return Mistake::told(
            "each step of a machine is written on its own, from the name the step before gave: [a -> first -> b][b -> second -> c]".to_string(),
            third.start,
        );
    }
    if pieces.len() <= TRIED {
        let mut missing = missing_signs(statement, &pieces);
        let mut needless = needless_signs(statement, &pieces);
        if missing.len() == 1 && needless.iter().all(|other| same_machine(&missing[0].reads, &other.reads)) {
            return certain(missing.remove(0));
        }
        if let Some(first) = missing.iter().min_by_key(|correction| correction.at) {
            let mut signs: Vec<String> = Vec::new();
            for correction in missing.iter().filter(|correction| correction.at == first.at) {
                let sign = a_sign(correction.sign);
                if !signs.contains(&sign) {
                    signs.push(sign);
                }
            }
            // The mark stands under what is there instead.
            let at = pieces.iter().find(|token| token.start >= first.at).map_or(first.at, |token| token.start);
            return Mistake::uncertain(stands_for(statement, &pieces, at, &signs.join(" or ")), at);
        }
        if needless.len() == 1 {
            return certain(needless.remove(0));
        }
    }
    expected(statement)
}

/// What the grammar expected where it gave up, in the notation's own signs.
fn expected(text: &str) -> Mistake {
    let error = match MachineParser::parse(Rule::program, text) {
        Err(error) => error,
        Ok(_) => return Mistake::uncertain("a machine is steps, each [input -> step -> output]".to_string(), 0),
    };
    let at = match error.location {
        InputLocation::Pos(at) | InputLocation::Span((at, _)) => at,
    };
    let wanted = match &error.variant {
        ErrorVariant::ParsingError { positives, .. } => positives.as_slice(),
        ErrorVariant::CustomError { .. } => &[],
    };
    let any = |rules: &[Rule]| rules.iter().any(|rule| wanted.contains(rule));
    let sought = if any(&[Rule::arrow]) {
        "an arrow, ->,"
    } else if any(&[Rule::string]) && !any(&[Rule::constant]) {
        "a file in quotes, as in [name machine \"other.machine\"],"
    } else if any(&[Rule::constant, Rule::number, Rule::object, Rule::array]) {
        "a name or a value (a number, true, false, or \"text\" in quotes)"
    } else if any(&[Rule::step]) {
        "the name of a step"
    } else if any(&[Rule::targets, Rule::target_group, Rule::target]) {
        "a name for what the step gives"
    } else if any(&[Rule::alias, Rule::sources, Rule::source_group, Rule::member]) {
        "a name"
    } else {
        "a step, [input -> step -> output],"
    };
    let pieces = tokens(text);
    let at = pieces.iter().find(|token| token.start >= at).map_or(at, |token| token.start);
    Mistake::uncertain(stands_for(text, &pieces, at, sought), at)
}

/// What is wrong with `text`, or `None` when the grammar reads it: a quoted
/// value first, whose missing quote hides everything after it, then the first
/// statement that does not read by itself.
pub fn find(text: &str) -> Option<Mistake> {
    let error = MachineParser::parse(Rule::program, text).err()?;
    let gave_up = match error.location {
        InputLocation::Pos(at) | InputLocation::Span((at, _)) => at,
    };
    if let Some((said, at)) = quoted_fault(text, gave_up) {
        return Some(Mistake::told(said, at));
    }
    let pieces = tokens(text);
    let starts = statement_starts(text, &pieces);
    for (i, &start) in starts.iter().enumerate() {
        let from = pieces[start].start;
        let last = starts.get(i + 1).copied().unwrap_or(pieces.len()) - 1;
        let statement = &text[from..pieces[last].end];
        if reads(statement) {
            continue;
        }
        let mut mistake = in_statement(statement);
        mistake.at += from;
        // The text is right only when nothing else in it is wrong.
        mistake.corrected = mistake
            .reads
            .as_ref()
            .map(|fixed| format!("{}{fixed}{}", &text[..from], &text[pieces[last].end..]))
            .filter(|fixed| super::syntax::parse_syntax(fixed).is_ok());
        return Some(mistake);
    }
    Some(expected(text))
}

/// What is wrong with the quoted values of a text the grammar refused, having
/// given up at the byte `position`, or `None` when nothing is.
///
/// Every quote in machine notation opens a quoted value, a JSON string or a
/// cap URN's quoted value, which ends at the next quote no backslash escapes.
/// A value still open where the text ends is never closed, and no reading of
/// the text can close it, so it is named wherever the grammar gave up. A
/// closed one the grammar gave up in holds what a JSON string cannot: a raw
/// control character, a line break the likeliest. The grammar's own error
/// says only which token it expected where it gave up, so a refusal says this
/// instead.
fn quoted_fault(text: &str, position: usize) -> Option<(String, usize)> {
    let mut opened: Option<usize> = None;
    let mut escaped = false;
    for (offset, c) in text.char_indices() {
        match opened {
            None if c == '"' => opened = Some(offset),
            None => {}
            Some(_) if escaped => escaped = false,
            Some(_) if c == '\\' => escaped = true,
            Some(start) if c == '"' => {
                if (start..=offset).contains(&position) {
                    return control_fault(text, start, offset);
                }
                opened = None;
            }
            Some(_) => {}
        }
    }
    let start = opened?;
    let (line, column) = line_column(text, start);
    Some((format!("the quote opened at line {line}, column {column} is not closed"), start))
}

/// What the quoted value from the quote at byte `opened` to the one at byte
/// `closed` holds that a quoted value writes as an escape, or `None` when it
/// holds none.
fn control_fault(text: &str, opened: usize, closed: usize) -> Option<(String, usize)> {
    let c = text[opened + 1..closed].chars().find(|c| (*c as u32) < 0x20)?;
    let (held, escape) = match c {
        '\n' | '\r' => ("a line break".to_string(), "\\n".to_string()),
        '\t' => ("a tab".to_string(), "\\t".to_string()),
        other => (
            format!("the control character U+{:04X}", other as u32),
            format!("\\u{:04x}", other as u32),
        ),
    };
    let (line, column) = line_column(text, opened);
    Some((
        format!("the quoted value opened at line {line}, column {column} holds {held}, which a quoted value writes as {escape}"),
        opened,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine::syntax::parse_syntax;

    fn mistake(text: &str) -> Mistake {
        find(text).unwrap_or_else(|| panic!("{text:?} must not read"))
    }

    // TEST20268: a mistake that one sign puts right is said with that sign,
    // where it goes and what it closes or stands between, and the text as it
    // should be; the text around the statement it is in stays as it is.
    #[test]
    fn test20268_a_mistake_one_sign_puts_right_is_said_with_the_line_as_it_should_read() {
        for (text, said, column, corrected) in [
            (
                "[(notes, for=\"the team\" -> summarize-en -> summary]",
                "the machine is missing a ): the ( before `notes` is not closed",
                24,
                "[(notes, for=\"the team\") -> summarize-en -> summary]",
            ),
            ("[a -> f -> (b]", "the machine is missing a ): the ( before `b` is not closed", 14, "[a -> f -> (b)]"),
            ("[a -> f -> b", "the machine is missing a ]: the [ before `a` is not closed", 13, "[a -> f -> b]"),
            ("a -> f -> b]", "the machine is missing a [: the ] after `b` closes nothing", 1, "[a -> f -> b]"),
            ("[a) -> f -> b]", "the machine is missing a (: the ) after `a` closes nothing", 2, "[(a) -> f -> b]"),
            ("[a -> f{retry=3 -> b]", "the machine is missing a }: the { before `retry` is not closed", 16, "[a -> f{retry=3} -> b]"),
            ("[a f -> b]", "the machine is missing an arrow, ->, between `a` and `f`", 3, "[a -> f -> b]"),
            ("[a -> f b]", "the machine is missing an arrow, ->, between `f` and `b`", 8, "[a -> f -> b]"),
            ("[a > f -> b]", "an arrow in a machine is written ->, not >", 4, "[a -> f -> b]"),
            ("[a => f => b]", "an arrow in a machine is written ->, not =>", 4, "[a -> f -> b]"),
            ("[a - > f → b]", "an arrow in a machine is written ->, not - >", 4, "[a -> f -> b]"),
            ("[a—>f –> b]", "an arrow in a machine is written ->, not —>", 3, "[a -> f -> b]"),
            ("[a->f -> b]", "an arrow in a machine has a space before it, or its - is read as the name's", 3, "[a -> f -> b]"),
            ("[(a,) -> f -> b]", "the machine has a , too many, after `a`", 4, "[(a) -> f -> b]"),
            ("[a -> f -> b]]", "the machine has a ] too many, after `b`", 13, "[a -> f -> b]"),
        ] {
            let found = mistake(text);
            assert_eq!(found.said, said, "{text}");
            assert_eq!(line_column(text, found.at), (1, column), "{text}");
            assert_eq!(found.corrected.as_deref(), Some(corrected), "{text}");
            assert!(parse_syntax(corrected).is_ok(), "{corrected}");
        }

        let whole = "[a -> f -> b]\n[(b, x=1 -> g -> c]\n[c -> h -> d]\n";
        let found = mistake(whole);
        assert_eq!(line_column(whole, found.at), (2, 9));
        assert_eq!(found.reads.as_deref(), Some("[(b, x=1) -> g -> c]"));
        assert_eq!(found.corrected.as_deref(), Some("[a -> f -> b]\n[(b, x=1) -> g -> c]\n[c -> h -> d]\n"));
        assert_eq!(
            found.shown(whole),
            "the machine is missing a ): the ( before `b` is not closed\n --> 2:9\n  |\n2 | [(b, x=1 -> g -> c]\n  |         ^\n\
             it should read: [(b, x=1) -> g -> c]"
        );
    }

    // TEST20269: a mistake with more than one cure, or none of one sign, is
    // said with what was expected and an example, and nothing is guessed; and
    // a text with a second mistake is not called right with the first put so.
    #[test]
    fn test20269_a_mistake_with_two_cures_is_not_guessed_at() {
        let two = mistake("[(notes tone) -> f -> s]");
        assert_eq!(two.said, "`tone` stands where a , or an = was expected");
        assert_eq!((two.reads.as_ref(), two.corrected.as_ref(), two.form), (None, None, Some(FORM)));
        assert!(two.shown("[(notes tone) -> f -> s]").ends_with(FORM));

        let words = mistake("this is not notation");
        assert_eq!((words.said.as_str(), words.at), ("`is` stands where an arrow, ->, was expected", 5));

        let chain = mistake("[a -> f -> b -> g -> c]");
        assert!(chain.said.contains("[a -> first -> b][b -> second -> c]"), "{}", chain.said);
        assert_eq!(chain.reads, None);

        let urn = mistake("[a -> cap:in=\"media:x\";f -> b]");
        assert!(urn.said.starts_with("a step of a machine is written by its name, not by a cap: URN"), "{}", urn.said);

        let twice = mistake("[(a -> f -> b]\n[(c -> g -> d]");
        assert_eq!(twice.reads.as_deref(), Some("[(a) -> f -> b]"));
        assert_eq!(twice.corrected, None);
    }

    // TEST20270: whatever single piece is taken out of a machine, what is
    // said is in no word of the grammar's, marks a place in the text, and
    // offers as the whole text only one that reads.
    #[test]
    fn test20270_no_mistake_is_said_in_the_grammars_words() {
        let whole = "[f cap:in=\"media:x\";f]\n[lib machine \"lib.machine\"]\n[(a, n=1, t=\"x\") -> f{retry=2} -> (b, more=c)]\n[b -> lib -> d]";
        assert!(find(whole).is_none(), "the machine reads as it is");
        let mut refused = 0;
        for token in tokens(whole) {
            let text = format!("{}{}", &whole[..token.start], &whole[token.end..]);
            let Some(found) = find(&text) else { continue };
            refused += 1;
            let shown = found.shown(&text);
            for word in ["machine_", "cap_urn", "_group", "named_", "alias", "wiring", "policy", "EOI", "stmt", "header", "parse error"] {
                assert!(!shown.contains(word), "{text:?}: {shown}");
            }
            let (line, column) = line_column(&text, found.at);
            assert!(shown.contains(&format!(" --> {line}:{column}\n")), "{shown}");
            if let Some(corrected) = &found.corrected {
                assert!(parse_syntax(corrected).is_ok(), "{corrected:?}");
            }
        }
        assert!(refused > 15, "{refused} pieces were missed");
    }

    // TEST20271: where a step stands is found by its name, and that the
    // machine gives a value the same name is known.
    #[test]
    fn test20271_a_step_is_found_by_its_name() {
        assert_eq!(step_named("[a -> f -> b][b -> g -> c]", "g"), Some((19, false)));
        assert_eq!(step_named("[a -> f -> b][b -> a -> c]", "a"), Some((19, true)));
        assert_eq!(step_named("[a -> f -> b]", "a"), None);
    }

    /// What a machine says, but for where its parts stand.
    fn meaning(text: &str) -> Option<Vec<String>> {
        use crate::machine::syntax::{SyntaxStatementKind, SyntaxValue};
        if !reads(text) {
            return None;
        }
        let statements = parse_syntax(text).ok()?;
        Some(
            statements
                .into_iter()
                .map(|statement| match statement.kind {
                    SyntaxStatementKind::CapHeader { alias, cap_urn } => format!("{} {}", alias.value, cap_urn.value),
                    SyntaxStatementKind::MachineHeader { alias, reference } => format!("{} machine {}", alias.value, reference.value),
                    SyntaxStatementKind::Wiring(wiring) => {
                        let sources: Vec<String> = wiring
                            .sources
                            .iter()
                            .map(|source| {
                                let value = match &source.value {
                                    SyntaxValue::Node(node) => node.value.clone(),
                                    SyntaxValue::Constant(value) => format!("constant {}", value.value),
                                };
                                format!("{:?}={value}", source.name.as_ref().map(|name| &name.value))
                            })
                            .collect();
                        let targets: Vec<String> = wiring
                            .targets
                            .iter()
                            .map(|target| format!("{:?}={}", target.name.as_ref().map(|name| &name.value), target.node.value))
                            .collect();
                        format!("{sources:?} {}{:?} {targets:?}", wiring.step.value, wiring.policy)
                    }
                })
                .collect(),
        )
    }

    /// `text` with one sign more or one less, in every way: each sign at each
    /// place outside a name, a number and a quoted value, and each sign that
    /// stands there taken away.
    fn one_sign_away(text: &str) -> Vec<String> {
        const SIGNS: [&str; 9] = ["->", "(", ")", "[", "]", "{", "}", ",", "="];
        let in_word = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '.';
        let mut free = Vec::new();
        let mut quoted = false;
        let mut before = ' ';
        for (at, c) in text.char_indices() {
            if !quoted && !(in_word(before) && in_word(c)) && !(before == '-' && c == '>') {
                free.push(at);
            }
            if c == '"' {
                quoted = !quoted;
            }
            before = c;
        }
        free.push(text.len());
        let mut near = Vec::new();
        for at in free {
            for sign in SIGNS {
                near.push(format!("{} {sign} {}", &text[..at], &text[at..]));
                if let Some(rest) = text[at..].strip_prefix(sign) {
                    near.push(format!("{} {rest}", &text[..at]));
                }
            }
        }
        near
    }

    // TEST20281: a repair is offered only when it is the one reading there is.
    // Each of three machines is broken by every sign put in and every sign
    // taken out; where a repair is offered, every other text one sign away
    // that reads says the same machine as the repair does.
    #[test]
    fn test20281_a_repair_is_offered_only_when_no_other_reading_differs() {
        for machine in [
            "[doc -> disbind-pdf -> pages]\n[(pages, for=\"the team\") -> summarize-en -> summary]",
            "[(a, n=1) -> f{retry=2} -> (b, more=c)]\n[b -> g -> d]",
            "(left, right) -> join -> all\nall -> save -> file",
        ] {
            assert!(meaning(machine).is_some(), "{machine}");
            let (mut broken, mut offered) = (0, 0);
            for text in one_sign_away(machine) {
                let Some(found) = find(&text) else { continue };
                broken += 1;
                let Some(repair) = &found.corrected else { continue };
                offered += 1;
                let said = meaning(repair).unwrap_or_else(|| panic!("{text:?} is offered {repair:?}, which does not read"));
                for other in one_sign_away(&text) {
                    if let Some(other_says) = meaning(&other) {
                        assert_eq!(other_says, said, "{text:?} is offered {repair:?}, and {other:?} reads too");
                    }
                }
            }
            assert!(broken > 0 && offered * 4 > broken, "{machine:?}: {offered} of {broken} mistakes are given a repair");
        }
    }
}
