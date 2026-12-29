//! Which of the machines a planner found are offered first.
//!
//! The planner finds many machines that make what is asked. Whoever offers
//! them to a person, the `capdag` command or an app, puts them in the one
//! order the proved model decides (`formal/CapDAG/Offer`: `arrange`): the
//! plain ways first, the first of them the one recommended; the less direct
//! ones after them; and apart, those that cannot run on this machine. This
//! reads what the model asks of each machine from its steps and their
//! definitions, and decides nothing itself.
//!
//! ```text
//! let mut ways = Ways::new(&registry, several_inputs).await?;
//! for notation in &notations { ways.add(notation).await?; }
//! let arranged = ways.arrange(&hosted);
//! ```

use crate::cap::definition::Cap;
use crate::fabric::registry::{FabricRegistry, FabricRegistryError};
use crate::formal::offer as model;
use crate::machine::{parse_machine_async, Machine, MachineEdge, MachineParseError, MachineStrand};
use crate::urn::cap_urn::CapEffect;
use crate::urn::media_urn::{MediaUrn, MediaUrnError};

/// What stands at a result of a way: one value for each input or one made of
/// them all, how deep in parts, and whether a join led to it.
pub use crate::formal::offer::Stands;

/// Why the ways could not be put in order.
#[derive(Debug, thiserror::Error)]
pub enum WaysError {
    /// A step's definition could not be had.
    #[error("the definition of a way's step could not be had: {0}")]
    Definition(#[from] FabricRegistryError),
    /// A way's notation is no machine.
    #[error("a way could not be read back from its notation: {0}")]
    Notation(#[from] MachineParseError),
    /// A step's definition names a media type that is none.
    #[error("the definition of '{cap}' names a media type that cannot be read: {error}")]
    Media { cap: String, error: MediaUrnError },
}

/// The machines that make one thing, as they are put in order: added in the
/// planner's order ([`add`](Self::add)), then arranged
/// ([`arrange`](Self::arrange)).
pub struct Ways<'r> {
    registry: &'r FabricRegistry,
    /// Whether the ways are given several inputs.
    many: bool,
    /// The fabric's abstract capabilities, the narrowest first: a capability
    /// is a case of the nearest one above it.
    abstracts: Vec<Cap>,
    /// The capabilities of the ways, each once: the model knows a step by its
    /// capability's place here.
    caps: Vec<Cap>,
    ways: Vec<Facts>,
}

/// What the model asks of one way.
struct Facts {
    strands: lungo::List<model::Strand>,
    /// Its steps' capabilities, by their places in `caps`.
    steps: Vec<usize>,
    /// What it reads the inputs as, their file type left out.
    reads: Vec<MediaUrn>,
}

/// Where each way is put, by its place among those added.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Arranged {
    /// Listed at once, the recommended one first.
    pub first: Vec<usize>,
    /// Less direct.
    pub more: Vec<usize>,
    /// Not to be run on this machine.
    pub left_out: Vec<usize>,
    /// The only way there is, when it makes something of what it is given: it
    /// may be taken without asking.
    pub taken: Option<usize>,
    /// The steps each way added is said by, as places in [`Ways::cap`]: all
    /// of them, but for a last step every way listed first shares.
    pub worded: Vec<Vec<usize>>,
}

impl Arranged {
    /// The ways offered, in the order they are offered.
    pub fn offered(&self) -> impl Iterator<Item = usize> + '_ {
        self.first.iter().chain(&self.more).copied()
    }
}

impl<'r> Ways<'r> {
    /// No ways yet. `many`: they are given several inputs.
    pub async fn new(registry: &'r FabricRegistry, many: bool) -> Result<Ways<'r>, WaysError> {
        let mut abstracts: Vec<Cap> =
            registry.get_cached_caps().await?.into_iter().filter(Cap::is_abstract).collect();
        abstracts.sort_by(|a, b| b.urn.specificity().cmp(&a.urn.specificity()).then_with(|| a.urn.cmp(&b.urn)));
        Ok(Ways { registry, many, abstracts, caps: Vec::new(), ways: Vec::new() })
    }

    /// Add a way by its machine's notation, after those the planner gave
    /// before it. Its place is how many were added before it.
    ///
    /// The notation, and not the machine at hand: a machine made of a route
    /// holds at its input the source the route was planned from, the same for
    /// every way, while one read from its text holds what its steps read it
    /// as, which is what tells a close reading from a loose one.
    pub async fn add(&mut self, notation: &str) -> Result<usize, WaysError> {
        let machine = parse_machine_async(notation, self.registry).await?;
        let mut strands = Vec::with_capacity(machine.strands().len());
        let mut numbers = Vec::new();
        for strand in machine.strands() {
            let mut steps = Vec::with_capacity(strand.edges().len());
            for edge in strand.edges() {
                let cap = self.registry.get_cap(&edge.cap_urn.to_string()).await?;
                let number = self.number(&cap);
                let kind = match self.abstracts.iter().find(|kind| cap.urn.conforms_to(&kind.urn)).cloned() {
                    Some(kind) => self.number(&kind),
                    None => number,
                };
                numbers.push(number);
                steps.push(step(strand, edge, &cap, number, kind)?);
            }
            strands.push(model::Strand {
                steps: steps.into_iter().collect(),
                ends: strand.output_anchor_ids().iter().map(|id| nat(*id as usize)).collect(),
            });
        }
        self.ways.push(Facts { strands: strands.into_iter().collect(), steps: numbers, reads: reads(&machine) });
        Ok(self.ways.len() - 1)
    }

    /// The capability at a place of the table the ways name their steps by.
    pub fn cap(&self, place: usize) -> &Cap {
        &self.caps[place]
    }

    /// The steps of the way at `place`, in order, as places in
    /// [`cap`](Self::cap).
    pub fn steps(&self, place: usize) -> &[usize] {
        &self.ways[place].steps
    }

    /// What the way at `place` gives: what stands at each of its results.
    pub fn results(&self, place: usize) -> Vec<Stands> {
        model::results(self.many, self.ways[place].strands.clone()).iter().cloned().collect()
    }

    /// The first step of the way at `place` that passes on what it is given,
    /// all of it or some, and makes nothing of it.
    pub fn passing_step(&self, place: usize) -> Option<&Cap> {
        self.ways[place].steps.iter().map(|at| &self.caps[*at]).find(|cap| passes(cap))
    }

    /// Put the ways in order. `hosted` says of each, in the order they were
    /// added, whether every cartridge it needs is on this machine or has a
    /// build for it.
    ///
    /// # Panics
    /// When `hosted` does not say it of each way added.
    pub fn arrange(&self, hosted: &[bool]) -> Arranged {
        assert_eq!(hosted.len(), self.ways.len(), "whether it can run here is said of every way");
        // Ways that read the same are told apart once.
        let mut readings: Vec<&[MediaUrn]> = Vec::new();
        let reading_of: Vec<usize> = self
            .ways
            .iter()
            .map(|way| {
                readings.iter().position(|known| *known == way.reads.as_slice()).unwrap_or_else(|| {
                    readings.push(&way.reads);
                    readings.len() - 1
                })
            })
            .collect();
        let hosted_readings: Vec<usize> =
            (0..readings.len()).filter(|r| reading_of.iter().zip(hosted).any(|(of, here)| of == r && *here)).collect();
        let closest: Vec<bool> = readings
            .iter()
            .map(|reading| !hosted_readings.iter().any(|other| closer(readings[*other], reading)))
            .collect();
        let ways: Vec<model::Way> = self
            .ways
            .iter()
            .zip(hosted)
            .zip(&reading_of)
            .map(|((way, hosted), reading)| model::describe(self.many, *hosted, closest[*reading], way.strands.clone()))
            .collect();
        let placed = model::arrange(!self.many, ways.iter().cloned().collect());
        let first = places(&placed.first);
        let shared = model::shared_end(first.iter().map(|k| ways[*k].clone()).collect());
        Arranged {
            more: places(&placed.more),
            left_out: places(&placed.left_out),
            taken: placed.taken.as_ref().map(place),
            worded: ways.iter().map(|way| places(&model::worded(shared.clone(), way.steps.clone()))).collect(),
            first,
        }
    }

    fn number(&mut self, cap: &Cap) -> usize {
        self.caps.iter().position(|known| known.urn.is_equivalent(&cap.urn)).unwrap_or_else(|| {
            self.caps.push(cap.clone());
            self.caps.len() - 1
        })
    }
}

/// Whether a step's output is its input as it is: it makes nothing of it.
fn passes(cap: &Cap) -> bool {
    cap.urn.effect() == CapEffect::None
}

/// A step, as the model asks of it.
fn step(strand: &MachineStrand, edge: &MachineEdge, cap: &Cap, number: usize, kind: usize) -> Result<model::Step, WaysError> {
    let same = |urn: &MediaUrn, declared: &str| {
        urn.is_equivalent_str(declared).map_err(|error| WaysError::Media { cap: cap.urn.to_string(), error })
    };
    let mut takes = Vec::new();
    for binding in &edge.assignment {
        let Some(node) = binding.node() else { continue };
        let mut several = false;
        for arg in cap.args.iter().filter(|arg| arg.is_sequence) {
            several |= same(&binding.cap_arg_media_urn, &arg.media_urn)?;
        }
        takes.push(model::Taken {
            node: nat(node as usize),
            several,
            inside: edge.outputs.iter().any(|output| output.output_media_urn.conforms_to(&binding.cap_arg_media_urn)),
        });
    }
    let mut gives = Vec::with_capacity(edge.outputs.len());
    for output in &edge.outputs {
        let mut several = false;
        for declared in cap.outputs.iter().filter(|declared| declared.is_sequence) {
            several |= same(&output.output_media_urn, &declared.media_urn)?;
        }
        gives.push(model::Given { node: nat(output.node as usize), several });
    }
    let mut sources = edge.source_nodes();
    let same_type = match (sources.next(), sources.next(), edge.outputs.as_slice()) {
        (Some(from), None, [output]) => strand.node_urn(from).is_equivalent(strand.node_urn(output.node)),
        _ => false,
    };
    Ok(model::Step {
        cap: nat(number),
        kind: nat(kind),
        passes: passes(cap),
        same_type,
        takes: takes.into_iter().collect(),
        gives: gives.into_iter().collect(),
    })
}

/// What a machine reads its inputs as. That a value is a file of some type is
/// left out: a step that takes prose reads a `.txt` as closely as one that
/// takes the file.
fn reads(machine: &Machine) -> Vec<MediaUrn> {
    machine.strands().iter().flat_map(MachineStrand::input_anchors).map(|media| media.without_tag("ext")).collect()
}

/// Whether a way that reads the inputs as `a` reads them more closely than one
/// that reads them as `b`, as the model decides it (`readsCloser`).
fn closer(a: &[MediaUrn], b: &[MediaUrn]) -> bool {
    let formal = |of: &[MediaUrn]| of.iter().map(|media| media.formal().clone()).collect();
    crate::formal::exec::reads_closer(formal(a), formal(b))
}

fn nat(n: usize) -> lungo::Nat {
    lungo::Nat::from(n as u64)
}

fn place(n: &lungo::Nat) -> usize {
    n.to_u64().expect("the model names a way or a step by a place it was given") as usize
}

fn places(of: &lungo::List<lungo::Nat>) -> Vec<usize> {
    of.iter().map(place).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine::test_fixtures::{build_cap, registry_with, seed_media_titles};

    const PDF: &str = "media:document;ext=pdf";
    const TEXT: &str = "media:enc=utf8;ext=txt;text=prose";
    const PROSE: &str = "media:enc=utf8;text=prose";
    const PNG: &str = "media:ext=png;image";
    const CSV: &str = "media:enc=utf8;ext=csv;fmt=csv;list;record";
    const RECORDS: &str = "media:enc=utf8;fmt=csv;list;record";
    const PLAIN: &str = "media:enc=utf8";
    const YAML: &str = "media:enc=utf8;ext=yaml;fmt=yaml";

    /// A capability from one type to another, by its own name, and whether it
    /// takes and gives several values.
    fn cap(from: &str, name: &str, to: &str, takes_several: bool, gives_several: bool) -> Cap {
        let mut cap = build_cap(&format!("cap:in=\"{from}\";{name};out=\"{to}\""), name, &[from], to);
        cap.args[0].is_sequence = takes_several;
        cap.outputs[0].is_sequence = gives_several;
        cap
    }

    fn fabric() -> FabricRegistry {
        let registry = registry_with(vec![
            cap(PDF, "extract", TEXT, false, true),
            cap(PROSE, "join", TEXT, true, false),
            cap(PROSE, "summarize", TEXT, false, false),
            cap(PDF, "pictures", PNG, false, true),
            cap(PNG, "read", TEXT, false, false),
            cap(RECORDS, "convert", YAML, false, false),
            cap(PLAIN, "wrap", YAML, false, false),
            cap(RECORDS, "merge", YAML, true, false),
        ]);
        seed_media_titles(&registry, &[PDF, TEXT, PROSE, PNG, CSV, RECORDS, PLAIN, YAML]);
        registry
    }

    /// The notation of the machine that takes `steps` one after another.
    async fn notation(registry: &FabricRegistry, steps: &[&str]) -> String {
        let caps = registry.get_cached_caps().await.expect("the caps are at hand");
        let named = |name: &str| caps.iter().find(|cap| cap.title == name).unwrap_or_else(|| panic!("no capability {name}"));
        let mut notation = String::new();
        for (at, step) in steps.iter().enumerate() {
            notation.push_str(&format!("[s{at} {}]", named(step).urn));
        }
        for at in 0..steps.len() {
            notation.push_str(&format!("[n{at} -> s{at} -> n{}]", at + 1));
        }
        notation
    }

    /// The ways of `steps` put in order, and what of them can run here.
    async fn arranged(registry: &FabricRegistry, many: bool, ways: &[&[&str]], hosted: &[bool]) -> Arranged {
        let mut table = Ways::new(registry, many).await.expect("the fabric is read");
        for steps in ways {
            table.add(&notation(registry, steps).await).await.expect("the way is read");
        }
        table.arrange(hosted)
    }

    // TEST2360: of the ways from a PDF to a text, the whole text comes first,
    // then the text of each page, then the summary of the whole; the summary
    // of each page and what takes more work are less direct, whatever order
    // the search found them in, and nothing found is lost.
    #[tokio::test]
    async fn test2360_the_whole_text_of_a_pdf_is_offered_first() {
        let registry = fabric();
        let ways: [&[&str]; 6] = [
            &["extract", "join"],
            &["extract"],
            &["extract", "join", "summarize"],
            &["extract", "summarize"],
            &["pictures", "read", "join"],
            &["pictures", "read"],
        ];
        let placed = arranged(&registry, false, &ways, &[true; 6]).await;
        assert_eq!(placed.first, [0, 1, 2]);
        assert_eq!(placed.offered().collect::<Vec<_>>(), [0, 1, 2, 3, 4, 5]);
        assert!(placed.left_out.is_empty() && placed.taken.is_none());

        // One that cannot run here is offered nowhere, and the next stands first.
        let placed = arranged(&registry, false, &ways, &[false, true, true, true, true, true]).await;
        assert_eq!(placed.left_out, [0]);
        assert!(!placed.offered().any(|k| k == 0));
    }

    // TEST2361: one CSV is read as a CSV before it is read as plain text, and
    // converted before it is merged with nothing; several CSVs are merged and
    // converted alike. A plain reading is offered first only where no closer
    // one can run here.
    #[tokio::test]
    async fn test2361_one_file_is_read_closely_and_merged_with_nothing_last() {
        let registry = fabric();
        let ways: [&[&str]; 3] = [&["merge"], &["wrap"], &["convert"]];
        let one = arranged(&registry, false, &ways, &[true; 3]).await;
        assert_eq!((one.first, one.more), (vec![2], vec![0, 1]));
        let three = arranged(&registry, true, &ways, &[true; 3]).await;
        assert_eq!((three.first, three.more), (vec![0, 2], vec![1]));
        let only_text = arranged(&registry, false, &ways, &[false, true, false]).await;
        assert_eq!((only_text.first, only_text.taken), (vec![1], Some(1)));
    }

    // TEST2362: what a way gives of several files is said of its results: one
    // for each file, several for each, or one of all of them.
    #[tokio::test]
    async fn test2362_what_a_way_gives_of_several_files() {
        let registry = fabric();
        let mut ways = Ways::new(&registry, true).await.expect("the fabric is read");
        for steps in [&["extract", "join"][..], &["extract"], &["extract", "join", "join"], &["merge"]] {
            ways.add(&notation(&registry, steps).await).await.expect("the way is read");
        }
        let given = |k: usize| {
            let results = ways.results(k);
            assert_eq!(results.len(), 1);
            (results[0].each, place(&results[0].parts), results[0].joined)
        };
        assert_eq!(given(0), (true, 0, true), "one text for each file, by a join");
        assert_eq!(given(1), (true, 1, false), "the pages of each file");
        assert_eq!(given(2), (false, 0, true), "one text of all of them");
        assert_eq!(given(3), (false, 0, false), "one of all of them, by no join of parts");
    }
}
