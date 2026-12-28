//! Machine notation serializer — canonical text encoding of
//! a `Machine`.
//!
//! A `Machine` is a `Vec<MachineStrand>` (see `graph.rs`). The
//! serializer walks the strands in declaration order and emits
//! one notation document covering all of them. Two
//! strictly-equivalent `Machine`s produce byte-identical
//! notation, because both the canonical edge order within each
//! strand and the global alias / node-name allocation are
//! deterministic functions of the resolved DAG structure.
//!
//! ## Layout
//!
//! ```text
//! [<global alias 0> <cap-urn 0>]
//! [<global alias 1> <cap-urn 1>]
//! ...
//! [<source nodes> -> <global alias 0> -> <target node>]
//! [<source nodes> -> <global alias 1> -> <target node>]
//! ...
//! ```
//!
//! All headers come first, then all wirings. Both sections
//! traverse strands in `Machine::strands()` order, and within
//! each strand the resolved canonical edge order from
//! `MachineStrand::edges()`.
//!
//! ## Aliases and node names
//!
//! Aliases and node names are opaque labels — see
//! `09-MACHINE-NOTATION.md` §4 for the rationale. The
//! serializer generates them as:
//!
//! - `edge_<global_index>` for each cap edge in the order it
//!   appears in the global walk (across all strands).
//! - `n<global_index>` for each `NodeId` allocated as the walk
//!   visits new data positions.
//!
//! Strand boundaries are unmarked in the notation. The parser
//! recovers them via connected-components analysis on shared
//! node names — and because the serializer assigns each strand
//! a fresh disjoint range of node names, the parser's
//! connected-components partition matches the serializer's
//! strand list exactly. Round-trip preserves both strand order
//! and intra-strand canonical edge order.
//!
//! ## Failure modes
//!
//! Serialization is infallible for any `Machine` that was built
//! through one of the legitimate constructors (`from_strand`,
//! `from_strands`, `from_string`). The `Machine`'s internal
//! invariants (every `NodeId` referenced is in range, every
//! resolved edge points at valid nodes) are established at
//! construction time and cannot be violated by the serializer.

use std::fmt::Write;

use super::error::MachineAbstractionError;
use super::graph::{BindingSource, Machine, MachineEdge, MachineStrand};
use crate::FabricRegistry;

/// Serialization format for machine notation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotationFormat {
    /// Bracketed: each statement wrapped in `[...]`. The
    /// canonical, single-line form used as a stable
    /// identifier. The default for `Machine::to_machine_notation`.
    Bracketed,
    /// Line-based: one statement per line, no brackets. Used
    /// for human-readable / human-editable display.
    LineBased,
}

/// How a cap header renders its cap identity.
///
/// The notation grammar lets a header name a cap either by its full URN or by
/// a registered alias (the parser's async warm-up resolves the alias back to
/// the URN, so both forms round-trip). These two modes pick which.
#[derive(Clone, Copy)]
enum CapRendering<'a> {
    /// Always emit the canonical cap URN. No registry needed. This is the
    /// alias-independent identity form.
    CanonicalUrn,
    /// Emit the cap's display alias when one is registered (shortest, then
    /// alphabetical), falling back to the canonical URN when none exists.
    /// This is the "store aliased" form used by generation and persistence.
    Aliased(&'a FabricRegistry),
}

impl<'a> CapRendering<'a> {
    /// The cap's display alias for this edge, if this rendering aliases AND a
    /// registered alias exists. `None` for canonical rendering or an
    /// un-aliased cap (the caller then emits a synthetic `edge_N` header).
    ///
    /// An aliased cap is referenced directly in the wiring's cap position; the
    /// grammar only permits an alias (a `:`-free token) there, never in a
    /// header (which requires a `cap:` URN), so aliasing implies header-less.
    /// A registry that cannot read its aliases is the error.
    fn cap_alias(&self, edge: &MachineEdge) -> Result<Option<String>, MachineAbstractionError> {
        match self {
            CapRendering::CanonicalUrn => Ok(None),
            CapRendering::Aliased(registry) => display_alias(registry, &edge.cap_urn.to_string()),
        }
    }
}

/// The display alias of `urn`, if it has one; a registry that cannot read
/// its aliases is the error, naming `urn`.
fn display_alias(registry: &FabricRegistry, urn: &str) -> Result<Option<String>, MachineAbstractionError> {
    registry
        .display_alias_for_urn(urn)
        .map_err(|error| MachineAbstractionError::DefinitionUnavailable { urn: urn.to_string(), error })
}

impl Machine {
    /// Serialize this machine to canonical bracketed machine
    /// notation. Two strictly-equivalent machines produce
    /// byte-identical output. Caps are rendered by their canonical
    /// URN (alias-independent identity form).
    pub fn to_machine_notation(&self) -> Result<String, MachineAbstractionError> {
        self.to_machine_notation_formatted(NotationFormat::Bracketed)
    }

    /// Serialize to multi-line bracketed machine notation —
    /// one statement per line, each wrapped in `[...]`.
    /// Functionally equivalent to the canonical bracketed form
    /// but with newlines between statements for readability.
    pub fn to_machine_notation_multiline(&self) -> Result<String, MachineAbstractionError> {
        let plan = build_serialization_plan(self, CapRendering::CanonicalUrn)?;
        emit_multiline(self, &plan)
    }

    /// Serialize this machine to machine notation in the
    /// specified format. Two strictly-equivalent machines
    /// produce byte-identical output for a given format. Caps are
    /// rendered by their canonical URN.
    pub fn to_machine_notation_formatted(
        &self,
        format: NotationFormat,
    ) -> Result<String, MachineAbstractionError> {
        if self.is_empty() {
            return Ok(String::new());
        }
        let plan = build_serialization_plan(self, CapRendering::CanonicalUrn)?;
        match format {
            NotationFormat::Bracketed => emit_bracketed(self, &plan),
            NotationFormat::LineBased => emit_line_based(self, &plan),
        }
    }

    /// Serialize to machine notation rendering each cap by its registered
    /// display alias (shortest name, ties alphabetical) when one exists,
    /// falling back to the canonical URN otherwise. This is the "store
    /// aliased" form: generated and persisted machines use it so the saved
    /// notation reads in terms of aliases. The parser resolves these aliases
    /// back to URNs on load (its async warm-up hydrates the alias cache), so
    /// the form round-trips.
    pub fn to_machine_notation_aliased(
        &self,
        registry: &FabricRegistry,
        format: NotationFormat,
    ) -> Result<String, MachineAbstractionError> {
        if self.is_empty() {
            return Ok(String::new());
        }
        let plan = build_serialization_plan(self, CapRendering::Aliased(registry))?;
        match format {
            NotationFormat::Bracketed => emit_bracketed(self, &plan),
            NotationFormat::LineBased => emit_line_based(self, &plan),
        }
    }
}

impl Machine {
    /// Serialize in alias form, as [`Machine::to_machine_notation_aliased`]
    /// does, with every value under the name `names` gives it: what a person
    /// wrote stays as they wrote it. `names` is what
    /// `parse_machine_with_node_names` gave, strand by strand.
    ///
    /// Each value has exactly one name there, or it is refused. A name that
    /// would not read — one a step is written by, or one that names a value
    /// inside an included machine (`report#1/draft`) — is written as one that
    /// does, on the next free number where it is taken: `summary_2`.
    pub fn to_machine_notation_named(
        &self,
        registry: &FabricRegistry,
        names: &[crate::machine::StrandNodeNames],
        format: NotationFormat,
    ) -> Result<String, MachineAbstractionError> {
        if self.is_empty() {
            return Ok(String::new());
        }
        let mismatch = |details: String| MachineAbstractionError::NodeNamesMismatch { details };
        if names.len() != self.strand_count() {
            return Err(mismatch(format!("{} strands, and names for {}", self.strand_count(), names.len())));
        }
        let mut plan = build_serialization_plan(self, CapRendering::Aliased(registry))?;
        let mut taken: std::collections::HashSet<String> = plan
            .strands
            .iter()
            .flat_map(|strand| strand.edge_tokens.iter().cloned())
            .chain(names.iter().flat_map(|strand| strand.keys().cloned()))
            .collect();
        let steps: std::collections::HashSet<String> =
            plan.strands.iter().flat_map(|strand| strand.edge_tokens.iter().cloned()).collect();
        for (at, (strand, given)) in plan.strands.iter_mut().zip(names).enumerate() {
            let mut named: Vec<Option<String>> = vec![None; strand.node_names.len()];
            let mut in_order: Vec<(&String, &crate::machine::NodeId)> = given.iter().collect();
            in_order.sort();
            for (name, id) in in_order {
                let slot = named
                    .get_mut(*id as usize)
                    .ok_or_else(|| mismatch(format!("strand {at} names node {id}, which it does not have")))?;
                if let Some(other) = slot {
                    return Err(mismatch(format!("strand {at} names node {id} both '{other}' and '{name}'")));
                }
                let mut written = node_identifier(name);
                if written != *name || steps.contains(&written) {
                    let base = written.clone();
                    let mut n = 2usize;
                    while taken.contains(&written) {
                        written = format!("{base}_{n}");
                        n += 1;
                    }
                    taken.insert(written.clone());
                }
                *slot = Some(written);
            }
            strand.node_names = named
                .into_iter()
                .enumerate()
                .map(|(id, name)| name.ok_or_else(|| mismatch(format!("strand {at} gives node {id} no name"))))
                .collect::<Result<_, _>>()?;
        }
        match format {
            NotationFormat::Bracketed => emit_bracketed(self, &plan),
            NotationFormat::LineBased => emit_line_based(self, &plan),
        }
    }
}

/// Per-machine serialization plan: per-strand alias and node-
/// name allocations, all keyed by global indices.
struct SerializationPlan {
    /// One entry per strand. Each strand contributes its own
    /// edge alias names and node names from the global
    /// counters.
    strands: Vec<StrandPlan>,
}

struct StrandPlan {
    /// Cap-position token for each edge in `MachineStrand::edges()`, in the
    /// strand's canonical edge order. Indexed by edge index within the strand.
    /// In `CanonicalUrn` rendering this is always the synthetic `edge_N` (which
    /// requires a header binding it to the cap URN). In `Aliased` rendering it
    /// is the cap's display alias when one exists (used directly in the wiring,
    /// NO header), or `edge_N` otherwise.
    edge_tokens: Vec<String>,
    /// Whether each edge needs a header (`[edge_N cap:...]`). True for synthetic
    /// `edge_N` tokens; false for cap aliases (the wiring references the
    /// registered alias directly, so a header would be redundant — and the
    /// grammar forbids an alias in the header's cap position anyway).
    needs_header: Vec<bool>,
    /// Node name for each `NodeId` in the strand. Indexed by
    /// `NodeId as usize`.
    node_names: Vec<String>,
}

/// The names canonical notation gives the nodes of `strand`, indexed by
/// `NodeId`, numbering on from `next_node`.
///
/// Nodes are named in the order the canonical edge walk first meets them:
/// each edge's sources in assignment order, then its outputs. The name of a
/// node is then a property of the machine, not of the order its nodes
/// happened to be allocated in — two inputs of one type get the same names
/// whichever was written first.
fn canonical_strand_node_names(
    strand: &crate::machine::graph::MachineStrand,
    next_node: &mut usize,
) -> Vec<String> {
    let mut node_names: Vec<Option<String>> = vec![None; strand.nodes().len()];
    for edge in strand.edges() {
        for node in edge.source_nodes().chain(edge.output_nodes()) {
            if node_names[node as usize].is_none() {
                node_names[node as usize] = Some(format!("n{}", next_node));
                *next_node += 1;
            }
        }
    }
    node_names
        .into_iter()
        .map(|name| name.expect("every node of a strand is a source or an output of an edge"))
        .collect()
}

/// The names the aliased form gives the nodes of `strand`: each node is named
/// by its media's display alias (`pdf`, `page-text`), in the order the
/// canonical walk first meets the nodes (`canonical` holds the canonical names,
/// whose numbers give that order). A media with no alias is named by its
/// extension tag, else `value`. A name taken already — by an earlier node, a
/// node of an earlier strand, or a cap token of the wiring — is numbered on:
/// `page`, `page_2`, `page_3`.
fn aliased_strand_node_names(
    strand: &crate::machine::graph::MachineStrand,
    registry: &FabricRegistry,
    canonical: &[String],
    edge_tokens: &[String],
    earlier: &[StrandPlan],
) -> Result<Vec<String>, MachineAbstractionError> {
    let mut taken: std::collections::HashSet<String> = earlier
        .iter()
        .flat_map(|plan| plan.node_names.iter().chain(plan.edge_tokens.iter()))
        .chain(edge_tokens.iter())
        .cloned()
        .collect();
    // Visit the nodes in canonical order: `n<i>`, by `i`.
    let mut order: Vec<usize> = (0..canonical.len()).collect();
    order.sort_by_key(|&id| {
        canonical[id]
            .trim_start_matches('n')
            .parse::<usize>()
            .expect("canonical node names are n<i>")
    });
    let mut names: Vec<String> = vec![String::new(); canonical.len()];
    for id in order {
        let media = strand.node_urn(id as crate::machine::NodeId);
        let base = display_alias(registry, &media.to_string())?
            .or_else(|| media.exact_value("ext").map(str::to_string))
            .map(|name| node_identifier(&name))
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "value".to_string());
        let mut name = base.clone();
        let mut n = 2usize;
        while taken.contains(&name) {
            name = format!("{base}_{n}");
            n += 1;
        }
        taken.insert(name.clone());
        names[id] = name;
    }
    Ok(names)
}

/// `name` as a node identifier of the notation: `(ALPHA | "_") (ALNUM | "_" |
/// "-")*`. Characters outside it become `-`; a leading digit or `-` is
/// prefixed with `_`.
fn node_identifier(name: &str) -> String {
    let mut out: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '-' })
        .collect();
    if out.starts_with(|c: char| c.is_ascii_digit() || c == '-') {
        out.insert(0, '_');
    }
    out
}

impl Machine {
    /// The names canonical notation gives this machine's nodes, strand by
    /// strand: what [`Machine::to_machine_notation`] writes for each node.
    pub fn canonical_node_names(&self) -> Vec<crate::machine::StrandNodeNames> {
        let mut next_node = 0usize;
        self.strands()
            .iter()
            .map(|strand| {
                canonical_strand_node_names(strand, &mut next_node)
                    .into_iter()
                    .enumerate()
                    .map(|(id, name)| (name, id as crate::machine::NodeId))
                    .collect()
            })
            .collect()
    }
}

fn build_serialization_plan(
    machine: &Machine,
    rendering: CapRendering<'_>,
) -> Result<SerializationPlan, MachineAbstractionError> {
    let mut strand_plans: Vec<StrandPlan> = Vec::with_capacity(machine.strand_count());
    let mut next_alias: usize = 0;
    let mut next_node: usize = 0;

    for strand in machine.strands() {
        let mut edge_tokens: Vec<String> = Vec::with_capacity(strand.edges().len());
        let mut needs_header: Vec<bool> = Vec::with_capacity(strand.edges().len());
        for edge in strand.edges() {
            match rendering.cap_alias(edge)? {
                // Cap has a registered alias: use it directly in the wiring
                // (the parser resolves it as a registry cap alias), no header.
                Some(alias) => {
                    edge_tokens.push(alias);
                    needs_header.push(false);
                }
                // No alias (or canonical rendering): synthetic edge token with
                // a header binding it to the cap URN.
                None => {
                    edge_tokens.push(format!("edge_{}", next_alias));
                    needs_header.push(true);
                }
            }
            next_alias += 1;
        }
        let node_names = match &rendering {
            CapRendering::CanonicalUrn => canonical_strand_node_names(strand, &mut next_node),
            CapRendering::Aliased(registry) => {
                let canonical = canonical_strand_node_names(strand, &mut next_node);
                aliased_strand_node_names(strand, registry, &canonical, &edge_tokens, &strand_plans)?
            }
        };
        strand_plans.push(StrandPlan {
            edge_tokens,
            needs_header,
            node_names,
        });
    }

    Ok(SerializationPlan {
        strands: strand_plans,
    })
}

/// Emit one wiring statement (without enclosing brackets or
/// trailing newline) for a single edge inside a strand.
///
/// Every binding is written under its arg's name and every taken output under
/// its output's name, in the canonical (URN-sorted) order of the edge. Nothing
/// is left for a reader of the text to match by type, so what is written
/// resolves to the edge it was written from whatever other args the cap has.
/// A gather writes its arg's name once per member, in item order.
fn format_wiring(edge: &MachineEdge, alias: &str, strand_plan: &StrandPlan) -> String {
    let members: Vec<String> = edge
        .assignment
        .iter()
        .map(|b| match &b.source {
            BindingSource::Node(id) => {
                format!("{}={}", b.arg_name, strand_plan.node_names[*id as usize])
            }
            // `serde_json` writes a value as JSON, which is what a constant is.
            BindingSource::Constant(value) => format!("{}={}", b.arg_name, value),
        })
        .collect();
    let targets: Vec<String> = edge
        .outputs
        .iter()
        .map(|o| format!("{}={}", o.output_name, strand_plan.node_names[o.node as usize]))
        .collect();
    // The per-item map (`edge.is_loop`) is NOT emitted into notation text: it is a
    // derived cardinality property, not authored syntax. Re-parsing this notation
    // re-derives the same `is_loop` from the cap shapes, so round-trip stays
    // semantically stable.
    format!(
        "({}) -> {}{} -> ({})",
        members.join(", "),
        alias,
        edge.policy.to_notation(),
        targets.join(", ")
    )
}

fn emit_bracketed(
    machine: &Machine,
    plan: &SerializationPlan,
) -> Result<String, MachineAbstractionError> {
    let mut output = String::new();

    // Headers across all strands — only for edges whose cap-position token is a
    // synthetic `edge_N` (aliased caps are referenced directly in the wiring
    // and need no header).
    for (strand, strand_plan) in machine.strands().iter().zip(plan.strands.iter()) {
        for (edge_idx, edge) in strand.edges().iter().enumerate() {
            if strand_plan.needs_header[edge_idx] {
                write!(
                    output,
                    "[{} {}]",
                    strand_plan.edge_tokens[edge_idx], edge.cap_urn
                )
                .unwrap();
            }
        }
    }

    // Wirings across all strands.
    for (strand, strand_plan) in machine.strands().iter().zip(plan.strands.iter()) {
        for (edge_idx, edge) in strand.edges().iter().enumerate() {
            let wiring = format_wiring(edge, &strand_plan.edge_tokens[edge_idx], strand_plan);
            write!(output, "[{}]", wiring).unwrap();
        }
    }

    Ok(output)
}

fn emit_line_based(
    machine: &Machine,
    plan: &SerializationPlan,
) -> Result<String, MachineAbstractionError> {
    let mut lines: Vec<String> = Vec::new();

    for (strand, strand_plan) in machine.strands().iter().zip(plan.strands.iter()) {
        for (edge_idx, edge) in strand.edges().iter().enumerate() {
            if strand_plan.needs_header[edge_idx] {
                lines.push(format!(
                    "{} {}",
                    strand_plan.edge_tokens[edge_idx], edge.cap_urn
                ));
            }
        }
    }
    for (strand, strand_plan) in machine.strands().iter().zip(plan.strands.iter()) {
        for (edge_idx, edge) in strand.edges().iter().enumerate() {
            lines.push(format_wiring(
                edge,
                &strand_plan.edge_tokens[edge_idx],
                strand_plan,
            ));
        }
    }

    Ok(lines.join("\n"))
}

fn emit_multiline(
    machine: &Machine,
    plan: &SerializationPlan,
) -> Result<String, MachineAbstractionError> {
    let mut lines: Vec<String> = Vec::new();

    for (strand, strand_plan) in machine.strands().iter().zip(plan.strands.iter()) {
        for (edge_idx, edge) in strand.edges().iter().enumerate() {
            if strand_plan.needs_header[edge_idx] {
                lines.push(format!(
                    "[{} {}]",
                    strand_plan.edge_tokens[edge_idx], edge.cap_urn
                ));
            }
        }
    }
    for (strand, strand_plan) in machine.strands().iter().zip(plan.strands.iter()) {
        for (edge_idx, edge) in strand.edges().iter().enumerate() {
            let wiring = format_wiring(edge, &strand_plan.edge_tokens[edge_idx], strand_plan);
            lines.push(format!("[{}]", wiring));
        }
    }

    Ok(lines.join("\n"))
}

// =============================================================================
// Render-payload JSON for the JS renderer
// =============================================================================
//
// The Swift / JS visualization layer no longer reads
// `Machine.abstract_strand` (which has been deleted). Instead
// the gRPC layer ships the canonical machine notation as the
// machine's identity AND a render-payload JSON computed by the
// Rust side, which the JS renderer consumes directly.
//
// The render payload is a list of strands, each with its
// nodes, edges, and anchor sets. The JS renderer iterates the
// strands and draws each as a sub-graph: every step a node of
// its own, an edge into it per binding (a node or a constant)
// and out of it per output taken.

impl Machine {
    /// Build the JSON payload the JS strand-graph renderer
    /// consumes. Shape (top-level array of strands):
    ///
    /// ```json
    /// {
    ///   "strands": [
    ///     {
    ///       "nodes": [
    ///         {"id": "n0", "urn": "media:document;ext=pdf", "title": "PDF Document"},
    ///         ...
    ///       ],
    ///       "edges": [
    ///         {
    ///           "alias": "edge_0",
    ///           "cap_urn": "cap:in=...;...;out=...",
    ///           "title": "Extract Text from PDF",
    ///           "is_loop": false,
    ///           "retry": 0,
    ///           "on_error": "fail",
    ///           "included_as": [],
    ///           "assignment": [
    ///             {
    ///               "cap_arg_media_urn": "media:document;ext=pdf",
    ///               "arg_name": "input",
    ///               "is_main_input": true,
    ///               "source_node": "n0"
    ///             },
    ///             {
    ///               "cap_arg_media_urn": "media:integer;max-pages",
    ///               "arg_name": "max_pages",
    ///               "is_main_input": false,
    ///               "constant": 20
    ///             }
    ///           ],
    ///           "outputs": [
    ///             {
    ///               "output_media_urn": "media:enc=utf8;ext=txt;text=prose",
    ///               "output_name": "output",
    ///               "is_main_output": true,
    ///               "node": "n1"
    ///             }
    ///           ]
    ///         },
    ///         ...
    ///       ],
    ///       "input_anchor_nodes": ["n0"],
    ///       "output_anchor_nodes": ["n1"]
    ///     },
    ///     ...
    ///   ]
    /// }
    /// ```
    ///
    /// Each node carries the media-def title and each edge the cap
    /// definition title from the unified `FabricRegistry`. A binding says
    /// whether it feeds the cap's main input, and an output whether it is the
    /// cap's main one — read from the cap definition, never from a name. Lookups are
    /// cache-only (no network). A missing cached entry is a hard
    /// failure — we never synthesize a title from a URN string.
    ///
    /// Node names use the same global counter as the canonical
    /// notation, so a notation string and its render payload
    /// share the same node identities.
    pub fn to_render_payload_json(
        &self,
        fabric_registry: &FabricRegistry,
    ) -> Result<String, MachineAbstractionError> {
        self.render_payload_json(fabric_registry, None)
    }

    /// [`Machine::to_render_payload_json`], with each node also carrying the
    /// name the machine's text gave it (`"name"`), strand by strand as the
    /// parser returned them: what lets a view of the text — an editor — find
    /// the payload's nodes in the text without assuming the order the text
    /// wrote them in. Every node of a strand has a name: the text's own, or
    /// the one inlining gave a node inside an included machine.
    pub fn to_render_payload_json_with_names(
        &self,
        fabric_registry: &FabricRegistry,
        names: &[super::parser::StrandNodeNames],
    ) -> Result<String, MachineAbstractionError> {
        if names.len() != self.strands().len() {
            return Err(MachineAbstractionError::NodeNamesMismatch {
                details: format!(
                    "{} strands are named for a machine of {}",
                    names.len(),
                    self.strands().len()
                ),
            });
        }
        self.render_payload_json(fabric_registry, Some(names))
    }

    fn render_payload_json(
        &self,
        fabric_registry: &FabricRegistry,
        names: Option<&[super::parser::StrandNodeNames]>,
    ) -> Result<String, MachineAbstractionError> {
        if self.is_empty() {
            return Ok("{\"strands\":[]}".to_string());
        }
        // The render payload's `alias` slot is the canonical synthetic `edge_N`
        // identifier (alias-independent). The graph renderer labels each edge by
        // the cap's manifest TITLE (the `title` field below), not by a fabric
        // alias, so the plan uses canonical rendering here.
        let plan = build_serialization_plan(self, CapRendering::CanonicalUrn)?;
        let mut json = String::new();
        write!(json, "{{\"strands\":[").unwrap();
        for (s_idx, (strand, strand_plan)) in
            self.strands().iter().zip(plan.strands.iter()).enumerate()
        {
            if s_idx > 0 {
                json.push(',');
            }
            // The text's name of each node, by node id.
            let text_names = match names {
                Some(names) => {
                    let mut by_node: Vec<Option<&str>> = vec![None; strand.nodes().len()];
                    for (name, &node) in &names[s_idx] {
                        let slot = by_node.get_mut(node as usize).ok_or_else(|| {
                            MachineAbstractionError::NodeNamesMismatch {
                                details: format!(
                                    "strand {s_idx} names node {node}, which it does not have"
                                ),
                            }
                        })?;
                        if let Some(other) = slot.replace(name.as_str()) {
                            return Err(MachineAbstractionError::NodeNamesMismatch {
                                details: format!(
                                    "strand {s_idx} names node {node} both '{other}' and '{name}'"
                                ),
                            });
                        }
                    }
                    if let Some(unnamed) = by_node.iter().position(Option::is_none) {
                        return Err(MachineAbstractionError::NodeNamesMismatch {
                            details: format!("strand {s_idx} gives node {unnamed} no name"),
                        });
                    }
                    Some(by_node)
                }
                None => None,
            };
            emit_strand_json(&mut json, strand, strand_plan, text_names.as_deref(), fabric_registry)?;
        }
        write!(json, "]}}").unwrap();
        Ok(json)
    }
}

fn emit_strand_json(
    json: &mut String,
    strand: &MachineStrand,
    plan: &StrandPlan,
    text_names: Option<&[Option<&str>]>,
    fabric_registry: &FabricRegistry,
) -> Result<(), MachineAbstractionError> {
    write!(json, "{{").unwrap();

    // nodes
    write!(json, "\"nodes\":[").unwrap();
    for (id, urn) in strand.nodes().iter().enumerate() {
        if id > 0 {
            json.push(',');
        }
        let urn_str = urn.to_string();
        let title = fabric_registry
            .get_cached_media_title(&urn_str)
            .map_err(|e| {
                MachineAbstractionError::from_lookup(&urn_str, e, || {
                    MachineAbstractionError::UncachedMediaDef {
                        media_urn: urn_str.clone(),
                    }
                })
            })?;
        write!(
            json,
            "{{\"id\":\"{}\",\"urn\":\"{}\",\"title\":\"{}\"",
            plan.node_names[id],
            json_escape(&urn_str),
            json_escape(&title)
        )
        .unwrap();
        if let Some(text_names) = text_names {
            let name = text_names[id].expect("every node was found named above");
            write!(json, ",\"name\":\"{}\"", json_escape(name)).unwrap();
        }
        json.push('}');
    }
    write!(json, "],").unwrap();

    // edges
    write!(json, "\"edges\":[").unwrap();
    for (e_idx, edge) in strand.edges().iter().enumerate() {
        if e_idx > 0 {
            json.push(',');
        }
        let cap_urn_str = edge.cap_urn.to_string();
        let definition = fabric_registry.get_cached_cap(&cap_urn_str).map_err(|e| {
            MachineAbstractionError::from_lookup(&cap_urn_str, e, || MachineAbstractionError::UncachedCap {
                cap_urn: cap_urn_str.clone(),
            })
        })?;
        let cap_title = definition.title.clone();
        // Which binding feeds the cap's main input and which output is its
        // main one: a view draws the main wires plain and names the others.
        // A binding and an output carry the name the resolver read from this
        // same definition, where a name is unique, so the definition's main
        // arg and main output are found by it.
        let main_input = definition.main_input_arg().map(|arg| arg.name.clone());
        let main_output = definition.main_output().map(|output| output.name.clone());
        let is_main = |main: &Option<String>, name: &str| main.as_deref() == Some(name);
        write!(
            json,
            "{{\"alias\":\"{}\",\"cap_urn\":\"{}\",\"title\":\"{}\",\"is_loop\":{},\"retry\":{},\"on_error\":\"{}\",\"included_as\":[{}],\"assignment\":[",
            plan.edge_tokens[e_idx],
            json_escape(&cap_urn_str),
            json_escape(&cap_title),
            edge.is_loop,
            edge.policy.retry,
            match edge.policy.on_error {
                super::syntax::OnError::Fail => "fail",
                super::syntax::OnError::Absent => "absent",
            },
            // The machine steps the step was included through, outermost
            // first: what a view groups the steps of an included machine by.
            edge.included_as
                .iter()
                .map(|step| format!("\"{}\"", json_escape(step)))
                .collect::<Vec<_>>()
                .join(",")
        )
        .unwrap();
        // Each binding says which arg (its URN and its name) and what feeds
        // it: a node of the strand, or a constant (a JSON value, as written).
        for (b_idx, b) in edge.assignment.iter().enumerate() {
            if b_idx > 0 {
                json.push(',');
            }
            write!(
                json,
                "{{\"cap_arg_media_urn\":\"{}\",\"arg_name\":\"{}\",\"is_main_input\":{},",
                json_escape(&b.cap_arg_media_urn.to_string()),
                json_escape(&b.arg_name),
                is_main(&main_input, &b.arg_name)
            )
            .unwrap();
            match &b.source {
                BindingSource::Node(id) => {
                    write!(json, "\"source_node\":\"{}\"}}", plan.node_names[*id as usize]).unwrap()
                }
                BindingSource::Constant(value) => write!(json, "\"constant\":{}}}", value).unwrap(),
            }
        }
        // Each output the step's wiring takes, and the node it goes to.
        write!(json, "],\"outputs\":[").unwrap();
        for (o_idx, o) in edge.outputs.iter().enumerate() {
            if o_idx > 0 {
                json.push(',');
            }
            write!(
                json,
                "{{\"output_media_urn\":\"{}\",\"output_name\":\"{}\",\"is_main_output\":{},\"node\":\"{}\"}}",
                json_escape(&o.output_media_urn.to_string()),
                json_escape(&o.output_name),
                is_main(&main_output, &o.output_name),
                plan.node_names[o.node as usize]
            )
            .unwrap();
        }
        write!(json, "]}}").unwrap();
    }
    write!(json, "],").unwrap();

    // input_anchor_nodes
    write!(json, "\"input_anchor_nodes\":[").unwrap();
    for (i, id) in strand.input_anchor_ids().iter().enumerate() {
        if i > 0 {
            json.push(',');
        }
        write!(json, "\"{}\"", plan.node_names[*id as usize]).unwrap();
    }
    write!(json, "],").unwrap();

    // output_anchor_nodes
    write!(json, "\"output_anchor_nodes\":[").unwrap();
    for (i, id) in strand.output_anchor_ids().iter().enumerate() {
        if i > 0 {
            json.push(',');
        }
        write!(json, "\"{}\"", plan.node_names[*id as usize]).unwrap();
    }
    write!(json, "]").unwrap();

    write!(json, "}}").unwrap();
    Ok(())
}

/// Minimal JSON string-escape: only `\` and `"` need escaping
/// here because `MediaUrn::to_string()` and `CapUrn::to_string()`
/// produce ASCII-safe canonical text, and the only metacharacters
/// that can appear are quoted attribute values (which use `"`).
fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _ => out.push(c),
        }
    }
    out
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::NotationFormat;
    use crate::machine::graph::Machine;
    use crate::machine::test_fixtures::{build_cap, cap_step, registry_with, strand_from_steps};

    fn extract_cap_def() -> crate::cap::definition::Cap {
        build_cap(
            "cap:extract;in=\"media:document;ext=pdf\";out=\"media:enc=utf8;ext=txt;text=prose\"",
            "extract",
            &["media:document;ext=pdf"],
            "media:enc=utf8;ext=txt;text=prose",
        )
    }

    fn embed_cap_def() -> crate::cap::definition::Cap {
        build_cap(
            "cap:embed;in=\"media:enc=utf8\";out=\"media:vec;record\"",
            "embed",
            &["media:enc=utf8"],
            "media:vec;record",
        )
    }

    fn pdf_to_vec_strand() -> crate::planner::Strand {
        strand_from_steps(
            vec![
                cap_step(
                    "cap:extract;in=\"media:document;ext=pdf\";out=\"media:enc=utf8;ext=txt;text=prose\"",
                    "extract",
                    "media:document;ext=pdf",
                    "media:enc=utf8;ext=txt;text=prose",
                ),
                cap_step(
                    "cap:embed;in=\"media:enc=utf8\";out=\"media:vec;record\"",
                    "embed",
                    "media:enc=utf8;ext=txt;text=prose",
                    "media:vec;record",
                ),
            ],
            "pdf to vec",
        )
    }

    // TEST1172: Serializing a two-step strand emits the expected aliases and node names.
    #[test]
    fn test1172_serialize_two_step_strand_emits_global_aliases_and_node_names() {
        let registry = registry_with(vec![extract_cap_def(), embed_cap_def()]);
        let machine = Machine::from_strand(&pdf_to_vec_strand(), &registry).unwrap();
        let notation = machine.to_machine_notation().unwrap();
        // Two header brackets, two wiring brackets — `edge_0`
        // and `edge_1` from the global alias counter, `n0..n2`
        // from the global node counter.
        assert!(
            notation.contains("[edge_0 cap:") && notation.contains("[edge_1 cap:"),
            "headers must use edge_0 / edge_1 aliases, got: {notation}"
        );
        // A wiring is written with every binding under its arg's name and
        // every taken output under its output's name: nothing in the canonical
        // text is left to be matched by type when it is read back.
        assert!(
            notation.contains("[(input=n0) -> edge_0 -> (output=n1)]"),
            "first wiring should be `(input=n0) -> edge_0 -> (output=n1)`, got: {notation}"
        );
        assert!(
            notation.contains("[(input=n1) -> edge_1 -> (output=n2)]"),
            "second wiring should be `(input=n1) -> edge_1 -> (output=n2)`, got: {notation}"
        );
    }

    // TEST12856: a machine made from a planner path resolves under the names
    // its canonical notation gives its nodes, and its plan's steps keep the
    // path's own tokens — what was addressed to a step of the path is
    // addressed to the same step of the run.
    #[tokio::test]
    async fn test12856_a_path_resolves_under_its_canonical_names_and_keeps_its_tokens() {
        let registry = std::sync::Arc::new(registry_with(vec![extract_cap_def(), embed_cap_def()]));
        let strand = pdf_to_vec_strand();
        let path_tokens: Vec<String> = strand
            .steps
            .iter()
            .filter(|step| step.is_cap())
            .map(|step| step.token_id.to_string())
            .collect();
        let machine = Machine::from_strand(&strand, &registry).unwrap();

        let names = machine.canonical_node_names();
        let (_, parsed_names) = crate::machine::parse_machine_with_node_names(
            &machine.to_machine_notation().unwrap(),
            &registry,
        )
        .unwrap();
        let mut written: Vec<&String> = parsed_names[0].keys().collect();
        let mut canonical: Vec<&String> = names[0].keys().collect();
        written.sort();
        canonical.sort();
        assert_eq!(canonical, written, "the names are the ones the notation writes");

        let resolved =
            crate::orchestrator::ResolvedNotation::from_machine(machine, registry.clone()).unwrap();
        let inputs = resolved.inputs().unwrap();
        assert_eq!(inputs.iter().map(|i| i.name.as_str()).collect::<Vec<_>>(), vec!["n0"]);
        let plan = resolved
            .plan(0, &crate::orchestrator::RunInputs::declared())
            .await
            .unwrap()
            .plan;
        let mut plan_tokens: Vec<String> = plan
            .nodes
            .values()
            .filter_map(|node| match &node.node_type {
                crate::planner::ExecutionNodeType::Cap { token_id, .. } => Some(token_id.to_string()),
                _ => None,
            })
            .collect();
        let mut path_tokens = path_tokens;
        plan_tokens.sort();
        path_tokens.sort();
        assert_eq!(plan_tokens, path_tokens, "the run's steps are the path's steps");
    }

    // TEST1173: Serializing and reparsing a machine preserves strict machine equivalence.
    #[test]
    fn test1173_serialize_then_parse_round_trip_preserves_strict_equivalence() {
        let registry = registry_with(vec![extract_cap_def(), embed_cap_def()]);
        let m1 = Machine::from_strand(&pdf_to_vec_strand(), &registry).unwrap();
        let notation = m1.to_machine_notation().unwrap();
        let m2 = Machine::from_string(&notation, &registry).expect("re-parse must succeed");
        assert!(
            m1.is_equivalent(&m2),
            "machine and its parse-reserialize must be strictly equivalent"
        );
        // And the second-pass notation must be byte-identical
        // to the first — canonical form.
        let notation2 = m2.to_machine_notation().unwrap();
        assert_eq!(
            notation, notation2,
            "canonical notation is a fixed point of parse-then-serialize"
        );
    }

    // TEST1174: The line-based notation format round-trips back to the same machine.
    #[test]
    fn test1174_line_based_format_round_trips_to_same_machine() {
        let registry = registry_with(vec![extract_cap_def(), embed_cap_def()]);
        let m1 = Machine::from_strand(&pdf_to_vec_strand(), &registry).unwrap();
        let line_based = m1
            .to_machine_notation_formatted(NotationFormat::LineBased)
            .unwrap();
        // Should not contain `[` brackets — line-based form
        // is one statement per line, no enclosing brackets.
        assert!(
            !line_based.contains('['),
            "line-based form must not contain brackets, got: {line_based}"
        );
        let m2 = Machine::from_string(&line_based, &registry).expect("line-based form must parse");
        assert!(m1.is_equivalent(&m2));
    }

    // TEST1196: `to_machine_notation_aliased` renders a cap header by its
    // registered display alias (shortest, then alphabetical), falls back to the
    // raw URN for a cap with no alias, and the result round-trips back to the
    // same machine (the parser resolves the alias from the warm cache).
    #[test]
    fn test1196_aliased_serialization_uses_alias_and_round_trips() {
        use crate::fabric::alias::StoredAlias;
        let registry = registry_with(vec![extract_cap_def(), embed_cap_def()]);
        // Two aliases on the extract cap; "ex" is shorter than "extract-pdf".
        registry.insert_cached_alias_for_test(StoredAlias {
            name: "extract-pdf".to_string(),
            target: "cap:extract;in=\"media:document;ext=pdf\";out=\"media:enc=utf8;ext=txt;text=prose\"".to_string(),
            version: 1,
        }).expect("the registry cache holds the test alias");
        registry.insert_cached_alias_for_test(StoredAlias {
            name: "ex".to_string(),
            target: "cap:extract;in=\"media:document;ext=pdf\";out=\"media:enc=utf8;ext=txt;text=prose\"".to_string(),
            version: 1,
        }).expect("the registry cache holds the test alias");
        // No alias for the embed cap → it must stay a raw URN.

        let m1 = Machine::from_strand(&pdf_to_vec_strand(), &registry).unwrap();
        let aliased = m1
            .to_machine_notation_aliased(&registry, NotationFormat::Bracketed)
            .unwrap();

        // The extract cap is aliased: referenced directly in the wiring by its
        // SHORTER alias `ex`, with NO header, and the URN must not appear.
        assert!(
            aliased.contains("-> ex ->"),
            "extract cap must be referenced in the wiring by the shortest alias `ex`, got: {aliased}"
        );
        assert!(
            !aliased.contains("cap:extract"),
            "the aliased extract cap URN must not appear, got: {aliased}"
        );
        // No header was emitted for the aliased extract edge (edge_0 is the
        // global counter value for it, but it gets no header).
        // The embed cap has no alias → it keeps its synthetic header + URN.
        assert!(
            aliased.contains("cap:embed"),
            "the un-aliased embed cap must keep its header URN, got: {aliased}"
        );

        // Round-trip: parse the aliased notation back. The alias is already in
        // the warm cache (seeded above), so the sync parser resolves it.
        let m2 = Machine::from_string(&aliased, &registry).expect("aliased notation must re-parse");
        assert!(
            m1.is_equivalent(&m2),
            "aliased serialize → parse must preserve strict equivalence"
        );
    }

    // TEST8506: a machine written in alias form, the registry's alias cache
    // poisoned, is refused naming the lock and the URN whose alias was asked
    // for, rather than written as though nothing had an alias; the canonical
    // form, which asks for no alias, is still written.
    #[test]
    fn test8506_aliased_serialization_behind_a_poisoned_alias_cache_is_refused() {
        let registry = registry_with(vec![extract_cap_def(), embed_cap_def()]);
        let machine = Machine::from_strand(&pdf_to_vec_strand(), &registry).unwrap();
        registry.poison_alias_cache_for_test();
        match machine.to_machine_notation_aliased(&registry, NotationFormat::Bracketed).unwrap_err() {
            crate::machine::MachineAbstractionError::DefinitionUnavailable { urn, error } => {
                assert!(
                    matches!(&error, crate::FabricRegistryError::LockPoisoned(what) if what == "alias cache"),
                    "the alias cache is named: {error:?}"
                );
                assert!(urn.starts_with("cap:"), "the URN whose alias was asked for is named: {urn}");
            }
            other => panic!("expected the definition to be unavailable, got {other:?}"),
        }
        machine.to_machine_notation().expect("the canonical form asks for no alias");
    }

    // TEST20104: the aliased form names each node by its media's alias — by its
    // extension where the media has none — never `n<i>`, and still re-parses to
    // the same machine.
    #[test]
    fn test20104_aliased_serialization_names_nodes_by_media_alias() {
        use crate::fabric::alias::StoredAlias;
        let registry = registry_with(vec![extract_cap_def(), embed_cap_def()]);
        registry.insert_cached_alias_for_test(StoredAlias {
            name: "extract-pdf".to_string(),
            target: "cap:extract;in=\"media:document;ext=pdf\";out=\"media:enc=utf8;ext=txt;text=prose\"".to_string(),
            version: 1,
        }).expect("the registry cache holds the test alias");
        registry.insert_cached_alias_for_test(StoredAlias {
            name: "pdf".to_string(),
            target: "media:document;ext=pdf".to_string(),
            version: 1,
        }).expect("the registry cache holds the test alias");

        let m1 = Machine::from_strand(&pdf_to_vec_strand(), &registry).unwrap();
        let aliased = m1
            .to_machine_notation_aliased(&registry, NotationFormat::Bracketed)
            .unwrap();

        assert!(
            aliased.contains("(pdf) -> extract-pdf ->") || aliased.contains("=pdf) -> extract-pdf ->"),
            "the PDF node is named by its media alias, got: {aliased}"
        );
        assert!(
            aliased.contains("txt)"),
            "the text node, whose media has no alias, is named by its extension, got: {aliased}"
        );
        assert!(
            !aliased.contains("n0") && !aliased.contains("n1"),
            "no node keeps a canonical n<i> name, got: {aliased}"
        );
        let m2 = Machine::from_string(&aliased, &registry).expect("aliased notation must re-parse");
        assert!(m1.is_equivalent(&m2), "aliased serialize → parse keeps the machine");
    }

    // TEST1175: Serializing an empty machine produces an empty string.
    #[test]
    fn test1175_empty_machine_serializes_to_empty_string() {
        let machine = Machine::from_resolved_strands(vec![]);
        let notation = machine.to_machine_notation().unwrap();
        assert!(notation.is_empty());
    }

    // TEST1176: Rendering payload JSON includes strand anchor metadata for a populated machine.
    #[test]
    fn test1176_render_payload_json_includes_strand_with_anchors() {
        use crate::machine::test_fixtures::seed_media_titles;
        let registry = registry_with(vec![extract_cap_def(), embed_cap_def()]);
        seed_media_titles(
            &registry,
            &[
                "media:document;ext=pdf",
                "media:enc=utf8;ext=txt;text=prose",
                "media:vec;record",
            ],
        );
        let machine = Machine::from_strand(&pdf_to_vec_strand(), &registry).unwrap();
        let payload = machine.to_render_payload_json(&registry).unwrap();
        // Should have a `strands` array, containing one strand
        // with `nodes`, `edges`, `input_anchor_nodes`,
        // `output_anchor_nodes`.
        assert!(payload.starts_with("{\"strands\":["));
        assert!(payload.contains("\"nodes\":["));
        assert!(payload.contains("\"edges\":["));
        assert!(payload.contains("\"input_anchor_nodes\":["));
        assert!(payload.contains("\"output_anchor_nodes\":["));
        // The two cap URNs should appear in the payload as
        // edge.cap_urn entries.
        assert!(payload.contains("extract"));
        assert!(payload.contains("embed"));
        // Titles should appear on nodes and edges.
        assert!(payload.contains("\"title\":\"Title for media:document;ext=pdf\""));
        assert!(payload.contains("\"title\":\"extract\""));
        assert!(payload.contains("\"title\":\"embed\""));
    }

    // TEST1177: Rendering payload JSON for an empty machine emits an empty strands array.
    #[test]
    fn test1177_render_payload_for_empty_machine_has_empty_strands_array() {
        let registry = registry_with(Vec::new());
        let machine = Machine::from_resolved_strands(vec![]);
        let payload = machine.to_render_payload_json(&registry).unwrap();
        assert_eq!(payload, "{\"strands\":[]}");
    }

    // TEST1137: A machine built from two independent strands serializes to a non-empty notation
    // string that contains both op tags. Checks that multi-strand serialization doesn't lose or
    // merge strands.
    #[test]
    fn test1137_two_strand_machine_serializes_to_notation_containing_both_ops() {
        let caption_cap = build_cap(
            "cap:in=media:image;caption;out=\"media:enc=utf8;ext=txt;text=prose\"",
            "caption",
            &["media:image"],
            "media:enc=utf8;ext=txt;text=prose",
        );
        let registry = registry_with(vec![extract_cap_def(), caption_cap]);

        let extract_strand = strand_from_steps(
            vec![cap_step(
                "cap:extract;in=\"media:document;ext=pdf\";out=\"media:enc=utf8;ext=txt;text=prose\"",
                "extract",
                "media:document;ext=pdf",
                "media:enc=utf8;ext=txt;text=prose",
            )],
            "extract strand",
        );
        let caption_strand = strand_from_steps(
            vec![cap_step(
                "cap:in=media:image;caption;out=\"media:enc=utf8;ext=txt;text=prose\"",
                "caption",
                "media:image",
                "media:enc=utf8;ext=txt;text=prose",
            )],
            "caption strand",
        );

        let machine = Machine::from_strands(&[extract_strand, caption_strand], &registry).unwrap();
        let notation = machine.to_machine_notation().unwrap();

        assert!(
            !notation.is_empty(),
            "notation must be non-empty for a two-strand machine"
        );
        assert!(
            notation.contains("extract"),
            "notation must contain the 'extract' op tag"
        );
        assert!(
            notation.contains("caption"),
            "notation must contain the 'caption' op tag"
        );
    }
}
