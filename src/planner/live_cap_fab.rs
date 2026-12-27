//! LiveCapFab — Precomputed capability graph for path finding
//!
//! This module provides a live, incrementally-updated graph of capabilities
//! for efficient path finding and reachability queries. Unlike MachinePlanBuilder
//! which rebuilds the graph for each query, LiveCapFab maintains a persistent
//! graph structure that is updated when capabilities change.
//!
//! ## Design Principles
//!
//! 1. **Typed URNs**: Store MediaUrn and CapUrn directly, not strings.
//!    This avoids reparsing and provides order-theoretic methods.
//!
//! 2. **A target is a search**: a target is read open, so a route reaches it
//!    when what the route gives, read complete, is inside it (`satisfies()`):
//!    `media:enc=utf8;ext=json;fmt=json` is reached by every route giving a JSON
//!    file, a record or a list among them, and a route whose node may also be
//!    something outside the target (`…;fmt=json;?list;?record` for a JSON record
//!    file) does not reach it. Reachable targets are bookends: a node that may
//!    have several shapes ends on the bookends its shapes are, read complete
//!    (`MediaUrn::ends_on`), and offers each of them.
//!
//! 3. **Satisfaction for traversal**: a node, read complete, satisfies the next cap's
//!    input (`satisfies()`): a node is what a step gave or a file's detected type,
//!    and what it does not mention, it does not have.
//!
//! 4. **Deterministic ordering**: the routes to a target are in the proved
//!    model's order (`in_route_order`): nearest to the target first, as
//!    dispatch ranks caps, then by cap step count (fewest first; ForEach and
//!    Collect do not count), then the sum of their steps' specificity (highest
//!    first), then their steps compared structurally in turn
//!    (`compare_paths`).
//!
//! 5. **Cardinality is not topology**: whether a value is a sequence is the
//!    `is_sequence` flag of the output that made it, never a tag of its URN.
//!    ForEach (a sequence into a cap that takes one value) and Collect (items
//!    back into a sequence) are synthesized during traversal from those flags,
//!    not stored as graph edges.
//!
//! 6. **The exact-path search steps only toward the target**: before it runs,
//!    the states the target is reachable from, and how far each is from it, are
//!    computed once; the search steps into a state only when the target is
//!    within the steps it has left, so its node budget is spent on routes that
//!    can end at the target.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use crate::cap::registry::FabricRegistry;
use crate::fabric::registry::FabricRegistryError;
use crate::formal::exec::RouteStep;
use crate::formal::StepUse;
use crate::planner::plan_space::PlanError;

use crate::urn::cap_urn::CapUrn;
use crate::urn::media_urn::MediaUrn;
use crate::Cap;

// =============================================================================
// DATA STRUCTURES
// =============================================================================

/// A state of the path search: the media reached, whether it is a sequence,
/// and whether the step that reached it was a ForEach (whose scalar cap must
/// come next).
pub(crate) type SearchState = (MediaUrn, bool, bool);

/// Where a searched route ends. A route that ends the plan arrives at its
/// target ([`LiveCapFab::arrives`]): inside it, ending on bookends or on a
/// live output; or it saves a value of a target no file type is inside
/// ([`LiveCapFab::answer`]). A leg ends inside the plan, where the plan goes on (at a
/// convergence apex, or at the argument of a merge cap): it ends where what it
/// gives is inside the node it is searched to ([`LiveCapFab::reaches`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RouteEnd {
    /// The route ends the plan.
    Plan,
    /// The route is a leg that ends inside the plan.
    Leg,
}

/// What a search is asked: a target, how a route to it ends, and whether some
/// file type is inside the target, asked of the proved model once for a search
/// (`targetHoldsFile`). A target no file type is inside, such as a transcript,
/// is also answered by the value a route's last cap saves.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Asked<'a> {
    target: &'a MediaUrn,
    end: RouteEnd,
    holds_file: bool,
}

/// Type of edge in the capability graph.
///
/// Cap edges are stored in the graph. Cardinality transitions (ForEach, Collect)
/// are synthesized dynamically by `get_outgoing_edges()` — they are universal
/// operations derived from `is_sequence`, not graph contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveMachinePlanEdgeType {
    /// A real capability that transforms media
    Cap {
        cap_urn: CapUrn,
        cap_title: String,
        specificity: usize,
        /// Whether the cap's main input expects a sequence of items
        input_is_sequence: bool,
        /// Whether the output this edge reaches produces a sequence of items
        output_is_sequence: bool,
        /// The output this edge reaches, when it is not the cap's main one:
        /// that output's media URN, its identity in the definition. `None`:
        /// the main output, whose runtime type follows the cap URN's effect.
        output_urn: Option<MediaUrn>,
    },
    /// Fan-out: iterate over a sequence's items (sequence → item)
    /// Synthesized for a sequence going into a cap that takes one value.
    ForEach,
    /// Collect: items → a sequence
    /// The one item-to-sequence transition. Works in two contexts: standalone
    /// (one value as a sequence of one) or after ForEach (gather iteration
    /// results).
    Collect,
}

/// Event emitted during streaming path finding.
#[derive(Debug, Clone)]
pub enum PathFindingEvent {
    /// A depth level of IDDFS has completed
    DepthComplete {
        depth: usize,
        max_depth: usize,
        nodes_explored: u64,
        paths_found: usize,
    },
    /// A new path was discovered
    PathFound(Strand),
    /// Search is complete
    Complete {
        total_paths: usize,
        total_nodes_explored: u64,
    },
}

/// An edge in the live capability graph.
///
/// Stored edges represent capabilities that transform one media type to another.
/// Cardinality transitions (ForEach/Collect) are synthesized dynamically
/// and use the same struct for uniformity in path traversal.
///
/// URNs are stored as typed values, not strings, for order-theoretic operations.
///
/// Cardinality (single vs sequence) is NOT stored on edges. It is a property
/// of the data flow tracked by `is_sequence` on the wire protocol, determined
/// by context (how many input files), not by URN tags.
#[derive(Debug, Clone)]
pub struct LiveMachinePlanEdge {
    /// Input media type (what this edge consumes)
    pub from_spec: MediaUrn,
    /// Output media type (what this edge produces)
    pub to_spec: MediaUrn,
    /// Type of edge (cap or cardinality transition)
    pub edge_type: LiveMachinePlanEdgeType,
}

/// Precomputed graph of capabilities for path finding.
///
/// The graph stores only Cap edges. Cardinality transitions (ForEach, Collect)
/// are universal shape transitions synthesized dynamically by
/// `get_outgoing_edges()` during traversal based on the `is_sequence` state.
///
/// This graph is designed to be:
/// - Updated incrementally when caps change
/// - Queried efficiently for reachability and path finding
/// - Deterministic in its results
///
/// The graph's indexes are keyed on `MediaUrn` / `CapUrn`
/// directly via their derived `Hash`/`Eq` impls (which route
/// to `TaggedUrn`'s structural `(prefix, tags-BTreeMap)`
/// identity). No index key is ever a flat URN string.
#[derive(Debug)]
pub struct LiveCapFab {
    /// Cap edges only — cardinality transitions are synthesized during traversal
    edges: Vec<LiveMachinePlanEdge>,
    /// Index: from_spec → edge indices.
    outgoing: HashMap<MediaUrn, Vec<usize>>,
    /// Index: to_spec → edge indices.
    incoming: HashMap<MediaUrn, Vec<usize>>,
    /// All unique media URN nodes reachable in the graph.
    nodes: HashSet<MediaUrn>,
    /// Cap URN → edge indices for removal.
    cap_to_edges: HashMap<CapUrn, Vec<usize>>,
    /// The nodes that end on bookends (sources or targets of a transmute),
    /// each with the bookends it ends on: one for each shape the node may
    /// have, the published file type that shape is read complete
    /// (`MediaUrn::ends_on`). A node of one shape that is a file type ends
    /// on that file type; a node any of whose shapes is no file type ends
    /// on none and is not listed.
    ///
    /// Computed at sync time from the bookends the graph is given
    /// (`sync_from_caps`) or reads from its registry (`sync_from_cap_urns`,
    /// `from_fabric`). The graph is rebuilt on every cap-set change, so a
    /// media definition that comes to list extensions is a bookend after
    /// the next sync, and one whose extensions are removed stops being one.
    bookend_nodes: HashMap<MediaUrn, Vec<MediaUrn>>,
    /// The bookends this graph knows, in structural order: every media
    /// definition it was given, or read from the registry, that lists a file
    /// extension. A plan's source is held to them
    /// ([`admits_source`](Self::admits_source)), whether or not it is a node.
    /// The registry's account of why they could not be had, when they could
    /// not.
    bookends: Result<Vec<MediaUrn>, String>,
    /// The content each live feed of the fabric delivers (a live media
    /// definition's `metadata.content`), in structural order: a plan may
    /// begin on one as a sequence ([`admits_source`](Self::admits_source)).
    /// The registry's account of why they could not be had, when they
    /// could not.
    live_contents: Result<Vec<MediaUrn>, String>,
    /// Each live output of the fabric, its reference and the content it takes
    /// (a live output definition's `metadata.content`), in reference order: a
    /// route whose node is wholly inside one output's content, arriving as a
    /// sequence, ends there (decision 24, 36).
    live_outputs: Vec<(MediaUrn, MediaUrn)>,
    /// Which types a step may give ([`StepTypes`]): every type, as the
    /// model plans, or only the types a host can name.
    step_types: StepTypes,
}

/// Which types a step of the graph may give.
///
/// The model plans over types: a node is whatever a step gives, named by a
/// definition or not, and an `effect=patch` cap gives a type no cap
/// declares (JSON filing content, re-serialized as YAML, is
/// `media:enc=utf8;!ext;filing-content;fmt=yaml;record`). A host that shows
/// every node of a route by its definition's title cannot show a route
/// through a type the fabric publishes no definition for, so it restricts
/// its graph to the types it can name, as it restricts it to the caps its
/// cartridges advertise.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepTypes {
    /// A step may give any type: the whole model's graph.
    Every,
    /// A step may give only a type every shape of whose reference base is
    /// one of these published definitions
    /// ([`MediaUrn::reference_base`], [`MediaUrn::splits`]).
    Named(HashSet<MediaUrn>),
}

/// The targets a source reaches, and what a graph restricted to the types
/// it can name ([`StepTypes::Named`]) left out.
#[derive(Debug, Clone)]
pub struct ReachableTargets {
    /// The targets, nearest first, then by display name.
    pub targets: Vec<ReachableTargetInfo>,
    /// Each target that only routes through a type the graph cannot name
    /// reach, in structural order: reachable over every type, and not over
    /// the types it can name. Empty for an unrestricted graph.
    pub excluded: Vec<MediaUrn>,
    /// Each type a step would have given and the graph cannot name, in
    /// structural order: why the excluded targets are excluded.
    pub unnamed: Vec<MediaUrn>,
}

/// Information about a reachable target from a source media type: a node a
/// route reaches, one target however many file types it may be.
#[derive(Debug, Clone)]
pub struct ReachableTargetInfo {
    /// The target: the media its routes give
    pub media_def: MediaUrn,
    /// The bookends (file types) the target ends on, in structural order:
    /// one, or one for each shape it may have; empty for a target that ends
    /// on a live output alone
    pub bookends: Vec<MediaUrn>,
    /// The live output the target feeds, by its reference: a route reaching
    /// the target as a sequence ends on that output's content
    pub output: Option<MediaUrn>,
    /// Human-readable display name (from media registry)
    pub display_name: String,
    /// Minimum number of steps to reach this target
    pub min_path_length: i32,
    /// Number of distinct paths to this target
    pub path_count: i32,
}

/// One reachable target plus the CARDINALITY STATES it was reached in.
/// `reached_scalar`: some route arrives with one value (the source was one
/// value and no step ran per item, or a sequence-taking cap folded the
/// items). `reached_sequence`: some route arrives with a sequence (a cap gave
/// one, or a step ran per item after a ForEach and nothing folded it). A
/// target may be reachable both ways.
#[derive(Debug, Clone)]
pub(crate) struct ReachableTargetCardinality {
    pub(crate) info: ReachableTargetInfo,
    pub(crate) reached_scalar: bool,
    pub(crate) reached_sequence: bool,
}

/// Whether a route arrives with a sequence after a cap step, given whether
/// it did before: a route over one value arrives as the cap's output does;
/// a sequence-taking cap folds what came before, so it arrives as the cap's
/// output does; a cap that takes one value inside a ForEach runs per item,
/// so the route still arrives with a sequence (docs 09 §Iteration).
pub(crate) fn arrives_as_sequence_after_cap(
    before: bool,
    input_is_sequence: bool,
    output_is_sequence: bool,
) -> bool {
    if !before || input_is_sequence {
        output_is_sequence
    } else {
        true
    }
}

impl LiveMachinePlanEdge {
    /// The edge as the model reads a step of a route; `None` for a Collect,
    /// which the model does not hold and no search synthesizes.
    fn route_step(&self) -> Option<RouteStep> {
        match &self.edge_type {
            LiveMachinePlanEdgeType::Cap { cap_urn, input_is_sequence, output_is_sequence, .. } => Some(RouteStep::Cap {
                c: cap_urn.formal().clone(),
                gives: self.to_spec.formal().clone(),
                takes_many: *input_is_sequence,
                gives_many: *output_is_sequence,
            }),
            LiveMachinePlanEdgeType::ForEach => Some(RouteStep::ForEach),
            LiveMachinePlanEdgeType::Collect => None,
        }
    }

    /// The cap this edge runs, when the edge gives the cap's main output.
    fn main_cap(&self) -> Option<&CapUrn> {
        match &self.edge_type {
            LiveMachinePlanEdgeType::Cap { cap_urn, output_urn: None, .. } => Some(cap_urn),
            _ => None,
        }
    }

    /// Get the title for this edge (for display purposes)
    pub fn title(&self) -> String {
        match &self.edge_type {
            LiveMachinePlanEdgeType::Cap { cap_title, .. } => cap_title.clone(),
            LiveMachinePlanEdgeType::ForEach => "ForEach (iterate over list)".to_string(),
            LiveMachinePlanEdgeType::Collect => "Collect (scalar to list)".to_string(),
        }
    }

    /// Get the specificity of this edge (for ordering purposes)
    pub fn specificity(&self) -> usize {
        match &self.edge_type {
            LiveMachinePlanEdgeType::Cap { specificity, .. } => *specificity,
            // Cardinality transitions have no specificity preference
            LiveMachinePlanEdgeType::ForEach | LiveMachinePlanEdgeType::Collect => 0,
        }
    }

    /// Check if this is a cap edge (not a cardinality transition)
    pub fn is_cap(&self) -> bool {
        matches!(self.edge_type, LiveMachinePlanEdgeType::Cap { .. })
    }

    /// Get the cap URN if this is a cap edge
    pub fn cap_urn(&self) -> Option<&CapUrn> {
        match &self.edge_type {
            LiveMachinePlanEdgeType::Cap { cap_urn, .. } => Some(cap_urn),
            _ => None,
        }
    }
}

/// The stable identity of one step of a resolved strand — the ONLY address by
/// which a step, or an argument value destined for it, is ever named.
///
/// This is a newtype rather than a bare `String` so that an unidentified step is
/// not a state the program can be in. There is exactly one way to make a token
/// ([`StepToken::mint`]) and exactly one way to recover one that was already
/// minted ([`StepToken::parse`], which refuses an empty id). `Deserialize` goes
/// through `parse`, so a persisted strand carrying `""` fails to load rather
/// than loading into a strand whose steps cannot be addressed.
///
/// Nothing derives a token. Not from a position — a strand is a DAG, and
/// parallel branches merging downstream have no ordinal, so two identical caps
/// on separate branches differ only by token. Not from notation — a plan holds
/// strictly more than the notation it was planned from, and reducing one back
/// to the other discards exactly the identities this type exists to carry. A
/// token comes from the plan that minted it or it does not exist.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize)]
#[serde(transparent)]
pub struct StepToken(String);

impl StepToken {
    /// Mint a fresh identity. This is how every step in production is born.
    pub fn mint() -> Self {
        Self(uuid::Uuid::new_v4().to_string())
    }

    /// Recover an already-minted token — from deserialization, from a protocol
    /// message, from a persisted run. An empty id is not a token: it names no
    /// step, so a value bound to it could never be delivered.
    pub fn parse(raw: impl Into<String>) -> Result<Self, StepTokenError> {
        let raw = raw.into();
        if raw.is_empty() {
            return Err(StepTokenError::Empty);
        }
        Ok(Self(raw))
    }

    /// The token's text, for protocol encoding and diagnostics.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::str::FromStr for StepToken {
    type Err = StepTokenError;
    /// The same single recovery path as [`StepToken::parse`], so `"…".parse()`
    /// and an explicit `parse` call cannot disagree about what a token is.
    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Self::parse(raw)
    }
}

impl std::fmt::Display for StepToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::ops::Deref for StepToken {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for StepToken {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl std::borrow::Borrow<str> for StepToken {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl PartialEq<str> for StepToken {
    fn eq(&self, other: &str) -> bool {
        self.0 == other
    }
}

impl PartialEq<StepToken> for str {
    fn eq(&self, other: &StepToken) -> bool {
        self == other.0
    }
}

impl PartialEq<&str> for StepToken {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

/// The only way a [`StepToken`] can fail to exist.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StepTokenError {
    #[error(
        "a strand step token_id is empty; a step without a token came from no plan \
         and cannot be addressed"
    )]
    Empty,
}

impl<'de> serde::Deserialize<'de> for StepToken {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        StepToken::parse(raw).map_err(serde::de::Error::custom)
    }
}

/// The producer of one of a cap step's inputs.
///
/// A `Strand` is a DAG of steps: an input is fed either by the strand's own input
/// (an input anchor) or by another cap step's output. There are no positional
/// assumptions — every input names its producer explicitly, so fan-out (one producer
/// feeding several caps' main inputs) and convergence (one cap fed by several
/// producers) are both expressible.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ArgSourceRef {
    /// Fed by the strand's input anchor — the strand's own input flows into this arg.
    StrandInput,
    /// Fed by another cap step's output, identified by that step's stable token.
    Step { token_id: StepToken },
}

/// One input to a cap step: the cap argument it feeds (by the argument's slot media
/// URN) and the producer of that input.
///
/// A cap step lists ALL of its data-flow inputs — the primary (stdin/main) input and
/// every convergence input — with no positional ordering assumptions. The PRIMARY
/// input is the one whose `arg_urn` is the cap's stdin argument URN; it threads the
/// step's `from_spec` runtime media. Arg URNs into one cap are all distinct (RULE1: a
/// cap's args have unique media URNs), so `arg_urn` alone identifies the slot.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CapInput {
    /// The cap argument's slot media URN this input feeds.
    pub arg_urn: MediaUrn,
    /// The producer of this input.
    pub source: ArgSourceRef,
}

/// Type of step in a capability chain path.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum StrandStepType {
    /// A real capability step
    Cap {
        cap_urn: CapUrn,
        title: String,
        specificity: usize,
        /// Whether the cap's main input expects a sequence
        input_is_sequence: bool,
        /// Whether the output this step takes produces a sequence
        output_is_sequence: bool,
        /// The output this step takes, when it is not the cap's main one: that
        /// output's media URN, its identity in the definition (never its name,
        /// which is a label). `None`: the main output.
        output_urn: Option<MediaUrn>,
        /// ALL of this cap's data-flow inputs — the primary (stdin) input plus any
        /// convergence inputs — each naming its producer explicitly. The primary is
        /// the input whose `arg_urn` is the cap's stdin argument URN.
        inputs: Vec<CapInput>,
    },
    /// Fan-out: iterate over sequence items (is_sequence flips true → false).
    /// The media URN does not change — ForEach is a shape transition, not a type transition.
    ForEach {
        /// The media type being iterated over
        media_def: MediaUrn,
    },
    /// Collect: gather items into a sequence (is_sequence flips false → true).
    /// The media URN does not change — Collect is a shape transition, not a type transition.
    Collect {
        /// The media type being collected
        media_def: MediaUrn,
    },
}

/// Information about a single step in a capability chain path.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct StrandStep {
    /// Stable per-step identity, minted once when the step is created (the very
    /// source of a resolved strand). It is the single key that ties this element
    /// of the realized graph to every live update the run emits for it — so a
    /// repeated cap URN in one strand is never ambiguous. Alias-free and
    /// notation-independent (aliases are display-only); it travels verbatim
    /// through serialization, the run's persisted `resolved_strand`, the render
    /// payload, and every progress message.
    pub token_id: StepToken,
    /// Type of step (cap or cardinality transition)
    pub step_type: StrandStepType,
    /// Input media type for this step
    pub from_spec: MediaUrn,
    /// Output media type for this step
    pub to_spec: MediaUrn,
}

impl StrandStep {
    /// The step as the model reads a step of a route; `None` for a Collect,
    /// which the model does not hold.
    fn route_step(&self) -> Option<RouteStep> {
        match &self.step_type {
            StrandStepType::Cap { cap_urn, input_is_sequence, output_is_sequence, .. } => Some(RouteStep::Cap {
                c: cap_urn.formal().clone(),
                gives: self.to_spec.formal().clone(),
                takes_many: *input_is_sequence,
                gives_many: *output_is_sequence,
            }),
            StrandStepType::ForEach { .. } => Some(RouteStep::ForEach),
            StrandStepType::Collect { .. } => None,
        }
    }

    /// The cap this step runs and what it takes, when the step gives the cap's
    /// main output.
    fn main_cap(&self) -> Option<(&CapUrn, &MediaUrn)> {
        match &self.step_type {
            StrandStepType::Cap { cap_urn, output_urn: None, .. } => Some((cap_urn, &self.from_spec)),
            _ => None,
        }
    }

    /// Create a step, minting its stable `token_id`. This is the ONLY way a step
    /// is born in production, so every step in a resolved strand carries an id
    /// from creation; deserialization preserves the stored id verbatim.
    pub fn new(step_type: StrandStepType, from_spec: MediaUrn, to_spec: MediaUrn) -> Self {
        Self {
            token_id: StepToken::mint(),
            step_type,
            from_spec,
            to_spec,
        }
    }

    /// The step's stable identity (see `token_id`).
    pub fn token_id(&self) -> &StepToken {
        &self.token_id
    }

    /// Get the title for this step (for display purposes)
    pub fn title(&self) -> String {
        match &self.step_type {
            StrandStepType::Cap { title, .. } => title.clone(),
            StrandStepType::ForEach { .. } => "ForEach".to_string(),
            StrandStepType::Collect { .. } => "Collect".to_string(),
        }
    }

    /// Get the specificity of this step (for ordering purposes)
    pub fn specificity(&self) -> usize {
        match &self.step_type {
            StrandStepType::Cap { specificity, .. } => *specificity,
            _ => 0,
        }
    }

    /// Get the cap URN if this is a cap step
    pub fn cap_urn(&self) -> Option<&CapUrn> {
        match &self.step_type {
            StrandStepType::Cap { cap_urn, .. } => Some(cap_urn),
            _ => None,
        }
    }

    /// Check if this is a cap step
    pub fn is_cap(&self) -> bool {
        matches!(self.step_type, StrandStepType::Cap { .. })
    }
}

/// Information about a complete capability chain path.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Strand {
    /// Steps in the path, in order
    pub steps: Vec<StrandStep>,
    /// Source media URN
    pub source_media_urn: MediaUrn,
    /// What the path gives: the media its last node holds. A path found for a
    /// target gives something inside it, not always the target itself.
    pub target_media_urn: MediaUrn,
    /// Total number of steps (including cardinality transitions)
    pub total_steps: i32,
    /// Number of cap steps only (excluding ForEach/Collect)
    /// This is used for sorting - cardinality transitions don't count as "steps" for user display
    pub cap_step_count: i32,
    /// Human-readable description
    pub description: String,
}

impl Strand {
    /// The strand's steps as the model reads them.
    fn route_steps(&self) -> lungo::List<RouteStep> {
        self.steps.iter().filter_map(StrandStep::route_step).collect()
    }

    /// How many caps this route is counted by where routes and plans are
    /// ordered (the model's `route_work`), its source one value or a sequence:
    /// all of them, but for the joins of a route that gives one result for the
    /// whole of each value given.
    pub(crate) fn work(&self, is_sequence: bool) -> usize {
        crate::formal::exec::route_work(is_sequence, self.route_steps())
            .to_u64()
            .expect("a route's cap count fits in u64") as usize
    }

    /// Convert this resolved strand into a single-strand
    /// `Machine`. Each `Cap` step becomes one resolved
    /// `MachineEdge`; `ForEach` sets `is_loop` on the next cap;
    /// `Collect` is elided.
    ///
    /// Resolution requires the cap registry to look up each
    /// cap's argument list (used by the Hungarian source-to-
    /// arg matching algorithm).
    ///
    /// Fails if the strand contains no capability steps, if
    /// any cap is not in the registry, if a source cannot be
    /// matched to a cap arg, if the matching is ambiguous, or
    /// if the resolved data-flow graph contains a cycle.
    pub fn knit(
        &self,
        registry: &crate::cap::registry::FabricRegistry,
    ) -> Result<crate::machine::Machine, crate::machine::MachineAbstractionError> {
        crate::machine::Machine::from_strand(self, registry)
    }

    /// Serialize this resolved strand to canonical one-line machine notation.
    /// This is the primary identifier used for accessibility and persistence —
    /// it is alias-INDEPENDENT (caps render as canonical URNs). Aliases are a
    /// display-only concern applied at the UI layer via
    /// `FabricRegistry::display_alias_for_urn`; storage and identity never carry
    /// them, so a later alias rename/removal can never change a stored machine.
    ///
    /// Same failure modes as `knit`, since this method first
    /// builds the `Machine` and then serializes it.
    pub fn to_machine_notation(
        &self,
        registry: &crate::cap::registry::FabricRegistry,
    ) -> Result<String, crate::machine::MachineAbstractionError> {
        self.knit(registry)?.to_machine_notation()
    }
}

// =============================================================================
// IMPLEMENTATION
// =============================================================================


/// What a rebuild of the graph made of the caps it was given.
///
/// The counts were kept in three locals and thrown away, so nothing could say,
/// afterwards, whether a search that found one path had walked a graph of
/// eighty caps or of three.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncOutcome {
    /// How many cap URNs the cartridges advertised.
    pub advertised: usize,
    /// How many of them are edges of the graph now.
    pub in_the_graph: usize,
    /// How many were identity caps, which are no edge.
    pub identity: usize,
    /// How many were left out: unparseable, or with no definition cached yet.
    pub dropped: usize,
    /// The registry's account of why the fabric's file types could not be
    /// had, when they could not: the graph then refuses every source with it
    /// ([`LiveCapFab::set_bookends_unavailable`]).
    pub file_types_unavailable: Option<String>,
}

impl LiveCapFab {
    /// Create a new empty capability graph.
    pub fn new() -> Self {
        Self {
            edges: Vec::new(),
            outgoing: HashMap::new(),
            incoming: HashMap::new(),
            nodes: HashSet::new(),
            cap_to_edges: HashMap::new(),
            bookend_nodes: HashMap::new(),
            bookends: Ok(Vec::new()),
            live_contents: Ok(Vec::new()),
            live_outputs: Vec::new(),
            step_types: StepTypes::Every,
        }
    }

    /// Clear the graph completely.
    pub fn clear(&mut self) {
        self.edges.clear();
        self.outgoing.clear();
        self.incoming.clear();
        self.nodes.clear();
        self.cap_to_edges.clear();
        self.bookend_nodes.clear();
        self.bookends = Ok(Vec::new());
        self.live_contents = Ok(Vec::new());
        self.live_outputs.clear();
        self.step_types = StepTypes::Every;
    }

    /// Restrict the graph to the types `published` names: a step that would
    /// give a type any shape of which is no published definition is not
    /// taken ([`StepTypes::Named`]). `published` is every media definition
    /// the host can title, such as its registry's manifest
    /// ([`FabricRegistry::manifest_media_urns`]).
    pub fn restrict_to_named(&mut self, published: impl IntoIterator<Item = MediaUrn>) {
        self.step_types = StepTypes::Named(published.into_iter().map(|urn| urn.reference_base()).collect());
    }

    /// Which types a step of this graph may give.
    pub fn step_types(&self) -> &StepTypes {
        &self.step_types
    }

    /// Whether a step may give `media` in this graph: always in an
    /// unrestricted graph; in a restricted one, when each shape of its
    /// reference base resolves to a published definition, as a title is
    /// looked up ([`FabricRegistry::get_cached_shape_defs`]).
    pub fn names(&self, media: &MediaUrn) -> bool {
        match &self.step_types {
            StepTypes::Every => true,
            StepTypes::Named(published) => media
                .reference_base()
                .splits()
                .iter()
                .all(|shape| published.contains(&shape.reference_base())),
        }
    }

    /// Returns `true` if the given node ends on bookends: every shape it may
    /// have is a file type, so whatever a route reaching it gives can sit on
    /// disk as a file.
    ///
    /// Strand bookends (transmute source or target) MUST end on bookends.
    /// Internal URNs that appear as cap inputs/outputs but do not name a
    /// concrete file format (wildcards like `media:enc=utf8`, primitives
    /// like `media:integer;numeric`, role markers like
    /// `media:enc=utf8;page`) are tracked as nodes for path-finding but
    /// end on no bookend and never appear as transmute sources/targets.
    pub fn is_bookend(&self, urn: &MediaUrn) -> bool {
        self.bookend_nodes.contains_key(urn)
    }

    /// The bookends `node` ends on, one for each shape it may have; empty
    /// when it ends on none.
    pub fn ends_on(&self, node: &MediaUrn) -> &[MediaUrn] {
        self.bookend_nodes.get(node).map(Vec::as_slice).unwrap_or(&[])
    }

    /// The bookends this graph knows, in structural order: the file types a
    /// plan may begin on ([`admits_source`](Self::admits_source)) and end on,
    /// each a media definition that lists file extensions. The registry's
    /// account of why they could not be had, when they could not
    /// ([`set_bookends_unavailable`](Self::set_bookends_unavailable)).
    pub fn bookends(&self) -> Result<&[MediaUrn], &str> {
        self.bookends.as_deref().map_err(String::as_str)
    }

    /// Whether a route reaching `node` reaches `target`: what the node holds,
    /// read complete, is inside the target, read open. A node that may also
    /// be something outside the target (`…;?list;?record` for a JSON record
    /// target) does not reach it: a possibility is no guarantee.
    fn reaches(node: &MediaUrn, target: &MediaUrn) -> bool {
        node.satisfies(target)
    }

    /// Whether a route arrives at `target` at `node`, holding a sequence when
    /// `is_sequence`: the node is inside the target ([`reaches`](Self::reaches))
    /// and ends a plan, all one way (decision 36): it ends on bookends
    /// ([`is_bookend`](Self::is_bookend)), or, arriving as a sequence, it is
    /// wholly inside one live output's content ([`output_fed`](Self::output_fed)).
    /// A node inside the target that ends neither way (content no file holds,
    /// such as JSON a save cap has yet to write) is a step on the way,
    /// searched past like any other. A target that names a live output's
    /// reference is that output's content, and only a route ending on that
    /// output arrives at it (decision 40).
    pub(crate) fn arrives(&self, node: &MediaUrn, is_sequence: bool, target: &MediaUrn) -> bool {
        if self.live_outputs.iter().any(|(reference, _)| reference.is_equivalent(target)) {
            return is_sequence && self.output_fed(node).is_some_and(|fed| fed.is_equivalent(target));
        }
        Self::reaches(node, target) && (self.is_bookend(node) || (is_sequence && self.output_fed(node).is_some()))
    }

    /// What a search for routes to `target` ending as `end` says asks.
    pub(crate) fn asked<'a>(&self, target: &'a MediaUrn, end: RouteEnd) -> Asked<'a> {
        let holds_file = match &self.bookends {
            Ok(bookends) => crate::formal::exec::target_holds_file(
                bookends.iter().map(|bookend| bookend.formal().clone()).collect(),
                target.formal().clone(),
            ),
            // Nothing is searched from a graph without its file types: it admits no source.
            Err(_) => true,
        };
        Asked { target, end, holds_file }
    }

    /// What of a route that ends at `node`, holding a sequence when
    /// `is_sequence`, answers what is asked; `None` when it does not end there.
    ///
    /// A leg is answered by what it gives. A route that ends the plan
    /// ([`arrives`](Self::arrives)) is too; and when no file type is inside
    /// the target, one whose last step is a save cap, read from its
    /// declaration, is answered by the value that cap takes, inside the target:
    /// the transcript a `.json` file is saved from. The proved model decides
    /// both (`routeAnswer`). `last` is that step's cap and what it takes; none
    /// for a step that gives another output of its cap than the main one.
    pub(crate) fn answer(
        &self,
        node: &MediaUrn,
        is_sequence: bool,
        last: Option<(&CapUrn, &MediaUrn)>,
        asked: Asked<'_>,
    ) -> Option<MediaUrn> {
        if asked.end == RouteEnd::Leg {
            return Self::reaches(node, asked.target).then(|| node.clone());
        }
        if self.live_outputs.iter().any(|(reference, _)| reference.is_equivalent(asked.target)) {
            return self.arrives(node, is_sequence, asked.target).then(|| node.clone());
        }
        if !self.is_bookend(node) && !(is_sequence && self.output_fed(node).is_some()) {
            return None;
        }
        let saved = last.filter(|_| !asked.holds_file).map(|(cap, taken)| (cap.formal().clone(), taken.formal().clone()));
        crate::formal::exec::route_answer(
            asked.holds_file,
            asked.target.formal().clone(),
            node.formal().clone(),
            saved,
        )
        .map(|answer| MediaUrn::from_formal_media(&answer))
    }

    /// What of `route`, found for `target` as a plan's end, answers it: what
    /// the route gives, or the value its last cap saves.
    pub(crate) fn route_answer(&self, route: &Strand, target: &MediaUrn) -> MediaUrn {
        if Self::reaches(&route.target_media_urn, target) {
            return route.target_media_urn.clone();
        }
        match route.steps.last().and_then(StrandStep::main_cap) {
            Some((_, taken)) if Self::reaches(taken, target) => taken.clone(),
            // A target that names a live output is its content, which the route gives.
            _ => route.target_media_urn.clone(),
        }
    }

    /// Whether one save of `node`, item by item when it is a sequence, answers
    /// what is asked.
    pub(crate) fn a_save_answers(&self, node: &MediaUrn, asked: Asked<'_>) -> bool {
        asked.end == RouteEnd::Plan
            && !asked.holds_file
            && Self::reaches(node, asked.target)
            && self.get_outgoing_edges(node, false).iter().any(|(edge, next_is_seq)| {
                edge.main_cap().is_some_and(|cap| {
                    self.answer(&edge.to_spec, *next_is_seq, Some((cap, node)), asked)
                        .is_some_and(|answer| !answer.is_equivalent(&edge.to_spec))
                })
            })
    }

    /// The live output a route ending at `node` feeds, by its reference: the
    /// one live output whose content `node`, read complete, is wholly inside.
    /// None when no output's content holds it, or when several do: a node
    /// inside different outputs' contents is a step on the way (decision 36).
    pub fn output_fed(&self, node: &MediaUrn) -> Option<&MediaUrn> {
        let mut fed = self.live_outputs.iter().filter(|(_, content)| node.satisfies(content));
        match (fed.next(), fed.next()) {
            (Some((reference, _)), None) => Some(reference),
            _ => None,
        }
    }

    /// The fabric's live outputs, each its reference and the content it takes
    /// ([`FabricRegistry::live_output_defs`]). A route may end on one's
    /// content as a sequence. A graph knows none until it is told.
    pub fn set_live_outputs(&mut self, outputs: &[(MediaUrn, MediaUrn)]) {
        let mut outputs = outputs.to_vec();
        outputs.sort();
        outputs.dedup();
        self.live_outputs = outputs;
    }

    /// Rebuild the graph from a list of capabilities.
    ///
    /// This completely replaces the current graph contents.
    /// Call this when the set of available capabilities changes.
    ///
    /// Only Cap edges are stored in the graph. Cardinality transitions
    /// (ForEach/Collect) are synthesized dynamically by
    /// `get_outgoing_edges()` based on source cardinality.
    ///
    /// `bookend_urns` are the bookends: media definitions that list file
    /// extensions. Each node in the graph is marked with the bookends among
    /// them it ends on. This is computed
    /// once per sync; lookups during traversal are O(1) map hits with no
    /// registry calls.
    pub fn sync_from_caps(&mut self, caps: &[Cap], bookend_urns: &HashSet<MediaUrn>) {
        self.clear();

        for cap in caps {
            self.add_cap(cap);
        }

        self.refresh_bookends(bookend_urns);
    }

    /// Recompute which nodes end on bookends, and on which, from
    /// `bookend_urns`. Public so callers that build the
    /// graph incrementally via `add_cap` (e.g. tests) can refresh the
    /// bookend set independently of a full sync.
    pub fn set_bookends(&mut self, bookend_urns: &HashSet<MediaUrn>) {
        self.refresh_bookends(bookend_urns);
    }

    /// Recompute which nodes end on bookends, and on which, from
    /// `bookend_urns`.
    fn refresh_bookends(&mut self, bookend_urns: &HashSet<MediaUrn>) {
        let mut bookends: Vec<MediaUrn> = bookend_urns.iter().cloned().collect();
        bookends.sort();
        self.bookend_nodes = Self::nodes_ending_on(&self.nodes, &bookends);
        self.bookends = Ok(bookends);
    }

    /// The content each live feed of the fabric delivers: a live media
    /// definition's `metadata.content`
    /// ([`FabricRegistry::live_source_defs`]). A plan may begin on one of
    /// them as a sequence. A graph knows none until it is told.
    pub fn set_live_contents(&mut self, contents: &[MediaUrn]) {
        let mut contents = contents.to_vec();
        contents.sort();
        contents.dedup();
        self.live_contents = Ok(contents);
    }

    /// The fabric's live feeds could not be had from the registry, which
    /// said `error`: a source that is no file type is then refused with it
    /// ([`PlanError::LiveFeedsUnavailable`]), never taken to be no feed's
    /// content.
    pub fn set_live_contents_unavailable(&mut self, error: String) {
        self.live_contents = Err(error);
    }

    /// The fabric's file types could not be had from the registry, which
    /// said `error`: every source is then refused with it
    /// ([`PlanError::FileTypesUnavailable`]), since which of them is a file
    /// type is not known, and no node ends on a bookend.
    pub fn set_bookends_unavailable(&mut self, error: String) {
        self.bookend_nodes.clear();
        self.bookends = Err(error);
    }

    /// Whether a plan may begin on `source`, and how: the `is_sequence` to
    /// plan it with, given the one the caller asked for. This is the one
    /// place a source is admitted: every public search and every plan
    /// request asks it before anything is searched.
    ///
    /// - A file type is planned as asked: what `source` is labelled ends on
    ///   bookends, each shape it may have, read complete, a media
    ///   definition that lists file extensions (`MediaUrn::ends_on`).
    /// - A live feed's content, equivalent to what a live media definition
    ///   of the fabric pairs with its feed
    ///   ([`set_live_contents`](Self::set_live_contents)), is planned as a
    ///   sequence, what a feed delivers, whatever was asked.
    /// - Any other source, content no live feed delivers, is a step on the
    ///   way that a plan never begins on: it becomes a file only through a
    ///   save cap. It is refused, naming it
    ///   ([`PlanError::SourceNotAFileType`]).
    ///
    /// When the fabric's file types could not be had
    /// ([`set_bookends_unavailable`](Self::set_bookends_unavailable)), every
    /// source is refused with the registry's account
    /// ([`PlanError::FileTypesUnavailable`]). A plan ends only on a bookend,
    /// whatever it begins on.
    pub fn admits_source(&self, source: &MediaUrn, is_sequence: bool) -> Result<bool, PlanError> {
        let sources = vec![source.to_string()];
        let bookends = match &self.bookends {
            Ok(bookends) => bookends,
            Err(error) => return Err(PlanError::FileTypesUnavailable { sources, error: error.clone() }),
        };
        if source.ends_on(bookends).is_some() {
            return Ok(is_sequence);
        }
        let live_contents = match &self.live_contents {
            Ok(contents) => contents,
            Err(error) => return Err(PlanError::LiveFeedsUnavailable { sources, error: error.clone() }),
        };
        if live_contents.iter().any(|content| content.is_equivalent(source)) {
            Ok(true)
        } else {
            Err(PlanError::SourceNotAFileType { sources })
        }
    }

    /// Each of `nodes` that ends on `bookends`, with the bookends it ends on,
    /// each named once.
    fn nodes_ending_on(
        nodes: &HashSet<MediaUrn>,
        bookends: &[MediaUrn],
    ) -> HashMap<MediaUrn, Vec<MediaUrn>> {
        nodes
            .iter()
            .filter_map(|node| {
                let mut ends = node.ends_on(bookends)?;
                ends.sort();
                ends.dedup();
                Some((node.clone(), ends))
            })
            .collect()
    }

    /// Rebuild the graph from a list of cap URN strings using the registry.
    ///
    /// This is the primary method for RelaySwitch integration. Given the list of
    /// available cap URN strings (from cartridges), it looks up the Cap definitions
    /// from the registry and builds the graph.
    ///
    /// Caps are matched by equivalence (`is_equivalent`): the cartridge's reported URN
    /// must have an exact semantic match in the registry. A definition the cache does
    /// not hold is fetched before the graph is built, every one at once, and the fetch
    /// writes it to the cache, so this run's graph holds it and later runs find it
    /// cached. A cap the fabric manifest defines no definition of is dropped from the
    /// graph, said once; so is one whose definition could not be fetched, naming why.
    ///
    /// Its bookends are read from the registry as the whole fabric's graph
    /// reads them ([`bookends_in`](Self::bookends_in)), whatever the cache
    /// holds. When they cannot be had, the graph keeps its caps and refuses
    /// every source with the registry's account
    /// ([`set_bookends_unavailable`](Self::set_bookends_unavailable)), which
    /// the outcome says. When the registry cannot give its cached caps,
    /// cannot take a request for a cap it does not hold yet, or cannot read
    /// what it holds of such a cap, the graph is left empty.
    pub async fn sync_from_cap_urns(
        &mut self,
        cap_urns: &[String],
        registry: &Arc<FabricRegistry>,
    ) -> SyncOutcome {
        self.clear();

        // Get all cached caps from registry
        let all_caps = match registry.get_cached_caps().await {
            Ok(caps) => caps,
            Err(e) => {
                tracing::error!(
                    error = %e,
                    "[LiveCapFab] Failed to get cached caps from registry"
                );
                return SyncOutcome { advertised: cap_urns.len(), ..SyncOutcome::default() };
            }
        };

        let mut matched_count = 0;
        let mut identity_count = 0;
        let mut rejected_count = 0;

        // Each advertised cap, in the order advertised: its definition when
        // the cache holds it, or the URN to fetch it by.
        enum Advertised {
            Held(Cap),
            Fetch(CapUrn),
        }
        let mut advertised: Vec<(String, Advertised)> = Vec::with_capacity(cap_urns.len());
        for cap_urn_str in cap_urns.iter() {
            let cap_urn = match CapUrn::from_string(cap_urn_str) {
                Ok(u) => u,
                Err(e) => {
                    tracing::error!(
                        cap_urn = cap_urn_str,
                        error = %e,
                        "[LiveCapFab] Cartridge reported invalid cap URN - this is a bug in the cartridge"
                    );
                    rejected_count += 1;
                    continue;
                }
            };

            // Skip identity caps - they don't contribute to path finding
            if cap_urn.is_equivalent(&crate::standard::caps::identity_urn()) {
                identity_count += 1;
                continue;
            }

            // The cartridge reports the cap it implements: its definition is
            // the registry's cap EQUIVALENT to it (never one that merely
            // dispatches it, which would take a wildcard cap for a specific one).
            match all_caps.iter().find(|registry_cap| cap_urn.is_equivalent(&registry_cap.urn)) {
                Some(cap) => advertised.push((cap_urn_str.clone(), Advertised::Held(cap.clone()))),
                None => advertised.push((cap_urn_str.clone(), Advertised::Fetch(cap_urn))),
            }
        }

        // Every definition the cache does not hold is fetched now, all at
        // once, before the graph is built: the fetch writes it to the cache,
        // so this run's graph holds it and every later run finds it there.
        // A rebuild never holds a master back while it waits (the switch runs
        // it apart from its frames).
        let mut fetching = tokio::task::JoinSet::new();
        for (index, (raw, entry)) in advertised.iter().enumerate() {
            if let Advertised::Fetch(_) = entry {
                let registry = Arc::clone(registry);
                let raw = raw.clone();
                fetching.spawn(async move { (index, registry.get_cap(&raw).await) });
            }
        }
        let mut fetched: HashMap<usize, Result<Cap, crate::FabricRegistryError>> = HashMap::new();
        while let Some(joined) = fetching.join_next().await {
            match joined {
                Ok((index, result)) => {
                    fetched.insert(index, result);
                }
                Err(e) => {
                    tracing::error!(error = %e, "[LiveCapFab] a cap definition's fetch panicked");
                    self.clear();
                    return SyncOutcome { advertised: cap_urns.len(), ..SyncOutcome::default() };
                }
            }
        }

        for (index, (raw, entry)) in advertised.into_iter().enumerate() {
            let cap = match entry {
                Advertised::Held(cap) => cap,
                Advertised::Fetch(cap_urn) => match fetched.remove(&index) {
                    Some(Ok(cap)) => cap,
                    Some(Err(poisoned @ crate::FabricRegistryError::LockPoisoned(_))) => {
                        tracing::error!(
                            cap_urn = %cap_urn,
                            error = %poisoned,
                            "[LiveCapFab] Failed to read the cap from the registry"
                        );
                        self.clear();
                        return SyncOutcome { advertised: cap_urns.len(), ..SyncOutcome::default() };
                    }
                    Some(Err(crate::FabricRegistryError::NotFound(why))) => {
                        rejected_count += 1;
                        tracing::warn!(
                            cap_urn = %cap_urn,
                            cap_urn_raw = raw,
                            "[LiveCapFab] dropped: the cartridge advertises a cap the fabric defines no definition of ({why})"
                        );
                        continue;
                    }
                    Some(Err(e)) => {
                        rejected_count += 1;
                        tracing::warn!(
                            cap_urn = %cap_urn,
                            cap_urn_raw = raw,
                            error = %e,
                            "[LiveCapFab] dropped: the cap's definition could not be fetched"
                        );
                        continue;
                    }
                    None => unreachable!("every cap to fetch was fetched or the rebuild returned"),
                },
            };
            self.add_cap(&cap);
            matched_count += 1;
        }

        // A host shows every node of a route by its definition's title, so
        // its graph takes no step to a type the fabric publishes no
        // definition for (`StepTypes::Named`).
        match registry.manifest_media_urns() {
            Ok(published) => self.restrict_to_named(published),
            Err(e) => {
                tracing::error!(
                    error = %e,
                    "[LiveCapFab] the fabric's published media could not be read, so the graph is left empty"
                );
                self.clear();
                return SyncOutcome { advertised: cap_urns.len(), ..SyncOutcome::default() };
            }
        }

        let file_types_unavailable = match self.bookends_in(registry).await {
            Ok(bookends) => {
                self.refresh_bookends(&bookends);
                None
            }
            Err(error) => {
                let error = error.to_string();
                self.set_bookends_unavailable(error.clone());
                Some(error)
            }
        };

        SyncOutcome {
            advertised: cap_urns.len(),
            in_the_graph: matched_count,
            identity: identity_count,
            dropped: rejected_count,
            file_types_unavailable,
        }
    }

    /// The bookends of this graph in `registry`'s fabric: the media
    /// definitions the manifest publishes that list file extensions
    /// ([`StoredMediaDef::is_bookend`]), whatever their URNs' tags. Each of
    /// the fabric's file types ([`FabricRegistry::file_type_bookends`]), so a
    /// plan may begin on any type a file is detected as, and each one a shape
    /// of a node is, so a plan may begin or end on any file type a cap takes
    /// or gives.
    ///
    /// Which published definitions the shapes of the nodes are is the proved
    /// `endsOn`'s answer for each node, which the registry works out once per
    /// node for its manifest and keeps
    /// ([`FabricRegistry::nodes_ending_on_published`]).
    ///
    /// Nothing comes from what the cache happens to hold: the definitions
    /// not cached are fetched. One that cannot be had is an error naming it,
    /// never a set with a part of the fabric's file types missing.
    ///
    /// [`StoredMediaDef::is_bookend`]: crate::fabric::registry::StoredMediaDef::is_bookend
    pub async fn bookends_in(&self, registry: &FabricRegistry) -> Result<HashSet<MediaUrn>, FabricRegistryError> {
        let mut shapes: Vec<MediaUrn> =
            registry.nodes_ending_on_published(&self.nodes)?.into_values().flatten().collect();
        shapes.sort();
        shapes.dedup();
        let mut bookends: HashSet<MediaUrn> = registry.file_type_bookends().await?.into_iter().collect();
        for shape in shapes {
            if !bookends.contains(&shape) && registry.get_media_def(&shape.to_string()).await?.is_bookend() {
                bookends.insert(shape);
            }
        }
        Ok(bookends)
    }

    /// The graph of the whole fabric: every cap the registry's pinned
    /// manifest names ([`FabricRegistry::manifest_caps`]), each node marked
    /// with the bookends it ends on: for each shape it may have, the bookend
    /// that shape is, read complete.
    ///
    /// Its bookends are read from the registry
    /// ([`bookends_in`](Self::bookends_in)). It knows the content each of the
    /// fabric's live feeds delivers ([`FabricRegistry::live_source_defs`]),
    /// which a plan may begin on as a sequence.
    ///
    /// Nothing comes from what the cache happens to hold: the caps and the
    /// media definitions not cached are fetched. A cap or a definition that
    /// cannot be had is an error naming it, never a graph with a part of the
    /// fabric missing.
    pub async fn from_fabric(registry: &FabricRegistry) -> Result<Self, FabricRegistryError> {
        let caps = registry.manifest_caps().await?;
        let mut fab = Self::new();
        for cap in &caps {
            fab.add_cap(cap);
        }
        let bookends = fab.bookends_in(registry).await?;
        fab.refresh_bookends(&bookends);
        fab.set_live_contents(&Self::live_contents_of(registry).await?);
        fab.set_live_outputs(&Self::live_outputs_of(registry).await?);
        Ok(fab)
    }

    /// Each live output of `registry`'s fabric, its reference and the content
    /// it takes ([`FabricRegistry::live_output_defs`]).
    pub async fn live_outputs_of(
        registry: &FabricRegistry,
    ) -> Result<Vec<(MediaUrn, MediaUrn)>, FabricRegistryError> {
        registry
            .live_output_defs()
            .await?
            .into_iter()
            .map(|(reference, content, _)| {
                let parsed = |urn: &str| {
                    MediaUrn::from_string(urn).map_err(|e| {
                        FabricRegistryError::ParseError(format!(
                            "the live output '{reference}' names '{urn}', which is no media URN: {e}"
                        ))
                    })
                };
                Ok((parsed(&reference)?, parsed(&content)?))
            })
            .collect()
    }

    /// The content each live feed of `registry`'s fabric delivers
    /// ([`FabricRegistry::live_source_defs`]).
    pub async fn live_contents_of(registry: &FabricRegistry) -> Result<Vec<MediaUrn>, FabricRegistryError> {
        registry
            .live_source_defs()
            .await?
            .into_iter()
            .map(|(reference, content, _)| {
                MediaUrn::from_string(&content).map_err(|e| {
                    FabricRegistryError::ParseError(format!(
                        "the live media definition '{reference}' pairs '{content}', which is no media URN: {e}"
                    ))
                })
            })
            .collect()
    }

    /// Add a capability as an edge in the graph.
    pub fn add_cap(&mut self, cap: &Cap) {
        // Abstract caps are dispatch umbrellas — never backed by a cartridge and
        // never a runnable edge. Adding one would put an unbacked edge in the
        // graph (the wizard/planner could offer a path that fails at execution).
        // A machine's step that names one is narrowed, each time it is called,
        // to the concrete cap that specializes it for what it is sent.
        if cap.is_abstract {
            return;
        }
        // Nor is a cap whose main input is an instruction: nothing in a text's
        // type tells a prompt from a report, so the planner never takes such a
        // cap as a step by itself. A machine that names it runs it as any other.
        if cap.takes_instruction() {
            return;
        }

        let in_spec_str = cap.urn.in_spec();
        let out_spec_str = cap.urn.out_spec();

        // Skip caps with empty specs
        if in_spec_str.is_empty() || out_spec_str.is_empty() {
            tracing::warn!(
                cap_urn = %cap.urn,
                in_spec = in_spec_str,
                out_spec = out_spec_str,
                "[LiveCapFab] Skipping cap with empty spec"
            );
            return;
        }

        // Skip identity caps (passthrough caps that don't transform anything)
        // These are is_equivalent to the CAP_IDENTITY constant
        if cap
            .urn
            .is_equivalent(&crate::standard::caps::identity_urn())
        {
            return;
        }

        // Parse media URNs
        let from_spec = match MediaUrn::from_string(in_spec_str) {
            Ok(u) => u,
            Err(e) => {
                tracing::warn!(
                    cap_urn = %cap.urn,
                    in_spec = in_spec_str,
                    error = %e,
                    "[LiveCapFab] Failed to parse in_spec, skipping cap"
                );
                return;
            }
        };

        let to_spec = match MediaUrn::from_string(out_spec_str) {
            Ok(u) => u,
            Err(e) => {
                tracing::warn!(
                    cap_urn = %cap.urn,
                    out_spec = out_spec_str,
                    error = %e,
                    "[LiveCapFab] Failed to parse out_spec, skipping cap"
                );
                return;
            }
        };

        // A sink (`out=media:void`) produces nothing, so a path cannot go on
        // through it: it has no main output, and declares no other. An edge to
        // `media:void` would be one to a value that never exists — and since
        // every type conforms to `media:`, a path could continue from it into
        // any cap that takes anything, a path the planner offers and that no
        // machine can be made from.
        if to_spec.is_void() {
            return;
        }

        // Cardinality shape from the single canonical definition (`Cap::sequence_shape`)
        // so path search, editor realization, and notation resolution never diverge.
        let (input_is_sequence, output_is_sequence) = cap.sequence_shape();
        self.push_cap_edge(cap, &from_spec, to_spec, input_is_sequence, output_is_sequence, None);

        // Every other output the cap declares is reachable too: an edge from
        // the cap's input to that output's own type. An output that carries
        // the input unchanged (a router's) has no type of its own to reach.
        for output in cap.get_outputs() {
            if output.carries.is_some() {
                continue;
            }
            let output_urn = MediaUrn::from_string(&output.media_urn)
                .expect("cap registry invariant: every output media_urn is a valid MediaUrn");
            if cap
                .main_output()
                .map_or(false, |main| main.media_urn == output.media_urn)
            {
                continue;
            }
            self.push_cap_edge(
                cap,
                &from_spec,
                output_urn.clone(),
                input_is_sequence,
                output.is_sequence,
                Some(output_urn),
            );
        }
    }

    /// Store one edge of `cap`, from its input to one of its outputs.
    fn push_cap_edge(
        &mut self,
        cap: &Cap,
        from_spec: &MediaUrn,
        to_spec: MediaUrn,
        input_is_sequence: bool,
        output_is_sequence: bool,
        output_urn: Option<MediaUrn>,
    ) {
        let edge_idx = self.edges.len();
        // Update indices with URN clones — MediaUrn and CapUrn
        // are the HashMap keys directly via their derived
        // `Hash`/`Eq` impls; no string intermediaries.
        self.outgoing
            .entry(from_spec.clone())
            .or_default()
            .push(edge_idx);
        self.incoming
            .entry(to_spec.clone())
            .or_default()
            .push(edge_idx);
        self.nodes.insert(from_spec.clone());
        self.nodes.insert(to_spec.clone());
        self.cap_to_edges
            .entry(cap.urn.clone())
            .or_default()
            .push(edge_idx);

        self.edges.push(LiveMachinePlanEdge {
            from_spec: from_spec.clone(),
            to_spec,
            edge_type: LiveMachinePlanEdgeType::Cap {
                cap_urn: cap.urn.clone(),
                cap_title: cap.title.clone(),
                specificity: cap.urn.specificity(),
                input_is_sequence,
                output_is_sequence,
                output_urn,
            },
        });
    }

    /// Get all edges reachable from a source media URN.
    ///
    /// Returns Cap edges where the source conforms to the edge's input requirement
    /// (with matching cardinality), plus synthesized cardinality transitions.
    ///
    /// Get outgoing edges from a source media URN at a given `is_sequence` state.
    ///
    /// Cap edges are matched purely on `satisfies` — cardinality is irrelevant
    /// to type matching. Cardinality transitions (ForEach/Collect) are synthesized
    /// based on the current `is_sequence` state:
    ///
    /// - **ForEach** (is_sequence=true → false): iterate over sequence items.
    ///   The media URN does not change — ForEach is a shape transition, not a type transition.
    /// - **Collect** (is_sequence=false → true): gather items into a sequence.
    ///   The media URN does not change — Collect is a shape transition, not a type transition.
    ///
    /// A step that gives a type the graph cannot name
    /// ([`names`](Self::names)) is not taken.
    pub(crate) fn get_outgoing_edges(
        &self,
        source: &MediaUrn,
        is_sequence: bool,
    ) -> Vec<(LiveMachinePlanEdge, bool)> {
        self.outgoing_steps(source, is_sequence, true)
    }

    /// The steps from `source`, as [`get_outgoing_edges`](Self::get_outgoing_edges)
    /// gives them; with `restricted` false, also those that give a type the
    /// graph cannot name, as the model's graph takes them.
    fn outgoing_steps(
        &self,
        source: &MediaUrn,
        is_sequence: bool,
        restricted: bool,
    ) -> Vec<(LiveMachinePlanEdge, bool)> {
        let mut result: Vec<(LiveMachinePlanEdge, bool)> = self
            .edges
            .iter()
            .filter(|edge| {
                debug_assert!(
                    edge.is_cap(),
                    "Non-cap edge found in graph storage: {:?}",
                    edge.edge_type
                );
                // A node is a value a step gave or a file's detected type:
                // complete, so it is held to the cap's input with `satisfies`.
                if !source.satisfies(&edge.from_spec) {
                    return false;
                }
                // Check cardinality compatibility:
                // - sequence data can only go to caps that expect sequences
                // - scalar data can go to scalar or sequence caps (single item wraps into 1-item sequence)
                match &edge.edge_type {
                    LiveMachinePlanEdgeType::Cap {
                        input_is_sequence, ..
                    } => {
                        if is_sequence && !input_is_sequence {
                            // Sequence data → scalar cap: needs ForEach first, skip direct match
                            false
                        } else {
                            true
                        }
                    }
                    _ => true,
                }
            })
            .filter_map(|edge| {
                // Determine outgoing is_sequence from the cap's output flag
                match &edge.edge_type {
                    LiveMachinePlanEdgeType::Cap {
                        cap_urn,
                        cap_title,
                        specificity,
                        input_is_sequence,
                        output_is_sequence,
                        output_urn,
                    } => {
                        // The main output's runtime type follows the cap URN's
                        // effect; any other output gives its own type.
                        let runtime_out = match output_urn {
                            Some(output_urn) => output_urn.clone(),
                            None => cap_urn.apply_to_runtime_input_media(source).ok()?,
                        };
                        if restricted && !self.names(&runtime_out) {
                            return None;
                        }
                        Some((
                            LiveMachinePlanEdge {
                                from_spec: source.clone(),
                                to_spec: runtime_out,
                                edge_type: LiveMachinePlanEdgeType::Cap {
                                    cap_urn: cap_urn.clone(),
                                    cap_title: cap_title.clone(),
                                    specificity: *specificity,
                                    input_is_sequence: *input_is_sequence,
                                    output_is_sequence: *output_is_sequence,
                                    output_urn: output_urn.clone(),
                                },
                            },
                            *output_is_sequence,
                        ))
                    }
                    _ => Some((edge.clone(), is_sequence)),
                }
            })
            .collect();

        // Synthesize ForEach when data is a sequence
        if is_sequence {
            // ForEach: sequence → scalar (same media URN, is_sequence flips to false)
            // Check if any scalar cap could consume items after ForEach
            let has_scalar_consumers = self.edges.iter().any(|edge| {
                if let LiveMachinePlanEdgeType::Cap {
                    input_is_sequence, ..
                } = &edge.edge_type
                {
                    !input_is_sequence && source.satisfies(&edge.from_spec)
                } else {
                    false
                }
            });
            if has_scalar_consumers {
                result.push((
                    LiveMachinePlanEdge {
                        from_spec: source.clone(),
                        to_spec: source.clone(),
                        edge_type: LiveMachinePlanEdgeType::ForEach,
                    },
                    false,
                ));
            }
        }
        // Collect is NOT synthesized during path finding. It pairs with ForEach
        // implicitly at execution time — the plan builder handles it.
        // Synthesizing Collect here creates ForEach↔Collect cycles that cause
        // infinite loops in the DFS.

        result
    }

    /// How few steps each search state reachable from the source is from the
    /// target, for the states the target is reachable from within `max_depth`
    /// of the source; `None` when no step reaches the target at all.
    ///
    /// A state is `(media, is_sequence, pending_foreach)`, as the path search
    /// walks it. The states are found forward from the source over the edges
    /// [`get_outgoing_edges`](Self::get_outgoing_edges) gives — at run time,
    /// so the outputs `effect=none` and `effect=patch` give, which are not
    /// stored edge endpoints, are found too — and the distances backward over
    /// those same steps from the states that reach the target
    /// ([`answer`](Self::answer)), and from those one save of which answers it
    /// ([`a_save_answers`](Self::a_save_answers)), one step away. A state missing
    /// from the map cannot reach the target but by the save that answers it;
    /// one at distance `d` cannot reach it in fewer than `d` steps.
    pub(crate) fn distances_to_exact_target(
        &self,
        source: &MediaUrn,
        asked: Asked<'_>,
        is_sequence: bool,
        max_depth: usize,
    ) -> Option<HashMap<SearchState, usize>> {
        let start: SearchState = (source.clone(), is_sequence, false);
        let mut steps_into: HashMap<SearchState, Vec<SearchState>> = HashMap::new();
        let mut reached_by_a_step: HashSet<SearchState> = HashSet::new();
        let mut queue = VecDeque::from([(start.clone(), 0usize)]);
        let mut seen: HashSet<SearchState> = HashSet::from([start]);
        let mut saved_from: Vec<SearchState> = Vec::new();

        while let Some(((current, current_is_seq, pending_foreach), depth)) = queue.pop_front() {
            if depth >= max_depth {
                continue;
            }
            let from: SearchState = (current.clone(), current_is_seq, pending_foreach);
            if !current_is_seq && self.a_save_answers(&current, asked) {
                saved_from.push(from.clone());
            }
            for (edge, next_is_seq) in self.get_outgoing_edges(&current, current_is_seq) {
                if pending_foreach && !Self::can_follow_foreach(&edge) {
                    continue;
                }
                let next_pending_foreach =
                    matches!(&edge.edge_type, LiveMachinePlanEdgeType::ForEach);
                let next: SearchState = (edge.to_spec.clone(), next_is_seq, next_pending_foreach);
                steps_into.entry(next.clone()).or_default().push(from.clone());
                reached_by_a_step.insert(next.clone());
                if seen.insert(next.clone()) {
                    queue.push_back((next, depth + 1));
                }
            }
        }

        // The states that arrive at the target: media inside it that ends on
        // bookends, reached by a step, not waiting on a ForEach's cap.
        let mut distances: HashMap<SearchState, usize> = HashMap::new();
        let mut backward: VecDeque<SearchState> = VecDeque::new();
        for state in &reached_by_a_step {
            if !state.2 && self.answer(&state.0, state.1, None, asked).is_some() {
                distances.insert(state.clone(), 0);
                backward.push_back(state.clone());
            }
        }
        // Then the states a save of which answers the target: one step away.
        for state in saved_from {
            if !distances.contains_key(&state) {
                distances.insert(state.clone(), 1);
                backward.push_back(state);
            }
        }
        if distances.is_empty() {
            return None;
        }
        while let Some(state) = backward.pop_front() {
            let distance = distances[&state] + 1;
            for before in steps_into.get(&state).into_iter().flatten() {
                if !distances.contains_key(before) {
                    distances.insert(before.clone(), distance);
                    backward.push_back(before.clone());
                }
            }
        }
        Some(distances)
    }

    /// Get statistics about the graph.
    pub fn stats(&self) -> (usize, usize) {
        (self.nodes.len(), self.edges.len())
    }

    /// The distinct cap URNs in the graph, for registry-backed lookups by the
    /// unified plan engine (e.g. multi-input Merge-cap discovery).
    pub(crate) fn cap_urns(&self) -> Vec<CapUrn> {
        let mut urns: Vec<CapUrn> = self.cap_to_edges.keys().cloned().collect();
        urns.sort();
        urns
    }

    // =========================================================================
    // REACHABLE TARGETS (BFS)
    // =========================================================================

    /// Find all reachable targets from a source media URN.
    ///
    /// Uses **BFS** — visits each (MediaUrn, is_sequence) node once to discover
    /// which targets are reachable and how many edges reach each one. O(V+E),
    /// completes in microseconds. Does NOT enumerate actual paths.
    ///
    /// Used for the transmute menu where we need target names and path counts
    /// but not the routes themselves. IDDFS would be orders of magnitude slower
    /// here because it enumerates every distinct path combinatorially — with 80+
    /// edges and depth 10 that can mean thousands of paths explored per target,
    /// multiplied by 20+ reachable targets.
    ///
    /// `is_sequence` is the initial cardinality state of the input (from context).
    /// Returns targets sorted by fewer steps, then the structural order of what
    /// their routes give (`media_def`). A source a
    /// plan may not begin on is refused ([`admits_source`](Self::admits_source)).
    ///
    /// A graph restricted to the types it can name ([`StepTypes::Named`])
    /// also says which targets it left out because every route to them
    /// passes through a type it cannot name, and which types those are; the
    /// log says so too.
    pub fn get_reachable_targets(
        &self,
        source: &MediaUrn,
        is_sequence: bool,
        max_depth: usize,
    ) -> Result<ReachableTargets, PlanError> {
        let is_sequence = self.admits_source(source, is_sequence)?;
        let targets = self.reachable_targets(source, is_sequence, max_depth);
        if self.step_types == StepTypes::Every {
            return Ok(ReachableTargets { targets, excluded: Vec::new(), unnamed: Vec::new() });
        }
        let mut unnamed = Vec::new();
        let mut excluded: Vec<MediaUrn> = self
            .reach(source, is_sequence, max_depth, false, &mut unnamed)
            .into_iter()
            .map(|reached| reached.info.media_def)
            .filter(|every| !targets.iter().any(|kept| kept.media_def.is_equivalent(every)))
            .collect();
        excluded.sort();
        unnamed.sort();
        unnamed.dedup();
        if !excluded.is_empty() {
            tracing::info!(
                source = %source,
                excluded = ?excluded.iter().map(MediaUrn::to_string).collect::<Vec<_>>(),
                unnamed = ?unnamed.iter().map(MediaUrn::to_string).collect::<Vec<_>>(),
                "[LiveCapFab] targets left out: every route to them passes through a type the fabric publishes no definition for"
            );
        }
        Ok(ReachableTargets { targets, excluded, unnamed })
    }

    /// [`get_reachable_targets`](Self::get_reachable_targets) from any node,
    /// a source or a position a plan reaches on the way.
    pub(crate) fn reachable_targets(
        &self,
        source: &MediaUrn,
        is_sequence: bool,
        max_depth: usize,
    ) -> Vec<ReachableTargetInfo> {
        self.get_reachable_targets_with_cardinality(source, is_sequence, max_depth)
            .into_iter()
            .map(|reach| reach.info)
            .collect()
    }

    /// `get_reachable_targets` keeping the CARDINALITY STATES each target was
    /// reached in — one value (the source was one value and no step ran per
    /// item, or a sequence-taking cap folded the items) vs a sequence (a cap
    /// gave one, or a step ran per item after a ForEach and nothing folded
    /// it). The unified plan engine uses the split to tell an honest
    /// "combined" single-source target from a per-item one.
    pub(crate) fn get_reachable_targets_with_cardinality(
        &self,
        source: &MediaUrn,
        is_sequence: bool,
        max_depth: usize,
    ) -> Vec<ReachableTargetCardinality> {
        self.reach(source, is_sequence, max_depth, true, &mut Vec::new())
    }

    /// The targets [`get_reachable_targets_with_cardinality`](Self::get_reachable_targets_with_cardinality)
    /// finds; with `restricted` false, over every type, adding to `unnamed`
    /// each type a step gives that the graph cannot name.
    fn reach(
        &self,
        source: &MediaUrn,
        is_sequence: bool,
        max_depth: usize,
        restricted: bool,
        unnamed: &mut Vec<MediaUrn>,
    ) -> Vec<ReachableTargetCardinality> {
        // `results` and `visited` are keyed on `MediaUrn`
        // directly — their derived `Hash`/`Eq` go through
        // `TaggedUrn`'s structural tag-set identity.
        // Each state also carries whether the route so far arrives with a
        // sequence (`arrives_seq`), which a per-item step after a ForEach
        // keeps true until a sequence-taking cap folds it.
        let mut results: HashMap<MediaUrn, ReachableTargetCardinality> = HashMap::new();
        let mut visited: HashSet<(MediaUrn, bool, bool, bool)> = HashSet::new();
        let mut queue: VecDeque<(MediaUrn, bool, bool, bool, usize)> = VecDeque::new();

        queue.push_back((source.clone(), is_sequence, false, is_sequence, 0));
        visited.insert((source.clone(), is_sequence, false, is_sequence));

        while let Some((current, current_is_seq, pending_foreach, arrives_seq, depth)) = queue.pop_front() {
            if depth >= max_depth {
                continue;
            }

            for (edge, next_is_seq) in self.outgoing_steps(&current, current_is_seq, restricted) {
                if pending_foreach && !Self::can_follow_foreach(&edge) {
                    continue;
                }
                // A join of one value is no step, and a step that gives back
                // the type and count in hand reaches nothing else.
                let alone = !current_is_seq && !arrives_seq;
                if edge.route_step().is_some_and(|step| {
                    !crate::formal::exec::step_reaches(current_is_seq, alone, current.formal().clone(), step)
                }) {
                    continue;
                }
                if !restricted && !self.names(&edge.to_spec) {
                    unnamed.push(edge.to_spec.clone());
                }
                let new_depth = depth + 1;

                let next_pending_foreach =
                    matches!(&edge.edge_type, LiveMachinePlanEdgeType::ForEach);
                let next_arrives = match &edge.edge_type {
                    LiveMachinePlanEdgeType::Cap {
                        input_is_sequence,
                        output_is_sequence,
                        ..
                    } => arrives_as_sequence_after_cap(arrives_seq, *input_is_sequence, *output_is_sequence),
                    LiveMachinePlanEdgeType::ForEach => arrives_seq,
                    LiveMachinePlanEdgeType::Collect => true,
                };
                if !next_pending_foreach {
                    // A ForEach boundary is not a result. Record only complete
                    // cap transitions; structural equality collapses tag-order
                    // equivalent MediaUrns.
                    let entry = results.entry(edge.to_spec.clone()).or_insert_with(|| {
                        ReachableTargetCardinality {
                            info: ReachableTargetInfo {
                                media_def: edge.to_spec.clone(),
                                bookends: Vec::new(),
                                output: None,
                                display_name: edge.to_spec.to_string(),
                                min_path_length: new_depth as i32,
                                path_count: 0,
                            },
                            reached_scalar: false,
                            reached_sequence: false,
                        }
                    });
                    entry.info.path_count += 1;
                    if next_arrives {
                        entry.reached_sequence = true;
                    } else {
                        entry.reached_scalar = true;
                    }
                }

                // Continue BFS if not visited at this cardinality state.
                let visit_key = (edge.to_spec.clone(), next_is_seq, next_pending_foreach, next_arrives);
                if !visited.contains(&visit_key) {
                    visited.insert(visit_key);
                    queue.push_back((
                        edge.to_spec.clone(),
                        next_is_seq,
                        next_pending_foreach,
                        next_arrives,
                        new_depth,
                    ));
                }
            }
        }

        // The targets are the reached nodes that end on bookends, each one
        // target however many file types it may be, carrying the bookends it
        // ends on and every route to it; `results` already merged the nodes
        // by equivalence. Reachability in the cap graph includes URNs that
        // exist only as cap-input wildcards (e.g. `media:enc=utf8`,
        // `media:integer;numeric`): such a node ends on no bookend and is no
        // target. A node equivalent to the source is not listed: a round
        // trip offers what the source already is. The bookends are
        // precomputed at sync time from the live media registry — no
        // registry call here.
        let mut targets: Vec<ReachableTargetCardinality> = results
            .into_values()
            .filter(|reached| !reached.info.media_def.is_equivalent(source))
            .filter_map(|mut reached| {
                let bookends = self.ends_on(&reached.info.media_def);
                // A route reaching it as a sequence may end on a live output.
                let output = if reached.reached_sequence {
                    self.output_fed(&reached.info.media_def).cloned()
                } else {
                    None
                };
                if bookends.is_empty() && output.is_none() {
                    return None;
                }
                reached.info.bookends = bookends.to_vec();
                reached.info.output = output;
                Some(reached)
            })
            .collect();

        // Fewer steps first, then CapDAG's structural order of media URNs
        // (decision 60): what the routes give, never its text.
        targets.sort_by(|a, b| {
            a.info
                .min_path_length
                .cmp(&b.info.min_path_length)
                .then_with(|| a.info.media_def.cmp(&b.info.media_def))
        });

        targets
    }

    // =========================================================================
    // PATH FINDING (DFS to the routes inside a target)
    // =========================================================================

    /// Find all paths from source to a specific target media URN.
    ///
    /// Uses **IDDFS** (iterative deepening DFS) — enumerates every distinct route
    /// (sequence of cap/ForEach/Collect steps) between source and target. Finds
    /// shortest paths first (depth 1, then 2, etc.). Can take 10-100ms per call
    /// depending on graph density due to combinatorial path explosion.
    ///
    /// Used when the user has already chosen a target and needs to see or select
    /// the specific transformation chain. Not suitable for discovery (use BFS
    /// `get_reachable_targets` instead — it's O(V+E) vs combinatorial).
    ///
    /// The target is read open, so this is a search over what routes give: a
    /// route ends where its node, read complete, is inside the target
    /// ([`reaches`](Self::reaches)), and each found names what it gives as its
    /// `target_media_urn`. `is_sequence` is the initial cardinality state
    /// (from input context).
    ///
    /// Returns the routes in [`in_route_order`](Self::in_route_order): the
    /// nearest to the target first, then fewer cap steps, then the higher
    /// total specificity, then structural step order. A source a plan may
    /// not begin on is refused ([`admits_source`](Self::admits_source)).
    pub fn find_paths_to_exact_target(
        &self,
        source: &MediaUrn,
        target: &MediaUrn,
        is_sequence: bool,
        max_depth: usize,
        max_paths: usize,
    ) -> Result<Vec<Strand>, PlanError> {
        self.find_paths_to_exact_target_with_step_title_query(
            source,
            target,
            is_sequence,
            max_depth,
            max_paths,
            None,
        )
    }

    /// [`find_paths_to_exact_target`](Self::find_paths_to_exact_target),
    /// keeping only the routes a step of which has a title matching
    /// `step_title_query`.
    pub fn find_paths_to_exact_target_with_step_title_query(
        &self,
        source: &MediaUrn,
        target: &MediaUrn,
        is_sequence: bool,
        max_depth: usize,
        max_paths: usize,
        step_title_query: Option<&str>,
    ) -> Result<Vec<Strand>, PlanError> {
        let is_sequence = self.admits_source(source, is_sequence)?;
        Ok(self.paths_to_target(source, target, is_sequence, max_depth, max_paths, step_title_query, RouteEnd::Plan))
    }

    /// The routes [`find_paths_to_exact_target_with_step_title_query`] finds,
    /// from any node: a source, or a position a plan reaches on the way.
    ///
    /// [`find_paths_to_exact_target_with_step_title_query`]: Self::find_paths_to_exact_target_with_step_title_query
    pub(crate) fn paths_to_target(
        &self,
        source: &MediaUrn,
        target: &MediaUrn,
        is_sequence: bool,
        max_depth: usize,
        max_paths: usize,
        step_title_query: Option<&str>,
        end: RouteEnd,
    ) -> Vec<Strand> {
        let asked = self.asked(target, end);
        let Some(distances) = self.distances_to_exact_target(source, asked, is_sequence, max_depth)
        else {
            return Vec::new();
        };

        // Iterative deepening: find ALL paths at depth N before any at depth N+1.
        let mut all_paths: Vec<Strand> = Vec::new();
        let mut total_nodes_explored: u64 = 0;
        let not_cancelled = std::sync::atomic::AtomicBool::new(false);

        for depth_limit in 1..=max_depth {
            if all_paths.len() >= max_paths {
                break;
            }

            let mut current_path: Vec<StrandStep> = Vec::new();
            let mut visited: HashSet<SearchState> = HashSet::new();
            let mut nodes_this_depth: u64 = 0;

            self.iddfs_find_paths(
                source,
                asked,
                is_sequence,
                source,
                is_sequence,
                step_title_query,
                &distances,
                &mut current_path,
                &mut visited,
                &mut all_paths,
                depth_limit,
                max_paths,
                &mut nodes_this_depth,
                &not_cancelled,
            );

            total_nodes_explored += nodes_this_depth;

            // Safety: abort if exploring too many nodes (combinatorial explosion)
            if total_nodes_explored > 100_000 {
                tracing::warn!(
                    "find_paths_to_exact_target: aborting after {} nodes explored. \
                     Returning {} paths found so far.",
                    total_nodes_explored,
                    all_paths.len()
                );
                break;
            }
        }

        self.in_route_order(target, is_sequence, all_paths)
    }

    /// Find paths with streaming progress reporting.
    ///
    /// Same IDDFS algorithm as `find_paths_to_exact_target`, but calls `on_event`
    /// for each progress update and each path found so the UI can show results
    /// incrementally. Returns the routes in
    /// [`in_route_order`](Self::in_route_order). A source a plan may not
    /// begin on is refused ([`admits_source`](Self::admits_source)) before
    /// any event.
    pub fn find_paths_streaming<F>(
        &self,
        source: &MediaUrn,
        target: &MediaUrn,
        is_sequence: bool,
        max_depth: usize,
        max_paths: usize,
        cancelled: &std::sync::atomic::AtomicBool,
        on_event: F,
    ) -> Result<Vec<Strand>, PlanError>
    where
        F: FnMut(PathFindingEvent),
    {
        self.find_paths_streaming_with_step_title_query(
            source,
            target,
            is_sequence,
            max_depth,
            max_paths,
            None,
            cancelled,
            on_event,
        )
    }

    /// [`find_paths_streaming`](Self::find_paths_streaming), keeping only the
    /// routes a step of which has a title matching `step_title_query`.
    pub fn find_paths_streaming_with_step_title_query<F>(
        &self,
        source: &MediaUrn,
        target: &MediaUrn,
        is_sequence: bool,
        max_depth: usize,
        max_paths: usize,
        step_title_query: Option<&str>,
        cancelled: &std::sync::atomic::AtomicBool,
        mut on_event: F,
    ) -> Result<Vec<Strand>, PlanError>
    where
        F: FnMut(PathFindingEvent),
    {
        let is_sequence = self.admits_source(source, is_sequence)?;
        let asked = self.asked(target, RouteEnd::Plan);
        let Some(distances) = self.distances_to_exact_target(source, asked, is_sequence, max_depth)
        else {
            return Ok(Vec::new());
        };

        let mut all_paths: Vec<Strand> = Vec::new();
        let mut total_nodes_explored: u64 = 0;

        for depth_limit in 1..=max_depth {
            if all_paths.len() >= max_paths {
                break;
            }
            if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
                break;
            }

            let mut current_path: Vec<StrandStep> = Vec::new();
            let mut visited: HashSet<SearchState> = HashSet::new();
            let paths_before = all_paths.len();
            let mut nodes_this_depth: u64 = 0;

            self.iddfs_find_paths(
                source,
                asked,
                is_sequence,
                source,
                is_sequence,
                step_title_query,
                &distances,
                &mut current_path,
                &mut visited,
                &mut all_paths,
                depth_limit,
                max_paths,
                &mut nodes_this_depth,
                cancelled,
            );

            total_nodes_explored += nodes_this_depth;

            // Report progress after each depth
            on_event(PathFindingEvent::DepthComplete {
                depth: depth_limit,
                max_depth,
                nodes_explored: total_nodes_explored,
                paths_found: all_paths.len(),
            });

            // Report each new path found at this depth
            for path in &all_paths[paths_before..] {
                on_event(PathFindingEvent::PathFound(path.clone()));
            }

            if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
                break;
            }

            if total_nodes_explored > 100_000 {
                break;
            }
        }

        let all_paths = self.in_route_order(target, is_sequence, all_paths);

        on_event(PathFindingEvent::Complete {
            total_paths: all_paths.len(),
            total_nodes_explored,
        });

        Ok(all_paths)
    }

    /// Depth-limited DFS helper for iterative deepening path finding.
    ///
    /// `is_sequence` tracks the current cardinality state through the path.
    /// Only records paths whose length equals `depth_limit` exactly.
    ///
    /// `distances` is [`distances_to_exact_target`](Self::distances_to_exact_target):
    /// a step into a state the target is not within the steps left of is not
    /// taken, and not counted against the node budget, since no route through
    /// it ends at the target within `depth_limit`. A save that answers the
    /// target is taken as the last step whatever its result's distance.
    fn iddfs_find_paths(
        &self,
        source: &MediaUrn,
        asked: Asked<'_>,
        source_is_sequence: bool,
        current: &MediaUrn,
        is_sequence: bool,
        step_title_query: Option<&str>,
        distances: &HashMap<SearchState, usize>,
        current_path: &mut Vec<StrandStep>,
        visited: &mut HashSet<SearchState>,
        all_paths: &mut Vec<Strand>,
        depth_limit: usize,
        max_paths: usize,
        nodes_explored: &mut u64,
        cancelled: &std::sync::atomic::AtomicBool,
    ) {
        *nodes_explored += 1;
        if all_paths.len() >= max_paths {
            return;
        }
        if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        // Safety: bail out if exploring too many nodes
        if *nodes_explored > 100_000 {
            return;
        }

        // A route ends where something of it answers the target (`answer`);
        // not at the starting node (a route takes a step), and not on a
        // ForEach, whose scalar cap must come next.
        let pending_foreach = matches!(
            current_path.last().map(|step| &step.step_type),
            Some(StrandStepType::ForEach { .. })
        );
        if let Some(last) = current_path.last().filter(|_| !pending_foreach && current_path.len() == depth_limit) {
            if self.answer(current, is_sequence, last.main_cap(), asked).is_some() {
                let cap_step_count = current_path.iter().filter(|s| s.is_cap()).count() as i32;

                // A valid machine requires at least one capability step.
                if cap_step_count > 0 && !pending_foreach {
                    let description = current_path
                        .iter()
                        .map(|s| s.title())
                        .collect::<Vec<_>>()
                        .join(" → ");

                    let path = Strand {
                        steps: current_path.clone(),
                        source_media_urn: source.clone(),
                        // What the route gives: inside the target asked for, or
                        // the file a value inside it is saved as.
                        target_media_urn: current.clone(),
                        total_steps: current_path.len() as i32,
                        cap_step_count,
                        description,
                    };
                    if Self::path_matches_step_title_query(&path, step_title_query) {
                        all_paths.push(path);
                    }
                }
            }
        }
        // The search goes on past a node that arrives while depth remains: a
        // route may pass through nodes inside the target before its end.

        if current_path.len() >= depth_limit {
            return;
        }

        // A route never steps into a state equivalent to one it has been at,
        // its start included, but for a last step that keeps the type and
        // count in hand (`StepUse::Last`, below).
        let visit_key: SearchState = (current.clone(), is_sequence, pending_foreach);
        visited.insert(visit_key.clone());

        // The steps a route through the next state has left to reach the target.
        let steps_left = depth_limit - current_path.len() - 1;
        let taken: lungo::List<RouteStep> = current_path.iter().filter_map(StrandStep::route_step).collect();
        for (edge, next_is_seq) in self.get_outgoing_edges(current, is_sequence) {
            if pending_foreach && !Self::can_follow_foreach(&edge) {
                continue;
            }
            let next_state: SearchState = (
                edge.to_spec.clone(),
                next_is_seq,
                matches!(&edge.edge_type, LiveMachinePlanEdgeType::ForEach),
            );
            let leads_there = distances.get(&next_state).is_some_and(|distance| *distance <= steps_left)
                || (steps_left == 0
                    && self
                        .answer(&edge.to_spec, next_is_seq, edge.main_cap().map(|cap| (cap, current)), asked)
                        .is_some());
            if !leads_there {
                continue;
            }

            // What the planner makes of the step (the model's `route_step_use`):
            // none where it would join one value or use a cap again; where it
            // keeps the type and count in hand, the last of a route that ends
            // the plan, since what a leg reaches goes on to another cap.
            let step_use = edge.route_step().map_or(StepUse::GoesOn, |step| {
                crate::formal::exec::route_step_use(source_is_sequence, taken.clone(), current.formal().clone(), step)
            });
            let takes = match step_use {
                StepUse::Refused => false,
                StepUse::Last => steps_left == 0 && asked.end == RouteEnd::Plan,
                StepUse::GoesOn => !visited.contains(&next_state),
            };
            if takes {
                // A fabricated cap's single input is its MAIN (stdin) input, fed by the
                // previous cap in the path being built, or by the strand input when
                // this is the first cap. Path finding routes solely on main input→
                // output (one main input, one output); non-main args are never routed
                // by the planner — they are user-supplied (wizards / scenarios / CLI),
                // and cap-output→non-main-arg convergence exists only in hand-written
                // notation, populated by `realize`. So a fabricated step has exactly
                // one input by construction.
                let cap_primary_source = current_path
                    .iter()
                    .rev()
                    .find(|s| s.is_cap())
                    .map(|s| ArgSourceRef::Step {
                        token_id: s.token_id().clone(),
                    })
                    .unwrap_or(ArgSourceRef::StrandInput);
                let step_type = match &edge.edge_type {
                    LiveMachinePlanEdgeType::Cap {
                        cap_urn,
                        cap_title,
                        specificity,
                        input_is_sequence,
                        output_is_sequence,
                        output_urn,
                    } => StrandStepType::Cap {
                        cap_urn: cap_urn.clone(),
                        title: cap_title.clone(),
                        specificity: *specificity,
                        input_is_sequence: *input_is_sequence,
                        output_is_sequence: *output_is_sequence,
                        output_urn: output_urn.clone(),
                        inputs: vec![CapInput {
                            arg_urn: MediaUrn::from_string(cap_urn.in_spec())
                                .expect("cap URN in= is a valid media URN"),
                            source: cap_primary_source,
                        }],
                    },
                    LiveMachinePlanEdgeType::ForEach => StrandStepType::ForEach {
                        media_def: edge.from_spec.clone(),
                    },
                    LiveMachinePlanEdgeType::Collect => StrandStepType::Collect {
                        media_def: edge.from_spec.clone(),
                    },
                };

                current_path.push(StrandStep::new(
                    step_type,
                    edge.from_spec.clone(),
                    edge.to_spec.clone(),
                ));

                self.iddfs_find_paths(
                    source,
                    asked,
                    source_is_sequence,
                    &edge.to_spec,
                    next_is_seq,
                    step_title_query,
                    distances,
                    current_path,
                    visited,
                    all_paths,
                    depth_limit,
                    max_paths,
                    nodes_explored,
                    cancelled,
                );

                current_path.pop();
            }
        }

        visited.remove(&visit_key);
    }

    /// A synthesized ForEach boundary qualifies exactly the immediately
    /// following scalar-input cap. Allowing a sequence-input cap here creates
    /// a cardinality no-op (`ForEach -> concat`) that cannot be represented by
    /// the resolved machine and is semantically dominated by the direct cap.
    fn can_follow_foreach(edge: &LiveMachinePlanEdge) -> bool {
        matches!(
            &edge.edge_type,
            LiveMachinePlanEdgeType::Cap {
                input_is_sequence: false,
                ..
            }
        )
    }

    fn path_matches_step_title_query(path: &Strand, step_title_query: Option<&str>) -> bool {
        let Some(step_title_query) = step_title_query
            .map(str::trim)
            .filter(|query| !query.is_empty())
        else {
            return true;
        };

        let needle = step_title_query.to_lowercase();
        path.steps
            .iter()
            .any(|step| step.title().to_lowercase().contains(&needle))
    }

    /// The routes to `target` in the order the proved model gives
    /// (`routes_in_order`): the nearest to what was asked first, measured as
    /// dispatch ranks caps (exactly as specific, then the nearest more
    /// specific, then the nearest less specific) by what of the route answers
    /// the target ([`route_answer`](Self::route_answer)); then fewer cap steps,
    /// the joins of a route that gives one result for the whole not counted;
    /// then one result for the whole before one for each part; then the higher
    /// total specificity. Routes equal in all of these keep
    /// [`compare_paths`](Self::compare_paths)' structural order, which they
    /// are handed to the model in.
    fn in_route_order(&self, target: &MediaUrn, is_sequence: bool, mut routes: Vec<Strand>) -> Vec<Strand> {
        routes.sort_by(Self::compare_paths);
        let given: lungo::List<(lungo::List<RouteStep>, tagged_urn::FormalUrn)> = routes
            .iter()
            .map(|route| (route.route_steps(), self.route_answer(route, target).formal().clone()))
            .collect();
        let mut slots: Vec<Option<Strand>> = routes.into_iter().map(Some).collect();
        crate::formal::exec::routes_in_order(is_sequence, target.formal().clone(), given)
            .iter()
            .map(|index| {
                let index = index.to_u64().expect("a route's index fits in u64") as usize;
                slots[index].take().expect("the model gives each route's index once")
            })
            .collect()
    }

    /// Compare two paths for deterministic ordering.
    ///
    /// Sort by:
    /// 1. `cap_step_count` (ascending — fewer actual cap
    ///    steps first; ForEach/Collect don't count)
    /// 2. total specificity (descending — more specific first)
    /// 3. structural step-sequence ordering (for tie-breaking
    ///    stability)
    ///
    /// The step-sequence comparison routes cap steps through
    /// the `CapUrn` structural `Ord` impl, cardinality steps
    /// through a fixed discriminator (Cap < ForEach < Collect),
    /// and falls through to the step's `from_spec` / `to_spec`
    /// via `MediaUrn`'s structural `Ord`. No URN is ever
    /// compared as a flat string.
    fn compare_paths(a: &Strand, b: &Strand) -> Ordering {
        a.cap_step_count
            .cmp(&b.cap_step_count)
            .then_with(|| {
                // Higher specificity first.
                let spec_a: usize = a.steps.iter().map(|s| s.specificity()).sum();
                let spec_b: usize = b.steps.iter().map(|s| s.specificity()).sum();
                spec_b.cmp(&spec_a)
            })
            .then_with(|| Self::compare_step_sequences(&a.steps, &b.steps))
    }

    /// Lexicographic comparison over step sequences using the
    /// structural step ordering. Stable and deterministic
    /// because every component routes through `MediaUrn` /
    /// `CapUrn` structural `Ord` — never flat-string
    /// comparison.
    fn compare_step_sequences(a: &[StrandStep], b: &[StrandStep]) -> Ordering {
        for (step_a, step_b) in a.iter().zip(b.iter()) {
            match Self::compare_steps(step_a, step_b) {
                Ordering::Equal => continue,
                ord => return ord,
            }
        }
        a.len().cmp(&b.len())
    }

    /// Structural comparison of two strand steps. Routes
    /// through the structural `Ord` of `CapUrn` / `MediaUrn`;
    /// cardinality step discriminators use fixed integer
    /// ranks (Cap = 0, ForEach = 1, Collect = 2).
    fn compare_steps(a: &StrandStep, b: &StrandStep) -> Ordering {
        const RANK_CAP: u8 = 0;
        const RANK_FOREACH: u8 = 1;
        const RANK_COLLECT: u8 = 2;

        let rank = |s: &StrandStep| -> u8 {
            match &s.step_type {
                StrandStepType::Cap { .. } => RANK_CAP,
                StrandStepType::ForEach { .. } => RANK_FOREACH,
                StrandStepType::Collect { .. } => RANK_COLLECT,
            }
        };

        match rank(a).cmp(&rank(b)) {
            Ordering::Equal => {}
            ord => return ord,
        }

        // Same rank — compare structural details.
        match (&a.step_type, &b.step_type) {
            (
                StrandStepType::Cap { cap_urn: ca, output_urn: oa, .. },
                StrandStepType::Cap { cap_urn: cb, output_urn: ob, .. },
            ) => {
                match ca.cmp(cb).then_with(|| oa.cmp(ob)) {
                    Ordering::Equal => {}
                    ord => return ord,
                }
            }
            (
                StrandStepType::ForEach { media_def: ma },
                StrandStepType::ForEach { media_def: mb },
            )
            | (
                StrandStepType::Collect { media_def: ma },
                StrandStepType::Collect { media_def: mb },
            ) => match ma.cmp(mb) {
                Ordering::Equal => {}
                ord => return ord,
            },
            _ => unreachable!("rank comparison already discriminated mismatched step types"),
        }

        // Final tiebreaker: structural from_spec / to_spec.
        match a.from_spec.cmp(&b.from_spec) {
            Ordering::Equal => {}
            ord => return ord,
        }
        a.to_spec.cmp(&b.to_spec)
    }
}

impl Default for LiveCapFab {
    fn default() -> Self {
        Self::new()
    }
}

// =============================================================================
// TESTS
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cap::definition::Cap;
    use crate::urn::cap_urn::CapUrn;
    use tagged_urn::Constraint;

    /// Bookend set that treats every URN appearing in the supplied caps
    /// (in or out direction) as bookend-eligible. Tests use this when
    /// they want graph reachability without an extra "filter to file
    /// formats" constraint — the planner's bookend filter is exercised
    /// elsewhere.
    fn all_bookends(caps: &[Cap]) -> HashSet<MediaUrn> {
        let mut s = HashSet::new();
        for cap in caps {
            if let Ok(u) = MediaUrn::from_string(cap.urn.in_spec()) {
                s.insert(u);
            }
            if let Ok(u) = MediaUrn::from_string(cap.urn.out_spec()) {
                s.insert(u);
            }
            // Every output the cap gives, not only its main one.
            for output in &cap.outputs {
                if let Ok(u) = MediaUrn::from_string(&output.media_urn) {
                    s.insert(u);
                }
            }
        }
        s
    }

    /// Build a `Cap` that satisfies the registry invariant every real cap
    /// satisfies: a non-void cap declares its MAIN input as an arg carrying a
    /// `Stdin` source whose URN is the cap URN's `in=`. `sequence_shape()` reads
    /// that arg to decide cardinality, so a fixture without it is not a cap the
    /// planner can reason about at all — it would panic rather than mis-plan.
    fn make_test_cap(in_spec: &str, out_spec: &str, op: &str, title: &str) -> Cap {
        make_tagged_test_cap(in_spec, out_spec, &[(op, Constraint::present())], title)
    }

    /// `make_test_cap` whose cap URN carries `tags` (each a key and its
    /// constraint) in place of one operation marker.
    fn make_tagged_test_cap(in_spec: &str, out_spec: &str, tags: &[(&str, Constraint)], title: &str) -> Cap {
        use crate::cap::definition::{ArgSource, CapArg};
        use crate::urn::cap_urn::CapUrnBuilder;

        let mut builder = CapUrnBuilder::new().in_spec(in_spec).out_spec(out_spec);
        for (key, constraint) in tags {
            builder = builder.constraint(key, constraint.clone());
        }
        let cap_urn = builder.build().expect("Failed to build test cap URN");

        Cap {
            dims: Vec::new(),
            urn: cap_urn,
            version: 1,
            title: title.to_string(),
            cap_description: None,
            documentation: None,
            metadata: Default::default(),
            aliases: vec!["test".to_string()],
            is_abstract: false,
            outputs: Vec::new(),
            args: vec![CapArg::new(
                in_spec.to_string(), "input",
                true,
                vec![ArgSource::Stdin {
                    stdin: in_spec.to_string(),
                }],
            )],
            metadata_json: None,
            registered_by: None,
            supported_model_types: Vec::new(),
        }
    }

    /// `make_test_cap` plus a declared `CapOutput`. Required for tests that pass
    /// a strand built from this cap into `Strand::knit` or
    /// `Strand::to_machine_notation`, since the resolver reads the output slot.
    fn make_test_cap_with_arg(in_spec: &str, out_spec: &str, op: &str, title: &str) -> Cap {
        use crate::cap::definition::CapOutput;

        let mut cap = make_test_cap(in_spec, out_spec, op, title);
        cap.outputs = vec![CapOutput::new(out_spec.to_string(), "output", title.to_string())];
        cap
    }

    // TEST1150: Adding one cap creates one edge and makes its output reachable in one step.
    #[test]
    fn test1150_add_cap_and_basic_traversal() {
        let mut graph = LiveCapFab::new();

        let cap = make_test_cap(
            "media:document;ext=pdf",
            "media:digitized",
            "extract-text",
            "Extract Text",
        );
        graph.add_cap(&cap);
        graph.set_bookends(&all_bookends(&[cap.clone()]));

        assert_eq!(graph.edges.len(), 1);
        assert_eq!(graph.nodes.len(), 2);

        let source = MediaUrn::from_string("media:document;ext=pdf").unwrap();
        let targets = graph.get_reachable_targets(&source, false, 5).expect("the source is a file type").targets;

        // Reachable targets include only media:digitized
        // (via the cap, depth 1). Collect is not synthesized
        // during reachability traversal — cardinality variants
        // are handled by the plan builder at execution time.
        let digitized_text = MediaUrn::from_string("media:digitized").unwrap();
        let cap_target = targets
            .iter()
            .find(|t| t.media_def.is_equivalent(&digitized_text));
        assert!(cap_target.is_some(), "digitized-text should be reachable");
        assert_eq!(cap_target.unwrap().min_path_length, 1);
    }

    // TEST7216: a source is read complete: a JSON record file, which does not
    // mention `list`, takes the edge of a cap whose input refuses lists, though
    // as a type it may be a list; a JSON list does not.
    #[test]
    fn test7216_a_source_takes_an_edge_it_satisfies() {
        let mut graph = LiveCapFab::new();
        let cap = make_test_cap(
            "media:enc=utf8;fmt=json;record;!list",
            "media:enc=utf8;fmt=yaml;record",
            "record-to-yaml",
            "Record To YAML",
        );
        graph.add_cap(&cap);

        let yaml = MediaUrn::from_string("media:enc=utf8;fmt=yaml;record").unwrap();
        let record = MediaUrn::from_string("media:enc=utf8;ext=json;fmt=json;record").unwrap();
        let list = MediaUrn::from_string("media:enc=utf8;ext=json;fmt=json;list;record").unwrap();
        let mut bookends = all_bookends(&[cap.clone()]);
        bookends.extend([record.clone(), list.clone()]);
        graph.set_bookends(&bookends);
        let input = MediaUrn::from_string("media:enc=utf8;fmt=json;record;!list").unwrap();
        assert!(!record.conforms_to(&input), "as a type the file may be a list");

        let targets = graph.get_reachable_targets(&record, false, 5).expect("the source is a file type").targets;
        let reached = targets
            .iter()
            .find(|t| t.media_def.is_equivalent(&yaml))
            .expect("the record file takes the edge to YAML");
        assert_eq!(reached.min_path_length, 1);
        assert_eq!(graph.find_paths_to_exact_target(&record, &yaml, false, 5, 10).expect("the source is a file type").len(), 1);

        assert!(
            graph
                .get_reachable_targets(&list, false, 5).expect("the source is a file type").targets
                .iter()
                .all(|t| !t.media_def.is_equivalent(&yaml)),
            "a list does not take an edge that refuses lists"
        );
    }

    // TEST7219: the exact-path search steps only into states the target is
    // reachable from. Twelve kinds of dead-end data, each convertible into
    // every other, give far more routes than the node budget before depth six;
    // the one route to the target is six steps long and is found.
    #[test]
    fn test7219_search_skips_branches_that_cannot_reach_the_target() {
        let mut graph = LiveCapFab::new();
        let mut caps = Vec::new();
        let dead = |n: usize| format!("media:dead;n={n}");
        for n in 0..12 {
            caps.push(make_test_cap("media:start", &dead(n), &format!("into-dead-{n}"), "Into Dead"));
            for m in 0..12 {
                if m != n {
                    caps.push(make_test_cap(&dead(n), &dead(m), &format!("dead-{n}-to-{m}"), "Dead To Dead"));
                }
            }
        }
        let route = |n: usize| format!("media:route;n={n}");
        caps.push(make_test_cap("media:start", &route(1), "route-1", "Route 1"));
        for n in 1..5 {
            caps.push(make_test_cap(&route(n), &route(n + 1), &format!("route-{}", n + 1), "Route"));
        }
        caps.push(make_test_cap(&route(5), "media:finish", "finish", "Finish"));
        for cap in &caps {
            graph.add_cap(cap);
        }

        let start = MediaUrn::from_string("media:start").unwrap();
        let finish = MediaUrn::from_string("media:finish").unwrap();
        graph.set_bookends(&[start.clone(), finish.clone()].into_iter().collect());
        let paths = graph.find_paths_to_exact_target(&start, &finish, false, 8, 10).expect("the source is a file type");
        assert_eq!(paths.len(), 1, "the one route is found");
        assert_eq!(paths[0].cap_step_count, 6);

        // The dead-end data cannot reach the target: it has no distance.
        let distances = graph.distances_to_exact_target(&start, graph.asked(&finish, RouteEnd::Plan), false, 8).unwrap();
        assert!(!distances.contains_key(&(MediaUrn::from_string(&dead(3)).unwrap(), false, false)));
        assert_eq!(distances[&(start.clone(), false, false)], 6);
        assert!(graph.distances_to_exact_target(&finish, graph.asked(&start, RouteEnd::Plan), false, 8).is_none());
    }

    // TEST1151: A target is reached by every route giving something inside it, the nearest first: a singular result is reached by the singular route and then the list route, a list result only by the list route.
    #[test]
    fn test1151_a_target_is_reached_by_every_route_inside_it() {
        // First verify our assumption about is_equivalent
        let singular = MediaUrn::from_string("media:analysis-result").unwrap();
        let list = MediaUrn::from_string("media:analysis-result;list").unwrap();

        // These should NOT be equivalent
        assert!(
            !singular.is_equivalent(&list),
            "singular and list should NOT be equivalent"
        );
        assert!(
            !list.is_equivalent(&singular),
            "list and singular should NOT be equivalent (reverse check)"
        );

        let mut graph = LiveCapFab::new();

        // Add cap: pdf -> result (singular)
        let cap1 = make_test_cap(
            "media:document;ext=pdf",
            "media:analysis-result",
            "analyze",
            "Analyze PDF",
        );
        graph.add_cap(&cap1);

        // Add cap: pdf -> result;list (plural)
        let cap2 = make_test_cap(
            "media:document;ext=pdf",
            "media:analysis-result;list",
            "analyze-multi",
            "Analyze PDF Multi",
        );
        graph.add_cap(&cap2);

        let source = MediaUrn::from_string("media:document;ext=pdf").unwrap();
        graph.set_bookends(&[source.clone(), singular.clone(), list.clone()].into_iter().collect());

        // The singular target, read open, holds the list as well: both
        // routes reach it, the one giving exactly what was asked first.
        let target_singular = MediaUrn::from_string("media:analysis-result").unwrap();
        let paths_singular =
            graph.find_paths_to_exact_target(&source, &target_singular, false, 5, 10).expect("the source is a file type");
        let titles: Vec<String> = paths_singular.iter().map(|p| p.steps[0].title()).collect();
        assert_eq!(titles, ["Analyze PDF", "Analyze PDF Multi"], "the nearest route first");

        // The list target does not hold a result that is no list: only the
        // list route reaches it.
        let target_plural = MediaUrn::from_string("media:analysis-result;list").unwrap();
        let paths_plural = graph.find_paths_to_exact_target(&source, &target_plural, false, 5, 10).expect("the source is a file type");
        let titles: Vec<String> = paths_plural.iter().map(|p| p.steps[0].title()).collect();
        assert_eq!(titles, ["Analyze PDF Multi"], "only the route giving a list");
    }

    // TEST1152: Path finding returns the expected two-cap chain through an intermediate media type.
    #[test]
    fn test1152_multi_step_path() {
        let mut graph = LiveCapFab::new();

        // pdf -> digitized-text
        let cap1 = make_test_cap(
            "media:document;ext=pdf",
            "media:digitized",
            "extract",
            "Extract",
        );
        // digitized-text -> summary-text
        let cap2 = make_test_cap(
            "media:digitized",
            "media:summary-text",
            "summarize",
            "Summarize",
        );

        graph.add_cap(&cap1);
        graph.add_cap(&cap2);

        let source = MediaUrn::from_string("media:document;ext=pdf").unwrap();
        let target = MediaUrn::from_string("media:summary-text").unwrap();

        graph.set_bookends(&[source.clone(), target.clone()].into_iter().collect());

        let paths = graph.find_paths_to_exact_target(&source, &target, false, 5, 10).expect("the source is a file type");

        assert_eq!(paths.len(), 1);
        assert_eq!(paths[0].total_steps, 2);
        assert_eq!(paths[0].steps[0].title(), "Extract");
        assert_eq!(paths[0].steps[1].title(), "Summarize");
    }

    // TEST1153: Repeated path searches return the same path order for the same graph and target.
    #[test]
    fn test1153_deterministic_ordering() {
        let mut graph = LiveCapFab::new();

        // Two paths to the same target with different specificities
        let cap1 = make_test_cap(
            "media:document;ext=pdf",
            "media:digitized",
            "extract-a",
            "Extract A",
        );
        let cap2 = make_test_cap(
            "media:document;ext=pdf",
            "media:digitized",
            "extract-b",
            "Extract B",
        );

        graph.add_cap(&cap1);
        graph.add_cap(&cap2);

        let source = MediaUrn::from_string("media:document;ext=pdf").unwrap();
        let target = MediaUrn::from_string("media:digitized").unwrap();

        // Run multiple times - should always get the same order
        graph.set_bookends(&[source.clone()].into_iter().collect());
        let paths1 = graph.find_paths_to_exact_target(&source, &target, false, 5, 10).expect("the source is a file type");
        let paths2 = graph.find_paths_to_exact_target(&source, &target, false, 5, 10).expect("the source is a file type");

        assert_eq!(paths1.len(), paths2.len());
        for (p1, p2) in paths1.iter().zip(paths2.iter()) {
            // Determinism: two runs of find_paths_to_exact_target
            // over the same input must produce paths in the
            // same order with the same cap URNs at each step.
            // CapUrn equivalence is checked structurally via
            // `is_equivalent`, not via string comparison.
            let u1 = p1.steps[0].cap_urn().expect("first step is a cap");
            let u2 = p2.steps[0].cap_urn().expect("first step is a cap");
            assert!(
                u1.is_equivalent(u2),
                "determinism: first cap URN differs across runs: {} vs {}",
                u1,
                u2
            );
        }
    }

    // TEST1154: Syncing from caps replaces the existing graph contents with the new cap set.
    #[test]
    fn test1154_sync_from_caps() {
        let mut graph = LiveCapFab::new();

        let caps = vec![
            make_test_cap("media:document;ext=pdf", "media:digitized", "op1", "Op1"),
            make_test_cap("media:digitized", "media:summary-text", "op2", "Op2"),
        ];

        let __caps = &caps;

        graph.sync_from_caps(__caps, &all_bookends(__caps));

        assert_eq!(graph.edges.len(), 2);
        assert_eq!(graph.nodes.len(), 3);

        // Sync again with different caps - should replace
        let new_caps = vec![make_test_cap(
            "media:image",
            "media:digitized",
            "ocr",
            "OCR",
        )];

        let __caps = &new_caps;

        graph.sync_from_caps(__caps, &all_bookends(__caps));

        assert_eq!(graph.edges.len(), 1);
        assert_eq!(graph.nodes.len(), 2);
    }

    // ==========================================================================
    // PATH FINDING TESTS (moved from plan_builder.rs)
    // ==========================================================================
    // These tests verify path finding behavior. Availability filtering is now
    // implicit - only caps added to the graph via sync_from_caps are available.

    // TEST772: Tests find_paths_to_exact_target() finds multi-step paths
    // Verifies that paths through intermediate nodes are found correctly
    #[test]
    fn test772_find_paths_finds_multi_step_paths() {
        let mut graph = LiveCapFab::new();

        let cap1 = make_test_cap("media:a", "media:b", "step1", "A to B");
        let cap2 = make_test_cap("media:b", "media:c", "step2", "B to C");

        graph.add_cap(&cap1);
        graph.add_cap(&cap2);

        let source = MediaUrn::from_string("media:a").unwrap();
        let target = MediaUrn::from_string("media:c").unwrap();

        graph.set_bookends(&[source.clone(), target.clone()].into_iter().collect());

        let paths = graph.find_paths_to_exact_target(&source, &target, false, 5, 10).expect("the source is a file type");

        assert_eq!(
            paths.len(),
            1,
            "Should find one path through intermediate node"
        );
        assert_eq!(
            paths[0].steps.len(),
            2,
            "Path should have 2 steps (A->B, B->C)"
        );
        assert_eq!(paths[0].steps[0].title(), "A to B");
        assert_eq!(paths[0].steps[1].title(), "B to C");
    }

    // TEST773: Tests find_paths_to_exact_target() returns empty when no path exists
    // Verifies that pathfinding returns no paths when target is unreachable
    #[test]
    fn test773_find_paths_returns_empty_when_no_path() {
        let mut graph = LiveCapFab::new();

        // Only add cap A->B, not B->C
        let cap1 = make_test_cap("media:a", "media:b", "step1", "A to B");
        graph.add_cap(&cap1);

        let source = MediaUrn::from_string("media:a").unwrap();
        let target = MediaUrn::from_string("media:c").unwrap();

        graph.set_bookends(&[source.clone()].into_iter().collect());

        let paths = graph.find_paths_to_exact_target(&source, &target, false, 5, 10).expect("the source is a file type");

        assert!(
            paths.is_empty(),
            "Should find no paths when target is unreachable"
        );
    }

    // TEST774: Tests get_reachable_targets() returns all reachable targets
    // Verifies that reachable targets include direct cap targets and
    // cardinality variants (list versions via Collect)
    #[test]
    fn test774_get_reachable_targets_finds_all_targets() {
        let mut graph = LiveCapFab::new();

        let cap1 = make_test_cap("media:a", "media:b", "step1", "A to B");
        let cap2 = make_test_cap("media:a", "media:d", "step3", "A to D");

        graph.add_cap(&cap1);
        graph.add_cap(&cap2);
        graph.set_bookends(&all_bookends(&[cap1.clone(), cap2.clone()]));

        let source = MediaUrn::from_string("media:a").unwrap();
        let targets = graph.get_reachable_targets(&source, false, 5).expect("the source is a file type").targets;

        let media_b = MediaUrn::from_string("media:b").unwrap();
        let media_d = MediaUrn::from_string("media:d").unwrap();
        let reaches = |needle: &MediaUrn| -> bool {
            targets
                .iter()
                .any(|t| t.media_def.is_equivalent(needle))
        };
        assert!(reaches(&media_b), "B should be reachable");
        assert!(reaches(&media_d), "D should be reachable");
        // Collect is not synthesized during reachability
        // traversal — see `get_outgoing_edges`. Cardinality
        // variants (e.g. `media:a;list`) therefore are NOT in
        // the reachability graph. The plan builder pairs
        // Collect with ForEach implicitly at execution time.
    }

    // TEST777: Tests type checking prevents using PDF-specific cap with PNG input
    // Verifies that media type compatibility is enforced during pathfinding
    #[test]
    fn test777_type_mismatch_pdf_cap_does_not_match_png_input() {
        let mut graph = LiveCapFab::new();

        // Only add PDF->text cap
        let pdf_to_text = make_test_cap(
            "media:document;ext=pdf",
            "media:enc=utf8",
            "pdf2text",
            "PDF to Text",
        );
        graph.add_cap(&pdf_to_text);

        // Try to find path from PNG (not PDF)
        let source = MediaUrn::from_string("media:ext=png;image").unwrap();
        let target = MediaUrn::from_string("media:enc=utf8").unwrap();

        graph.set_bookends(&[source.clone()].into_iter().collect());

        let paths = graph.find_paths_to_exact_target(&source, &target, false, 5, 10).expect("the source is a file type");

        assert!(
            paths.is_empty(),
            "Should NOT find path from PNG to text via PDF cap"
        );
    }

    // TEST778: Tests type checking prevents using PNG-specific cap with PDF input
    // Verifies that media type compatibility is enforced during pathfinding
    #[test]
    fn test778_type_mismatch_png_cap_does_not_match_pdf_input() {
        let mut graph = LiveCapFab::new();

        // Only add PNG->thumbnail cap
        let png_to_thumb = make_test_cap(
            "media:ext=png;image",
            "media:thumbnail",
            "png2thumb",
            "PNG to Thumbnail",
        );
        graph.add_cap(&png_to_thumb);

        // Try to find path from PDF (not PNG)
        let source = MediaUrn::from_string("media:document;ext=pdf").unwrap();
        let target = MediaUrn::from_string("media:thumbnail").unwrap();

        graph.set_bookends(&[source.clone()].into_iter().collect());

        let paths = graph.find_paths_to_exact_target(&source, &target, false, 5, 10).expect("the source is a file type");

        assert!(
            paths.is_empty(),
            "Should NOT find path from PDF to thumbnail via PNG cap"
        );
    }

    // TEST779: Tests get_reachable_targets() only returns targets reachable via type-compatible caps
    // Verifies that PNG and PDF inputs reach different cap targets (not each other's)
    #[test]
    fn test779_get_reachable_targets_respects_type_matching() {
        let mut graph = LiveCapFab::new();

        let pdf_to_text = make_test_cap(
            "media:document;ext=pdf",
            "media:enc=utf8",
            "pdf2text",
            "PDF to Text",
        );
        let png_to_thumb = make_test_cap(
            "media:ext=png;image",
            "media:thumbnail",
            "png2thumb",
            "PNG to Thumbnail",
        );

        graph.add_cap(&pdf_to_text);
        graph.add_cap(&png_to_thumb);
        graph.set_bookends(&all_bookends(&[pdf_to_text.clone(), png_to_thumb.clone()]));

        // PNG should reach thumbnail (cap target) but NOT text (PDF-only cap)
        let png_source = MediaUrn::from_string("media:ext=png;image").unwrap();
        let png_targets = graph.get_reachable_targets(&png_source, false, 5).expect("the source is a file type").targets;
        let media_thumbnail = MediaUrn::from_string("media:thumbnail").unwrap();
        let media_textable = MediaUrn::from_string("media:enc=utf8").unwrap();
        assert!(
            png_targets
                .iter()
                .any(|t| t.media_def.is_equivalent(&media_thumbnail)),
            "PNG should reach thumbnail"
        );
        assert!(
            !png_targets
                .iter()
                .any(|t| t.media_def.is_equivalent(&media_textable)),
            "PNG should NOT reach textable"
        );

        // PDF should reach text (cap target) but NOT thumbnail (PNG-only cap)
        let pdf_source = MediaUrn::from_string("media:document;ext=pdf").unwrap();
        let pdf_targets = graph.get_reachable_targets(&pdf_source, false, 5).expect("the source is a file type").targets;
        assert!(
            pdf_targets
                .iter()
                .any(|t| t.media_def.is_equivalent(&media_textable)),
            "PDF should reach textable"
        );
        assert!(
            !pdf_targets
                .iter()
                .any(|t| t.media_def.is_equivalent(&media_thumbnail)),
            "PDF should NOT reach thumbnail"
        );
    }

    // TEST781: Tests find_paths_to_exact_target() enforces type compatibility across multi-step chains
    // Verifies that paths are only found when all intermediate types are compatible
    #[test]
    fn test781_find_paths_respects_type_chain() {
        let mut graph = LiveCapFab::new();

        let resize_png = make_test_cap(
            "media:ext=png;image",
            "media:resized-png",
            "resize",
            "Resize PNG",
        );
        let to_thumb = make_test_cap(
            "media:resized-png",
            "media:thumbnail",
            "thumb",
            "To Thumbnail",
        );

        graph.add_cap(&resize_png);
        graph.add_cap(&to_thumb);

        // PNG should find path through resized-png to thumbnail
        let png_source = MediaUrn::from_string("media:ext=png;image").unwrap();
        let thumb_target = MediaUrn::from_string("media:thumbnail").unwrap();
        let pdf_source = MediaUrn::from_string("media:document;ext=pdf").unwrap();
        graph.set_bookends(&[png_source.clone(), pdf_source.clone(), thumb_target.clone()].into_iter().collect());
        let png_paths = graph.find_paths_to_exact_target(&png_source, &thumb_target, false, 5, 10).expect("the source is a file type");
        assert_eq!(
            png_paths.len(),
            1,
            "Should find 1 path from PNG to thumbnail"
        );
        assert_eq!(png_paths[0].steps.len(), 2, "Path should have 2 steps");

        // PDF should NOT find path to thumbnail (no PDF->resized-png cap)
        let pdf_paths = graph.find_paths_to_exact_target(&pdf_source, &thumb_target, false, 5, 10).expect("the source is a file type");
        assert!(
            pdf_paths.is_empty(),
            "Should find NO paths from PDF to thumbnail (type mismatch)"
        );
    }

    // TEST788: ForEach is only synthesized when is_sequence=true
    // With scalar input (is_sequence=false), disbind output goes directly to choose
    // since media:enc=utf8;page conforms to media:enc=utf8.
    // With sequence input (is_sequence=true), ForEach splits the sequence so each
    // item can be processed by disbind individually, then choose.
    #[test]
    fn test788_foreach_only_with_sequence_input() {
        let mut graph = LiveCapFab::new();

        let disbind = make_test_cap(
            "media:document;ext=pdf",
            "media:enc=utf8;page",
            "disbind",
            "Disbind PDF",
        );

        let choose = make_test_cap(
            "media:enc=utf8",
            "media:decision;enc=utf8;fmt=json;record",
            "choose",
            "Make a Decision",
        );

        let __caps = &[disbind, choose];

        graph.sync_from_caps(__caps, &all_bookends(__caps));
        assert_eq!(
            graph.edges.len(),
            2,
            "Graph should contain exactly 2 Cap edges"
        );

        let source = MediaUrn::from_string("media:document;ext=pdf").unwrap();
        let target = MediaUrn::from_string("media:decision;enc=utf8;fmt=json;record").unwrap();

        // Scalar input: no ForEach, direct path disbind → choose
        let scalar_paths = graph.find_paths_to_exact_target(&source, &target, false, 10, 20).expect("the source is a file type");
        let has_foreach_scalar = scalar_paths.iter().any(|p| {
            p.steps
                .iter()
                .any(|s| matches!(s.step_type, StrandStepType::ForEach { .. }))
        });
        assert!(
            !has_foreach_scalar,
            "Scalar input should NOT produce ForEach"
        );
        assert!(
            !scalar_paths.is_empty(),
            "Should find direct path disbind → choose"
        );

        // Sequence input: ForEach should appear
        let seq_paths = graph.find_paths_to_exact_target(&source, &target, true, 10, 20).expect("the source is a file type");
        let has_foreach_seq = seq_paths.iter().any(|p| {
            p.steps
                .iter()
                .any(|s| matches!(s.step_type, StrandStepType::ForEach { .. }))
        });
        assert!(
            has_foreach_seq,
            "Sequence input should produce ForEach step"
        );
    }

    // TEST791: Tests sync_from_cap_urns actually adds edges
    #[tokio::test]
    async fn test791_sync_from_cap_urns_adds_edges() {
        use crate::FabricRegistry;
        use std::sync::Arc;

        // Create a registry with test caps
        let registry = FabricRegistry::new_for_test();
        let disbind = make_test_cap(
            "media:document;ext=pdf",
            "media:enc=utf8;page",
            "disbind",
            "Disbind PDF",
        );
        let choose = make_test_cap(
            "media:enc=utf8",
            "media:decision;enc=utf8;fmt=json;record",
            "choose",
            "Make a Decision",
        );
        registry.add_caps_to_cache(vec![disbind.clone(), choose.clone()]).expect("the registry cache holds the test caps");

        // Create cap URN strings as cartridges would report them
        let cap_urns: Vec<String> = vec![disbind.urn.to_string(), choose.urn.to_string()];

        let mut graph = LiveCapFab::new();
        graph
            .sync_from_cap_urns(&cap_urns, &Arc::new(registry))
            .await;

        // Should have exactly 2 Cap edges (no pre-computed cardinality edges)
        assert_eq!(
            graph.edges.len(),
            2,
            "Should have exactly 2 Cap edges, got {}",
            graph.edges.len()
        );
    }

    // TEST12672: a rebuild of the graph says what it made of the caps it was
    // given — how many are edges now, how many were identity, how many it left
    // out. The three counts were computed and discarded, so a search that
    // found one path could not be told from a graph that held one cap.
    #[tokio::test]
    async fn test12672_a_rebuild_says_what_it_kept_and_what_it_left_out() {
        let registry = FabricRegistry::new_for_test();
        let disbind = make_test_cap("media:document;ext=pdf", "media:enc=utf8;page", "disbind", "Disbind PDF");
        let choose = make_test_cap("media:enc=utf8", "media:decision;enc=utf8;fmt=json;record", "choose", "Make a Decision");
        let unknown = make_test_cap("media:ext=wav", "media:enc=utf8", "transcribe", "Transcribe");
        // Only two of the three are in the registry: the third is advertised
        // by a cartridge and has no definition cached.
        registry.add_caps_to_cache(vec![disbind.clone(), choose.clone()]).expect("the registry cache holds the test caps");
        let advertised: Vec<String> = vec![
            disbind.urn.to_string(),
            crate::standard::caps::identity_urn().to_string(),
            unknown.urn.to_string(),
            choose.urn.to_string(),
            "not a cap urn at all".to_string(),
        ];
        let mut graph = LiveCapFab::new();
        let outcome = graph.sync_from_cap_urns(&advertised, &Arc::new(registry)).await;

        assert_eq!(
            outcome,
            SyncOutcome { advertised: 5, in_the_graph: 2, identity: 1, dropped: 2, file_types_unavailable: None },
            "two edges, the identity cap, and two left out: one with no definition, one that is not a URN"
        );
        assert_eq!(graph.edges.len(), outcome.in_the_graph, "what it says is in the graph is what is in it");
    }

    // TEST7434: a rebuild fetches every advertised cap's definition the
    // cache does not hold before it builds the graph, and the fetch writes it
    // to the cache: the graph holds the cap, its cache file is there for the
    // next run, and a cap the manifest defines no definition of is dropped.
    #[tokio::test]
    async fn test7434_a_rebuild_fetches_and_caches_the_definitions_it_lacks() {
        use crate::cap::definition::{ArgSource, CapArg, CapOutput};
        use crate::fabric::stub_registry::{Answer, StubRegistry};
        const INPUT: &str = "media:enc=utf8;fetch-7434-in";
        const OUTPUT: &str = "media:enc=utf8;fetch-7434-out";
        let cap_urn = CapUrn::from_string(&format!(r#"cap:fetch-7434;in="{INPUT}";out="{OUTPUT}""#)).unwrap();
        let unknown = CapUrn::from_string(&format!(r#"cap:unknown-7434;in="{INPUT}";out="{OUTPUT}""#)).unwrap();
        let mut cap = Cap::new(cap_urn.clone(), "Fetched".to_string(), vec!["fetched-7434".to_string()]);
        cap.args.push(CapArg::new(INPUT, "input", true, vec![ArgSource::Stdin { stdin: INPUT.to_string() }]));
        cap.outputs = vec![CapOutput::new(OUTPUT, "output", "the output")];
        cap.version = 1;
        let body = serde_json::to_vec(&cap).unwrap();
        let path = {
            let url = crate::fabric::registry::layout_locations("http://stub").definition(
                "caps",
                &crate::fabric::cache::key_hash(&cap_urn.to_string()),
                1,
            );
            url.strip_prefix("http://stub").unwrap().to_string()
        };
        let stub = StubRegistry::start(move |asked| match asked == path {
            true => Answer::Body(body.clone()),
            false => Answer::Status(404),
        })
        .await;
        let registry = Arc::new(FabricRegistry::new_for_test_with_config(
            crate::fabric::registry::RegistryConfig::new().with_anchor(stub.anchor.clone()),
        ));
        for media in [INPUT, OUTPUT] {
            registry
                .insert_cached_media_def_for_test(crate::fabric::registry::StoredMediaDef {
                    dims: Vec::new(),
                    version: 0,
                    urn: media.to_string(),
                    media_type: "text/plain".to_string(),
                    title: media.to_string(),
                    profile_uri: None,
                    schema: None,
                    description: None,
                    documentation: None,
                    validation: None,
                    metadata: None,
                    extensions: Vec::new(),
                })
                .expect("the registry cache holds the test media def");
        }
        registry.list_cap_in_manifest_for_test(&cap_urn.to_string(), 1).expect("the manifest names the cap");
        let cache_file = crate::fabric::cache::entry_path(registry.cache_dir(), "caps", &cap_urn.to_string(), 1);
        let _ = std::fs::remove_file(&cache_file);

        let mut graph = LiveCapFab::new();
        let advertised = vec![
            crate::standard::caps::identity_urn().to_string(),
            cap_urn.to_string(),
            unknown.to_string(),
        ];
        let outcome = graph.sync_from_cap_urns(&advertised, &registry).await;
        assert_eq!(
            (outcome.in_the_graph, outcome.identity, outcome.dropped),
            (1, 1, 1),
            "the fetched cap is in the graph, the one the manifest does not define is dropped"
        );
        assert_eq!(graph.edges.len(), 1);
        assert!(cache_file.is_file(), "the fetched definition is in the cache for the next run: {}", cache_file.display());
        let _ = std::fs::remove_file(&cache_file);
    }

    // TEST7439: a route ends on a live output's content when what it gives
    // is wholly inside that content and arrives as a sequence: a CSV file's
    // JSON records, a sequence, reach the live output taking JSON records,
    // marked as feeding it, with no file type; JSON that may be anything
    // (not wholly records) does not; one record, not a sequence, does not.
    #[test]
    fn test7439_a_route_ends_on_a_live_outputs_content_as_a_sequence() {
        const CSV: &str = "media:enc=utf8;ext=csv;fmt=csv;list;record";
        const RECORD: &str = "media:enc=utf8;fmt=json;record";
        const ANY_JSON: &str = "media:enc=utf8;fmt=json";
        const ONE: &str = "media:enc=utf8;fmt=json;one-record;record";
        let sequence_of = |mut cap: Cap| {
            cap.outputs = vec![crate::cap::definition::CapOutput::new(cap.urn.out_spec().to_string(), "output", "o".to_string())];
            cap.outputs[0].is_sequence = true;
            cap
        };
        let mut graph = LiveCapFab::new();
        graph.add_cap(&sequence_of(make_test_cap(CSV, RECORD, "rows", "Rows")));
        graph.add_cap(&sequence_of(make_test_cap(CSV, ANY_JSON, "jsonify", "Jsonify")));
        graph.add_cap(&make_test_cap_with_arg(CSV, ONE, "first-row", "First row"));
        let csv = MediaUrn::from_string(CSV).unwrap();
        graph.set_bookends(&HashSet::from([csv.clone()]));
        let socket = MediaUrn::from_string("media:live;socket").unwrap();
        graph.set_live_outputs(&[(socket.clone(), MediaUrn::from_string(RECORD).unwrap())]);

        let targets = graph.get_reachable_targets(&csv, false, 4).expect("a CSV file is a source").targets;
        let fed: Vec<(String, Option<String>, usize)> = targets
            .iter()
            .map(|t| (t.media_def.to_string(), t.output.as_ref().map(|o| o.to_string()), t.bookends.len()))
            .collect();
        assert_eq!(
            fed,
            vec![(MediaUrn::from_string(RECORD).unwrap().to_string(), Some(socket.to_string()), 0)],
            "only the records, a sequence, end on the output"
        );
        assert!(graph.arrives(&MediaUrn::from_string(RECORD).unwrap(), true, &MediaUrn::from_string(RECORD).unwrap()));
        assert!(
            !graph.arrives(&MediaUrn::from_string(RECORD).unwrap(), false, &MediaUrn::from_string(RECORD).unwrap()),
            "one value does not end on a live output"
        );
        assert!(!graph.arrives(&MediaUrn::from_string(ANY_JSON).unwrap(), true, &MediaUrn::from_string(ANY_JSON).unwrap()));
        // A target naming the output is its content, reached only by a route
        // ending on it.
        assert!(graph.arrives(&MediaUrn::from_string(RECORD).unwrap(), true, &socket));
        assert!(!graph.arrives(&MediaUrn::from_string(RECORD).unwrap(), false, &socket));
        assert!(!graph.arrives(&csv, true, &socket), "a file type is no route to the output");
        let routes = graph.find_paths_to_exact_target(&csv, &socket, false, 4, 10).expect("a CSV file is a source");
        assert_eq!(routes.len(), 1, "the records route, and only it, reaches the output");
    }

    /// A graph where a WAV file becomes a transcript, a named record no file
    /// type is, given as a sequence of one per window when `windows`; a JSON
    /// record and any JSON are saved as `.json` files.
    fn transcript_graph(windows: bool) -> LiveCapFab {
        const RECORD_FILE: &str = "media:enc=utf8;ext=json;fmt=json;record";
        let mut transcribe = make_test_cap("media:audio;ext=wav", TRANSCRIPT, "transcribe", "Transcribe");
        transcribe.outputs = vec![crate::cap::definition::CapOutput::new(TRANSCRIPT.to_string(), "output", "o".to_string())];
        transcribe.outputs[0].is_sequence = windows;
        let caps = [
            make_test_cap("media:audio;ext=mp3", "media:audio;ext=wav", "decode", "Decode"),
            transcribe,
            make_test_cap("media:enc=utf8;fmt=json;!ext", "media:enc=utf8;ext=json;fmt=json;?list;?record", "save-any", "Save as JSON"),
            make_test_cap("media:enc=utf8;fmt=json;!list;record;!ext", RECORD_FILE, "save-record", "Save as JSON Record"),
            make_test_cap("media:enc=utf8;fmt=json;record", "media:enc=utf8;fmt=json;note;record", "annotate", "Annotate"),
        ];
        let files = [
            "media:audio;ext=mp3",
            "media:audio;ext=wav",
            "media:enc=utf8;ext=json;fmt=json",
            "media:enc=utf8;ext=json;fmt=json;list",
            RECORD_FILE,
            "media:enc=utf8;ext=json;fmt=json;list;record",
        ];
        let mut graph = LiveCapFab::new();
        graph.sync_from_caps(&caps, &files.iter().map(|f| MediaUrn::from_string(f).unwrap()).collect());
        graph
    }
    const TRANSCRIPT: &str = "media:enc=utf8;fmt=json;record;transcript";

    fn titles(routes: &[Strand]) -> Vec<String> {
        routes.iter().map(|r| r.steps.iter().map(|s| s.title()).collect::<Vec<_>>().join(" > ")).collect()
    }

    // TEST7495: A target no file type is inside, a transcript, is reached by
    // the route that saves one: from a WAV and an MP3 file, the transcription,
    // then the save of a JSON record first and of any JSON after, one value or
    // each of a sequence; a cap between the transcript and its save gives
    // another value, and is no route to the transcript
    #[test]
    fn test7495_a_named_record_is_reached_by_saving_it() {
        let transcript = MediaUrn::from_string(TRANSCRIPT).unwrap();
        for (windows, each) in [(false, ""), (true, "ForEach > ")] {
            let graph = transcript_graph(windows);
            for (source, before) in [("media:audio;ext=wav", ""), ("media:audio;ext=mp3", "Decode > ")] {
                let source = MediaUrn::from_string(source).unwrap();
                let routes = graph.find_paths_to_exact_target(&source, &transcript, false, 6, 50).expect("a file type");
                let expected: Vec<String> = ["Save as JSON Record", "Save as JSON"]
                    .iter()
                    .map(|save| format!("{before}Transcribe > {each}{save}"))
                    .collect();
                assert_eq!(titles(&routes), expected, "from {source}");
                for route in &routes {
                    assert!(graph.is_bookend(&route.target_media_urn), "the route gives a file: {}", route.target_media_urn);
                    assert!(graph.route_answer(route, &transcript).is_equivalent(&transcript));
                }
            }
        }
    }

    // TEST7496: A target some file type is inside gains nothing from what a
    // route saves: a record is reached by the record save and not by the
    // generic one, whose file may be a list; and what a source can become
    // lists files, never the transcript
    #[test]
    fn test7496_a_target_a_file_type_is_inside_is_reached_as_before() {
        let graph = transcript_graph(false);
        let wav = MediaUrn::from_string("media:audio;ext=wav").unwrap();
        for target in ["media:record", "media:enc=utf8;fmt=json;record"] {
            let target = MediaUrn::from_string(target).unwrap();
            let routes = graph.find_paths_to_exact_target(&wav, &target, false, 6, 50).expect("a file type");
            assert!(!routes.is_empty());
            for route in &routes {
                assert!(route.target_media_urn.satisfies(&target), "{} gives {}", route.description, route.target_media_urn);
            }
        }
        let targets = graph.get_reachable_targets(&wav, false, 6).expect("a file type").targets;
        assert!(!targets.is_empty());
        assert!(targets.iter().all(|t| !t.bookends.is_empty()), "only files are listed");
    }

    const PAGED: &str = "media:document;ext=pdf";
    const PROSE: &str = "media:enc=utf8;text=prose";
    const PROSE_FILE: &str = "media:enc=utf8;ext=txt;text=prose";

    /// A document taken apart into pages of prose, prose joined, text of any
    /// kind joined into prose, prose summed up, and prose written from a prompt,
    /// which says so when `marked`.
    fn paged_graph(marked: bool) -> LiveCapFab {
        let mut take_pages = make_test_cap(PAGED, PROSE_FILE, "take-pages", "Pages");
        take_pages.outputs = vec![crate::cap::definition::CapOutput::new(PROSE_FILE.to_string(), "output", "o".to_string())];
        take_pages.outputs[0].is_sequence = true;
        let mut join = make_test_cap(PROSE, PROSE_FILE, "join", "Join");
        join.args[0].is_sequence = true;
        let mut join_pdfs = make_test_cap(PAGED, PAGED, "merge", "Merge");
        join_pdfs.args[0].is_sequence = true;
        let mut write = make_test_cap(PROSE, PROSE_FILE, "write", "Write");
        if marked {
            write.metadata.insert("main_input".to_string(), "instruction".to_string());
        }
        let caps = [take_pages, join, join_pdfs, make_test_cap(PROSE, PROSE_FILE, "sum-up", "Sum Up"), write];
        let mut graph = LiveCapFab::new();
        graph.sync_from_caps(&caps, &[PAGED, PROSE_FILE].iter().map(|f| MediaUrn::from_string(f).unwrap()).collect());
        graph
    }

    fn routes_to_prose(graph: &LiveCapFab, source: &str, is_sequence: bool) -> Vec<String> {
        let source = MediaUrn::from_string(source).unwrap();
        titles(&graph.find_paths_to_exact_target(&source, &MediaUrn::from_string(PROSE_FILE).unwrap(), is_sequence, 6, 50).expect("a file type"))
    }

    /// TEST7497: One result for the whole of what was given comes before one for
    /// each part: a document's text, then the text of each page, then the summary of
    /// the document, then a summary of each page. Several documents are each taken
    /// whole.
    #[test]
    fn test7497_the_whole_comes_before_its_parts() {
        let graph = paged_graph(true);
        assert_eq!(
            routes_to_prose(&graph, PAGED, false),
            ["Pages > Join", "Pages", "Pages > Join > Sum Up", "Pages > ForEach > Sum Up"]
        );
        let each = routes_to_prose(&graph, PAGED, true);
        assert_eq!(each[..2], ["ForEach > Pages > Join", "ForEach > Pages"]);
    }

    /// TEST7498: A route may end with one step that keeps the type and count in
    /// hand, making something else of the same form: a text's summary is a text.
    /// Nothing follows it, no route uses a cap twice, and a leg to a node the plan
    /// goes on from has no such step.
    #[test]
    fn test7498_a_last_step_may_keep_the_type_in_hand() {
        let graph = paged_graph(true);
        assert_eq!(routes_to_prose(&graph, PROSE_FILE, false), ["Sum Up"]);
        for route in routes_to_prose(&graph, PAGED, true) {
            assert!(route.matches("Join").count() <= 1 && route.matches("Sum Up").count() <= 1, "{route}");
            assert!(!route.contains("Sum Up >"), "{route}");
        }
        let prose = MediaUrn::from_string(PROSE_FILE).unwrap();
        assert!(graph.paths_to_target(&prose, &prose, false, 6, 50, None, RouteEnd::Leg).is_empty());
    }

    /// TEST7499: A cap that takes several values and gives one inside what it takes
    /// is no step where there is one value alone, in the routes to a target and in
    /// what a source can become; the parts a step made of it are joined, and so are
    /// the values given together.
    #[test]
    fn test7499_one_value_is_not_joined() {
        let mut graph = LiveCapFab::new();
        let mut join = make_test_cap("media:enc=utf8", PROSE_FILE, "join-any", "Join Any");
        join.args[0].is_sequence = true;
        let table = "media:enc=utf8;ext=csv;fmt=csv";
        graph.sync_from_caps(&[join], &[table, PROSE_FILE].iter().map(|f| MediaUrn::from_string(f).unwrap()).collect());
        assert_eq!(routes_to_prose(&graph, table, false), Vec::<String>::new());
        assert_eq!(routes_to_prose(&graph, table, true), ["Join Any"]);
        let table = MediaUrn::from_string(table).unwrap();
        assert!(graph.get_reachable_targets(&table, false, 4).expect("a file type").targets.is_empty());
        assert_eq!(graph.get_reachable_targets(&table, true, 4).expect("a file type").targets.len(), 1);
        assert_eq!(routes_to_prose(&paged_graph(true), PAGED, false)[0], "Pages > Join");
    }

    /// TEST7500: A cap whose definition says that its main input is an instruction
    /// is in no route the planner finds; one that says nothing is.
    #[test]
    fn test7500_a_cap_given_an_instruction_is_no_step_of_the_planner() {
        assert!(!routes_to_prose(&paged_graph(true), PROSE_FILE, false).contains(&"Write".to_string()));
        assert!(routes_to_prose(&paged_graph(false), PROSE_FILE, false).contains(&"Write".to_string()));
    }

    // TEST8583: A leg goes on to another cap, so it ends at the transcript
    // itself and is not saved on the way
    #[test]
    fn test8583_a_leg_is_not_saved_on_the_way() {
        let graph = transcript_graph(false);
        let wav = MediaUrn::from_string("media:audio;ext=wav").unwrap();
        let transcript = MediaUrn::from_string(TRANSCRIPT).unwrap();
        let legs = graph.paths_to_target(&wav, &transcript, false, 6, 50, None, RouteEnd::Leg);
        assert_eq!(titles(&legs), ["Transcribe"]);
    }

    // TEST790: Tests identity_urn is specific and doesn't match everything
    #[test]
    fn test790_identity_urn_is_specific() {
        let identity = crate::standard::caps::identity_urn();

        // The identity URN should have wildcard in/out specs (media:)
        assert_eq!(identity.in_spec(), "media:");
        assert_eq!(identity.out_spec(), "media:");

        // A specific cap should NOT be equivalent to identity
        let specific_cap = crate::CapUrn::from_string(
            r#"cap:disbind;in="media:document;ext=pdf";out="media:disbound-page;enc=utf8""#,
        )
        .unwrap();

        assert!(
            !specific_cap.is_equivalent(&identity),
            "A specific disbind cap should NOT be equivalent to identity"
        );
    }

    // TEST789: Tests that caps loaded from JSON have correct in_spec/out_spec
    #[test]
    fn test789_cap_from_json_has_valid_specs() {
        let json = r#"{
            "urn": "cap:disbind;in=\"media:document;ext=pdf\";out=\"media:disbound-page;enc=utf8\"",
            "aliases": ["disbind"],
            "title": "Disbind PDF",
            "args": [],
            "output": null
        }"#;

        let cap: crate::Cap = serde_json::from_str(json).expect("Failed to parse cap JSON");

        let in_spec = cap.urn.in_spec();
        let out_spec = cap.urn.out_spec();

        assert!(!in_spec.is_empty(), "in_spec should not be empty");
        assert!(!out_spec.is_empty(), "out_spec should not be empty");
        assert_eq!(in_spec, "media:document;ext=pdf");
        assert!(
            out_spec.contains("disbound-page"),
            "out_spec should contain disbound-page: {}",
            out_spec
        );
    }

    // TEST787: Tests find_paths_to_exact_target() sorts paths by length, preferring shorter ones
    // Verifies that among multiple paths, the shortest is ranked first
    #[test]
    fn test787_find_paths_sorting_prefers_shorter() {
        let mut graph = LiveCapFab::new();

        // Direct path: format-a -> format-c
        let direct = make_test_cap("media:format-a", "media:format-c", "direct", "Direct");
        // Indirect path: format-a -> format-b -> format-c
        let step1 = make_test_cap("media:format-a", "media:format-b", "step1", "Step 1");
        let step2 = make_test_cap("media:format-b", "media:format-c", "step2", "Step 2");

        graph.add_cap(&direct);
        graph.add_cap(&step1);
        graph.add_cap(&step2);

        let source = MediaUrn::from_string("media:format-a").unwrap();
        let target = MediaUrn::from_string("media:format-c").unwrap();

        graph.set_bookends(&[source.clone(), target.clone()].into_iter().collect());

        let paths = graph.find_paths_to_exact_target(&source, &target, false, 5, 10).expect("the source is a file type");

        assert!(
            paths.len() >= 2,
            "Should find at least 2 paths (got {})",
            paths.len()
        );
        assert_eq!(
            paths[0].steps.len(),
            1,
            "Shortest path should be first (1 step)"
        );
        assert_eq!(paths[0].steps[0].title(), "Direct");
    }

    // TEST7271: Among paths with as many cap steps, the one whose steps' specificities sum higher comes first, whatever order the caps were added in
    #[test]
    fn test7271_paths_of_as_many_steps_are_ordered_by_specificity() {
        let general = make_tagged_test_cap("media:format-a", "media:format-c", &[("convert", Constraint::present())], "Convert");
        let specific = make_tagged_test_cap(
            "media:format-a",
            "media:format-c",
            &[("convert", Constraint::present()), ("fast", Constraint::present())],
            "Convert fast",
        );
        assert!(specific.urn.specificity() > general.urn.specificity());

        let source = MediaUrn::from_string("media:format-a").unwrap();
        let target = MediaUrn::from_string("media:format-c").unwrap();
        for caps in [[&general, &specific], [&specific, &general]] {
            let mut graph = LiveCapFab::new();
            for cap in caps {
                graph.add_cap(cap);
            }
            graph.set_bookends(&[source.clone(), target.clone()].into_iter().collect());
            let paths = graph.find_paths_to_exact_target(&source, &target, false, 5, 10).expect("the source is a file type");
            assert_eq!(paths.len(), 2, "one path through each cap");
            assert!(
                paths[0].steps[0].cap_urn().expect("a cap step").is_equivalent(&specific.urn),
                "the convert;fast path comes first, got {}",
                paths[0].steps[0].cap_urn().unwrap()
            );
        }
    }

    // TEST7272: Paths equal in cap steps and specificity are ordered by their cap URNs' structure, not by their text or titles
    #[test]
    fn test7272_equal_paths_are_ordered_structurally_not_by_text() {
        // Structurally the tag key `a` comes before `a-x`. As text,
        // `cap:a-x=c;…` sorts before `cap:a=b;…` ('-' < '='), and by
        // title "Alpha" sorts before "Zed": either would put the other path
        // first.
        let zed = make_tagged_test_cap("media:format-a", "media:format-c", &[("a", Constraint::exact("b"))], "Zed");
        let alpha = make_tagged_test_cap("media:format-a", "media:format-c", &[("a-x", Constraint::exact("c"))], "Alpha");
        assert_eq!(zed.urn.specificity(), alpha.urn.specificity());

        let source = MediaUrn::from_string("media:format-a").unwrap();
        let target = MediaUrn::from_string("media:format-c").unwrap();
        for caps in [[&zed, &alpha], [&alpha, &zed]] {
            let mut graph = LiveCapFab::new();
            for cap in caps {
                graph.add_cap(cap);
            }
            graph.set_bookends(&[source.clone(), target.clone()].into_iter().collect());
            let paths = graph.find_paths_to_exact_target(&source, &target, false, 5, 10).expect("the source is a file type");
            assert_eq!(paths.len(), 2, "one path through each cap");
            assert_eq!(paths[0].steps[0].title(), "Zed");
            assert_eq!(paths[1].steps[0].title(), "Alpha");
        }
    }

    // TEST1110: Strand serializes to JSON and deserializes back preserving all step types
    #[test]
    fn test1110_strand_round_trips_through_serde_without_losing_step_types() {
        let strand = Strand {
            steps: vec![
                StrandStep::new(
                    StrandStepType::Cap {
                        cap_urn: CapUrn::from_string(
                            r#"cap:disbind;in="media:document;ext=pdf";out="media:enc=utf8;page""#,
                        )
                        .unwrap(),
                        title: "Disbind PDF Into Pages".to_string(),
                        specificity: 4,
                        input_is_sequence: false,
                        output_is_sequence: true,
                        output_urn: None,
                        inputs: vec![CapInput {
                            arg_urn: MediaUrn::from_string("media:document;ext=pdf").unwrap(),
                            source: ArgSourceRef::StrandInput,
                        }],
                    },
                    MediaUrn::from_string("media:document;ext=pdf").unwrap(),
                    MediaUrn::from_string("media:enc=utf8;page").unwrap(),
                ),
                StrandStep::new(
                    StrandStepType::ForEach {
                        media_def: MediaUrn::from_string("media:enc=utf8;page").unwrap(),
                    },
                    MediaUrn::from_string("media:enc=utf8;page").unwrap(),
                    MediaUrn::from_string("media:enc=utf8;page").unwrap(),
                ),
            ],
            source_media_urn: MediaUrn::from_string("media:document;ext=pdf").unwrap(),
            target_media_urn: MediaUrn::from_string("media:enc=utf8;page").unwrap(),
            total_steps: 2,
            cap_step_count: 1,
            description: "Transform PDF into text pages".to_string(),
        };

        let json = serde_json::to_string(&strand).expect("strand should serialize");
        let recovered: Strand = serde_json::from_str(&json).expect("strand should deserialize");
        // The stable per-step token_id must survive the serde round-trip verbatim —
        // it's the identity the run's live updates key off, so losing/regenerating
        // it would silently break update→element routing.
        assert_eq!(recovered.steps.len(), strand.steps.len());
        for (orig, got) in strand.steps.iter().zip(recovered.steps.iter()) {
            assert_eq!(
                orig.token_id, got.token_id,
                "token_id must round-trip unchanged"
            );
        }
        assert_ne!(
            strand.steps[0].token_id, strand.steps[1].token_id,
            "distinct steps get distinct token_ids",
        );

        let expected_source = MediaUrn::from_string("media:document;ext=pdf").unwrap();
        let expected_target = MediaUrn::from_string("media:enc=utf8;page").unwrap();
        assert!(
            recovered
                .source_media_urn
                .is_equivalent(&expected_source),
            "source_media_urn must round-trip structurally as media:document;ext=pdf"
        );
        assert!(
            recovered
                .target_media_urn
                .is_equivalent(&expected_target),
            "target_media_urn must round-trip structurally as media:enc=utf8;page"
        );
        assert_eq!(recovered.steps.len(), 2);
        assert!(matches!(
            recovered.steps[0].step_type,
            StrandStepType::Cap { .. }
        ));
        assert!(matches!(
            recovered.steps[1].step_type,
            StrandStepType::ForEach { .. }
        ));
    }

    // TEST1111: ForEach works for user-provided list sources not in the graph.
    // This is the original bug — media:enc=utf8;ext=txt;list;text=prose is a user import source,
    // not a cap output. Previously, no ForEach edge existed for it because
    // insert_cardinality_transitions() only pre-computed edges for cap outputs.
    // With dynamic synthesis, ForEach is available for ANY list source.
    #[test]
    fn test1111_foreach_for_user_provided_list_source() {
        let mut graph = LiveCapFab::new();

        // Cap: text → decision (accepts singular enc=utf8)
        let make_decision = make_test_cap(
            "media:enc=utf8",
            "media:decision;enc=utf8;fmt=json;record",
            "make-decision",
            "Make Decision",
        );
        // Source is a user-provided list that no cap outputs
        let source = MediaUrn::from_string("media:enc=utf8;ext=txt;list;text=prose").unwrap();
        let __caps = &[make_decision];
        let mut bookends = all_bookends(__caps);
        bookends.insert(source.clone());
        graph.sync_from_caps(__caps, &bookends);
        let target = MediaUrn::from_string("media:decision;enc=utf8;fmt=json;record").unwrap();

        // User provides multiple files → is_sequence=true
        let paths = graph.find_paths_to_exact_target(&source, &target, true, 10, 20).expect("the source is a file type");

        // Expected path: ForEach → make_decision
        // ForEach iterates over items, make_decision accepts media:enc=utf8
        let path = paths.iter().find(|p| {
            p.steps.len() == 2
                && matches!(p.steps[0].step_type, StrandStepType::ForEach { .. })
                && matches!(p.steps[1].step_type, StrandStepType::Cap { .. })
        });

        assert!(
            path.is_some(),
            "Should find path: ForEach → make_decision. \
             User-provided list source media:enc=utf8;ext=txt;list;text=prose must be iterable. \
             Found {} paths: {:?}",
            paths.len(),
            paths.iter().map(|p| &p.description).collect::<Vec<_>>()
        );

        let path = path.unwrap();
        // Verify the ForEach step correctly derives item type from list source
        if let StrandStepType::ForEach { media_def } = &path.steps[0].step_type {
            // ForEach doesn't change the media URN — same type, different shape (is_sequence)
            assert!(
                media_def.is_equivalent(&source),
                "ForEach media_def should be the same as source"
            );
        }
    }

    // TEST1112: Collect is not synthesized during path finding.
    // Reaching a list target type requires the cap itself to output a list type.
    #[test]
    fn test1112_no_collect_in_path_finding() {
        let mut graph = LiveCapFab::new();

        let summarize = make_test_cap(
            "media:enc=utf8",
            "media:enc=utf8;summary",
            "summarize",
            "Summarize",
        );
        let __caps = &[summarize];
        graph.sync_from_caps(__caps, &all_bookends(__caps));

        let source = MediaUrn::from_string("media:enc=utf8").unwrap();
        // enc=utf8;list;summary is a different semantic type — can't reach it
        // without a cap that outputs it or a Collect step (not synthesized)
        let target = MediaUrn::from_string("media:enc=utf8;list;summary").unwrap();

        let paths = graph.find_paths_to_exact_target(&source, &target, false, 10, 20).expect("the source is a file type");
        assert!(
            paths.is_empty(),
            "Should NOT find path to list type without a cap that produces it"
        );
    }

    // TEST1113: Multi-cap path without Collect — Collect is not synthesized
    #[test]
    fn test1113_multi_cap_path_no_collect() {
        let mut graph = LiveCapFab::new();

        let disbind = make_test_cap(
            "media:document;ext=pdf",
            "media:enc=utf8;page",
            "disbind",
            "Disbind PDF",
        );
        let summarize = make_test_cap(
            "media:enc=utf8;page",
            "media:enc=utf8;summary",
            "summarize",
            "Summarize Page",
        );
        let __caps = &[disbind, summarize];
        graph.sync_from_caps(__caps, &all_bookends(__caps));

        // Scalar path: pdf → disbind → enc=utf8;page → summarize → enc=utf8;summary
        let source = MediaUrn::from_string("media:document;ext=pdf").unwrap();
        let target = MediaUrn::from_string("media:enc=utf8;summary").unwrap();

        let paths = graph.find_paths_to_exact_target(&source, &target, false, 10, 20).expect("the source is a file type");
        assert!(!paths.is_empty(), "Should find direct cap path");
        assert_eq!(paths[0].cap_step_count, 2, "Should have 2 cap steps");
    }

    // TEST1114: Graph stores only Cap edges after sync
    #[test]
    fn test1114_graph_stores_only_cap_edges() {
        let mut graph = LiveCapFab::new();

        let caps = vec![
            make_test_cap(
                "media:document;ext=pdf",
                "media:enc=utf8;page",
                "disbind",
                "Disbind",
            ),
            make_test_cap(
                "media:enc=utf8;page",
                "media:enc=utf8;summary",
                "summarize",
                "Summarize",
            ),
            make_test_cap(
                "media:enc=utf8",
                "media:decision;enc=utf8;fmt=json;record",
                "decide",
                "Decide",
            ),
        ];

        let __caps = &caps;

        graph.sync_from_caps(__caps, &all_bookends(__caps));

        // All stored edges must be Cap edges
        assert_eq!(graph.edges.len(), 3, "Should have exactly 3 Cap edges");
        for edge in &graph.edges {
            assert!(
                edge.is_cap(),
                "Stored edge {:?} should be a Cap edge, not a cardinality transition",
                edge.edge_type
            );
        }
    }

    // TEST1115: ForEach is synthesized when is_sequence=true AND caps can consume items
    #[test]
    fn test1115_dynamic_foreach_with_is_sequence() {
        let mut graph = LiveCapFab::new();

        // Need a cap that accepts the source type for ForEach to be synthesized
        let cap = make_test_cap(
            "media:enc=utf8",
            "media:enc=utf8;summary",
            "summarize",
            "Summarize",
        );
        let __caps = &[cap];
        graph.sync_from_caps(__caps, &all_bookends(__caps));

        let source = MediaUrn::from_string("media:enc=utf8").unwrap();
        let edges = graph.get_outgoing_edges(&source, true);

        let foreach_edge = edges
            .iter()
            .find(|(e, _)| matches!(e.edge_type, LiveMachinePlanEdgeType::ForEach));
        assert!(
            foreach_edge.is_some(),
            "Should synthesize ForEach when is_sequence=true and caps exist"
        );

        let (fe, next_is_seq) = foreach_edge.unwrap();
        assert!(!next_is_seq, "ForEach should flip is_sequence to false");
        assert!(
            fe.from_spec.is_equivalent(&source),
            "ForEach from_spec should be the source"
        );
        assert!(
            fe.to_spec.is_equivalent(&source),
            "ForEach to_spec should be the same URN"
        );
    }

    // TEST1116: Collect is never synthesized during path finding
    #[test]
    fn test1116_collect_never_synthesized() {
        let graph = LiveCapFab::new();

        let source = MediaUrn::from_string("media:enc=utf8;page").unwrap();

        // Neither scalar nor sequence should produce Collect
        let edges_scalar = graph.get_outgoing_edges(&source, false);
        let collect_scalar = edges_scalar
            .iter()
            .find(|(e, _)| matches!(e.edge_type, LiveMachinePlanEdgeType::Collect));
        assert!(
            collect_scalar.is_none(),
            "Should NOT synthesize Collect for scalar"
        );

        let edges_seq = graph.get_outgoing_edges(&source, true);
        let collect_seq = edges_seq
            .iter()
            .find(|(e, _)| matches!(e.edge_type, LiveMachinePlanEdgeType::Collect));
        assert!(
            collect_seq.is_none(),
            "Should NOT synthesize Collect for sequence"
        );
    }

    // TEST1117: ForEach is NOT synthesized when is_sequence=false
    #[test]
    fn test1117_no_foreach_when_not_sequence() {
        let mut graph = LiveCapFab::new();

        // Even with caps that could consume, ForEach requires is_sequence=true
        let cap = make_test_cap(
            "media:enc=utf8",
            "media:enc=utf8;summary",
            "summarize",
            "Summarize",
        );
        let __caps = &[cap];
        graph.sync_from_caps(__caps, &all_bookends(__caps));

        let source = MediaUrn::from_string("media:enc=utf8").unwrap();
        let edges = graph.get_outgoing_edges(&source, false);

        let foreach_edge = edges
            .iter()
            .find(|(e, _)| matches!(e.edge_type, LiveMachinePlanEdgeType::ForEach));
        assert!(
            foreach_edge.is_none(),
            "Should NOT synthesize ForEach when is_sequence=false"
        );
    }

    // TEST1118: ForEach not synthesized without cap consumers even with is_sequence=true
    #[test]
    fn test1118_no_foreach_without_cap_consumers() {
        let graph = LiveCapFab::new();

        let source = MediaUrn::from_string("media:enc=utf8").unwrap();
        // Empty graph — no caps to consume items
        let edges = graph.get_outgoing_edges(&source, true);

        let foreach_edge = edges
            .iter()
            .find(|(e, _)| matches!(e.edge_type, LiveMachinePlanEdgeType::ForEach));
        assert!(
            foreach_edge.is_none(),
            "Should NOT synthesize ForEach without cap consumers"
        );
    }

    // TEST8064: a sequence-consuming cap may be reached directly from sequence
    // data, but never through a dangling ForEach boundary. The latter was emitted
    // as `ForEach -> concat` and then correctly rejected by machine resolution,
    // aborting the transmute strand stream. A ForEach followed by a SCALAR cap
    // stays legal — that is the map half of the ordinary map-then-fold plan
    // (TEST1418) — so the invariant is about what may follow the boundary, not
    // about ForEach appearing at all.
    #[test]
    fn test8064_sequence_consumer_never_follows_foreach_directly() {
        use crate::cap::registry::FabricRegistry;

        let mut concat = make_test_cap_with_arg(
            "media:enc=utf8",
            "media:enc=utf8;ext=txt;text=prose",
            "concat",
            "Concat Text",
        );
        concat.args[0].is_sequence = true;
        let scalar_consumer = make_test_cap_with_arg(
            "media:enc=utf8",
            "media:enc=utf8;summary",
            "summarize",
            "Summarize Text",
        );
        let scalar_consumer_for_registry = scalar_consumer.clone();
        let mut graph = LiveCapFab::new();
        graph.sync_from_caps(
            &[concat.clone(), scalar_consumer.clone()],
            &all_bookends(&[concat.clone(), scalar_consumer]),
        );

        let source = MediaUrn::from_string("media:enc=utf8;page").unwrap();
        let target = MediaUrn::from_string("media:enc=utf8;ext=txt;text=prose").unwrap();
        graph.set_bookends(&[source.clone(), target.clone()].into_iter().collect());
        let paths = graph.find_paths_to_exact_target(&source, &target, true, 4, 20).expect("the source is a file type");

        assert!(
            !paths.is_empty(),
            "the direct sequence -> concat path must exist"
        );
        assert!(
            paths.iter().any(|path| {
                path.steps.len() == 1
                    && matches!(
                        &path.steps[0].step_type,
                        StrandStepType::Cap {
                            input_is_sequence: true,
                            ..
                        }
                    )
            }),
            "sequence data must reach the sequence consumer directly, with no boundary"
        );
        for path in &paths {
            for pair in path.steps.windows(2) {
                if matches!(pair[0].step_type, StrandStepType::ForEach { .. }) {
                    assert!(
                        matches!(
                            &pair[1].step_type,
                            StrandStepType::Cap {
                                input_is_sequence: false,
                                ..
                            }
                        ),
                        "a ForEach boundary must qualify a scalar-input cap, got {:?}",
                        pair[1].step_type
                    );
                }
            }
        }

        let registry = FabricRegistry::new_for_test();
        registry.add_caps_to_cache(vec![concat, scalar_consumer_for_registry]).expect("the registry cache holds the test caps");
        for path in paths {
            path.to_machine_notation(&registry)
                .expect("every enumerated path must satisfy machine cardinality invariants");
        }
    }

    // TEST1119: Strand::knit returns a single-strand Machine via the new
    // resolver. Smoke test the registry-threaded API end-to-end.
    #[test]
    fn test1119_strand_knit_with_registry_returns_single_strand_machine() {
        use crate::cap::registry::FabricRegistry;

        let cap = make_test_cap_with_arg(
            "media:document;ext=pdf",
            "media:enc=utf8;ext=txt;text=prose",
            "extract",
            "Extract",
        );
        let registry = FabricRegistry::new_for_test();
        registry.add_caps_to_cache(vec![cap]).expect("the registry cache holds the test caps");

        let cap_urn =
            CapUrn::from_string("cap:extract;in=\"media:document;ext=pdf\";out=\"media:enc=utf8;ext=txt;text=prose\"")
                .unwrap();
        let strand = Strand {
            steps: vec![StrandStep::new(
                StrandStepType::Cap {
                    cap_urn: cap_urn.clone(),
                    title: "Extract".to_string(),
                    specificity: 0,
                    input_is_sequence: false,
                    output_is_sequence: false,
                    output_urn: None,
                    inputs: vec![CapInput {
                        arg_urn: MediaUrn::from_string("media:document;ext=pdf").unwrap(),
                        source: ArgSourceRef::StrandInput,
                    }],
                },
                MediaUrn::from_string("media:document;ext=pdf").unwrap(),
                MediaUrn::from_string("media:enc=utf8;ext=txt;text=prose").unwrap(),
            )],
            source_media_urn: MediaUrn::from_string("media:document;ext=pdf").unwrap(),
            target_media_urn: MediaUrn::from_string("media:enc=utf8;ext=txt;text=prose").unwrap(),
            total_steps: 1,
            cap_step_count: 1,
            description: "pdf to txt".to_string(),
        };

        let machine = strand.knit(&registry).expect("knit must succeed");
        assert_eq!(machine.strand_count(), 1);
        assert_eq!(machine.strands()[0].edges().len(), 1);

        // Same registry → `to_machine_notation` produces the
        // same canonical form as the explicit knit + serialize.
        let direct = strand
            .to_machine_notation(&registry)
            .expect("must serialize");
        let via_machine = machine.to_machine_notation().unwrap();
        assert_eq!(direct, via_machine);
    }

    // TEST1120: Strand::knit fails hard when the cap is not in
    // the registry — the planner produces strands referencing
    // caps that must be present in the cap registry's cache for
    // resolution to succeed.
    #[test]
    fn test1120_strand_knit_unknown_cap_fails_hard() {
        use crate::cap::registry::FabricRegistry;
        use crate::machine::MachineAbstractionError;

        let registry = FabricRegistry::new_for_test();
        // Note: no caps added to the registry.

        let cap_urn =
            CapUrn::from_string("cap:ghost;in=\"media:document;ext=pdf\";out=\"media:enc=utf8;ext=txt;text=prose\"")
                .unwrap();
        let strand = Strand {
            steps: vec![StrandStep::new(
                StrandStepType::Cap {
                    cap_urn: cap_urn.clone(),
                    title: "Ghost".to_string(),
                    specificity: 0,
                    input_is_sequence: false,
                    output_is_sequence: false,
                    output_urn: None,
                    inputs: vec![CapInput {
                        arg_urn: MediaUrn::from_string("media:document;ext=pdf").unwrap(),
                        source: ArgSourceRef::StrandInput,
                    }],
                },
                MediaUrn::from_string("media:document;ext=pdf").unwrap(),
                MediaUrn::from_string("media:enc=utf8;ext=txt;text=prose").unwrap(),
            )],
            source_media_urn: MediaUrn::from_string("media:document;ext=pdf").unwrap(),
            target_media_urn: MediaUrn::from_string("media:enc=utf8;ext=txt;text=prose").unwrap(),
            total_steps: 1,
            cap_step_count: 1,
            description: "ghost strand".to_string(),
        };

        let err = strand.knit(&registry).unwrap_err();
        assert!(matches!(err, MachineAbstractionError::UnknownCap { .. }));
    }

    /// `split`: text in; its main output `head`, another output `rest`, a
    /// sequence output `parts`, and a router-like output `same` that carries
    /// the input unchanged. And `count`, which takes `rest`.
    fn split_caps() -> (Cap, Cap) {
        use crate::cap::definition::CapOutput;
        let mut split = make_test_cap("media:enc=utf8;ext=txt;text=prose", "media:enc=utf8;head", "split", "Split");
        let mut parts = CapOutput::new("media:enc=utf8;part".to_string(), "parts", "the parts".to_string());
        parts.is_sequence = true;
        split.outputs = vec![
            CapOutput::new("media:enc=utf8;head".to_string(), "head", "the head".to_string()),
            CapOutput::new("media:enc=utf8;rest".to_string(), "rest", "the rest".to_string()),
            parts,
            CapOutput::new("media:enc=utf8;same".to_string(), "same", "the input".to_string()).carrying_input(),
        ];
        let count = make_test_cap_with_arg("media:enc=utf8;rest", "media:integer;numeric", "count", "Count");
        (split, count)
    }

    fn text_strand_step(cap: &Cap, output_urn: Option<&str>, to: &str) -> StrandStep {
        StrandStep::new(
            StrandStepType::Cap {
                cap_urn: cap.urn.clone(),
                title: cap.title.clone(),
                specificity: 0,
                input_is_sequence: false,
                output_is_sequence: false,
                output_urn: output_urn.map(|urn| MediaUrn::from_string(urn).unwrap()),
                inputs: vec![CapInput {
                    arg_urn: MediaUrn::from_string(cap.urn.in_spec()).unwrap(),
                    source: ArgSourceRef::StrandInput,
                }],
            },
            MediaUrn::from_string(cap.urn.in_spec()).unwrap(),
            MediaUrn::from_string(to).unwrap(),
        )
    }

    // TEST12847: every output of a cap other than its main one is reachable by
    // planning: the search has an edge from the cap's input to that output's
    // own type, and a strand that reaches it records which output it took (by
    // URN), with that output's cardinality. An output that carries the input
    // has no type of its own and no edge; the main output's edge is the cap's.
    #[test]
    fn test12847_a_caps_other_outputs_are_reachable_by_planning() {
        let (split, count) = split_caps();
        let mut graph = LiveCapFab::new();
        graph.add_cap(&split);
        graph.add_cap(&count);
        graph.set_bookends(&all_bookends(&[split.clone(), count.clone()]));
        assert_eq!(graph.edges.len(), 4, "split: head, rest, parts; count: one");

        let text = MediaUrn::from_string("media:enc=utf8;ext=txt;text=prose").unwrap();
        let only_step = |target: &str| -> StrandStep {
            let target = MediaUrn::from_string(target).unwrap();
            let paths = graph.find_paths_to_exact_target(&text, &target, false, 3, 10).expect("the source is a file type");
            assert_eq!(paths.len(), 1, "one path to {target}");
            assert_eq!(paths[0].steps.len(), 1);
            paths[0].steps[0].clone()
        };

        let head = only_step("media:enc=utf8;head");
        assert!(matches!(&head.step_type, StrandStepType::Cap { output_urn: None, .. }), "{head:?}");

        let rest = only_step("media:enc=utf8;rest");
        match &rest.step_type {
            StrandStepType::Cap { cap_urn, output_urn, output_is_sequence, .. } => {
                assert_eq!(cap_urn, &split.urn);
                assert_eq!(output_urn.as_ref().map(|u| u.to_string()).as_deref(), Some("media:enc=utf8;rest"));
                assert!(!output_is_sequence);
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(rest.to_spec.to_string(), "media:enc=utf8;rest", "the output's own type, not the effect's");

        let parts = only_step("media:enc=utf8;part");
        assert!(
            matches!(&parts.step_type, StrandStepType::Cap { output_is_sequence: true, .. }),
            "the output's own cardinality: {parts:?}"
        );

        let same = MediaUrn::from_string("media:enc=utf8;same").unwrap();
        assert!(graph.find_paths_to_exact_target(&text, &same, false, 3, 10).expect("the source is a file type").is_empty(), "a carried output is reached by no edge");

        // Through another output and on: count is fed by split, by token.
        let integer = MediaUrn::from_string("media:integer;numeric").unwrap();
        let paths = graph.find_paths_to_exact_target(&text, &integer, false, 3, 10).expect("the source is a file type");
        assert_eq!(paths.len(), 1);
        let steps = &paths[0].steps;
        assert_eq!(steps.len(), 2);
        assert!(matches!(&steps[0].step_type, StrandStepType::Cap { output_urn: Some(_), .. }));
        match &steps[1].step_type {
            StrandStepType::Cap { inputs, output_urn: None, .. } => {
                assert_eq!(inputs[0].source, ArgSourceRef::Step { token_id: steps[0].token_id().clone() });
            }
            other => panic!("{other:?}"),
        }
    }

    // TEST12848: a strand that takes another output of a cap knits into a
    // machine whose step takes that output by its name; the notation says so
    // and reads back as the same machine. A strand that takes an output its cap
    // does not declare as another output — an unknown URN, or the main one —
    // is refused, naming the outputs it could take.
    #[test]
    fn test12848_a_strand_through_another_output_knits_into_a_machine() {
        use crate::cap::registry::FabricRegistry;
        use crate::machine::MachineAbstractionError;

        let (split, count) = split_caps();
        let registry = FabricRegistry::new_for_test();
        registry.add_caps_to_cache(vec![split.clone(), count.clone()]).expect("the registry cache holds the test caps");

        let first = text_strand_step(&split, Some("media:enc=utf8;rest"), "media:enc=utf8;rest");
        let mut second = text_strand_step(&count, None, "media:integer;numeric");
        if let StrandStepType::Cap { inputs, .. } = &mut second.step_type {
            inputs[0].source = ArgSourceRef::Step { token_id: first.token_id().clone() };
        }
        let strand = |steps: Vec<StrandStep>| Strand {
            source_media_urn: MediaUrn::from_string("media:enc=utf8;ext=txt;text=prose").unwrap(),
            target_media_urn: steps.last().unwrap().to_spec.clone(),
            total_steps: steps.len() as i32,
            cap_step_count: steps.len() as i32,
            steps,
            description: "split then count".to_string(),
        };

        let through = strand(vec![first.clone(), second]);
        let machine = through.knit(&registry).expect("a strand through another output knits");
        let edges = machine.strands()[0].edges();
        let split_edge = edges.iter().find(|edge| edge.cap_urn == split.urn).expect("split's step");
        assert_eq!(split_edge.outputs.len(), 1);
        assert_eq!(split_edge.outputs[0].output_name, "rest");
        let notation = machine.to_machine_notation().unwrap();
        assert!(notation.contains("rest="), "{notation}");
        let reread = crate::machine::parse_machine(&notation, &registry).expect("the notation reads back");
        assert!(reread.is_equivalent(&machine), "{notation}");

        for wrong in ["media:enc=utf8;nowhere", "media:enc=utf8;head"] {
            let step = text_strand_step(&split, Some(wrong), wrong);
            match strand(vec![step]).knit(&registry).unwrap_err() {
                MachineAbstractionError::UnknownStrandOutput { output_urn, declared, .. } => {
                    assert_eq!(output_urn, wrong);
                    assert_eq!(
                        declared,
                        vec!["media:enc=utf8;rest", "media:enc=utf8;part", "media:enc=utf8;same"]
                    );
                }
                other => panic!("{wrong}: {other:?}"),
            }
        }
    }

    // =========================================================================
    // Loop-free routes (a route never returns to where it has been)
    // =========================================================================

    // TEST1289: Reachable targets never list the source's own type: a round
    // trip offers what the source already is. A→B and B→A list B from A, and
    // not A.
    #[test]
    fn test1289_bfs_reachable_excludes_the_source_s_own_type() {
        let mut graph = LiveCapFab::new();

        // text → integer (coerce)
        let cap1 = make_test_cap(
            "media:enc=utf8",
            "media:integer;numeric",
            "coerce-to-int",
            "Coerce to Integer",
        );
        graph.add_cap(&cap1);
        // integer → text (coerce back)
        let cap2 = make_test_cap(
            "media:integer;numeric",
            "media:enc=utf8",
            "coerce-to-text",
            "Coerce to Text",
        );
        graph.add_cap(&cap2);
        graph.set_bookends(&all_bookends(&[cap1, cap2]));

        let source = MediaUrn::from_string("media:enc=utf8").unwrap();
        let targets = graph.get_reachable_targets(&source, false, 5).expect("the source is a file type").targets;
        let listed: Vec<String> = targets.iter().map(|t| t.media_def.to_string()).collect();
        assert!(
            !targets.iter().any(|t| t.media_def.is_equivalent(&source)),
            "the source's own type is no target: {listed:?}"
        );
        assert!(
            targets.iter().any(|t| t.media_def.is_equivalent(&MediaUrn::from_string("media:integer;numeric").unwrap())),
            "what the source becomes is listed: {listed:?}"
        );
    }

    // TEST1290: A route is loop-free: from a type to itself, A→B and B→A give
    // no route, since every route back steps into the source.
    #[test]
    fn test1290_iddfs_finds_no_route_back_to_the_source() {
        let mut graph = LiveCapFab::new();

        graph.add_cap(&make_test_cap("media:a", "media:b", "a-to-b", "A to B"));
        graph.add_cap(&make_test_cap("media:b", "media:a", "b-to-a", "B to A"));

        let source = MediaUrn::from_string("media:a").unwrap();
        let bookends: HashSet<MediaUrn> =
            ["media:a", "media:b"].iter().map(|s| MediaUrn::from_string(s).unwrap()).collect();
        graph.set_bookends(&bookends);

        let paths = graph.find_paths_to_exact_target(&source, &source, false, 5, 100).expect("the source is a file type");
        assert!(
            paths.is_empty(),
            "no loop-free route returns to the source: {:?}",
            paths.iter().map(|p| p.description.clone()).collect::<Vec<_>>()
        );
    }

    // TEST1291: a route back to the source's own type is a loop, and no route:
    // from one text value, text → integer → text is never found. From a
    // sequence of texts, the route that maps over its items gives each item
    // back as text inside a map, a node the source is not (Node.equiv,
    // formal/CapdagFp/Route.lean), so that route is loop-free and found.
    #[test]
    fn test1291_a_route_back_to_the_sources_own_node_is_a_loop() {
        let mut graph = LiveCapFab::new();

        // text → integer
        graph.add_cap(&make_test_cap(
            "media:enc=utf8",
            "media:integer;numeric",
            "coerce-to-int",
            "Coerce to Integer",
        ));
        // integer → text
        graph.add_cap(&make_test_cap(
            "media:integer;numeric",
            "media:enc=utf8",
            "coerce-to-text",
            "Coerce to Text",
        ));

        let source = MediaUrn::from_string("media:enc=utf8").unwrap();
        graph.set_bookends(&[source.clone()].into_iter().collect());
        let describe = |paths: &[Strand]| paths.iter().map(|p| p.description.clone()).collect::<Vec<_>>();

        let one = graph.find_paths_to_exact_target(&source, &source, false, 5, 100).expect("the source is a file type");
        assert!(one.is_empty(), "no loop-free route returns to one text value: {:?}", describe(&one));

        let items = graph.find_paths_to_exact_target(&source, &source, true, 5, 100).expect("the source is a file type");
        assert_eq!(
            describe(&items),
            ["ForEach → Coerce to Integer → Coerce to Text"],
            "each item of the sequence, back as text inside the map"
        );
    }

    // TEST1292: Reachable targets and the path search agree on a cycle: from
    // A in A→B→C→A, B and C are listed and found, and A neither.
    #[test]
    fn test1292_bfs_iddfs_agree_on_a_cycle() {
        let mut graph = LiveCapFab::new();
        graph.add_cap(&make_test_cap("media:a", "media:b", "a-to-b", "A to B"));
        graph.add_cap(&make_test_cap("media:b", "media:c", "b-to-c", "B to C"));
        graph.add_cap(&make_test_cap("media:c", "media:a", "c-to-a", "C to A"));

        let urn = |s: &str| MediaUrn::from_string(s).unwrap();
        let bookends: HashSet<MediaUrn> = ["media:a", "media:b", "media:c"].iter().map(|s| urn(s)).collect();
        graph.set_bookends(&bookends);

        let source = urn("media:a");
        let mut listed: Vec<MediaUrn> = graph
            .get_reachable_targets(&source, false, 5)
            .expect("the source is a file type").targets
            .into_iter()
            .map(|t| t.media_def)
            .collect();
        listed.sort();
        assert_eq!(listed, vec![urn("media:b"), urn("media:c")], "the source's own type is no target");

        for target in [urn("media:b"), urn("media:c")] {
            assert!(
                !graph.find_paths_to_exact_target(&source, &target, false, 5, 100).expect("the source is a file type").is_empty(),
                "a listed target has a route: {target}"
            );
        }
        assert!(graph.find_paths_to_exact_target(&source, &source, false, 5, 100).expect("the source is a file type").is_empty());
    }

    // TEST7229: a node that may have several shapes ends on the bookends its
    // shapes are, read complete. A save that gives JSON which may or may not
    // be a list and may or may not be a record ends on the four JSON file
    // types, and is one target carrying all four; a search for the JSON file
    // type, which holds all four, finds the route, and one for the JSON record
    // file does not, since the save may give a list or a value. A node one of
    // whose shapes is no file type ends on none.
    #[test]
    fn test7229_a_node_of_several_shapes_ends_on_each_bookend_it_may_be() {
        const SAVED: &str = "media:enc=utf8;ext=json;fmt=json;?list;?record";
        const FILES: [&str; 4] = [
            "media:enc=utf8;ext=json;fmt=json",
            "media:enc=utf8;ext=json;fmt=json;list",
            "media:enc=utf8;ext=json;fmt=json;record",
            "media:enc=utf8;ext=json;fmt=json;list;record",
        ];
        let urn = |s: &str| MediaUrn::from_string(s).unwrap();
        let mut graph = LiveCapFab::new();
        graph.add_cap(&make_test_cap("media:enc=utf8;fmt=json;!ext", SAVED, "save-as-json", "Save as JSON"));
        let source = urn("media:enc=utf8;fmt=json;list;record");
        let record_file = urn("media:enc=utf8;ext=json;fmt=json;record");

        // The JSON list of records the save is planned from is a file type of
        // this fabric.
        graph.set_bookends(&FILES.iter().map(|f| urn(f)).chain([source.clone()]).collect());
        let mut files: Vec<MediaUrn> = FILES.iter().map(|f| urn(f)).collect();
        files.sort();
        assert!(graph.is_bookend(&urn(SAVED)));
        assert_eq!(graph.ends_on(&urn(SAVED)), files.as_slice(), "one bookend for each shape");

        let targets = graph.get_reachable_targets(&source, false, 3).expect("the source is a file type").targets;
        assert_eq!(targets.len(), 1, "the save's result is one target, however many file types it may be");
        assert!(targets[0].media_def.is_equivalent(&urn(SAVED)), "the target is what the save gives");
        assert_eq!(targets[0].min_path_length, 1, "one save away");
        assert_eq!(targets[0].bookends, files, "it carries every file type it may be");

        // The save may give any JSON, so it reaches the JSON file type, which
        // holds all four, and gives what it may be; it does not reach the
        // JSON record file, since it may give a list or a value.
        let json_file = urn(FILES[0]);
        let paths = graph.find_paths_to_exact_target(&source, &json_file, false, 3, 10).expect("the source is a file type");
        assert_eq!(paths.len(), 1, "the route through the save");
        assert_eq!(paths[0].cap_step_count, 1);
        assert!(paths[0].target_media_urn.is_equivalent(&urn(SAVED)));
        assert!(graph.find_paths_to_exact_target(&source, &record_file, false, 3, 10).expect("the source is a file type").is_empty());

        // Without a file type for JSON that is neither a list nor a record,
        // one of the save's shapes is no file: the node ends on nothing.
        graph.set_bookends(&FILES[1..].iter().map(|f| urn(f)).chain([source.clone()]).collect());
        assert!(!graph.is_bookend(&urn(SAVED)));
        assert!(graph.ends_on(&urn(SAVED)).is_empty());
        assert!(graph.get_reachable_targets(&source, false, 3).expect("the source is a file type").targets.is_empty());
    }

    /// The graph a YAML record is planned to a JSON file in
    /// (`test_fixtures::json_saves`).
    fn json_saves_graph() -> LiveCapFab {
        let (caps, bookends) = crate::machine::test_fixtures::json_saves();
        let mut fab = LiveCapFab::new();
        fab.sync_from_caps(&caps, &bookends);
        fab
    }

    /// The title of a route's last step.
    fn last_title(strand: &Strand) -> String {
        strand.steps.last().expect("a route has steps").title()
    }

    // TEST7275: A target is a search over what routes give: from a YAML record, every route whose output is inside the JSON file type reaches it, listed nearest to what was asked first, each with what it gives
    #[test]
    fn test7275_routes_to_a_target_are_every_route_inside_it_nearest_first() {
        use crate::machine::test_fixtures::media;
        let fab = json_saves_graph();
        let source = media("media:enc=utf8;ext=yaml;fmt=yaml;record");
        let target = media("media:enc=utf8;ext=json;fmt=json");

        let routes = fab.find_paths_to_exact_target(&source, &target, false, 4, 50).expect("the source is a file type");
        let titles: Vec<String> = routes.iter().map(last_title).collect();
        let at = |title: &str| {
            titles
                .iter()
                .position(|t| t == title)
                .unwrap_or_else(|| panic!("a route ends with {title}: {titles:?}"))
        };
        let generic = at("Save as JSON");
        let record = at("Save as JSON Record");
        let list_of_records = at("Save as JSON List of Records");
        assert!(
            generic < record && record < list_of_records,
            "the generic save (as specific as the target), then the record save, then the list-of-records save: {titles:?}"
        );
        for route in &routes {
            let gives = &route.steps.last().unwrap().to_spec;
            assert!(gives.satisfies(&target), "{gives} is inside {target}");
            assert!(
                route.target_media_urn.is_equivalent(gives),
                "the route names what it gives, {gives}, not {}",
                route.target_media_urn
            );
        }
    }

    // TEST7276: A route whose output may fall outside the target does not reach it: none from a YAML record reaches a JSON file that is neither a list nor a record, and the generic save does not reach a JSON record file, which the record save does
    #[test]
    fn test7276_a_route_that_may_give_more_than_was_asked_does_not_reach_it() {
        use crate::machine::test_fixtures::media;
        let fab = json_saves_graph();
        let source = media("media:enc=utf8;ext=yaml;fmt=yaml;record");

        let plain = media("media:enc=utf8;ext=json;fmt=json;!list;!record");
        let routes = fab.find_paths_to_exact_target(&source, &plain, false, 4, 50).expect("the source is a file type");
        assert!(
            routes.is_empty(),
            "no save of a YAML record's content gives JSON that is surely neither a list nor a record: {:?}",
            routes.iter().map(last_title).collect::<Vec<_>>()
        );

        let record_file = media("media:enc=utf8;ext=json;fmt=json;record");
        let titles: Vec<String> = fab
            .find_paths_to_exact_target(&source, &record_file, false, 4, 50).expect("the source is a file type")
            .iter()
            .map(last_title)
            .collect();
        assert!(titles.iter().any(|t| t == "Save as JSON Record"), "{titles:?}");
        assert!(
            !titles.iter().any(|t| t == "Save as JSON"),
            "the generic save may write a list or a value, so it does not reach a JSON record file: {titles:?}"
        );
    }

    // TEST7428: A route may pass through a node inside the target before its
    // end: with a → t1 and t1 → t2, both inside the target and both file
    // types, the route to t1 and the route on to t2 are both found, the
    // shorter first
    #[test]
    fn test7428_a_route_passes_through_a_node_inside_the_target() {
        let urn = |s: &str| MediaUrn::from_string(s).unwrap();
        let mut graph = LiveCapFab::new();
        graph.add_cap(&make_test_cap("media:a", "media:t;one", "a-to-t1", "A to T1"));
        graph.add_cap(&make_test_cap("media:t;one", "media:t;two", "t1-to-t2", "T1 to T2"));
        let bookends: HashSet<MediaUrn> = ["media:a", "media:t;one", "media:t;two"].iter().map(|s| urn(s)).collect();
        graph.set_bookends(&bookends);

        let routes = graph
            .find_paths_to_exact_target(&urn("media:a"), &urn("media:t"), false, 4, 10)
            .expect("the source is a file type");
        let gives: Vec<String> = routes.iter().map(|r| r.target_media_urn.to_string()).collect();
        assert_eq!(gives.len(), 2, "both routes are found: {gives:?}");
        assert!(routes[0].target_media_urn.is_equivalent(&urn("media:t;one")), "{gives:?}");
        assert_eq!(routes[0].cap_step_count, 1);
        assert!(routes[1].target_media_urn.is_equivalent(&urn("media:t;two")), "{gives:?}");
        assert_eq!(routes[1].cap_step_count, 2);
    }

    // TEST7429: What a source can become is one target per node: from a YAML
    // record, the generic JSON save's result is listed once, carrying the four
    // JSON file types it may be, and its route is not counted toward the JSON
    // record file, which only the record save gives
    #[test]
    fn test7429_a_reached_node_is_one_target_carrying_its_bookends() {
        use crate::machine::test_fixtures::media;
        let fab = json_saves_graph();
        let source = media("media:enc=utf8;ext=yaml;fmt=yaml;record");
        let targets = fab.get_reachable_targets(&source, false, 4).expect("the source is a file type").targets;

        let saved = media("media:enc=utf8;ext=json;fmt=json;?list;?record");
        let generic: Vec<_> = targets.iter().filter(|t| t.media_def.is_equivalent(&saved)).collect();
        assert_eq!(generic.len(), 1, "the generic save's result is listed once");
        let mut files = vec![
            media("media:enc=utf8;ext=json;fmt=json"),
            media("media:enc=utf8;ext=json;fmt=json;list"),
            media("media:enc=utf8;ext=json;fmt=json;record"),
            media("media:enc=utf8;ext=json;fmt=json;list;record"),
        ];
        files.sort();
        assert_eq!(generic[0].bookends, files, "with every JSON file type it may be");

        let record_file = media("media:enc=utf8;ext=json;fmt=json;record");
        let record: Vec<_> = targets.iter().filter(|t| t.media_def.is_equivalent(&record_file)).collect();
        assert_eq!(record.len(), 1, "the record save's result is its own target");
        assert_eq!(record[0].path_count, 1, "only the record save's route reaches it");
        assert!(!targets.iter().any(|t| t.media_def.is_equivalent(&source)), "the source's own type is no target");
    }

    // TEST7430: A route ends on a file type, whatever its target: from a YAML
    // record to JSON content (`media:enc=utf8;fmt=json`), every route found
    // ends in a save, giving a JSON file type, and none ends on the JSON
    // record content the conversion gives, which no file holds
    #[test]
    fn test7430_a_route_to_content_ends_in_a_save() {
        use crate::machine::test_fixtures::media;
        let fab = json_saves_graph();
        let source = media("media:enc=utf8;ext=yaml;fmt=yaml;record");
        let target = media("media:enc=utf8;fmt=json");

        let routes = fab.find_paths_to_exact_target(&source, &target, false, 4, 50).expect("the source is a file type");
        assert!(!routes.is_empty(), "the saves of the converted JSON reach the target");
        for route in &routes {
            assert!(
                fab.is_bookend(&route.target_media_urn),
                "{} ends on a file type: {}",
                route.description,
                route.target_media_urn
            );
            assert!(
                last_title(route).starts_with("Save as JSON"),
                "{} ends in a save",
                route.description
            );
        }
        let content = media("media:enc=utf8;fmt=json;record;!ext");
        assert!(
            !routes.iter().any(|r| r.target_media_urn.is_equivalent(&content)),
            "no route ends on JSON content no file holds"
        );
    }

    // TEST7277: A patch cap's edge gives what it was sent with its change, not its declared output: JSON to YAML sent a JSON list of records file gives a YAML list of records, no file, which the save of a YAML list of records takes
    #[test]
    fn test7277_a_patch_edge_gives_what_it_was_sent_with_its_change() {
        use crate::machine::test_fixtures::{build_cap, media};
        let caps = vec![
            build_cap(
                r#"cap:convert-format;effect=patch;in="media:enc=utf8;fmt=json";json-to-yaml;out="media:enc=utf8;fmt=yaml;!ext""#,
                "Convert JSON to YAML",
                &["media:enc=utf8;fmt=json"],
                "media:enc=utf8;fmt=yaml;!ext",
            ),
            build_cap(
                r#"cap:in="media:enc=utf8;fmt=yaml;list;record;!ext";out="media:enc=utf8;ext=yaml;fmt=yaml;list;record";save-as-yaml"#,
                "Save as YAML List of Records",
                &["media:enc=utf8;fmt=yaml;list;record;!ext"],
                "media:enc=utf8;ext=yaml;fmt=yaml;list;record",
            ),
        ];
        let source = media("media:enc=utf8;ext=json;fmt=json;list;record");
        let target = media("media:enc=utf8;ext=yaml;fmt=yaml;list;record");
        let mut fab = LiveCapFab::new();
        fab.sync_from_caps(&caps, &[source.clone(), target.clone()].into_iter().collect());

        let routes = fab.find_paths_to_exact_target(&source, &target, false, 4, 10).expect("the source is a file type");
        assert_eq!(routes.len(), 1, "JSON to YAML, then the save: {routes:?}");
        assert_eq!(routes[0].cap_step_count, 2);
        let converted = &routes[0].steps[0].to_spec;
        assert!(
            converted.is_equivalent(&media("media:enc=utf8;!ext;fmt=yaml;list;record")),
            "the patch gives a YAML list of records, no file, not {converted}"
        );
    }

    // TEST7278: a strand is written from what its source is labelled, a
    // complete thing: a JSON record file, and a market quote record, a live
    // feed's content planned as a sequence, take the edge into the collection
    // of JSON objects, whose input refuses lists and names no market quote,
    // and the strand through it and the save of a JSON list of records is
    // written as notation; the text reads back with its input typed by what
    // the steps need, writes the same text again, and a run binds the source
    // to that input.
    #[test]
    fn test7278_a_strand_is_written_from_what_its_source_is_labelled() {
        use crate::machine::test_fixtures::{build_cap, media, registry_with, SAVE_AS_JSON_LIST_OF_RECORDS};
        let collect = r#"cap:collect-json-objects;in="media:enc=utf8;fmt=json;!list;record";out="media:enc=utf8;fmt=json;list;record""#;
        let mut collect_cap = build_cap(
            collect,
            "Collect JSON Objects into Array",
            &["media:enc=utf8;fmt=json;!list;record"],
            "media:enc=utf8;fmt=json;list;record",
        );
        collect_cap.args[0].is_sequence = true;
        let save_cap = build_cap(
            SAVE_AS_JSON_LIST_OF_RECORDS,
            "Save as JSON List of Records",
            &["media:enc=utf8;fmt=json;list;record;!ext"],
            "media:enc=utf8;ext=json;fmt=json;list;record",
        );
        let caps = vec![collect_cap, save_cap];
        let target = media("media:enc=utf8;ext=json;fmt=json;list;record");
        let record_file = media("media:enc=utf8;ext=json;fmt=json;record");
        let quote = media("media:enc=utf8;fmt=json;market-quote;record");
        let sources = [(record_file.clone(), false), (quote.clone(), true)];
        let mut fab = LiveCapFab::new();
        fab.sync_from_caps(&caps, &[record_file, target.clone()].into_iter().collect());
        fab.set_live_contents(&[quote]);
        let registry = registry_with(caps);

        for (source, is_sequence) in &sources {
            assert!(
                !source.conforms_to(&media("media:enc=utf8;fmt=json;!list;record")),
                "read as a type, {source} may be a list"
            );
            let strands = fab
                .find_paths_to_exact_target(source, &target, *is_sequence, 4, 10)
                .expect("a file type, or a live feed's content");
            let strand = strands
                .iter()
                .find(|strand| strand.cap_step_count == 2)
                .unwrap_or_else(|| panic!("from {source}, the collection then the save is a route: {strands:?}"));
            let notation = strand
                .to_machine_notation(&registry)
                .unwrap_or_else(|e| panic!("the strand from {source} is written as a machine: {e}"));
            let machine = crate::machine::parse_machine(&notation, &registry)
                .unwrap_or_else(|e| panic!("{notation} must read back: {e}"));
            assert_eq!(
                machine.to_machine_notation().expect("the machine read back is written"),
                notation,
                "the text read back writes the same text"
            );
            let inputs = machine.strands()[0].input_anchors();
            assert_eq!(inputs.len(), 1, "{notation}");
            assert!(
                inputs[0].is_equivalent(&media("media:enc=utf8;fmt=json;!list;record")),
                "{notation}: the input is {}",
                inputs[0]
            );
            crate::machine::assign_sources_to_anchors(std::slice::from_ref(source), &inputs, 0)
                .unwrap_or_else(|e| panic!("a run binds {source} to {}: {e}", inputs[0]));
        }
    }

    // TEST7285: what a patch step gives a source is a complete thing when the
    // source is: from a YAML record file, the route through YAML to JSON (a
    // patch, keeping the record) to the save of a JSON record, whose input
    // refuses lists, is written as notation, reads back and writes the same
    // text again, where the converted record, read as a type, may have been
    // a list.
    #[test]
    fn test7285_a_patch_step_gives_a_complete_thing_from_a_planned_source() {
        use crate::machine::test_fixtures::{json_saves, media, registry_with};
        let (caps, bookends) = json_saves();
        let mut fab = LiveCapFab::new();
        fab.sync_from_caps(&caps, &bookends);
        let registry = registry_with(caps);
        let source = media("media:enc=utf8;ext=yaml;fmt=yaml;record");
        let target = media("media:enc=utf8;ext=json;fmt=json;record");

        let strands = fab.find_paths_to_exact_target(&source, &target, false, 4, 50).expect("the source is a file type");
        let strand = strands
            .iter()
            .find(|strand| strand.cap_step_count == 2 && last_title(strand) == "Save as JSON Record")
            .unwrap_or_else(|| panic!("YAML to JSON, then the record save, is a route: {strands:?}"));
        let converted = &strand.steps[0].to_spec;
        assert!(
            !converted.conforms_to(&media("media:enc=utf8;fmt=json;!list;record;!ext")),
            "read as a type, {converted} may be a list"
        );
        let notation = strand
            .to_machine_notation(&registry)
            .unwrap_or_else(|e| panic!("the strand from {source} is written as a machine: {e}"));
        let machine = crate::machine::parse_machine(&notation, &registry)
            .unwrap_or_else(|e| panic!("{notation} must read back: {e}"));
        assert_eq!(
            machine.to_machine_notation().expect("the machine read back is written"),
            notation,
            "the text read back writes the same text"
        );
        let inputs = machine.strands()[0].input_anchors();
        assert_eq!(inputs.len(), 1, "{notation}");
        assert!(
            inputs[0].is_equivalent(&media("media:enc=utf8;fmt=yaml;!list;record")),
            "{notation}: the input is {}",
            inputs[0]
        );
        crate::machine::assign_sources_to_anchors(std::slice::from_ref(&source), &inputs, 0)
            .unwrap_or_else(|e| panic!("a run binds {source} to {}: {e}", inputs[0]));
    }

    // TEST7281: a plan begins on a file type or on a live feed's content.
    // From a model list record, which is no file and which no live feed
    // delivers, reachable targets, the path search and the streaming search
    // are refused, naming it, and nothing is searched; a JSON record file is
    // admitted, and the one route from it back to its own type, read then
    // saved, is a loop and no route.
    #[test]
    fn test7281_a_source_that_is_no_file_type_and_no_feeds_content_is_refused() {
        use crate::machine::test_fixtures::media;
        let (fab, record_file) = json_record_graph();
        let record = media("media:enc=utf8;fmt=json;model-list;record");
        assert!(
            record.satisfies(&media("media:enc=utf8;fmt=json;!list;record;!ext")),
            "the model list takes the save's edge, were it planned from"
        );
        let refused = |result: Result<(), PlanError>| match result {
            Err(error @ PlanError::SourceNotAFileType { .. }) => {
                assert_eq!(
                    error.to_string(),
                    "'media:enc=utf8;fmt=json;model-list;record' is neither a file type nor a live feed's \
                     content: a plan begins on a media type that lists file extensions, or on what a live \
                     feed delivers"
                );
            }
            other => panic!("expected the model list to be refused, got {other:?}"),
        };
        for is_sequence in [false, true] {
            refused(fab.get_reachable_targets(&record, is_sequence, 4).map(|_| ()));
            refused(fab.find_paths_to_exact_target(&record, &record_file, is_sequence, 4, 10).map(|_| ()));
            let mut events = 0;
            refused(
                fab.find_paths_streaming(
                    &record,
                    &record_file,
                    is_sequence,
                    4,
                    10,
                    &std::sync::atomic::AtomicBool::new(false),
                    |_| events += 1,
                )
                .map(|_| ()),
            );
            assert_eq!(events, 0, "nothing is searched from a source that is refused");
        }

        let routes = fab
            .find_paths_to_exact_target(&record_file, &record_file, false, 4, 10)
            .expect("a JSON record file is a file type");
        assert!(routes.is_empty(), "read, then saved, returns to the source's own type: {routes:?}");
        fab.get_reachable_targets(&record_file, false, 4)
            .expect("a JSON record file is a file type");
    }

    /// A graph that reads a JSON record file and saves a JSON record as one,
    /// knowing the file as its one bookend and no live feed; and the file.
    fn json_record_graph() -> (LiveCapFab, MediaUrn) {
        use crate::machine::test_fixtures::{build_cap, media, SAVE_AS_JSON_RECORD};
        let caps = vec![
            build_cap(
                r#"cap:in="media:enc=utf8;ext=json;fmt=json;record";out="media:enc=utf8;fmt=json;!list;record;!ext";read-json"#,
                "Read JSON Record",
                &["media:enc=utf8;ext=json;fmt=json;record"],
                "media:enc=utf8;fmt=json;!list;record;!ext",
            ),
            build_cap(
                SAVE_AS_JSON_RECORD,
                "Save as JSON Record",
                &["media:enc=utf8;fmt=json;!list;record;!ext"],
                "media:enc=utf8;ext=json;fmt=json;record",
            ),
        ];
        let record_file = media("media:enc=utf8;ext=json;fmt=json;record");
        let mut fab = LiveCapFab::new();
        fab.sync_from_caps(&caps, &[record_file.clone()].into_iter().collect());
        (fab, record_file)
    }

    // TEST7284: a plan begins on a live feed's content as a sequence. A
    // market quote record, the content of the fabric's live market quotes,
    // reaches the JSON record file each quote is saved as, and asked as one
    // value it is planned as a sequence all the same. A graph whose live
    // feeds could not be had refuses it with the registry's account, and
    // still plans from a file.
    #[test]
    fn test7284_a_live_feeds_content_is_planned_as_a_sequence() {
        use crate::machine::test_fixtures::media;
        let (mut fab, record_file) = json_record_graph();
        let quote = media("media:enc=utf8;fmt=json;market-quote;record");
        assert!(
            matches!(fab.get_reachable_targets(&quote, true, 4), Err(PlanError::SourceNotAFileType { .. })),
            "a graph told no live feed refuses the quote"
        );

        fab.set_live_contents(&[quote.clone()]);
        assert_eq!(fab.admits_source(&quote, false).unwrap(), true, "one quote is planned as a sequence");
        assert_eq!(fab.admits_source(&record_file, false).unwrap(), false, "a file is planned as asked");
        let as_a_sequence = fab.get_reachable_targets(&quote, true, 4).expect("a live feed's content").targets;
        let reached: Vec<String> = as_a_sequence.iter().map(|target| target.media_def.to_string()).collect();
        assert_eq!(reached, vec![record_file.to_string()], "each quote saved as a JSON record file");
        let as_one = fab.get_reachable_targets(&quote, false, 4).expect("a live feed's content").targets;
        assert_eq!(format!("{as_one:?}"), format!("{as_a_sequence:?}"), "one quote is planned as a sequence");

        let routes = fab
            .find_paths_to_exact_target(&quote, &record_file, true, 4, 10)
            .expect("a live feed's content");
        assert_eq!(routes.len(), 1, "each quote is saved: {routes:?}");
        let routes_from_one = fab
            .find_paths_to_exact_target(&quote, &record_file, false, 4, 10)
            .expect("a live feed's content");
        let steps = |routes: &[Strand]| -> Vec<Vec<String>> {
            routes
                .iter()
                .map(|route| {
                    route
                        .steps
                        .iter()
                        .map(|step| format!("{:?} {} -> {}", step.step_type, step.from_spec, step.to_spec))
                        .collect()
                })
                .collect()
        };
        assert_eq!(steps(&routes_from_one), steps(&routes), "one quote is planned as a sequence");
        let mut streamed = 0;
        fab.find_paths_streaming(
            &quote,
            &record_file,
            false,
            4,
            10,
            &std::sync::atomic::AtomicBool::new(false),
            |_| streamed += 1,
        )
        .expect("a live feed's content");
        assert!(streamed > 0, "the streaming search plans one quote too");

        fab.set_live_contents_unavailable("Network access blocked".to_string());
        match fab.get_reachable_targets(&quote, true, 4) {
            Err(error @ PlanError::LiveFeedsUnavailable { .. }) => assert_eq!(
                error.to_string(),
                "the fabric's live feeds could not be had from the registry, so whether \
                 'media:enc=utf8;fmt=json;market-quote;record' is what one delivers is not known: \
                 Network access blocked"
            ),
            other => panic!("expected the quote to be refused for want of the feeds, got {other:?}"),
        }
        fab.get_reachable_targets(&record_file, false, 4)
            .expect("a file is planned whatever the feeds");
    }

    // TEST7283: the graph of the whole fabric takes a file type to be what
    // its media definition says, never what its URN's tags say, and knows
    // what the fabric's live feeds deliver. A word list that lists the
    // extension `words` and carries no `ext` tag is a file type: a text file
    // reaches it, and a plan may begin on it. A log whose URN carries
    // `ext=log` and whose definition lists no extensions is no file type and
    // no feed's content: no plan reaches it or begins on it. Nor does one
    // begin on a model list, content no feed delivers. A market quote, the
    // content of the live market quotes, is planned as a sequence.
    #[tokio::test]
    async fn test7283_the_fabrics_file_types_are_the_definitions_that_list_extensions() {
        let definition = |urn: &str, extensions: &[&str]| crate::StoredMediaDef {
            version: 1,
            urn: urn.to_string(),
            media_type: "text/plain".to_string(),
            title: urn.to_string(),
            profile_uri: None,
            schema: None,
            description: None,
            documentation: None,
            dims: Vec::new(),
            validation: None,
            metadata: None,
            extensions: extensions.iter().map(|e| e.to_string()).collect(),
        };
        let registry = FabricRegistry::new_for_test();
        for (urn, extensions) in [
            ("media:enc=utf8;ext=txt", &["txt"][..]),
            ("media:enc=utf8", &[][..]),
            ("media:enc=utf8;word-list", &["words"][..]),
            ("media:enc=utf8;ext=log", &[][..]),
            ("media:enc=utf8;fmt=json;market-quote;record", &[][..]),
        ] {
            registry.insert_cached_media_def_for_test(definition(urn, extensions)).expect("the registry cache holds the test media def");
            registry.list_media_in_manifest_for_test(urn, 1).expect("the test manifest lists the media");
        }
        registry.insert_cached_media_def_for_test(crate::StoredMediaDef {
            media_type: "application/x-live-feed-reference".to_string(),
            metadata: Some(serde_json::json!({ "direction": "in", "content": "media:enc=utf8;fmt=json;market-quote;record" })),
            ..definition("media:live;market-quotes", &[])
        }).expect("the registry cache holds the test media def");
        registry.list_media_in_manifest_for_test("media:live;market-quotes", 1).expect("the test manifest lists the media");
        registry.add_caps_to_cache(vec![
            make_test_cap("media:enc=utf8", "media:enc=utf8;word-list", "split-words", "Split Words"),
            make_test_cap("media:enc=utf8", "media:enc=utf8;ext=log", "log-text", "Log Text"),
            make_test_cap(
                "media:enc=utf8;fmt=json;market-quote;record",
                "media:enc=utf8;word-list",
                "quote-words",
                "Quote Words",
            ),
        ]).expect("the registry cache holds the test caps");

        let fab = LiveCapFab::from_fabric(&registry).await.expect("the fabric is read");

        let text_file = MediaUrn::from_string("media:enc=utf8;ext=txt").unwrap();
        let word_list = MediaUrn::from_string("media:enc=utf8;word-list").unwrap();
        let log = MediaUrn::from_string("media:enc=utf8;ext=log").unwrap();
        let quote = MediaUrn::from_string("media:enc=utf8;fmt=json;market-quote;record").unwrap();
        let models = MediaUrn::from_string("media:enc=utf8;fmt=json;model-list;record").unwrap();
        let reached: Vec<String> = fab
            .get_reachable_targets(&text_file, false, 4)
            .expect("a text file is a file type").targets
            .into_iter()
            .map(|target| target.media_def.to_string())
            .collect();
        assert_eq!(reached, vec![word_list.to_string()], "a text file becomes a word list, and no log");
        assert_eq!(
            fab.admits_source(&word_list, false).expect("a word list lists the extension `words`"),
            false,
            "a file is planned as asked"
        );
        for content in [&log, &models] {
            for is_sequence in [false, true] {
                match fab.admits_source(content, is_sequence) {
                    Err(PlanError::SourceNotAFileType { sources }) => assert_eq!(sources, vec![content.to_string()]),
                    other => panic!("{content} is no file type and no feed delivers it, and was not refused: {other:?}"),
                }
            }
        }
        assert_eq!(
            fab.admits_source(&quote, false).expect("the live market quotes deliver quotes"),
            true,
            "a live feed's content is planned as a sequence"
        );
    }

    // TEST7286: a graph synced from the caps cartridges advertise takes its
    // bookends from the registry, not from what the media cache holds. A
    // file type the manifest publishes and nothing has fetched yet is
    // admitted as a source, its definition fetched, and the cap from it
    // reaches the file type it gives.
    #[tokio::test]
    async fn test7286_a_synced_graph_plans_from_a_file_type_the_cache_does_not_hold() {
        use crate::fabric::stub_registry::{Answer, StubRegistry};
        const DRAFT: &str = "media:enc=utf8;ext=tdraft;test-draft";
        const OUTPUT: &str = "media:enc=utf8;ext=txt;test-output;text=prose";
        let draft = MediaUrn::from_string(DRAFT).unwrap();
        let output = MediaUrn::from_string(OUTPUT).unwrap();
        let draft_path = {
            let url = crate::fabric::registry::layout_locations("http://stub").definition(
                "media",
                &crate::fabric::cache::key_hash(&draft.to_string()),
                1,
            );
            url.strip_prefix("http://stub").unwrap().to_string()
        };
        let draft_def = serde_json::to_vec(&crate::StoredMediaDef {
            version: 1,
            urn: draft.to_string(),
            media_type: "text/plain".to_string(),
            title: "Test Draft".to_string(),
            extensions: vec!["tdraft".to_string()],
            ..crate::StoredMediaDef::default()
        })
        .unwrap();
        let stub = StubRegistry::start(move |path| match path == draft_path {
            true => Answer::Body(draft_def.clone()),
            false => Answer::Status(404),
        })
        .await;
        let registry = FabricRegistry::new_for_test_with_config(
            crate::fabric::registry::RegistryConfig::new().with_anchor(stub.anchor.clone()),
        );
        registry.list_media_in_manifest_for_test(DRAFT, 1).expect("the test manifest lists the media");
        registry.insert_cached_media_def_for_test(crate::StoredMediaDef {
            version: 1,
            urn: OUTPUT.to_string(),
            media_type: "text/plain".to_string(),
            title: "Test Output".to_string(),
            extensions: vec!["txt".to_string()],
            ..crate::StoredMediaDef::default()
        }).expect("the registry cache holds the test media def");
        let render = make_test_cap(DRAFT, OUTPUT, "render-draft", "Render Draft");
        registry.add_caps_to_cache(vec![render.clone()]).expect("the registry cache holds the test caps");

        let mut graph = LiveCapFab::new();
        let outcome = graph.sync_from_cap_urns(&[render.urn.to_string()], &Arc::new(registry)).await;
        assert_eq!(outcome.file_types_unavailable, None, "the registry gives the fabric's file types");
        assert_eq!(
            graph.admits_source(&draft, false).expect("a file type the registry publishes, cached or not"),
            false,
            "a file is planned as asked"
        );
        let reached: Vec<String> = graph
            .get_reachable_targets(&draft, false, 4)
            .expect("a file type the registry publishes, cached or not").targets
            .into_iter()
            .map(|target| target.media_def.to_string())
            .collect();
        assert_eq!(reached, vec![output.to_string()], "a draft is rendered as text");
    }

    // TEST7292: the graph lists its bookends, the file types a plan may
    // begin on: in the whole fabric's graph, a text file and the JSON record
    // file a cap gives, the definitions that list extensions, and neither a
    // log whose URN carries `ext=log` and whose definition lists none, nor a
    // JSON record, a model list or a market quote. A graph whose file types
    // could not be had lists none and gives the registry's account.
    #[tokio::test]
    async fn test7292_a_graph_lists_its_bookends() {
        const TEXT_FILE: &str = "media:enc=utf8;ext=txt";
        const RECORD_FILE: &str = "media:enc=utf8;ext=json;fmt=json;record";
        const RECORD: &str = "media:enc=utf8;fmt=json;!list;record;!ext";
        const LOG: &str = "media:enc=utf8;ext=log";
        const MODEL_LIST: &str = "media:enc=utf8;fmt=json;model-list;record";
        const QUOTE: &str = "media:enc=utf8;fmt=json;market-quote;record";
        let registry = FabricRegistry::new_for_test();
        for (urn, extensions) in [
            (TEXT_FILE, &["txt"][..]),
            (RECORD_FILE, &["json"][..]),
            (RECORD, &[][..]),
            (LOG, &[][..]),
            (MODEL_LIST, &[][..]),
            (QUOTE, &[][..]),
        ] {
            registry
                .insert_cached_media_def_for_test(crate::StoredMediaDef {
                    version: 1,
                    urn: urn.to_string(),
                    media_type: "text/plain".to_string(),
                    title: urn.to_string(),
                    extensions: extensions.iter().map(|e| e.to_string()).collect(),
                    ..crate::StoredMediaDef::default()
                })
                .expect("the registry cache holds the test media def");
            registry.list_media_in_manifest_for_test(urn, 1).expect("the test manifest lists the media");
        }
        registry
            .add_caps_to_cache(vec![
                make_test_cap(RECORD, RECORD_FILE, "save-json", "Save as JSON Record"),
                make_test_cap(TEXT_FILE, LOG, "log-text", "Log Text"),
                make_test_cap(MODEL_LIST, RECORD, "model-record", "Model Record"),
                make_test_cap(QUOTE, RECORD, "quote-record", "Quote Record"),
            ])
            .expect("the registry cache holds the test caps");

        let mut fab = LiveCapFab::from_fabric(&registry).await.expect("the fabric is read");
        let listed: Vec<String> = fab
            .bookends()
            .expect("the registry gives the fabric's file types")
            .iter()
            .map(MediaUrn::to_string)
            .collect();
        let mut expected: Vec<MediaUrn> =
            [RECORD_FILE, TEXT_FILE].iter().map(|urn| MediaUrn::from_string(urn).unwrap()).collect();
        expected.sort();
        assert_eq!(
            listed,
            expected.iter().map(MediaUrn::to_string).collect::<Vec<_>>(),
            "the definitions that list extensions, in structural order"
        );

        fab.set_bookends_unavailable("Network access blocked".to_string());
        assert_eq!(fab.bookends(), Err("Network access blocked"), "the registry's account");
    }

    // TEST1293: IDDFS round-trip does not produce paths with 0 cap steps.
    // Identity-only round trips (no real transformation) must be excluded.
    #[test]
    fn test1293_roundtrip_requires_cap_steps() {
        let mut graph = LiveCapFab::new();

        // Only one direction — no round trip possible
        graph.add_cap(&make_test_cap("media:a", "media:b", "a-to-b", "A to B"));

        let source = MediaUrn::from_string("media:a").unwrap();
        let target = MediaUrn::from_string("media:a").unwrap();

        graph.set_bookends(&[source.clone()].into_iter().collect());

        let paths = graph.find_paths_to_exact_target(&source, &target, false, 5, 100).expect("the source is a file type");
        assert!(
            paths.is_empty(),
            "No round-trip should exist when there's no return edge. Got {} paths.",
            paths.len()
        );
    }

    // TEST0121: Step title query filters paths server side
    #[test]
    fn test0121_step_title_query_filters_paths_server_side() {
        let mut graph = LiveCapFab::new();

        graph.add_cap(&make_test_cap("media:a", "media:b", "a-to-b", "Resize"));
        graph.add_cap(&make_test_cap("media:b", "media:c", "b-to-c", "Export"));
        graph.add_cap(&make_test_cap("media:a", "media:d", "a-to-d", "Decimate"));
        graph.add_cap(&make_test_cap("media:d", "media:c", "d-to-c", "Export"));

        let source = MediaUrn::from_string("media:a").unwrap();
        let target = MediaUrn::from_string("media:c").unwrap();

        graph.set_bookends(&[source.clone(), target.clone()].into_iter().collect());

        let paths = graph.find_paths_to_exact_target_with_step_title_query(
            &source,
            &target,
            false,
            5,
            10,
            Some("decimate"),
        ).expect("the source is a file type");

        assert_eq!(
            paths.len(),
            1,
            "Only the path containing a step title matching 'decimate' should be returned. Got {} paths.",
            paths.len()
        );
        assert!(
            paths[0]
                .steps
                .iter()
                .any(|step| step.title().contains("Decimate")),
            "Filtered result must include the matching step title. Got: {:?}",
            paths[0]
                .steps
                .iter()
                .map(|step| step.title())
                .collect::<Vec<_>>()
        );
    }

    // TEST0122: Step title query constrains streaming progress counts
    #[test]
    fn test0122_step_title_query_constrains_streaming_progress_counts() {
        let mut graph = LiveCapFab::new();

        graph.add_cap(&make_test_cap("media:a", "media:b", "a-to-b", "Resize"));
        graph.add_cap(&make_test_cap("media:b", "media:c", "b-to-c", "Export"));
        graph.add_cap(&make_test_cap("media:a", "media:d", "a-to-d", "Decimate"));
        graph.add_cap(&make_test_cap("media:d", "media:c", "d-to-c", "Export"));

        let source = MediaUrn::from_string("media:a").unwrap();
        let target = MediaUrn::from_string("media:c").unwrap();
        let cancelled = std::sync::atomic::AtomicBool::new(false);
        let mut max_paths_found = 0usize;
        let mut emitted_paths = Vec::new();

        graph.set_bookends(&[source.clone(), target.clone()].into_iter().collect());

        let paths = graph.find_paths_streaming_with_step_title_query(
            &source,
            &target,
            false,
            5,
            10,
            Some("decimate"),
            &cancelled,
            |event| match event {
                PathFindingEvent::DepthComplete { paths_found, .. } => {
                    max_paths_found = max_paths_found.max(paths_found);
                }
                PathFindingEvent::PathFound(path) => emitted_paths.push(path),
                PathFindingEvent::Complete { .. } => {}
            },
        ).expect("the source is a file type");

        assert_eq!(
            max_paths_found, 1,
            "Streaming progress must count only paths matching the query. Got {}.",
            max_paths_found
        );
        assert_eq!(
            emitted_paths.len(),
            1,
            "Streaming path events must emit only matching paths. Got {}.",
            emitted_paths.len()
        );
        assert_eq!(
            paths.len(),
            1,
            "Final streaming result must contain only matching paths. Got {}.",
            paths.len()
        );
    }

    // TEST8062: An abstract cap is a dispatch umbrella — never backed by a
    // cartridge and never a runnable graph edge. `LiveCapFab::add_cap` must skip
    // it, or the wizard/planner could offer a path that fails at execution. This
    // fails hard if abstract caps ever leak into the graph.
    #[test]
    fn test8062_abstract_cap_excluded_from_graph() {
        let mut graph = LiveCapFab::new();
        let before = graph.stats();

        let mut abstract_cap = make_test_cap(
            "media:",
            "media:enc=utf8;page;text=prose",
            "disbind",
            "Disbind (abstract)",
        );
        abstract_cap.set_abstract(true);
        graph.add_cap(&abstract_cap);
        assert_eq!(
            graph.stats(),
            before,
            "an abstract cap must not add any node or edge to the runnable graph"
        );

        // A concrete cap in the same family DOES become a runnable edge.
        let concrete = make_test_cap(
            "media:document;ext=pdf",
            "media:enc=utf8;page;text=prose",
            "disbind",
            "Disbind PDF",
        );
        graph.add_cap(&concrete);
        let (n_after, e_after) = graph.stats();
        assert!(
            e_after > before.1,
            "a concrete cap must add a runnable edge"
        );
        assert!(n_after > before.0, "a concrete cap must add graph nodes");
    }

    // TEST12877: a sink is never a step of a path. Discard takes anything and
    // produces nothing; with it in the graph, text reached `media:void`, which
    // conforms to `media:`, and went on into a cap that takes anything — a
    // path to the target through a value that never exists, which the CLI then
    // failed to make into a machine ("has no main output to take").
    #[test]
    fn test12877_a_sink_is_never_a_step_of_a_path() {
        let discard = crate::standard::caps::discard_cap();
        let render = make_test_cap("media:enc=utf8;ext=txt;text=prose", "media:ext=png;image", "render", "Render");
        let thumbnail = make_test_cap("media:", "media:ext=png;image", "thumbnail", "Thumbnail");
        let mut graph = LiveCapFab::new();
        graph.add_cap(&discard);
        graph.add_cap(&render);
        graph.add_cap(&thumbnail);
        graph.set_bookends(&all_bookends(&[render.clone(), thumbnail.clone()]));
        assert_eq!(graph.edges.len(), 2, "the sink adds no edge: {:?}", graph.edges);

        let text = MediaUrn::from_string("media:enc=utf8;ext=txt;text=prose").unwrap();
        let png = MediaUrn::from_string("media:ext=png;image").unwrap();
        let paths = graph.find_paths_to_exact_target(&text, &png, false, 4, 50).expect("the source is a file type");
        let titles: Vec<Vec<String>> = paths
            .iter()
            .map(|p| p.steps.iter().map(|s| s.title()).collect())
            .collect();
        // Render, thumbnail on the text itself, and a thumbnail of what was rendered.
        assert_eq!(titles, [vec!["Render"], vec!["Thumbnail"], vec!["Render", "Thumbnail"]]);
        for path in &paths {
            for step in &path.steps {
                assert!(!step.to_spec.is_void(), "a step to media:void: {titles:?}");
            }
        }
    }

    // TEST8433: a strand the planner finds through a patch is written as a
    // machine that reads back with the types it was planned with: a JSON list
    // of records file converted to YAML and saved as a YAML list of records
    // writes notation whose input is a JSON list of records and whose node
    // between the steps is a YAML list of records, content and no file.
    #[test]
    fn test8433_a_strand_through_a_patch_writes_notation_that_reads_back() {
        use crate::machine::test_fixtures::{build_cap, media, registry_with};
        let json_to_yaml = r#"cap:convert-format;effect=patch;in="media:enc=utf8;fmt=json";json-to-yaml;out="media:enc=utf8;fmt=yaml;!ext""#;
        let save = r#"cap:in="media:enc=utf8;fmt=yaml;list;record;!ext";out="media:enc=utf8;ext=yaml;fmt=yaml;list;record";save-as-yaml"#;
        let caps = vec![
            build_cap(json_to_yaml, "json to yaml", &["media:enc=utf8;fmt=json"], "media:enc=utf8;fmt=yaml;!ext"),
            build_cap(
                save,
                "save as yaml list of records",
                &["media:enc=utf8;fmt=yaml;list;record;!ext"],
                "media:enc=utf8;ext=yaml;fmt=yaml;list;record",
            ),
        ];
        let source = media("media:enc=utf8;ext=json;fmt=json;list;record");
        let target = media("media:enc=utf8;ext=yaml;fmt=yaml;list;record");
        let mut fab = LiveCapFab::new();
        fab.sync_from_caps(&caps, &[source.clone(), target.clone()].into_iter().collect());
        let registry = registry_with(caps);

        let strands = fab.find_paths_to_exact_target(&source, &target, false, 4, 10).expect("the source is a file type");
        let strand = strands
            .iter()
            .find(|strand| strand.cap_step_count == 2)
            .unwrap_or_else(|| panic!("JSON to YAML, then the save, is a route: {strands:?}"));
        let notation = strand.to_machine_notation(&registry).expect("the strand is written as a machine");
        let machine = crate::machine::parse_machine(&notation, &registry)
            .unwrap_or_else(|e| panic!("{notation} must read back: {e}"));
        let read = &machine.strands()[0];
        let inputs = read.input_anchors();
        assert_eq!(inputs.len(), 1, "{notation}");
        assert!(
            inputs[0].is_equivalent(&media("media:enc=utf8;fmt=json;list;record")),
            "{notation}: the input is {}",
            inputs[0]
        );
        let to_yaml = read
            .edges()
            .iter()
            .find(|edge| edge.cap_urn.is_equivalent(&CapUrn::from_string(json_to_yaml).unwrap()))
            .expect("the patch is a step");
        let middle = read.node_urn(to_yaml.outputs[0].node);
        assert!(
            middle.is_equivalent(&media("media:enc=utf8;!ext;fmt=yaml;list;record")),
            "{notation}: the node between the steps is {middle}"
        );
    }

    /// A PDF filing read into JSON filing content, a patch that re-serializes
    /// any JSON as YAML, and a save of a YAML record as a file: the only route
    /// from the PDF to the YAML record file passes through YAML filing
    /// content, a type no cap declares.
    fn filing_through_a_patch() -> (Vec<Cap>, MediaUrn, MediaUrn, MediaUrn) {
        use crate::machine::test_fixtures::{build_cap, media};
        let caps = vec![
            build_cap(
                r#"cap:in="media:document;ext=pdf";out="media:enc=utf8;filing-content;fmt=json;record";read-filing-pdf"#,
                "read filing",
                &["media:document;ext=pdf"],
                "media:enc=utf8;filing-content;fmt=json;record",
            ),
            build_cap(
                r#"cap:convert-format;effect=patch;in="media:enc=utf8;fmt=json";json-to-yaml;out="media:enc=utf8;fmt=yaml;!ext""#,
                "json to yaml",
                &["media:enc=utf8;fmt=json"],
                "media:enc=utf8;fmt=yaml;!ext",
            ),
            build_cap(
                r#"cap:in="media:enc=utf8;fmt=yaml;record";out="media:enc=utf8;ext=yaml;fmt=yaml;record";save-as-yaml"#,
                "save as yaml record",
                &["media:enc=utf8;fmt=yaml;record"],
                "media:enc=utf8;ext=yaml;fmt=yaml;record",
            ),
        ];
        (
            caps,
            media("media:document;ext=pdf"),
            media("media:enc=utf8;ext=yaml;fmt=yaml;record"),
            media("media:enc=utf8;!ext;filing-content;fmt=yaml;record"),
        )
    }

    /// Every type a cap of `caps` declares: what a registry holding them
    /// publishes, since a cap is held only with each type it names.
    fn declared_types(caps: &[Cap]) -> Vec<MediaUrn> {
        caps.iter()
            .flat_map(|cap| [cap.urn.in_spec().to_string(), cap.urn.out_spec().to_string()])
            .map(|urn| MediaUrn::from_string(&urn).expect("a cap side is a media URN"))
            .collect()
    }

    // TEST8580: a host's graph restricted to the types it can name takes no
    // step to a type the fabric publishes no definition for. A PDF filing
    // whose only route to a YAML record file passes through YAML filing
    // content reaches that file over every type, and not over the named
    // ones: the target is not offered, no route to it is found, and the
    // answer names it as left out and the YAML filing content as why. Once
    // YAML filing content is published, the target is offered again.
    #[test]
    fn test8580_a_named_graph_takes_no_step_to_an_unnamed_type() {
        let (caps, pdf, yaml_file, yaml_filing) = filing_through_a_patch();
        let mut fab = LiveCapFab::new();
        fab.sync_from_caps(&caps, &[pdf.clone(), yaml_file.clone()].into_iter().collect());

        let every = fab.get_reachable_targets(&pdf, false, 4).expect("a PDF is a file type");
        assert!(every.targets.iter().any(|t| t.media_def.is_equivalent(&yaml_file)), "the model's graph reaches the YAML record file");
        assert!(every.excluded.is_empty() && every.unnamed.is_empty(), "an unrestricted graph leaves nothing out");

        fab.restrict_to_named(declared_types(&caps));
        assert!(!fab.names(&yaml_filing), "no cap declares YAML filing content");
        let named = fab.get_reachable_targets(&pdf, false, 4).expect("a PDF is a file type");
        assert!(
            !named.targets.iter().any(|t| t.media_def.is_equivalent(&yaml_file)),
            "a target reached only through an unnamed type is not offered: {:?}",
            named.targets.iter().map(|t| t.media_def.to_string()).collect::<Vec<_>>()
        );
        assert_eq!(named.excluded.len(), 1, "{:?}", named.excluded);
        assert!(named.excluded[0].is_equivalent(&yaml_file), "{:?}", named.excluded);
        assert!(named.unnamed.iter().any(|u| u.is_equivalent(&yaml_filing)), "{:?}", named.unnamed);
        let routes = fab.find_paths_to_exact_target(&pdf, &yaml_file, false, 4, 10).expect("a PDF is a file type");
        assert!(routes.is_empty(), "no route passes through an unnamed node: {routes:?}");

        let mut published = declared_types(&caps);
        published.push(yaml_filing.clone());
        fab.restrict_to_named(published);
        let named = fab.get_reachable_targets(&pdf, false, 4).expect("a PDF is a file type");
        assert!(named.targets.iter().any(|t| t.media_def.is_equivalent(&yaml_file)), "a published type is a step like any other");
        assert!(named.excluded.is_empty(), "{:?}", named.excluded);
    }

    // TEST8581: a host's rebuild restricts its graph to the media its
    // registry's manifest publishes: the types the manifest lists are named,
    // and YAML filing content, which it does not list, is not.
    #[tokio::test]
    async fn test8581_a_rebuild_names_the_types_the_manifest_publishes() {
        use crate::machine::test_fixtures::registry_with;
        let (caps, _pdf, _yaml_file, yaml_filing) = filing_through_a_patch();
        let registry = registry_with(caps.clone());
        for urn in declared_types(&caps) {
            registry
                .list_media_in_manifest_for_test(&urn.reference_base().to_string(), 1)
                .expect("the test manifest lists the media");
        }
        let advertised: Vec<String> = caps.iter().map(|cap| cap.urn.to_string()).collect();
        let mut graph = LiveCapFab::new();
        let outcome = graph.sync_from_cap_urns(&advertised, &Arc::new(registry)).await;
        assert_eq!(outcome.in_the_graph, caps.len(), "{outcome:?}");
        assert!(matches!(graph.step_types(), StepTypes::Named(_)), "a host's graph is restricted to what it can name");
        for urn in declared_types(&caps) {
            assert!(graph.names(&urn), "the manifest publishes {urn}");
        }
        assert!(!graph.names(&yaml_filing), "the manifest publishes no YAML filing content");
    }
}
