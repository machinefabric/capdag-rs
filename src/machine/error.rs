//! Error types for machine notation parsing, resolution, and serialization.

use thiserror::Error;

use crate::planner::StepToken;

/// A member of a wiring whose arg the types alone do not decide.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UndecidedMember {
    /// The node, as the notation named it. `None` where no notation is at
    /// hand (a strand resolved from a planner path): the member is then
    /// known by its type alone.
    pub node: Option<String>,
    /// The media URN the member holds.
    pub source_urn: String,
    /// The args — or, for a machine in step position, the inputs — it could
    /// go to, by name, in the order the definition declares them.
    pub could_be: Vec<String>,
}

impl UndecidedMember {
    fn said(&self, name: Names<'_>) -> String {
        let could_be = self.could_be.join(" or ");
        match &self.node {
            Some(node) => format!("{node} ({}) could be {could_be}", name(&self.source_urn)),
            None => format!("a value of type {} could be {could_be}", name(&self.source_urn)),
        }
    }
}

/// What a URN is called where an error is said: a cap by the name a step is
/// written by, a media type by its short name. The place that knows the
/// fabric's names gives them; without one a URN stands for itself.
pub type Names<'a> = &'a dyn Fn(&str) -> String;

fn all_said(members: &[UndecidedMember], name: Names<'_>) -> String {
    members.iter().map(|member| member.said(name)).collect::<Vec<_>>().join("; ")
}

/// The names there are of `what`, or that there are none.
fn listed(what: &str, names: &[String]) -> String {
    if names.is_empty() {
        format!("it has no {what}")
    } else {
        format!("its {what} are: {}", names.join(", "))
    }
}

/// Why one type an arg may be of does not take a constant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConstantRefusal {
    pub media_urn: String,
    pub why: WhyRefused,
}

/// Why a type does not take a value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WhyRefused {
    /// The registry holds no definition to check the value by.
    Undefined,
    /// What the definition asks for and the value does not have, in words.
    Breaks(String),
}

/// Why a constant is refused, in words: by the rule alone where the arg is of
/// one type, and by each type where it may be of several.
fn why_refused(refusals: &[ConstantRefusal], name: Names<'_>) -> String {
    let said = |refusal: &ConstantRefusal| match &refusal.why {
        WhyRefused::Undefined => {
            format!("the fabric has no definition of {}, so it cannot be checked", name(&refusal.media_urn))
        }
        WhyRefused::Breaks(why) if refusals.len() == 1 => why.clone(),
        WhyRefused::Breaks(why) => format!("as {}, {why}", name(&refusal.media_urn)),
    };
    refusals.iter().map(said).collect::<Vec<_>>().join("; ")
}

/// Errors raised when building or resolving a `Machine`.
///
/// These cover anchor-realization (computing each `MachineStrand`'s
/// resolved DAG via the source-to-arg matching algorithm) and
/// downstream invariants on the resulting machine. They are
/// distinct from `MachineSyntaxError`, which covers lexical and
/// grammatical failures of the notation parser.
#[derive(Debug)]
pub enum MachineAbstractionError {
    /// The strand or wiring set contains no Cap step (no edge to
    /// resolve). A machine must declare at least one capability.
    NoCapabilitySteps,

    /// A cap URN referenced by a strand or a wiring could not be
    /// found in the cap registry's in-memory cache. Resolution
    /// requires the cap definition (specifically its `args` list)
    /// to compute source-to-arg assignment.
    UnknownCap { cap_urn: String },

    /// A definition the machine needs — a cap, a media def, a cap alias, the
    /// display alias of a cap or a media type — is in the registry and could
    /// not be had from it: its fetch was refused or got no answer, it is not
    /// fetched yet, or a lock of the registry is poisoned. `error` says which,
    /// with the URL, the status and the fabric manifest version where a fetch
    /// failed, and the lock where one is poisoned. Never raised for a
    /// definition the registry does not hold.
    DefinitionUnavailable {
        urn: String,
        error: crate::fabric::registry::FabricRegistryError,
    },

    /// A source URN does not conform to any of the cap's input
    /// argument media URNs. The source has no valid slot to be
    /// assigned to.
    UnmatchedSourceInCapArgs {
        strand_index: usize,
        cap_urn: String,
        source_urn: String,
    },

    /// The minimum-cost assignment of the unnamed members to the cap's args
    /// is not unique: the types do not say which arg some member is for.
    /// The notation cannot be resolved deterministically, and where a member
    /// stands is never a tiebreak. `members` are the ones to name, each with
    /// the args it could go to.
    AmbiguousMachineNotation {
        strand_index: usize,
        cap_urn: String,
        members: Vec<UndecidedMember>,
    },

    /// The resolved data-flow graph of a strand contains a cycle.
    /// A planner-produced strand cannot trigger this; only
    /// programmatic misconstruction or notation that wires a cap's
    /// output back into one of its own ancestors can.
    CyclicMachineStrand { strand_index: usize },

    /// A media URN appearing as a node in the resolved strand has
    /// no cached entry in the media registry. Render-payload
    /// emission must have a display title for every node and we
    /// never synthesize titles from URN strings.
    UncachedMediaDef { media_urn: String },

    /// A cap URN referenced by an edge has no cached entry in the
    /// cap registry. Render-payload emission must have a display
    /// title for every edge.
    UncachedCap { cap_urn: String },

    /// The names a machine's text gave its nodes do not describe the
    /// machine: a strand named that it does not have, a node named twice or
    /// not at all.
    NodeNamesMismatch { details: String },

    /// A cap could not be applied to the runtime input media flowing into it while
    /// realizing a strand — the declared input/output specs are incompatible with the
    /// concrete upstream media. Realization cannot invent a valid data type, so it
    /// fails hard rather than guessing.
    RuntimeMediaInference {
        strand_index: usize,
        cap_urn: String,
        runtime_input: String,
        reason: String,
    },

    /// A member names an arg the step's cap does not declare. A name is the
    /// label the definition gives an arg; nothing else is one.
    UnknownArgName {
        strand_index: usize,
        cap_urn: String,
        name: String,
        declared: Vec<String>,
    },

    /// A target names an output the step's cap does not declare.
    UnknownOutputName {
        strand_index: usize,
        cap_urn: String,
        name: String,
        declared: Vec<String>,
    },

    /// A strand step takes an output, by its media URN, that the step's cap
    /// does not declare as one of its other outputs.
    UnknownStrandOutput {
        strand_index: usize,
        cap_urn: String,
        output_urn: String,
        declared: Vec<String>,
    },

    /// A named member does not fit the type that arg accepts: a node a step
    /// gave does not satisfy it, or a node the text typed does not conform to
    /// it.
    SourceDoesNotConformToArg {
        strand_index: usize,
        cap_urn: String,
        name: String,
        accepts: String,
        source_urn: String,
    },

    /// A constant does not satisfy the validation of the arg it is bound to.
    ConstantFailsValidation {
        strand_index: usize,
        cap_urn: String,
        name: String,
        constant: String,
        /// Why, by each type the arg may be of: a constant is bound when any
        /// of them takes it.
        refusals: Vec<ConstantRefusal>,
    },

    /// An arg that takes a single value is named by two members. Only an arg
    /// that takes a sequence gathers several.
    ArgBoundTwice {
        strand_index: usize,
        cap_urn: String,
        name: String,
        count: usize,
    },

    /// A step whose cap takes an input is given no member for it.
    MainInputUnbound {
        strand_index: usize,
        cap_urn: String,
        main_input: String,
    },

    /// Two targets of one wiring take the same output.
    OutputTakenTwice {
        strand_index: usize,
        cap_urn: String,
        output: String,
    },

    /// An unnamed target takes the main output of a step whose cap has none
    /// (`out=media:void`).
    NoMainOutput {
        strand_index: usize,
        cap_urn: String,
    },

    /// A step with `retry` whose cap declares a streaming output. A retried
    /// step's outputs are held until an attempt succeeds, and an output that
    /// may be unbounded cannot be held.
    RetryOnStreamingStep {
        strand_index: usize,
        cap_urn: String,
        retry: u32,
        output: String,
    },

    /// A wiring holds an unnamed member that nothing produces and whose arg
    /// nothing decides: a second such member, or one beside a named member
    /// that bound the main input. Nothing says which arg an unnamed input of
    /// the machine is for, except that a step's one data input is its main one.
    UntypedMachineInput {
        position: usize,
        cap_urn: String,
        members: Vec<String>,
    },

    /// A machine header's reference does not resolve: the host's machine
    /// source holds no machine under it.
    UnknownMachineReference {
        alias: String,
        reference: String,
        details: String,
    },

    /// A machine includes itself, directly or through others. `chain` is
    /// every machine on the way round, from the first to the one that closes
    /// the circle.
    CyclicMachineReference { chain: Vec<String> },

    /// A machine named in a header is not itself a valid machine.
    InvalidIncludedMachine {
        alias: String,
        reference: String,
        error: Box<MachineParseError>,
    },

    /// A policy is written on a step that is another machine. It would have
    /// to mean one thing for every step inside.
    PolicyOnMachine { position: usize, alias: String },

    /// A member names an input the machine in step position does not have.
    UnknownMachineInput {
        position: usize,
        alias: String,
        name: String,
        declared: Vec<String>,
    },

    /// A target names an output the machine in step position does not have.
    UnknownMachineOutput {
        position: usize,
        alias: String,
        name: String,
        declared: Vec<String>,
    },

    /// An input of a machine in step position is not bound by exactly one
    /// member: nothing is given to it, or more than one member is.
    MachineInputBinding {
        position: usize,
        alias: String,
        input: String,
        count: usize,
    },

    /// Two targets of one wiring take the same output of a machine.
    MachineOutputTakenTwice {
        position: usize,
        alias: String,
        output: String,
    },

    /// An unnamed target of a machine in step position, where the wiring's
    /// other targets leave more than one output, or none. A machine has no
    /// main output: an unnamed target takes the one output left.
    UnnamedMachineTarget {
        position: usize,
        alias: String,
        left: Vec<String>,
    },

    /// An unnamed member of a machine in step position that nothing gives a
    /// type. A machine has no main input, so its unnamed members are matched
    /// by type alone, and this one has none to be matched by.
    UntypedMachineMember {
        position: usize,
        alias: String,
        members: Vec<String>,
    },

    /// An unnamed member of a machine in step position conforms to no input
    /// left for it.
    UnmatchedMachineMember {
        position: usize,
        alias: String,
        source_urn: String,
    },

    /// The unnamed members of a machine in step position fit its inputs in
    /// more than one way. `members` are the ones to name, each with the
    /// inputs it could go to.
    AmbiguousMachineMembers {
        position: usize,
        alias: String,
        members: Vec<UndecidedMember>,
    },

    /// A named member does not fit the type of the machine input it names: a
    /// node a step gave does not satisfy it, or a node the text typed does not
    /// conform to it.
    SourceDoesNotConformToMachineInput {
        position: usize,
        alias: String,
        name: String,
        accepts: String,
        source_urn: String,
    },

    /// The wirings that touch a node give it two URNs neither of which is
    /// inside the other.
    NodeMediaConflict {
        node: String,
        first: String,
        second: String,
    },

    /// A cap does not declare its input: no argument declares a `Stdin` source whose
    /// URN is the cap's `in=`. The main input is the value piped in on stdin, so the
    /// main arg always declares a stdin source carrying `in=` (its declared slot URN
    /// may differ — e.g. a file-path slot whose piped content is `in=`). A cap without
    /// such an arg cannot receive its input to thread the strand's runtime media.
    CapDoesNotDeclareInput {
        strand_index: usize,
        cap_urn: String,
    },

    /// A strand's edges do not form a data-flow graph whose every source is reachable
    /// (an unreachable edge, or a source whose producer never becomes available).
    DisconnectedStrand { strand_index: usize },

    /// The explicit cardinality boundary carried by a resolved `Strand` does not
    /// agree with the cardinality derived from the fabric definitions. A boundary
    /// identity may neither be discarded nor attached to a scalar edge.
    ForEachShapeMismatch {
        strand_index: usize,
        cap_urn: String,
        has_explicit_boundary: bool,
        is_loop: bool,
    },

    /// A cardinality transition was not followed by the cap it qualifies.
    DanglingForEach {
        strand_index: usize,
        token_id: StepToken,
    },

    /// Two ForEach boundaries cannot qualify the same cap step.
    ConsecutiveForEach {
        strand_index: usize,
        previous_token_id: StepToken,
        token_id: StepToken,
    },

    /// Anchor binding: the number of run-supplied sources does not equal the number
    /// of input anchors. A run binds exactly one source per input anchor — no
    /// positional guessing, no partial binding.
    SourceAnchorCountMismatch {
        strand_index: usize,
        sources: usize,
        anchors: usize,
    },

    /// Anchor binding: a source cannot be bound — either it conforms to no input
    /// anchor, or no assignment exists in which every source claims a distinct
    /// conforming anchor.
    UnbindableAnchorSource {
        strand_index: usize,
        source_urn: String,
    },

    /// Anchor binding: the minimum-cost source-to-input-anchor assignment is not
    /// unique. Two distinct assignments tie; binding cannot be decided
    /// deterministically and source order is never used as a tiebreaker.
    AmbiguousAnchorBinding { strand_index: usize },
}

/// Errors raised during lexical / grammatical parsing of machine
/// notation.
///
/// These represent failures BEFORE the parser hands the wiring
/// set to the resolver. Resolution-level failures (cap not in
/// registry, ambiguous matching, cyclic strand, …) are reported
/// as `MachineAbstractionError`.
#[derive(Debug)]
pub enum MachineSyntaxError {
    /// Input string is empty or contains only whitespace.
    Empty,

    /// A cap URN in a header statement failed to parse.
    InvalidCapUrn { alias: String, details: String },

    /// A wiring statement references a name that is neither a local
    /// header alias nor a registered cap alias in the fabric registry.
    UndefinedAlias { alias: String },

    /// A wiring's cap-position name resolved to a fabric alias, but that
    /// alias points at a media URN rather than a cap URN. The cap position
    /// requires a cap.
    AliasNotACap { alias: String, target: String },

    /// Two header statements define the same alias.
    DuplicateAlias {
        alias: String,
        first_position: usize,
    },

    /// A media URN referenced in a header failed to parse.
    InvalidMediaUrn { alias: String, details: String },

    /// The parsed machine has headers but no wirings.
    NoEdges,

    /// A wiring references an alias used as a node name that
    /// collides with a header alias.
    NodeAliasCollision { name: String, alias: String },

    /// PEG parse error from the pest grammar.
    ParseError { details: String },

    /// A machine header names another machine, and the notation is being read
    /// with nothing to resolve the reference against.
    MachineReferenceWithoutSource { alias: String, reference: String },

    /// A constant appears as a member without a name. A constant has no type
    /// to be matched by: it says which arg it is for.
    UnnamedConstant { constant: String, position: usize },

    /// A node is named `true`, `false` or `null`: the words the notation
    /// reads as constants.
    ReservedNodeName { name: String, position: usize },

    /// More than one target of a wiring is unnamed. The unnamed target takes
    /// the step's main output, and a step has one.
    SeveralUnnamedTargets {
        position: usize,
        targets: Vec<String>,
    },

    /// A step policy has an unknown key, a repeated key, or a value outside
    /// the table.
    InvalidPolicy {
        step: String,
        position: usize,
        details: String,
    },
}

impl MachineAbstractionError {
    /// The error in words, each cap and media type called what `name` calls
    /// it. This is the one text of the error: `Display` is it with every URN
    /// standing for itself.
    pub fn said(&self, name: Names<'_>) -> String {
        match self {
            Self::NoCapabilitySteps => "the machine has no step: write one, [input -> step -> output]".to_string(),
            Self::UnknownCap { cap_urn } => format!("there is no capability {}", name(cap_urn)),
            Self::DefinitionUnavailable { urn, error } => {
                format!("the definition of {} could not be read from the fabric: {error}", name(urn))
            }
            Self::UnmatchedSourceInCapArgs { cap_urn, source_urn, .. } => {
                format!("the step {} takes nothing of type {}", name(cap_urn), name(source_urn))
            }
            Self::AmbiguousMachineNotation { cap_urn, members, .. } => format!(
                "what is given to the step {} could be for more than one of its options, so name each, (option=value): {}",
                name(cap_urn),
                all_said(members, name)
            ),
            Self::CyclicMachineStrand { .. } => {
                "the steps of the machine go round in a circle: one waits for what comes after it".to_string()
            }
            Self::UncachedMediaDef { media_urn } => {
                format!("the fabric has no title for the type {}, so the machine cannot be drawn", name(media_urn))
            }
            Self::UncachedCap { cap_urn } => {
                format!("the fabric has no title for the step {}, so the machine cannot be drawn", name(cap_urn))
            }
            Self::NodeNamesMismatch { details } => format!("the names of the values are not those of the machine: {details}"),
            Self::RuntimeMediaInference { cap_urn, runtime_input, reason, .. } => {
                format!("the step {} cannot be given {}: {reason}", name(cap_urn), name(runtime_input))
            }
            Self::UnknownArgName { cap_urn, name: option, declared, .. } => {
                format!("the step {} has no option {option}; {}", name(cap_urn), listed("options", declared))
            }
            Self::UnknownOutputName { cap_urn, name: output, declared, .. } => {
                format!("the step {} has no output {output}; {}", name(cap_urn), listed("outputs", declared))
            }
            Self::UnknownStrandOutput { cap_urn, output_urn, declared, .. } => {
                let declared: Vec<String> = declared.iter().map(|urn| name(urn)).collect();
                format!("the step {} has no other output {}; {}", name(cap_urn), name(output_urn), listed("outputs", &declared))
            }
            Self::SourceDoesNotConformToArg { cap_urn, name: option, accepts, source_urn, .. } => format!(
                "the option {option} of the step {} takes {}, and is given {}",
                name(cap_urn),
                name(accepts),
                name(source_urn)
            ),
            Self::ConstantFailsValidation { cap_urn, name: option, constant, refusals, .. } => {
                format!("the option {option} of the step {} cannot be {constant}: {}", name(cap_urn), why_refused(refusals, name))
            }
            Self::ArgBoundTwice { cap_urn, name: option, count, .. } => {
                format!("the option {option} of the step {} takes one value, and is given {count}", name(cap_urn))
            }
            Self::MainInputUnbound { cap_urn, main_input, .. } => {
                format!("the step {} is given no input: it takes {}", name(cap_urn), name(main_input))
            }
            Self::OutputTakenTwice { cap_urn, output, .. } => {
                format!("the output {output} of the step {} is given two names", name(cap_urn))
            }
            Self::NoMainOutput { cap_urn, .. } => {
                format!("the step {} gives nothing, so what follows it is (): [input -> step -> ()]", name(cap_urn))
            }
            Self::RetryOnStreamingStep { cap_urn, retry, output, .. } => format!(
                "the step {} cannot have retry={retry}: its output {output} is sent as it is made, and a step that is tried again keeps its output back until it succeeds",
                name(cap_urn)
            ),
            Self::UntypedMachineInput { cap_urn, members, .. } => format!(
                "nothing says which options of the step {} these are for, so name each, (option=value): {}",
                name(cap_urn),
                members.join(", ")
            ),
            Self::UnknownMachineReference { alias, reference, details } => {
                format!("the machine {alias}, \"{reference}\", could not be found: {details}")
            }
            Self::CyclicMachineReference { chain } => format!("a machine includes itself: {}", chain.join(" -> ")),
            Self::InvalidIncludedMachine { alias, reference, error } => {
                format!("the machine {alias}, \"{reference}\", has a mistake: {}", error.said(name))
            }
            Self::PolicyOnMachine { alias, .. } => {
                format!("{alias} is a machine, and {{…}} is written on it: write it on the steps inside {alias}")
            }
            Self::UnknownMachineInput { alias, name: input, declared, .. } => {
                format!("the machine {alias} has no input {input}; {}", listed("inputs", declared))
            }
            Self::UnknownMachineOutput { alias, name: output, declared, .. } => {
                format!("the machine {alias} has no output {output}; {}", listed("outputs", declared))
            }
            Self::MachineInputBinding { alias, input, count, .. } => {
                format!("the input {input} of the machine {alias} takes exactly one value, and is given {count}")
            }
            Self::MachineOutputTakenTwice { alias, output, .. } => {
                format!("the output {output} of the machine {alias} is given two names")
            }
            Self::UnnamedMachineTarget { alias, left, .. } if left.is_empty() => {
                format!("the machine {alias} has no output left to give a name")
            }
            Self::UnnamedMachineTarget { alias, left, .. } => format!(
                "the machine {alias} has {} outputs left, so say which, (output=name): {}",
                left.len(),
                left.join(", ")
            ),
            Self::UntypedMachineMember { alias, members, .. } => format!(
                "nothing says which inputs of the machine {alias} these are for, so name each, (input=value): {}",
                members.join(", ")
            ),
            Self::UnmatchedMachineMember { alias, source_urn, .. } => {
                format!("the machine {alias} has no input left that takes {}", name(source_urn))
            }
            Self::AmbiguousMachineMembers { alias, members, .. } => format!(
                "what is given to the machine {alias} could be for more than one of its inputs, so name each, (input=value): {}",
                all_said(members, name)
            ),
            Self::SourceDoesNotConformToMachineInput { alias, name: input, accepts, source_urn, .. } => format!(
                "the input {input} of the machine {alias} takes {}, and is given {}",
                name(accepts),
                name(source_urn)
            ),
            Self::NodeMediaConflict { node, first, second } => {
                format!("{node} would have to be both {} and {}, and nothing is both", name(first), name(second))
            }
            Self::CapDoesNotDeclareInput { cap_urn, .. } => {
                format!("the definition of {} does not say how it is given its input", name(cap_urn))
            }
            Self::DisconnectedStrand { .. } => "a step of the machine is given what no step before it makes".to_string(),
            Self::ForEachShapeMismatch { cap_urn, has_explicit_boundary, is_loop, .. } => format!(
                "whether the step {} runs once for each item is said in two ways (written: {has_explicit_boundary}, by its definition: {is_loop})",
                name(cap_urn)
            ),
            Self::DanglingForEach { token_id, .. } => format!("nothing follows the for-each step '{token_id}'"),
            Self::ConsecutiveForEach { previous_token_id, token_id, .. } => {
                format!("the for-each step '{token_id}' follows another, '{previous_token_id}', with no step between them")
            }
            Self::SourceAnchorCountMismatch { sources, anchors, .. } => {
                format!("the machine takes {anchors} input(s), and is given {sources}")
            }
            Self::UnbindableAnchorSource { source_urn, .. } => {
                format!("no input of the machine is left that takes {}", name(source_urn))
            }
            Self::AmbiguousAnchorBinding { .. } => {
                "what is given could be for more than one input of the machine: say which, --input <name>=<value>".to_string()
            }
        }
    }

    /// The cap of the step the error is about, when it is about one the fabric defines.
    pub fn step(&self) -> Option<&str> {
        match self {
            Self::UnmatchedSourceInCapArgs { cap_urn, .. }
            | Self::AmbiguousMachineNotation { cap_urn, .. }
            | Self::RuntimeMediaInference { cap_urn, .. }
            | Self::UnknownArgName { cap_urn, .. }
            | Self::UnknownOutputName { cap_urn, .. }
            | Self::UnknownStrandOutput { cap_urn, .. }
            | Self::SourceDoesNotConformToArg { cap_urn, .. }
            | Self::ConstantFailsValidation { cap_urn, .. }
            | Self::ArgBoundTwice { cap_urn, .. }
            | Self::MainInputUnbound { cap_urn, .. }
            | Self::OutputTakenTwice { cap_urn, .. }
            | Self::NoMainOutput { cap_urn, .. }
            | Self::RetryOnStreamingStep { cap_urn, .. }
            | Self::UntypedMachineInput { cap_urn, .. } => Some(cap_urn),
            _ => None,
        }
    }
}

impl std::fmt::Display for MachineAbstractionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.said(&str::to_string))
    }
}

impl std::error::Error for MachineAbstractionError {}

impl MachineSyntaxError {
    /// The error in words, as [`MachineAbstractionError::said`] says one.
    pub fn said(&self, name: Names<'_>) -> String {
        match self {
            Self::Empty => "the machine is empty: write a step, [input -> step -> output]".to_string(),
            Self::InvalidCapUrn { alias, details } => format!("the cap: URN given the name {alias} is not a capability's: {details}"),
            Self::UndefinedAlias { alias } => format!("there is no capability named {alias}"),
            Self::AliasNotACap { alias, target } => {
                let named = name(target);
                let type_named = if &named == alias { String::new() } else { format!(" ({named})") };
                format!("{alias} is a type{type_named}, not a capability, and stands where a step belongs: [input -> step -> output]")
            }
            Self::DuplicateAlias { alias, first_position } => {
                format!("the name {alias} is given twice, first in statement {}", first_position + 1)
            }
            Self::InvalidMediaUrn { alias, details } => format!("a type in the definition of the step {alias} cannot be read: {details}"),
            Self::NoEdges => "the machine names capabilities and has no step: write one, [input -> step -> output]".to_string(),
            Self::NodeAliasCollision { name: node, .. } => {
                format!("{node} names both a capability and a value of the machine: give the value another name")
            }
            Self::ParseError { details } => details.clone(),
            Self::MachineReferenceWithoutSource { alias, reference } => {
                format!("the machine {alias} is in \"{reference}\", and other machines cannot be read from here")
            }
            Self::UnnamedConstant { constant, position } => format!(
                "statement {} does not say which option {constant} is for: write option={constant}",
                position + 1
            ),
            Self::ReservedNodeName { name: node, position } => {
                format!("{node} in statement {} is a value of its own, and cannot be a name", position + 1)
            }
            Self::SeveralUnnamedTargets { position, targets } => format!(
                "statement {} takes several outputs without saying which ({}): only the main one needs no name, and another is written output=name",
                position + 1,
                targets.join(", ")
            ),
            Self::InvalidPolicy { step, position, details } => {
                format!("the {{…}} on the step {step} in statement {} is not right: {details}", position + 1)
            }
        }
    }
}

impl std::fmt::Display for MachineSyntaxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.said(&str::to_string))
    }
}

impl std::error::Error for MachineSyntaxError {}

/// Combined error returned by `Machine::from_string`.
///
/// Notation parsing has two phases: lexical/grammatical (yields
/// `MachineSyntaxError`) and resolution (yields
/// `MachineAbstractionError`). This enum is the union returned
/// from `Machine::from_string` and `parse_machine` so callers can
/// branch on either kind of failure.
#[derive(Debug, Error)]
pub enum MachineParseError {
    #[error(transparent)]
    Syntax(#[from] MachineSyntaxError),

    #[error(transparent)]
    Resolution(#[from] MachineAbstractionError),
}

impl MachineParseError {
    /// The error in words, as [`MachineAbstractionError::said`] says one.
    pub fn said(&self, name: Names<'_>) -> String {
        match self {
            Self::Syntax(error) => error.said(name),
            Self::Resolution(error) => error.said(name),
        }
    }
}

impl MachineAbstractionError {
    /// What a registry lookup of the definition of `urn` that came back
    /// empty-handed means for a machine: `absent` when the registry's answer
    /// is that it holds no such definition, else `DefinitionUnavailable`
    /// carrying what kept it.
    pub(crate) fn from_lookup(
        urn: &str,
        error: crate::fabric::registry::FabricRegistryError,
        absent: impl FnOnce() -> Self,
    ) -> Self {
        match error {
            crate::fabric::registry::FabricRegistryError::NotFound(_) => absent(),
            error => Self::DefinitionUnavailable {
                urn: urn.to_string(),
                error,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // TEST1134: All MachineAbstractionError variants are of type MachineAbstractionError and
    // are convertible to MachineParseError::Resolution. This pins the error hierarchy so a
    // refactor that accidentally changes the type relationship is caught immediately.
    #[test]
    fn test1134_all_abstraction_error_variants_are_machine_abstraction_error() {
        let variants: Vec<MachineAbstractionError> = vec![
            MachineAbstractionError::NoCapabilitySteps,
            MachineAbstractionError::UnknownCap {
                cap_urn: "cap:x".to_string(),
            },
            MachineAbstractionError::UnmatchedSourceInCapArgs {
                strand_index: 0,
                cap_urn: "cap:x".to_string(),
                source_urn: "media:document;ext=pdf".to_string(),
            },
            MachineAbstractionError::AmbiguousMachineNotation {
                strand_index: 1,
                cap_urn: "cap:y".to_string(),
                members: Vec::new(),
            },
            MachineAbstractionError::CyclicMachineStrand { strand_index: 2 },
        ];

        for variant in variants {
            let parse_error: MachineParseError = variant.into();
            assert!(
                matches!(parse_error, MachineParseError::Resolution(_)),
                "every MachineAbstractionError must convert to MachineParseError::Resolution"
            );
        }
    }

    // TEST1147: MachineSyntaxError Display includes position and detail for each variant
    #[test]
    fn test1147_machine_syntax_error_display_is_specific() {
        let err = MachineSyntaxError::InvalidPolicy {
            step: "fetch".to_string(),
            position: 7,
            details: "unknown key 'tries'".to_string(),
        };

        assert_eq!(
            err.to_string(),
            "the {…} on the step fetch in statement 8 is not right: unknown key 'tries'"
        );
    }

    // TEST1148: MachineParseError::from(MachineSyntaxError) preserves the syntax error variant
    #[test]
    fn test1148_machine_parse_error_from_syntax_preserves_variant() {
        let parse_error: MachineParseError = MachineSyntaxError::UndefinedAlias {
            alias: "extract".to_string(),
        }
        .into();

        match parse_error {
            MachineParseError::Syntax(MachineSyntaxError::UndefinedAlias { alias }) => {
                assert_eq!(alias, "extract");
            }
            other => panic!("expected syntax undefined alias, got {other:?}"),
        }
    }

    // TEST1149: MachineParseError::from(MachineAbstractionError) preserves the resolution error variant
    #[test]
    fn test1149_machine_parse_error_from_resolution_preserves_variant() {
        let undecided = |node: Option<&str>| UndecidedMember {
            node: node.map(str::to_string),
            source_urn: "media:enc=utf8".to_string(),
            could_be: vec!["left".to_string(), "right".to_string()],
        };
        let parse_error: MachineParseError = MachineAbstractionError::AmbiguousMachineNotation {
            strand_index: 2,
            cap_urn: "cap:in=\"media:document;ext=pdf\";out=media:text".to_string(),
            members: vec![undecided(Some("a")), undecided(None)],
        }
        .into();
        // What it says is which members to name, and what each could be.
        let said = parse_error.to_string();
        assert!(
            said.ends_with(
                "name each, (option=value): a (media:enc=utf8) could be left or right; \
                 a value of type media:enc=utf8 could be left or right"
            ),
            "{said}"
        );

        match parse_error {
            MachineParseError::Resolution(MachineAbstractionError::AmbiguousMachineNotation {
                strand_index,
                cap_urn,
                members,
            }) => {
                assert_eq!(strand_index, 2);
                assert_eq!(cap_urn, "cap:in=\"media:document;ext=pdf\";out=media:text");
                assert_eq!(members.len(), 2);
            }
            other => panic!("expected ambiguous resolution error, got {other:?}"),
        }
    }
}
