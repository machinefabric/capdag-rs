//! Finding a capability by what it does: `capdag caps <words>`, and the
//! answer to a name nothing has — a step of a machine, a command, a type.
//!
//! How the words are read is here, and written down for a person in the CLI
//! reference (`capdag/docs/18.1-cli-reference.md`, §`capdag caps`):
//!
//! - letters and digits make a word, and case counts for nothing; `x2y` is
//!   `x to y`, as the fabric's own names are written;
//! - `a`, `the`, `of` and the like count for nothing ([`SMALL`]);
//! - two words are forms of one when they begin with the same four letters or
//!   more and each goes on with an ending of [`ENDINGS`]: summary, summaries,
//!   summarize; and a word may be left unfinished;
//! - "x to y" is from x to y.
//!
//! Which are found, and in what order, is the model's to decide
//! (`tuikit-formal/CapdagCli/Search.lean`).

use super::ctx::{self, Ctx};
use super::error::CliResult;
use super::formal::{self as f, index};
use super::names;
use capdag::fabric::registry::FabricRegistry;
use capdag::{Cap, MediaUrn};

/// Where a capability nothing provides yet is proposed.
pub const PROPOSE: &str = "https://github.com/machinefabric/capfab/issues/new?template=add-definition.yml";

/// The most offered for a name nothing has.
const OFFERED: usize = 3;

/// The words that count for nothing in a search.
const SMALL: &[&str] = &["a", "an", "the", "of", "from", "for", "in", "on", "with", "and", "or", "as", "my"];

/// What a word goes on with after its beginning, in the forms of one word.
const ENDINGS: &[&str] = &[
    "", "e", "es", "ed", "er", "ers", "or", "ors", "ing", "ings", "ion", "ions", "ation", "ations", "s", "y", "ies", "ied",
    "ize", "izes", "ized", "izer", "izing", "ise", "ises", "ised", "iser", "ising", "be", "bes", "bed", "bing", "ption", "ptions",
    "t", "ts", "ted", "ting", "sion", "sions",
];

/// The words of `text`, in order, each in small letters: `x2y` gives `x`,
/// `to`, `y`.
fn words_of(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    for word in text.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|word| !word.is_empty()) {
        let mut rest = word;
        while let Some(at) = two_between_names(rest) {
            words.push(rest[..at].to_string());
            words.push("to".to_string());
            rest = &rest[at + 1..];
        }
        words.push(rest.to_string());
    }
    words
}

/// Where the `2` of `x2y` stands: between names that each begin with two
/// letters, so not in `mp42` or `h2o`.
fn two_between_names(word: &str) -> Option<usize> {
    let begins_a_name = |text: &str| {
        let mut letters = text.chars();
        letters.next().is_some_and(char::is_alphabetic) && letters.next().is_some_and(char::is_alphabetic)
    };
    word.match_indices('2').map(|(at, _)| at).find(|&at| begins_a_name(&word[..at]) && begins_a_name(&word[at + 1..]))
}

/// Whether `word`, of a search, is `other` or a form of it.
fn is_form_of(word: &str, other: &str) -> bool {
    if word == other || (word.chars().count() >= 3 && other.starts_with(word)) {
        return true;
    }
    let shared: Vec<usize> = word
        .char_indices()
        .zip(other.char_indices())
        .take_while(|((_, a), (_, b))| a == b)
        .map(|((at, a), _)| at + a.len_utf8())
        .collect();
    // The plural of a short word: pdfs, csvs.
    if let Some(&at) = shared.last().filter(|_| shared.len() >= 3) {
        if matches!((&word[at..], &other[at..]), ("", "s") | ("s", "")) {
            return true;
        }
    }
    shared.iter().skip(3).any(|&at| ENDINGS.contains(&&word[at..]) && ENDINGS.contains(&&other[at..]))
}

fn among(word: &str, words: &[String]) -> bool {
    words.iter().any(|other| is_form_of(word, other))
}

/// What a person looks for, read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Query {
    /// Every word that counts.
    words: Vec<String>,
    /// The words before and after its last "to", when it says one and what
    /// comes after it.
    direction: Option<(Vec<String>, Vec<String>)>,
}

impl Query {
    pub fn read(text: &str) -> Self {
        let said = words_of(text);
        let counts = |words: &[String]| -> Vec<String> {
            words.iter().filter(|word| !SMALL.contains(&word.as_str()) && !is_to(word)).cloned().collect()
        };
        let direction = said
            .iter()
            .rposition(|word| is_to(word))
            .map(|at| (counts(&said[..at]), counts(&said[at + 1..])))
            .filter(|(_, to)| !to.is_empty());
        Query { words: counts(&said), direction }
    }

    /// Whether it says anything.
    pub fn is_empty(&self) -> bool {
        self.words.is_empty()
    }

    /// Whether it asks for something made of something else.
    pub fn is_directed(&self) -> bool {
        self.direction.as_ref().is_some_and(|(from, _)| !from.is_empty())
    }
}

fn is_to(word: &str) -> bool {
    word == "to" || word == "into"
}

/// What there is to find of a thing, in words.
#[derive(Debug, Clone, Default)]
pub struct Described {
    names: Vec<String>,
    takes: Vec<String>,
    gives: Vec<String>,
    title: Vec<String>,
    description: Vec<String>,
}

impl Described {
    /// A capability: its names, the short names of what it takes and gives,
    /// its title and its description.
    pub fn cap(registry: &FabricRegistry, cap: &Cap) -> CliResult<Self> {
        let kind = |media: Option<MediaUrn>| match media {
            Some(media) => type_words(registry, &media),
            None => Ok(Vec::new()),
        };
        Ok(Described {
            names: cap.aliases.iter().flat_map(|alias| words_of(alias)).filter(|word| !is_to(word)).collect(),
            takes: kind(cap.urn.in_media_urn().ok())?,
            gives: kind(cap.urn.out_media_urn().ok())?,
            title: words_of(&cap.title),
            description: cap.cap_description.as_deref().map(words_of).unwrap_or_default(),
        })
    }

    /// A thing with a name, a title and a description, which takes and gives
    /// nothing: a command.
    pub fn named(name: &str, title: &str, description: &str) -> Self {
        Described {
            names: words_of(name),
            title: words_of(title),
            description: words_of(description),
            ..Self::default()
        }
    }

    fn place(&self, word: &str) -> f::Where {
        if among(word, &self.names) || among(word, &self.takes) || among(word, &self.gives) {
            f::Where::Name
        } else if among(word, &self.title) {
            f::Where::Title
        } else if among(word, &self.description) {
            f::Where::Description
        } else {
            f::Where::Nowhere
        }
    }

    /// Where every word stands, wherever it does. In what does the reverse of
    /// a search from x to y they stand nowhere.
    fn plain(&self, query: &Query) -> lungo::List<f::Where> {
        let reversed = query.direction.as_ref().is_some_and(|(_, to)| self.reverses(to));
        f::list(query.words.iter().map(|word| if reversed { f::Where::Nowhere } else { self.place(word) }))
    }

    /// Whether it goes the other way than to `to`: it takes what is asked for,
    /// and does not give it. That it gives what there is already says nothing:
    /// what sums a text up gives a text.
    fn reverses(&self, to: &[String]) -> bool {
        let all_of = |of: &[String]| to.iter().all(|word| among(word, of));
        all_of(&self.takes) && !all_of(&self.gives)
    }

    /// Where the words stand of a search from x to y: the last before "to" is
    /// a type it takes, those after it are of what it gives, and any other
    /// stands anywhere ("extract text from a pdf to json").
    fn directed(&self, from: &[String], to: &[String]) -> lungo::List<f::Where> {
        let in_type = |word: &str, of: &[String]| if among(word, of) { f::Where::Name } else { f::Where::Nowhere };
        let (last, before) = match from.split_last() {
            Some((last, before)) => (Some(last), before),
            None => (None, from),
        };
        f::list(
            before
                .iter()
                .map(|word| self.place(word))
                .chain(last.map(|word| in_type(word, &self.takes)))
                .chain(to.iter().map(|word| in_type(word, &self.gives))),
        )
    }
}

/// The words a type is known by: its short name, its extension and format,
/// and its title.
fn type_words(registry: &FabricRegistry, media: &MediaUrn) -> CliResult<Vec<String>> {
    let mut words = words_of(&names::media(registry, media)?);
    for key in ["ext", "fmt"] {
        words.extend(media.exact_value(key).map(words_of).unwrap_or_default());
    }
    if let Ok(title) = registry.get_cached_media_title(&media.to_string()) {
        words.extend(words_of(&title));
    }
    words.retain(|word| !is_to(word));
    Ok(words)
}

/// The things `query` finds, by their place in `things`, best first.
pub fn find(query: &Query, things: &[Described]) -> Vec<usize> {
    let directed = match &query.direction {
        Some((from, to)) => things.iter().map(|thing| thing.directed(from, to)).collect(),
        None => Vec::new(),
    };
    let plain = things.iter().map(|thing| thing.plain(query));
    f::search(f::list(directed), f::list(plain)).0.iter().map(index).collect()
}

/// The words of `words` that nothing among `things` has in any form, each with
/// those of their names and titles it is a typo of: what a search that finds
/// nothing most likely meant. Empty where a word is a typo of none.
pub fn spelt(words: &[String], things: &[Described]) -> Vec<(String, Vec<String>)> {
    let known: std::collections::BTreeSet<&str> = things
        .iter()
        .flat_map(|thing| [&thing.names, &thing.title, &thing.takes, &thing.gives])
        .flatten()
        .map(String::as_str)
        .filter(|word| word.chars().count() >= 3)
        .collect();
    let mut spelt = Vec::new();
    for word in words.iter().flat_map(|text| words_of(text)).filter(|word| !SMALL.contains(&word.as_str()) && !is_to(word)) {
        if things.iter().any(|thing| thing.place(&word) != f::Where::Nowhere) {
            continue;
        }
        let near = super::line::typos_of(&word, known.iter().copied());
        if near.is_empty() {
            return Vec::new();
        }
        spelt.push((word, near));
    }
    spelt
}

/// Of the things `query` finds, those it finds best alone.
fn best(query: &Query, things: &[Described]) -> Vec<usize> {
    let of = |found: Vec<lungo::List<f::Where>>| -> Vec<usize> { f::strongest(f::list(found)).0.iter().map(index).collect() };
    let directed = match &query.direction {
        Some((from, to)) => of(things.iter().map(|thing| thing.directed(from, to)).collect()),
        None => Vec::new(),
    };
    if directed.is_empty() {
        of(things.iter().map(|thing| thing.plain(query)).collect())
    } else {
        directed
    }
}

/// The capabilities a name nothing has was most likely meant to be, by what
/// they do, by their short names: the best few, and how many more there are.
pub async fn capabilities_meant(ctx: &Ctx, registry: &FabricRegistry, name: &str) -> CliResult<(Vec<Cap>, usize)> {
    let query = Query::read(name);
    if query.is_empty() {
        return Ok((Vec::new(), 0));
    }
    let mut caps = searchable(ctx.fabric_caps(registry).await?);
    let things = caps.iter().map(|cap| Described::cap(registry, cap)).collect::<CliResult<Vec<_>>>()?;
    let mut found = best(&query, &things);
    let more = found.len().saturating_sub(OFFERED);
    found.truncate(OFFERED);
    // Taken out from the back, so a place taken moves none still to take.
    let mut taken: Vec<(usize, Cap)> = Vec::new();
    let mut from_the_back: Vec<(usize, usize)> = found.into_iter().enumerate().collect();
    from_the_back.sort_by(|a, b| b.1.cmp(&a.1));
    for (rank, at) in from_the_back {
        taken.push((rank, caps.remove(at)));
    }
    taken.sort_by_key(|(rank, _)| *rank);
    Ok((taken.into_iter().map(|(_, cap)| cap).collect(), more))
}

/// The capabilities a search looks among, by name: those a person can name,
/// but `identity`, which does nothing.
pub fn searchable(mut caps: Vec<Cap>) -> Vec<Cap> {
    caps.retain(|cap| !cap.aliases.is_empty() && cap.primary_alias() != "identity");
    caps.sort_by(|a, b| a.primary_alias().cmp(b.primary_alias()));
    caps
}

/// The short names of the types that `word`, which names none, most likely
/// means: those a capability gives (`given`) or takes.
pub async fn types_meant(registry: &FabricRegistry, word: &str, given: bool) -> CliResult<Vec<String>> {
    let query = Query::read(word);
    if query.is_empty() {
        return Ok(Vec::new());
    }
    let mut meant: Vec<String> = Vec::new();
    for cap in searchable(registry.manifest_caps().await.map_err(ctx::registry_failure)?) {
        let side = if given { cap.urn.out_media_urn() } else { cap.urn.in_media_urn() };
        let Ok(media) = side else { continue };
        let words = type_words(registry, &media)?;
        if !query.words.iter().all(|word| among(word, &words)) {
            continue;
        }
        let Some(name) = registry.display_alias_for_urn(&media.to_string()).map_err(ctx::registry_failure)? else { continue };
        if !meant.contains(&name) {
            meant.push(name);
        }
    }
    meant.sort_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)));
    meant.truncate(OFFERED);
    Ok(meant)
}

/// A command of capdag, by its words, as a search finds it.
struct CommandLine {
    path: Vec<String>,
    /// What it must be given, as its help writes it.
    wants: Vec<String>,
}

/// The commands a word that is none was most likely meant to be.
#[derive(Debug, Default)]
pub struct CommandsMeant {
    /// The words of each, and what it must be given where the line gives
    /// nothing.
    pub lines: Vec<(Vec<String>, Vec<String>)>,
    /// Whether the word is of their names or of what they are for, and not
    /// only somewhere in their help.
    pub named: bool,
}

/// The commands `word`, which is none, was most likely meant to be, by their
/// names and what their help says.
pub fn commands_meant(root: &clap::Command, word: &str) -> CommandsMeant {
    let query = Query::read(word);
    if query.is_empty() {
        return CommandsMeant::default();
    }
    let (mut lines, mut things) = (Vec::new(), Vec::new());
    commands_under(root, &mut Vec::new(), &mut lines, &mut things);
    let mut found = best(&query, &things);
    found.truncate(OFFERED);
    let named = !found.is_empty()
        && found.iter().all(|&at| query.words.iter().all(|word| matches!(things[at].place(word), f::Where::Name | f::Where::Title)));
    CommandsMeant { lines: found.into_iter().map(|at| (lines[at].path.clone(), lines[at].wants.clone())).collect(), named }
}

fn commands_under(command: &clap::Command, path: &mut Vec<String>, lines: &mut Vec<CommandLine>, things: &mut Vec<Described>) {
    for sub in command.get_subcommands().filter(|sub| !sub.is_hide_set() && sub.get_name() != "help") {
        path.push(sub.get_name().to_string());
        if sub.has_subcommands() {
            commands_under(sub, path, lines, things);
        } else {
            let help = |text: Option<&clap::builder::StyledStr>| text.map(ToString::to_string).unwrap_or_default();
            let wants = if path.as_slice() == ["run"] {
                // What it must be given is one of several things; what a
                // person who typed another word for it wants is a file made
                // into something.
                vec!["<file>".to_string(), "--to".to_string(), "<type>".to_string()]
            } else {
                sub.get_positionals()
                    .filter(|arg| arg.is_required_set())
                    .map(|arg| {
                        let name = arg.get_value_names().and_then(|names| names.first()).map_or(arg.get_id().as_str(), |name| name.as_str());
                        format!("<{}>", name.to_lowercase())
                    })
                    .collect()
            };
            things.push(Described::named(&path.join(" "), &help(sub.get_about()), &help(sub.get_after_help())));
            lines.push(CommandLine { path: path.clone(), wants });
        }
        path.pop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn thing(names: &str, takes: &str, gives: &str, title: &str, description: &str) -> Described {
        Described {
            names: words_of(names),
            takes: words_of(takes),
            gives: words_of(gives),
            title: words_of(title),
            description: words_of(description),
        }
    }

    // TEST20275: the forms of a word are one word, by its beginning and its
    // ending; words that only begin alike are not.
    #[test]
    fn test20275_the_forms_of_a_word_are_one_word() {
        for (word, other) in [
            ("summary", "summarize"),
            ("summaries", "summarize"),
            ("summarize", "summary"),
            ("transcription", "transcribe"),
            ("descriptions", "describe"),
            ("conversion", "convert"),
            ("translate", "translation"),
            ("pdfs", "pdf"),
            ("resizing", "resize"),
            ("embed", "embeddings"),
        ] {
            assert!(is_form_of(word, other), "{word} is a form of {other}");
        }
        for (word, other) in [("company", "compare"), ("textile", "text"), ("page", "pdf"), ("note", "not"), ("series", "serif"), ("to", "tone")] {
            assert!(!is_form_of(word, other), "{word} is no form of {other}");
        }
    }

    // TEST20276: a search is read as what a person means by it: `x2y` and "x
    // to y" are from x to y, and the small words count for nothing.
    #[test]
    fn test20276_a_search_is_read_as_from_x_to_y() {
        let query = |words: &[&str], direction: Option<(&[&str], &[&str])>| {
            let owned = |words: &[&str]| words.iter().map(|word| word.to_string()).collect::<Vec<_>>();
            Query { words: owned(words), direction: direction.map(|(from, to)| (owned(from), owned(to))) }
        };
        for text in ["pdf to text", "pdf2text", "PDF-to-text", "a pdf into the text"] {
            assert_eq!(Query::read(text), query(&["pdf", "text"], Some((&["pdf"], &["text"]))), "{text}");
        }
        assert_eq!(Query::read("extract text from my pdf"), query(&["extract", "text", "pdf"], None));
        assert_eq!(Query::read("mp42"), query(&["mp42"], None));
        assert_eq!(Query::read("how to"), query(&["how"], None));
        assert!(Query::read("of the").is_empty());
    }

    // TEST20277: what is found by its names comes before what is found by its
    // title, and that before what only its description says; from x to y finds
    // what takes the one and gives the other, not the other way round.
    #[test]
    fn test20277_names_come_before_titles_and_titles_before_descriptions() {
        let things = [
            thing("bind", "txt text", "pdf", "Make a Book", "Text pages become one pdf"),
            thing("disbind-pdf", "pdf", "page text", "Extract Text", ""),
            thing("read-filing", "pdf", "json", "Read a Filing", "Finds the book value"),
            thing("book-list", "json", "json", "List", ""),
        ];
        let found = |text: &str| find(&Query::read(text), &things);
        assert_eq!(found("book"), vec![3, 0, 2]);
        assert_eq!(found("pdf to text"), vec![1]);
        assert_eq!(found("text to pdf"), vec![0]);
        assert_eq!(found("extract pdf to text"), vec![1]);
        assert_eq!(found("audiobook"), Vec::<usize>::new());
        // Nothing takes a filing: the words are looked for wherever they are.
        assert_eq!(found("filing to book"), vec![2]);
        assert_eq!(best(&Query::read("book"), &things), vec![3]);
        // What does the reverse is not found, by any reading of the words.
        assert_eq!(found("json to pdf"), Vec::<usize>::new());
        assert_eq!(best(&Query::read("json2pdf"), &things), Vec::<usize>::new());
        // One side is enough: it takes a pdf and gives none, whatever its
        // other side is called.
        assert_eq!(found("filing to pdf"), Vec::<usize>::new());
    }

    // TEST20278: a word that is no command finds the commands that do it.
    #[test]
    fn test20278_a_word_that_is_no_command_finds_the_command_that_does_it() {
        use clap::CommandFactory;
        let root = super::super::Cli::command();
        let lines = |word: &str| -> Vec<String> {
            commands_meant(&root, word).lines.into_iter().map(|(path, wants)| [path, wants].concat().join(" ")).collect()
        };
        assert!(lines("list").contains(&"cartridge list".to_string()), "{:?}", lines("list"));
        assert!(lines("install").iter().any(|line| line.starts_with("cartridge install <")), "{:?}", lines("install"));
        assert_eq!(lines("convert"), vec!["run <file> --to <type>"]);
        assert_eq!(lines("zzzqqq"), Vec::<String>::new());
    }
}
