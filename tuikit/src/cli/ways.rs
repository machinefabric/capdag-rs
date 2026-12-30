//! What a person is offered to choose from: what their inputs can become, and
//! the ways that make it.
//!
//! The planner finds forms and machines. Which ways are offered, and in what
//! order, is capdag's decision ([`capdag::planner::ways`]), the same for every
//! client of it; the rows of the forms are the command's own
//! ([`f::form_rows`]). This says what a way needs to run here, and says each
//! in words: a form by its short name (`json`), a way by its steps'
//! titles, how many steps the run counts, whether it uses a model and how much
//! it downloads. A media URN or machine notation is shown on request (`-v`)
//! and in `--json`, never in a list a person chooses from.

use std::sync::Arc;

use capdag::fabric::registry::{FabricRegistry, FabricRegistryError};
use capdag::planner as p;
use capdag::planner::ways::{Stands, Ways, WaysError};
use capdag::{Cap, MediaUrn};

use super::ask::{Choice, Question};
use super::ctx::{registry_failure, Ctx};
use super::error::{CliError, CliResult};
use super::formal::{self as f, index, list, nat};
use super::host::CartridgeStore;
use super::line::{self, PlanFacts, World};
use super::names;
use super::term::emit_record;

/// What a way downloads: everything its run needs that is not on this machine,
/// each once.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Download(Vec<Needed>);

/// One thing a run downloads, and its bytes, where they are known.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Needed {
    what: What,
    bytes: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum What {
    /// A cartridge of the registry, by id.
    Cartridge(String),
    /// A cartridge no registry was read to name.
    SomeCartridge,
    /// A model, by its spec.
    Model(String),
}

impl Download {
    fn add(&mut self, what: What, bytes: Option<u64>) {
        if !self.0.iter().any(|needed| needed.what == what) {
            self.0.push(Needed { what, bytes });
        }
    }

    fn is_nothing(&self) -> bool {
        self.0.is_empty()
    }

    /// How many bytes it is in all: none where the size of a part is not known.
    fn bytes(&self) -> Option<u64> {
        self.0.iter().map(|needed| needed.bytes).sum()
    }

    /// "downloads 3.5 GB: datacartridge 24 MB, ggufcartridge 962 MB, the model
    /// unsloth/Qwen3-4B-Instruct-2507-GGUF 2.5 GB"; "downloads 986 MB and more:
    /// …" where the size of a part is not known, which is said of it.
    fn said(&self) -> Option<String> {
        let named = |needed: &Needed| match &needed.what {
            What::Cartridge(id) => id.clone(),
            What::SomeCartridge => "a cartridge".to_string(),
            What::Model(spec) => format!("the model {}", super::model::short(spec)),
        };
        match self.0.as_slice() {
            [] => None,
            [Needed { what: What::SomeCartridge, .. }] => Some("needs a download".into()),
            [only] => Some(match only.bytes {
                Some(bytes) => format!("downloads {}, {}", named(only), size_said(bytes)),
                None => format!("downloads {}, of a size not known", named(only)),
            }),
            several => {
                let known: u64 = several.iter().filter_map(|needed| needed.bytes).sum();
                let total = match (self.bytes(), known) {
                    (Some(all), _) => format!("{}: ", size_said(all)),
                    (None, 0) => String::new(),
                    (None, known) => format!("{} and more: ", size_said(known)),
                };
                let each: Vec<String> = several
                    .iter()
                    .map(|needed| match needed.bytes {
                        Some(bytes) => format!("{} {}", named(needed), size_said(bytes)),
                        None => format!("{} of a size not known", named(needed)),
                    })
                    .collect();
                Some(format!("downloads {total}{}", each.join(", ")))
            }
        }
    }

    fn records(&self) -> Vec<serde_json::Value> {
        self.0
            .iter()
            .map(|needed| match &needed.what {
                What::Cartridge(id) => serde_json::json!({ "cartridge": id, "bytes": needed.bytes }),
                What::SomeCartridge => serde_json::json!({ "cartridge": null, "bytes": needed.bytes }),
                What::Model(spec) => serde_json::json!({ "model": spec, "bytes": needed.bytes }),
            })
            .collect()
    }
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

    /// What it takes to run: "2 steps · uses a model · downloads
    /// ggufcartridge, 962 MB".
    pub fn detail(&self, recommended: bool) -> String {
        let mut parts = Vec::new();
        if !self.gives.is_empty() {
            parts.push(self.gives.clone());
        }
        parts.push(steps_said(self.steps));
        if self.model {
            parts.push("uses a model".into());
        }
        parts.extend(self.download.said());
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

/// A way, and why it cannot run here, when it cannot.
struct Found {
    way: Way,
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

/// What the models of the ways need: each is asked after once.
struct Models<'a> {
    ctx: &'a Ctx,
    here: &'a [capdag::CapUrn],
    dev_binaries: &'a [std::path::PathBuf],
    store: Option<&'a dyn CartridgeStore>,
    known: Vec<(String, Download)>,
}

impl Models<'_> {
    /// Add to `download` what a step that runs the model at `spec` needs beside
    /// its own cartridge: where it is a language model, the cartridge that runs
    /// it, which the step's may ask; and where it is not here, the model and the
    /// cartridge that downloads it.
    async fn need(&mut self, spec: &str, language: bool, download: &mut Download) {
        let at = match self.known.iter().position(|(known, _)| known == spec) {
            Some(at) => at,
            None => {
                let needs = self.of(spec, language).await;
                self.known.push((spec.to_string(), needs));
                self.known.len() - 1
            }
        };
        for needed in &self.known[at].1 .0 {
            download.add(needed.what.clone(), needed.bytes);
        }
    }

    async fn of(&self, spec: &str, language: bool) -> Download {
        let mut needs = Download::default();
        if language {
            let cap = capdag::llm::protocol::inference_cap_for_model_spec(spec);
            self.cartridge_for(&capdag::CapUrn::from_string(cap).expect("the protocol's caps are cap URNs"), &mut needs).await;
        }
        if let super::model::Held::Away(bytes) = super::model::held(self.ctx, self.here, self.dev_binaries, spec).await {
            self.cartridge_for(&capdag::standard::caps::model_download_urn(), &mut needs).await;
            needs.add(What::Model(spec.to_string()), bytes);
        }
        needs
    }

    /// The registry's cartridge for `cap`, which the step's own cartridge asks,
    /// where none here serves it. Where the registry lists none either, the
    /// step's own does it, or its run says what is missing.
    async fn cartridge_for(&self, cap: &capdag::CapUrn, needs: &mut Download) {
        if self.here.iter().any(|provided| provided.is_dispatchable(cap)) {
            return;
        }
        let Some(store) = self.store else { return };
        for id in store.providers_of(&cap.to_string()).await {
            if let Ok(bytes) = store.download_of(&id).await {
                needs.add(What::Cartridge(id), Some(bytes));
                return;
            }
        }
    }
}

/// The planner's `candidates` as they are offered to make `made` of `inputs`
/// inputs. `here` is every cap a cartridge on this machine provides;
/// `dev_binaries` the dev cartridges the run is given; `store` the registry,
/// when it could be read.
#[allow(clippy::too_many_arguments)]
pub async fn offer(
    ctx: &Ctx,
    registry: &Arc<FabricRegistry>,
    here: &[capdag::CapUrn],
    dev_binaries: &[std::path::PathBuf],
    store: Option<&dyn CartridgeStore>,
    candidates: &[p::PlanCandidate],
    made: &str,
    inputs: usize,
) -> CliResult<Offered> {
    let mut ways = Ways::new(registry, inputs > 1).await.map_err(unread)?;
    let mut models = Models { ctx, here, dev_binaries, store, known: Vec::new() };
    let mut found = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        found.push(find(registry, here, store, &mut ways, &mut models, candidate, made, inputs).await?);
    }
    let hosted: Vec<bool> = found.iter().map(|way| way.refused.is_none()).collect();
    let arranged = ways.arrange(&hosted);
    for (way, worded) in found.iter_mut().zip(&arranged.worded) {
        way.way.words = worded.iter().map(|step| ways.cap(*step).title.clone()).collect();
    }
    Ok(Offered {
        ways: arranged.offered().map(|k| found[k].way.clone()).collect(),
        first: arranged.first.len(),
        settled: arranged.taken.is_some(),
        left_out: arranged
            .left_out
            .iter()
            .map(|&k| LeftOut { way: found[k].way.clone(), reason: found[k].refused.clone().unwrap_or_default() })
            .collect(),
    })
}

/// The failure of a way whose steps' definitions could not be read.
fn unread(error: WaysError) -> CliError {
    match error {
        WaysError::Definition(refused) => registry_failure(refused),
        defect @ (WaysError::Notation(_) | WaysError::Media { .. }) => {
            CliError::failed("a planned machine could not be described").context(defect.to_string()).ours()
        }
    }
}

/// What is known of one candidate, added to `ways` after those before it.
#[allow(clippy::too_many_arguments)]
async fn find(
    registry: &Arc<FabricRegistry>,
    here: &[capdag::CapUrn],
    store: Option<&dyn CartridgeStore>,
    ways: &mut Ways<'_>,
    models: &mut Models<'_>,
    candidate: &p::PlanCandidate,
    made: &str,
    inputs: usize,
) -> CliResult<Found> {
    let machine = capdag::machine::parse_machine_async(&candidate.notation, registry)
        .await
        .map_err(|e| CliError::failed("a planned machine could not be read back").context(e.to_string()).ours())?;
    let notation = names::machine(registry, &machine)
        .map_err(|e| CliError::failed("a planned machine could not be written in alias form").context(e).ours())?;
    let place = ways.add(&candidate.notation).await.map_err(unread)?;
    let undescribed = |e: String| CliError::failed("a planned machine could not be described").context(e).ours();
    let mut model = false;
    let mut download = Download::default();
    // What the models of its steps need, said after what the steps do.
    let mut for_models = Download::default();
    let mut refused = None;
    for step in ways.steps(place) {
        let cap = ways.cap(*step);
        // A cap that takes a model spec uses a model, default or not.
        if let Some(arg) = cap.model_spec_arg().map_err(|e| undescribed(e.to_string()))? {
            model = true;
            let media = MediaUrn::from_string(&arg.media_urn).map_err(|e| undescribed(e.to_string()))?;
            let spec = match super::setting::kept_for(models.ctx, &media)? {
                Some(set) => Some(set),
                None => cap.default_model_spec().map_err(|e| undescribed(e.to_string()))?,
            };
            if let Some(spec) = spec {
                models.need(&spec, media.get_tag("llm").is_some(), &mut for_models).await;
            }
        }
        if !here.iter().any(|provided| provided.is_equivalent(&cap.urn)) {
            match need_of(store, cap).await {
                Need::Bytes { cartridge, bytes } => download.add(What::Cartridge(cartridge), Some(bytes)),
                Need::Unknown => download.add(What::SomeCartridge, None),
                Need::Refused(reason) => refused = refused.or(Some(reason)),
            }
        }
    }
    let mut comes: Vec<String> = Vec::new();
    for result in ways.results(place) {
        let said = result_said(&result, made);
        if !comes.contains(&said) {
            comes.push(said);
        }
    }
    for needed in for_models.0 {
        download.add(needed.what, needed.bytes);
    }
    Ok(Found {
        way: Way {
            notation,
            canonical: candidate.notation.clone(),
            steps: candidate.cost.cap_steps,
            words: Vec::new(),
            model,
            passes: ways.passing_step(place).map(|cap| cap.title.clone()),
            download,
            gives: if inputs > 1 { comes.join(" and ") } else { String::new() },
        },
        refused,
    })
}

/// A result of a way in words: "one yaml for each file", "one yaml from all of
/// them".
fn result_said(result: &Stands, made: &str) -> String {
    format!(
        "{} {made} {}",
        if index(&result.parts) > 0 { "several" } else { "one" },
        if result.each { "for each file" } else { "from all of them" }
    )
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
            "downloads": !way.download.is_nothing(),
            "download_bytes": way.download.bytes(),
            "download": way.download.records(),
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

    // TEST20321: what a way downloads is said part by part, each named with its
    // size, and in all; a part whose size is not known is said to be more, and
    // which it is.
    #[test]
    fn test20321_a_way_names_all_it_downloads() {
        let said = |parts: &[(What, Option<u64>)]| {
            let mut download = Download::default();
            parts.iter().for_each(|(what, bytes)| download.add(what.clone(), *bytes));
            (download.said().unwrap_or_default(), download.bytes())
        };
        let cartridge = |id: &str| What::Cartridge(id.into());
        let model = What::Model("hf:acme/chat-GGUF?include=chat-Q4_K_M.gguf".into());
        assert_eq!(said(&[]), (String::new(), Some(0)));
        assert_eq!(said(&[(What::SomeCartridge, None)]).0, "needs a download");
        assert_eq!(said(&[(cartridge("a"), Some(24_000_000)), (cartridge("a"), Some(24_000_000))]).0, "downloads a, 24 MB");
        assert_eq!(said(&[(model.clone(), None)]).0, "downloads the model acme/chat-GGUF, of a size not known");
        let (two, bytes) = said(&[(cartridge("a"), Some(24_000_000)), (cartridge("b"), Some(962_000_000)), (model.clone(), Some(2_500_000_000))]);
        assert_eq!(two, "downloads 3.5 GB: a 24 MB, b 962 MB, the model acme/chat-GGUF 2.5 GB");
        assert_eq!(bytes, Some(3_486_000_000));
        let (more, bytes) = said(&[(cartridge("a"), Some(24_000_000)), (model, None)]);
        assert_eq!(more, "downloads 24 MB and more: a 24 MB, the model acme/chat-GGUF of a size not known");
        assert_eq!(bytes, None);
    }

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

    // TEST20236: what comes out of several files is said for each of them or
    // from all of them.
    #[test]
    fn test20236_what_comes_out_of_several_files() {
        let result = |each, parts| Stands { each, parts: nat(parts), joined: false };
        assert_eq!(result_said(&result(true, 0), "yaml"), "one yaml for each file");
        assert_eq!(result_said(&result(false, 0), "yaml"), "one yaml from all of them");
        assert_eq!(result_said(&result(true, 1), "png"), "several png for each file");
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
        let scenarios = crate::scenario::world::Scenarios::bundled();
        let world = scenarios.world("bare").expect("the bare world");
        let fabric = scenarios.fabric(&world.fabric).expect("its fabric");
        let host = crate::scenario::host::ScenarioHost::new("bare", world, fabric, std::path::Path::new("/nonexistent"), 1.0)
            .expect("the world is served");
        let term = super::super::term::Term::decide(false, true, super::super::term::ColorChoice::Never, 0, false, false);
        let ctx = Ctx::new(term, true, Arc::new(host), Vec::new(), vec!["capdag".to_string()]);
        let said = |offered: &Offered| offered.ways.iter().map(Way::said).collect::<Vec<_>>();
        let one = offer(&ctx, &registry, &here, &[], None, &pdf, "txt", 1).await.expect("the ways are offered");
        assert_eq!(said(&one)[..one.first], ["extract, then join", "extract", "extract, then join, then summarize"], "{:?}", said(&one));
        assert_eq!(one.ways.len(), pdf.len(), "the rest are under more");

        let two = offer(&ctx, &registry, &here, &[], None, &pdf[..3], "txt", 2).await.expect("the ways are offered");
        let gives: Vec<&str> = two.ways.iter().map(|way| way.gives.as_str()).collect();
        assert_eq!(gives, ["one txt for each file", "several txt for each file", "one txt for each file"]);
        let all = offer(&ctx, &registry, &here, &[], None, &[way(PDF, &[&extract, &join, &join])], "txt", 2).await.expect("it is offered");
        assert_eq!(all.ways[0].gives, "one txt from all of them");

        let note = offer(&ctx, &registry, &here, &[], None, &[way(TEXT, &[&summarize])], "txt", 1).await.expect("it is offered");
        assert_eq!((said(&note), note.first), (vec!["summarize".to_string()], 1));
    }
}
