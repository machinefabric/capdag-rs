//! CLI output emission — the pipe-discipline contract of `capdag run`.
//!
//! - Exactly ONE terminal, scalar, single item, and stdout allowed for it (no
//!   `--output` given and one strand) → the item's raw bytes go to STDOUT
//!   (logs and progress are on stderr), so `capdag run summary.machine doc.pdf
//!   | wc -w` behaves like a Unix tool. When stdout is a terminal, only text
//!   goes there: a person reads it, and the bytes of a PDF or an image would
//!   be noise that can upset the terminal itself.
//! - Anything else, a value that is not text with stdout a terminal among it →
//!   each value is written as a FILE of its own in the output
//!   directory (the working directory without `--output`), named so a shell
//!   reads it without quoting:
//!   - a value is `{title}.{output}.{ext}`: `{title}` what it descends from
//!     ([`crate::orchestrator::lineage::file_title`]), the names of the inputs
//!     it was made of, as given, joined with `+`; `{output}` the name the
//!     machine's notation gives the output. An output named as an ending of
//!     its own kind of file (`m4a`; `jpg` as well as `jpeg` for a JPEG) is the
//!     ending: the value is `{title}.{output}`, unless an input of the run has
//!     that file name, which a result never takes;
//!   - the items a step gives as a sequence for what they descend from (the
//!     pages of one PDF, the answers for one CV) are a directory
//!     `{title}.{output}/` of `{k}.{ext}`, `k` from 1 padded with zeros to the
//!     width of their count, made with one item and with none. A directory
//!     never bears a file's ending: where the output is named as one (`txt`)
//!     it is `{title}/`, or `{title}-{output}/` where the run has another
//!     output to tell it from or an input has that name;
//!   - a map's one value for each file given is a file for each.
//!
//!   Where `--output` names the file itself ([`EmitOptions::file`]), the one
//!   value is that file.
//!
//!   capdag adds only `+`, `.` and `/` to what it names. Each written file's
//!   path is printed on stdout, one per line, as `--output` was given joined
//!   with the name: the name alone without `--output`; never made absolute.
//! - Two results of one invocation never share a path, whichever of its
//!   strands made them ([`WrittenPaths`]): results that would are refused
//!   before anything of them is written, naming what each was made of, and
//!   `--force` does not let one overwrite another.
//! - An existing file or directory an earlier invocation left is a hard error
//!   unless `--force`, which replaces it whole — a sequence's directory too,
//!   so no item of an earlier run stays among the new ones. A directory that
//!   holds anything but a sequence's items is no result of an earlier
//!   invocation, and is never replaced. A refused
//!   emission hands back everything it did not write, with what each item
//!   holds ([`EmitRefusal`]): the caller gives it to the person another way,
//!   and nothing a run made is thrown away.
//! - A terminal that was not produced writes nothing here: it is not an empty
//!   file. The caller says so, from the result.
//!
//! The extension derives deterministically from the terminal's media URN —
//! `ext=<v>` wins (the declared file type), else `fmt=<v>` (serialization),
//! else `enc=utf8` ⇒ `txt`, else `bin`. This is the defined naming scheme
//! of the CLI, not a fallback chain: every media URN maps to exactly one
//! name by these rules.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::orchestrator::execute_plan::{ForEachBodyCoordinate, PipelineResult, ProducedTerminal};
use crate::orchestrator::lineage::{file_title, RunLineage};
use crate::planner::MachinePlan;
use crate::urn::media_urn::MediaUrn;

/// Options for [`emit_terminals`].
pub struct EmitOptions {
    /// `--output` as the caller gave it: the directory files are written in,
    /// and what each printed path starts with. `None`: the working directory,
    /// each path printed as the name alone.
    pub output_dir: Option<PathBuf>,
    /// The name of the file the one result is written as in `output_dir`,
    /// when `--output` names a file: the scheme names none then, and a result
    /// that is not one single value is refused and handed back.
    pub file: Option<String>,
    /// Whether a result of one single value may go raw to stdout: no
    /// `--output` was given, and the run has one strand.
    pub to_stdout: bool,
    /// Overwrite what an earlier invocation left instead of hard-erroring.
    pub force: bool,
    /// Whether what is written to stdout is read on a terminal: a single
    /// result that is not text is then written as a file, not to stdout.
    pub stdout_is_terminal: bool,
    /// What the produced files are named after: what each descends from.
    pub naming: OutputNaming,
    /// The name the notation gives each output, by plan `Output` node id: the
    /// `{output}` of a produced file's name. Every terminal of the result must
    /// have one — a file is never named after a plan's internal node id,
    /// which changes whenever the machine is edited.
    pub output_names: std::collections::HashMap<String, String>,
    /// What the invocation this emission is part of has written so far, by
    /// every strand and run of it: a result is never written where another
    /// of the same invocation was.
    pub written: WrittenPaths,
}

/// What a run's files are named after: the plan it ran, the sources it gave
/// each input slot, and what each source is called.
#[derive(Debug, Clone)]
pub struct OutputNaming {
    /// The plan the result is of: what each output descends from is read
    /// from it.
    pub plan: MachinePlan,
    /// What the run gave each input slot: positions among `sources`, in the
    /// order given.
    pub slots: Vec<(String, Vec<usize>)>,
    /// What each source of the run is named, by position: a file by its name
    /// as given without its last extension, what came on stdin `stdin`, what
    /// is no file by the machine input it was given to.
    pub sources: Vec<String>,
    /// What each source of the run is, as the caller gave it — a file by its
    /// path as given — by position: what a refusal names it by.
    pub given: Vec<String>,
    /// What a result that reads no input is named: the machine file's name,
    /// or an inline machine's first step as its notation writes it.
    pub machine_name: String,
    /// The endings files have, by their kind.
    pub endings: FileEndings,
    /// Whether the plan is all of the invocation: it has no other strand,
    /// whose outputs are written beside this one's.
    pub alone: bool,
}

/// The endings files have, as the fabric's file types list them: those of one
/// kind (`jpg` and `jpeg`) together.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileEndings(Arc<Vec<Vec<String>>>);

impl FileEndings {
    /// `kinds`: the endings each kind of file has.
    pub fn new(kinds: impl IntoIterator<Item = Vec<String>>) -> Self {
        let mut kinds: Vec<Vec<String>> =
            kinds.into_iter().map(|kind| kind.iter().map(|ending| ending.to_lowercase()).collect()).collect();
        kinds.sort();
        kinds.dedup();
        Self(Arc::new(kinds))
    }

    /// Whether some kind of file ends in `name`.
    pub fn has(&self, name: &str) -> bool {
        let name = name.to_lowercase();
        self.0.iter().flatten().any(|ending| *ending == name)
    }

    /// Whether `name` is an ending of the kind of file that `ext` is one of.
    fn alike(&self, name: &str, ext: &str) -> bool {
        let (name, ext) = (name.to_lowercase(), ext.to_lowercase());
        name == ext || self.0.iter().any(|kind| kind.contains(&name) && kind.contains(&ext))
    }

    /// `name` without the file endings it ends in: what a folder is called.
    pub fn without<'a>(&self, name: &'a str) -> &'a str {
        match name.rsplit_once('.') {
            Some((stem, ending)) if !stem.is_empty() && self.has(ending) => self.without(stem),
            _ => name,
        }
    }
}

/// The top-level paths an invocation has written so far — each file, and
/// each directory of a sequence's items — with what each result was made of,
/// shared by every emission of the invocation. Its strands are emitted one at
/// a time as each ends; what an earlier one wrote is here when a later one
/// plans its paths.
#[derive(Debug, Clone, Default)]
pub struct WrittenPaths(Arc<Mutex<BTreeMap<PathBuf, String>>>);

impl WrittenPaths {
    /// An invocation that has written nothing yet.
    pub fn new() -> Self {
        Self::default()
    }

    fn held(&self) -> Result<std::sync::MutexGuard<'_, BTreeMap<PathBuf, String>>, String> {
        self.0
            .lock()
            .map_err(|_| "what this invocation has written could not be read: a strand that wrote it panicked".to_string())
    }
}

/// File extension for a terminal's media URN, per the naming scheme above.
pub fn extension_for_media(media_urn: &str) -> String {
    let Ok(parsed) = MediaUrn::from_string(media_urn) else {
        return "bin".to_string();
    };
    if let Some(ext) = parsed.exact_value("ext") {
        return ext.to_string();
    }
    if let Some(fmt) = parsed.exact_value("fmt") {
        return fmt.to_string();
    }
    if parsed.get_tag("enc").is_some() {
        return "txt".to_string();
    }
    "bin".to_string()
}

/// Whether an input of the run has the file name `name`, which no result ever
/// takes: beside the input it could only be refused, or replace it under
/// `--force`. A name is the same whatever its case, as file systems that ignore
/// case have it.
fn an_input_has(name: &str, naming: &OutputNaming) -> bool {
    naming
        .given
        .iter()
        .filter_map(|given| Path::new(given).file_name()?.to_str())
        .any(|given| given.to_lowercase() == name.to_lowercase())
}

/// The file name of one value of the output `node`, made of what `title`
/// says: `{title}.{node}.{ext}`, and `{title}.{node}` for an output named as
/// an ending of its own kind of file. That is what an input of the run may
/// itself be called (`report.txt` to `txt`): the name then keeps both.
fn value_file_name(title: &str, node: &str, ext: &str, naming: &OutputNaming) -> String {
    let short = format!("{title}.{node}");
    if naming.endings.alike(node, ext) && !an_input_has(&short, naming) {
        short
    } else {
        format!("{title}.{node}.{ext}")
    }
}

/// The name of the folder the items of the output `node` are in, made of what
/// `title` says: `{title}.{node}`, where that is no file's name. A folder never
/// bears a file's ending, so an output named as one leaves it to the title,
/// `sole` output as it is; or is told by `-` from the run's others, and from an
/// input of that name.
fn folder_name(title: &str, node: &str, sole: bool, naming: &OutputNaming) -> String {
    if !naming.endings.has(node) {
        return format!("{title}.{node}");
    }
    let bare = naming.endings.without(title);
    if sole && !an_input_has(bare, naming) {
        bare.to_string()
    } else {
        format!("{bare}-{node}")
    }
}

/// Whether the folder at `path` holds only what an emission writes in a
/// sequence's: files named by their place, `{k}.{ext}`.
fn holds_only_items(path: &Path) -> std::io::Result<bool> {
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let item = Path::new(&entry.file_name())
            .file_stem()
            .and_then(|stem| stem.to_str())
            .is_some_and(|stem| stem.bytes().all(|b| b.is_ascii_digit()));
        if !item || !entry.file_type()?.is_file() {
            return Ok(false);
        }
    }
    Ok(true)
}

/// What a refused emission leaves: why it was refused, what it wrote before,
/// and every item it did not write — the one refused and those after it —
/// with what the item holds, so the caller can give it to the person another
/// way. Nothing a run made is thrown away because it could not be written
/// where it was asked to be.
#[derive(Debug)]
pub struct EmitRefusal {
    /// Why: what could not be done, and to what.
    pub reason: String,
    /// What was written before the refusal: the plan `Output` node id and
    /// the file's path as printed, `--output` as given joined with its name.
    pub written: Vec<(String, PathBuf)>,
    /// What was not written, in the order it would have been.
    pub unsaved: Vec<UnsavedItem>,
}

/// One item a run produced and an emission did not write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnsavedItem {
    /// The plan `Output` node id it is an item of.
    pub output_node_id: String,
    /// The name it would have been written under in the output directory, by
    /// the naming scheme: `{title}.{output}/{k}.{ext}` for an item of a
    /// sequence, whose directory the caller makes where it keeps it.
    pub file_name: String,
    /// What it is.
    pub media_urn: String,
    pub content: UnsavedContent,
}

/// Where an unsaved item's bytes are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnsavedContent {
    /// In memory.
    Bytes(Vec<u8>),
    /// In a part-file the CLI's disk writer persisted, left where it is: the
    /// caller owns it now, and removes it once it has given it on.
    Part(PathBuf),
}

/// Whether an item of `media_urn` is text: it declares its text encoding
/// (`enc=`), so its bytes read as lines a person can be shown.
pub fn is_text_media(media_urn: &str) -> bool {
    MediaUrn::from_string(media_urn).is_ok_and(|parsed| parsed.get_tag("enc").is_some())
}

/// Emit a pipeline result per the pipe-discipline contract. Returns the
/// paths of the files written, as they are printed (empty when the result
/// went to stdout). `stdout` is injected so tests can capture it.
pub fn emit_terminals(
    result: &PipelineResult,
    options: &EmitOptions,
    stdout: &mut dyn Write,
) -> Result<Vec<PathBuf>, EmitRefusal> {
    Ok(emit_terminals_by_output(result, options, stdout)?
        .into_iter()
        .map(|(_, path)| path)
        .collect())
}

/// One item to emit: under which name, and where its bytes are.
struct Planned<'a> {
    output_node_id: &'a str,
    /// Its name in the output directory: what [`value_file_name`] gives a value
    /// of its own, `{title}.{output}/{k}.{ext}` for an item of a sequence.
    file_name: String,
    media_urn: &'a str,
    content: PlannedContent<'a>,
}

enum PlannedContent<'a> {
    Bytes(&'a [u8]),
    Part(&'a str),
}

impl Planned<'_> {
    fn unsaved(&self) -> UnsavedItem {
        UnsavedItem {
            output_node_id: self.output_node_id.to_string(),
            file_name: self.file_name.clone(),
            media_urn: self.media_urn.to_string(),
            content: match self.content {
                PlannedContent::Bytes(data) => UnsavedContent::Bytes(data.to_vec()),
                PlannedContent::Part(part) => UnsavedContent::Part(PathBuf::from(part)),
            },
        }
    }
}

/// What an emission writes at the top of the output directory: one value's
/// file, or the directory of a sequence's items.
struct Entry<'a> {
    /// The file's or the directory's name.
    name: String,
    /// What the result was made of, as the caller gave it: what a refusal
    /// names it by.
    from: String,
    kind: EntryKind<'a>,
}

enum EntryKind<'a> {
    File(Planned<'a>),
    /// A sequence's items, in order: none, one or many.
    Directory(Vec<Planned<'a>>),
}

impl<'a> Entry<'a> {
    fn items(&self) -> &[Planned<'a>] {
        match &self.kind {
            EntryKind::File(item) => std::slice::from_ref(item),
            EntryKind::Directory(items) => items,
        }
    }
}

/// Every item of `entries`, in order.
fn every<'e, 'a>(entries: &'e [Entry<'a>]) -> Vec<&'e Planned<'a>> {
    entries.iter().flat_map(|entry| entry.items()).collect()
}

/// The items of `entry` from `from` on, and every item of the entries after it.
fn rest_of<'e, 'a>(entry: &'e Entry<'a>, from: usize, after: &'e [Entry<'a>]) -> Vec<&'e Planned<'a>> {
    entry.items()[from..].iter().chain(every(after)).collect()
}

/// What one writer persisted of an output, or what an output holds in
/// memory: the run of a map's body it is of (none outside every map),
/// whether it is a sequence there, and its items.
struct Segment<'a> {
    coordinate: Option<&'a ForEachBodyCoordinate>,
    is_sequence: bool,
    contents: Vec<PlannedContent<'a>>,
}

fn segments_of(terminal: &ProducedTerminal) -> Vec<Segment<'_>> {
    if terminal.writer_results.is_empty() {
        return vec![Segment {
            coordinate: None,
            is_sequence: terminal.is_sequence,
            contents: terminal.items.iter().map(|item| PlannedContent::Bytes(&item.data)).collect(),
        }];
    }
    terminal
        .writer_results
        .iter()
        .map(|writer| Segment {
            coordinate: writer.body_coordinate.as_ref(),
            is_sequence: writer.is_sequence,
            contents: writer.saved_paths.iter().map(|part| PlannedContent::Part(part)).collect(),
        })
        .collect()
}

/// What a result of `sources` (positions among the run's sources) was made
/// of, as the caller gave it; the machine's name for one that reads no input.
fn made_of(sources: &[usize], naming: &OutputNaming) -> String {
    if sources.is_empty() {
        return naming.machine_name.clone();
    }
    sources.iter().map(|&at| naming.given[at].as_str()).collect::<Vec<_>>().join(" + ")
}

/// Write `item` at `path`: its bytes, or its part-file moved there.
fn put(item: &Planned<'_>, path: &Path) -> Result<(), String> {
    match item.content {
        PlannedContent::Bytes(data) => std::fs::write(path, data).map_err(|e| format!("failed to write {path:?}: {e}")),
        // A persisted part lives in the destination directory: the rename
        // is same-filesystem and never re-buffers the data.
        PlannedContent::Part(part) => {
            std::fs::rename(part, path).map_err(|e| format!("failed to move persisted result '{part}' to {path:?}: {e}"))
        }
    }
}

/// [`emit_terminals`], saying which output each written file is of: the
/// plan `Output` node id and the file's path as printed, in the order they
/// were written. Empty when the result went to stdout.
pub fn emit_terminals_by_output(
    result: &PipelineResult,
    options: &EmitOptions,
    stdout: &mut dyn Write,
) -> Result<Vec<(String, PathBuf)>, EmitRefusal> {
    let refused = |reason: String, written: Vec<(String, PathBuf)>, rest: &[&Planned<'_>]| EmitRefusal {
        reason,
        written,
        unsaved: rest.iter().map(|item| item.unsaved()).collect(),
    };
    let produced: Vec<&ProducedTerminal> = result
        .terminals
        .iter()
        .filter_map(|terminal| terminal.produced())
        .collect();
    let naming = &options.naming;
    if naming.given.len() != naming.sources.len() {
        return Err(EmitRefusal {
            reason: format!(
                "the run names {} sources and says how {} of them were given",
                naming.sources.len(),
                naming.given.len()
            ),
            written: Vec::new(),
            unsaved: Vec::new(),
        });
    }
    // Every result, under the name the scheme gives it, in the order it is
    // written: in memory, or a persisted part-file (the CLI's disk writer,
    // L16). An output with no name is planned under its node id, and refused
    // below if it is to be a file: a file is never named after a plan's
    // internal node id.
    let source_ids: Vec<String> = (0..naming.sources.len()).map(|at| at.to_string()).collect();
    let lineage = RunLineage::new(&naming.plan, &naming.slots, &source_ids);
    let mut entries: Vec<Entry<'_>> = Vec::new();
    let sole = naming.alone && options.output_names.len() == 1;
    let mut unnamed: Option<&str> = None;
    // What the items descend from that could not be told: the run and its
    // plan disagree, and its items are handed back under their place.
    let mut untold: Option<String> = None;
    for terminal in &produced {
        let ext = extension_for_media(&terminal.media_urn);
        let node = match options.output_names.get(&terminal.output_node_id) {
            Some(node) => node.as_str(),
            None => {
                unnamed.get_or_insert(&terminal.output_node_id);
                terminal.output_node_id.as_str()
            }
        };
        let segments = segments_of(terminal);
        let told: Result<Vec<Vec<usize>>, String> = match &lineage {
            Ok(lineage) => segments
                .iter()
                .map(|segment| {
                    lineage.sources_of(&terminal.output_node_id, segment.coordinate).map(|ids| {
                        ids.iter().map(|id| id.parse::<usize>().expect("a source id is its position")).collect()
                    })
                })
                .collect(),
            Err(reason) => Err(reason.clone()),
        };
        let lineages = match told {
            Ok(lineages) => lineages,
            Err(reason) => {
                untold.get_or_insert(reason);
                for (index, content) in segments.into_iter().flat_map(|segment| segment.contents).enumerate() {
                    let name = format!("{}.{index}", terminal.output_node_id);
                    entries.push(Entry {
                        name: name.clone(),
                        from: String::new(),
                        kind: EntryKind::File(Planned {
                            output_node_id: &terminal.output_node_id,
                            file_name: name,
                            media_urn: &terminal.media_urn,
                            content,
                        }),
                    });
                }
                continue;
            }
        };
        // What the output writes for each thing it descends from, in the
        // order met: a value is a file. A sequence is a directory of its
        // items — unless every run of a map over the files given gave one
        // value of its own, which is a file for each.
        let mut groups: Vec<(Vec<usize>, Vec<Segment<'_>>)> = Vec::new();
        for (segment, sources) in segments.into_iter().zip(lineages) {
            match groups.iter_mut().find(|(of, _)| *of == sources) {
                Some((_, group)) => group.push(segment),
                None => groups.push((sources, vec![segment])),
            }
        }
        let one_value_each = !terminal.is_sequence
            || groups.iter().all(|(_, group)| {
                matches!(group.as_slice(), [only] if only.coordinate.is_some() && !only.is_sequence && only.contents.len() == 1)
            });
        for (sources, group) in groups {
            let names: Vec<&str> = sources.iter().map(|&at| naming.sources[at].as_str()).collect();
            let title = file_title(&names, &naming.machine_name);
            let from = made_of(&sources, naming);
            let contents: Vec<PlannedContent<'_>> = group.into_iter().flat_map(|segment| segment.contents).collect();
            if one_value_each {
                for content in contents {
                    let name = value_file_name(&title, node, &ext, naming);
                    entries.push(Entry {
                        name: name.clone(),
                        from: from.clone(),
                        kind: EntryKind::File(Planned {
                            output_node_id: &terminal.output_node_id,
                            file_name: name,
                            media_urn: &terminal.media_urn,
                            content,
                        }),
                    });
                }
            } else {
                let directory = folder_name(&title, node, sole, naming);
                let width = contents.len().to_string().len();
                let items = contents
                    .into_iter()
                    .enumerate()
                    .map(|(at, content)| Planned {
                        output_node_id: &terminal.output_node_id,
                        file_name: format!("{directory}/{:0width$}.{ext}", at + 1),
                        media_urn: &terminal.media_urn,
                        content,
                    })
                    .collect();
                entries.push(Entry {
                    name: directory,
                    from,
                    kind: EntryKind::Directory(items),
                });
            }
        }
    }
    if let Some(reason) = untold {
        return Err(refused(format!("what the results descend from could not be told: {reason}"), Vec::new(), &every(&entries)));
    }
    // The stdout fast path: one terminal, one single value, stdout allowed,
    // and text unless stdout is a pipe or a file.
    // Persisted, its bytes stream to stdout and the part is removed, so the
    // pipe contract is identical either way.
    if options.to_stdout && result.terminals.len() == 1 {
        if let ([terminal], [Entry { kind: EntryKind::File(item), .. }]) = (produced.as_slice(), entries.as_slice()) {
            if !terminal.is_sequence && (!options.stdout_is_terminal || is_text_media(item.media_urn)) {
                let streamed = match item.content {
                    PlannedContent::Bytes(data) => stdout.write_all(data),
                    PlannedContent::Part(part) => {
                        std::fs::File::open(part).and_then(|mut file| std::io::copy(&mut file, stdout).map(|_| ()))
                    }
                }
                .and_then(|()| stdout.flush());
                if let Err(e) = streamed {
                    return Err(refused(format!("failed to write the result to stdout: {e}"), Vec::new(), &[item]));
                }
                if let PlannedContent::Part(part) = item.content {
                    std::fs::remove_file(part)
                        .map_err(|e| refused(format!("failed to remove part file '{part}': {e}"), Vec::new(), &[]))?;
                }
                return Ok(Vec::new());
            }
        }
    }

    // A plan's every output is one the notation named. What the named
    // outputs hold is handed back; an unnamed output's items are not, since
    // keeping them would name them after the plan's internal node id.
    if let Some(node) = unnamed {
        let named: Vec<&Planned<'_>> = every(&entries)
            .into_iter()
            .filter(|item| options.output_names.contains_key(item.output_node_id))
            .collect();
        return Err(refused(format!("output '{node}' has no name to write it under"), Vec::new(), &named));
    }

    // `--output` names the file of the one result.
    if let Some(file) = &options.file {
        match entries.as_mut_slice() {
            [] => {}
            [Entry { name, kind: EntryKind::File(item), .. }] => {
                name.clone_from(file);
                item.file_name.clone_from(file);
            }
            _ => {
                return Err(refused(
                    format!("--output names one file, {file}, and the run did not make one single value"),
                    Vec::new(),
                    &every(&entries),
                ))
            }
        }
    }

    // A path is `--output` as given joined with the name, and is printed so.
    let shown = |name: &str| -> PathBuf {
        match &options.output_dir {
            Some(dir) => dir.join(name),
            None => PathBuf::from(name),
        }
    };
    // Two results of one invocation never share a path: not two of this
    // emission, and not one of this and one an earlier strand wrote.
    {
        let earlier = options.written.held().map_err(|reason| refused(reason, Vec::new(), &every(&entries)))?;
        let mut planned: BTreeMap<PathBuf, &str> = BTreeMap::new();
        for entry in &entries {
            let path = shown(&entry.name);
            let other = planned.get(&path).map(|from| from.to_string()).or_else(|| earlier.get(&path).cloned());
            if let Some(other) = other {
                return Err(refused(
                    format!("two results would both be written as {}: from {} and {}", path.display(), other, entry.from),
                    Vec::new(),
                    &every(&entries),
                ));
            }
            planned.insert(path, &entry.from);
        }
    }
    if let Some(dir) = &options.output_dir {
        if let Err(e) = std::fs::create_dir_all(dir) {
            return Err(refused(format!("failed to create output dir {dir:?}: {e}"), Vec::new(), &every(&entries)));
        }
    }
    let mut written: Vec<(String, PathBuf)> = Vec::new();
    for (at, entry) in entries.iter().enumerate() {
        let path = shown(&entry.name);
        let rest = |from_item: usize| rest_of(entry, from_item, &entries[at + 1..]);
        if path.exists() {
            if !options.force {
                let what = if path.is_dir() { "folder" } else { "file" };
                return Err(refused(
                    format!("refusing to overwrite existing {what} {path:?} (pass --force to allow)"),
                    written,
                    &rest(0),
                ));
            }
            // A folder of the person's own is never removed for a result.
            if path.is_dir() && !holds_only_items(&path).unwrap_or(false) {
                return Err(refused(
                    format!("{path:?} is a folder that holds other things than a run's results, and is not replaced: write them elsewhere"),
                    written,
                    &rest(0),
                ));
            }
            // What an earlier invocation left is replaced whole: a sequence's
            // directory keeps no item of the run that wrote it.
            let removed = if path.is_dir() { std::fs::remove_dir_all(&path) } else { std::fs::remove_file(&path) };
            if let Err(e) = removed {
                return Err(refused(format!("failed to replace {path:?}: {e}"), written, &rest(0)));
            }
        }
        if let EntryKind::Directory(_) = entry.kind {
            if let Err(e) = std::fs::create_dir(&path) {
                return Err(refused(format!("failed to create {path:?}: {e}"), written, &rest(0)));
            }
        }
        match options.written.held() {
            Ok(mut earlier) => {
                earlier.insert(path.clone(), entry.from.clone());
            }
            Err(reason) => return Err(refused(reason, written, &rest(0))),
        }
        for (index, item) in entry.items().iter().enumerate() {
            let item_path = shown(&item.file_name);
            if let Err(reason) = put(item, &item_path) {
                return Err(refused(reason, written, &rest(index)));
            }
            written.push((item.output_node_id.to_string(), item_path.clone()));
            if let Err(e) = writeln!(stdout, "{}", item_path.display()) {
                return Err(refused(format!("failed to report written path: {e}"), written, &rest(index + 1)));
            }
        }
    }
    if let Err(e) = stdout.flush() {
        return Err(refused(format!("failed to flush stdout: {e}"), written, &[]));
    }
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::orchestrator::execute_plan::{OutputItem, PlanTerminal, RunVerdict};

    fn terminal(node: &str, media: &str, is_sequence: bool, items: Vec<&[u8]>) -> PlanTerminal {
        PlanTerminal::Produced(ProducedTerminal {
            output_node_id: node.to_string(),
            items: items
                .into_iter()
                .enumerate()
                .map(|(index, data)| OutputItem {
                    index,
                    data: data.to_vec(),
                    media_urn: media.to_string(),
                })
                .collect(),
            is_sequence,
            media_urn: media.to_string(),
            writer_results: Vec::new(),
        })
    }

    /// The names the test machines give their outputs: each node id here is
    /// its own name.
    fn names() -> std::collections::HashMap<String, String> {
        ["output", "kept", "rejected", "thumb", "text"]
            .into_iter()
            .map(|name| (name.to_string(), name.to_string()))
            .collect()
    }

    /// What files of a run of one source are named after: a plan whose
    /// input slot `in` is given the source, read by one step, whose main
    /// output every output of these tests is.
    fn naming(source: &str) -> OutputNaming {
        use crate::planner::{InputCardinality, MachineNode, MachinePlanEdge};
        let mut plan = MachinePlan::new("test");
        plan.add_node(MachineNode::input_slot("in", "in", "media:", InputCardinality::Single));
        plan.add_node(MachineNode::cap("step", "cap:in=media:;step;out=media:"));
        plan.add_edge(MachinePlanEdge::direct("in", "step"));
        for output in ["output", "kept", "rejected", "thumb", "text", "output_7", "output_3"] {
            plan.add_node(MachineNode::output(output, output, "step"));
            plan.add_edge(MachinePlanEdge::direct("step", output));
        }
        OutputNaming {
            plan,
            slots: vec![("in".to_string(), vec![0])],
            sources: vec![source.to_string()],
            given: vec![source.to_string()],
            machine_name: "machine".to_string(),
            endings: endings(),
            alone: true,
        }
    }

    /// The endings of a few kinds of file.
    fn endings() -> FileEndings {
        FileEndings::new([vec!["jpeg", "jpg"], vec!["png"], vec!["txt"]].map(|kind| kind.into_iter().map(str::to_string).collect()))
    }

    fn result_of(terminals: Vec<PlanTerminal>) -> PipelineResult {
        PipelineResult {
            terminals,
            body_outcomes: Vec::new(),
            steps: Vec::new(),
            verdict: RunVerdict::Completed,
        }
    }

    // TEST8042: the emission contract — single scalar terminal streams raw
    // bytes to stdout; sequences/multi-terminal results write files with the
    // contract names and list their paths on stdout; an existing file
    // without --force is a hard error and --force overwrites.
    #[test]
    fn test8042_emit_terminals_contract() {
        // 1. Single scalar → raw stdout bytes, no files.
        let result = result_of(vec![terminal(
            "output",
            "media:enc=utf8;summary",
            false,
            vec![b"the summary text"],
        )]);
        let mut stdout: Vec<u8> = Vec::new();
        let written = emit_terminals(
            &result,
            &EmitOptions {
                output_dir: None,
                file: None,
                to_stdout: true,
                force: false,
                stdout_is_terminal: false,
                naming: naming("doc"),
                output_names: names(),
                written: WrittenPaths::new(),
            },
            &mut stdout,
        )
        .unwrap();
        assert!(written.is_empty());
        assert_eq!(stdout, b"the summary text");

        // 2. Sequence → a directory named after what it descends from and the
        //    output, {title}.{node}/, of one file per item, {k}.{ext}; paths
        //    listed on stdout.
        let dir = tempfile::tempdir().unwrap();
        let result = result_of(vec![terminal(
            "output",
            "media:ext=png;image",
            true,
            vec![b"png0", b"png1"],
        )]);
        let mut stdout: Vec<u8> = Vec::new();
        let written = emit_terminals(
            &result,
            &EmitOptions {
                output_dir: Some(dir.path().to_path_buf()),
                file: None,
                to_stdout: false,
                force: false,
                stdout_is_terminal: false,
                naming: naming("doc"),
                output_names: names(),
                written: WrittenPaths::new(),
            },
            &mut stdout,
        )
        .unwrap();
        assert_eq!(written.len(), 2);
        assert!(written[0].ends_with("doc.output/1.png"), "{written:?}");
        assert!(written[1].ends_with("doc.output/2.png"), "{written:?}");
        assert_eq!(std::fs::read(&written[0]).unwrap(), b"png0");
        let listing = String::from_utf8(stdout).unwrap();
        assert_eq!(listing.lines().count(), 2, "one path per line: {listing}");

        // 3. Multi-terminal (fan-out) → files even for scalars, one per
        //    terminal, extension from each terminal's own media.
        let dir = tempfile::tempdir().unwrap();
        let result = result_of(vec![
            terminal("thumb", "media:ext=png;image", false, vec![b"png"]),
            terminal("text", "media:enc=utf8", false, vec![b"txt"]),
        ]);
        let mut stdout: Vec<u8> = Vec::new();
        let written = emit_terminals(
            &result,
            &EmitOptions {
                output_dir: Some(dir.path().to_path_buf()),
                file: None,
                to_stdout: false,
                force: false,
                stdout_is_terminal: false,
                naming: naming("doc"),
                output_names: names(),
                written: WrittenPaths::new(),
            },
            &mut stdout,
        )
        .unwrap();
        assert_eq!(written.len(), 2);
        assert!(written[0].ends_with("doc.thumb.png"), "{written:?}");
        assert!(written[1].ends_with("doc.text.txt"), "{written:?}");

        // 4. Existing file without --force = hard error; with --force it
        //    overwrites.
        let mut stdout: Vec<u8> = Vec::new();
        let err = emit_terminals(
            &result,
            &EmitOptions {
                output_dir: Some(dir.path().to_path_buf()),
                file: None,
                to_stdout: false,
                force: false,
                stdout_is_terminal: false,
                naming: naming("doc"),
                output_names: names(),
                written: WrittenPaths::new(),
            },
            &mut stdout,
        )
        .unwrap_err();
        assert!(err.reason.contains("refusing to overwrite"), "{}", err.reason);
        let mut stdout: Vec<u8> = Vec::new();
        emit_terminals(
            &result,
            &EmitOptions {
                output_dir: Some(dir.path().to_path_buf()),
                file: None,
                to_stdout: false,
                force: true,
                stdout_is_terminal: false,
                naming: naming("doc"),
                output_names: names(),
                written: WrittenPaths::new(),
            },
            &mut stdout,
        )
        .expect("--force must overwrite");

        // 5. Extension derivation: ext= wins over fmt=; enc= alone ⇒ txt;
        //    no axis ⇒ bin.
        assert_eq!(extension_for_media("media:document;enc=utf8;ext=pdf;fmt=json"), "pdf");
        assert_eq!(extension_for_media("media:enc=utf8;fmt=ndjson;record"), "ndjson");
        assert_eq!(extension_for_media("media:enc=utf8;summary"), "txt");
        assert_eq!(extension_for_media("media:embedding-vector"), "bin");
    }

    use crate::orchestrator::execute_plan::WriterResult;

    fn persisted_terminal(
        node: &str,
        media: &str,
        is_sequence: bool,
        parts: Vec<String>,
    ) -> PlanTerminal {
        PlanTerminal::Produced(ProducedTerminal {
            output_node_id: node.to_string(),
            items: Vec::new(),
            is_sequence,
            media_urn: media.to_string(),
            writer_results: vec![WriterResult {
                is_sequence,
                media_urn: media.to_string(),
                saved_paths: parts,
                total_bytes: 0,
                stream_meta: None,
                item_metas: Vec::new(),
                body_coordinate: None,
            }],
        })
    }

    // TEST8073: what a run of a map writes is named after the item that run
    // read — each document of a sequence its own — and the items one run
    // writes from one document are a directory named after it, numbered; an
    // output that gathers every document is named after all of them, joined
    // with '+'.
    #[test]
    fn test8073_files_of_a_map_are_named_after_the_item_each_run_read() {
        use crate::planner::{ForEachSource, InputCardinality, MachineNode, MachinePlanEdge, MapRun, StepToken};
        let mut plan = MachinePlan::new("docs");
        plan.add_node(MachineNode::input_slot("in_docs", "docs", "media:pdf", InputCardinality::Sequence));
        plan.add_node(MachineNode::for_each_token(
            "map",
            vec![ForEachSource { node: "in_docs".into(), item: "doc".into() }],
            vec!["doc".into(), "split".into()],
            "tok-map".parse::<StepToken>().unwrap(),
        ));
        plan.add_node(MachineNode::item("doc", "map", "in_docs", "media:pdf"));
        plan.add_node(MachineNode::cap("split", "cap:in=media:pdf;split;out=media:txt"));
        plan.add_edge(MachinePlanEdge::direct("doc", "split"));
        plan.add_node(MachineNode::output("out_pages", "pages", "split"));
        plan.add_edge(MachinePlanEdge::direct("split", "out_pages"));
        plan.add_node(MachineNode::collect("gather", vec!["split".into()], "media:enc=utf8"));
        plan.add_node(MachineNode::cap("join", "cap:in=media:txt;join;out=media:txt"));
        plan.add_edge(MachinePlanEdge::direct("gather", "join"));
        plan.add_node(MachineNode::output("out_all", "all", "join"));
        plan.add_edge(MachinePlanEdge::direct("join", "out_all"));
        let naming = OutputNaming {
            plan,
            slots: vec![("in_docs".to_string(), vec![0, 1])],
            sources: vec!["letter".to_string(), "invoice".to_string()],
            given: vec!["letter.pdf".to_string(), "invoice.pdf".to_string()],
            machine_name: "docs".to_string(),
            endings: endings(),
            alone: true,
        };
        let run = |index: usize| ForEachBodyCoordinate {
            foreach_token_id: "tok-map".parse().unwrap(),
            body_index: index,
            enclosing: Vec::<MapRun>::new(),
        };
        let dir = tempfile::tempdir().unwrap();
        let part = |name: &str| write_part(dir.path(), name, name.as_bytes());
        let pages = |index: usize, parts: Vec<String>| WriterResult {
            is_sequence: true,
            media_urn: "media:enc=utf8".to_string(),
            saved_paths: parts,
            total_bytes: 0,
            stream_meta: None,
            item_metas: Vec::new(),
            body_coordinate: Some(run(index)),
        };
        let result = result_of(vec![
            PlanTerminal::Produced(ProducedTerminal {
                output_node_id: "out_pages".to_string(),
                items: Vec::new(),
                is_sequence: true,
                media_urn: "media:enc=utf8".to_string(),
                writer_results: vec![
                    pages(0, vec![part(".p.0.0"), part(".p.0.1")]),
                    pages(1, vec![part(".p.1.0")]),
                ],
            }),
            persisted_terminal("out_all", "media:enc=utf8", false, vec![part(".p.all")]),
        ]);
        let output_names = [("out_pages", "pages"), ("out_all", "all")]
            .into_iter()
            .map(|(id, name)| (id.to_string(), name.to_string()))
            .collect();
        let written = emit_terminals(
            &result,
            &EmitOptions {
                output_dir: Some(dir.path().to_path_buf()),
                file: None,
                to_stdout: false,
                force: false,
                stdout_is_terminal: false,
                naming,
                output_names,
                written: WrittenPaths::new(),
            },
            &mut Vec::new(),
        )
        .unwrap();
        let names: Vec<String> =
            written.iter().map(|p| p.strip_prefix(dir.path()).unwrap().display().to_string()).collect();
        assert_eq!(
            names,
            vec!["letter.pages/1.txt", "letter.pages/2.txt", "invoice.pages/1.txt", "letter+invoice.all.txt"]
        );
    }

    // TEST12792: a produced file is named for the name the notation gives the
    // output, not for the plan's node id; and a terminal with no name is
    // refused rather than written under an id nobody chose. The refusal hands
    // back what the named outputs hold, and nothing under an unnamed id.
    #[test]
    fn test12792_a_file_is_named_for_the_outputs_written_name() {
        let dir = tempfile::tempdir().unwrap();
        let result = result_of(vec![
            terminal("output_7", "media:enc=utf8;ext=md;text=prose", false, vec![b"# summary"]),
            terminal("output_3", "media:ext=png;image", true, vec![b"p0", b"p1"]),
        ]);
        let options = |output_names: &[(&str, &str)]| EmitOptions {
            output_dir: Some(dir.path().to_path_buf()),
            file: None,
            to_stdout: false,
            force: false,
            stdout_is_terminal: false,
            naming: naming("doc"),
            output_names: output_names
                .iter()
                .map(|(id, name)| (id.to_string(), name.to_string()))
                .collect(),
            written: WrittenPaths::new(),
        };
        let mut stdout: Vec<u8> = Vec::new();
        let written = emit_terminals(
            &result,
            &options(&[("output_7", "summary"), ("output_3", "pages")]),
            &mut stdout,
        )
        .unwrap();
        let mut names: Vec<String> = written
            .iter()
            .map(|path| path.strip_prefix(dir.path()).unwrap().display().to_string())
            .collect();
        names.sort();
        assert_eq!(names, vec!["doc.pages/1.png", "doc.pages/2.png", "doc.summary.md"]);

        let other = tempfile::tempdir().unwrap();
        let mut unnamed = options(&[("output_7", "summary")]);
        unnamed.output_dir = Some(other.path().to_path_buf());
        let error = emit_terminals(&result, &unnamed, &mut Vec::new()).unwrap_err();
        assert_eq!(error.reason, "output 'output_3' has no name to write it under");
        assert!(error.written.is_empty(), "nothing is written when an output has no name");
        let handed_back: Vec<&str> = error.unsaved.iter().map(|item| item.file_name.as_str()).collect();
        assert_eq!(handed_back, vec!["doc.summary.md"], "only the named output is handed back");
        assert_eq!(error.unsaved[0].content, UnsavedContent::Bytes(b"# summary".to_vec()));
    }

    /// What a sequence or a value of `media` named `node` is written as, of
    /// a run given `given` that has the outputs `outputs`.
    fn written_as(given: &str, node: &str, media: &str, is_sequence: bool, outputs: &[&str], alone: bool) -> String {
        let dir = tempfile::tempdir().unwrap();
        let mut naming = naming(Path::new(given).file_stem().unwrap().to_str().unwrap());
        naming.given = vec![given.to_string()];
        naming.alone = alone;
        let mut output_names: std::collections::HashMap<String, String> =
            outputs.iter().map(|name| (format!("other_{name}"), name.to_string())).collect();
        output_names.insert("output".to_string(), node.to_string());
        let written = emit_terminals(
            &result_of(vec![terminal("output", media, is_sequence, vec![b"one"])]),
            &EmitOptions {
                output_dir: Some(dir.path().to_path_buf()),
                file: None,
                to_stdout: false,
                force: false,
                stdout_is_terminal: false,
                naming,
                output_names,
                written: WrittenPaths::new(),
            },
            &mut Vec::new(),
        )
        .unwrap();
        written[0].strip_prefix(dir.path()).unwrap().display().to_string()
    }

    // TEST20314: the folder of a sequence never bears a file's ending, its
    // output's or one in the title: the pages of report.pdf named `txt`, or
    // named `png` and written as text, are in `report/`. Where the run has
    // another output, in this strand or another, or an input has that name, the
    // output's name tells it apart; one that is no ending is kept as it was.
    #[test]
    fn test20314_a_folder_never_bears_a_files_ending() {
        const TEXT: &str = "media:enc=utf8;ext=txt;text=prose";
        let folder = |given: &str, node: &str, outputs: &[&str], alone: bool| written_as(given, node, TEXT, true, outputs, alone);
        assert_eq!(folder("report.pdf", "txt", &[], true), "report/1.txt");
        assert_eq!(folder("report.pdf", "PNG", &[], true), "report/1.txt");
        assert_eq!(folder("report.txt.pdf", "txt", &[], true), "report/1.txt");
        assert_eq!(folder("report.pdf", "txt", &["png"], true), "report-txt/1.txt");
        assert_eq!(folder("report.pdf", "txt", &[], false), "report-txt/1.txt");
        assert_eq!(folder("in/report", "txt", &[], true), "report-txt/1.txt");
        assert_eq!(folder("report.pdf", "parts", &[], true), "report.parts/1.txt");
    }

    // TEST20315: an output named as an ending of its own kind of file is the
    // ending, whichever of them it is: photo.jpg, and not photo.jpg.jpeg. An
    // ending of another kind is a name like any other.
    #[test]
    fn test20315_a_name_that_is_its_kinds_ending_is_the_ending() {
        const JPEG: &str = "media:ext=jpeg;image";
        let file = |given: &str, node: &str| written_as(given, node, JPEG, false, &[], true);
        assert_eq!(file("photo.png", "jpg"), "photo.jpg");
        assert_eq!(file("photo.png", "jpeg"), "photo.jpeg");
        assert_eq!(file("photo.png", "png"), "photo.png.jpeg");
        assert_eq!(file("photo.jpg", "jpg"), "photo.jpg.jpeg", "an input has the name");
        assert_eq!(file("photo.png", "small"), "photo.small.jpeg");
    }

    // TEST20316: `--force` replaces the folder an earlier run made of a
    // sequence, and never a folder of the person's own that has its name.
    #[test]
    fn test20316_force_never_removes_a_persons_own_folder() {
        let dir = tempfile::tempdir().unwrap();
        let mut of_report = naming("report");
        of_report.given = vec!["report.pdf".to_string()];
        let emit = || {
            emit_terminals(
                &result_of(vec![terminal("output", "media:enc=utf8", true, vec![b"new"])]),
                &EmitOptions {
                    output_dir: Some(dir.path().to_path_buf()),
                    file: None,
                    to_stdout: false,
                    force: true,
                    stdout_is_terminal: false,
                    naming: of_report.clone(),
                    output_names: [("output".to_string(), "txt".to_string())].into(),
                    written: WrittenPaths::new(),
                },
                &mut Vec::new(),
            )
        };
        let folder = dir.path().join("report");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("2.txt"), b"old").unwrap();
        emit().expect("an earlier run's folder is replaced");
        assert!(!folder.join("2.txt").exists() && folder.join("1.txt").exists());
        std::fs::write(folder.join("figures.xlsx"), b"mine").unwrap();
        let refused = emit().unwrap_err();
        assert!(refused.reason.contains("holds other things than a run's results"), "{}", refused.reason);
        assert_eq!(std::fs::read(folder.join("figures.xlsx")).unwrap(), b"mine");
        assert_eq!(refused.unsaved.len(), 1, "what the run made is handed back");
    }

    // TEST24617: with stdout a terminal and no --output, a single result that
    // is text — its media declares a text encoding — is still written raw to
    // stdout, for the person to read, and no file is made.
    #[test]
    fn test24617_a_text_result_is_written_raw_to_a_terminal() {
        let result = result_of(vec![terminal("output", "media:enc=utf8;summary", false, vec![b"the summary text"])]);
        let mut stdout: Vec<u8> = Vec::new();
        let written = emit_terminals(
            &result,
            &EmitOptions {
                output_dir: None,
                file: None,
                to_stdout: true,
                force: false,
                stdout_is_terminal: true,
                naming: naming("doc"),
                output_names: names(),
                written: WrittenPaths::new(),
            },
            &mut stdout,
        )
        .unwrap();
        assert!(written.is_empty(), "no file is made: {written:?}");
        assert_eq!(stdout, b"the summary text");
    }

    // TEST24618: with stdout a pipe or a file and no --output, a single result
    // that is not text (a PDF) is written raw to stdout, whatever its kind, and
    // no file is made: the pipe contract does not depend on the media.
    #[test]
    fn test24618_a_binary_result_is_written_raw_to_a_pipe() {
        let result = result_of(vec![terminal("output", "media:document;ext=pdf", false, vec![b"%PDF-1.7 bound"])]);
        let mut stdout: Vec<u8> = Vec::new();
        let written = emit_terminals(
            &result,
            &EmitOptions {
                output_dir: None,
                file: None,
                to_stdout: true,
                force: false,
                stdout_is_terminal: false,
                naming: naming("doc"),
                output_names: names(),
                written: WrittenPaths::new(),
            },
            &mut stdout,
        )
        .unwrap();
        assert!(written.is_empty(), "no file is made: {written:?}");
        assert_eq!(stdout, b"%PDF-1.7 bound");
    }

    // TEST12761: a terminal that was not produced writes nothing — no file,
    // no bytes on stdout — and is not what makes a result "one terminal": a
    // produced terminal beside it still goes to a file, by its contract name.
    #[test]
    fn test12761_a_terminal_not_produced_writes_nothing() {
        let absent = || PlanTerminal::NotProduced {
            output_node_id: "rejected".to_string(),
            media_urn: "media:enc=utf8".to_string(),
        };
        let options = |dir: Option<&Path>| EmitOptions {
            output_dir: dir.map(Path::to_path_buf),
            file: None,
            to_stdout: dir.is_none(),
            force: false,
            stdout_is_terminal: false,
            naming: naming("doc"),
            output_names: names(),
            written: WrittenPaths::new(),
        };

        // Alone: nothing at all.
        let mut stdout: Vec<u8> = Vec::new();
        let written = emit_terminals(&result_of(vec![absent()]), &options(None), &mut stdout).unwrap();
        assert!(written.is_empty());
        assert!(stdout.is_empty(), "nothing was produced, so nothing is printed");

        // Beside a produced scalar: the result has two terminals, so the
        // produced one is a file — not the stdout pipe case.
        let dir = tempfile::tempdir().unwrap();
        let result = result_of(vec![
            terminal("kept", "media:enc=utf8;ext=txt;text=prose", false, vec![b"kept text"]),
            absent(),
        ]);
        let mut stdout: Vec<u8> = Vec::new();
        let written = emit_terminals(&result, &options(Some(dir.path())), &mut stdout).unwrap();
        assert_eq!(written.len(), 1);
        assert_eq!(written[0].file_name().unwrap(), "doc.kept.txt");
        assert_eq!(std::fs::read(&written[0]).unwrap(), b"kept text");
        let listed: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
        assert_eq!(listed.len(), 1, "no file for the terminal that was not produced");
    }

    fn write_part(dir: &Path, name: &str, data: &[u8]) -> String {
        let p = dir.join(name);
        std::fs::write(&p, data).unwrap();
        p.to_string_lossy().into_owned()
    }

    // TEST8144: persisted terminals (the CLI disk writer path, L16) obey the
    // same emission contract as in-memory items — a persisted sequence's
    // part-files are RENAMED to contract names with paths on stdout; a single
    // persisted scalar with no --output streams its BYTES to stdout and the
    // part-file disappears; an overwrite refusal leaves the unrenamed parts
    // where they are and hands them back, under the names they would have had.
    #[test]
    fn test8144_emit_persisted_terminals_contract() {
        // 1. Persisted sequence → renamed into the contract directory, paths
        //    on stdout.
        let dir = tempfile::tempdir().unwrap();
        let parts = vec![
            write_part(dir.path(), ".capdag-part.0.cap_1.0", b"png0"),
            write_part(dir.path(), ".capdag-part.0.cap_1.1", b"png1"),
        ];
        let result = result_of(vec![persisted_terminal(
            "output",
            "media:ext=png;image",
            true,
            parts.clone(),
        )]);
        let mut stdout: Vec<u8> = Vec::new();
        let written = emit_terminals(
            &result,
            &EmitOptions {
                output_dir: Some(dir.path().to_path_buf()),
                file: None,
                to_stdout: false,
                force: false,
                stdout_is_terminal: false,
                naming: naming("cam"),
                output_names: names(),
                written: WrittenPaths::new(),
            },
            &mut stdout,
        )
        .unwrap();
        assert_eq!(written.len(), 2);
        assert!(written[0].ends_with("cam.output/1.png"), "{written:?}");
        assert_eq!(std::fs::read(&written[0]).unwrap(), b"png0");
        assert_eq!(std::fs::read(&written[1]).unwrap(), b"png1");
        assert!(
            !Path::new(&parts[0]).exists() && !Path::new(&parts[1]).exists(),
            "part-files are renamed away, not copied"
        );
        let listing = String::from_utf8(stdout).unwrap();
        assert_eq!(listing.lines().count(), 2, "one path per line: {listing}");

        // 2. Single persisted scalar, no --output → raw bytes to stdout, part
        //    removed (identical pipe contract to the in-memory fast path).
        let dir = tempfile::tempdir().unwrap();
        let part = write_part(dir.path(), ".capdag-part.1.cap_1.blob", b"wav-bytes");
        let result = result_of(vec![persisted_terminal(
            "output",
            "media:audio;ext=wav",
            false,
            vec![part.clone()],
        )]);
        let mut stdout: Vec<u8> = Vec::new();
        let written = emit_terminals(
            &result,
            &EmitOptions {
                output_dir: None,
                file: None,
                to_stdout: true,
                force: false,
                stdout_is_terminal: false,
                naming: naming("mic"),
                output_names: names(),
                written: WrittenPaths::new(),
            },
            &mut stdout,
        )
        .unwrap();
        assert!(written.is_empty());
        assert_eq!(stdout, b"wav-bytes");
        assert!(!Path::new(&part).exists(), "streamed part is removed");

        // 3. Persisted scalar WITH --output → renamed to the scalar contract name.
        let dir = tempfile::tempdir().unwrap();
        let part = write_part(dir.path(), ".capdag-part.2.cap_1.blob", b"wav-bytes");
        let result = result_of(vec![persisted_terminal(
            "output",
            "media:audio;ext=wav",
            false,
            vec![part],
        )]);
        let mut stdout: Vec<u8> = Vec::new();
        let written = emit_terminals(
            &result,
            &EmitOptions {
                output_dir: Some(dir.path().to_path_buf()),
                file: None,
                to_stdout: false,
                force: false,
                stdout_is_terminal: false,
                naming: naming("mic"),
                output_names: names(),
                written: WrittenPaths::new(),
            },
            &mut stdout,
        )
        .unwrap();
        assert_eq!(written.len(), 1);
        assert!(written[0].ends_with("mic.output.wav"), "{written:?}");
        assert_eq!(std::fs::read(&written[0]).unwrap(), b"wav-bytes");

        // 4. An overwrite refusal mid-emit hands back the not-yet-renamed
        //    parts, left where they are, and the error names --force.
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("mic.output")).unwrap();
        std::fs::write(dir.path().join("mic.output/1.wav"), b"precious").unwrap();
        let parts = vec![
            write_part(dir.path(), ".capdag-part.3.cap_1.0", b"a"),
            write_part(dir.path(), ".capdag-part.3.cap_1.1", b"b"),
        ];
        let result = result_of(vec![persisted_terminal(
            "output",
            "media:audio;ext=wav",
            true,
            parts.clone(),
        )]);
        let mut stdout: Vec<u8> = Vec::new();
        let err = emit_terminals(
            &result,
            &EmitOptions {
                output_dir: Some(dir.path().to_path_buf()),
                file: None,
                to_stdout: false,
                force: false,
                stdout_is_terminal: false,
                naming: naming("mic"),
                output_names: names(),
                written: WrittenPaths::new(),
            },
            &mut stdout,
        )
        .unwrap_err();
        assert!(err.reason.contains("refusing to overwrite"), "{}", err.reason);
        assert!(err.written.is_empty());
        assert_eq!(
            err.unsaved,
            vec![
                UnsavedItem {
                    output_node_id: "output".to_string(),
                    file_name: "mic.output/1.wav".to_string(),
                    media_urn: "media:audio;ext=wav".to_string(),
                    content: UnsavedContent::Part(PathBuf::from(&parts[0])),
                },
                UnsavedItem {
                    output_node_id: "output".to_string(),
                    file_name: "mic.output/2.wav".to_string(),
                    media_urn: "media:audio;ext=wav".to_string(),
                    content: UnsavedContent::Part(PathBuf::from(&parts[1])),
                },
            ]
        );
        assert!(
            Path::new(&parts[0]).exists() && Path::new(&parts[1]).exists(),
            "the parts handed back are where the run left them"
        );
        assert_eq!(
            std::fs::read(dir.path().join("mic.output/1.wav")).unwrap(),
            b"precious",
            "the existing file is untouched"
        );
    }

    // TEST22291: a refusal after some results were written says which were
    // written and hands back every item from the refused one on, in memory,
    // under the name it would have had; and an item is text exactly when its
    // media declares a text encoding.
    #[test]
    fn test22291_a_refusal_hands_back_what_it_did_not_write() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("doc.text")).unwrap();
        std::fs::write(dir.path().join("doc.text/1.txt"), b"an earlier page").unwrap();
        let result = result_of(vec![
            terminal("thumb", "media:ext=png;image", false, vec![b"png"]),
            terminal("text", "media:enc=utf8;page-text", true, vec![b"page one", b"page two"]),
        ]);
        let mut stdout: Vec<u8> = Vec::new();
        let refusal = emit_terminals(
            &result,
            &EmitOptions {
                output_dir: Some(dir.path().to_path_buf()),
                file: None,
                to_stdout: false,
                force: false,
                stdout_is_terminal: false,
                naming: naming("doc"),
                output_names: names(),
                written: WrittenPaths::new(),
            },
            &mut stdout,
        )
        .unwrap_err();
        assert!(refusal.reason.contains("refusing to overwrite"), "{}", refusal.reason);
        assert_eq!(refusal.written.len(), 1);
        assert!(refusal.written[0].1.ends_with("doc.thumb.png"), "{:?}", refusal.written);
        let unsaved: Vec<(&str, &UnsavedContent)> =
            refusal.unsaved.iter().map(|item| (item.file_name.as_str(), &item.content)).collect();
        assert_eq!(
            unsaved,
            vec![
                ("doc.text/1.txt", &UnsavedContent::Bytes(b"page one".to_vec())),
                ("doc.text/2.txt", &UnsavedContent::Bytes(b"page two".to_vec())),
            ]
        );
        assert_eq!(std::fs::read(dir.path().join("doc.text/1.txt")).unwrap(), b"an earlier page");
        assert!(!dir.path().join("doc.text/2.txt").exists());

        assert!(is_text_media("media:enc=utf8;page-text"));
        assert!(!is_text_media("media:ext=png;image"));
        assert!(!is_text_media("not a media urn"));
    }

    // =========================================================================
    // A run's results are files a shell names without quoting
    // =========================================================================

    /// What the emissions below are asked: `-o` as given, `--force`, what the
    /// files are named after and the names of the outputs.
    fn emit_options(output_dir: Option<&Path>, force: bool, naming: OutputNaming, output_names: &[(&str, &str)]) -> EmitOptions {
        EmitOptions {
            output_dir: output_dir.map(Path::to_path_buf),
            file: None,
            to_stdout: false,
            force,
            stdout_is_terminal: false,
            naming,
            output_names: output_names.iter().map(|(id, name)| (id.to_string(), name.to_string())).collect(),
            written: WrittenPaths::new(),
        }
    }

    /// A run of one source called `name`, given as `given`.
    fn named(name: &str, given: &str) -> OutputNaming {
        OutputNaming { given: vec![given.to_string()], ..naming(name) }
    }

    /// A run that maps `split` over the sources of one input, each called
    /// `names[i]` and given as `given[i]`: the output `out` is what one run of
    /// the body gives, the output `all` what every run gives, gathered.
    fn mapped(names: &[&str], given: &[&str]) -> OutputNaming {
        use crate::planner::{ForEachSource, InputCardinality, MachineNode, MachinePlanEdge, StepToken};
        let mut plan = MachinePlan::new("docs");
        plan.add_node(MachineNode::input_slot("in_docs", "docs", "media:pdf", InputCardinality::Sequence));
        plan.add_node(MachineNode::for_each_token(
            "map",
            vec![ForEachSource { node: "in_docs".into(), item: "doc".into() }],
            vec!["doc".into(), "split".into()],
            "tok-map".parse::<StepToken>().unwrap(),
        ));
        plan.add_node(MachineNode::item("doc", "map", "in_docs", "media:pdf"));
        plan.add_node(MachineNode::cap("split", "cap:in=media:pdf;split;out=media:txt"));
        plan.add_edge(MachinePlanEdge::direct("doc", "split"));
        plan.add_node(MachineNode::output("out", "out", "split"));
        plan.add_edge(MachinePlanEdge::direct("split", "out"));
        plan.add_node(MachineNode::collect("gather", vec!["split".into()], "media:enc=utf8"));
        plan.add_node(MachineNode::cap("join", "cap:in=media:txt;join;out=media:txt"));
        plan.add_edge(MachinePlanEdge::direct("gather", "join"));
        plan.add_node(MachineNode::output("all", "all", "join"));
        plan.add_edge(MachinePlanEdge::direct("join", "all"));
        OutputNaming {
            plan,
            slots: vec![("in_docs".to_string(), (0..names.len()).collect())],
            sources: names.iter().map(|name| name.to_string()).collect(),
            given: given.iter().map(|given| given.to_string()).collect(),
            machine_name: "docs".to_string(),
            endings: endings(),
            alone: true,
        }
    }

    /// What run `index` of the map of [`mapped`] persisted of an output.
    fn segment(index: usize, is_sequence: bool, parts: Vec<String>) -> WriterResult {
        WriterResult {
            is_sequence,
            media_urn: "media:enc=utf8".to_string(),
            saved_paths: parts,
            total_bytes: 0,
            stream_meta: None,
            item_metas: Vec::new(),
            body_coordinate: Some(ForEachBodyCoordinate {
                foreach_token_id: "tok-map".parse().unwrap(),
                body_index: index,
                enclosing: Vec::new(),
            }),
        }
    }

    fn mapped_terminal(node: &str, segments: Vec<WriterResult>) -> PlanTerminal {
        PlanTerminal::Produced(ProducedTerminal {
            output_node_id: node.to_string(),
            items: Vec::new(),
            is_sequence: true,
            media_urn: "media:enc=utf8".to_string(),
            writer_results: segments,
        })
    }

    /// The names in `dir`, sorted.
    fn listed(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// A directory under the working directory, and the relative path a
    /// caller would give for it as `-o`.
    fn relative_dir() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir_in(".").unwrap();
        let cwd = std::env::current_dir().unwrap();
        let relative = dir.path().strip_prefix(&cwd).unwrap().to_path_buf();
        assert!(relative.is_relative());
        (dir, relative)
    }

    // TEST8558: the records a step gives for one input are a directory named
    // after the input and the output, `ana.answers/`, holding each record as
    // its own file numbered from 1, and stdout lists each file's path as -o
    // was given: never with a space or a middle dot, never made absolute.
    #[test]
    fn test8558_the_records_of_one_input_are_a_directory_of_numbered_files() {
        let (dir, relative) = relative_dir();
        let result = result_of(vec![terminal(
            "output",
            "media:enc=utf8;fmt=json;record",
            true,
            vec![b"{\"q\":1}", b"{\"q\":2}", b"{\"q\":3}"],
        )]);
        let mut stdout: Vec<u8> = Vec::new();
        emit_terminals(&result, &emit_options(Some(&relative), false, named("ana", "cvs/ana.pdf"), &[("output", "answers")]), &mut stdout)
            .unwrap();
        assert_eq!(listed(dir.path()), vec!["ana.answers"]);
        assert_eq!(listed(&dir.path().join("ana.answers")), vec!["1.json", "2.json", "3.json"]);
        assert_eq!(std::fs::read(dir.path().join("ana.answers/2.json")).unwrap(), b"{\"q\":2}");
        let printed: Vec<String> = String::from_utf8(stdout).unwrap().lines().map(str::to_string).collect();
        let expected: Vec<String> =
            (1..=3).map(|k| relative.join(format!("ana.answers/{k}.json")).display().to_string()).collect();
        assert_eq!(printed, expected);
        assert!(printed.iter().all(|line| !line.contains(' ') && !line.contains('·')), "{printed:?}");
    }

    // TEST8559: the items are numbered with zeros to the width of their
    // count, so a shell lists them in order: twelve items are 01 to 12.
    #[test]
    fn test8559_items_are_numbered_to_the_width_of_their_count() {
        let dir = tempfile::tempdir().unwrap();
        let pages: Vec<Vec<u8>> = (1..=12).map(|k| format!("page {k}").into_bytes()).collect();
        let result = result_of(vec![terminal("output", "media:enc=utf8", true, pages.iter().map(Vec::as_slice).collect())]);
        emit_terminals(&result, &emit_options(Some(dir.path()), false, named("report", "report.pdf"), &[("output", "pages")]), &mut Vec::new())
            .unwrap();
        let expected: Vec<String> = (1..=12).map(|k| format!("{k:02}.txt")).collect();
        assert_eq!(listed(&dir.path().join("report.pages")), expected);
        assert_eq!(std::fs::read(dir.path().join("report.pages/01.txt")).unwrap(), b"page 1");
        assert_eq!(std::fs::read(dir.path().join("report.pages/12.txt")).unwrap(), b"page 12");
    }

    // TEST8560: a step that gives a sequence and gave nothing for its input
    // makes the empty directory: the output was produced, and holds nothing.
    #[test]
    fn test8560_a_sequence_of_no_items_is_an_empty_directory() {
        let dir = tempfile::tempdir().unwrap();
        let result = result_of(vec![terminal("output", "media:enc=utf8", true, Vec::new())]);
        let mut stdout: Vec<u8> = Vec::new();
        emit_terminals(&result, &emit_options(Some(dir.path()), false, named("report", "report.pdf"), &[("output", "pages")]), &mut stdout)
            .unwrap();
        assert!(dir.path().join("report.pages").is_dir(), "{:?}", listed(dir.path()));
        assert!(listed(&dir.path().join("report.pages")).is_empty());
        assert!(stdout.is_empty(), "no file was written, so none is listed");
    }

    // TEST8561: a map over the files given, whose body gives one value for
    // each, writes a file for each file given, named after it.
    #[test]
    fn test8561_a_map_of_one_value_for_each_input_is_a_file_for_each() {
        let dir = tempfile::tempdir().unwrap();
        let part = |name: &str| write_part(dir.path(), name, name.as_bytes());
        let result = result_of(vec![mapped_terminal(
            "out",
            vec![segment(0, false, vec![part(".p.0")]), segment(1, false, vec![part(".p.1")])],
        )]);
        emit_terminals(&result, &emit_options(Some(dir.path()), false, mapped(&["a", "b"], &["a.pdf", "b.pdf"]), &[("out", "out")]), &mut Vec::new())
            .unwrap();
        assert_eq!(listed(dir.path()), vec!["a.out.txt", "b.out.txt"]);
        assert_eq!(std::fs::read(dir.path().join("b.out.txt")).unwrap(), b".p.1");
    }

    // TEST8562: an input's name is kept as given, spaces and all, and the
    // inputs a result is made of are joined with '+': capdag adds only '+',
    // '.' and '/' to what it names.
    #[test]
    fn test8562_an_inputs_name_is_kept_and_inputs_are_joined_with_plus() {
        let dir = tempfile::tempdir().unwrap();
        let result = result_of(vec![terminal("output", "media:enc=utf8;ext=md", false, vec![b"# report"])]);
        emit_terminals(
            &result,
            &emit_options(Some(dir.path()), false, named("Annual Report", "Annual Report.pdf"), &[("output", "report")]),
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!(listed(dir.path()), vec!["Annual Report.report.md"]);

        let dir = tempfile::tempdir().unwrap();
        let part = |name: &str| write_part(dir.path(), name, name.as_bytes());
        let result = result_of(vec![persisted_terminal("all", "media:enc=utf8;ext=md", false, vec![part(".p.all")])]);
        emit_terminals(
            &result,
            &emit_options(Some(dir.path()), false, mapped(&["letter", "invoice"], &["letter.pdf", "invoice.pdf"]), &[("all", "report")]),
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!(listed(dir.path()), vec!["letter+invoice.report.md"]);
    }

    // TEST8563: two results of a run that would be written as one path are
    // refused before anything is written, naming both inputs, and handed
    // back: `a/report.pdf` and `b/report.pdf` would both be `report.out.txt`.
    #[test]
    fn test8563_two_results_named_alike_are_refused_naming_both_inputs() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        let part = |name: &str| write_part(dir.path(), name, name.as_bytes());
        let result = result_of(vec![mapped_terminal(
            "out",
            vec![segment(0, false, vec![part(".p.0")]), segment(1, false, vec![part(".p.1")])],
        )]);
        let refusal = emit_terminals(
            &result,
            &emit_options(Some(&out), true, mapped(&["report", "report"], &["a/report.pdf", "b/report.pdf"]), &[("out", "out")]),
            &mut Vec::new(),
        )
        .unwrap_err();
        assert_eq!(
            refusal.reason,
            format!(
                "two results would both be written as {}: from a/report.pdf and b/report.pdf",
                out.join("report.out.txt").display()
            )
        );
        assert!(refusal.written.is_empty());
        assert_eq!(refusal.unsaved.len(), 2, "both are handed back");
        assert!(!out.join("report.out.txt").exists(), "nothing is written");
    }

    // TEST8564: the paths printed are -o as given, joined with the name: a
    // relative -o prints relative paths, an absolute one absolute paths.
    #[test]
    fn test8564_paths_are_printed_as_the_output_directory_was_given() {
        let (_dir, relative) = relative_dir();
        let both = || {
            result_of(vec![
                terminal("thumb", "media:ext=png;image", false, vec![b"png"]),
                terminal("text", "media:enc=utf8", false, vec![b"txt"]),
            ])
        };
        let mut stdout: Vec<u8> = Vec::new();
        let written = emit_terminals(&both(), &emit_options(Some(&relative), false, named("doc", "doc.pdf"), &[("thumb", "thumb"), ("text", "text")]), &mut stdout)
            .unwrap();
        assert_eq!(written, vec![relative.join("doc.thumb.png"), relative.join("doc.text.txt")]);
        assert_eq!(
            String::from_utf8(stdout).unwrap(),
            format!("{}\n{}\n", relative.join("doc.thumb.png").display(), relative.join("doc.text.txt").display())
        );

        let absolute = tempfile::tempdir().unwrap();
        let mut stdout: Vec<u8> = Vec::new();
        let written = emit_terminals(&both(), &emit_options(Some(absolute.path()), false, named("doc", "doc.pdf"), &[("thumb", "thumb"), ("text", "text")]), &mut stdout)
            .unwrap();
        assert_eq!(written, vec![absolute.path().join("doc.thumb.png"), absolute.path().join("doc.text.txt")]);
    }

    // TEST24860: an output named as its extension does not repeat it: clip.mp4 made
    // m4a is clip.m4a. An output of another name keeps it.
    #[test]
    fn test24860_a_result_does_not_repeat_its_extension() {
        let dir = tempfile::tempdir().unwrap();
        let result = result_of(vec![
            terminal("thumb", "media:ext=m4a;audio", false, vec![b"sound"]),
            terminal("text", "media:enc=utf8", false, vec![b"words"]),
        ]);
        let options = emit_options(Some(dir.path()), false, named("clip", "films/clip.mp4"), &[("thumb", "m4a"), ("text", "words")]);
        let written = emit_terminals(&result, &options, &mut Vec::new()).unwrap();
        assert_eq!(written, vec![dir.path().join("clip.m4a"), dir.path().join("clip.words.txt")]);
        assert_eq!(std::fs::read(dir.path().join("clip.m4a")).unwrap(), b"sound");
    }

    // TEST24861: a result never takes the name of an input of its run, whatever
    // the case: report.txt made txt keeps the output's name, so --force
    // beside the input does not replace it.
    #[test]
    fn test24861_a_result_never_takes_an_inputs_name() {
        for input in ["report.txt", "report.TXT"] {
            let dir = tempfile::tempdir().unwrap();
            let given = dir.path().join(input);
            std::fs::write(&given, b"the input").unwrap();
            let result = result_of(vec![terminal("text", "media:enc=utf8", false, vec![b"the result"])]);
            let options = emit_options(Some(dir.path()), true, named("report", given.to_str().unwrap()), &[("text", "txt")]);
            let written = emit_terminals(&result, &options, &mut Vec::new()).unwrap();
            assert_eq!(written, vec![dir.path().join("report.txt.txt")], "{input}");
            assert_eq!(std::fs::read(&given).unwrap(), b"the input", "{input} is as it was");
        }
    }

    // TEST24862: where --output names a file, the one value is that file, its path
    // printed as given; one that came to be there is not overwritten without
    // --force; and what is not one single value is refused, handed back, and
    // makes nothing of that name.
    #[test]
    fn test24862_the_one_result_is_the_file_output_names() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("new");
        let options = |force: bool| EmitOptions {
            file: Some("sound.m4a".to_string()),
            ..emit_options(Some(&out), force, named("clip", "clip.mp4"), &[("thumb", "m4a"), ("text", "words")])
        };
        let one = |bytes: &'static [u8]| result_of(vec![terminal("thumb", "media:ext=m4a;audio", false, vec![bytes])]);
        let mut stdout: Vec<u8> = Vec::new();
        let written = emit_terminals(&one(b"first"), &options(false), &mut stdout).unwrap();
        assert_eq!(written, vec![out.join("sound.m4a")]);
        assert_eq!(String::from_utf8(stdout).unwrap(), format!("{}\n", out.join("sound.m4a").display()));
        assert_eq!(std::fs::read(out.join("sound.m4a")).unwrap(), b"first");

        let refusal = emit_terminals(&one(b"second"), &options(false), &mut Vec::new()).unwrap_err();
        assert!(refusal.reason.contains("refusing to overwrite"), "{}", refusal.reason);
        assert_eq!(refusal.unsaved.len(), 1);
        assert_eq!(std::fs::read(out.join("sound.m4a")).unwrap(), b"first");
        emit_terminals(&one(b"second"), &options(true), &mut Vec::new()).unwrap();
        assert_eq!(std::fs::read(out.join("sound.m4a")).unwrap(), b"second");
        std::fs::remove_file(out.join("sound.m4a")).unwrap();

        for several in [
            result_of(vec![terminal("thumb", "media:ext=m4a;audio", true, vec![b"a", b"b"])]),
            result_of(vec![
                terminal("thumb", "media:ext=m4a;audio", false, vec![b"a"]),
                terminal("text", "media:enc=utf8", false, vec![b"b"]),
            ]),
        ] {
            let refusal = emit_terminals(&several, &options(false), &mut Vec::new()).unwrap_err();
            assert!(refusal.reason.contains("sound.m4a"), "{}", refusal.reason);
            assert_eq!(refusal.unsaved.len(), 2, "both are handed back");
            assert!(!out.join("sound.m4a").exists());
        }
    }

    // TEST8566: two strands of one invocation whose results would share a
    // path are refused, even with --force: the later strand never overwrites
    // what the earlier one wrote, and what it made is handed back.
    #[test]
    fn test8566_strands_of_one_invocation_never_share_a_path() {
        let dir = tempfile::tempdir().unwrap();
        let invocation = WrittenPaths::new();
        let strand = |text: &'static [u8], force: bool| {
            let result = result_of(vec![
                terminal("thumb", "media:ext=png;image", false, vec![b"png"]),
                terminal("text", "media:enc=utf8", false, vec![text]),
            ]);
            let options = EmitOptions {
                written: invocation.clone(),
                ..emit_options(Some(dir.path()), force, named("doc", "scans/doc.png"), &[("thumb", "thumb"), ("text", "text")])
            };
            emit_terminals(&result, &options, &mut Vec::new())
        };
        strand(b"first", false).unwrap();
        let refusal = strand(b"second", true).unwrap_err();
        assert_eq!(
            refusal.reason,
            format!(
                "two results would both be written as {}: from scans/doc.png and scans/doc.png",
                dir.path().join("doc.thumb.png").display()
            )
        );
        assert!(refusal.written.is_empty());
        assert_eq!(refusal.unsaved.len(), 2, "what the later strand made is handed back");
        assert_eq!(std::fs::read(dir.path().join("doc.text.txt")).unwrap(), b"first");

        // A later invocation, with --force, replaces what an earlier one left.
        let later = emit_options(Some(dir.path()), true, named("doc", "scans/doc.png"), &[("thumb", "thumb"), ("text", "text")]);
        let result = result_of(vec![
            terminal("thumb", "media:ext=png;image", false, vec![b"png"]),
            terminal("text", "media:enc=utf8", false, vec![b"third"]),
        ]);
        emit_terminals(&result, &later, &mut Vec::new()).unwrap();
        assert_eq!(std::fs::read(dir.path().join("doc.text.txt")).unwrap(), b"third");
    }

    // TEST8565: with --force, a sequence's directory that is there already is
    // replaced whole, so no item of an earlier run stays among the new ones.
    #[test]
    fn test8565_force_replaces_a_sequences_directory_whole() {
        let dir = tempfile::tempdir().unwrap();
        let earlier = dir.path().join("report.pages");
        std::fs::create_dir(&earlier).unwrap();
        std::fs::write(earlier.join("1.txt"), b"old one").unwrap();
        std::fs::write(earlier.join("3.txt"), b"old three").unwrap();
        let result = result_of(vec![terminal("output", "media:enc=utf8", true, vec![b"new one", b"new two"])]);
        let refused = emit_terminals(&result, &emit_options(Some(dir.path()), false, named("report", "report.pdf"), &[("output", "pages")]), &mut Vec::new());
        assert!(refused.is_err(), "without --force an existing result is kept");
        assert_eq!(std::fs::read(earlier.join("3.txt")).unwrap(), b"old three");
        emit_terminals(&result, &emit_options(Some(dir.path()), true, named("report", "report.pdf"), &[("output", "pages")]), &mut Vec::new())
            .unwrap();
        assert_eq!(listed(&earlier), vec!["1.txt", "2.txt"]);
        assert_eq!(std::fs::read(earlier.join("1.txt")).unwrap(), b"new one");
    }
}
