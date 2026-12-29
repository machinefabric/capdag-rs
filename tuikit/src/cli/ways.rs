//! What a person is offered to choose from: what their inputs can become, and
//! the ways that make it.
//!
//! The planner finds forms and machines; what is offered of them, and in what
//! order, is the model's decision (`Ways.lean`: [`f::arrange`],
//! [`f::form_rows`]). This gathers what the model asks of each way, and says
//! each in words: a form by its short name (`json`), a way by its steps'
//! titles, how many steps the run counts, whether it uses a model and how much
//! it downloads. A media URN or machine notation is shown on request (`-v`)
//! and in `--json`, never in a list a person chooses from.

use std::sync::Arc;

use capdag::fabric::registry::{FabricRegistry, FabricRegistryError};
use capdag::machine::{Machine, MachineStrand};
use capdag::planner as p;
use capdag::{Cap, CapEffect, MediaUrn};

use super::ask::{Choice, Question};
use super::ctx::{self, registry_failure, Ctx};
use super::error::{CliError, CliResult};
use super::formal::{self as f, index, list, nat};
use super::host::CartridgeStore;
use super::line::{self, PlanFacts, World};
use super::names;
use super::term::emit_record;

/// How much a way downloads before it runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Download {
    /// Everything it needs is on this machine.
    Nothing,
    /// The registry lists the builds it needs: this many bytes.
    Bytes(u64),
    /// Something it needs is not on this machine, and no registry was read to
    /// say how much it is.
    Unknown,
}

/// A planned machine, as it is offered.
#[derive(Debug, Clone)]
pub struct Way {
    /// The machine in alias form, a step a line.
    pub notation: String,
    pub canonical: String,
    pub steps: usize,
    /// Its steps' titles, the one the question already says left out.
    pub words: Vec<String>,
    /// Whether a step of it uses a model.
    pub model: bool,
    /// The first of its steps that passes on what it is given, all of it or
    /// some, and makes nothing of it, by its title.
    pub passes: Option<String>,
    pub download: Download,
    /// What comes out of several inputs: "one yaml for each file". Empty for
    /// one input, where there is nothing to choose.
    pub gives: String,
}

impl Way {
    /// The way in words: "Convert CSV to JSON, then Convert JSON to YAML".
    pub fn said(&self) -> String {
        self.words.join(", then ")
    }

    /// What it takes to run: "2 steps · uses a model · downloads 48 MB".
    pub fn detail(&self, recommended: bool) -> String {
        let mut parts = Vec::new();
        if !self.gives.is_empty() {
            parts.push(self.gives.clone());
        }
        parts.push(steps_said(self.steps));
        if self.model {
            parts.push("uses a model".into());
        }
        match &self.download {
            Download::Nothing => {}
            Download::Bytes(bytes) => parts.push(format!("downloads {}", size_said(*bytes))),
            Download::Unknown => parts.push("needs a download".into()),
        }
        if recommended {
            parts.push("recommended".into());
        }
        parts.join(" · ")
    }

    /// The machine on one line, as `capdag run` takes it.
    pub fn on_one_line(&self) -> String {
        self.notation.replace('\n', "")
    }
}

/// A way that is not offered: a cartridge it needs cannot be had here.
#[derive(Debug, Clone)]
pub struct LeftOut {
    pub way: Way,
    pub reason: String,
}

/// "1 step", "3 steps".
pub fn steps_said(n: usize) -> String {
    format!("{n} step{}", if n == 1 { "" } else { "s" })
}

/// A size as a person reads it: "48 MB", "1.2 GB".
pub fn size_said(bytes: u64) -> String {
    const MB: u64 = 1_000_000;
    // Counted in tenths of a GB from where whole MB would round up to 1000.
    if bytes < MB {
        "less than 1 MB".to_string()
    } else if bytes < 1000 * MB - MB / 2 {
        format!("{} MB", (bytes + MB / 2) / MB)
    } else {
        let tenths = (bytes + 50 * MB) / (100 * MB);
        format!("{}.{} GB", tenths / 10, tenths % 10)
    }
}

/// What a line's inputs are called where they are asked about: one file by its
/// name, several by how many they are.
pub fn inputs_said(tables: &line::Tables, inputs: &[f::Positional]) -> String {
    match inputs {
        [f::Positional::Path { p }] => tables.files[index(p)].path.display().to_string(),
        [f::Positional::Stdin] => "stdin".to_string(),
        [f::Positional::Live { r }] => format!("the live source {}", tables.lives[index(r)]),
        several if several.iter().all(|x| matches!(x, f::Positional::Path { .. })) => format!("these {} files", several.len()),
        several => format!("these {} inputs", several.len()),
    }
}

// =============================================================================
// What the inputs can become
// =============================================================================

/// A row of what the inputs can become: every form of one short name.
#[derive(Debug, Clone)]
pub struct Form {
    /// Its short name (`json`); its title, for a form no short name reaches.
    pub name: String,
    pub title: String,
    /// What `--to` takes for it.
    pub value: String,
    /// How many steps the shortest way to it has.
    pub steps: usize,
}

/// A form's short name and what `--to` takes for it: its alias, else its file
/// extension where `--to <extension>` finds it, else its title and its URN.
async fn named(registry: &FabricRegistry, target: &p::ConvergentTargetInfo, title: &str) -> CliResult<(String, String)> {
    let urn = target.media_def.to_string();
    if let Some(alias) = registry.display_alias_for_urn(&urn).map_err(registry_failure)? {
        return Ok((alias.clone(), alias));
    }
    if let Some(extension) = target.media_def.extension() {
        if let Some(asked) = line::media_type(registry, extension).await? {
            if target.bookends.iter().any(|file| file.conforms_to(&asked)) {
                return Ok((extension.to_string(), extension.to_string()));
            }
        }
    }
    Ok((title.to_string(), urn))
}

/// A target's title, or, with no title at hand for any reason but a registry
/// that cannot read what it holds, the planner's name for it.
fn title_of(registry: &FabricRegistry, target: &p::ConvergentTargetInfo) -> CliResult<String> {
    match registry.get_cached_media_title(&target.media_def.to_string()) {
        Ok(title) => Ok(title),
        Err(poisoned @ FabricRegistryError::LockPoisoned(_)) => Err(registry_failure(poisoned)),
        Err(_) => Ok(target.display_name.clone()),
    }
}

/// What the inputs of `plan` can become, a row for each short name, in the
/// planner's order. A row has the title of its widest form (`JSON File`, not
/// `JSON List File`), and the steps of its nearest.
pub async fn forms(registry: &FabricRegistry, plan: &PlanFacts) -> CliResult<Vec<Form>> {
    let mut named_targets = Vec::with_capacity(plan.targets.len());
    for target in &plan.targets {
        let title = title_of(registry, target)?;
        let (name, value) = named(registry, target, &title).await?;
        named_targets.push((name, value, title, target));
    }
    let mut names: Vec<&str> = Vec::new();
    let numbers: Vec<usize> = named_targets
        .iter()
        .map(|(name, ..)| {
            names.iter().position(|seen| *seen == name.as_str()).unwrap_or_else(|| {
                names.push(name);
                names.len() - 1
            })
        })
        .collect();
    Ok(f::form_rows(list(numbers.iter().map(|n| nat(*n))))
        .iter()
        .map(|at| {
            let (name, value, title, _) = &named_targets[index(at)];
            let same: Vec<_> = named_targets.iter().filter(|(other, ..)| other == name).collect();
            Form {
                name: name.clone(),
                value: value.clone(),
                title: same
                    .iter()
                    .min_by_key(|(_, _, _, target)| target.media_def.specificity())
                    .map_or_else(|| title.clone(), |(_, _, widest, _)| widest.clone()),
                steps: same.iter().map(|(_, _, _, target)| target.min_total_steps.max(0) as usize).min().unwrap_or(0),
            }
        })
        .collect())
}

/// The question a person is asked of what the inputs become.
pub fn form_question(plan: &PlanFacts) -> Question {
    Question { heading: format!("What should {} become?", plan.asked), what: "what to make".into(), flag: "--to ".into(), first: None, counted: "" }
}

/// The forms as a person chooses among them.
pub fn form_choices(forms: &[Form]) -> Vec<Choice> {
    forms
        .iter()
        .map(|form| Choice {
            label: form.name.clone(),
            detail: format!("{} · {}", form.title, steps_said(form.steps)),
            urn: None,
            value: form.value.clone(),
        })
        .collect()
}

/// Every form the planner found as a record, each with the short name its row
/// has, the title, and what it may be.
pub async fn emit_forms(registry: &FabricRegistry, plan: &PlanFacts) -> CliResult<()> {
    for target in &plan.targets {
        let title = title_of(registry, target)?;
        let (name, value) = named(registry, target, &title).await?;
        let urn = target.media_def.to_string();
        emit_record(&serde_json::json!({
            "type": "target",
            "name": name,
            "to": value,
            "title": title,
            "alias": registry.display_alias_for_urn(&urn).map_err(registry_failure)?,
            "urn": urn,
            "steps": target.min_total_steps,
            "combines": target.apex.is_some(),
            "file_types": target.bookends.iter().map(ToString::to_string).collect::<Vec<_>>(),
            "live_output": target.output.as_ref().map(ToString::to_string),
        }));
    }
    Ok(())
}

/// What the inputs can become, where nobody can be asked: what was asked is
/// not settled, and the flag that settles it.
pub async fn forms_unsettled(ctx: &Ctx, world: &World<'_>, plan: &PlanFacts, inputs: &str) -> CliResult<CliError> {
    if ctx.term.json {
        emit_forms(&world.registry, plan).await?;
    }
    let forms = forms(&world.registry, plan).await?;
    let mut error = CliError::usage(format!("{} can become several things, and nobody can be asked which", plan.asked));
    for row in form_rows_said(&forms) {
        error = error.context(row);
    }
    Ok(match forms.first() {
        Some(first) => error.hint(format!("say which: {}{inputs} --to {}", super::offer(ctx, &["run"]), super::shell_word(&first.value))),
        None => error.ours(),
    })
}

/// The forms as rows of text: name, title and steps, in columns.
pub fn form_rows_said(forms: &[Form]) -> Vec<String> {
    let wide = |of: fn(&Form) -> &str| forms.iter().map(|form| of(form).chars().count()).max().unwrap_or(0);
    let (name, title) = (wide(|form| &form.name), wide(|form| &form.title));
    forms.iter().map(|form| format!("{:<name$}   {:<title$}   {}", form.name, form.title, steps_said(form.steps))).collect()
}

// =============================================================================
// The ways that make it
// =============================================================================

/// What the model asks of a way, and what is said of it.
struct Found {
    way: Way,
    /// Its steps' capabilities, by their place in the table of them.
    steps: Vec<usize>,
    kinds: Vec<usize>,
    merges: bool,
    /// Those of `steps` that join parts into one value.
    joins: Vec<usize>,
    /// Whether it gives one result for the whole of each input, by a join.
    whole: bool,
    /// Whether its last step gives back the type and count it was given.
    keeps: bool,
    /// Whether one step ends it, and that step makes something.
    one_end: bool,
    /// What it reads the inputs as, their file type left out.
    reads: Vec<MediaUrn>,
    /// Why it cannot run here, when it cannot.
    refused: Option<String>,
}

/// The ways offered, and those left out.
pub struct Offered {
    /// First the ways listed at once, the recommended one first, then the less
    /// direct ones.
    pub ways: Vec<Way>,
    /// How many of `ways` are listed at once.
    pub first: usize,
    pub left_out: Vec<LeftOut>,
    /// Whether the line settles on the only way there is, asking nobody.
    pub settled: bool,
}

/// The capabilities of the ways, each once: a way names its steps by their
/// place here.
#[derive(Default)]
struct Caps {
    caps: Vec<Cap>,
}

impl Caps {
    fn number(&mut self, cap: &Cap) -> usize {
        match self.caps.iter().position(|known| known.urn.is_equivalent(&cap.urn)) {
            Some(at) => at,
            None => {
                self.caps.push(cap.clone());
                self.caps.len() - 1
            }
        }
    }
}

/// What installing a capability's cartridge takes on this machine.
enum Need {
    /// Its cartridge, by id, and the bytes it downloads.
    Bytes { cartridge: String, bytes: u64 },
    Unknown,
    /// It cannot be had here: why.
    Refused(String),
}

/// What `cap`, which no cartridge here provides, takes from the registry.
async fn need_of(store: Option<&dyn CartridgeStore>, cap: &Cap) -> Need {
    let Some(store) = store else {
        return Need::Unknown;
    };
    let providers = store.providers_of(&cap.urn.to_string()).await;
    let mut refusals = Vec::new();
    for id in providers {
        match store.download_of(&id).await {
            Ok(bytes) => return Need::Bytes { cartridge: id, bytes },
            Err(reason) => refusals.push(reason),
        }
    }
    Need::Refused(if refusals.is_empty() {
        format!("no cartridge in the registry provides \"{}\"", cap.title)
    } else {
        refusals.join("; ")
    })
}

/// The planner's `candidates` as they are offered to make `made` of `inputs`
/// inputs. `here` is every cap a cartridge on this machine provides; `store`
/// the registry, when it could be read.
pub async fn offer(
    registry: &Arc<FabricRegistry>,
    here: &[capdag::CapUrn],
    store: Option<&dyn CartridgeStore>,
    candidates: &[p::PlanCandidate],
    made: &str,
    inputs: usize,
) -> CliResult<Offered> {
    // The narrowest first: a capability is a case of the nearest one above it.
    let mut abstracts: Vec<Cap> =
        registry.get_cached_caps().await.map_err(registry_failure)?.into_iter().filter(Cap::is_abstract).collect();
    abstracts.sort_by_key(|cap| (std::cmp::Reverse(cap.urn.specificity()), cap.urn.to_string()));
    let mut table = Caps::default();
    let mut found = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        found.push(find(registry, here, store, &abstracts, &mut table, candidate, made, inputs).await?);
    }
    let facts: Vec<f::Way> = found
        .iter()
        .map(|way| f::Way {
            steps: list(way.steps.iter().map(|n| nat(*n))),
            kinds: list(way.kinds.iter().map(|n| nat(*n))),
            hosted: way.refused.is_none(),
            closest: !found.iter().any(|other| other.refused.is_none() && closer(&other.reads, &way.reads)),
            merges: way.merges,
            joins: list(way.joins.iter().map(|n| nat(*n))),
            whole: way.whole,
            keeps: way.keeps,
            passes: way.way.passes.is_some(),
            one_end: way.one_end,
        })
        .collect();
    let arranged = f::arrange(inputs == 1, list(facts.iter().cloned()));
    let places = |of: &lungo::List<lungo::Nat>| of.iter().map(index).collect::<Vec<usize>>();
    let (first, more, left_out) = (places(&arranged.first), places(&arranged.more), places(&arranged.left_out));
    let shared = f::shared_end(list(first.iter().map(|&k| facts[k].clone())));
    for way in &mut found {
        way.way.words = f::worded(shared.clone(), list(way.steps.iter().map(|n| nat(*n))))
            .iter()
            .map(|n| table.caps[index(n)].title.clone())
            .collect();
    }
    Ok(Offered {
        ways: first.iter().chain(&more).map(|&k| found[k].way.clone()).collect(),
        first: first.len(),
        settled: arranged.taken.is_some(),
        left_out: left_out
            .iter()
            .map(|&k| LeftOut { way: found[k].way.clone(), reason: found[k].refused.clone().unwrap_or_default() })
            .collect(),
    })
}

/// Whether `a` reads the inputs more closely than `b`: everything it reads
/// refines something `b` reads, and something strictly.
fn closer(a: &[MediaUrn], b: &[MediaUrn]) -> bool {
    a.len() == b.len()
        && a.iter().all(|x| b.iter().any(|y| x.conforms_to(y)))
        && a.iter().any(|x| !b.iter().any(|y| x.is_equivalent(y)))
}

/// What is known of one candidate.
#[allow(clippy::too_many_arguments)]
async fn find(
    registry: &Arc<FabricRegistry>,
    here: &[capdag::CapUrn],
    store: Option<&dyn CartridgeStore>,
    abstracts: &[Cap],
    table: &mut Caps,
    candidate: &p::PlanCandidate,
    made: &str,
    inputs: usize,
) -> CliResult<Found> {
    let machine = capdag::machine::parse_machine_async(&candidate.notation, registry)
        .await
        .map_err(|e| CliError::failed("a planned machine could not be read back").context(e.to_string()).ours())?;
    let notation = names::machine(registry, &machine)
        .map_err(|e| CliError::failed("a planned machine could not be written in alias form").context(e).ours())?;
    let (mut steps, mut kinds) = (Vec::new(), Vec::new());
    let (mut model, mut merges) = (false, false);
    let mut downloads: Vec<(String, u64)> = Vec::new();
    let (mut unknown, mut refused) = (false, None);
    let mut comes: Vec<String> = Vec::new();
    let (mut joins, mut whole, mut keeps) = (Vec::new(), true, false);
    let (mut passes, mut one_end) = (None, machine.strands().len() == 1);
    for strand in machine.strands() {
        let mut caps = Vec::with_capacity(strand.edges().len());
        let mut last_passes = false;
        for edge in strand.edges() {
            let cap = registry.get_cap(&edge.cap_urn.to_string()).await.map_err(ctx::registry_failure)?;
            // A cap that takes a model spec uses a model, default or not.
            model |= cap
                .model_spec_arg()
                .map_err(|e| CliError::failed("a planned machine could not be described").context(e.to_string()).ours())?
                .is_some();
            // Its output is its input as it is: it makes nothing of it.
            let passing = cap.urn.effect() == CapEffect::None;
            if passing {
                passes.get_or_insert_with(|| cap.title.clone());
            }
            last_passes = passing;
            let number = table.number(&cap);
            steps.push(number);
            kinds.push(match abstracts.iter().find(|kind| cap.urn.conforms_to(&kind.urn)) {
                Some(kind) => table.number(kind),
                None => number,
            });
            if !here.iter().any(|provided| provided.is_equivalent(&edge.cap_urn)) {
                match need_of(store, &cap).await {
                    Need::Bytes { cartridge, bytes } => {
                        if !downloads.iter().any(|(known, _)| *known == cartridge) {
                            downloads.push((cartridge, bytes));
                        }
                    }
                    Need::Unknown => unknown = true,
                    Need::Refused(reason) => refused = refused.or(Some(reason)),
                }
            }
            caps.push(cap);
        }
        let flow = Flow::through(strand, &caps, inputs > 1);
        merges |= flow.merges_one;
        let first = steps.len() - caps.len();
        joins.extend(flow.joins.iter().map(|at| steps[first + at]));
        one_end &= !last_passes && flow.outputs.len() == 1;
        whole &= flow.outputs.iter().all(|output| output.is_whole());
        // A way of several strands has no one last step.
        keeps = machine.strands().len() == 1 && flow.keeps;
        for output in flow.outputs {
            let said = output.said(made);
            if !comes.contains(&said) {
                comes.push(said);
            }
        }
    }
    Ok(Found {
        way: Way {
            notation,
            canonical: candidate.notation.clone(),
            steps: candidate.cost.cap_steps,
            words: Vec::new(),
            model,
            passes,
            download: if unknown {
                Download::Unknown
            } else if downloads.is_empty() {
                Download::Nothing
            } else {
                Download::Bytes(downloads.iter().map(|(_, bytes)| bytes).sum())
            },
            gives: if inputs > 1 { comes.join(" and ") } else { String::new() },
        },
        steps,
        kinds,
        merges,
        joins,
        whole,
        keeps,
        one_end,
        reads: reads(&machine),
        refused,
    })
}

/// What a machine reads its inputs as. That a value is a file of some type is
/// left out: a step that takes prose reads a `.txt` as closely as one that
/// takes the file.
fn reads(machine: &Machine) -> Vec<MediaUrn> {
    machine.strands().iter().flat_map(MachineStrand::input_anchors).map(|media| media.without_tag("ext")).collect()
}

/// What stands at a point of a strand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stands {
    /// One for each input, not one made of all of them.
    each: bool,
    /// How deep it is in parts: how many sequences steps gave, one inside
    /// another, it is one item of or holds.
    parts: usize,
    /// Whether a join of parts led to it.
    joined: bool,
}

impl Stands {
    /// What a strand is given: each input itself.
    const GIVEN: Stands = Stands { each: true, parts: 0, joined: false };

    /// One result for the whole of each input, made by a join.
    fn is_whole(self) -> bool {
        self.joined && self.each && self.parts == 0
    }

    /// "one yaml for each file", "one yaml from all of them".
    fn said(self, made: &str) -> String {
        format!(
            "{} {made} {}",
            if self.parts > 0 { "several" } else { "one" },
            if self.each { "for each file" } else { "from all of them" }
        )
    }
}

/// How a step takes what one of its arguments is bound to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Takes {
    /// One value at a time: the step runs for each.
    One,
    /// The parts an earlier step gave, together.
    Parts,
    /// All the inputs together.
    Inputs,
    /// One value alone, where it takes several.
    Alone,
}

impl Takes {
    /// `several`: whether the argument takes several values; `given`, what it
    /// is bound to; `many`, whether the strand is given several inputs.
    fn of(several: bool, given: Stands, many: bool) -> Self {
        match (several, given.parts, given.each && many) {
            (false, ..) => Takes::One,
            // The innermost first: the pages of each file, before the files.
            (true, 1.., _) => Takes::Parts,
            (true, 0, true) => Takes::Inputs,
            (true, 0, false) => Takes::Alone,
        }
    }
}

/// How many values pass through a strand.
struct Flow {
    outputs: Vec<Stands>,
    /// Whether a step that takes several values is given one.
    merges_one: bool,
    /// The places of the steps that join parts into one value, inside what
    /// they take.
    joins: Vec<usize>,
    /// Whether the last step gives back what it was given at its type and
    /// count.
    keeps: bool,
}

impl Flow {
    /// `caps` are the strand's steps' definitions, in its order; `many`,
    /// whether the strand is given several inputs.
    fn through(strand: &MachineStrand, caps: &[Cap], many: bool) -> Self {
        let mut nodes = vec![Stands::GIVEN; strand.nodes().len()];
        let mut flow = Flow { outputs: Vec::new(), merges_one: false, joins: Vec::new(), keeps: false };
        for (at, (edge, cap)) in strand.edges().iter().zip(caps).enumerate() {
            let mut stands = Stands { each: true, parts: 0, joined: false };
            let mut inside = false;
            let mut taken = Vec::new();
            for binding in &edge.assignment {
                let Some(node) = binding.node() else { continue };
                let given = nodes[node as usize];
                let several = cap
                    .args
                    .iter()
                    .any(|arg| arg.is_sequence && binding.cap_arg_media_urn.is_equivalent_str(&arg.media_urn).unwrap_or(false));
                let takes = Takes::of(several, given, many);
                flow.merges_one |= takes == Takes::Alone;
                stands.each &= given.each && takes != Takes::Inputs;
                stands.parts = stands.parts.max(given.parts - usize::from(takes == Takes::Parts));
                stands.joined |= given.joined;
                // One value of the parts, inside what it takes of them.
                inside |= takes == Takes::Parts
                    && edge.outputs.iter().any(|output| output.output_media_urn.conforms_to(&binding.cap_arg_media_urn));
                taken.push((node, takes));
            }
            let gives_several = |of: &MediaUrn| cap.outputs.iter().any(|out| out.is_sequence && of.is_equivalent_str(&out.media_urn).unwrap_or(false));
            let joins = inside && !edge.outputs.iter().any(|output| gives_several(&output.output_media_urn));
            if joins {
                flow.joins.push(at);
                stands.joined = true;
            }
            for output in &edge.outputs {
                let parts = stands.parts + usize::from(gives_several(&output.output_media_urn));
                nodes[output.node as usize] = Stands { parts, ..stands };
            }
            flow.keeps = match (taken.as_slice(), edge.outputs.as_slice()) {
                ([(node, Takes::One)], [output]) => {
                    let (from, to) = (*node as usize, output.node as usize);
                    strand.nodes()[from].is_equivalent(&strand.nodes()[to]) && nodes[from].parts == nodes[to].parts
                }
                _ => false,
            };
        }
        flow.outputs = strand.output_anchor_ids().iter().map(|id| nodes[*id as usize]).collect();
        flow
    }
}

/// The question a person is asked of the ways: `made` is what they make.
pub fn way_question(plan: &PlanFacts) -> Question {
    Question {
        heading: format!("How should {} become {}?", plan.asked, plan.made),
        what: "the way to make it".into(),
        flag: "capdag run ".into(),
        first: Some(plan.first),
        counted: plan.counted(),
    }
}

/// The ways as a person chooses among them, the first recommended when there
/// is another.
pub fn way_choices(plan: &PlanFacts) -> Vec<Choice> {
    plan.described
        .iter()
        .enumerate()
        .map(|(k, way)| Choice {
            label: way.said(),
            detail: way.detail(k == 0 && plan.described.len() > 1 && way.passes.is_none()),
            urn: Some(way.notation.replace('\n', " ")),
            value: way.on_one_line(),
        })
        .collect()
}

/// Every way as a record: those offered, in the order they are offered, then
/// those left out, with why.
pub fn emit_ways(plan: &PlanFacts) {
    let record = |way: &Way, index: Option<usize>, offered: &str, reason: Option<&str>| {
        serde_json::json!({
            "type": "machine",
            "index": index,
            "offered": offered,
            "recommended": index == Some(1) && way.passes.is_none(),
            "reason": reason,
            "words": way.words,
            "gives": if way.gives.is_empty() { None } else { Some(&way.gives) },
            "notation": way.notation,
            "canonical": way.canonical,
            "steps": way.steps,
            "model": way.model,
            "downloads": way.download != Download::Nothing,
            "download_bytes": match way.download {
                Download::Nothing => Some(0),
                Download::Bytes(bytes) => Some(bytes),
                Download::Unknown => None,
            },
        })
    };
    for (k, way) in plan.described.iter().enumerate() {
        emit_record(&record(way, Some(k + 1), if k < plan.first { "first" } else { "more" }, None));
    }
    for left in &plan.left_out {
        emit_record(&record(&left.way, None, "left out", Some(&left.reason)));
    }
}

/// Several ways make what is asked, and nobody can be asked which: the ways
/// listed first, how many more there are, and the line that runs the
/// recommended one. `-v` lists them all, each with its machine.
pub fn ways_unsettled(ctx: &Ctx, plan: &PlanFacts, inputs: &str) -> CliError {
    if ctx.term.json {
        emit_ways(plan);
    }
    let all = ctx.term.verbosity >= 1;
    let mut error = CliError::usage(match plan.described.as_slice() {
        [Way { passes: Some(step), .. }] => format!(
            "the one way to make {} of {} has a step that only passes items on, \"{step}\", and nobody can be asked whether to take it",
            plan.made, plan.asked
        ),
        _ => format!("there are several ways to make {} of {}, and nobody can be asked which", plan.made, plan.asked),
    });
    let shown = if all { plan.described.len() } else { plan.first };
    let wide = shown.to_string().len();
    for (k, way) in plan.described.iter().take(shown).enumerate() {
        error = error.context(format!("{:>wide$}. {}", k + 1, way.said()));
        let under = " ".repeat(wide + 2);
        error = error.context(format!("{under}{}", way.detail(k == 0 && way.passes.is_none())));
        if all {
            error = error.context(format!("{under}{}", way.on_one_line()));
        }
    }
    let more = plan.described.len() - shown;
    if more > 0 {
        let counted = plan.counted();
        let ways = if more == 1 { "way" } else { "ways" };
        let listed = if plan.cut { format!("the first {}", plan.described.len()) } else { "them".to_string() };
        error = error.context(format!("and {counted}{more} longer or less direct {ways}: -v lists {listed}, and writes each way's machine"));
    } else if plan.cut {
        error = error.context(format!("the search stopped at {} ways: there may be more", plan.found()));
    }
    match plan.described.first() {
        Some(first) => {
            let line = format!("{}{inputs}", super::offer(ctx, &["run", &first.on_one_line()]));
            error.hint(if first.passes.is_some() { format!("to take it all the same: {line}") } else { format!("run the recommended one: {line}") })
        }
        None => error.ours(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn media(urn: &str) -> MediaUrn {
        MediaUrn::from_string(urn).unwrap()
    }

    // TEST20234: a size is said in whole MB, in tenths of a GB from there on,
    // and a small one is never "0 MB".
    #[test]
    fn test20234_a_size_is_said_as_a_person_reads_it() {
        assert_eq!(size_said(400_000), "less than 1 MB");
        assert_eq!(size_said(24_245_608), "24 MB");
        assert_eq!(size_said(999_400_000), "999 MB");
        assert_eq!(size_said(999_600_000), "1.0 GB");
        assert_eq!(size_said(961_541_840 + 749_210_000), "1.7 GB");
    }

    // TEST20235: a way that reads a CSV as a CSV reads it more closely than
    // one that reads it as a list or as text; a way that takes prose reads a
    // text file as closely as one that takes the file.
    #[test]
    fn test20235_reading_a_file_more_closely() {
        let csv = [media("media:enc=utf8;fmt=csv;list;record")];
        let rows = [media("media:enc=utf8;list")];
        let text = [media("media:enc=utf8")];
        assert!(closer(&csv, &rows) && closer(&csv, &text) && closer(&rows, &text));
        assert!(!closer(&text, &csv) && !closer(&csv, &csv));
        let file = media("media:enc=utf8;ext=txt;text=prose").without_tag("ext");
        assert!(file.is_equivalent(&media("media:enc=utf8;text=prose")));
    }

    // TEST20236: what comes out of several files is said for each of them or
    // from all of them.
    #[test]
    fn test20236_what_comes_out_of_several_files() {
        assert_eq!(Stands::GIVEN.said("yaml"), "one yaml for each file");
        assert_eq!(Stands { each: false, ..Stands::GIVEN }.said("yaml"), "one yaml from all of them");
        assert_eq!(Stands { parts: 1, ..Stands::GIVEN }.said("png"), "several png for each file");
    }

    // TEST20282: a PDF to text lists the whole text first, then the text of
    // each page and the summary of the whole, and keeps the summary of each
    // page and what takes more work under more; a note is summarized. Of two
    // PDFs, a join of the pages gives one text for each file, and joining
    // the files as well, one of all of them.
    #[tokio::test]
    async fn test20282_the_whole_the_parts_and_the_summary_of_the_whole_come_first() {
        use capdag::machine::test_fixtures::{build_cap, registry_with};
        const PDF: &str = "media:document;ext=pdf";
        const TEXT: &str = "media:enc=utf8;ext=txt;text=prose";
        const PROSE: &str = "media:enc=utf8;text=prose";
        const PNG: &str = "media:ext=png;image";
        let urn = |from: &str, what: &str, to: &str| format!("cap:in=\"{from}\";{what};out=\"{to}\"");
        let (extract, join, summarize) = (urn(PDF, "extract", TEXT), urn(PROSE, "join", TEXT), urn(PROSE, "summarize", TEXT));
        let (pictures, read) = (urn(PDF, "pictures", PNG), urn(PNG, "read", TEXT));
        let cap = |urn: &str, title: &str, takes: &str, gives: &str, takes_several: bool, gives_several: bool| {
            let mut cap = build_cap(urn, title, &[takes], gives);
            cap.args[0].is_sequence = takes_several;
            cap.outputs[0].is_sequence = gives_several;
            cap.aliases = vec![title.to_string()];
            cap
        };
        let registry = Arc::new(registry_with(vec![
            cap(&extract, "extract", PDF, TEXT, false, true),
            cap(&join, "join", PROSE, TEXT, true, false),
            cap(&summarize, "summarize", PROSE, TEXT, false, false),
            cap(&pictures, "pictures", PDF, PNG, false, true),
            cap(&read, "read", PNG, TEXT, false, false),
        ]));
        capdag::machine::test_fixtures::seed_media_titles(&registry, &[PDF, TEXT, PROSE, PNG]);
        let way = |from: &str, steps: &[&str]| {
            let mut notation = String::new();
            for (at, step) in steps.iter().enumerate() {
                notation.push_str(&format!("[s{at} {step}]"));
            }
            for at in 0..steps.len() {
                notation.push_str(&format!("[n{at} -> s{at} -> n{}]", at + 1));
            }
            p::PlanCandidate {
                notation,
                profile: p::PlanProfile::linear(media(from), media(TEXT)),
                cost: p::PlanCost {
                    cap_steps: steps.len(),
                    total_steps: steps.len(),
                    max_leg_depth: 0,
                    near: (0, 0),
                    reach: steps.len(),
                    place: 0,
                },
                label: String::new(),
                rank: 0,
            }
        };
        let here: Vec<capdag::CapUrn> =
            [&extract, &join, &summarize, &pictures, &read].iter().map(|urn| capdag::CapUrn::from_string(urn).unwrap()).collect();
        let pdf = [
            way(PDF, &[&extract, &join]),
            way(PDF, &[&extract]),
            way(PDF, &[&extract, &join, &summarize]),
            way(PDF, &[&extract, &summarize, &join]),
            way(PDF, &[&pictures, &read, &join]),
            way(PDF, &[&extract, &summarize]),
            way(PDF, &[&pictures, &read]),
        ];
        let said = |offered: &Offered| offered.ways.iter().map(Way::said).collect::<Vec<_>>();
        let one = offer(&registry, &here, None, &pdf, "txt", 1).await.expect("the ways are offered");
        assert_eq!(said(&one)[..one.first], ["extract, then join", "extract", "extract, then join, then summarize"], "{:?}", said(&one));
        assert_eq!(one.ways.len(), pdf.len(), "the rest are under more");

        let two = offer(&registry, &here, None, &pdf[..3], "txt", 2).await.expect("the ways are offered");
        let gives: Vec<&str> = two.ways.iter().map(|way| way.gives.as_str()).collect();
        assert_eq!(gives, ["one txt for each file", "several txt for each file", "one txt for each file"]);
        let all = offer(&registry, &here, None, &[way(PDF, &[&extract, &join, &join])], "txt", 2).await.expect("it is offered");
        assert_eq!(all.ways[0].gives, "one txt from all of them");

        let note = offer(&registry, &here, None, &[way(TEXT, &[&summarize])], "txt", 1).await.expect("it is offered");
        assert_eq!((said(&note), note.first), (vec!["summarize".to_string()], 1));
    }
}
