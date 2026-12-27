//! The unified, configuration-driven plan engine.
//!
//! Implements `LiveCapFab::plan` — ONE entry point over the entire machine
//! topology space of `docs/planner-configuration-space.md`: single-source
//! linear transmute (the degenerate default, byte-identical to the historical
//! strand enumeration), heterogeneous multi-source convergence (a cospan with a
//! sliding apex), multi-target divergence (a span), and their compositions.
//! `TargetSpec::Discover` resolves through `discover_convergent_targets`.
//!
//! ## Structure
//!
//! 1. **Reachability** — forward BFS per source over `get_outgoing_edges`,
//!    recording the minimum depth per `(media, is_sequence)` state.
//! 2. **Apex enumeration** — the meet-in-the-middle cut:
//!    - *Generalize*: the bound of the sources at depth 0 — the free
//!      convergence (`MediaUrn::least_upper_bound`, made by tagged-urn's
//!      proved model, so `ext=pdf` and `ext=txt` meet at `media:ext`).
//!    - *Collect*: media every source reaches as a scalar; the legs homogenize
//!      and a sequence-consuming fold cap combines them (via the resolver's
//!      implicit gather — see `machine/resolve.rs`).
//!    - *Merge* (product): a multi-input cap whose distinct args are each
//!      reachable from a distinct source; an arg the cap has a default for
//!      only from a source as it is.
//! 3. **Assembly** — legs + fold + tail are stitched into `PreInternedWiring`s
//!    and resolved by the SAME resolver notation uses
//!    (`resolve_pre_interned`), so a candidate's notation is the canonical
//!    serialization of a real, executable `Machine` — never a hand-formatted
//!    string.
//! 4. **Ranking** — the plans of several sources are ranked as each source
//!    alone would be, by the proved model (`planRank`): nearest first, then
//!    those agreeing with what the sources read as, then the fewest caps one
//!    source passes through, then fewer caps; one source's plans keep their
//!    route order. `Auto` returns several ranked candidates; the first is what
//!    a client preselects.
//!
//! Fail-hard throughout: a `Configured` request the fabric cannot satisfy is
//! `PlanError::Unsatisfiable`; an empty result is `PlanError::NoPlan`; no
//! silent partial results.

use std::collections::{HashMap, HashSet, VecDeque};

use crate::cap::registry::FabricRegistry;
use crate::machine::resolve::{resolve_pre_interned, ForEachIdentity, PreInternedWiring};
use crate::machine::{Machine, MachineAbstractionError, MachineStrand, NodeId};
use crate::urn::cap_urn::CapUrn;
use crate::urn::media_urn::MediaUrn;

use super::live_cap_fab::{
    arrives_as_sequence_after_cap, LiveCapFab, LiveMachinePlanEdgeType, StepToken, Strand, StrandStepType,
};
use super::plan_space::{
    ConvergenceArity, ConvergenceLocation, ConvergenceMechanism, ConvergencePresence,
    ConvergentTargetInfo, ConvergentTargets, DivergenceLocation, DivergencePresence,
    DimDifference, DimDifferences, DimState, ExcludedCandidate, ExcludedStep, MediaTitle, PlanApex,
    PlanCandidate, PlanCost, PlanError, PlanMode, PlanOutcome, PlanProfile, PlanRequest, RankPolicy,
    RefusingInput, SourceSpec, StrandRefusal, TargetSpec, TitledMedia,
};

/// Bound on distinct apex media considered per request (after the location
/// slider); keeps assembly combinatorics linear in practice.
const MAX_APEXES: usize = 8;
/// Fold tails explored per apex.
const MAX_FOLDS_PER_APEX: usize = 3;

/// The candidate accumulator every strategy emits into.
///
/// Two responsibilities, both root-cause fixes:
/// - **Dedup by notation**: two apexes / tails can assemble the SAME machine;
///   emitting it twice presents duplicate rows and masks re-ranking. The first
///   emission wins; later identical notations are dropped at the source.
/// - **Streaming**: the optional observer fires the moment a NEW candidate is
///   assembled — before ranking — so hosts can show plans as they are found
///   (`plan_with_observer` / the PlanMachinesStream RPC). Final ranking still
///   arrives with the completed outcome.
struct CandidateSink<'a> {
    candidates: Vec<PlanCandidate>,
    seen_notations: HashSet<String>,
    /// Strands the search found that no machine could hold, with why.
    excluded: Vec<ExcludedCandidate>,
    observer: Option<&'a mut dyn FnMut(&PlanCandidate)>,
}

impl<'a> CandidateSink<'a> {
    fn new(observer: Option<&'a mut dyn FnMut(&PlanCandidate)>) -> Self {
        Self {
            candidates: Vec::new(),
            seen_notations: HashSet::new(),
            excluded: Vec::new(),
            observer,
        }
    }

    /// A detached sink for strategy sub-searches whose results are inspected
    /// before (possibly) being re-emitted into the main sink.
    fn detached() -> Self {
        Self::new(None)
    }

    fn push(&mut self, candidate: PlanCandidate) {
        if !self.seen_notations.insert(candidate.notation.clone()) {
            return; // same machine already emitted — a duplicate, not a new plan
        }
        if let Some(observer) = self.observer.as_mut() {
            observer(&candidate);
        }
        self.candidates.push(candidate);
    }

    /// Offer no candidate for a strand no machine holds, naming it and why.
    fn exclude(&mut self, excluded: ExcludedCandidate) {
        self.excluded.push(excluded);
    }

    fn len(&self) -> usize {
        self.candidates.len()
    }

    fn is_empty(&self) -> bool {
        self.candidates.is_empty()
    }
}

// =============================================================================
// Assembly: strand fragments → PreInternedWirings → Machine → notation
// =============================================================================

/// Accumulates node/wiring tables for one connected machine strand and
/// resolves them through the canonical resolver. Fresh `token_id`s are minted
/// per wiring so identical leg fragments never collide within one machine.
struct Assembler {
    nodes: Vec<MediaUrn>,
    /// The nodes that hold a source of the plan, as it is labelled: a
    /// complete thing, which fits an arg it satisfies.
    sources: Vec<NodeId>,
    wirings: Vec<PreInternedWiring>,
}

impl Assembler {
    fn new() -> Self {
        Self {
            nodes: Vec::new(),
            sources: Vec::new(),
            wirings: Vec::new(),
        }
    }

    /// A node holding one of the plan's sources, `urn` being what it is
    /// labelled.
    fn add_source(&mut self, urn: MediaUrn) -> NodeId {
        let id = self.add_node(urn);
        self.sources.push(id);
        id
    }

    fn add_node(&mut self, urn: MediaUrn) -> NodeId {
        let id = self.nodes.len() as NodeId;
        self.nodes.push(urn);
        id
    }

    /// Wire one cap: `sources` feed it, a fresh node holds its output.
    /// Returns the output node and the minted token id.
    fn add_cap(
        &mut self,
        cap_urn: &CapUrn,
        sources: Vec<NodeId>,
        out: MediaUrn,
    ) -> (NodeId, StepToken) {
        let target = self.add_node(out);
        let token_id = StepToken::mint();
        self.wirings.push(PreInternedWiring {
            token_id: token_id.clone(),
            foreach_identity: ForEachIdentity::MintIfRequired,
            cap_urn: cap_urn.clone(),
            named_sources: Vec::new(),
            source_node_ids: sources,
            // A path step produces its cap's main output.
            targets: vec![(None, target)],
            policy: crate::machine::StepPolicy::default(),
            included_as: Vec::new(),
        });
        (target, token_id)
    }

    /// Append a linear strand's CAP steps starting from `entry`, chaining each
    /// cap onto the previous output. ForEach/Collect steps are elided — they
    /// are cardinality-derived, never wired. Returns the exit node.
    fn append_strand(&mut self, strand: &Strand, entry: NodeId) -> NodeId {
        let mut current = entry;
        for step in &strand.steps {
            if let StrandStepType::Cap { cap_urn, .. } = &step.step_type {
                let (out, _) = self.add_cap(cap_urn, vec![current], step.to_spec.clone());
                current = out;
            }
        }
        current
    }

    /// Like `append_strand`, but the FIRST cap step takes `entries` as a
    /// fan-in (the fold); the rest chain linearly. Returns the exit node and
    /// the fold cap's token id.
    fn append_strand_fanin(
        &mut self,
        strand: &Strand,
        entries: Vec<NodeId>,
    ) -> Result<(NodeId, StepToken), PlanError> {
        let mut current: Option<NodeId> = None;
        let mut fold_token: Option<StepToken> = None;
        for step in &strand.steps {
            if let StrandStepType::Cap { cap_urn, .. } = &step.step_type {
                match current {
                    None => {
                        let (out, token) =
                            self.add_cap(cap_urn, entries.clone(), step.to_spec.clone());
                        current = Some(out);
                        fold_token = Some(token);
                    }
                    Some(prev) => {
                        let (out, _) = self.add_cap(cap_urn, vec![prev], step.to_spec.clone());
                        current = Some(out);
                    }
                }
            }
        }
        match (current, fold_token) {
            (Some(exit), Some(token)) => Ok((exit, token)),
            _ => Err(PlanError::Internal(
                "fold tail strand has no cap steps".to_string(),
            )),
        }
    }

    fn resolve(self, registry: &FabricRegistry) -> Result<MachineStrand, PlanError> {
        resolve_pre_interned(self.nodes, &self.sources, &self.wirings, registry, 0)
            .map_err(|e| PlanError::Internal(format!("candidate assembly failed to resolve: {e}")))
    }

    /// Resolve an assembled candidate: its strand, or `None` when the resolver
    /// cannot bind the candidate's members to its caps' args for these types —
    /// no valid candidate, dropped. Any other refusal is a defect and fails.
    fn resolve_candidate(self, registry: &FabricRegistry) -> Result<Option<MachineStrand>, PlanError> {
        match resolve_pre_interned(self.nodes, &self.sources, &self.wirings, registry, 0) {
            Ok(strand) => Ok(Some(strand)),
            Err(MachineAbstractionError::UnmatchedSourceInCapArgs { .. })
            | Err(MachineAbstractionError::AmbiguousMachineNotation { .. }) => Ok(None),
            Err(e) => Err(PlanError::Internal(format!("candidate assembly failed to resolve: {e}"))),
        }
    }
}

/// A strand as an excluded candidate names it: where it goes, and the caps it
/// takes, in order.
fn strand_description(from: &MediaUrn, to: &MediaUrn, strand: &Strand) -> String {
    let caps: Vec<String> = strand
        .steps
        .iter()
        .filter_map(|step| match &step.step_type {
            StrandStepType::Cap { cap_urn, .. } => Some(cap_urn.to_string()),
            _ => None,
        })
        .collect();
    format!("{from} → {to} by {}", caps.join(" > "))
}

/// A strand no machine holds, as an excluded candidate says it: its cap steps
/// by their titles and, where the resolver places the refusal at a step's
/// input, that step with what it takes against what it is given, by the
/// titles of those media.
fn excluded_candidate(
    from: &MediaUrn,
    to: &MediaUrn,
    strand: &Strand,
    refusal: &MachineAbstractionError,
    registry: &FabricRegistry,
) -> Result<ExcludedCandidate, PlanError> {
    let steps = strand
        .steps
        .iter()
        .filter_map(|step| match &step.step_type {
            StrandStepType::Cap { cap_urn, title, .. } => Some(ExcludedStep {
                cap_urn: cap_urn.to_string(),
                title: title.clone(),
            }),
            _ => None,
        })
        .collect();
    let refused = match refusal {
        MachineAbstractionError::SourceDoesNotConformToArg { cap_urn, name, accepts, source_urn, .. } => {
            Some(StrandRefusal {
                cap_urn: cap_urn.clone(),
                cap_title: refused_step_title(strand, cap_urn)?,
                input: Some(refusing_input(registry, name, accepts, source_urn)?),
                given: titled_media(registry, source_urn),
            })
        }
        MachineAbstractionError::UnmatchedSourceInCapArgs { cap_urn, source_urn, .. } => {
            // A strand feeds a step through its main input.
            let input = match main_input(registry, cap_urn)? {
                Some((name, accepts)) => Some(refusing_input(registry, &name, &accepts, source_urn)?),
                None => None,
            };
            Some(StrandRefusal {
                cap_urn: cap_urn.clone(),
                cap_title: refused_step_title(strand, cap_urn)?,
                input,
                given: titled_media(registry, source_urn),
            })
        }
        _ => None,
    };
    Ok(ExcludedCandidate {
        strand: strand_description(from, to, strand),
        steps,
        refusal: refused,
        reason: refusal.to_string(),
    })
}

/// The title of the strand's step the resolver refused, by the cap it names.
fn refused_step_title(strand: &Strand, cap_urn: &str) -> Result<String, PlanError> {
    let refused = CapUrn::from_string(cap_urn).map_err(|e| {
        PlanError::Internal(format!("the resolver refused a step by cap URN '{cap_urn}', which does not parse: {e}"))
    })?;
    strand
        .steps
        .iter()
        .find_map(|step| match &step.step_type {
            StrandStepType::Cap { cap_urn, title, .. } if cap_urn.is_equivalent(&refused) => Some(title.clone()),
            _ => None,
        })
        .ok_or_else(|| PlanError::Internal(format!("the resolver refused cap '{cap_urn}', which the strand does not take")))
}

/// The main input of the refused step's cap, by its name and what it takes:
/// `None` when the cap takes no input (`in=media:void`). The resolver read
/// the definition to refuse the step, so one the registry cannot give, or
/// that declares no arg for its `in=`, is a broken invariant.
fn main_input(registry: &FabricRegistry, cap_urn: &str) -> Result<Option<(String, String)>, PlanError> {
    let cap = registry.get_cached_cap(cap_urn).map_err(|e| {
        PlanError::Internal(format!("the resolver refused cap '{cap_urn}', whose definition is not at hand: {e}"))
    })?;
    let in_spec = MediaUrn::from_string(cap.urn.in_spec()).map_err(|e| {
        PlanError::Internal(format!("cap '{cap_urn}' takes '{}', which does not parse: {e}", cap.urn.in_spec()))
    })?;
    let void = MediaUrn::from_string(crate::urn::media_urn::MEDIA_VOID).expect("MEDIA_VOID is a valid MediaUrn");
    if in_spec.is_equivalent(&void) {
        return Ok(None);
    }
    let main = cap.args.iter().find(|arg| arg.is_main_input(&in_spec)).ok_or_else(|| {
        PlanError::Internal(format!("cap '{cap_urn}' declares no arg for the input it takes"))
    })?;
    // Canonical, as the resolver writes the media it names.
    let accepts = MediaUrn::from_string(main.accepted_urn()).map_err(|e| {
        PlanError::Internal(format!("cap '{cap_urn}' arg '{}' takes '{}', which does not parse: {e}", main.name, main.accepted_urn()))
    })?;
    Ok(Some((main.name.clone(), accepts.to_string())))
}

/// The input of a refused step, named `name`, taking `accepts`, against what
/// it is given.
fn refusing_input(
    registry: &FabricRegistry,
    name: &str,
    accepts: &str,
    given: &str,
) -> Result<RefusingInput, PlanError> {
    Ok(RefusingInput {
        name: name.to_string(),
        accepts: titled_media(registry, accepts),
        differences: dim_differences(registry, accepts, given)?,
    })
}

/// How what an input takes differs from what it is given, by the dims the
/// fabric publishes: every tag key the two write differently is said by the
/// dim that publishes it, or listed as unworded. Dims the registry cannot give
/// are this strand's to say, never the plan's.
fn dim_differences(registry: &FabricRegistry, takes: &str, given: &str) -> Result<DimDifferences, PlanError> {
    let parse = |urn: &str| {
        MediaUrn::from_string(urn)
            .map_err(|e| PlanError::Internal(format!("the resolver named media '{urn}', which does not parse: {e}")))
    };
    let (takes, given) = (parse(takes)?, parse(given)?);
    let keys: std::collections::BTreeSet<&String> =
        takes.inner().tags().keys().chain(given.inner().tags().keys()).collect();
    let mut dims = Vec::new();
    let mut unworded = Vec::new();
    for key in keys {
        let (takes_tag, given_tag) = (takes.get_tag(key), given.get_tag(key));
        if takes_tag == given_tag {
            continue;
        }
        let dim = match registry.dim_publishing_tag(key) {
            Ok(Some(dim)) => dim,
            Ok(None) => {
                unworded.push(key.clone());
                continue;
            }
            Err(e) => return Ok(DimDifferences::Unavailable { error: e.to_string() }),
        };
        match (dim_state(&dim, key, takes_tag), dim_state(&dim, key, given_tag)) {
            (Some(takes_state), Some(given_state)) if takes_state == given_state => {}
            (Some(takes_state), Some(given_state)) => dims.push(DimDifference {
                dim: dim.name.clone(),
                dim_title: dim.title.clone(),
                takes: takes_state,
                given: given_state,
            }),
            _ => unworded.push(key.clone()),
        }
    }
    Ok(DimDifferences::Said { dims, unworded })
}

/// What a media's tag for `key` says of `dim`, which publishes the key:
/// `None` for a form no [`DimState`] is, or a value the dim does not publish.
fn dim_state(dim: &crate::StoredDim, key: &str, tag: Option<&tagged_urn::Constraint>) -> Option<DimState> {
    use tagged_urn::Constraint;
    let published = |value: &str| {
        dim.values
            .iter()
            .find(|v| v.tags.iter().any(|t| t.key == key && t.value == value))
            .map(|v| DimState::Value { value: v.name.clone(), value_title: v.title.clone() })
    };
    match tag {
        None => Some(DimState::Open),
        Some(c) if *c == Constraint::unconstrained() => Some(DimState::Open),
        Some(c) if *c == Constraint::absent() => Some(DimState::None),
        // A marker key is its own value (`*`); any other key, there with no
        // value written, is some value of the dim.
        Some(c) if *c == Constraint::present() => published("*").or(Some(DimState::Any)),
        Some(c) => c.exact_value().and_then(published),
    }
}

/// A media URN with the title its definition gives it, or the registry's
/// account of why it has none: that belongs to the one excluded strand that
/// names the media, never to the plan, and a title is never made from the URN.
fn titled_media(registry: &FabricRegistry, urn: &str) -> TitledMedia {
    TitledMedia {
        urn: urn.to_string(),
        title: match registry.get_cached_media_title(urn) {
            Ok(title) => MediaTitle::Defined(title),
            Err(e) => MediaTitle::Unavailable { error: e.to_string() },
        },
    }
}

/// A media as a plan's label names it: by the title its definition gives it
/// ([`get_cached_media_title`](FabricRegistry::get_cached_media_title)). A
/// media the registry gives no title is named as an excluded strand names
/// one, by its URN with why: `<urn> (no title: <error>)`.
fn label_media(registry: &FabricRegistry, media: &MediaUrn) -> String {
    let titled = titled_media(registry, &media.to_string());
    match titled.title {
        MediaTitle::Defined(title) => title,
        MediaTitle::Unavailable { error } => format!("{} (no title: {error})", titled.urn),
    }
}

/// Several media as a plan's label names them, each as [`label_media`] does,
/// joined by `joiner`.
fn label_medias(registry: &FabricRegistry, media: &[MediaUrn], joiner: &str) -> String {
    media
        .iter()
        .map(|m| label_media(registry, m))
        .collect::<Vec<_>>()
        .join(joiner)
}

/// Canonical notation of a set of resolved strands (one Machine).
fn notation_of(strands: Vec<MachineStrand>) -> Result<String, PlanError> {
    Machine::from_resolved_strands(strands)
        .to_machine_notation()
        .map_err(|e| PlanError::Internal(format!("candidate serialization failed: {e}")))
}

/// Verify that a resolved strand actually GATHERED at the fold: the edge with
/// `fold_token` must carry `n` bindings on one arg slot. A fold is dropped,
/// never silently mis-wired, either way it is no valid fold for these types:
/// the resolver cannot bind the legs to its args (`resolve_candidate` gives
/// `None`), or it binds them but not all `n` on one arg (extra scalar args
/// stole leg outputs via product precedence).
fn fold_gathered(strand: &MachineStrand, fold_token: &StepToken, n: usize) -> bool {
    let Some(edge) = strand.edges().iter().find(|e| &e.token_id == fold_token) else {
        return false;
    };
    if edge.assignment.len() != n {
        return false;
    }
    edge.assignment.windows(2).all(|w| {
        w[0].cap_arg_media_urn
            .is_equivalent(&w[1].cap_arg_media_urn)
    })
}

// =============================================================================
// Internal shapes
// =============================================================================

/// Per-source forward reachability: minimum depth per `(media, is_sequence)`.
type Reach = HashMap<(MediaUrn, bool), usize>;

#[derive(Debug, Clone)]
struct ApexInfo {
    media: MediaUrn,
    mechanism: ConvergenceMechanism,
    /// Max over sources of the minimum leg depth to the apex.
    depth: usize,
}

impl LiveCapFab {
    // =========================================================================
    // Reachability (task #28)
    // =========================================================================

    /// Forward BFS from `source`, recording the minimum depth at which each
    /// `(media, is_sequence)` state is reachable. The start state is included
    /// at depth 0.
    pub(crate) fn forward_reach(
        &self,
        source: &MediaUrn,
        is_sequence: bool,
        max_depth: usize,
    ) -> Reach {
        let mut reach: Reach = HashMap::new();
        reach.insert((source.clone(), is_sequence), 0);
        let mut queue: VecDeque<(MediaUrn, bool, usize)> =
            VecDeque::from([(source.clone(), is_sequence, 0)]);
        while let Some((current, cur_seq, depth)) = queue.pop_front() {
            if depth >= max_depth {
                continue;
            }
            for (edge, next_seq) in self.get_outgoing_edges(&current, cur_seq) {
                // ForEach shape transitions count no cap step but do change
                // state; cap edges advance one step.
                let next_depth = if edge.is_cap() { depth + 1 } else { depth };
                let key = (edge.to_spec.clone(), next_seq);
                let known = reach.get(&key).copied();
                if known.map_or(true, |d| next_depth < d) {
                    reach.insert(key.clone(), next_depth);
                    queue.push_back((key.0, key.1, next_depth));
                }
            }
        }
        reach
    }

    // =========================================================================
    // The unified entry (tasks #28–#30)
    // =========================================================================

    /// Every source of a plan, each with the cardinality it is planned with
    /// ([`LiveCapFab::admits_source`]: a live feed's content as a sequence),
    /// or a refusal naming each source a plan may not begin on, before
    /// anything is searched.
    fn admits_sources(&self, sources: &[SourceSpec]) -> Result<Vec<SourceSpec>, PlanError> {
        let mut admitted: Vec<SourceSpec> = Vec::with_capacity(sources.len());
        let mut refused: Vec<String> = Vec::new();
        for source in sources {
            match self.admits_source(&source.media_urn, source.cardinality.is_sequence()) {
                Ok(true) => admitted.push(SourceSpec::sequence(source.media_urn.clone())),
                Ok(false) => admitted.push(SourceSpec::single(source.media_urn.clone())),
                Err(PlanError::SourceNotAFileType { sources }) => refused.extend(sources),
                Err(other) => return Err(other),
            }
        }
        if refused.is_empty() {
            Ok(admitted)
        } else {
            Err(PlanError::SourceNotAFileType { sources: refused })
        }
    }

    /// Plan candidate machines for `request`. See `PlanRequest` for the knobs.
    /// `TargetSpec::Discover` requests are answered by
    /// [`discover_convergent_targets`](Self::discover_convergent_targets) — a
    /// `plan` call with `Discover` is a caller error, surfaced hard. A source
    /// that is no file type is refused, naming it, before anything is
    /// searched.
    pub fn plan(
        &self,
        request: &PlanRequest,
        registry: &FabricRegistry,
    ) -> Result<PlanOutcome, PlanError> {
        self.plan_with_observer(request, registry, |_| {})
    }

    /// `plan()` with a streaming observer: `on_candidate` fires the moment a
    /// NEW (deduplicated) candidate is assembled — before ranking — so hosts
    /// can present plans as they are found. The returned outcome carries the
    /// final ranked list (the observer's candidates re-ordered and truncated)
    /// plus any dead-end sources.
    pub fn plan_with_observer<F>(
        &self,
        request: &PlanRequest,
        registry: &FabricRegistry,
        mut on_candidate: F,
    ) -> Result<PlanOutcome, PlanError>
    where
        F: FnMut(&PlanCandidate),
    {
        if request.sources.is_empty() {
            return Err(PlanError::NoSources);
        }
        let request = &PlanRequest { sources: self.admits_sources(&request.sources)?, ..request.clone() };
        let targets = match &request.targets {
            TargetSpec::Exact(t) if t.is_empty() => {
                return Err(PlanError::Unsatisfiable("target list is empty".to_string()))
            }
            TargetSpec::Exact(t) => t.clone(),
            TargetSpec::Discover => {
                return Err(PlanError::Unsatisfiable(
                    "TargetSpec::Discover resolves via discover_convergent_targets; \
                     choose a target and re-plan with Exact"
                        .to_string(),
                ))
            }
        };

        // Divergence policy gating for multi-target requests.
        if targets.len() > 1
            && request.mode == PlanMode::Configured
            && request.divergence.presence == DivergencePresence::None
        {
            return Err(PlanError::Unsatisfiable(format!(
                "{} targets requested but divergence presence is None",
                targets.len()
            )));
        }

        let mut sink = CandidateSink::new(Some(&mut on_candidate));
        // The sources the plans are of: all of them, or those left once the
        // dead ends are set aside. One source's plans are its routes in their
        // order (one target) or its one branching machine (several), and are
        // never re-ranked; several sources' are ranked.
        let mut planned: Vec<SourceSpec> = request.sources.clone();

        if request.sources.len() == 1 {
            self.plan_single_source(request, &request.sources[0], &targets, registry, &mut sink)?;
        } else {
            self.plan_multi_source(request, &targets, registry, &mut sink)?;
        }

        // Dead-end fault tolerance (Auto only — Configured demands stay hard
        // errors): when NOTHING planned over the full multi-source set, the
        // usual cause is a subset of sources with no route at all. Partition
        // by per-source target reachability; if SOME sources are routable,
        // plan over that subset and name every dead end in the outcome —
        // continuity without silence. All-dead stays `NoPlan`.
        let mut dead_end_sources: Vec<MediaUrn> = Vec::new();
        if sink.is_empty() && request.sources.len() > 1 && request.mode == PlanMode::Auto {
            let mut routable: Vec<SourceSpec> = Vec::new();
            let mut dead: Vec<SourceSpec> = Vec::new();
            for source in &request.sources {
                if self.source_reaches_any_target(source, &targets, request.max_depth) {
                    routable.push(source.clone());
                } else {
                    dead.push(source.clone());
                }
            }
            if !dead.is_empty() && !routable.is_empty() {
                let mut reduced = request.clone();
                reduced.sources = routable;
                let mut reduced_sink = CandidateSink::detached();
                if reduced.sources.len() == 1 {
                    let reduced_source = reduced.sources[0].clone();
                    self.plan_single_source(
                        &reduced,
                        &reduced_source,
                        &targets,
                        registry,
                        &mut reduced_sink,
                    )?;
                } else {
                    self.plan_multi_source(&reduced, &targets, registry, &mut reduced_sink)?;
                }
                sink.excluded.extend(reduced_sink.excluded.drain(..));
                if !reduced_sink.is_empty() {
                    planned = reduced.sources.clone();
                    dead_end_sources = dead.iter().map(|s| s.media_urn.clone()).collect();
                    let dead_names = label_medias(registry, &dead_end_sources, ", ");
                    for mut candidate in reduced_sink.candidates {
                        candidate.label = format!(
                            "{} · no route for {} ({} left untouched)",
                            candidate.label,
                            dead_names,
                            dead.len()
                        );
                        sink.push(candidate);
                    }
                }
            }
        }

        let excluded = sink.excluded;
        let mut candidates = sink.candidates;
        // Strands were found and none could be written: the outcome is those,
        // each named with why, not "no plan".
        if candidates.is_empty() && excluded.is_empty() {
            return Err(PlanError::NoPlan {
                detail: format!(
                    "no machine connects [{}] to [{}] within depth {}",
                    request
                        .sources
                        .iter()
                        .map(|s| s.media_urn.to_string())
                        .collect::<Vec<_>>()
                        .join(", "),
                    targets
                        .iter()
                        .map(|t| t.to_string())
                        .collect::<Vec<_>>()
                        .join(", "),
                    request.max_depth
                ),
            });
        }

        if planned.len() > 1 {
            let reading = self.request_reading(request, &planned, &targets, &candidates);
            rank_candidates(&mut candidates, &request.ranking, reading);
        }
        candidates.truncate(request.max_candidates);
        for (i, c) in candidates.iter_mut().enumerate() {
            c.rank = i;
        }
        Ok(PlanOutcome {
            candidates,
            dead_end_sources,
            excluded,
        })
    }

    /// What a request of several `sources` reads as (decision 58): combining
    /// them when a merge takes them in their roles; otherwise what each
    /// source, taken as a sequence of its kind, reads for each target — its
    /// nearest route that gathers against its nearest that maps, as the
    /// proved model decides (`planSourceReading`, `planRequestReading`). A
    /// source given as one value is read as a sequence of its kind all the
    /// same: its own routes are never its reading.
    fn request_reading(
        &self,
        request: &PlanRequest,
        sources: &[SourceSpec],
        targets: &[MediaUrn],
        candidates: &[PlanCandidate],
    ) -> crate::formal::Reading {
        use crate::formal::exec::{plan_request_reading, plan_source_reading, route_nearness};
        use crate::formal::RouteKey;
        if candidates.iter().any(|c| c.profile.in_roles) {
            return plan_request_reading(true, lungo::List::new());
        }
        let mut readings: Vec<crate::formal::Reading> = Vec::with_capacity(sources.len() * targets.len());
        for source in sources {
            for target in targets {
                let routes = self.paths_to_target(
                    &source.media_urn,
                    target,
                    true,
                    request.max_depth,
                    request.max_paths,
                    None,
                    crate::planner::live_cap_fab::RouteEnd::Plan,
                );
                let key = |route: &Strand| {
                    let (side, distance) =
                        route_nearness(self.route_answer(route, target).formal().clone(), target.formal().clone());
                    RouteKey { near: (side, distance), caps: nat(route.work(true)) }
                };
                let gathers = routes.iter().find(|route| !strand_final_is_sequence(route, true)).map(key);
                let maps = routes.iter().find(|route| strand_final_is_sequence(route, true)).map(key);
                readings.push(plan_source_reading(gathers, maps));
            }
        }
        plan_request_reading(false, readings.into_iter().collect())
    }

    /// Whether `source` can reach ANY of `targets` (scalar or sequence state)
    /// within `max_depth` — the routability test behind dead-end partitioning.
    /// A media arrives at a target as a route does: inside it, and ending on
    /// file types ([`arrives`](LiveCapFab::arrives)); or one save of it, a cap
    /// more, answers the target ([`a_save_answers`](LiveCapFab::a_save_answers)).
    fn source_reaches_any_target(
        &self,
        source: &SourceSpec,
        targets: &[MediaUrn],
        max_depth: usize,
    ) -> bool {
        if targets
            .iter()
            .any(|t| self.arrives(&source.media_urn, source.cardinality.is_sequence(), t))
        {
            return true;
        }
        let reach = self.forward_reach(
            &source.media_urn,
            source.cardinality.is_sequence(),
            max_depth,
        );
        let asked: Vec<_> =
            targets.iter().map(|t| self.asked(t, crate::planner::live_cap_fab::RouteEnd::Plan)).collect();
        reach.iter().any(|((media, is_sequence), caps)| {
            targets.iter().any(|t| self.arrives(media, *is_sequence, t))
                || (*caps < max_depth && asked.iter().any(|a| self.a_save_answers(media, *a)))
        })
    }

    // =========================================================================
    // Single source (degenerate region + divergence)
    // =========================================================================

    fn plan_single_source(
        &self,
        request: &PlanRequest,
        source: &SourceSpec,
        targets: &[MediaUrn],
        registry: &FabricRegistry,
        out: &mut CandidateSink<'_>,
    ) -> Result<(), PlanError> {
        let is_seq = source.cardinality.is_sequence();

        if targets.len() == 1 {
            // THE degenerate region: byte-identical to the historical
            // single-source enumeration — same search, same order, notation
            // from the same knit path.
            let strands = self.paths_to_target(
                &source.media_urn,
                &targets[0],
                is_seq,
                request.max_depth,
                request.max_paths,
                None,
                crate::planner::live_cap_fab::RouteEnd::Plan,
            );
            for strand in &strands {
                let notation = match strand.to_machine_notation(registry) {
                    Ok(notation) => notation,
                    Err(refusal) => {
                        out.exclude(excluded_candidate(&source.media_urn, &targets[0], strand, &refusal, registry)?);
                        continue;
                    }
                };
                let cap_steps = strand.cap_step_count as usize;
                let folded = is_seq && !strand_final_is_sequence(strand, is_seq);
                let outputs = vec![strand.target_media_urn.clone()];
                out.push(PlanCandidate {
                    notation,
                    cost: PlanCost {
                        cap_steps,
                        total_steps: strand.total_steps as usize,
                        max_leg_depth: 0,
                        near: proposal_near(&targets[..1], &[self.route_answer(strand, &targets[0])]),
                        reach: strand.work(is_seq),
                        place: 0,
                    },
                    profile: PlanProfile {
                        source_media: vec![source.media_urn.clone()],
                        target_media: vec![targets[0].clone()],
                        apexes: Vec::new(),
                        converged: folded,
                        diverged: false,
                        outputs,
                        in_roles: false,
                    },
                    label: format!(
                        "{} → {}",
                        label_media(registry, &source.media_urn),
                        label_media(registry, &targets[0])
                    ),
                    rank: 0,
                });
            }
            return Ok(());
        }

        // Multi-target divergence: one strand per target from the shared
        // source, sharing the longest common cap prefix permitted by the
        // divergence location knob.
        let mut per_target: Vec<Strand> = Vec::with_capacity(targets.len());
        for target in targets {
            let mut strands = self.paths_to_target(
                &source.media_urn,
                target,
                is_seq,
                request.max_depth,
                request.max_paths,
                None,
                crate::planner::live_cap_fab::RouteEnd::Plan,
            );
            if strands.is_empty() {
                if request.mode == PlanMode::Configured {
                    return Err(PlanError::Unsatisfiable(format!(
                        "target '{target}' is not reachable from '{}'",
                        source.media_urn
                    )));
                }
                return Ok(()); // Auto: no divergent candidate exists.
            }
            per_target.push(strands.remove(0));
        }

        let shared = shared_prefix_len(&per_target, &request.divergence.location);
        let mut asm = Assembler::new();
        let src_node = asm.add_source(source.media_urn.clone());
        // Shared prefix (may be empty): chain once.
        let mut branch_node = src_node;
        let prefix_caps: Vec<(CapUrn, MediaUrn)> = cap_steps_of(&per_target[0])
            .into_iter()
            .take(shared)
            .collect();
        for (cap_urn, out_media) in &prefix_caps {
            let (n, _) = asm.add_cap(cap_urn, vec![branch_node], out_media.clone());
            branch_node = n;
        }
        // Branches: remaining caps of each target strand from the branch node.
        for strand in &per_target {
            let mut current = branch_node;
            for (i, (cap_urn, out_media)) in cap_steps_of(strand).into_iter().enumerate() {
                if i < shared {
                    continue;
                }
                let (n, _) = asm.add_cap(&cap_urn, vec![current], out_media);
                current = n;
            }
        }
        let resolved = asm.resolve(registry)?;
        let notation = notation_of(vec![resolved])?;
        let cap_steps: usize = per_target
            .iter()
            .map(|s| s.cap_step_count as usize)
            .sum::<usize>()
            - shared * (targets.len() - 1);
        let outputs: Vec<MediaUrn> = per_target.iter().map(|s| s.target_media_urn.clone()).collect();
        let answers: Vec<MediaUrn> = per_target.iter().zip(targets).map(|(s, t)| self.route_answer(s, t)).collect();
        out.push(PlanCandidate {
            notation,
            cost: PlanCost {
                cap_steps,
                total_steps: cap_steps,
                max_leg_depth: 0,
                near: proposal_near(targets, &answers),
                reach: per_target
                    .iter()
                    .map(|s| s.work(is_seq))
                    .max()
                    .expect("a fan-out has a route to each of its targets"),
                place: 0,
            },
            profile: PlanProfile {
                source_media: vec![source.media_urn.clone()],
                target_media: targets.to_vec(),
                apexes: Vec::new(),
                converged: false,
                diverged: true,
                outputs,
                in_roles: false,
            },
            label: format!(
                "{} → {}",
                label_media(registry, &source.media_urn),
                label_medias(registry, targets, " + ")
            ),
            rank: 0,
        });
        Ok(())
    }

    // =========================================================================
    // Multi source: convergence + independent (tasks #28/#29)
    // =========================================================================

    fn plan_multi_source(
        &self,
        request: &PlanRequest,
        targets: &[MediaUrn],
        registry: &FabricRegistry,
        out: &mut CandidateSink<'_>,
    ) -> Result<(), PlanError> {
        let presence = request.convergence.presence;
        let want_converged = presence != ConvergencePresence::Independent;
        let want_independent = presence != ConvergencePresence::Converged;

        let converged_before = out.len();
        if want_converged {
            self.converged_candidates(request, targets, registry, out)?;
        }
        let converged_found = out.len() > converged_before;
        if request.mode == PlanMode::Configured
            && presence == ConvergencePresence::Converged
            && !converged_found
        {
            // Every source reaching this point is individually routable (dead
            // ends were split off before planning) — so the failure is not
            // "no candidate at a node" but "no compatible family": diagnose
            // WHICH sources fail to agree and on which restriction, instead
            // of collapsing into a generic no-apex message.
            return Err(self.diagnose_global_inconsistency(request, targets));
        }

        if want_independent {
            let before = out.len();
            self.independent_candidates(request, targets, registry, out)?;
            if request.mode == PlanMode::Configured
                && presence == ConvergencePresence::Independent
                && out.len() == before
            {
                return Err(PlanError::Unsatisfiable(
                    "independent legs were demanded but not every source reaches every target"
                        .to_string(),
                ));
            }
        }
        Ok(())
    }

    /// Diagnose WHY demanded convergence found no candidate, given that every
    /// source is individually routable. In the presheaf reading of the
    /// configuration space (docs/planner-configuration-space.md §1): each
    /// node's set of admissible choices is nonempty, but no global section
    /// exists — and the useful diagnostic is which restriction between which
    /// nodes admits no agreement. Three cases, most specific first:
    ///
    /// 1. Some PAIR of sources has disjoint scalar reach sets — name the
    ///    pair; their restriction admits no agreement at all.
    /// 2. Every pair agrees somewhere, but no single media is reachable by
    ///    ALL sources — locally compatible, globally inconsistent in the
    ///    strict sense. Name the best-covered witness media and the sources
    ///    that miss it.
    /// 3. Common media exist, but none survives the convergence constraints
    ///    (mechanism/location/`at_type` pin) or continues to the targets —
    ///    name the constraint family that filtered them out.
    fn diagnose_global_inconsistency(
        &self,
        request: &PlanRequest,
        targets: &[MediaUrn],
    ) -> PlanError {
        let sources = &request.sources;
        let names: Vec<String> = sources.iter().map(|s| s.media_urn.to_string()).collect();

        // Case 0 — not a section failure at all: some source has NO route to
        // any requested target ("no candidate at node v"). Configured mode
        // never splits dead ends off, so this is diagnosed here and keeps
        // the Unsatisfiable identity, with the empty nodes named.
        let unroutable: Vec<usize> = sources
            .iter()
            .enumerate()
            .filter(|(_, s)| !self.source_reaches_any_target(s, targets, request.max_depth))
            .map(|(i, _)| i)
            .collect();
        if !unroutable.is_empty() {
            return PlanError::Unsatisfiable(format!(
                "convergence was demanded but source(s) [{}] reach no requested target \
                 within depth {} — no admissible choices at those nodes",
                unroutable
                    .iter()
                    .map(|&i| names[i].clone())
                    .collect::<Vec<_>>()
                    .join(", "),
                request.max_depth
            ));
        }
        let reach_sets: Vec<HashSet<MediaUrn>> = sources
            .iter()
            .map(|s| {
                self.forward_reach(&s.media_urn, s.cardinality.is_sequence(), request.max_depth)
                    .iter()
                    .filter(|((_, is_seq), _)| !*is_seq)
                    .map(|((media, _), _)| media.clone())
                    .collect()
            })
            .collect();

        // Case 1: a pair whose reach sets are disjoint.
        for i in 0..reach_sets.len() {
            for j in (i + 1)..reach_sets.len() {
                if reach_sets[i].is_disjoint(&reach_sets[j]) {
                    return PlanError::GloballyInconsistent {
                        conflicting_sources: vec![names[i].clone(), names[j].clone()],
                        restriction: format!(
                            "no media is reachable from both within depth {} — their \
                             reach sets are disjoint",
                            request.max_depth
                        ),
                    };
                }
            }
        }

        // Case 2: pairwise compatible, but no media covered by ALL sources.
        // Find the best-covered witness and name the sources missing it.
        let mut universe: HashSet<MediaUrn> = HashSet::new();
        for r in &reach_sets {
            universe.extend(r.iter().cloned());
        }
        let mut best: Option<(MediaUrn, Vec<usize>)> = None;
        for media in &universe {
            let missing: Vec<usize> = reach_sets
                .iter()
                .enumerate()
                .filter(|(_, r)| !r.contains(media))
                .map(|(i, _)| i)
                .collect();
            match &best {
                Some((_, best_missing)) if best_missing.len() <= missing.len() => {}
                _ => best = Some((media.clone(), missing)),
            }
        }
        if let Some((witness, missing)) = best {
            if !missing.is_empty() {
                return PlanError::GloballyInconsistent {
                    conflicting_sources: missing.iter().map(|&i| names[i].clone()).collect(),
                    restriction: format!(
                        "every pair of sources shares reachable media, but no single \
                         media is reachable by all {} sources within depth {} — \
                         '{}' is reached by {} of {}; the named sources do not reach it",
                        names.len(),
                        request.max_depth,
                        witness,
                        names.len() - missing.len(),
                        names.len()
                    ),
                };
            }
        }

        // Case 3: common media exist — the convergence constraints or the
        // target tail filtered every one of them out.
        PlanError::GloballyInconsistent {
            conflicting_sources: names,
            restriction: format!(
                "the sources share commonly-reachable media, but none is admissible \
                 as a convergence apex under the requested constraints \
                 (mechanism {:?}, location {:?}, type pin {}) or continues to \
                 [{}] within depth {}",
                request.convergence.mechanism,
                request.convergence.location,
                request
                    .convergence
                    .at_type
                    .as_ref()
                    .map(|t| t.to_string())
                    .unwrap_or_else(|| "none".to_string()),
                targets
                    .iter()
                    .map(|t| t.to_string())
                    .collect::<Vec<_>>()
                    .join(", "),
                request.max_depth
            ),
        }
    }

    /// Enumerate convergence apexes for the request's sources: the depth-0
    /// generalization join plus every media all sources reach as a scalar,
    /// filtered/ordered by the location slider and the `at_type` pin.
    fn enumerate_apexes(&self, request: &PlanRequest, targets: &[MediaUrn]) -> Vec<ApexInfo> {
        let sources = &request.sources;
        let policy = &request.convergence;
        let mechanism_admits = |m: ConvergenceMechanism| {
            policy.mechanism == ConvergenceMechanism::Any || policy.mechanism == m
        };
        let type_admits = |media: &MediaUrn| match &policy.at_type {
            Some(pin) => media.conforms_to(pin),
            None => true,
        };

        let mut apexes: Vec<ApexInfo> = Vec::new();

        // Generalize: the sources' bound at depth 0 — admissible when it is not the
        // trivial top (an empty constraint accepts anything and plans nothing
        // meaningful) and some cap actually consumes it.
        if mechanism_admits(ConvergenceMechanism::Generalize) {
            let source_media: Vec<MediaUrn> = sources.iter().map(|s| s.media_urn.clone()).collect();
            let join = MediaUrn::least_upper_bound(&source_media);
            if !join.is_top()
                && type_admits(&join)
                && !self.get_outgoing_edges(&join, false).is_empty()
            {
                apexes.push(ApexInfo {
                    media: join,
                    mechanism: ConvergenceMechanism::Generalize,
                    depth: 0,
                });
            }
        }

        // Collect: intersection of the sources' scalar reach sets.
        if mechanism_admits(ConvergenceMechanism::Collect) {
            let reaches: Vec<Reach> = sources
                .iter()
                .map(|s| {
                    self.forward_reach(&s.media_urn, s.cardinality.is_sequence(), request.max_depth)
                })
                .collect();
            let mut seen: HashSet<MediaUrn> = HashSet::new();
            for ((media, is_seq), _) in reaches[0].iter() {
                if *is_seq || !seen.insert(media.clone()) {
                    continue;
                }
                if !type_admits(media) {
                    continue;
                }
                let mut depth = 0usize;
                let all = reaches
                    .iter()
                    .all(|r| match r.get(&(media.clone(), false)) {
                        Some(d) => {
                            depth = depth.max(*d);
                            true
                        }
                        None => false,
                    });
                if all {
                    apexes.push(ApexInfo {
                        media: media.clone(),
                        mechanism: ConvergenceMechanism::Collect,
                        depth,
                    });
                }
            }
        }

        // Location slider: filter by the cut position, then order and bound.
        let admitted = |a: &ApexInfo| match policy.location {
            ConvergenceLocation::AtSource => a.depth == 0,
            ConvergenceLocation::AtDepth(k) => a.depth == k,
            ConvergenceLocation::AtTarget => targets
                .iter()
                // A merge gives one value: it ends a plan on bookends.
                .any(|t| self.arrives(&a.media, false, t)),
            ConvergenceLocation::Earliest
            | ConvergenceLocation::Latest
            | ConvergenceLocation::Auto => true,
        };
        apexes.retain(admitted);
        match policy.location {
            ConvergenceLocation::Latest => {
                apexes.sort_by(|a, b| b.depth.cmp(&a.depth).then_with(|| a.media.cmp(&b.media)))
            }
            _ => apexes.sort_by(|a, b| a.depth.cmp(&b.depth).then_with(|| a.media.cmp(&b.media))),
        }
        apexes.truncate(MAX_APEXES);
        apexes
    }

    fn converged_candidates(
        &self,
        request: &PlanRequest,
        targets: &[MediaUrn],
        registry: &FabricRegistry,
        out: &mut CandidateSink<'_>,
    ) -> Result<(), PlanError> {
        // Arity: Staged builds a two-stage join tree when the sources cluster;
        // Single/Partial/Auto run the single-apex path (Partial additionally
        // reduces to the largest converging subset below).
        let apexes = self.enumerate_apexes(request, targets);

        for apex in &apexes {
            match apex.mechanism {
                ConvergenceMechanism::Generalize => {
                    self.generalize_candidates(request, targets, apex, registry, out)?;
                }
                ConvergenceMechanism::Collect => {
                    self.collect_candidates(
                        request,
                        targets,
                        apex,
                        &request.sources,
                        registry,
                        out,
                    )?;
                }
                _ => {}
            }
        }

        // Merge (product) apexes: multi-input caps whose args partition over
        // the sources.
        if request.convergence.mechanism == ConvergenceMechanism::Any
            || request.convergence.mechanism == ConvergenceMechanism::Merge
        {
            self.merge_candidates(request, targets, registry, out)?;
        }

        // Partial arity: if no full convergence emerged, converge the largest
        // subset that shares a Collect apex and run the rest independent.
        if request.convergence.arity == ConvergenceArity::Partial && out.is_empty() {
            self.partial_candidates(request, targets, registry, out)?;
        }

        // Staged arity is satisfied by the same single-apex plans when they
        // exist; a genuine two-stage tree additionally requires per-cluster
        // apexes strictly more specific than the global join. Demanding
        // `Staged` when the sources admit no such structure is unsatisfiable.
        if request.convergence.arity == ConvergenceArity::Staged
            && request.mode == PlanMode::Configured
            && out.is_empty()
        {
            return Err(PlanError::Unsatisfiable(
                "staged convergence was demanded but the sources admit no join tree \
                 (no cluster apex reaches a second-stage apex)"
                    .to_string(),
            ));
        }
        Ok(())
    }

    /// Generalize: the machine is a single-source machine from the join; N
    /// files bind to it at run time (per-file mapping / folding is
    /// cardinality-driven).
    fn generalize_candidates(
        &self,
        request: &PlanRequest,
        targets: &[MediaUrn],
        apex: &ApexInfo,
        registry: &FabricRegistry,
        out: &mut CandidateSink<'_>,
    ) -> Result<(), PlanError> {
        // N anchors ⇒ the bound data enters as a sequence.
        let entry_seq = request.sources.len() > 1
            || request.sources.iter().any(|s| s.cardinality.is_sequence());
        // The join is the least type holding just these sources, whose shapes
        // include combinations no definition publishes: a label names it by
        // the titles of the sources it joins, each once.
        let mut joined: Vec<String> = Vec::new();
        for source in &request.sources {
            let title = label_media(registry, &source.media_urn);
            if !joined.contains(&title) {
                joined.push(title);
            }
        }
        let joined = joined.join(" or ");
        for target in targets {
            let strands: Vec<Strand> = self
                .paths_to_target(
                    &apex.media,
                    target,
                    entry_seq,
                    request.max_depth,
                    request.max_paths,
                    None,
                    crate::planner::live_cap_fab::RouteEnd::Plan,
                )
                .into_iter()
                // SOUNDNESS: a wildcard join (`media:ext`) *conforms to* a
                // value-exact cap input (`media:ext=md;text=prose` — deferred narrowing),
                // so path-finding from the join walks into caps that only some
                // sources satisfy. A generalize machine must accept EVERY
                // source at its entry cap: keep only tails whose entry cap's
                // DECLARED input every source conforms to.
                .filter(|strand| {
                    let Some(entry_in) = strand.steps.iter().find_map(|st| match &st.step_type {
                        StrandStepType::Cap { cap_urn, .. } => {
                            MediaUrn::from_string(cap_urn.in_spec()).ok()
                        }
                        _ => None,
                    }) else {
                        return false;
                    };
                    request
                        .sources
                        .iter()
                        // A source is a detected file: complete.
                        .all(|s| s.media_urn.satisfies(&entry_in))
                })
                .collect();
            for (place, strand) in strands.iter().take(MAX_FOLDS_PER_APEX).enumerate() {
                let notation = match strand.to_machine_notation(registry) {
                    Ok(notation) => notation,
                    Err(refusal) => {
                        out.exclude(excluded_candidate(&apex.media, target, strand, &refusal, registry)?);
                        continue;
                    }
                };
                let folded = !strand_final_is_sequence(strand, entry_seq);
                let cap_steps = strand.cap_step_count as usize;
                let outputs = vec![strand.target_media_urn.clone()];
                out.push(PlanCandidate {
                    notation,
                    cost: PlanCost {
                        cap_steps,
                        total_steps: strand.total_steps as usize,
                        max_leg_depth: 0,
                        near: proposal_near(std::slice::from_ref(target), &[self.route_answer(strand, target)]),
                        reach: strand.work(entry_seq),
                        place,
                    },
                    profile: PlanProfile {
                        source_media: request
                            .sources
                            .iter()
                            .map(|s| s.media_urn.clone())
                            .collect(),
                        target_media: vec![target.clone()],
                        apexes: vec![PlanApex {
                            media_urn: apex.media.clone(),
                            mechanism: ConvergenceMechanism::Generalize,
                            depth: 0,
                        }],
                        converged: folded,
                        diverged: false,
                        outputs,
                        in_roles: false,
                    },
                    label: if folded {
                        format!("Combine as {joined} → {}", label_media(registry, target))
                    } else {
                        format!("Convert each (as {joined}) → {}", label_media(registry, target))
                    },
                    rank: 0,
                });
            }
        }
        Ok(())
    }

    /// Collect: per-source legs homogenize to the apex; a sequence-consuming
    /// fold cap gathers the leg outputs (the resolver's implicit Collect) and
    /// the tail continues to the target(s).
    fn collect_candidates(
        &self,
        request: &PlanRequest,
        targets: &[MediaUrn],
        apex: &ApexInfo,
        sources: &[SourceSpec],
        registry: &FabricRegistry,
        out: &mut CandidateSink<'_>,
    ) -> Result<(), PlanError> {
        // Best leg per source (paths are canonically sorted; take the first).
        let mut legs: Vec<Option<Strand>> = Vec::with_capacity(sources.len());
        for s in sources {
            if s.media_urn.satisfies(&apex.media)
                && !s.cardinality.is_sequence()
            {
                legs.push(None); // already inside the apex — a zero-cap leg
                continue;
            }
            let mut paths = self.paths_to_target(
                &s.media_urn,
                &apex.media,
                s.cardinality.is_sequence(),
                request.max_depth,
                request.max_paths,
                None,
                crate::planner::live_cap_fab::RouteEnd::Leg,
            );
            if paths.is_empty() {
                return Ok(()); // reach map admitted it, but no concrete leg — skip apex
            }
            legs.push(Some(paths.remove(0)));
        }

        // Fold tails from (apex, sequence): first cap must CONSUME the
        // sequence (a genuine fold; a ForEach start is a map, not a converge).
        for target in targets {
            let tails: Vec<Strand> = self
                .paths_to_target(
                    &apex.media,
                    target,
                    true,
                    request.max_depth,
                    request.max_paths,
                    None,
                    crate::planner::live_cap_fab::RouteEnd::Plan,
                )
                .into_iter()
                .filter(|t| {
                    t.steps.iter().find_map(|st| match &st.step_type {
                        StrandStepType::Cap {
                            input_is_sequence, ..
                        } => Some(*input_is_sequence),
                        _ => None,
                    }) == Some(true)
                        && matches!(
                            t.steps.first().map(|st| &st.step_type),
                            Some(StrandStepType::Cap { .. })
                        )
                })
                .take(MAX_FOLDS_PER_APEX)
                .collect();

            for tail in &tails {
                let mut asm = Assembler::new();
                let mut leg_exits: Vec<NodeId> = Vec::with_capacity(sources.len());
                for (s, leg) in sources.iter().zip(legs.iter()) {
                    let entry = asm.add_source(s.media_urn.clone());
                    let exit = match leg {
                        Some(leg) => asm.append_strand(leg, entry),
                        None => entry,
                    };
                    leg_exits.push(exit);
                }
                let n = leg_exits.len();
                let (_, fold_token) = asm.append_strand_fanin(tail, leg_exits)?;
                let Some(resolved) = asm.resolve_candidate(registry)? else { continue };
                if !fold_gathered(&resolved, &fold_token, n) {
                    // Product precedence stole leg outputs into other args —
                    // not a valid fold for these types. Drop, don't mis-wire.
                    continue;
                }
                let notation = notation_of(vec![resolved])?;
                let leg_steps: usize = legs
                    .iter()
                    .map(|l| l.as_ref().map_or(0, |s| s.cap_step_count as usize))
                    .sum();
                let cap_steps = leg_steps + tail.cap_step_count as usize;
                let deepest_leg = legs
                    .iter()
                    .zip(sources)
                    .map(|(l, source)| l.as_ref().map_or(0, |s| s.work(source.cardinality.is_sequence())))
                    .max()
                    .expect("a gather has a leg for each of its sources");
                let outputs = vec![tail.target_media_urn.clone()];
                out.push(PlanCandidate {
                    notation,
                    cost: PlanCost {
                        cap_steps,
                        total_steps: cap_steps + 1, // + the implicit gather
                        max_leg_depth: apex.depth,
                        near: proposal_near(std::slice::from_ref(target), &[self.route_answer(tail, target)]),
                        reach: deepest_leg + tail.work(true),
                        place: 0,
                    },
                    profile: PlanProfile {
                        source_media: sources.iter().map(|s| s.media_urn.clone()).collect(),
                        target_media: vec![target.clone()],
                        apexes: vec![PlanApex {
                            media_urn: apex.media.clone(),
                            mechanism: ConvergenceMechanism::Collect,
                            depth: apex.depth,
                        }],
                        converged: true,
                        diverged: false,
                        outputs,
                        in_roles: false,
                    },
                    label: format!(
                        "Combine via {} → {}",
                        label_media(registry, &apex.media),
                        label_media(registry, target)
                    ),
                    rank: 0,
                });
            }
        }
        Ok(())
    }

    /// Merge (product): a multi-input cap whose distinct data args are each
    /// reachable from a distinct source — the sources stay different types.
    fn merge_candidates(
        &self,
        request: &PlanRequest,
        targets: &[MediaUrn],
        registry: &FabricRegistry,
        out: &mut CandidateSink<'_>,
    ) -> Result<(), PlanError> {
        let sources = &request.sources;
        let n = sources.len();
        let reaches: Vec<Reach> = sources
            .iter()
            .map(|s| {
                self.forward_reach(&s.media_urn, s.cardinality.is_sequence(), request.max_depth)
            })
            .collect();

        'caps: for cap_urn in self.cap_urns() {
            let cap = match registry.get_cached_cap(&cap_urn.to_string()) {
                Ok(cap) => cap,
                // A graph cap the registry holds no definition of offers no
                // args to merge into.
                Err(crate::FabricRegistryError::NotFound(_)) => continue,
                Err(error) => {
                    return Err(PlanError::DefinitionUnavailable {
                        cap_urn: cap_urn.to_string(),
                        error: error.to_string(),
                    })
                }
            };
            // Each arg the cap takes, by its type, and whether the cap requires
            // it: an arg it has a default for is a setting.
            let arg_urns: Vec<(MediaUrn, bool)> = cap
                .args
                .iter()
                .map(|a| {
                    MediaUrn::from_string(a.stream_urn()).map(|urn| (urn, a.required)).map_err(|e| {
                        PlanError::Internal(format!(
                            "cap '{cap_urn}' takes arg '{}' of a type that does not parse: {e}",
                            a.name
                        ))
                    })
                })
                .collect::<Result<_, _>>()?;
            if arg_urns.len() < n {
                continue;
            }
            // Greedy deterministic injection: source i claims the first
            // unclaimed arg some reached media satisfies, choosing the
            // shallowest (then most specific) reached media. An arg the cap
            // does not require is claimed only by a source as it is (depth 0:
            // the source, or its items): no leg of caps makes a source into a
            // setting (decision 59).
            let mut claimed: Vec<bool> = vec![false; arg_urns.len()];
            let mut assignments: Vec<(usize, MediaUrn, usize)> = Vec::with_capacity(n); // (arg idx, concrete media, depth)
            for reach in &reaches {
                let mut best: Option<(usize, MediaUrn, usize)> = None;
                for (a_idx, (arg, required)) in arg_urns.iter().enumerate() {
                    if claimed[a_idx] {
                        continue;
                    }
                    for ((media, is_seq), depth) in reach.iter() {
                        // A reached node is what a step gave: complete.
                        if *is_seq || !media.satisfies(arg) || (!*required && *depth > 0) {
                            continue;
                        }
                        let better = match &best {
                            None => true,
                            Some((_, bm, bd)) => {
                                *depth < *bd
                                    || (*depth == *bd && media.specificity() > bm.specificity())
                                    || (*depth == *bd
                                        && media.specificity() == bm.specificity()
                                        && media < bm)
                            }
                        };
                        if better {
                            best = Some((a_idx, media.clone(), *depth));
                        }
                    }
                }
                match best {
                    Some((a_idx, media, depth)) => {
                        claimed[a_idx] = true;
                        assignments.push((a_idx, media, depth));
                    }
                    None => continue 'caps,
                }
            }
            // The sources are the cap's inputs, each in a role it requires:
            // every one claimed a required arg as it is.
            let in_roles = assignments.iter().all(|(a_idx, _, depth)| *depth == 0 && arg_urns[*a_idx].1);

            // Legs: source i → its assigned concrete media.
            let mut asm = Assembler::new();
            let mut leg_exits: Vec<NodeId> = Vec::with_capacity(n);
            let mut leg_steps_total = 0usize;
            let mut max_leg = 0usize;
            let mut leg_reach = 0usize;
            let mut ok = true;
            for (s, (_a_idx, media, _depth)) in sources.iter().zip(assignments.iter()) {
                let entry = asm.add_source(s.media_urn.clone());
                if s.media_urn.satisfies(media) {
                    leg_exits.push(entry);
                    continue;
                }
                let mut paths = self.paths_to_target(
                    &s.media_urn,
                    media,
                    s.cardinality.is_sequence(),
                    request.max_depth,
                    request.max_paths,
                    None,
                    crate::planner::live_cap_fab::RouteEnd::Leg,
                );
                if paths.is_empty() {
                    ok = false;
                    break;
                }
                let leg = paths.remove(0);
                leg_steps_total += leg.cap_step_count as usize;
                max_leg = max_leg.max(leg.cap_step_count as usize);
                leg_reach = leg_reach.max(leg.work(s.cardinality.is_sequence()));
                let exit = asm.append_strand(&leg, entry);
                leg_exits.push(exit);
            }
            if !ok {
                continue;
            }

            // The merge cap itself, then a tail to each requested target.
            let merge_out = MediaUrn::from_string(cap.urn.out_spec()).map_err(|e| {
                PlanError::Internal(format!("cap '{cap_urn}' out spec invalid: {e}"))
            })?;
            let (merge_node, _) = asm.add_cap(&cap_urn, leg_exits, merge_out.clone());

            let mut tail_steps = 0usize;
            let mut longest_tail = 0usize;
            let mut reached: Vec<MediaUrn> = Vec::new();
            let mut outputs: Vec<MediaUrn> = Vec::new();
            let mut answers: Vec<MediaUrn> = Vec::new();
            for target in targets {
                let merge_gives_sequence = cap.main_output().is_some_and(|output| output.is_sequence);
                if self.arrives(&merge_out, merge_gives_sequence, target) {
                    reached.push(target.clone());
                    outputs.push(merge_out.clone());
                    answers.push(merge_out.clone());
                    continue;
                }
                let mut tails = self.paths_to_target(
                    &merge_out,
                    target,
                    false,
                    request.max_depth,
                    request.max_paths,
                    None,
                    crate::planner::live_cap_fab::RouteEnd::Plan,
                );
                if tails.is_empty() {
                    break;
                }
                let tail = tails.remove(0);
                tail_steps += tail.cap_step_count as usize;
                longest_tail = longest_tail.max(tail.work(false));
                asm.append_strand(&tail, merge_node);
                reached.push(target.clone());
                outputs.push(tail.target_media_urn.clone());
                answers.push(self.route_answer(&tail, target));
            }
            if reached.len() != targets.len() {
                continue;
            }

            // A merge cap whose args the resolver cannot bind for these types is no valid product apex.
            let Some(resolved) = asm.resolve_candidate(registry)? else { continue };
            let notation = notation_of(vec![resolved])?;
            let cap_steps = leg_steps_total + 1 + tail_steps;
            out.push(PlanCandidate {
                notation,
                cost: PlanCost {
                    cap_steps,
                    total_steps: cap_steps,
                    max_leg_depth: max_leg,
                    near: proposal_near(targets, &answers),
                    reach: leg_reach + 1 + longest_tail,
                    place: 0,
                },
                profile: PlanProfile {
                    source_media: sources.iter().map(|s| s.media_urn.clone()).collect(),
                    target_media: targets.to_vec(),
                    apexes: vec![PlanApex {
                        media_urn: merge_out.clone(),
                        mechanism: ConvergenceMechanism::Merge,
                        depth: max_leg,
                    }],
                    converged: true,
                    diverged: targets.len() > 1,
                    outputs,
                    in_roles,
                },
                label: format!(
                    "Assemble with {} → {}",
                    cap.title,
                    label_medias(registry, targets, " + ")
                ),
                rank: 0,
            });
        }
        Ok(())
    }

    /// Independent (map): every source runs its own strand to every target —
    /// disjoint strands, one machine. Only offered when EVERY (source, target)
    /// pair is reachable: never a silent partial result.
    fn independent_candidates(
        &self,
        request: &PlanRequest,
        targets: &[MediaUrn],
        registry: &FabricRegistry,
        out: &mut CandidateSink<'_>,
    ) -> Result<(), PlanError> {
        let mut strands: Vec<MachineStrand> = Vec::new();
        let mut cap_steps = 0usize;
        let mut reach = 0usize;
        let mut outputs: Vec<MediaUrn> = Vec::new();
        let mut answers: Vec<MediaUrn> = Vec::new();
        for s in &request.sources {
            for target in targets {
                let mut paths = self.paths_to_target(
                    &s.media_urn,
                    target,
                    s.cardinality.is_sequence(),
                    request.max_depth,
                    request.max_paths,
                    None,
                    crate::planner::live_cap_fab::RouteEnd::Plan,
                );
                if paths.is_empty() {
                    return Ok(()); // not all pairs reachable — no map candidate
                }
                let strand = paths.remove(0);
                cap_steps += strand.cap_step_count as usize;
                reach = reach.max(strand.work(s.cardinality.is_sequence()));
                outputs.push(strand.target_media_urn.clone());
                answers.push(self.route_answer(&strand, target));
                let mut asm = Assembler::new();
                let entry = asm.add_source(s.media_urn.clone());
                asm.append_strand(&strand, entry);
                strands.push(asm.resolve(registry)?);
            }
        }
        let notation = notation_of(strands)?;
        out.push(PlanCandidate {
            notation,
            cost: PlanCost {
                cap_steps,
                total_steps: cap_steps,
                max_leg_depth: 0,
                near: proposal_near(targets, &answers),
                reach,
                place: 0,
            },
            profile: PlanProfile {
                source_media: request
                    .sources
                    .iter()
                    .map(|s| s.media_urn.clone())
                    .collect(),
                target_media: targets.to_vec(),
                apexes: Vec::new(),
                converged: false,
                diverged: false,
                outputs,
                in_roles: false,
            },
            label: format!("Convert each → {}", label_medias(registry, targets, " + ")),
            rank: 0,
        });
        Ok(())
    }

    /// Partial arity: converge the largest source subset sharing a Collect
    /// apex; the remaining sources go independent — one machine, mixed shape.
    fn partial_candidates(
        &self,
        request: &PlanRequest,
        targets: &[MediaUrn],
        registry: &FabricRegistry,
        out: &mut CandidateSink<'_>,
    ) -> Result<(), PlanError> {
        let n = request.sources.len();
        if n < 3 {
            return Ok(()); // a 2-source partial is just independent
        }
        // Deterministic: drop one source at a time (in order) and retry a full
        // convergence over the remainder; first success wins.
        for drop_idx in 0..n {
            let subset: Vec<SourceSpec> = request
                .sources
                .iter()
                .enumerate()
                .filter(|(i, _)| *i != drop_idx)
                .map(|(_, s)| s.clone())
                .collect();
            let mut sub_req = request.clone();
            sub_req.sources = subset.clone();
            let sub_apexes = self.enumerate_apexes(&sub_req, targets);
            let Some(apex) = sub_apexes
                .iter()
                .find(|a| a.mechanism == ConvergenceMechanism::Collect)
            else {
                continue;
            };
            let mut sub_out = CandidateSink::detached();
            self.collect_candidates(&sub_req, targets, apex, &subset, registry, &mut sub_out)?;
            out.excluded.extend(sub_out.excluded.drain(..));
            let Some(converged) = sub_out.candidates.into_iter().next() else {
                continue;
            };

            // The dropped source runs independent to the first target.
            let dropped = &request.sources[drop_idx];
            let mut paths = self.paths_to_target(
                &dropped.media_urn,
                &targets[0],
                dropped.cardinality.is_sequence(),
                request.max_depth,
                request.max_paths,
                None,
                crate::planner::live_cap_fab::RouteEnd::Plan,
            );
            if paths.is_empty() {
                continue;
            }
            let solo = paths.remove(0);
            let mut asm = Assembler::new();
            let entry = asm.add_source(dropped.media_urn.clone());
            asm.append_strand(&solo, entry);
            let solo_strand = asm.resolve(registry)?;

            // Rebuild the converged machine's strands + the solo strand into
            // one multi-strand machine by re-parsing is unnecessary: the
            // converged candidate's notation is one strand; emit both.
            let notation = format!("{}{}", converged.notation, notation_of(vec![solo_strand])?);
            let cap_steps = converged.cost.cap_steps + solo.cap_step_count as usize;
            let mut outputs = converged.profile.outputs.clone();
            outputs.push(solo.target_media_urn.clone());
            // The farthest of the two parts: how near a plan is, is its farthest output.
            let solo_near = proposal_near(targets, &[self.route_answer(&solo, &targets[0])]);
            out.push(PlanCandidate {
                notation,
                cost: PlanCost {
                    cap_steps,
                    total_steps: cap_steps + 1,
                    max_leg_depth: converged.cost.max_leg_depth,
                    near: converged.cost.near.max(solo_near),
                    reach: converged.cost.reach.max(solo.work(dropped.cardinality.is_sequence())),
                    place: 0,
                },
                profile: PlanProfile {
                    source_media: request
                        .sources
                        .iter()
                        .map(|s| s.media_urn.clone())
                        .collect(),
                    target_media: targets.to_vec(),
                    apexes: converged.profile.apexes.clone(),
                    converged: true,
                    diverged: false,
                    outputs,
                    in_roles: false,
                },
                label: format!("Combine {} of {} sources; convert the rest", n - 1, n),
                rank: 0,
            });
            return Ok(());
        }
        Ok(())
    }

    // =========================================================================
    // Discovery (TargetSpec::Discover)
    // =========================================================================

    /// Discover the targets reachable for a source set: convergent targets
    /// (all sources combine through some apex; tagged with the shallowest
    /// apex) and independent targets (every source reaches it on its own).
    /// The multi-source generalization of `get_reachable_targets`.
    ///
    /// Fault tolerance: a source that reaches NO bookend target at all is a
    /// DEAD END — it is named in the outcome and discovery continues over the
    /// routable subset, so one unroutable input never blanks the whole target
    /// list. All-dead returns an empty target list with every dead end named.
    pub fn discover_convergent_targets(
        &self,
        sources: &[SourceSpec],
        max_depth: usize,
    ) -> Result<ConvergentTargets, PlanError> {
        if sources.is_empty() {
            return Err(PlanError::NoSources);
        }
        let sources = &self.admits_sources(sources)?[..];
        let mut routable: Vec<SourceSpec> = Vec::new();
        let mut dead_end_sources: Vec<MediaUrn> = Vec::new();
        for s in sources {
            let reaches_anything = !self
                .reachable_targets(&s.media_urn, s.cardinality.is_sequence(), max_depth)
                .is_empty();
            if reaches_anything {
                routable.push(s.clone());
            } else {
                dead_end_sources.push(s.media_urn.clone());
            }
        }
        if routable.is_empty() {
            return Ok(ConvergentTargets {
                targets: Vec::new(),
                dead_end_sources,
            });
        }
        let targets = self.discover_targets_for_routable(&routable, max_depth)?;
        Ok(ConvergentTargets {
            targets,
            dead_end_sources,
        })
    }

    /// The discovery enumeration proper, over sources already proven routable.
    fn discover_targets_for_routable(
        &self,
        sources: &[SourceSpec],
        max_depth: usize,
    ) -> Result<Vec<ConvergentTargetInfo>, PlanError> {
        if sources.len() == 1 {
            let s = &sources[0];
            let is_sequence = s.cardinality.is_sequence();
            return Ok(self
                .get_reachable_targets_with_cardinality(&s.media_urn, is_sequence, max_depth)
                .into_iter()
                .map(|reach| ConvergentTargetInfo {
                    media_def: reach.info.media_def,
                    bookends: reach.info.bookends,
                    output: reach.info.output,
                    display_name: reach.info.display_name,
                    min_total_steps: reach.info.min_path_length,
                    apex: None,
                    // Honest fan-in for the degenerate case: a single
                    // SEQUENCE source "combines" only where some route
                    // folds it to a scalar result; a target reached only
                    // per-item is an independent ("convert each") target,
                    // and a scalar source has nothing to combine at all.
                    convergent: is_sequence && reach.reached_scalar,
                })
                .collect());
        }

        let mut results: HashMap<MediaUrn, ConvergentTargetInfo> = HashMap::new();

        // Convergent targets: for each apex (join at 0 + scalar-reach
        // intersection), every sequence-consuming fold from it opens a
        // single-source reachability cone.
        let probe = PlanRequest::discover(sources.to_vec(), max_depth);
        let apexes = self.enumerate_apexes(&probe, &[]);
        for apex in &apexes {
            for (edge, out_seq) in self.get_outgoing_edges(&apex.media, true) {
                let is_fold = matches!(
                    &edge.edge_type,
                    LiveMachinePlanEdgeType::Cap {
                        input_is_sequence: true,
                        ..
                    }
                );
                if !is_fold {
                    continue;
                }
                let mut cone: Vec<(MediaUrn, i32, Option<MediaUrn>)> = self
                    .reachable_targets(
                        &edge.to_spec,
                        out_seq,
                        max_depth.saturating_sub(apex.depth + 1),
                    )
                    .into_iter()
                    .map(|t| (t.media_def, t.min_path_length, t.output))
                    .collect();
                // The fold's own result is a target when it ends on file
                // types: one target, however many it may be; or, a sequence,
                // when it feeds a live output.
                if !edge.to_spec.is_equivalent(&apex.media) {
                    let output = if out_seq { self.output_fed(&edge.to_spec).cloned() } else { None };
                    if self.is_bookend(&edge.to_spec) || output.is_some() {
                        cone.push((edge.to_spec.clone(), 0, output));
                    }
                }
                for (media, extra, output) in cone {
                    let steps = apex.depth as i32 + 1 + extra;
                    let entry =
                        results
                            .entry(media.clone())
                            .or_insert_with(|| ConvergentTargetInfo {
                                media_def: media.clone(),
                                bookends: self.ends_on(&media).to_vec(),
                                output: output.clone(),
                                display_name: media.to_string(),
                                min_total_steps: steps,
                                apex: Some(PlanApex {
                                    media_urn: apex.media.clone(),
                                    mechanism: apex.mechanism,
                                    depth: apex.depth,
                                }),
                                convergent: true,
                            });
                    if steps < entry.min_total_steps || !entry.convergent {
                        entry.min_total_steps = entry.min_total_steps.min(steps);
                        entry.convergent = true;
                        entry.apex = Some(PlanApex {
                            media_urn: apex.media.clone(),
                            mechanism: apex.mechanism,
                            depth: apex.depth,
                        });
                    }
                }
            }
        }

        // Independent targets: reachable from EVERY source on its own.
        let per_source: Vec<HashMap<MediaUrn, (i32, Option<MediaUrn>)>> = sources
            .iter()
            .map(|s| {
                self.reachable_targets(&s.media_urn, s.cardinality.is_sequence(), max_depth)
                    .into_iter()
                    .map(|t| (t.media_def, (t.min_path_length, t.output)))
                    .collect()
            })
            .collect();
        for (media, (first_steps, first_output)) in &per_source[0] {
            let mut total = *first_steps;
            // A target every source reaches feeds an output only when every
            // source's routes reach it as a sequence inside that output.
            let mut output = first_output.clone();
            let all = per_source[1..].iter().all(|m| match m.get(media) {
                Some((steps, fed)) => {
                    total += steps;
                    if fed != &output {
                        output = None;
                    }
                    true
                }
                None => false,
            });
            if !self.is_bookend(media) && output.is_none() {
                continue;
            }
            if all {
                results
                    .entry(media.clone())
                    .or_insert_with(|| ConvergentTargetInfo {
                        media_def: media.clone(),
                        bookends: self.ends_on(media).to_vec(),
                        output,
                        display_name: media.to_string(),
                        min_total_steps: total,
                        apex: None,
                        convergent: false,
                    });
            }
        }

        let mut targets: Vec<ConvergentTargetInfo> = results.into_values().collect();
        // Fewer steps first, then CapDAG's structural order of media URNs;
        // whether a combined result exists is said of a target and orders
        // nothing (decision 60).
        targets.sort_by(|a, b| {
            a.min_total_steps
                .cmp(&b.min_total_steps)
                .then_with(|| a.media_def.cmp(&b.media_def))
        });
        Ok(targets)
    }
}

// =============================================================================
// Ranking: the plans of several sources, as each source alone would be
// =============================================================================

fn nat(n: usize) -> lungo::Nat {
    lungo::Nat::from(n as u64)
}

fn small(n: &lungo::Nat) -> usize {
    n.to_u64().expect("a planner count fits in u64") as usize
}

/// How near the farthest of `outputs`, what of each of a plan's routes answers
/// its target, is to what was asked, `targets`, as the proved model decides it
/// (`planNear`).
fn proposal_near(targets: &[MediaUrn], outputs: &[MediaUrn]) -> (usize, usize) {
    let (side, distance) = crate::formal::exec::plan_near(
        targets.iter().map(|t| t.formal().clone()).collect(),
        outputs.iter().map(|o| o.formal().clone()).collect(),
    );
    (small(&side), small(&distance))
}

/// Rank the plans of several sources by `policy` under the request's
/// `reading`, as the proved model orders them (`planRank`). The plans are
/// handed to it in canonical notation order, which plans equal in every key
/// keep.
fn rank_candidates(candidates: &mut Vec<PlanCandidate>, policy: &RankPolicy, reading: crate::formal::Reading) {
    use crate::formal::{PlanCost as Cost, RankPolicy as Policy};
    candidates.sort_by(|a, b| a.notation.cmp(&b.notation));
    let costs: lungo::List<Cost> = candidates
        .iter()
        .map(|c| Cost {
            cap_steps: nat(c.cost.cap_steps),
            total_steps: nat(c.cost.total_steps),
            max_leg_depth: nat(c.cost.max_leg_depth),
            near: (nat(c.cost.near.0), nat(c.cost.near.1)),
            reach: nat(c.cost.reach),
            place: nat(c.cost.place),
            combined: c.profile.converged,
        })
        .collect();
    let policy = match policy {
        RankPolicy::Intent => Policy::Intent,
        RankPolicy::Shortest => Policy::Shortest,
        RankPolicy::Cost => Policy::Cost,
    };
    let order = crate::formal::exec::plan_rank(policy, reading, costs);
    let mut slots: Vec<Option<PlanCandidate>> = std::mem::take(candidates).into_iter().map(Some).collect();
    *candidates = order
        .iter()
        .map(|index| slots[small(index)].take().expect("the model gives each plan's index once"))
        .collect();
}

// =============================================================================
// Small helpers
// =============================================================================

/// The final cardinality of a strand given the entry cardinality — walk the
/// steps applying each cap's output flag and the ForEach/Collect transitions.
fn strand_final_is_sequence(strand: &Strand, entry_is_sequence: bool) -> bool {
    let mut seq = entry_is_sequence;
    for step in &strand.steps {
        match &step.step_type {
            StrandStepType::Cap {
                input_is_sequence,
                output_is_sequence,
                ..
            } => seq = arrives_as_sequence_after_cap(seq, *input_is_sequence, *output_is_sequence),
            StrandStepType::ForEach { .. } => { /* per-item view; overall stays a sequence */ }
            StrandStepType::Collect { .. } => seq = true,
        }
    }
    seq
}

/// The cap steps of a strand as `(cap_urn, runtime_out)` in order.
fn cap_steps_of(strand: &Strand) -> Vec<(CapUrn, MediaUrn)> {
    strand
        .steps
        .iter()
        .filter_map(|s| match &s.step_type {
            StrandStepType::Cap { cap_urn, .. } => Some((cap_urn.clone(), s.to_spec.clone())),
            _ => None,
        })
        .collect()
}

/// How many leading cap steps a set of strands share (equal cap URN and equal
/// runtime output), clamped by the divergence-location knob.
#[allow(clippy::needless_range_loop)]
fn shared_prefix_len(strands: &[Strand], location: &DivergenceLocation) -> usize {
    let seqs: Vec<Vec<(CapUrn, MediaUrn)>> = strands.iter().map(cap_steps_of).collect();
    let mut common = 0usize;
    let shortest = seqs.iter().map(|s| s.len()).min().unwrap_or(0);
    // A branch must exist: never share ALL caps of the shortest strand.
    let max_shareable = shortest.saturating_sub(1);
    'outer: while common < max_shareable {
        let (cap0, out0) = &seqs[0][common];
        for s in &seqs[1..] {
            let (cap, out) = &s[common];
            if cap != cap0 || !out.is_equivalent(out0) {
                break 'outer;
            }
        }
        common += 1;
    }
    match location {
        DivergenceLocation::AtSource => 0,
        DivergenceLocation::AtDepth(k) => common.min(*k),
        DivergenceLocation::AtTarget | DivergenceLocation::Auto => common,
    }
}

// =============================================================================
// Tests — one per behavior region of docs/planner-configuration-space.md §5
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine::test_fixtures::{
        build_cap, build_cap_with_slot_stdin_pairs, cap_step, media, registry_with, seed_dim, seed_media_titles, seed_titled_media,
        strand_from_steps,
    };
    use crate::planner::plan_space::{SourceSpec, TargetSpec};

    /// The synthetic fabric all region tests share:
    ///
    ///   pdf ──pdf2text──▶ page ─┐
    ///   md  ──md2text ──▶ page ─┤ concat(seq page-ish) ──▶ txt
    ///   ext ──any2text──▶ page ─┘        (the fold)
    ///                     page ──tidy──▶ tidied ──save──▶ txt
    ///
    /// One page alone is tidied and saved, since a join of one value is no step;
    /// several are nearer combined, by the fold, than each saved.
    ///
    /// Bookends: pdf, md, txt (page is an internal type, never a bookend), and
    /// audio and video, file types no cap reads: dead ends.
    fn fabric() -> (LiveCapFab, crate::cap::registry::FabricRegistry) {
        let (caps, bookends) = fabric_caps();
        let registry = registry_with(caps.clone());
        let mut fab = LiveCapFab::new();
        fab.sync_from_caps(&caps, &bookends);
        (fab, registry)
    }

    /// The caps of [`fabric`] and its bookends.
    fn fabric_caps() -> (Vec<crate::Cap>, HashSet<MediaUrn>) {
        let pdf2text = build_cap(
            "cap:in=\"media:document;ext=pdf\";extract;out=\"media:enc=utf8;page\"",
            "pdf2text",
            &["media:document;ext=pdf"],
            "media:enc=utf8;page",
        );
        let md2text = build_cap(
            "cap:in=\"media:ext=md;text=prose\";extract;out=\"media:enc=utf8;page\"",
            "md2text",
            &["media:ext=md;text=prose"],
            "media:enc=utf8;page",
        );
        // The generic denominator consumer: accepts anything WITH an ext.
        let any2text = build_cap(
            "cap:in=\"media:ext\";textize;out=\"media:enc=utf8;page\"",
            "any2text",
            &["media:ext"],
            "media:enc=utf8;page",
        );
        // The fold: consumes a SEQUENCE of utf-8 items, emits one txt.
        let mut concat = build_cap(
            "cap:in=\"media:enc=utf8\";concat;out=\"media:enc=utf8;ext=txt;text=prose\"",
            "concat",
            &["media:enc=utf8"],
            "media:enc=utf8;ext=txt;text=prose",
        );
        concat.args[0].is_sequence = true;

        // One page's own way to a file, a cap longer than the fold.
        let tidy = build_cap(
            "cap:in=\"media:enc=utf8;page\";out=\"media:enc=utf8;tidied\";tidy",
            "tidy",
            &["media:enc=utf8;page"],
            "media:enc=utf8;tidied",
        );
        let save = build_cap(
            "cap:in=\"media:enc=utf8;tidied\";out=\"media:enc=utf8;ext=txt;text=prose\";save",
            "save",
            &["media:enc=utf8;tidied"],
            "media:enc=utf8;ext=txt;text=prose",
        );

        let caps = vec![pdf2text, md2text, any2text, concat, tidy, save];
        let bookends: HashSet<MediaUrn> = [
            media("media:document;ext=pdf"),
            media("media:ext=md;text=prose"),
            media("media:enc=utf8;ext=txt;text=prose"),
            media("media:audio"),
            media("media:video"),
        ]
        .into_iter()
        .collect();
        (caps, bookends)
    }

    fn txt() -> MediaUrn {
        media("media:enc=utf8;ext=txt;text=prose")
    }

    // TEST1410 (region 1, the property): |S|=1 with the single-source preset is
    // BYTE-IDENTICAL to the historical strand enumeration — same set, same
    // order, same notation.
    #[test]
    fn test1410_single_source_reproduces_historical_strands() {
        let (fab, registry) = fabric();
        let request = PlanRequest::single(
            SourceSpec::single(media("media:document;ext=pdf")),
            txt(),
            PlanRequest::DEFAULT_MAX_DEPTH,
            PlanRequest::DEFAULT_MAX_PATHS,
        );
        let candidates = fab
            .plan(&request, &registry)
            .expect("pdf → txt must plan")
            .candidates;
        let historical = fab.find_paths_to_exact_target(
            &media("media:document;ext=pdf"),
            &txt(),
            false,
            PlanRequest::DEFAULT_MAX_DEPTH,
            PlanRequest::DEFAULT_MAX_PATHS,
        ).expect("the source is a file type");
        assert!(
            !historical.is_empty(),
            "the fixture must offer pdf → txt paths"
        );
        assert_eq!(candidates.len(), historical.len());
        for (c, s) in candidates.iter().zip(historical.iter()) {
            let expected = s.to_machine_notation(&registry).expect("strand serializes");
            assert_eq!(
                c.notation, expected,
                "|S|=1 candidate notation must be byte-identical to the historical strand"
            );
        }
        assert!(candidates[0].profile.apexes.is_empty());
        assert!(!candidates[0].profile.diverged);
    }

    // TEST1411 (regions 3+6): heterogeneous pdf+md → txt. The first plan is a
    // converged one: the fixture's only cap that makes txt gathers, so each
    // source alone reads combine; the independent map is offered further
    // down. The converged candidate's notation must carry a fan-in group (the
    // gather) and resolve through the real machine pipeline.
    #[test]
    fn test1411_heterogeneous_convergence_ranks_first() {
        let (fab, registry) = fabric();
        let request = PlanRequest::auto(
            vec![
                SourceSpec::single(media("media:document;ext=pdf")),
                SourceSpec::single(media("media:ext=md;text=prose")),
            ],
            TargetSpec::Exact(vec![txt()]),
        );
        let candidates = fab
            .plan(&request, &registry)
            .expect("pdf+md → txt must plan")
            .candidates;
        assert!(
            candidates.len() >= 2,
            "expected converged AND independent candidates"
        );
        let top = &candidates[0];
        assert!(
            top.profile.converged,
            "the magic pick must combine, got: {}",
            top.label
        );
        assert!(
            !top.profile.apexes.is_empty(),
            "a converged plan names its apex"
        );
        // The Collect-apex candidate gathers distinct legs — its notation must
        // carry a fan-in group. (The top candidate may be the generalize plan,
        // a single-source machine with no fan-in — both shapes must be offered.)
        let collect_candidate = candidates
            .iter()
            .find(|c| {
                c.profile
                    .apexes
                    .iter()
                    .any(|a| a.mechanism == ConvergenceMechanism::Collect)
            })
            .expect("a Collect-apex candidate must be offered for pdf+md");
        assert!(
            collect_candidate.notation.contains("("),
            "a gathered convergence serializes as a fan-in group: {}",
            collect_candidate.notation
        );
        // An independent (map) alternate exists further down.
        assert!(
            candidates
                .iter()
                .any(|c| !c.profile.converged && c.profile.apexes.is_empty()),
            "the independent map must be offered as an alternate"
        );
    }

    // TEST1412 (region 5): the denominator ∨ — pdf ∨ md = media:ext (wildcard
    // promotion) — lands on the generic `any2text` cap with ZERO leg
    // transforms; the generalize candidate must exist and outrank the
    // Collect-apex candidate.
    #[test]
    fn test1412_generalize_denominator_wins() {
        let (fab, registry) = fabric();
        let request = PlanRequest::auto(
            vec![
                SourceSpec::single(media("media:document;ext=pdf")),
                SourceSpec::single(media("media:ext=md;text=prose")),
            ],
            TargetSpec::Exact(vec![txt()]),
        );
        let candidates = fab.plan(&request, &registry).expect("must plan").candidates;
        let generalized: Vec<&PlanCandidate> = candidates
            .iter()
            .filter(|c| {
                c.profile
                    .apexes
                    .iter()
                    .any(|a| a.mechanism == ConvergenceMechanism::Generalize && a.depth == 0)
            })
            .collect();
        assert!(
            !generalized.is_empty(),
            "pdf ∨ md = media:ext must produce a depth-0 generalize candidate via any2text"
        );
        let best_generalized = generalized.iter().map(|c| c.rank).min().expect("non-empty");
        let best_collect = candidates
            .iter()
            .filter(|c| {
                c.profile
                    .apexes
                    .iter()
                    .any(|a| a.mechanism == ConvergenceMechanism::Collect)
            })
            .map(|c| c.rank)
            .min();
        if let Some(best_collect) = best_collect {
            assert!(
                best_generalized < best_collect,
                "the free (depth-0) convergence must outrank the paid Collect apex"
            );
        }
    }

    // TEST1413 (fail-hard): Configured + Converged demanded when no shared apex
    // reaches the target ⇒ Unsatisfiable, never a silent partial result.
    #[test]
    fn test1413_configured_converged_unsatisfiable_fails_hard() {
        let (fab, registry) = fabric();
        let mut request = PlanRequest::auto(
            vec![
                SourceSpec::single(media("media:document;ext=pdf")),
                // No cap consumes audio in this fabric — no leg, no apex. The
                // source deliberately has NO ext tag: with one, pdf ∨ wav =
                // media:ext and the generic any2text would legitimately
                // combine them.
                SourceSpec::single(media("media:audio")),
            ],
            TargetSpec::Exact(vec![txt()]),
        );
        request.mode = PlanMode::Configured;
        request.convergence.presence = ConvergencePresence::Converged;
        let err = fab.plan(&request, &registry).unwrap_err();
        // audio reaches NO target — an empty node ("no candidate at node v"),
        // NOT a section failure — so this stays Unsatisfiable and the empty
        // node is named.
        match &err {
            PlanError::Unsatisfiable(detail) => {
                assert!(
                    detail.contains("media:audio"),
                    "the unroutable source must be named, got: {detail}"
                );
            }
            other => panic!("demanded convergence with an unroutable source must be Unsatisfiable, got {other:?}"),
        }
    }

    // TEST1447: locally admissible, globally inconsistent — every source is
    // individually routable to the target, but the demanded convergence
    // admits no compatible family (here: the at_type pin excludes every
    // shared apex). The failure is the DISTINGUISHED GloballyInconsistent
    // error naming the sources that cannot agree and the failed restriction
    // — never a generic no-apex message.
    #[test]
    fn test1447_globally_inconsistent_names_conflict() {
        let (fab, registry) = fabric();
        let mut request = PlanRequest::auto(
            vec![
                SourceSpec::single(media("media:document;ext=pdf")),
                SourceSpec::single(media("media:ext=md;text=prose")),
            ],
            TargetSpec::Exact(vec![txt()]),
        );
        request.mode = PlanMode::Configured;
        request.convergence.presence = ConvergencePresence::Converged;
        // Pin the convergence type to something no shared apex conforms to:
        // both sources still reach txt individually (locally admissible),
        // but no apex passes the pin (no global section).
        request.convergence.at_type = Some(media("media:image"));
        let err = fab.plan(&request, &registry).unwrap_err();
        match &err {
            PlanError::GloballyInconsistent {
                conflicting_sources,
                restriction,
            } => {
                assert_eq!(
                    conflicting_sources,
                    &vec!["media:document;ext=pdf".to_string(), "media:ext=md;text=prose".to_string()],
                    "both agreeing-but-constrained sources are named"
                );
                assert!(
                    restriction.contains("media:image"),
                    "the failed restriction names the type pin, got: {restriction}"
                );
            }
            other => panic!(
                "locally-admissible/no-section must be GloballyInconsistent, got {other:?}"
            ),
        }
    }

    // TEST1414 (region 7, divergence): one pdf → txt + a second txt-ish target?
    // The fixture has one bookend tail, so exercise multi-target with txt
    // reached twice is meaningless; instead: pdf → [txt] and pdf → [txt, pdf]?
    // pdf itself is a bookend but unreachable as a TARGET (no cap emits pdf).
    // So divergence uses the two REACHABLE targets txt (via concat) and... only
    // txt is a bookend tail. Divergence is therefore asserted structurally on
    // the shared-prefix machinery instead: two strands to the same target share
    // their full common prefix and still branch.
    #[test]
    fn test1414_discover_multi_source_targets() {
        let (fab, _registry) = fabric();
        let targets = fab
            .discover_convergent_targets(
                &[
                    SourceSpec::single(media("media:document;ext=pdf")),
                    SourceSpec::single(media("media:ext=md;text=prose")),
                ],
                PlanRequest::DEFAULT_MAX_DEPTH,
            )
            .expect("discovery must succeed")
            .targets;
        let txt_entry = targets
            .iter()
            .find(|t| t.media_def.is_equivalent(&txt()))
            .expect("txt must be discovered for pdf+md");
        assert!(
            txt_entry.convergent,
            "txt is reachable by COMBINING pdf+md (apex page → concat)"
        );
        assert!(
            txt_entry.apex.is_some(),
            "a convergent target names its apex"
        );
        // Internal, non-bookend media (page) must never be offered as a target.
        assert!(
            !targets.iter().any(|t| t
                .media_def
                .is_equivalent(&media("media:enc=utf8;page"))),
            "non-bookend media must not be discovered as targets"
        );
    }

    // TEST1415 (region 6 as the ONLY option): sources that share NO apex but
    // each reach the target independently ⇒ Auto offers the independent map
    // as the top-ranked (only) shape, not an error.
    #[test]
    fn test1415_independent_when_no_convergence() {
        // A fabric with two disjoint pipelines and NO fold cap.
        let a = build_cap(
            "cap:in=\"media:document;ext=pdf\";to-txt-a;out=\"media:enc=utf8;ext=txt;text=prose\"",
            "a",
            &["media:document;ext=pdf"],
            "media:enc=utf8;ext=txt;text=prose",
        );
        let b = build_cap(
            "cap:in=\"media:ext=md;text=prose\";to-txt-b;out=\"media:enc=utf8;ext=txt;text=prose\"",
            "b",
            &["media:ext=md;text=prose"],
            "media:enc=utf8;ext=txt;text=prose",
        );
        let caps = vec![a, b];
        let registry = registry_with(caps.clone());
        let bookends: HashSet<MediaUrn> = [
            media("media:document;ext=pdf"),
            media("media:ext=md;text=prose"),
            media("media:enc=utf8;ext=txt;text=prose"),
        ]
        .into_iter()
        .collect();
        let mut fab = LiveCapFab::new();
        fab.sync_from_caps(&caps, &bookends);

        let request = PlanRequest::auto(
            vec![
                SourceSpec::single(media("media:document;ext=pdf")),
                SourceSpec::single(media("media:ext=md;text=prose")),
            ],
            TargetSpec::Exact(vec![txt()]),
        );
        let candidates = fab
            .plan(&request, &registry)
            .expect("independent map must plan")
            .candidates;
        let top = &candidates[0];
        assert!(
            !top.profile.converged,
            "with no shared apex the map IS the plan, got: {}",
            top.label
        );
        // The map is a multi-strand machine: two disjoint wiring statements.
        assert!(
            top.notation.matches("->").count() >= 4,
            "two strands expected in: {}",
            top.notation
        );
    }

    // TEST1416 (knob honoured): Independent demanded on the convergent fabric
    // returns ONLY non-converged candidates.
    #[test]
    fn test1416_independent_presence_knob_honoured() {
        let (fab, registry) = fabric();
        let mut request = PlanRequest::auto(
            vec![
                SourceSpec::single(media("media:document;ext=pdf")),
                SourceSpec::single(media("media:ext=md;text=prose")),
            ],
            TargetSpec::Exact(vec![txt()]),
        );
        request.mode = PlanMode::Configured;
        request.convergence.presence = ConvergencePresence::Independent;
        let candidates = fab
            .plan(&request, &registry)
            .expect("independent must plan")
            .candidates;
        assert!(
            candidates.iter().all(|c| !c.profile.converged),
            "Independent presence must exclude converged candidates"
        );
    }

    // TEST1417 (mechanism knob): Collect demanded excludes the generalize
    // candidate; the surviving top candidate's apex is a Collect apex.
    #[test]
    fn test1417_mechanism_knob_honoured() {
        let (fab, registry) = fabric();
        let mut request = PlanRequest::auto(
            vec![
                SourceSpec::single(media("media:document;ext=pdf")),
                SourceSpec::single(media("media:ext=md;text=prose")),
            ],
            TargetSpec::Exact(vec![txt()]),
        );
        request.mode = PlanMode::Configured;
        request.convergence.presence = ConvergencePresence::Converged;
        request.convergence.mechanism = ConvergenceMechanism::Collect;
        let candidates = fab
            .plan(&request, &registry)
            .expect("collect convergence must plan")
            .candidates;
        let top = &candidates[0];
        assert!(top.profile.converged);
        assert!(
            top.profile
                .apexes
                .iter()
                .all(|a| a.mechanism == ConvergenceMechanism::Collect),
            "mechanism=Collect must exclude other apex shapes, got {:?}",
            top.profile.apexes
        );
    }

    // TEST1419 (region 4, product assembly): distinct-typed sources feed the
    // distinct args of one multi-input cap — no homogenization. png claims the
    // image arg directly; pdf's leg homogenizes to page which claims the
    // utf-8 arg. The Merge candidate must exist with the merge cap as apex.
    #[test]
    fn test1419_merge_product_assembly() {
        let pdf2text = build_cap(
            "cap:in=\"media:document;ext=pdf\";extract;out=\"media:enc=utf8;page\"",
            "pdf2text",
            &["media:document;ext=pdf"],
            "media:enc=utf8;page",
        );
        let compose = build_cap(
            "cap:in=\"media:ext=png;image\";compose;out=\"media:enc=utf8;ext=txt;text=prose\"",
            "compose",
            &["media:ext=png;image", "media:enc=utf8"],
            "media:enc=utf8;ext=txt;text=prose",
        );
        let caps = vec![pdf2text, compose];
        let registry = registry_with(caps.clone());
        let bookends: HashSet<MediaUrn> = [
            media("media:document;ext=pdf"),
            media("media:ext=png;image"),
            media("media:enc=utf8;ext=txt;text=prose"),
        ]
        .into_iter()
        .collect();
        let mut fab = LiveCapFab::new();
        fab.sync_from_caps(&caps, &bookends);

        let mut request = PlanRequest::auto(
            vec![
                SourceSpec::single(media("media:ext=png;image")),
                SourceSpec::single(media("media:document;ext=pdf")),
            ],
            TargetSpec::Exact(vec![media("media:enc=utf8;ext=txt;text=prose")]),
        );
        request.mode = PlanMode::Configured;
        request.convergence.presence = ConvergencePresence::Converged;
        request.convergence.mechanism = ConvergenceMechanism::Merge;
        let candidates = fab
            .plan(&request, &registry)
            .expect("product assembly must plan")
            .candidates;
        let top = &candidates[0];
        assert!(top.profile.converged);
        assert!(
            top.profile
                .apexes
                .iter()
                .any(|a| a.mechanism == ConvergenceMechanism::Merge),
            "the product candidate names a Merge apex, got {:?}",
            top.profile.apexes
        );
        assert!(
            top.notation.contains("compose") || top.notation.contains("("),
            "the product wires a fan-in into the multi-input cap: {}",
            top.notation
        );
    }

    // TEST8043: a plan request whose sources include content that is no file
    // type and no live feed's content is refused before anything is planned,
    // naming each such source; so is a discovery of what such sources can
    // become. A live feed's content asked as one value is planned as a
    // sequence. The file sources of the same request plan as before.
    #[test]
    fn test8043_a_plan_request_from_no_file_type_is_refused() {
        let (mut fab, registry) = fabric();
        let page = media("media:enc=utf8;page");
        let models = media("media:enc=utf8;fmt=json;model-list;record");
        let quote = media("media:enc=utf8;fmt=json;market-quote;record");
        let pdf = media("media:document;ext=pdf");
        fab.set_live_contents(&[quote.clone()]);
        let request = PlanRequest::auto(
            vec![
                SourceSpec::single(pdf.clone()),
                SourceSpec::single(page),
                SourceSpec::single(quote.clone()),
                SourceSpec::single(models),
            ],
            TargetSpec::Exact(vec![txt()]),
        );
        let said = "'media:enc=utf8;page', 'media:enc=utf8;fmt=json;model-list;record' are neither file \
                    types nor a live feed's content: a plan begins on a media type that lists file \
                    extensions, or on what a live feed delivers";
        match fab.plan(&request, &registry) {
            Err(error @ PlanError::SourceNotAFileType { .. }) => assert_eq!(error.to_string(), said),
            other => panic!("expected the content sources to be refused, got {:?}", other.map(|o| o.candidates.len())),
        }
        match fab.discover_convergent_targets(&request.sources, PlanRequest::DEFAULT_MAX_DEPTH) {
            Err(error @ PlanError::SourceNotAFileType { .. }) => assert_eq!(error.to_string(), said),
            other => panic!("expected the content sources to be refused, got {:?}", other.map(|t| t.targets.len())),
        }

        let one_quote = fab
            .discover_convergent_targets(&[SourceSpec::single(quote.clone())], PlanRequest::DEFAULT_MAX_DEPTH)
            .expect("a live feed's content");
        let quotes = fab
            .discover_convergent_targets(&[SourceSpec::sequence(quote)], PlanRequest::DEFAULT_MAX_DEPTH)
            .expect("a live feed's content");
        assert_eq!(format!("{one_quote:?}"), format!("{quotes:?}"), "one quote is planned as a sequence");

        let outcome = fab
            .plan(&PlanRequest::auto(vec![SourceSpec::single(pdf)], TargetSpec::Exact(vec![txt()])), &registry)
            .expect("a pdf plans to text");
        assert!(!outcome.candidates.is_empty());
    }

    // TEST8041: a plan's machines hold each of its sources as it is labelled,
    // a complete thing: from a JSON record file, which names no `list`, the
    // route through the collection of JSON objects (whose input refuses lists)
    // and the save of a JSON list of records is a candidate, and so is the
    // fan-out from it to that file and to a YAML list of records.
    #[test]
    fn test8041_a_plan_holds_its_source_as_it_is_labelled() {
        let mut collect = build_cap(
            r#"cap:collect-json-objects;in="media:enc=utf8;fmt=json;!list;record";out="media:enc=utf8;fmt=json;list;record""#,
            "collect",
            &["media:enc=utf8;fmt=json;!list;record"],
            "media:enc=utf8;fmt=json;list;record",
        );
        collect.args[0].is_sequence = true;
        let save_json = build_cap(
            crate::machine::test_fixtures::SAVE_AS_JSON_LIST_OF_RECORDS,
            "save json",
            &["media:enc=utf8;fmt=json;list;record;!ext"],
            "media:enc=utf8;ext=json;fmt=json;list;record",
        );
        let save_yaml = build_cap(
            r#"cap:in="media:enc=utf8;fmt=json;list;record;!ext";out="media:enc=utf8;ext=yaml;fmt=yaml;list;record";save-as-yaml"#,
            "save yaml",
            &["media:enc=utf8;fmt=json;list;record;!ext"],
            "media:enc=utf8;ext=yaml;fmt=yaml;list;record",
        );
        let caps = vec![collect, save_json, save_yaml];
        let registry = registry_with(caps.clone());
        let source = media("media:enc=utf8;ext=json;fmt=json;record");
        let json_list = media("media:enc=utf8;ext=json;fmt=json;list;record");
        let yaml_list = media("media:enc=utf8;ext=yaml;fmt=yaml;list;record");
        let bookends: HashSet<MediaUrn> =
            [source.clone(), json_list.clone(), yaml_list.clone()].into_iter().collect();
        let mut fab = LiveCapFab::new();
        fab.sync_from_caps(&caps, &bookends);

        let single = fab
            .plan(
                &PlanRequest::single(
                    SourceSpec::single(source.clone()),
                    json_list.clone(),
                    PlanRequest::DEFAULT_MAX_DEPTH,
                    PlanRequest::DEFAULT_MAX_PATHS,
                ),
                &registry,
            )
            .expect("the record file plans to a JSON list of records");
        assert!(single.excluded.is_empty(), "no route is excluded: {:?}", single.excluded);
        assert!(
            single.candidates.iter().any(|c| c.notation.contains("collect-json-objects")),
            "the collection is a candidate: {:?}",
            single.candidates.iter().map(|c| &c.notation).collect::<Vec<_>>()
        );

        let fan_out = fab
            .plan(
                &PlanRequest::auto(
                    vec![SourceSpec::single(source)],
                    TargetSpec::Exact(vec![json_list, yaml_list]),
                ),
                &registry,
            )
            .expect("the record file fans out to both lists");
        let top = &fan_out.candidates[0];
        assert!(top.profile.diverged, "{}", top.notation);
        assert_eq!(top.notation.matches("collect-json-objects").count(), 1, "{}", top.notation);
    }

    // TEST1420 (region 7, divergence): one pdf → two targets. The per-target
    // strands share the pdf2text prefix and branch after it (Auto location =
    // longest common prefix); the candidate is marked diverged.
    #[test]
    fn test1420_single_source_multi_target_diverges() {
        let pdf2text = build_cap(
            "cap:in=\"media:document;ext=pdf\";extract;out=\"media:enc=utf8;page\"",
            "pdf2text",
            &["media:document;ext=pdf"],
            "media:enc=utf8;page",
        );
        let page2txt = build_cap(
            "cap:in=\"media:enc=utf8\";print;out=\"media:enc=utf8;ext=txt;text=prose\"",
            "page2txt",
            &["media:enc=utf8"],
            "media:enc=utf8;ext=txt;text=prose",
        );
        let page2html = build_cap(
            "cap:in=\"media:enc=utf8;page\";render;out=\"media:enc=utf8;ext=html\"",
            "page2html",
            &["media:enc=utf8;page"],
            "media:enc=utf8;ext=html",
        );
        let caps = vec![pdf2text, page2txt, page2html];
        let registry = registry_with(caps.clone());
        let bookends: HashSet<MediaUrn> = [
            media("media:document;ext=pdf"),
            media("media:enc=utf8;ext=txt;text=prose"),
            media("media:enc=utf8;ext=html"),
        ]
        .into_iter()
        .collect();
        let mut fab = LiveCapFab::new();
        fab.sync_from_caps(&caps, &bookends);

        let request = PlanRequest::auto(
            vec![SourceSpec::single(media("media:document;ext=pdf"))],
            TargetSpec::Exact(vec![
                media("media:enc=utf8;ext=txt;text=prose"),
                media("media:enc=utf8;ext=html"),
            ]),
        );
        let candidates = fab
            .plan(&request, &registry)
            .expect("fan-out must plan")
            .candidates;
        let top = &candidates[0];
        assert!(top.profile.diverged, "a multi-target plan is a fan-out");
        assert_eq!(top.profile.target_media.len(), 2);
        // The shared prefix means pdf2text appears ONCE in the notation.
        assert_eq!(
            top.notation.matches("extract").count(),
            1,
            "the common pdf2text prefix must be shared, not duplicated: {}",
            top.notation
        );
    }

    // TEST1421 (axis D, the location slider): AtSource admits ONLY depth-0
    // apexes (the free join); AtDepth(1) admits ONLY the paid page apex.
    #[test]
    fn test1421_location_slider_knob() {
        let (fab, registry) = fabric();
        let sources = vec![
            SourceSpec::single(media("media:document;ext=pdf")),
            SourceSpec::single(media("media:ext=md;text=prose")),
        ];

        let mut at_source = PlanRequest::auto(sources.clone(), TargetSpec::Exact(vec![txt()]));
        at_source.mode = PlanMode::Configured;
        at_source.convergence.presence = ConvergencePresence::Converged;
        at_source.convergence.location = ConvergenceLocation::AtSource;
        let candidates = fab
            .plan(&at_source, &registry)
            .expect("AtSource must plan")
            .candidates;
        assert!(
            candidates
                .iter()
                .flat_map(|c| c.profile.apexes.iter())
                .all(|a| a.depth == 0),
            "AtSource admits only depth-0 apexes"
        );

        let mut at_depth = PlanRequest::auto(sources, TargetSpec::Exact(vec![txt()]));
        at_depth.mode = PlanMode::Configured;
        at_depth.convergence.presence = ConvergencePresence::Converged;
        at_depth.convergence.location = ConvergenceLocation::AtDepth(1);
        let candidates = fab
            .plan(&at_depth, &registry)
            .expect("AtDepth(1) must plan")
            .candidates;
        assert!(
            !candidates.is_empty()
                && candidates
                    .iter()
                    .flat_map(|c| c.profile.apexes.iter())
                    .all(|a| a.depth == 1),
            "AtDepth(1) admits only depth-1 apexes"
        );
    }

    // TEST1422 (axis F, the apex-type pin): at_type restricts apexes to types
    // conforming to the pin — the page apex survives, the join does not.
    #[test]
    fn test1422_at_type_pin() {
        let (fab, registry) = fabric();
        let mut request = PlanRequest::auto(
            vec![
                SourceSpec::single(media("media:document;ext=pdf")),
                SourceSpec::single(media("media:ext=md;text=prose")),
            ],
            TargetSpec::Exact(vec![txt()]),
        );
        request.mode = PlanMode::Configured;
        request.convergence.presence = ConvergencePresence::Converged;
        request.convergence.at_type = Some(media("media:page"));
        let candidates = fab
            .plan(&request, &registry)
            .expect("pinned apex must plan")
            .candidates;
        assert!(
            candidates
                .iter()
                .flat_map(|c| c.profile.apexes.iter())
                .all(|a| { a.media_urn.conforms_to(&media("media:page")) }),
            "every apex must conform to the at_type pin"
        );
    }

    // TEST1423 (axis K): Shortest ranks by cap steps, Cost by total steps —
    // both deterministic and both must put a minimal candidate first.
    #[test]
    fn test1423_rank_policies() {
        let (fab, registry) = fabric();
        let sources = vec![
            SourceSpec::single(media("media:document;ext=pdf")),
            SourceSpec::single(media("media:ext=md;text=prose")),
        ];
        let policies: [(RankPolicy, fn(&PlanCandidate) -> usize); 2] = [
            (RankPolicy::Shortest, |c: &PlanCandidate| c.cost.cap_steps),
            (RankPolicy::Cost, |c: &PlanCandidate| c.cost.total_steps),
        ];
        for (policy, key) in policies {
            let mut request = PlanRequest::auto(sources.clone(), TargetSpec::Exact(vec![txt()]));
            request.ranking = policy;
            let candidates = fab.plan(&request, &registry).expect("must plan").candidates;
            let min = candidates.iter().map(key).min().expect("non-empty");
            assert_eq!(
                key(&candidates[0]),
                min,
                "the top candidate must be minimal under the rank policy"
            );
            for w in candidates.windows(2) {
                assert!(key(&w[0]) <= key(&w[1]), "ranking must be monotone");
            }
        }
    }

    // TEST1424 (discover, degenerate |S|=1): single-source discovery returns
    // the reachable bookend targets, never internal media.
    #[test]
    fn test1424_discover_single_source() {
        let (fab, _registry) = fabric();
        let targets = fab
            .discover_convergent_targets(
                &[SourceSpec::single(media("media:document;ext=pdf"))],
                PlanRequest::DEFAULT_MAX_DEPTH,
            )
            .expect("single-source discovery must succeed")
            .targets;
        assert!(
            targets
                .iter()
                .any(|t| t.media_def.is_equivalent(&txt())),
            "txt must be discovered for a single pdf"
        );
        assert!(
            !targets.iter().any(|t| t
                .media_def
                .is_equivalent(&media("media:enc=utf8;page"))),
            "internal (non-bookend) media must not be discovered"
        );
    }

    // TEST1477 (discover, |S|=1 honest convergence): the degenerate branch
    // must derive `convergent` from actual fan-in, not declare every target
    // combined. A single SEQUENCE source marks a target convergent exactly
    // when some route folds the sequence to a scalar result; a single SCALAR
    // source has nothing to combine, so nothing is convergent.
    #[test]
    fn test1477_discover_single_source_convergence_is_honest() {
        let (fab, _registry) = fabric();

        // Sequence of pdfs: txt is reached through the concat fold (sequence
        // → one txt), so it is a genuine "combine all" target.
        let seq_targets = fab
            .discover_convergent_targets(
                &[SourceSpec::sequence(media("media:document;ext=pdf"))],
                PlanRequest::DEFAULT_MAX_DEPTH,
            )
            .expect("sequence single-source discovery must succeed")
            .targets;
        let txt_entry = seq_targets
            .iter()
            .find(|t| t.media_def.is_equivalent(&txt()))
            .expect("txt must be discovered for a pdf sequence");
        assert!(
            txt_entry.convergent,
            "a fold-reachable target of a sequence source is convergent"
        );

        // One scalar pdf: the same targets exist, but there is no sequence
        // to combine — no target may claim to be a combined result.
        let scalar_targets = fab
            .discover_convergent_targets(
                &[SourceSpec::single(media("media:document;ext=pdf"))],
                PlanRequest::DEFAULT_MAX_DEPTH,
            )
            .expect("scalar single-source discovery must succeed")
            .targets;
        assert!(
            !scalar_targets.is_empty(),
            "scalar single-source discovery still finds targets"
        );
        assert!(
            scalar_targets.iter().all(|t| !t.convergent),
            "a scalar source has nothing to combine — no convergent targets"
        );
    }

    // TEST1982: a fold whose args the resolver cannot bind for these legs is
    // no valid fold and is dropped; the plan goes on with the candidates that
    // are, where the refusal used to fail the whole plan.
    #[test]
    fn test1982_a_fold_the_resolver_cannot_bind_is_dropped() {
        let pdf2text = build_cap(
            "cap:in=\"media:document;ext=pdf\";extract;out=\"media:enc=utf8;page\"",
            "pdf2text",
            &["media:document;ext=pdf"],
            "media:enc=utf8;page",
        );
        let md2text = build_cap(
            "cap:in=\"media:ext=md;text=prose\";extract;out=\"media:enc=utf8;page\"",
            "md2text",
            &["media:ext=md;text=prose"],
            "media:enc=utf8;page",
        );
        let mut concat = build_cap(
            "cap:in=\"media:enc=utf8\";concat;out=\"media:enc=utf8;ext=txt;text=prose\"",
            "concat",
            &["media:enc=utf8"],
            "media:enc=utf8;ext=txt;text=prose",
        );
        concat.args[0].is_sequence = true;
        // A fold with two sequence args the legs fit equally: the types do
        // not say which arg each leg is for.
        let mut join2 = build_cap(
            "cap:in=\"media:enc=utf8\";join2;out=\"media:enc=utf8;ext=txt;text=prose\"",
            "join2",
            &["media:enc=utf8", "media:enc=utf8"],
            "media:enc=utf8;ext=txt;text=prose",
        );
        join2.args[0].is_sequence = true;
        join2.args[1].is_sequence = true;
        let caps = vec![pdf2text, md2text, concat, join2];
        let registry = registry_with(caps.clone());
        let bookends: HashSet<MediaUrn> = [
            media("media:document;ext=pdf"),
            media("media:ext=md;text=prose"),
            txt(),
        ]
        .into_iter()
        .collect();
        let mut fab = LiveCapFab::new();
        fab.sync_from_caps(&caps, &bookends);

        let request = PlanRequest::auto(
            vec![
                SourceSpec::single(media("media:document;ext=pdf")),
                SourceSpec::single(media("media:ext=md;text=prose")),
            ],
            TargetSpec::Exact(vec![txt()]),
        );
        let candidates = fab
            .plan(&request, &registry)
            .expect("an unbindable fold is dropped, not a planning failure")
            .candidates;
        assert!(!candidates.is_empty(), "the folds that bind still plan");
        assert!(
            candidates.iter().all(|c| !c.notation.contains("join2")),
            "no candidate goes through the fold the resolver cannot bind"
        );
    }

    // TEST1985: content is no file type. A cap giving a JSON record that is no
    // file (a model list) does not end a plan: from a file, the plan reaches
    // the JSON record file detection reads back through the save cap that
    // writes one, and the model list is not offered as a target.
    #[test]
    fn test1985_content_reaches_a_file_through_its_save_cap() {
        let repos = txt();
        let model_list = media("media:enc=utf8;fmt=json;model-list;record");
        let record_file = media("media:enc=utf8;ext=json;fmt=json;record");
        let list_models = build_cap(
            "cap:in=\"media:enc=utf8;ext=txt;text=prose\";list-models;out=\"media:enc=utf8;fmt=json;model-list;record\"",
            "list-models",
            &["media:enc=utf8;ext=txt;text=prose"],
            "media:enc=utf8;fmt=json;model-list;record",
        );
        let save_record = build_cap(
            "cap:in=\"media:enc=utf8;fmt=json;!list;record;!ext\";out=\"media:enc=utf8;ext=json;fmt=json;record\";save-as-json",
            "save-as-json-record",
            &["media:enc=utf8;fmt=json;!list;record;!ext"],
            "media:enc=utf8;ext=json;fmt=json;record",
        );
        let caps = vec![list_models, save_record];
        let registry = registry_with(caps.clone());
        // The bookends are the file types, the text file and the record file;
        // the model list, a content type, has no extensions.
        let bookends: HashSet<MediaUrn> = [repos.clone(), record_file.clone()].into_iter().collect();
        let mut fab = LiveCapFab::new();
        fab.sync_from_caps(&caps, &bookends);

        let targets = fab
            .discover_convergent_targets(&[SourceSpec::single(repos.clone())], PlanRequest::DEFAULT_MAX_DEPTH)
            .expect("discovery from a text file must succeed")
            .targets;
        assert!(
            targets.iter().any(|t| t.media_def.is_equivalent(&record_file)),
            "the JSON record file is reachable through the save cap"
        );
        assert!(
            targets.iter().all(|t| !t.media_def.is_equivalent(&model_list)),
            "the model list is content, not a file type, and is offered as no target"
        );

        let request = PlanRequest::auto(vec![SourceSpec::single(repos)], TargetSpec::Exact(vec![record_file]));
        let candidates = fab
            .plan(&request, &registry)
            .expect("a text file plans to the JSON record file")
            .candidates;
        assert!(
            candidates.iter().any(|c| c.notation.contains("save-as-json") && c.notation.contains("list-models")),
            "the plan lists the models, then saves the list as a JSON record file"
        );
    }

    // TEST8582: a target naming a record no file holds is planned from one
    // source and from several of different kinds, each plan saving the record
    // as its file, ranked by how near the record is, and no source is a dead end
    #[test]
    fn test8582_a_named_record_is_planned_by_saving_it_from_several_sources() {
        let markdown = media("media:enc=utf8;ext=md;text=prose");
        let model_list = media("media:enc=utf8;fmt=json;model-list;record");
        let record_file = media("media:enc=utf8;ext=json;fmt=json;record");
        let caps = vec![
            build_cap(
                "cap:in=\"media:enc=utf8;text=prose\";list-models;out=\"media:enc=utf8;fmt=json;model-list;record\"",
                "list-models",
                &["media:enc=utf8;text=prose"],
                "media:enc=utf8;fmt=json;model-list;record",
            ),
            build_cap(
                "cap:in=\"media:enc=utf8;fmt=json;!list;record;!ext\";out=\"media:enc=utf8;ext=json;fmt=json;record\";save-as-json",
                "save-as-json-record",
                &["media:enc=utf8;fmt=json;!list;record;!ext"],
                "media:enc=utf8;ext=json;fmt=json;record",
            ),
        ];
        let registry = registry_with(caps.clone());
        let bookends: HashSet<MediaUrn> = [txt(), markdown.clone(), record_file].into_iter().collect();
        let mut fab = LiveCapFab::new();
        fab.sync_from_caps(&caps, &bookends);

        for sources in [vec![txt()], vec![txt(), markdown]] {
            let count = sources.len();
            let request = PlanRequest::auto(
                sources.into_iter().map(SourceSpec::single).collect(),
                TargetSpec::Exact(vec![model_list.clone()]),
            );
            let outcome = fab.plan(&request, &registry).expect("the record is saved from every source");
            assert!(outcome.dead_end_sources.is_empty(), "{count} source(s): every source reaches the record");
            assert!(!outcome.candidates.is_empty());
            for candidate in &outcome.candidates {
                assert!(
                    candidate.notation.contains("list-models") && candidate.notation.contains("save-as-json"),
                    "{count} source(s): {}",
                    candidate.notation
                );
                assert_eq!(
                    candidate.cost.near,
                    proposal_near(std::slice::from_ref(&model_list), std::slice::from_ref(&model_list)),
                    "{count} source(s): as near as the record it saves"
                );
            }
        }
    }

    // TEST1981: a route that runs a one-value cap per item after a ForEach
    // arrives with a sequence, as a machine's iteration gives it: from a
    // sequence of pdfs, a thumbnail is reached only per item (no fold), so it
    // is no combined target; txt, folded by concat, is.
    #[test]
    fn test1981_a_per_item_route_arrives_as_a_sequence() {
        let pdf2text = build_cap(
            "cap:in=\"media:document;ext=pdf\";extract;out=\"media:enc=utf8;page\"",
            "pdf2text",
            &["media:document;ext=pdf"],
            "media:enc=utf8;page",
        );
        let mut concat = build_cap(
            "cap:in=\"media:enc=utf8\";concat;out=\"media:enc=utf8;ext=txt;text=prose\"",
            "concat",
            &["media:enc=utf8"],
            "media:enc=utf8;ext=txt;text=prose",
        );
        concat.args[0].is_sequence = true;
        let thumb = build_cap(
            "cap:in=\"media:document;ext=pdf\";thumbnail;out=\"media:ext=png;image\"",
            "thumb",
            &["media:document;ext=pdf"],
            "media:ext=png;image",
        );
        let caps = vec![pdf2text, concat, thumb];
        let png = media("media:ext=png;image");
        let bookends: HashSet<MediaUrn> =
            [media("media:document;ext=pdf"), txt(), png.clone()].into_iter().collect();
        let mut fab = LiveCapFab::new();
        fab.sync_from_caps(&caps, &bookends);

        let targets = fab
            .discover_convergent_targets(
                &[SourceSpec::sequence(media("media:document;ext=pdf"))],
                PlanRequest::DEFAULT_MAX_DEPTH,
            )
            .expect("sequence single-source discovery must succeed")
            .targets;
        let png_target = targets
            .iter()
            .find(|t| t.media_def.is_equivalent(&png))
            .expect("png is reachable from a pdf sequence");
        assert!(!png_target.convergent, "png is reached only per item: no combined result");
        let txt_target = targets
            .iter()
            .find(|t| t.media_def.is_equivalent(&txt()))
            .expect("txt is reachable from a pdf sequence");
        assert!(txt_target.convergent, "txt is reached through the concat fold");

        let reach = fab
            .get_reachable_targets_with_cardinality(&media("media:document;ext=pdf"), true, PlanRequest::DEFAULT_MAX_DEPTH)
            .into_iter()
            .find(|r| r.info.media_def.is_equivalent(&png))
            .expect("png is reachable");
        assert!(reach.reached_sequence && !reach.reached_scalar, "png arrives only as a sequence");
    }

    // TEST1425 (bounds): max_candidates truncates AFTER ranking and ranks are
    // re-assigned densely from 0.
    #[test]
    fn test1425_max_candidates_truncation() {
        let (fab, registry) = fabric();
        let mut request = PlanRequest::auto(
            vec![
                SourceSpec::single(media("media:document;ext=pdf")),
                SourceSpec::single(media("media:ext=md;text=prose")),
            ],
            TargetSpec::Exact(vec![txt()]),
        );
        request.max_candidates = 1;
        let candidates = fab.plan(&request, &registry).expect("must plan").candidates;
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].rank, 0);
    }

    // TEST1432 (axis I): divergence AtSource shares NOTHING — the common
    // pdf2text prefix is duplicated per branch instead of shared.
    #[test]
    fn test1432_divergence_at_source_duplicates_prefix() {
        let pdf2text = build_cap(
            "cap:in=\"media:document;ext=pdf\";extract;out=\"media:enc=utf8;page\"",
            "pdf2text",
            &["media:document;ext=pdf"],
            "media:enc=utf8;page",
        );
        let page2txt = build_cap(
            "cap:in=\"media:enc=utf8\";print;out=\"media:enc=utf8;ext=txt;text=prose\"",
            "page2txt",
            &["media:enc=utf8"],
            "media:enc=utf8;ext=txt;text=prose",
        );
        let page2html = build_cap(
            "cap:in=\"media:enc=utf8;page\";render;out=\"media:enc=utf8;ext=html\"",
            "page2html",
            &["media:enc=utf8;page"],
            "media:enc=utf8;ext=html",
        );
        let caps = vec![pdf2text, page2txt, page2html];
        let registry = registry_with(caps.clone());
        let bookends: HashSet<MediaUrn> = [
            media("media:document;ext=pdf"),
            media("media:enc=utf8;ext=txt;text=prose"),
            media("media:enc=utf8;ext=html"),
        ]
        .into_iter()
        .collect();
        let mut fab = LiveCapFab::new();
        fab.sync_from_caps(&caps, &bookends);

        let mut request = PlanRequest::auto(
            vec![SourceSpec::single(media("media:document;ext=pdf"))],
            TargetSpec::Exact(vec![
                media("media:enc=utf8;ext=txt;text=prose"),
                media("media:enc=utf8;ext=html"),
            ]),
        );
        request.divergence.location = DivergenceLocation::AtSource;
        let candidates = fab.plan(&request, &registry).expect("must plan").candidates;
        assert_eq!(
            candidates[0].notation.matches("extract").count(),
            2,
            "AtSource divergence must NOT share the prefix: {}",
            candidates[0].notation
        );
    }

    // TEST1418 (region 2 degenerate fold): ONE sequence anchor of pdfs → txt.
    // The plan is single-source; the fold happens because the entry is a
    // sequence and concat consumes it — profile.converged reflects the fold.
    #[test]
    fn test1418_sequence_source_folds() {
        let (fab, registry) = fabric();
        let request = PlanRequest::auto(
            vec![SourceSpec::sequence(media("media:document;ext=pdf"))],
            TargetSpec::Exact(vec![txt()]),
        );
        let candidates = fab
            .plan(&request, &registry)
            .expect("pdf-batch → txt must plan")
            .candidates;
        assert!(
            candidates.iter().any(|c| c.profile.converged),
            "a sequence source folding through concat must yield a combined-result candidate"
        );
    }

    // TEST1426 (dead-end fault tolerance): pdf + md + audio → txt. Audio has
    // no consumer in the fabric, which previously made the WHOLE plan fail
    // (every strategy demands full coverage). Now the audio source is named a
    // dead end, planning continues over pdf+md, and nothing is silent: the
    // outcome lists the dead end and every candidate label names it.
    #[test]
    fn test1426_dead_end_source_is_named_and_planning_continues() {
        let (fab, registry) = fabric();
        let request = PlanRequest::auto(
            vec![
                SourceSpec::single(media("media:document;ext=pdf")),
                SourceSpec::single(media("media:ext=md;text=prose")),
                SourceSpec::single(media("media:audio")),
            ],
            TargetSpec::Exact(vec![txt()]),
        );
        let outcome = fab
            .plan(&request, &registry)
            .expect("pdf+md must still plan");
        assert_eq!(
            outcome.dead_end_sources,
            vec![media("media:audio")],
            "the unroutable source must be named a dead end"
        );
        assert!(
            !outcome.candidates.is_empty(),
            "routable sources must still get plans"
        );
        for candidate in &outcome.candidates {
            assert!(
                candidate.label.contains("media:audio"),
                "a dead-end plan label must name what was left out, got: {}",
                candidate.label
            );
            assert_eq!(
                candidate.profile.source_media,
                vec![media("media:document;ext=pdf"), media("media:ext=md;text=prose")],
                "candidate profiles cover exactly the routable sources"
            );
        }
    }

    // TEST1427 (all sources dead): nothing routable stays a hard NoPlan —
    // fault tolerance never fabricates an empty success.
    #[test]
    fn test1427_all_dead_sources_still_no_plan() {
        let (fab, registry) = fabric();
        let request = PlanRequest::auto(
            vec![
                SourceSpec::single(media("media:audio")),
                SourceSpec::single(media("media:video")),
            ],
            TargetSpec::Exact(vec![txt()]),
        );
        let err = fab.plan(&request, &registry).unwrap_err();
        assert!(
            matches!(err, PlanError::NoPlan { .. }),
            "all-dead must remain NoPlan, got {err:?}"
        );
    }

    // TEST8108: a strand the search finds that no machine can hold is not
    // offered, and is named as excluded with the resolver's reason, while the
    // strands that can be held are still planned. Here the search's graph holds
    // `any2text` and the registry the strands are written against does not, so
    // pdf → txt by any2text cannot be written; pdf → txt by pdf2text can. With
    // pdf2text gone too, the plan has no candidate and is the excluded strand,
    // not "no plan".
    #[test]
    fn test8108_a_strand_no_machine_holds_is_excluded_by_name_and_the_rest_plan() {
        let (fab, _) = fabric();
        let any2text = "cap:in=\"media:ext\";textize;out=\"media:enc=utf8;page\"";
        let (caps, _) = fabric_caps();
        let registry = registry_with(caps.iter().filter(|cap| cap.title != "any2text").cloned().collect());
        let request = PlanRequest::single(
            SourceSpec::single(media("media:document;ext=pdf")),
            txt(),
            PlanRequest::DEFAULT_MAX_DEPTH,
            PlanRequest::DEFAULT_MAX_PATHS,
        );
        let outcome = fab
            .plan(&request, &registry)
            .expect("pdf → txt by pdf2text is still planned");
        assert!(!outcome.candidates.is_empty());
        assert!(outcome.candidates.iter().all(|c| !c.notation.contains("textize")));
        assert_eq!(outcome.excluded.len(), 1, "{:?}", outcome.excluded);
        let excluded = &outcome.excluded[0];
        let any2text = crate::CapUrn::from_string(any2text).unwrap().to_string();
        assert!(excluded.strand.contains(&any2text), "{}", excluded.strand);
        assert!(excluded.reason.contains("textize"), "the reason names the cap: {}", excluded.reason);
        // Its steps by their titles, in order; a cap the registry does not hold
        // is refused at no step's input, so the refusal names none.
        let titles: Vec<&str> = excluded.steps.iter().map(|step| step.title.as_str()).collect();
        assert_eq!(titles, vec!["any2text", "tidy", "save"]);
        assert_eq!(excluded.steps[0].cap_urn, any2text);
        assert_eq!(excluded.refusal, None);

        let (mut caps, bookends) = fabric_caps();
        caps.retain(|cap| cap.title != "pdf2text");
        let mut fab = LiveCapFab::new();
        fab.sync_from_caps(&caps, &bookends);
        caps.retain(|cap| cap.title != "any2text");
        let outcome = fab
            .plan(&request, &registry_with(caps))
            .expect("strands were found: the outcome names them, it is not \"no plan\"");
        assert!(outcome.candidates.is_empty(), "{:?}", outcome.candidates);
        assert_eq!(outcome.excluded.len(), 1, "{:?}", outcome.excluded);
        assert!(outcome.excluded[0].strand.contains(&any2text), "{}", outcome.excluded[0].strand);
    }

    const JSON_RECORD: &str = "media:enc=utf8;fmt=json;record";
    const JSON_RECORD_NOT_LIST: &str = "media:enc=utf8;fmt=json;record;!list";
    const YAML_RECORD: &str = "media:enc=utf8;fmt=yaml;record";
    const TO_YAML: &str = "cap:in=\"media:enc=utf8;fmt=json;record;!list\";to-yaml;out=\"media:enc=utf8;fmt=yaml;record\"";

    /// A JSON record to YAML by a step that takes only a record that is not a
    /// list, beside the caps in `beside`, with the titles of the media in
    /// `titled` defined: the strand through that step, and the resolver's
    /// refusal of it written as a machine whose input is the JSON record
    /// written as a type, which may be a list. A route the planner finds from
    /// a JSON record holds what that record is labelled and is not refused
    /// (TEST8041); a machine's own text types its inputs.
    fn record_to_yaml(
        beside: Vec<crate::Cap>,
        titled: &[&str],
    ) -> (crate::cap::registry::FabricRegistry, Strand, MachineAbstractionError) {
        let mut caps = vec![build_cap(TO_YAML, "JSON to YAML", &[JSON_RECORD_NOT_LIST], YAML_RECORD)];
        caps.extend(beside);
        let registry = registry_with(caps);
        seed_media_titles(&registry, titled);
        let strand = strand_from_steps(
            vec![cap_step(TO_YAML, "JSON to YAML", JSON_RECORD, YAML_RECORD)],
            "a JSON record through YAML",
        );
        let wiring = PreInternedWiring {
            token_id: StepToken::mint(),
            foreach_identity: ForEachIdentity::MintIfRequired,
            cap_urn: CapUrn::from_string(TO_YAML).unwrap(),
            named_sources: Vec::new(),
            source_node_ids: vec![0],
            targets: vec![(None, 1)],
            policy: crate::machine::StepPolicy::default(),
            included_as: Vec::new(),
        };
        let refusal = resolve_pre_interned(vec![media(JSON_RECORD), media(YAML_RECORD)], &[], &[wiring], &registry, 0)
            .expect_err("a JSON record written as a type may be a list");
        (registry, strand, refusal)
    }

    /// The excluded candidate `record_to_yaml`'s strand is, for its refusal.
    fn excluded_record_to_yaml(
        registry: &crate::cap::registry::FabricRegistry,
        strand: &Strand,
        refusal: &MachineAbstractionError,
    ) -> ExcludedCandidate {
        excluded_candidate(&media(JSON_RECORD), &media(YAML_RECORD), strand, refusal, registry)
            .expect("an excluded candidate says what it can of its strand")
    }

    fn titled(urn: &str) -> TitledMedia {
        titled_by(urn, urn)
    }

    /// `urn` with the title of the published definition `defined` it resolves to.
    fn titled_by(urn: &str, defined: &str) -> TitledMedia {
        TitledMedia { urn: media(urn).to_string(), title: MediaTitle::Defined(format!("Title for {defined}")) }
    }

    fn seed_list_marker(registry: &crate::cap::registry::FabricRegistry) {
        seed_dim(registry, "list-marker", "List Marker", &[("list", "List", "list", "*")]);
    }

    fn seed_data_format(registry: &crate::cap::registry::FabricRegistry) {
        seed_dim(registry, "data-format", "Data Format", &[("json", "JSON", "fmt", "json"), ("yaml", "YAML", "fmt", "yaml")]);
    }

    // TEST13144: a strand refused at the main input of a step is excluded
    // naming that step and input by their titles and names, and how what the
    // input takes differs from what it is given by the published dims, in the
    // planner's own words for what a media says of a dim: the step takes a JSON
    // record that is no list, and is given one that does not say.
    #[test]
    fn test13144_a_strand_refused_at_an_input_says_how_by_the_published_dims() {
        let (registry, strand, refusal) = record_to_yaml(Vec::new(), &[JSON_RECORD]);
        seed_list_marker(&registry);
        let excluded = &excluded_record_to_yaml(&registry, &strand, &refusal);
        let to_yaml = crate::CapUrn::from_string(TO_YAML).unwrap().to_string();
        assert_eq!(
            excluded.steps,
            vec![ExcludedStep { cap_urn: to_yaml.clone(), title: "JSON to YAML".to_string() }]
        );
        assert_eq!(
            excluded.refusal,
            Some(StrandRefusal {
                cap_urn: to_yaml,
                cap_title: "JSON to YAML".to_string(),
                input: Some(RefusingInput {
                    name: "input".to_string(),
                    // `!list` refines the published JSON record: its title.
                    accepts: titled_by(JSON_RECORD_NOT_LIST, JSON_RECORD),
                    differences: DimDifferences::Said {
                        dims: vec![DimDifference {
                            dim: "list-marker".to_string(),
                            dim_title: "List Marker".to_string(),
                            takes: DimState::None,
                            given: DimState::Open,
                        }],
                        unworded: Vec::new(),
                    },
                }),
                given: titled(JSON_RECORD),
            })
        );
        assert!(excluded.reason.contains("to-yaml"), "the resolver's own text stays: {}", excluded.reason);
    }

    // TEST13148: a tag the two media write differently that no published dim
    // carries is listed as unworded, for the URNs to say: the dims never guess
    // at it.
    #[test]
    fn test13148_a_difference_no_dim_publishes_is_unworded() {
        let (registry, strand, refusal) = record_to_yaml(Vec::new(), &[JSON_RECORD]);
        let excluded = excluded_record_to_yaml(&registry, &strand, &refusal);
        let input = excluded.refusal.as_ref().and_then(|r| r.input.as_ref()).expect("refused at its main input");
        assert_eq!(
            input.differences,
            DimDifferences::Said { dims: Vec::new(), unworded: vec!["list".to_string()] }
        );
    }

    // TEST13149: dims the registry cannot give are the excluded strand's to
    // say, with the registry's account of it: the strand is still excluded,
    // and says it, never failing the plan it is excluded from.
    #[test]
    fn test13149_dims_the_registry_cannot_give_stay_with_the_excluded_strand() {
        let (registry, strand, refusal) = record_to_yaml(Vec::new(), &[JSON_RECORD]);
        seed_list_marker(&registry);
        registry.pin_dim_for_test("file-type", 1);
        let excluded = excluded_record_to_yaml(&registry, &strand, &refusal);
        let input = excluded.refusal.as_ref().and_then(|r| r.input.as_ref()).expect("refused at its main input");
        match &input.differences {
            DimDifferences::Unavailable { error } => assert!(error.contains("file-type"), "{error}"),
            other => panic!("the dims could not be had, and say so: {other:?}"),
        }
    }

    // TEST13150: a step refused at no named arg that takes no input has no
    // input to compare, and the refusal says so by naming none.
    #[test]
    fn test13150_a_refused_step_with_no_main_input_names_no_input() {
        let generate = "cap:in=\"media:void\";generate;out=\"media:enc=utf8;fmt=json;record\"";
        let registry = registry_with(vec![build_cap(generate, "Generate", &[], JSON_RECORD)]);
        seed_media_titles(&registry, &[JSON_RECORD]);
        let refusal = MachineAbstractionError::UnmatchedSourceInCapArgs {
            strand_index: 0,
            cap_urn: CapUrn::from_string(generate).unwrap().to_string(),
            source_urn: media(JSON_RECORD).to_string(),
        };
        let strand = strand_from_steps(vec![cap_step(generate, "Generate", JSON_RECORD, JSON_RECORD)], "generate");
        let excluded = excluded_candidate(&media(JSON_RECORD), &media(JSON_RECORD), &strand, &refusal, &registry)
            .expect("the refused cap is a step of the strand");
        let refused = excluded.refusal.expect("refused at a step");
        assert_eq!(refused.input, None);
        assert_eq!(refused.given, titled(JSON_RECORD));
    }

    // TEST13145: a refusal of a member named into an arg names that arg, what
    // it takes and what it is given, each media by its title, and how they
    // differ by the published dims, beside the resolver's own text.
    #[test]
    fn test13145_an_arg_refusal_names_the_arg_what_it_takes_and_what_it_is_given() {
        let to_json = "cap:in=\"media:enc=utf8;fmt=yaml;record\";to-json;out=\"media:enc=utf8;fmt=json;record\"";
        let registry = registry_with(vec![build_cap(to_json, "YAML to JSON", &[YAML_RECORD], JSON_RECORD)]);
        seed_media_titles(&registry, &[JSON_RECORD, YAML_RECORD]);
        seed_data_format(&registry);
        // A JSON record named into the step's YAML input.
        let wiring = PreInternedWiring {
            token_id: StepToken::mint(),
            foreach_identity: ForEachIdentity::MintIfRequired,
            cap_urn: CapUrn::from_string(to_json).unwrap(),
            named_sources: vec![("input".to_string(), crate::machine::BindingSource::Node(0))],
            source_node_ids: Vec::new(),
            targets: vec![(None, 1)],
            policy: crate::machine::StepPolicy::default(),
            included_as: Vec::new(),
        };
        let refusal = resolve_pre_interned(vec![media(JSON_RECORD), media(JSON_RECORD)], &[], &[wiring], &registry, 0)
            .expect_err("a JSON record is no YAML record");
        assert!(
            matches!(refusal, MachineAbstractionError::SourceDoesNotConformToArg { .. }),
            "{refusal:?}"
        );
        let strand = strand_from_steps(
            vec![cap_step(to_json, "YAML to JSON", JSON_RECORD, JSON_RECORD)],
            "JSON record through YAML to JSON",
        );
        let excluded = excluded_candidate(&media(JSON_RECORD), &media(JSON_RECORD), &strand, &refusal, &registry)
            .expect("the refused cap is a step of the strand");
        assert_eq!(
            excluded.refusal,
            Some(StrandRefusal {
                cap_urn: CapUrn::from_string(to_json).unwrap().to_string(),
                cap_title: "YAML to JSON".to_string(),
                input: Some(RefusingInput {
                    name: "input".to_string(),
                    accepts: titled(YAML_RECORD),
                    differences: DimDifferences::Said {
                        dims: vec![DimDifference {
                            dim: "data-format".to_string(),
                            dim_title: "Data Format".to_string(),
                            takes: DimState::Value { value: "yaml".to_string(), value_title: "YAML".to_string() },
                            given: DimState::Value { value: "json".to_string(), value_title: "JSON".to_string() },
                        }],
                        unworded: Vec::new(),
                    },
                }),
                given: titled(JSON_RECORD),
            })
        );
        assert_eq!(excluded.reason, refusal.to_string());
    }

    // TEST13146: a media type an excluded strand names that the registry does
    // not define is that strand's to say, never the plan's: its refusal names
    // the media by URN with the registry's account of the missing title, and
    // a title is never made up.
    #[test]
    fn test13146_an_undefined_media_an_excluded_strand_names_stays_with_that_strand() {
        let (registry, strand, refused) = record_to_yaml(Vec::new(), &[]);
        let excluded = excluded_record_to_yaml(&registry, &strand, &refused);
        let refusal = excluded.refusal.as_ref().expect("refused at the step's input");
        assert_eq!(refusal.cap_title, "JSON to YAML");
        assert_eq!(refusal.given.urn, media(JSON_RECORD).to_string());
        match &refusal.given.title {
            MediaTitle::Unavailable { error } => assert!(!error.is_empty()),
            other => panic!("no title is made up for an undefined media: {other:?}"),
        }
    }

    // TEST1428 (full coverage ⇒ no dead ends): the ordinary pdf+md plan must
    // not name any dead ends.
    #[test]
    fn test1428_full_coverage_has_no_dead_ends() {
        let (fab, registry) = fabric();
        let request = PlanRequest::auto(
            vec![
                SourceSpec::single(media("media:document;ext=pdf")),
                SourceSpec::single(media("media:ext=md;text=prose")),
            ],
            TargetSpec::Exact(vec![txt()]),
        );
        let outcome = fab.plan(&request, &registry).expect("must plan");
        assert!(outcome.dead_end_sources.is_empty());
    }

    // TEST1429 (streaming observer): plan_with_observer fires per NEW
    // candidate as assembled — the pre-rank stream the PlanMachinesStream RPC
    // relays. Every final candidate was announced (by notation) and no
    // notation is announced twice (the sink dedups at the source).
    #[test]
    fn test1429_observer_streams_deduplicated_candidates() {
        let (fab, registry) = fabric();
        let request = PlanRequest::auto(
            vec![
                SourceSpec::single(media("media:document;ext=pdf")),
                SourceSpec::single(media("media:ext=md;text=prose")),
            ],
            TargetSpec::Exact(vec![txt()]),
        );
        let mut streamed: Vec<String> = Vec::new();
        let outcome = fab
            .plan_with_observer(&request, &registry, |c| streamed.push(c.notation.clone()))
            .expect("must plan");
        assert!(
            !streamed.is_empty(),
            "the observer must see candidates during planning"
        );
        let unique: HashSet<&String> = streamed.iter().collect();
        assert_eq!(
            unique.len(),
            streamed.len(),
            "no notation may be streamed twice"
        );
        for candidate in &outcome.candidates {
            assert!(
                streamed.contains(&candidate.notation),
                "every ranked candidate must have been streamed first: {}",
                candidate.label
            );
        }
    }

    // TEST1430 (dead ends in discovery): pdf + audio — discovery names the
    // audio dead end and still returns pdf's targets instead of blanking the
    // whole list (previously the audio source emptied the intersection).
    #[test]
    fn test1430_discovery_names_dead_ends_and_continues() {
        let (fab, _registry) = fabric();
        let discovered = fab
            .discover_convergent_targets(
                &[
                    SourceSpec::single(media("media:document;ext=pdf")),
                    SourceSpec::single(media("media:audio")),
                ],
                PlanRequest::DEFAULT_MAX_DEPTH,
            )
            .expect("discovery must succeed");
        assert_eq!(discovered.dead_end_sources, vec![media("media:audio")]);
        assert!(
            discovered
                .targets
                .iter()
                .any(|t| t.media_def.is_equivalent(&txt())),
            "the routable source's targets must still be discovered"
        );
    }

    // TEST1431 (sink dedup): two strategies assembling the SAME machine must
    // present ONE row — the duplicate is dropped at the source, and the
    // observer never sees it.
    #[test]
    fn test1431_candidate_sink_dedups_by_notation() {
        let make = |label: &str| PlanCandidate {
            notation:
                "[a cap:in=\"media:document;ext=pdf\";extract;out=\"media:enc=utf8;page\"][n0 -> a -> n1]"
                    .to_string(),
            profile: PlanProfile {
                source_media: vec![media("media:document;ext=pdf")],
                target_media: vec![txt()],
                apexes: Vec::new(),
                converged: false,
                diverged: false,
                outputs: vec![txt()],
                in_roles: false,
            },
            cost: PlanCost {
                cap_steps: 1,
                total_steps: 1,
                max_leg_depth: 0,
                near: (0, 0),
                reach: 1,
                place: 0,
            },
            label: label.to_string(),
            rank: 0,
        };
        let observed = std::cell::Cell::new(0usize);
        let mut observer = |_c: &PlanCandidate| observed.set(observed.get() + 1);
        let mut sink = CandidateSink::new(Some(&mut observer));
        sink.push(make("first"));
        sink.push(make("duplicate of first"));
        assert_eq!(
            sink.len(),
            1,
            "identical notations collapse to one candidate"
        );
        assert_eq!(observed.get(), 1, "the observer must not see the duplicate");
        assert_eq!(sink.candidates[0].label, "first", "the first emission wins");
    }

    /// The titles [`titled_fabric`] gives its media.
    const TITLES: &[(&str, &str)] = &[
        ("media:document;ext=pdf", "PDF Document"),
        ("media:ext=md;text=prose", "Markdown Prose"),
        ("media:enc=utf8;page", "Text Page"),
        ("media:enc=utf8;tidied", "Tidied Text"),
        ("media:enc=utf8;ext=txt;text=prose", "Prose Text File"),
        ("media:enc=utf8;ext=html", "HTML Page"),
        ("media:audio", "Audio"),
        ("media:video", "Video"),
    ];

    /// [`fabric`] with a page rendered to HTML, a second file type a PDF
    /// reaches, and a definition of each of its media titled as [`TITLES`]
    /// says.
    fn titled_fabric() -> (LiveCapFab, crate::cap::registry::FabricRegistry) {
        let (mut caps, mut bookends) = fabric_caps();
        caps.push(build_cap(
            "cap:in=\"media:enc=utf8;page\";render;out=\"media:enc=utf8;ext=html\"",
            "page2html",
            &["media:enc=utf8;page"],
            "media:enc=utf8;ext=html",
        ));
        bookends.insert(media("media:enc=utf8;ext=html"));
        let registry = registry_with(caps.clone());
        seed_titled_media(&registry, TITLES);
        let mut fab = LiveCapFab::new();
        fab.sync_from_caps(&caps, &bookends);
        (fab, registry)
    }

    // TEST8098: a plan's label names each media by the title its definition
    // gives it, never by its URN: one route, a fan-out to two targets, the
    // generalized, collected and independent plans of two sources, and the
    // note of a source no plan reaches.
    #[test]
    fn test8098_a_plan_label_names_each_media_by_its_title() {
        let (fab, registry) = titled_fabric();
        let labels = |sources: &[&str], targets: &[&str]| -> Vec<String> {
            let request = PlanRequest::auto(
                sources.iter().map(|s| SourceSpec::single(media(s))).collect(),
                TargetSpec::Exact(targets.iter().map(|t| media(t)).collect()),
            );
            let labels: Vec<String> = fab
                .plan(&request, &registry)
                .unwrap_or_else(|e| panic!("{sources:?} → {targets:?} must plan: {e}"))
                .candidates
                .into_iter()
                .map(|c| c.label)
                .collect();
            for label in &labels {
                assert!(!label.contains("media:"), "a label names no media by its URN: {label}");
            }
            labels
        };
        const PDF: &str = "media:document;ext=pdf";
        const MD: &str = "media:ext=md;text=prose";
        const TXT: &str = "media:enc=utf8;ext=txt;text=prose";
        const HTML: &str = "media:enc=utf8;ext=html";

        let single = labels(&[PDF], &[TXT]);
        assert!(!single.is_empty());
        for label in &single {
            assert_eq!(label, "PDF Document → Prose Text File");
        }

        let diverged = labels(&[PDF], &[TXT, HTML]);
        assert_eq!(diverged, vec!["PDF Document → Prose Text File + HTML Page".to_string()]);

        let converged = labels(&[PDF, MD], &[TXT]);
        for wanted in [
            "Combine via Text Page → Prose Text File",
            "Convert each → Prose Text File",
        ] {
            assert!(converged.iter().any(|l| l == wanted), "{wanted} is not among {converged:?}");
        }
        assert!(
            converged
                .iter()
                .any(|l| l == "Combine as PDF Document or Markdown Prose → Prose Text File"
                    || l == "Convert each (as PDF Document or Markdown Prose) → Prose Text File"),
            "the generalized plan names the join by the titles of the sources it joins: {converged:?}"
        );

        let dead_end = labels(&[PDF, MD, "media:audio"], &[TXT]);
        assert!(!dead_end.is_empty());
        for label in &dead_end {
            assert!(
                label.ends_with(" · no route for Audio (1 left untouched)"),
                "a dead end is named by its title: {label}"
            );
        }
    }

    // TEST8099: a media the registry gives no title is named in a label by its
    // URN with the registry's account of why, and the plan is still offered.
    #[test]
    fn test8099_a_label_names_an_untitled_media_by_its_urn_with_why() {
        let (fab, registry) = fabric();
        seed_titled_media(&registry, &[("media:document;ext=pdf", "PDF Document")]);
        let request = PlanRequest::auto(
            vec![SourceSpec::single(media("media:document;ext=pdf"))],
            TargetSpec::Exact(vec![txt()]),
        );
        let candidates = fab.plan(&request, &registry).expect("an untitled target is still planned").candidates;
        assert!(!candidates.is_empty());
        let why = registry
            .get_cached_media_title(&txt().to_string())
            .expect_err("the fixture holds no definition of the target");
        for candidate in &candidates {
            assert_eq!(
                candidate.label,
                format!("PDF Document → {} (no title: {why})", txt()),
            );
        }
    }

    // =========================================================================
    // Several sources ranked as each of them alone would be (decision 58),
    // optional args filled only as they are (59), discovery by fewer steps (60)
    // =========================================================================

    /// A fabric of `caps` whose bookends are `bookends`, and its registry.
    fn fabric_of(caps: Vec<crate::Cap>, bookends: &[&str]) -> (LiveCapFab, crate::cap::registry::FabricRegistry) {
        let registry = registry_with(caps.clone());
        let bookends: HashSet<MediaUrn> = bookends.iter().map(|b| media(b)).collect();
        let mut fab = LiveCapFab::new();
        fab.sync_from_caps(&caps, &bookends);
        (fab, registry)
    }

    const PNG: &str = "media:ext=png;image";
    const JPEG: &str = "media:ext=jpeg;image";
    const WEBP: &str = "media:ext=webp;image";
    const QUESTION: &str = "media:enc=utf8;ext=txt;text=prose";
    const CANVAS: &str = "media:ext=png;image;canvas";
    const LAYER: &str = "media:ext=png;image;layer";

    /// Images to WebP: each kind converts in one cap; a JPEG becomes a PNG; a
    /// PNG is embedded as text (`media:enc=utf8;embedding`); `describe` takes
    /// an image and a prompt it has a default for, and its description is
    /// rendered as WebP; `collage` lays a layer PNG on a canvas PNG, both
    /// required; a JPEG becomes a layer.
    fn webp_fabric() -> (LiveCapFab, crate::cap::registry::FabricRegistry) {
        let one = |urn: &str, title: &str, input: &str, output: &str| build_cap(urn, title, &[input], output);
        let mut describe = build_cap(
            "cap:in=\"media:ext=png;image\";describe;out=\"media:enc=utf8;description\"",
            "describe",
            &[PNG, "media:enc=utf8"],
            "media:enc=utf8;description",
        );
        describe.args[1].required = false;
        describe.args[1].default_value = Some(serde_json::json!("Describe this image in detail."));
        let collage = build_cap_with_slot_stdin_pairs(
            "cap:in=\"media:ext=png;image;canvas\";collage;out=\"media:ext=webp;image\"",
            "collage",
            &[(CANVAS, CANVAS), (LAYER, LAYER)],
            WEBP,
        );
        let caps = vec![
            one("cap:in=\"media:ext=png;image\";png2webp;out=\"media:ext=webp;image\"", "png2webp", PNG, WEBP),
            one("cap:in=\"media:ext=jpeg;image\";jpeg2webp;out=\"media:ext=webp;image\"", "jpeg2webp", JPEG, WEBP),
            one("cap:in=\"media:ext=jpeg;image\";jpeg2png;out=\"media:ext=png;image\"", "jpeg2png", JPEG, PNG),
            one("cap:in=\"media:ext=jpeg;image\";jpeg2layer;out=\"media:ext=png;image;layer\"", "jpeg2layer", JPEG, LAYER),
            one("cap:in=\"media:ext=png;image\";embed;out=\"media:enc=utf8;embedding\"", "embed", PNG, "media:enc=utf8;embedding"),
            one("cap:in=\"media:enc=utf8\";render;out=\"media:ext=webp;image\"", "render", "media:enc=utf8", WEBP),
            describe,
            collage,
        ];
        fabric_of(caps, &[PNG, CANVAS, LAYER, JPEG, WEBP, QUESTION])
    }

    fn merges(candidates: &[PlanCandidate]) -> Vec<&PlanCandidate> {
        candidates
            .iter()
            .filter(|c| c.profile.apexes.iter().any(|a| a.mechanism == ConvergenceMechanism::Merge))
            .collect()
    }

    // TEST1434: a source that reaches an optional arg's type only through
    // caps gives no merge on that arg: JPEGs are not made PNGs, embedded and
    // given to `describe` as its prompt to describe the PNGs beside them.
    #[test]
    fn test1434_a_source_fills_an_optional_arg_only_as_it_is() {
        let (fab, registry) = webp_fabric();
        let request = PlanRequest::auto(
            vec![SourceSpec::sequence(media(PNG)), SourceSpec::sequence(media(JPEG))],
            TargetSpec::Exact(vec![media(WEBP)]),
        );
        let candidates = fab.plan(&request, &registry).expect("images to webp plan").candidates;
        assert!(
            !candidates.iter().any(|c| c.notation.contains("describe")),
            "no source reaches describe's prompt as it is: {:?}",
            candidates.iter().map(|c| &c.notation).collect::<Vec<_>>()
        );
    }

    // TEST1435: a source already of an optional arg's type fills it: a
    // photo and a question in a text file, the question as describe's prompt.
    #[test]
    fn test1435_a_source_of_the_optional_args_type_fills_it() {
        let (fab, registry) = webp_fabric();
        let request = PlanRequest::auto(
            vec![SourceSpec::single(media(PNG)), SourceSpec::single(media(QUESTION))],
            TargetSpec::Exact(vec![media(WEBP)]),
        );
        let candidates = fab.plan(&request, &registry).expect("a photo and a question plan").candidates;
        assert!(
            merges(&candidates).iter().any(|c| c.notation.contains("describe")),
            "the question is describe's prompt as it is: {:?}",
            candidates.iter().map(|c| &c.notation).collect::<Vec<_>>()
        );
    }

    // TEST1436: a merge in which every source claims a required arg as it is
    // takes the sources in their roles, and is marked so; one that reaches an
    // arg through a leg, or fills an optional one, is not.
    #[test]
    fn test1436_a_merge_taking_the_sources_in_their_roles_is_marked() {
        let (fab, registry) = webp_fabric();
        let both_png = PlanRequest::auto(
            vec![SourceSpec::single(media(CANVAS)), SourceSpec::single(media(LAYER))],
            TargetSpec::Exact(vec![media(WEBP)]),
        );
        let candidates = fab.plan(&both_png, &registry).expect("a canvas and a layer plan").candidates;
        let collage: Vec<&PlanCandidate> =
            merges(&candidates).into_iter().filter(|c| c.notation.contains("collage")).collect();
        assert!(!collage.is_empty(), "a canvas and a layer are a collage's two inputs");
        assert!(collage.iter().all(|c| c.profile.in_roles), "each is one of its inputs as it is");

        let canvas_and_jpeg = PlanRequest::auto(
            vec![SourceSpec::single(media(CANVAS)), SourceSpec::single(media(JPEG))],
            TargetSpec::Exact(vec![media(WEBP)]),
        );
        let candidates = fab.plan(&canvas_and_jpeg, &registry).expect("a canvas and a JPEG plan").candidates;
        let led = merges(&candidates);
        assert!(!led.is_empty(), "the JPEG is made a layer for the collage");
        assert!(led.iter().all(|c| !c.profile.in_roles), "a source reached through a leg is no input as it is");

        let question = PlanRequest::auto(
            vec![SourceSpec::single(media(PNG)), SourceSpec::single(media(QUESTION))],
            TargetSpec::Exact(vec![media(WEBP)]),
        );
        let candidates = fab.plan(&question, &registry).expect("a photo and a question plan").candidates;
        assert!(merges(&candidates).iter().all(|c| !c.profile.in_roles), "a prompt is a setting, not a role");
    }

    const JSONL: &str = "media:enc=utf8;ext=json;fmt=json;list";
    const YAMLL: &str = "media:enc=utf8;ext=yaml;fmt=yaml;list";
    const CSV: &str = "media:enc=utf8;ext=csv;fmt=csv";

    /// Lists to CSV: each kind converts in one cap; YAML lists become JSON
    /// lists; a sequence of JSON lists merges into one.
    fn lists_fabric() -> (LiveCapFab, crate::cap::registry::FabricRegistry) {
        fabric_of(lists_caps(), &[JSONL, YAMLL, CSV])
    }

    fn lists_caps() -> Vec<crate::Cap> {
        let one = |urn: &str, title: &str, input: &str, output: &str| build_cap(urn, title, &[input], output);
        let mut merge = one(
            "cap:in=\"media:enc=utf8;ext=json;fmt=json;list\";merge-lists;out=\"media:enc=utf8;ext=json;fmt=json;list\"",
            "merge-lists",
            JSONL,
            JSONL,
        );
        merge.args[0].is_sequence = true;
        let caps = vec![
            one("cap:in=\"media:enc=utf8;ext=json;fmt=json;list\";json2csv;out=\"media:enc=utf8;ext=csv;fmt=csv\"", "json2csv", JSONL, CSV),
            one("cap:in=\"media:enc=utf8;ext=yaml;fmt=yaml;list\";yaml2csv;out=\"media:enc=utf8;ext=csv;fmt=csv\"", "yaml2csv", YAMLL, CSV),
            one("cap:in=\"media:enc=utf8;ext=yaml;fmt=yaml;list\";yaml2json;out=\"media:enc=utf8;ext=json;fmt=json;list\"", "yaml2json", YAMLL, JSONL),
            merge,
        ];
        caps
    }

    // TEST1437: two kinds whose folders each convert one file at a time, with
    // a plan that combines them available, list a plan that converts each
    // first: each source alone would.
    #[test]
    fn test1437_kinds_that_each_map_list_converting_each_first() {
        let (fab, registry) = lists_fabric();
        let request = PlanRequest::auto(
            vec![SourceSpec::sequence(media(JSONL)), SourceSpec::sequence(media(YAMLL))],
            TargetSpec::Exact(vec![media(CSV)]),
        );
        let candidates = fab.plan(&request, &registry).expect("lists to csv plan").candidates;
        assert!(candidates.iter().any(|c| c.profile.converged), "a combining plan is offered");
        assert!(
            !candidates[0].profile.converged,
            "converting each comes first, got {}",
            candidates[0].label
        );
    }

    /// Records to a JSON list: a sequence of JSON records gathers into one
    /// list, and a YAML record becomes a JSON record; nothing makes a list of
    /// one record.
    fn records_fabric() -> (LiveCapFab, crate::cap::registry::FabricRegistry) {
        fabric_of(records_caps(), &[JREC, YREC, JSONL])
    }

    const JREC: &str = "media:enc=utf8;ext=json;fmt=json;record";
    const YREC: &str = "media:enc=utf8;ext=yaml;fmt=yaml;record";

    fn records_caps() -> Vec<crate::Cap> {
        let jrec = "media:enc=utf8;ext=json;fmt=json;record";
        let yrec = "media:enc=utf8;ext=yaml;fmt=yaml;record";
        let mut gather = build_cap(
            "cap:in=\"media:enc=utf8;ext=json;fmt=json;record\";gather-records;out=\"media:enc=utf8;ext=json;fmt=json;list\"",
            "gather-records",
            &[jrec],
            JSONL,
        );
        gather.args[0].is_sequence = true;
        let caps = vec![
            build_cap(
                "cap:in=\"media:enc=utf8;ext=yaml;fmt=yaml;record\";yaml2json-record;out=\"media:enc=utf8;ext=json;fmt=json;record\"",
                "yaml2json-record",
                &[yrec],
                jrec,
            ),
            gather,
        ];
        caps
    }

    // TEST1438: two kinds whose folders each gather into one list list a
    // plan that combines them first: JSON records and YAML records are one
    // list of both.
    #[test]
    fn test1438_kinds_that_each_gather_list_combining_first() {
        let (fab, registry) = records_fabric();
        let request = PlanRequest::auto(
            vec![SourceSpec::single(media(JREC)), SourceSpec::single(media(YREC))],
            TargetSpec::Exact(vec![media(JSONL)]),
        );
        let candidates = fab.plan(&request, &registry).expect("records to a list plan").candidates;
        assert!(candidates.iter().any(|c| !c.profile.converged), "a list of each is offered");
        assert!(candidates[0].profile.converged, "one list of both comes first, got {}", candidates[0].label);
    }

    // TEST1439: kinds that read differently give the request no reading:
    // its plans are ordered, as near, by the fewest caps one source passes
    // through, then by caps in all.
    #[test]
    fn test1439_kinds_that_read_differently_are_ordered_by_reach() {
        let mut caps = lists_caps();
        caps.extend(records_caps());
        let (fab, registry) = fabric_of(caps, &[JSONL, YAMLL, CSV, JREC, YREC]);
        let request = PlanRequest::auto(
            vec![
                SourceSpec::sequence(media(YAMLL)),
                SourceSpec::sequence(media("media:enc=utf8;ext=json;fmt=json;record")),
            ],
            TargetSpec::Exact(vec![media(CSV)]),
        );
        let candidates = fab.plan(&request, &registry).expect("lists and records to csv plan").candidates;
        assert!(candidates.len() >= 2, "more than one plan is offered");
        for pair in candidates.windows(2) {
            let key = |c: &PlanCandidate| (c.cost.near, c.cost.reach, c.cost.cap_steps);
            assert!(key(&pair[0]) <= key(&pair[1]), "{} before {}", pair[0].label, pair[1].label);
        }
    }

    // TEST1444: a request its dead ends leave with one source lists that
    // source's routes in their order, as the source alone would: the route
    // ending exactly on what was asked comes before a shorter one ending on a
    // more specific type, though it takes more caps.
    #[test]
    fn test1444_a_request_left_one_source_keeps_its_route_order() {
        let pdf = "media:document;ext=pdf";
        let plain = "media:enc=utf8;ext=txt";
        let prose = "media:enc=utf8;ext=txt;text=prose";
        let (fab, registry) = fabric_of(
            vec![
                build_cap("cap:in=\"media:document;ext=pdf\";pdf2prose;out=\"media:enc=utf8;ext=txt;text=prose\"", "pdf2prose", &[pdf], prose),
                build_cap("cap:in=\"media:document;ext=pdf\";pdf2mid;out=\"media:enc=utf8;mid\"", "pdf2mid", &[pdf], "media:enc=utf8;mid"),
                build_cap("cap:in=\"media:enc=utf8;mid\";mid2txt;out=\"media:enc=utf8;ext=txt\"", "mid2txt", &["media:enc=utf8;mid"], plain),
            ],
            &[pdf, plain, prose, "media:audio"],
        );
        let request = PlanRequest::auto(
            vec![SourceSpec::single(media(pdf)), SourceSpec::single(media("media:audio"))],
            TargetSpec::Exact(vec![media(plain)]),
        );
        let outcome = fab.plan(&request, &registry).expect("pdf plans to txt");
        assert_eq!(outcome.dead_end_sources, vec![media("media:audio")]);
        let alone = fab
            .plan(&PlanRequest::auto(vec![SourceSpec::single(media(pdf))], TargetSpec::Exact(vec![media(plain)])), &registry)
            .expect("pdf alone plans to txt")
            .candidates;
        assert!(alone.len() >= 2 && alone[0].notation.contains("mid2txt"), "the nearer route comes first: {:?}", alone.iter().map(|c| &c.notation).collect::<Vec<_>>());
        let left: Vec<&str> = outcome.candidates.iter().map(|c| c.notation.as_str()).collect();
        let own: Vec<&str> = alone.iter().map(|c| c.notation.as_str()).collect();
        assert_eq!(left, own, "the routes of the one source left, in their order");
    }

    // TEST1445: a merge that takes the sources in their roles reads the
    // request as combining them, and comes first, though each source alone
    // converts one file at a time.
    #[test]
    fn test1445_a_merge_in_roles_comes_first() {
        let (fab, registry) = webp_fabric();
        let request = PlanRequest::auto(
            vec![SourceSpec::single(media(CANVAS)), SourceSpec::single(media(LAYER))],
            TargetSpec::Exact(vec![media(WEBP)]),
        );
        let candidates = fab.plan(&request, &registry).expect("a canvas and a layer plan").candidates;
        assert!(candidates.iter().any(|c| !c.profile.converged), "converting each is offered");
        assert!(
            candidates[0].profile.converged && candidates[0].profile.in_roles,
            "the collage of the two comes first, got {}",
            candidates[0].label
        );
    }

    // TEST1465: with room for one plan, PNGs and JPEGs to WebP keep the plan
    // that converts each: ranked first, it survives the cut.
    #[test]
    fn test1465_the_cut_keeps_converting_each() {
        let (fab, registry) = webp_fabric();
        let mut request = PlanRequest::auto(
            vec![SourceSpec::sequence(media(PNG)), SourceSpec::sequence(media(JPEG))],
            TargetSpec::Exact(vec![media(WEBP)]),
        );
        request.max_candidates = 1;
        let candidates = fab.plan(&request, &registry).expect("images to webp plan").candidates;
        assert_eq!(candidates.len(), 1);
        assert!(!candidates[0].profile.converged, "got {}", candidates[0].label);
        assert!(
            candidates[0].notation.contains("png2webp") && candidates[0].notation.contains("jpeg2webp"),
            "{}",
            candidates[0].notation
        );
    }

    // TEST1466: what several sources can become is listed in fewer steps
    // first: a target each record becomes in one step comes before the list
    // they gather into, though that one is convergent.
    #[test]
    fn test1466_discovery_lists_fewer_steps_first() {
        let mut caps = records_caps();
        caps.push(build_cap(
            "cap:in=\"media:enc=utf8;ext=yaml;fmt=yaml;record\";yaml2csv-row;out=\"media:enc=utf8;ext=csv;fmt=csv\"",
            "yaml2csv-row",
            &[YREC],
            CSV,
        ));
        caps.push(build_cap(
            "cap:in=\"media:enc=utf8;ext=json;fmt=json;record\";json2csv-row;out=\"media:enc=utf8;ext=csv;fmt=csv\"",
            "json2csv-row",
            &[JREC],
            CSV,
        ));
        let (fab, _registry) = fabric_of(caps, &[JREC, YREC, JSONL, CSV]);
        let targets = fab
            .discover_convergent_targets(&[SourceSpec::single(media(JREC)), SourceSpec::single(media(YREC))], PlanRequest::DEFAULT_MAX_DEPTH)
            .expect("records discover")
            .targets;
        let steps: Vec<i32> = targets.iter().map(|t| t.min_total_steps).collect();
        assert!(steps.windows(2).all(|w| w[0] <= w[1]), "fewer steps first: {steps:?}");
        let csv = targets.iter().position(|t| t.media_def.is_equivalent(&media(CSV))).expect("csv is reached");
        let list = targets.iter().position(|t| t.media_def.is_equivalent(&media(JSONL))).expect("a list is reached");
        assert!(targets[list].convergent, "the list combines both: {targets:?}");
        assert!(csv < list, "the one-step per-record target first: {targets:?}");
    }

    // TEST1467: targets as near in steps are listed in CapDAG's structural
    // order of media URNs, never by their text.
    #[test]
    fn test1467_discovery_breaks_ties_by_the_structural_order_of_types() {
        // The text puts `file-path` first ('-' before ';'); the structure
        // puts `file;sample` first: its key `file` is the beginning of
        // `file-path`.
        let one = |urn: &str, title: &str, output: &str| build_cap(urn, title, &[PNG], output);
        let a = "media:ext=img;file;sample";
        let b = "media:ext=img;file-path";
        let (fab, _registry) = fabric_of(
            vec![
                one("cap:in=\"media:ext=png;image\";to-sample;out=\"media:ext=img;file;sample\"", "to-sample", a),
                one("cap:in=\"media:ext=png;image\";to-path;out=\"media:ext=img;file-path\"", "to-path", b),
            ],
            &[PNG, a, b],
        );
        let targets = fab
            .discover_convergent_targets(&[SourceSpec::sequence(media(PNG))], PlanRequest::DEFAULT_MAX_DEPTH)
            .expect("pngs discover")
            .targets;
        let found: Vec<MediaUrn> = targets.iter().map(|t| t.media_def.clone()).collect();
        let mut structural = found.clone();
        structural.sort();
        assert_eq!(found, structural, "ties in steps keep the structural order of types");
        let mut textual = found.clone();
        textual.sort_by_key(|m| m.to_string());
        assert_ne!(structural, textual, "the fixture's text order differs from its structural order");
    }
}

