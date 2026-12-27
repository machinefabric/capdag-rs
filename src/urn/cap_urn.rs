//! Flat Tag-Based Cap Identifier System
//!
//! This module provides a flat, tag-based cap URN system that replaces
//! hierarchical naming with key-value tags to handle cross-cutting concerns and
//! multi-dimensional cap classification.
//!
//! Cap URNs use the tagged URN format with "cap" prefix. Omitted structural
//! coordinates default to `in=media:`, `out=media:`, and `effect=declared`,
//! after which admissibility validation rejects the illegal all-default bare
//! top form.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;
use tagged_urn::{Constraint, TaggedUrn, TaggedUrnBuilder, TaggedUrnError};

use crate::urn::media_urn::{MediaUrn, MediaUrnError, MEDIA_IDENTITY};

/// Functional category of a cap, derived from all four structural axes (`in`,
/// `out`, `effect`, and the remaining tags). The classification is **logical**
/// — the dispatch protocol (specificity, conformance, accepts /
/// conforms_to) does not branch on `CapKind`. The kind is exposed so
/// tools, UIs, planners, and tests can reason about a cap's role in
/// plain terms (`A → B`, generator, discarder, effect, identity
/// passthrough) without re-deriving the rules.
///
/// `media:void` is the **unit type** — the nullary value, no
/// meaningful data. Not "invalid" or "absent". `media:` is the
/// **top type** — the wildcard over every media URN. With those two
/// anchors the five kinds fall out:
///
/// | Kind             | `in`         | `out`        | `effect`      | other tags | Reads as |
/// |------------------|--------------|--------------|---------------|------------|----------|
/// | Identity         | `media:`     | `media:`     | `none`        | none       | `A → A`  |
/// | Source           | `media:void` | not `void`   | any           | any        | `() → B` |
/// | Sink             | not `void`   | `media:void` | any           | any        | `A → ()` |
/// | Effect           | `media:void` | `media:void` | any           | any        | `() → ()`|
/// | Transform        | anything else                                               |
///
/// `Identity` is the explicit `effect=none` cap on every axis: input wide
/// open, output wide open, no operation/metadata tags, and no effect on
/// runtime media/type identity. The canonical form is `cap:effect=none`.
///
/// Examples:
/// - `cap:effect=none` — Identity
/// - `cap:passthrough` — Transform (specifies the operation, even
///   though in/out are unconstrained)
/// - `cap:in=media:void;out=media:model-artifact;warm` — Source
/// - `cap:in="media:enc=utf8;fmt=json";out="media:ext=log;text=prose";void` — Sink
/// - `cap:in=media:void;out=media:void;ping` — Effect (health check)
/// - `cap:in=media:document;ext=pdf;out="media:enc=utf8";extract` — Transform
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CapKind {
    /// `media:` → `media:` with `effect=none` and no other tags.
    /// The categorical identity morphism.
    Identity,
    /// `media:void` → non-`void`. A generator: produces a value with
    /// no meaningful input.
    Source,
    /// non-`void` → `media:void`. A consumer: absorbs a value with no
    /// meaningful output.
    Sink,
    /// `media:void` → `media:void`. A nullary effect: side-effect with
    /// no data flow on either end (warm cache, ping, health check).
    Effect,
    /// Anything else: a normal data-processing cap with a non-trivial
    /// in/out signature.
    Transform,
}

impl CapKind {
    /// Stable wire/log/UI label for the kind. Snake_case to match
    /// other capdag enum serializations on the wire (proto, JSON).
    pub fn as_str(&self) -> &'static str {
        match self {
            CapKind::Identity => "identity",
            CapKind::Source => "source",
            CapKind::Sink => "sink",
            CapKind::Effect => "effect",
            CapKind::Transform => "transform",
        }
    }
}

/// Effect on runtime media/type identity carried by a cap URN.
///
/// `Declared` is the default when the `effect` coordinate is omitted.
/// `Any` represents the explicit unconstrained request form (`?effect` or
/// `effect=*`), not the default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapEffect {
    Declared,
    None,
    Patch,
    Any,
}

impl CapEffect {
    pub fn as_str(&self) -> &'static str {
        match self {
            CapEffect::Declared => "declared",
            CapEffect::None => "none",
            CapEffect::Patch => "patch",
            CapEffect::Any => "?",
        }
    }

    pub fn is_unconstrained(&self) -> bool {
        matches!(self, CapEffect::Any)
    }
}

impl fmt::Display for CapKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A cap URN using flat, ordered tags with required direction specifiers
///
/// Direction (in→out) is integral to a cap's identity. The `in_urn` and `out_urn`
/// fields specify the input and output media URNs respectively.
///
/// Examples:
/// - `cap:in="media:binary";generate;out="media:binary";target=thumbnail`
/// - `cap:dimensions;in=media:void;out=media:integer`
/// - `cap:in="media:string";out="media:object";key="Value With Spaces"`
#[derive(Clone)]
pub struct CapUrn {
    /// Input media URN - required (use media:void for caps with no input)
    in_urn: String,
    /// Output media URN - required
    out_urn: String,
    /// Effect on runtime media/type identity. Stored as canonical raw value:
    /// `declared`, `none`, `patch`, or `?` for explicit unconstrained effect.
    effect: String,
    /// Additional tags that define this cap (the y axis), in key order, each
    /// as the constraint it writes. 'in', 'out', and 'effect' are never here.
    tags: BTreeMap<String, Constraint>,
    /// The same cap on the proved model's side: its three URN handles and its
    /// effect. Dispatch, acceptance, equivalence and specificity are asked of
    /// this, through code generated from `../formal`. Built once, when the cap
    /// is ([`CapUrn::assemble`]); the fields are private so that it can never
    /// describe a different cap from the one beside it.
    formal: crate::formal::exec::WfCap,
}

impl fmt::Debug for CapUrn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CapUrn")
            .field("in_urn", &self.in_urn)
            .field("out_urn", &self.out_urn)
            .field("effect", &self.effect)
            .field("tags", &self.tags)
            .finish()
    }
}

impl PartialEq for CapUrn {
    fn eq(&self, other: &Self) -> bool {
        self.in_urn == other.in_urn
            && self.out_urn == other.out_urn
            && self.effect == other.effect
            && self.tags == other.tags
    }
}

impl Eq for CapUrn {}

impl std::hash::Hash for CapUrn {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.in_urn.hash(state);
        self.out_urn.hash(state);
        self.effect.hash(state);
        self.tags.hash(state);
    }
}


/// The error a direction side reports, as the side it is.
fn direction_spec_error(side: &str, message: String) -> CapUrnError {
    match side {
        "in" => CapUrnError::InvalidInSpec(message),
        "out" => CapUrnError::InvalidOutSpec(message),
        other => unreachable!("a cap's direction is 'in' or 'out', not '{}'", other),
    }
}

/// What a direction side says when its value is no media URN: a value that
/// does not even name the `media` prefix, in the validation rules' words, and
/// one that names it but does not parse, with the parser's reason.
fn direction_error(side: &str, value: &str, e: MediaUrnError) -> CapUrnError {
    let message = match e {
        MediaUrnError::InvalidPrefix { .. }
        | MediaUrnError::Parse(TaggedUrnError::MissingPrefix)
        | MediaUrnError::Parse(TaggedUrnError::EmptyPrefix) => format!(
            "Invalid '{}' media URN: {}. Must start with 'media:' or be '*'",
            side, value
        ),
        other => format!("Invalid '{}' media URN: {}: {}", side, value, other),
    };
    direction_spec_error(side, message)
}

/// A direction side's media URN, in canonical form. An empty value is
/// refused.
fn direction_media(side: &str, value: &str) -> Result<String, CapUrnError> {
    if value.is_empty() {
        return Err(direction_spec_error(
            side,
            format!("Empty value for '{}' tag is not allowed", side),
        ));
    }
    MediaUrn::from_string(value)
        .map(|m| m.to_string())
        .map_err(|e| direction_error(side, value, e))
}

/// A direction spec given as text (to [`CapUrn::new`] or the builder): `*`
/// is the top media `media:`, as the marker is in parsing; anything else is a
/// media URN, in canonical form.
fn direction_spec(side: &str, raw: &str) -> Result<String, CapUrnError> {
    if raw == "*" {
        return Ok(MEDIA_IDENTITY.to_string());
    }
    direction_media(side, raw)
}

/// A tag a parsed tag map holds, as written, for an error that names it.
fn written_tag(key: &str, constraint: &Constraint) -> String {
    let mut tags = BTreeMap::new();
    tags.insert(key.to_string(), constraint.clone());
    TaggedUrn::new("cap", tags)
        .expect("a tag a tagged URN held is one a tagged URN writes")
        .tags_to_string()
}

impl CapUrn {
    /// The required prefix for all cap URNs
    pub const PREFIX: &'static str = "cap";

    /// The one way a `CapUrn` is made: the fields, the model's handles built
    /// from exactly them, and the admissibility check — so no constructor or
    /// edit can produce a cap whose handles describe something else.
    ///
    /// `in_urn` and `out_urn` are canonical media URNs (as [`direction_media`]
    /// makes them); `tags` are the cap-tags, which may not name a structural
    /// key.
    fn assemble(
        in_urn: String,
        out_urn: String,
        effect: String,
        tags: BTreeMap<String, Constraint>,
    ) -> Result<Self, CapUrnError> {
        Self::refuse_structural_keys(&tags)?;
        let media = |side: &str, spec: &str| {
            MediaUrn::from_string(spec)
                .map(|m| m.inner().formal().clone())
                .map_err(|e| direction_error(side, spec, e))
        };
        let other = TaggedUrn::new(Self::PREFIX, tags.clone())
            .map_err(CapUrnError::from_tagged_urn_error)?;
        let formal = crate::formal::exec::WfCap {
            input: media("in", &in_urn)?,
            output: media("out", &out_urn)?,
            other: other.formal().clone(),
            effect: match effect.as_str() {
                "declared" => crate::formal::Effect::Declared,
                "none" => crate::formal::Effect::None,
                "patch" => crate::formal::Effect::Patch,
                "?" => crate::formal::Effect::Unspecified,
                other => {
                    return Err(CapUrnError::InvalidEffect(format!(
                        "Unsupported effect '{}'. Supported values are declared, none, patch, or ?",
                        other
                    )))
                }
            },
        };
        let candidate = Self { in_urn, out_urn, effect, tags, formal };
        candidate.validate_admissible()?;
        Ok(candidate)
    }

    /// The structural keys a cap carries apart from its cap-tags.
    const STRUCTURAL_KEYS: [&'static str; 3] = ["in", "out", "effect"];

    /// A cap-tag map may not name `in`, `out` or `effect`: they are the cap's
    /// direction and effect, given apart from its tags.
    fn refuse_structural_keys(tags: &BTreeMap<String, Constraint>) -> Result<(), CapUrnError> {
        for k in tags.keys() {
            if Self::STRUCTURAL_KEYS.contains(&k.to_ascii_lowercase().as_str()) {
                return Err(CapUrnError::InvalidTagFormat(format!(
                    "reserved structural key '{}' must be passed as in_urn, out_urn or effect, not as a tag",
                    k
                )));
            }
        }
        Ok(())
    }

    /// The non-structural tags (the y axis), in key order.
    pub fn tags(&self) -> &BTreeMap<String, Constraint> {
        &self.tags
    }

    /// The model's view of this cap, for generated code.
    pub fn formal(&self) -> &crate::formal::exec::WfCap {
        &self.formal
    }

    /// Create a new cap URN from direction specs, an effect and cap-tags.
    ///
    /// `in_urn` and `out_urn` are media URNs, normalized to canonical form;
    /// `*` and `media:` are both the top media `media:`, as in parsing, and an
    /// empty spec is refused. `effect` is `declared`, `none`, `patch` or `?`.
    /// The cap-tags may not name `in`, `out` or `effect`.
    pub fn new(
        in_urn: String,
        out_urn: String,
        effect: String,
        tags: BTreeMap<String, Constraint>,
    ) -> Result<Self, CapUrnError> {
        let in_urn = direction_spec("in", &in_urn)?;
        let out_urn = direction_spec("out", &out_urn)?;
        Self::assemble(in_urn, out_urn, effect, tags)
    }

    /// Create a cap URN from a tag map, as string parsing reads one: `in`,
    /// `out` and `effect` are taken out of it and read exactly as
    /// [`from_string`](Self::from_string) reads them, and the rest are the
    /// cap-tags.
    ///
    /// Missing structural coordinates default as in parsing:
    /// - missing `in`   -> `media:`
    /// - missing `out`  -> `media:`
    /// - missing effect -> `declared`
    pub fn from_tags(mut tags: BTreeMap<String, Constraint>) -> Result<Self, CapUrnError> {
        let in_urn = Self::process_direction_tag(tags.remove("in"), "in")?;
        let out_urn = Self::process_direction_tag(tags.remove("out"), "out")?;
        let effect = Self::normalize_effect_value(tags.remove("effect").as_ref())?;
        Self::assemble(in_urn, out_urn, effect, tags)
    }

    /// Create a cap URN from a string representation
    ///
    /// Format: `cap:in="media:...";out="media:...";key1=value1;...`
    /// The "cap:" prefix is mandatory
    ///
    /// **Direction tags:**
    /// - Missing `in` or `out` tag → `media:`
    /// - `in` or `out` without a value, or `=*`, → `media:` (the marker)
    /// - `in=<media URN>` → that media URN, in canonical form
    /// - a quoted `in="*"` is the literal value `*`, which is no media URN,
    ///   and any other form (`?in`, `!in`, `in!=v`) is refused
    /// - `cap:` normalizes to `cap:in=media:;out=media:` and is then rejected as the illegal bare top form
    ///
    /// Trailing semicolons are optional and ignored
    /// Tags are automatically sorted alphabetically for canonical form
    ///
    /// Case handling (inherited from TaggedUrn):
    /// - Keys: Always normalized to lowercase
    /// - Unquoted values: Normalized to lowercase
    /// - Quoted values: Case preserved exactly as specified
    pub fn from_string(s: &str) -> Result<Self, CapUrnError> {
        let tagged = TaggedUrn::from_string(s).map_err(CapUrnError::from_tagged_urn_error)?;
        if tagged.prefix() != Self::PREFIX {
            return Err(CapUrnError::MissingCapPrefix);
        }
        Self::from_tags(tagged.tags().clone())
    }

    /// A direction tag as a cap's tag map holds it: missing, or the marker
    /// (`in`, `in=*`), is `media:`; an exact value is that media URN in
    /// canonical form; any other form is refused.
    fn process_direction_tag(tag: Option<Constraint>, side: &str) -> Result<String, CapUrnError> {
        match tag {
            None => Ok(MEDIA_IDENTITY.to_string()),
            Some(c) if c == Constraint::present() => Ok(MEDIA_IDENTITY.to_string()),
            Some(c) if c.exact_value().is_some() => {
                direction_media(side, c.exact_value().expect("an exact value"))
            }
            Some(other) => Err(direction_spec_error(
                side,
                format!(
                    "Invalid '{}' media URN: {}. Must start with 'media:' or be '*'",
                    side,
                    written_tag(side, &other)
                ),
            )),
        }
    }

    /// The effect a cap's tag map writes: none is `declared`; the marker or
    /// `?effect` is the unconstrained `?`; an exact `declared`, `none` or
    /// `patch` is that effect; anything else is refused, named as written.
    fn normalize_effect_value(raw: Option<&Constraint>) -> Result<String, CapUrnError> {
        match raw {
            None => Ok("declared".to_string()),
            Some(c) if *c == Constraint::present() || *c == Constraint::unconstrained() => {
                Ok("?".to_string())
            }
            Some(c) if matches!(c.exact_value(), Some("declared" | "none" | "patch")) => {
                Ok(c.exact_value().expect("an exact value").to_string())
            }
            Some(other) => Err(CapUrnError::InvalidEffect(format!(
                "Unsupported effect '{}'. Supported values are declared, none, patch, or explicit unconstrained ?effect/effect=*",
                written_tag("effect", other)
            ))),
        }
    }

    /// Refuse a cap that cannot be declared, as the model decides
    /// (`Cap.illegal`): the bare top form, and an `effect=none` cap whose
    /// input is not inside its output.
    fn validate_admissible(&self) -> Result<(), CapUrnError> {
        match crate::formal::exec::cap_illegal(self.formal.clone()) {
            None => Ok(()),
            Some(crate::formal::Illegal::BareTop) => Err(CapUrnError::IllegalDeclaration(
                "illegal bare top cap; use cap:effect=none for identity, or declare a non-vacuous input/output/effect/tag"
                    .to_string(),
            )),
            Some(crate::formal::Illegal::NoneNotInside) => Err(CapUrnError::IllegalDeclaration(format!(
                "effect=none requires declared input '{}' to conform to declared output '{}'",
                self.in_urn, self.out_urn
            ))),
        }
    }

    /// Build a TaggedUrn representation of this CapUrn (internal helper)
    ///
    /// `in` and `out` are written as exact values only when they refine
    /// beyond the top media `media:`. `effect=declared` is omitted because it
    /// is the default on admissible caps; the unconstrained effect is written
    /// `?effect`.
    ///
    /// `effect=none` is not omitted. The true identity cap canonicalizes to
    /// `cap:effect=none`, never to `cap:`.
    fn build_tagged_urn(&self) -> TaggedUrn {
        let mut builder = TaggedUrnBuilder::new(Self::PREFIX).expect("cap is an identifier");

        if self.in_urn != MEDIA_IDENTITY {
            builder = builder
                .tag("in", &self.in_urn)
                .expect("in_urn guaranteed non-empty");
        }
        if self.out_urn != MEDIA_IDENTITY {
            builder = builder
                .tag("out", &self.out_urn)
                .expect("out_urn guaranteed non-empty");
        }
        match self.effect.as_str() {
            "declared" => {}
            "?" => {
                builder = builder
                    .constraint("effect", Constraint::unconstrained())
                    .expect("effect is an identifier");
            }
            effect => {
                builder = builder
                    .tag("effect", effect)
                    .expect("effect guaranteed valid");
            }
        }

        for (k, c) in &self.tags {
            // Tags are validated at construction time
            builder = builder
                .constraint(k, c.clone())
                .expect("tag values validated at construction");
        }

        builder.build_allow_empty()
    }

    /// Serialize just the tags portion (without "cap:" prefix)
    ///
    /// Returns tags in canonical form with proper quoting and sorting.
    pub fn tags_to_string(&self) -> String {
        self.build_tagged_urn().tags_to_string()
    }

    /// The canonical text: `cap:` and every tag sorted by key, `in`, `out`
    /// and `effect` among them; `in` and `out` written only when they are not
    /// `media:`, `effect` only when it is not `declared`; values quoted only
    /// when they must be.
    pub fn to_string(&self) -> String {
        self.build_tagged_urn().to_string()
    }

    /// The constraint this cap writes for the cap-tag `key`, or `None` when
    /// it does not mention it. Key is normalized to lowercase for lookup. The
    /// direction and the effect are not cap-tags: they are read with
    /// [`in_spec`](Self::in_spec), [`out_spec`](Self::out_spec) and
    /// [`effect`](Self::effect).
    pub fn get_tag(&self, key: &str) -> Option<&Constraint> {
        self.tags.get(&key.to_ascii_lowercase())
    }

    /// The exact value this cap writes for the cap-tag `key` (`key=value`);
    /// `None` when it does not mention the key or constrains it in another
    /// form.
    pub fn exact_value(&self, key: &str) -> Option<&str> {
        self.get_tag(key).and_then(Constraint::exact_value)
    }

    /// Get the input media URN string
    pub fn in_spec(&self) -> &str {
        &self.in_urn
    }

    /// Get the output media URN string
    pub fn out_spec(&self) -> &str {
        &self.out_urn
    }

    /// Get the effect coordinate in canonical string form.
    pub fn effect_spec(&self) -> &str {
        &self.effect
    }

    /// Get the parsed effect coordinate.
    pub fn effect(&self) -> CapEffect {
        match self.effect.as_str() {
            "declared" => CapEffect::Declared,
            "none" => CapEffect::None,
            "patch" => CapEffect::Patch,
            "?" => CapEffect::Any,
            other => panic!("CapUrn invariant: invalid stored effect '{}'", other),
        }
    }

    /// Get the input as a parsed MediaUrn
    pub fn in_media_urn(&self) -> Result<MediaUrn, MediaUrnError> {
        MediaUrn::from_string(&self.in_urn)
    }

    /// Get the output as a parsed MediaUrn
    pub fn out_media_urn(&self) -> Result<MediaUrn, MediaUrnError> {
        MediaUrn::from_string(&self.out_urn)
    }

    /// Functional category of this cap, derived from all four structural axes:
    /// `in`, `out`, `effect`, and the rest of the tags.
    ///
    /// Source/Sink/Effect are decided by the directional axes
    /// alone (presence of `media:void` on either side), since the
    /// unit-vs-top reading of those slots determines whether data
    /// flows there. Tags refine the operation but don't change
    /// whether one side is the unit.
    ///
    /// See [`CapKind`] for the full taxonomy and the unit-vs-top
    /// reading of `media:void` / `media:`.
    ///
    /// Because this method parses both axes through `MediaUrn`, it
    /// returns an error if either side is somehow not a valid media
    /// URN. In normal use both fields are validated at `CapUrn`
    /// construction time, so this only fails on internally
    /// inconsistent state — a hard signal that something upstream is
    /// broken.
    pub fn kind(&self) -> Result<CapKind, MediaUrnError> {
        let in_media = self.in_media_urn()?;
        let out_media = self.out_media_urn()?;

        let in_void = in_media.is_void();
        let out_void = out_media.is_void();
        let in_top = in_media.is_top();
        let out_top = out_media.is_top();
        let no_extra_tags = self.tags.is_empty();
        let effect = self.effect();

        if in_top && out_top && no_extra_tags && effect == CapEffect::None {
            return Ok(CapKind::Identity);
        }
        if in_void && out_void {
            return Ok(CapKind::Effect);
        }
        if in_void {
            return Ok(CapKind::Source);
        }
        if out_void {
            return Ok(CapKind::Sink);
        }
        Ok(CapKind::Transform)
    }

    /// Whether this cap writes the exact value `value` for the cap-tag `key`
    /// (`key=value`). Key is normalized to lowercase; value comparison is
    /// case-sensitive.
    pub fn has_tag(&self, key: &str, value: &str) -> bool {
        self.exact_value(key) == Some(value)
    }

    /// Whether the cap-tag `tag_name` is present as a marker (written as just
    /// the key). Example: `cap:constrained;...` has marker tag "constrained".
    pub fn has_marker_tag(&self, tag_name: &str) -> bool {
        self.get_tag(tag_name) == Some(&Constraint::present())
    }

    /// Add or replace a cap-tag. The key must be an identifier and is
    /// lowered; the constraint must be one a URN can write.
    ///
    /// Reserved structural coordinates (`in`, `out`, `effect`) are not part of
    /// the y-axis and must be changed through dedicated accessors.
    pub fn with_tag(self, key: &str, constraint: Constraint) -> Result<Self, CapUrnError> {
        let key_lower = key.to_ascii_lowercase();
        let mut tags = self.tags;
        tags.insert(key_lower, constraint);
        Self::assemble(self.in_urn, self.out_urn, self.effect, tags)
    }

    /// Create a new cap URN with a different input spec
    pub fn with_in_spec(self, in_urn: String) -> Self {
        Self::assemble(in_urn, self.out_urn, self.effect, self.tags)
            .expect("CapUrn::with_in_spec produced an illegal cap declaration")
    }

    /// Create a new cap URN with a different output spec
    pub fn with_out_spec(self, out_urn: String) -> Self {
        Self::assemble(self.in_urn, out_urn, self.effect, self.tags)
            .expect("CapUrn::with_out_spec produced an illegal cap declaration")
    }

    /// Create a new cap URN with a different effect coordinate.
    pub fn with_effect(self, effect: CapEffect) -> Self {
        Self::assemble(self.in_urn, self.out_urn, effect.as_str().to_string(), self.tags)
            .expect("CapUrn::with_effect produced an illegal cap declaration")
    }

    /// Remove a non-structural tag.
    /// Key is normalized to lowercase for case-insensitive removal.
    pub fn without_tag(self, key: &str) -> Self {
        let key_lower = key.to_ascii_lowercase();
        if key_lower == "in" || key_lower == "out" || key_lower == "effect" {
            panic!(
                "CapUrn::without_tag cannot remove reserved structural key '{}'",
                key_lower
            );
        }
        let mut tags = self.tags;
        tags.remove(&key_lower);
        Self::assemble(self.in_urn, self.out_urn, self.effect, tags)
            .expect("CapUrn::without_tag produced an illegal cap declaration")
    }

    /// Whether `cap` fits this cap read as a PATTERN over caps — what a search
    /// asks: `cap`'s input is within this pattern's, its output is within the
    /// pattern's — everything it gives is of the type the pattern names, its
    /// declared output read complete — its effect is the pattern's (a
    /// pattern's `?effect` fits any), and its cap-tags — complete: a cap has
    /// the tags it has — satisfy the pattern's. `cap:out="media:ext=pdf"` fits
    /// caps giving `media:ext=pdf` or `media:document;ext=pdf`, and not one
    /// giving `media:`, which gives a thing with no tags.
    ///
    /// An output the pattern leaves open asks nothing. `cap:candle` fits every
    /// cap tagged `candle`, whatever it gives.
    ///
    /// Decided by the proved model (`CapDAG.Exec.accepts`, which
    /// `accepts_decides` shows is `CapDAG.fits`: the query
    /// `Query.ofPattern` admitting the cap). For a question that is not a cap
    /// URN — "what gives this, whatever it takes" — ask a [`CapQuery`].
    pub fn accepts(&self, cap: &CapUrn) -> bool {
        crate::formal::exec::accepts(self.formal.clone(), cap.formal.clone())
    }

    /// Check if this request conforms to (can be handled by) the given cap.
    /// Equivalent to `cap.accepts(self)`.
    pub fn conforms_to(&self, cap: &CapUrn) -> bool {
        cap.accepts(self)
    }

    pub fn accepts_str(&self, request_str: &str) -> Result<bool, CapUrnError> {
        let request = CapUrn::from_string(request_str)?;
        Ok(self.accepts(&request))
    }

    pub fn conforms_to_str(&self, cap_str: &str) -> Result<bool, CapUrnError> {
        let cap = CapUrn::from_string(cap_str)?;
        Ok(self.conforms_to(&cap))
    }

    /// Whether the two caps are on one chain: one stands in for the other on
    /// every side. Both are read as descriptions — nothing is unknown — so a
    /// cap that leaves a side open is comparable only with what that open
    /// side, as the type "anything", bounds.
    pub fn is_comparable(&self, other: &CapUrn) -> bool {
        crate::formal::exec::comparable(self.formal.clone(), other.formal.clone())
    }

    /// Whether the two are the SAME cap: equivalent on every side, the effects
    /// agreeing. What resolving a name to its cap asks.
    ///
    /// Both are read as descriptions and nothing is unknown: a cap that
    /// promises no particular output is not the same cap as one that promises
    /// pages, though as a pattern it fits it ([`accepts`](Self::accepts)).
    pub fn is_equivalent(&self, other: &CapUrn) -> bool {
        crate::formal::exec::equivalent(self.formal.clone(), other.formal.clone())
    }

    /// Whether this candidate SERVES `request` — the predicate routing and
    /// dispatch act on.
    ///
    /// The request is a call: it sends what its input says and asks for its
    /// output. The candidate takes at least what the call sends (it may take
    /// more); what it gives for that is inside what the call asks for; it has
    /// the effect asked for unless the call says `?effect`; and it has the
    /// cap-tags asked for — its own tags being complete, so a request for `!x`
    /// is served by a candidate that does not mention `x`, and a candidate may
    /// carry tags the request does not ask about.
    ///
    /// What the candidate gives is what its effect says: a declared output,
    /// read complete — what it does not mention, the candidate does not give,
    /// so a candidate declaring `out=media:` serves no call that needs some
    /// `ext` — or, for `effect=none` and `effect=patch`, what the call sends
    /// with the effect applied: the identity serves a call for a pdf given a
    /// pdf.
    ///
    /// A call always says what it sends: one whose input is `media:` (or
    /// omitted) sends anything, and only a candidate that takes anything
    /// serves it.
    ///
    /// This is a guarantee. What only could serve — a candidate that gives
    /// "some ext" for a call that needs a pdf — does not; see
    /// [`may_dispatch`](Self::may_dispatch) and [`CapQuery::grade`].
    ///
    /// Decided by the proved model (`CapDAG.Exec.dispatch`, which
    /// `dispatch_decides` shows is `CapDAG.serves`: the query `Query.ofCall`
    /// admitting the candidate).
    ///
    /// Not symmetric: `a.is_dispatchable(&b)` says nothing about the reverse.
    pub fn is_dispatchable(&self, request: &CapUrn) -> bool {
        crate::formal::exec::dispatch(self.formal.clone(), request.formal.clone())
    }

    /// Whether this concrete cap specializes the abstract cap `abstract_cap`:
    /// the widest input both take holds something, and this cap serves the
    /// abstract cap read as a call on that input, with the abstract cap's
    /// output and tags and any effect. So a pass-through or a patch converter
    /// specializes an umbrella over the converters of its kind, and a cap that
    /// shares no input with the umbrella does not.
    ///
    /// Decided by the proved model (`CapDAG.Exec.specializes`, which
    /// `specializes_decides` shows is `CapDAG.specializes`).
    pub fn specializes(&self, abstract_cap: &CapUrn) -> bool {
        crate::formal::exec::specializes(abstract_cap.formal.clone(), self.formal.clone())
    }

    /// The position in `candidates` of the cap the proved ranking chooses to
    /// serve `request` (`CapDAG.Exec.select`): among the candidates that serve
    /// it, the one whose ranking key is least, and of equal keys the first.
    /// `None` when none serves it.
    pub fn select(candidates: &[CapUrn], request: &CapUrn) -> Option<usize> {
        Self::select_route(candidates, request, None)
    }

    /// The position in `candidates`, in the order they were registered, of
    /// the cap a router sends `request` to (`CapDAG.Exec.selectRoute`): the
    /// first that serves the request and is equivalent to `preferred`, when it
    /// names one and one is there; otherwise the one the proved ranking
    /// chooses ([`select`](Self::select)). `None` when none serves it.
    pub fn select_route(
        candidates: &[CapUrn],
        request: &CapUrn,
        preferred: Option<&CapUrn>,
    ) -> Option<usize> {
        let chosen = crate::formal::exec::select_route(
            candidates.iter().map(|c| c.formal.clone()).collect(),
            request.formal.clone(),
            preferred.map(|p| p.formal.clone()),
        )?;
        let position = chosen.to_u64().expect("a candidate's position fits in u64") as usize;
        assert!(
            position < candidates.len(),
            "capdag: the model chose position {position} of {} candidates to serve {request}",
            candidates.len()
        );
        Some(position)
    }

    /// Whether this candidate COULD serve `request`: not guaranteed, not
    /// excluded. For exploring what the fabric might do — never for routing a
    /// call, which must be served.
    pub fn may_dispatch(&self, request: &CapUrn) -> bool {
        crate::formal::exec::may_dispatch(self.formal.clone(), request.formal.clone())
    }

    /// Whether what this cap gives, `next` takes: the edge of a route.
    pub fn flows_into(&self, next: &CapUrn) -> bool {
        crate::formal::exec::flows(self.formal.clone(), next.formal.clone())
    }

    /// Whether what this cap gives COULD be something `next` takes: an edge a
    /// search may explore and a run has to check.
    pub fn may_flow_into(&self, next: &CapUrn) -> bool {
        crate::formal::exec::may_flow(self.formal.clone(), next.formal.clone())
    }

    /// What this cap gives when it is sent anything of the type `input`: its
    /// declared output (`effect=declared`, and the unconstrained `?effect`),
    /// `input` itself (`effect=none`), or `input` with the keys the declared
    /// input and output disagree on set to what the output says
    /// (`effect=patch`). Computed by the proved model (`CapDAG.Exec.capGives`,
    /// which is `Cap.gives`).
    ///
    /// `input` is a type, and nothing is checked of it: what an `effect=none`
    /// or `effect=patch` cap gives for it is a type as open as `input` is. For
    /// what the cap gives for a value that exists, checked against what the
    /// cap declares, see
    /// [`apply_to_runtime_input_media`](Self::apply_to_runtime_input_media).
    pub fn gives(&self, input: &MediaUrn) -> MediaUrn {
        let given = crate::formal::exec::cap_gives(self.formal.clone(), input.inner().formal().clone());
        TaggedUrn::from_formal(&given)
            .map_err(MediaUrnError::from)
            .and_then(MediaUrn::new)
            .expect("the model gives a media URN for a well-formed cap and a media URN")
    }

    /// Apply this cap URN to a concrete runtime input media URN: what the cap
    /// gives for it.
    ///
    /// This validates that the runtime input satisfies the cap's declared
    /// input and, if so, returns what the cap's effect makes of it — its
    /// declared output (`effect=declared`), the input itself (`effect=none`),
    /// or the input with the keys the declared input and output disagree on
    /// set to what the output says (`effect=patch`). What it gives is computed
    /// by the proved model (`CapDAG.Exec.capGives`, which is `Cap.gives`). The
    /// result must satisfy the declared output or this method fails hard.
    ///
    /// A runtime media URN is the media of a value that exists, so it is read
    /// complete ([`MediaUrn::satisfies`]): the tags it does not have, it does
    /// not have. The declared input is a type, and stays open.
    pub fn apply_to_runtime_input_media(
        &self,
        runtime_input: &MediaUrn,
    ) -> Result<MediaUrn, CapUrnError> {
        let declared_in = self.in_media_urn().map_err(|e| {
            CapUrnError::InvalidInSpec(format!(
                "Stored in_urn failed to parse during inference: {}",
                e
            ))
        })?;
        let declared_out = self.out_media_urn().map_err(|e| {
            CapUrnError::InvalidOutSpec(format!(
                "Stored out_urn failed to parse during inference: {}",
                e
            ))
        })?;

        if !runtime_input.satisfies(&declared_in) {
            return Err(CapUrnError::InvalidEffectApplication(format!(
                "Runtime input '{}' does not conform to declared input '{}'",
                runtime_input, declared_in
            )));
        }

        if self.effect() == CapEffect::Any {
            return Err(CapUrnError::InvalidEffectApplication(
                "Cannot infer runtime output for an unconstrained effect request".to_string(),
            ));
        }
        let given = crate::formal::exec::cap_gives(
            self.formal.clone(),
            runtime_input.inner().formal().clone(),
        );
        let runtime_out = TaggedUrn::from_formal(&given)
            .map_err(MediaUrnError::from)
            .and_then(MediaUrn::new)
            .map_err(|e| {
            CapUrnError::InvalidEffectApplication(format!(
                "What '{}' gives for runtime input '{}' is not a media URN: {}",
                self, runtime_input, e
            ))
        })?;

        if !runtime_out.satisfies(&declared_out) {
            return Err(CapUrnError::InvalidEffectApplication(format!(
                "Inferred runtime output '{}' does not conform to declared output '{}'",
                runtime_out, declared_out
            )));
        }

        Ok(runtime_out)
    }

    /// What a need on what this cap gives asks of what it is sent: the widest
    /// type inside the cap's input whose things the cap gives inside `need`, or
    /// `None` when nothing it is sent could be. A declared cap gives its output
    /// whatever it is sent, so it asks its input when its output is inside
    /// `need`; an `effect=none` cap asks its input met with `need`; a patch asks
    /// its input met with `need` at every key it does not write, when what it
    /// writes is inside `need`. Computed by the proved model
    /// (`CapDAG.Exec.capRequires`, which is `Cap.requires`, sound and widest).
    pub fn requires(&self, need: &MediaUrn) -> Result<Option<MediaUrn>, CapUrnError> {
        let Some(required) = crate::formal::exec::cap_requires(self.formal.clone(), need.inner().formal().clone())
        else {
            return Ok(None);
        };
        TaggedUrn::from_formal(&required)
            .map_err(MediaUrnError::from)
            .and_then(MediaUrn::new)
            .map(Some)
            .map_err(|e| {
                CapUrnError::InvalidEffectApplication(format!(
                    "What '{}' requires to give inside '{}' is not a media URN: {}",
                    self, need, e
                ))
            })
    }

    /// Does an actually-emitted runtime output keep this cap's effect contract
    /// for the given runtime input?
    ///
    /// This is THE effect-audit predicate: every check of "did the cap emit
    /// what its effect promised" goes through it, so the contract has exactly
    /// one definition — the proved model's (`CapDAG.Exec.audit`, which is
    /// `Cap.audits`). Both media are those of values that exist, read
    /// complete:
    ///
    /// - `effect=declared` promises its declared `out=`, read complete — what
    ///   it does not mention, the cap does not give — so the emission must be
    ///   inside it, read complete: a cap declaring `out=media:record` may emit
    ///   `media:record`, and not `media:enc=utf8;fmt=json;record`, which says
    ///   more than the cap promised.
    /// - `effect=none` and `effect=patch` give exactly what their effect makes
    ///   of the input ([`apply_to_runtime_input_media`](Self::apply_to_runtime_input_media)),
    ///   so the emission must be that, read complete.
    ///
    /// Errors (rather than returning `false`) when the input itself is wrong:
    /// the runtime input does not conform to the declared input, the effect is
    /// the unconstrained request form (`?effect`), or the URN state is
    /// internally inconsistent — those are upstream contract breaks, not
    /// emission mismatches, and must surface as such.
    pub fn is_conformant_runtime_output(
        &self,
        runtime_input: &MediaUrn,
        runtime_output: &MediaUrn,
    ) -> Result<bool, CapUrnError> {
        if self.effect() == CapEffect::Any {
            return Err(CapUrnError::InvalidEffectApplication(
                "Cannot audit an emission against an unconstrained effect request".to_string(),
            ));
        }
        self.apply_to_runtime_input_media(runtime_input)?;
        Ok(crate::formal::exec::audit(
            self.formal.clone(),
            runtime_input.inner().formal().clone(),
            runtime_output.inner().formal().clone(),
        ))
    }

    /// Is `stated`, what a handler says this `effect=declared` cap gave, inside
    /// the declared `out=` read complete? The proved model's audit
    /// (`CapDAG.Exec.audit`, which is `Cap.audits`): a declared cap gives its
    /// output whatever it is sent, so the answer does not depend on the input.
    ///
    /// Errors for any other effect: what an `effect=none` or `effect=patch` cap
    /// gives is fixed by what it is sent, and `?effect` says nothing of it.
    pub fn declared_output_holds(&self, stated: &MediaUrn) -> Result<bool, CapUrnError> {
        if self.effect() != CapEffect::Declared {
            return Err(CapUrnError::InvalidEffectApplication(format!(
                "'{}' has effect={}: what it gives is fixed by its input, not stated",
                self,
                self.effect().as_str()
            )));
        }
        let declared_in = self.in_media_urn().map_err(|e| {
            CapUrnError::InvalidInSpec(format!("Stored in_urn failed to parse: {}", e))
        })?;
        Ok(crate::formal::exec::audit(
            self.formal.clone(),
            declared_in.inner().formal().clone(),
            stated.inner().formal().clone(),
        ))
    }

    /// Whether this is a save cap, read from its declaration and never from its
    /// name: it is `declared`, takes content that is no file (`!ext`), gives a
    /// file (`ext`), and gives up nothing its input names at any other key. A
    /// plan to a target no file type is inside, such as a transcript, ends with
    /// one. Decided by the proved model (`CapDAG.Exec.capSaves`).
    pub fn is_save(&self) -> bool {
        crate::formal::exec::cap_saves(self.formal.clone())
    }

    /// Calculate specificity score for cap matching.
    ///
    /// More specific caps have higher scores and are preferred. The
    /// score is a **weighted sum** of the per-tag truth-table score
    /// across the three axes (`out`, `in`, `y`), each axis scored as
    /// a Tagged URN per [`tagged_urn::TaggedUrn::specificity`]:
    ///
    /// | What a tag allows                      | Forms                       | Score |
    /// |----------------------------------------|-----------------------------|------:|
    /// | absence and every value                | `?x`                        |     0 |
    /// | absence and some values, not every one | `x?=v`, `x?=a\|b`, `x=a\|!`   |     1 |
    /// | every value                            | `x` (`x=*`)                 |     2 |
    /// | two or more values, not every value    | `x!=v`, `x=a\|b`             |     3 |
    /// | exactly one value                      | `x=v`                       |     4 |
    /// | only absence                           | `!x`                        |     5 |
    ///
    /// Axis weighting:
    ///
    /// ```text
    /// spec_C(c) = 10_000 * spec_U(c.out) + 100 * spec_U(c.in) + spec_U(c.y)
    /// ```
    ///
    /// The lexicographic priority `(out, in, y)` reflects the
    /// routing intent: producing different things is the largest
    /// semantic difference between two caps; consuming different
    /// things is next; descriptive y-axis metadata is last. Two
    /// orders of magnitude separate each axis so per-axis scores up
    /// to ~99 stay in their own digit slot, making the integer both
    /// totally ordered and visually decodable (e.g. `40205` reads as
    /// out=4, in=2, y=5).
    ///
    /// Panics if either direction spec is somehow not a valid media
    /// URN — both fields are validated at construction time, so this
    /// only fires on internally inconsistent state.
    pub fn specificity(&self) -> usize {
        crate::formal::exec::specificity(self.formal.clone())
            .to_u64()
            .expect("a cap's specificity fits in u64") as usize
    }

    /// Per-axis weights for cap-URN specificity. Two orders of
    /// magnitude separate each axis to keep them in distinct digit
    /// slots while still folding into a single comparable integer.
    pub const WEIGHT_OUT: usize = 10_000;
    pub const WEIGHT_IN: usize = 100;

    /// Check if this cap is more specific than another
    ///
    /// Compares specificity scores. Only meaningful when both caps
    /// already matched the same request.
    pub fn is_more_specific_than(&self, other: &CapUrn) -> bool {
        self.specificity() > other.specificity()
    }

    /// The same cap with `key` opened: `in` or `out` set to `media:`,
    /// `effect` to the unconstrained `?`, and a cap-tag it has made a marker.
    pub fn with_wildcard_tag(self, key: &str) -> Self {
        let key_lower = key.to_ascii_lowercase();
        let (mut in_urn, mut out_urn, mut effect, mut tags) =
            (self.in_urn, self.out_urn, self.effect, self.tags);
        match key_lower.as_str() {
            "in" => in_urn = MEDIA_IDENTITY.to_string(),
            "out" => out_urn = MEDIA_IDENTITY.to_string(),
            "effect" => effect = "?".to_string(),
            _ => {
                if tags.contains_key(&key_lower) {
                    tags.insert(key_lower, Constraint::present());
                }
            }
        }
        Self::assemble(in_urn, out_urn, effect, tags)
            .expect("CapUrn::with_wildcard_tag produced an illegal cap declaration")
    }

    /// Create a subset cap with only specified tags
    /// Note: 'in' and 'out' are always included as they are required
    pub fn subset(&self, keys: &[&str]) -> Self {
        let mut tags = BTreeMap::new();
        for &key in keys {
            let key_lower = key.to_ascii_lowercase();
            // Skip in/out as they're handled separately
            if key_lower == "in" || key_lower == "out" {
                continue;
            }
            if let Some(value) = self.tags.get(&key_lower) {
                tags.insert(key_lower, value.clone());
            }
        }
        Self::assemble(self.in_urn.clone(), self.out_urn.clone(), self.effect.clone(), tags)
            .expect("CapUrn::subset produced an illegal cap declaration")
    }

    /// Merge with another cap (other takes precedence for conflicts)
    /// Direction specs from other override this one's
    pub fn merge(&self, other: &CapUrn) -> Self {
        let mut tags = self.tags.clone();
        for (key, value) in &other.tags {
            tags.insert(key.clone(), value.clone());
        }
        Self::assemble(other.in_urn.clone(), other.out_urn.clone(), other.effect.clone(), tags)
            .expect("CapUrn::merge produced an illegal cap declaration")
    }

    pub fn canonical(cap_urn: &str) -> Result<String, CapUrnError> {
        let cap_urn_deserialized = CapUrn::from_string(cap_urn)?;
        Ok(cap_urn_deserialized.to_string())
    }

    pub fn canonical_option(cap_urn: Option<&str>) -> Result<Option<String>, CapUrnError> {
        if let Some(cu) = cap_urn {
            let cap_urn_deserialized = CapUrn::from_string(cu)?;
            Ok(Some(cap_urn_deserialized.to_string()))
        } else {
            Ok(None)
        }
    }
}

/// Errors that can occur when parsing cap URNs
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum CapUrnError {
    /// Error code 1: Empty or malformed URN
    Empty,
    /// Error code 5: URN does not start with `cap:`
    MissingCapPrefix,
    /// Error code 4: Tag not in key=value format
    InvalidTagFormat(String),
    /// Error code 2: Empty key or value component
    EmptyTagComponent(String),
    /// Error code 3: Disallowed character in key/value
    InvalidCharacter(String),
    /// Error code 6: Same key appears twice
    DuplicateKey(String),
    /// Error code 8: Quoted value never closed
    UnterminatedQuote(usize),
    /// Error code 9: Invalid escape in quoted value (only \" and \\ allowed)
    InvalidEscapeSequence(usize),
    /// Error code 10: Missing required 'in' tag - caps must declare their input type
    MissingInSpec,
    /// Error code 11: Missing required 'out' tag - caps must declare their output type
    MissingOutSpec,
    /// Error code 13: Invalid media URN in 'in' spec
    InvalidInSpec(String),
    /// Error code 14: Invalid media URN in 'out' spec
    InvalidOutSpec(String),
    /// Error code 15: Invalid or unsupported effect coordinate
    InvalidEffect(String),
    /// Error code 16: Runtime effect inference/evaluation failed
    InvalidEffectApplication(String),
    /// Error code 17: Structurally parseable but inadmissible cap declaration
    IllegalDeclaration(String),
    /// Error code 18: A value given twice in one set of values
    DuplicateValue(String),
}

impl CapUrnError {
    /// Convert from TaggedUrnError to CapUrnError
    fn from_tagged_urn_error(e: TaggedUrnError) -> Self {
        match e {
            TaggedUrnError::Empty => CapUrnError::Empty,
            TaggedUrnError::MissingPrefix => CapUrnError::MissingCapPrefix,
            TaggedUrnError::EmptyPrefix => CapUrnError::MissingCapPrefix,
            TaggedUrnError::InvalidTagFormat(s) => CapUrnError::InvalidTagFormat(s),
            TaggedUrnError::EmptyTagComponent(s) => CapUrnError::EmptyTagComponent(s),
            TaggedUrnError::InvalidCharacter(s) => CapUrnError::InvalidCharacter(s),
            TaggedUrnError::DuplicateKey(s) => CapUrnError::DuplicateKey(s),
            TaggedUrnError::UnterminatedQuote(pos) => CapUrnError::UnterminatedQuote(pos),
            TaggedUrnError::InvalidEscapeSequence(pos) => CapUrnError::InvalidEscapeSequence(pos),
            TaggedUrnError::PrefixMismatch { .. } => CapUrnError::MissingCapPrefix,
            TaggedUrnError::WhitespaceInInput(s) => CapUrnError::InvalidCharacter(s),
            TaggedUrnError::DuplicateValue(s) => CapUrnError::DuplicateValue(s),
        }
    }
}

impl fmt::Display for CapUrnError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CapUrnError::Empty => {
                write!(f, "Cap identifier cannot be empty")
            }
            CapUrnError::MissingCapPrefix => {
                write!(f, "Cap identifier must start with 'cap:'")
            }
            CapUrnError::InvalidTagFormat(tag) => {
                write!(f, "Invalid tag format (must be key=value): {}", tag)
            }
            CapUrnError::EmptyTagComponent(tag) => {
                write!(f, "Tag key or value cannot be empty: {}", tag)
            }
            CapUrnError::InvalidCharacter(tag) => {
                write!(f, "Invalid character in tag: {}", tag)
            }
            CapUrnError::DuplicateKey(key) => {
                write!(f, "Duplicate tag key: {}", key)
            }
            CapUrnError::UnterminatedQuote(pos) => {
                write!(f, "Unterminated quote at position {}", pos)
            }
            CapUrnError::InvalidEscapeSequence(pos) => {
                write!(
                    f,
                    "Invalid escape sequence at position {} (only \\\" and \\\\ allowed)",
                    pos
                )
            }
            CapUrnError::MissingInSpec => {
                write!(f, "Cap URN requires 'in' tag")
            }
            CapUrnError::MissingOutSpec => {
                write!(f, "Cap URN requires 'out' tag")
            }
            CapUrnError::InvalidInSpec(msg) | CapUrnError::InvalidOutSpec(msg) => {
                write!(f, "{}", msg)
            }
            CapUrnError::InvalidEffect(msg) => {
                write!(f, "Invalid 'effect' spec: {}", msg)
            }
            CapUrnError::InvalidEffectApplication(msg) => {
                write!(f, "Invalid effect application: {}", msg)
            }
            CapUrnError::IllegalDeclaration(msg) => {
                write!(f, "Illegal cap declaration: {}", msg)
            }
            CapUrnError::DuplicateValue(msg) => {
                write!(f, "Duplicate value: {}", msg)
            }
        }
    }
}

impl std::error::Error for CapUrnError {}

impl FromStr for CapUrn {
    type Err = CapUrnError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        CapUrn::from_string(s)
    }
}

impl fmt::Display for CapUrn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.to_string())
    }
}

/// Structural total order over `CapUrn`.
///
/// The comparison routes through the parsed `MediaUrn` values
/// of `in` / `out` (which use `TaggedUrn`'s `Ord`), the effect, and then the
/// cap-tags as a tagged URN of their own.
///
/// This explicitly avoids flat-string comparison of the
/// whole canonical form — per the URN rules in
/// `../docs/04-predicates.md`, URNs must never be compared as
/// opaque strings, only via their structural components.
///
/// `CapUrn::new` / `CapUrn::from_string` guarantee that the
/// stored `in_urn` / `out_urn` are valid canonical `MediaUrn`
/// serializations, so the `.expect()` on parse here is a
/// hard-fail on a broken invariant, not a runtime recovery
/// path.
impl Ord for CapUrn {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        let self_in = self
            .in_media_urn()
            .expect("CapUrn invariant: in_urn parses as MediaUrn");
        let other_in = other
            .in_media_urn()
            .expect("CapUrn invariant: in_urn parses as MediaUrn");
        match self_in.cmp(&other_in) {
            std::cmp::Ordering::Equal => {}
            ord => return ord,
        }

        let self_out = self
            .out_media_urn()
            .expect("CapUrn invariant: out_urn parses as MediaUrn");
        let other_out = other
            .out_media_urn()
            .expect("CapUrn invariant: out_urn parses as MediaUrn");
        match self_out.cmp(&other_out) {
            std::cmp::Ordering::Equal => {}
            ord => return ord,
        }

        match self.effect().cmp(&other.effect()) {
            std::cmp::Ordering::Equal => {}
            ord => return ord,
        }

        let cap_tags = |c: &CapUrn| {
            TaggedUrn::new(Self::PREFIX, c.tags.clone())
                .expect("CapUrn invariant: cap-tags make a tagged URN")
        };
        cap_tags(self).cmp(&cap_tags(other))
    }
}

impl PartialOrd for CapUrn {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

// Serde serialization support
impl Serialize for CapUrn {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for CapUrn {
    fn deserialize<D>(deserializer: D) -> Result<CapUrn, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        CapUrn::from_string(&s).map_err(serde::de::Error::custom)
    }
}

/// Choosing among registered caps for a request, as the proved ranking does
/// (`CapDAG.Exec.select`): only the caps that serve the request
/// ([`CapUrn::is_dispatchable`]) are considered, the one whose specificity is
/// closest to the request's ranks first (an exact match, then the nearest
/// refinement, then the nearest fallback), and of caps that rank alike the
/// first registered comes first. `caps` is in registration order.
pub struct CapMatcher;

impl CapMatcher {
    /// The cap the ranking chooses to serve `request` ([`CapUrn::select`]),
    /// or `None` when no cap serves it.
    pub fn find_best_match<'a>(caps: &'a [CapUrn], request: &CapUrn) -> Option<&'a CapUrn> {
        CapUrn::select(caps, request).map(|index| &caps[index])
    }

    /// Every cap that serves `request`, in ranking order: the one
    /// [`find_best_match`](Self::find_best_match) chooses first, and caps that
    /// rank alike in registration order.
    pub fn find_all_matches<'a>(caps: &'a [CapUrn], request: &CapUrn) -> Vec<&'a CapUrn> {
        let mut ranked: Vec<_> = caps
            .iter()
            .filter(|cap| cap.is_dispatchable(request))
            .map(|cap| {
                let key =
                    crate::formal::exec::ranking_key(cap.formal.clone(), request.formal.clone());
                (key, cap)
            })
            .collect();
        // A stable sort, so caps of equal key keep their registration order.
        ranked.sort_by(|a, b| a.0.cmp(&b.0));
        ranked.into_iter().map(|(_, cap)| cap).collect()
    }

    /// Check if two cap sets overlap (any pair is comparable)
    pub fn are_compatible(caps1: &[CapUrn], caps2: &[CapUrn]) -> bool {
        caps1
            .iter()
            .any(|c1| caps2.iter().any(|c2| c1.is_comparable(c2)))
    }
}

/// Builder for creating cap URNs fluently
/// Direction specs (in/out) are required and must be set before building
pub struct CapUrnBuilder {
    in_urn: Option<String>,
    out_urn: Option<String>,
    effect: Option<String>,
    tags: BTreeMap<String, Constraint>,
}

impl CapUrnBuilder {
    pub fn new() -> Self {
        Self {
            in_urn: None,
            out_urn: None,
            effect: None,
            tags: BTreeMap::new(),
        }
    }

    /// Set the input media URN (required)
    pub fn in_spec(mut self, spec: &str) -> Self {
        self.in_urn = Some(spec.to_string());
        self
    }

    /// Set the output media URN (required)
    pub fn out_spec(mut self, spec: &str) -> Self {
        self.out_urn = Some(spec.to_string());
        self
    }

    /// Set the effect coordinate.
    pub fn effect(mut self, effect: CapEffect) -> Self {
        self.effect = Some(effect.as_str().to_string());
        self
    }

    /// Add a cap-tag of any form, its key normalized to lowercase. The key is
    /// checked, with the constraint, when the cap is built; a structural key
    /// (`in`, `out`, `effect`) is set with in_spec/out_spec/effect instead.
    pub fn constraint(mut self, key: &str, constraint: Constraint) -> Self {
        let key_lower = key.to_ascii_lowercase();
        if CapUrn::STRUCTURAL_KEYS.contains(&key_lower.as_str()) {
            panic!(
                "CapUrnBuilder cannot set reserved structural key '{}'; use in_spec/out_spec/effect",
                key_lower
            );
        }
        self.tags.insert(key_lower, constraint);
        self
    }

    /// Add a cap-tag with the exact value `value`, taken literally.
    pub fn tag(self, key: &str, value: &str) -> Self {
        self.constraint(key, Constraint::exact(value))
    }

    /// Add a cap-tag as a marker (written as just the key).
    pub fn marker(self, key: &str) -> Self {
        self.constraint(key, Constraint::present())
    }

    pub fn build(self) -> Result<CapUrn, CapUrnError> {
        let in_urn = self.in_urn.ok_or(CapUrnError::MissingInSpec)?;
        let out_urn = self.out_urn.ok_or(CapUrnError::MissingOutSpec)?;
        let effect = self.effect.unwrap_or_else(|| "declared".to_string());
        CapUrn::new(in_urn, out_urn, effect, self.tags)
    }
}

impl Default for CapUrnBuilder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::urn::media_urn::{MEDIA_OBJECT, MEDIA_VOID};

    /// The exact constraint `value`, as a tag `key=value` writes it.
    pub(super) fn exact(value: &str) -> Constraint {
        Constraint::exact(value)
    }

    // All cap URNs now require in and out specs. Use these helpers:
    fn test_urn(tags: &str) -> String {
        if tags.is_empty() {
            format!("cap:in=\"{}\";out=\"{}\"", MEDIA_VOID, MEDIA_OBJECT)
        } else {
            format!(
                "cap:in=\"{}\";out=\"{}\";{}",
                MEDIA_VOID, MEDIA_OBJECT, tags
            )
        }
    }

    fn test_urn_with_io(in_spec: &str, out_spec: &str, tags: &str) -> String {
        if tags.is_empty() {
            format!("cap:in=\"{}\";out=\"{}\"", in_spec, out_spec)
        } else {
            format!("cap:in=\"{}\";out=\"{}\";{}", in_spec, out_spec, tags)
        }
    }

    // TEST001: Test that cap URN is created with tags parsed correctly and direction specs accessible
    #[test]
    fn test001_cap_urn_creation() {
        let cap = CapUrn::from_string(&test_urn("generate;ext=pdf;target=thumbnail")).unwrap();
        assert!(cap.has_marker_tag("generate"));
        assert_eq!(cap.get_tag("target"), Some(&exact("thumbnail")));
        assert_eq!(cap.get_tag("ext"), Some(&exact("pdf")));
        // Direction specs are required and accessible
        assert_eq!(cap.in_spec(), MEDIA_VOID);
        assert_eq!(cap.out_spec(), MEDIA_OBJECT);
    }

    // TEST002: Test that missing 'in' or 'out' defaults to media: wildcard
    #[test]
    fn test002_direction_specs_default_to_wildcard() {
        // Missing 'in' defaults to media:
        let cap = CapUrn::from_string(&format!("cap:out=\"{}\";test", MEDIA_OBJECT))
            .expect("Missing in should default to media:");
        assert_eq!(cap.in_spec(), "media:");
        assert_eq!(cap.out_spec(), MEDIA_OBJECT);

        // Missing 'out' defaults to media:
        let cap = CapUrn::from_string(&format!("cap:in=\"{}\";test", MEDIA_VOID))
            .expect("Missing out should default to media:");
        assert_eq!(cap.in_spec(), MEDIA_VOID);
        assert_eq!(cap.out_spec(), "media:");

        // Both present should succeed
        let cap = CapUrn::from_string(&format!(
            "cap:in=\"{}\";out=\"{}\";test",
            MEDIA_VOID, MEDIA_OBJECT
        ))
        .expect("Both specs present should succeed");
        assert_eq!(cap.in_spec(), MEDIA_VOID);
        assert_eq!(cap.out_spec(), MEDIA_OBJECT);
    }

    // TEST003: Test that direction specs must match exactly, different in/out types don't match, wildcard matches any
    #[test]
    fn test003_direction_matching() {
        let in_str = "media:string";
        let out_obj = "media:object";
        let in_bin = "media:binary";
        let out_int = "media:integer";

        // Direction specs must match for caps to match
        let cap1 = CapUrn::from_string(&format!("cap:in=\"{}\";test;out=\"{}\"", in_str, out_obj))
            .unwrap();
        let cap2 = CapUrn::from_string(&format!("cap:in=\"{}\";test;out=\"{}\"", in_str, out_obj))
            .unwrap();
        assert!(cap1.accepts(&cap2));

        // Different in_urn should not match
        let cap3 = CapUrn::from_string(&format!("cap:in=\"{}\";test;out=\"{}\"", in_bin, out_obj))
            .unwrap();
        assert!(!cap1.accepts(&cap3));

        // Different out_urn should not match
        let cap4 = CapUrn::from_string(&format!("cap:in=\"{}\";test;out=\"{}\"", in_str, out_int))
            .unwrap();
        assert!(!cap1.accepts(&cap4));

        // Wildcard in=* direction: cap5 has media: for in, specific for out
        let cap5 = CapUrn::from_string(&format!("cap:in=*;test;out=\"{}\"", out_obj)).unwrap();
        // cap1 (specific in) as pattern rejects cap5 (bare media: in) — specific pattern doesn't accept broad instance
        assert!(!cap1.accepts(&cap5));
        // cap5 (wildcard in) as pattern accepts cap1 (specific in) — wildcard pattern accepts anything
        assert!(cap5.accepts(&cap1));
    }

    // TEST004: Test that unquoted keys and values are normalized to lowercase
    #[test]
    fn test004_unquoted_values_lowercased() {
        // Mixed-case keyed tags + a marker. Both keys and unquoted
        // values are lowercased on parse.
        let cap = CapUrn::from_string(&test_urn("Generate;EXT=PDF;Target=Thumbnail")).unwrap();

        assert!(cap.has_marker_tag("generate"));
        assert_eq!(cap.get_tag("ext"), Some(&exact("pdf")));
        assert_eq!(cap.get_tag("target"), Some(&exact("thumbnail")));

        // Key lookup is case-insensitive: uppercase variants of an
        // existing key resolve to the same keyed tag.
        assert_eq!(cap.get_tag("EXT"), Some(&exact("pdf")));
        assert_eq!(cap.get_tag("Ext"), Some(&exact("pdf")));

        // Tag order in the source string does not affect canonical
        // form — parsed URNs sort tags alphabetically before
        // serializing.
        let cap2 = CapUrn::from_string(&test_urn("target=thumbnail;ext=pdf;generate")).unwrap();
        assert_eq!(cap.to_string(), cap2.to_string());
        assert_eq!(cap, cap2);
    }

    // TEST005: Test that quoted values preserve case while unquoted are lowercased
    #[test]
    fn test005_quoted_values_preserve_case() {
        // Quoted values preserve their case
        let cap = CapUrn::from_string(&test_urn(r#"key="Value With Spaces""#)).unwrap();
        assert_eq!(cap.get_tag("key"), Some(&exact("Value With Spaces")));

        // Key is still lowercase
        let cap2 = CapUrn::from_string(&test_urn(r#"KEY="Value With Spaces""#)).unwrap();
        assert_eq!(cap2.get_tag("key"), Some(&exact("Value With Spaces")));

        // Unquoted vs quoted case difference
        let unquoted = CapUrn::from_string(&test_urn("key=UPPERCASE")).unwrap();
        let quoted = CapUrn::from_string(&test_urn(r#"key="UPPERCASE""#)).unwrap();
        assert_eq!(unquoted.get_tag("key"), Some(&exact("uppercase"))); // lowercase
        assert_eq!(quoted.get_tag("key"), Some(&exact("UPPERCASE"))); // preserved
        assert_ne!(unquoted, quoted); // NOT equal
    }

    // TEST006: Test that quoted values can contain special characters (semicolons, equals, spaces)
    #[test]
    fn test006_quoted_value_special_chars() {
        // Semicolons in quoted values
        let cap = CapUrn::from_string(&test_urn(r#"key="value;with;semicolons""#)).unwrap();
        assert_eq!(
            cap.get_tag("key"),
            Some(&exact("value;with;semicolons"))
        );

        // Equals in quoted values
        let cap2 = CapUrn::from_string(&test_urn(r#"key="value=with=equals""#)).unwrap();
        assert_eq!(cap2.get_tag("key"), Some(&exact("value=with=equals")));

        // Spaces in quoted values
        let cap3 = CapUrn::from_string(&test_urn(r#"key="hello world""#)).unwrap();
        assert_eq!(cap3.get_tag("key"), Some(&exact("hello world")));
    }

    // TEST007: Test that escape sequences in quoted values (\" and \\) are parsed correctly
    #[test]
    fn test007_quoted_value_escape_sequences() {
        // Escaped quotes
        let cap = CapUrn::from_string(&test_urn(r#"key="value\"quoted\"""#)).unwrap();
        assert_eq!(cap.get_tag("key"), Some(&exact(r#"value"quoted""#)));

        // Escaped backslashes
        let cap2 = CapUrn::from_string(&test_urn(r#"key="path\\file""#)).unwrap();
        assert_eq!(cap2.get_tag("key"), Some(&exact(r#"path\file"#)));

        // Mixed escapes
        let cap3 = CapUrn::from_string(&test_urn(r#"key="say \"hello\\world\"""#)).unwrap();
        assert_eq!(
            cap3.get_tag("key"),
            Some(&exact(r#"say "hello\world""#))
        );
    }

    // TEST008: Test that mixed quoted and unquoted values in same URN parse correctly
    #[test]
    fn test008_mixed_quoted_unquoted() {
        let cap = CapUrn::from_string(&test_urn(r#"a="Quoted";b=simple"#)).unwrap();
        assert_eq!(cap.get_tag("a"), Some(&exact("Quoted")));
        assert_eq!(cap.get_tag("b"), Some(&exact("simple")));
    }

    // TEST009: Test that unterminated quote produces UnterminatedQuote error
    #[test]
    fn test009_unterminated_quote_error() {
        let result = CapUrn::from_string(&test_urn(r#"key="unterminated"#));
        assert!(result.is_err());
        if let Err(e) = result {
            assert!(matches!(e, CapUrnError::UnterminatedQuote(_)));
        }
    }

    // TEST010: Test that invalid escape sequences (like \n, \x) produce InvalidEscapeSequence error
    #[test]
    fn test010_invalid_escape_sequence_error() {
        let result = CapUrn::from_string(&test_urn(r#"key="bad\n""#));
        assert!(result.is_err());
        if let Err(e) = result {
            assert!(matches!(e, CapUrnError::InvalidEscapeSequence(_)));
        }

        // Invalid escape at end
        let result2 = CapUrn::from_string(&test_urn(r#"key="bad\x""#));
        assert!(result2.is_err());
        if let Err(e) = result2 {
            assert!(matches!(e, CapUrnError::InvalidEscapeSequence(_)));
        }
    }

    // TEST011: Test that serialization uses smart quoting (no quotes for simple lowercase, quotes for special chars/uppercase)
    #[test]
    fn test011_serialization_smart_quoting() {
        // Simple lowercase value - no quoting needed
        let cap = CapUrnBuilder::new()
            .in_spec(MEDIA_VOID)
            .out_spec(MEDIA_OBJECT)
            .tag("key", "simple")
            .build()
            .unwrap();
        // The serialized form should contain key=simple (unquoted)
        let s = cap.to_string();
        assert!(s.contains("key=simple"));

        // Value with spaces - needs quoting
        let cap2 = CapUrnBuilder::new()
            .in_spec(MEDIA_VOID)
            .out_spec(MEDIA_OBJECT)
            .tag("key", "has spaces")
            .build()
            .unwrap();
        let s2 = cap2.to_string();
        assert!(s2.contains(r#"key="has spaces""#));

        // Value with uppercase - needs quoting to preserve
        let cap4 = CapUrnBuilder::new()
            .in_spec(MEDIA_VOID)
            .out_spec(MEDIA_OBJECT)
            .tag("key", "HasUpper")
            .build()
            .unwrap();
        let s4 = cap4.to_string();
        assert!(s4.contains(r#"key="HasUpper""#));
    }

    // TEST012: Test that simple cap URN round-trips (parse -> serialize -> parse equals original)
    #[test]
    fn test012_round_trip_simple() {
        let original = test_urn("generate;ext=pdf");
        let cap = CapUrn::from_string(&original).unwrap();
        let serialized = cap.to_string();
        let reparsed = CapUrn::from_string(&serialized).unwrap();
        assert_eq!(cap, reparsed);
    }

    // TEST013: Test that quoted values round-trip preserving case and spaces
    #[test]
    fn test013_round_trip_quoted() {
        let original = test_urn(r#"key="Value With Spaces""#);
        let cap = CapUrn::from_string(&original).unwrap();
        let serialized = cap.to_string();
        let reparsed = CapUrn::from_string(&serialized).unwrap();
        assert_eq!(cap, reparsed);
        assert_eq!(
            reparsed.get_tag("key"),
            Some(&exact("Value With Spaces"))
        );
    }

    // TEST014: Test that escape sequences round-trip correctly
    #[test]
    fn test014_round_trip_escapes() {
        let original = test_urn(r#"key="value\"with\\escapes""#);
        let cap = CapUrn::from_string(&original).unwrap();
        assert_eq!(
            cap.get_tag("key"),
            Some(&exact(r#"value"with\escapes"#))
        );
        let serialized = cap.to_string();
        let reparsed = CapUrn::from_string(&serialized).unwrap();
        assert_eq!(cap, reparsed);
    }

    // TEST015: Test that cap: prefix is required and case-insensitive
    #[test]
    fn test015_cap_prefix_required() {
        // Missing cap: prefix should fail
        assert!(CapUrn::from_string(&format!(
            "in=\"{}\";out=\"{}\";generate",
            MEDIA_VOID, MEDIA_OBJECT
        ))
        .is_err());
        // A URN of another prefix is no cap
        assert_eq!(
            CapUrn::from_string("media:generate"),
            Err(CapUrnError::MissingCapPrefix)
        );

        // Valid cap: prefix should work
        let cap = CapUrn::from_string(&test_urn("generate;ext=pdf")).unwrap();
        assert!(cap.has_marker_tag("generate"));

        // Case-insensitive prefix
        let cap2 = CapUrn::from_string(&format!(
            "CAP:in=\"{}\";out=\"{}\";generate",
            MEDIA_VOID, MEDIA_OBJECT
        ))
        .unwrap();
        assert!(cap2.has_marker_tag("generate"));
    }

    // TEST016: Test that trailing semicolon is equivalent (same hash, same string, matches)
    #[test]
    fn test016_trailing_semicolon_equivalence() {
        // Both with and without trailing semicolon should be equivalent
        let cap1 = CapUrn::from_string(&test_urn("generate;ext=pdf")).unwrap();
        let cap2 = CapUrn::from_string(&format!("{};", test_urn("generate;ext=pdf"))).unwrap();

        // They should be equal
        assert_eq!(cap1, cap2);

        // They should have same hash
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};

        let mut hasher1 = DefaultHasher::new();
        cap1.hash(&mut hasher1);
        let hash1 = hasher1.finish();

        let mut hasher2 = DefaultHasher::new();
        cap2.hash(&mut hasher2);
        let hash2 = hasher2.finish();

        assert_eq!(hash1, hash2);

        // They should have same string representation (canonical form)
        assert_eq!(cap1.to_string(), cap2.to_string());

        // They should match each other
        assert!(cap1.accepts(&cap2));
        assert!(cap2.accepts(&cap1));
    }

    // TEST939: The canonical form drops `in=media:` and `out=media:`
    // segments. Every spelling of "the same cap with wildcard in/out"
    // collapses to one byte-identical canonical string. This is the
    // contract that makes registry lookups work: the cap-publisher
    // hashes `<canonical-urn>` to compute the cache key, and every
    // language port (Rust, Go, Python, JS, ObjC) must agree on the
    // canonical form for cross-language lookups to land on the same
    // key. A regression that emitted the wildcard segments would
    // silently move the published cap to a different SHA-256 bucket,
    // 404'ing every reader that hashes the canonical form.
    #[test]
    fn test939_cap_urn_canonical_form_drops_wildcard_in_out() {
        let canonical = "cap:decimate-sequence";
        let variants = [
            "cap:decimate-sequence",
            "cap:decimate-sequence;in=media:;out=media:",
            "cap:in=media:;out=media:;decimate-sequence",
            "cap:in=media:;decimate-sequence;out=media:",
        ];
        for v in variants {
            let parsed = CapUrn::from_string(v).expect("variant must parse");
            assert_eq!(
                parsed.to_string(),
                canonical,
                "input {:?} canonicalized to {:?}, expected {:?} — wildcard \
                 in/out segments must be elided so the registry SHA-256 key \
                 is stable across input spellings",
                v,
                parsed.to_string(),
                canonical
            );
        }
        let generic_top = CapUrn::from_string("cap:in=media:;out=media:");
        assert!(matches!(
            generic_top,
            Err(CapUrnError::IllegalDeclaration(_))
        ));

        let identity = CapUrn::from_string("cap:effect=none").expect("identity cap must parse");
        assert_eq!(identity.to_string(), "cap:effect=none");
        assert_ne!(identity.to_string(), "cap:");
    }

    // TEST017: Test tag matching: exact match, subset match, wildcard match, value mismatch
    #[test]
    fn test017_tag_matching() {
        let cap = CapUrn::from_string(&test_urn("generate;ext=pdf;target=thumbnail")).unwrap();

        // Exact match — both directions accept
        let request1 = CapUrn::from_string(&test_urn("generate;ext=pdf;target=thumbnail")).unwrap();
        assert!(cap.accepts(&request1));
        assert!(request1.accepts(&cap));

        // Routing direction: request(generate) accepts cap(op,ext,target) — request only needs op
        let request2 = CapUrn::from_string(&test_urn("generate")).unwrap();
        assert!(request2.accepts(&cap));
        // Reverse: cap(op,ext,target) as pattern rejects request missing ext,target
        assert!(!cap.accepts(&request2));

        // Routing direction: request(ext=*) accepts cap(ext=pdf) — wildcard matches specific
        let request3 = CapUrn::from_string(&test_urn("ext=*")).unwrap();
        assert!(request3.accepts(&cap));

        // Conflicting value — neither direction accepts
        let request4 = CapUrn::from_string(&test_urn("extract")).unwrap();
        assert!(!cap.accepts(&request4));
        assert!(!request4.accepts(&cap));
    }

    // TEST018: Test that quoted values with different case do NOT match (case-sensitive)
    #[test]
    fn test018_matching_case_sensitive_values() {
        // Values with different case should NOT match
        let cap1 = CapUrn::from_string(&test_urn(r#"key="Value""#)).unwrap();
        let cap2 = CapUrn::from_string(&test_urn(r#"key="value""#)).unwrap();
        assert!(!cap1.accepts(&cap2));
        assert!(!cap2.accepts(&cap1));

        // Same case should match
        let cap3 = CapUrn::from_string(&test_urn(r#"key="Value""#)).unwrap();
        assert!(cap1.accepts(&cap3));
    }

    // TEST019: Missing tag in instance causes rejection — pattern's tags are constraints
    #[test]
    fn test019_missing_tag_handling() {
        let cap = CapUrn::from_string(&test_urn("generate")).unwrap();
        let request1 = CapUrn::from_string(&test_urn("ext=pdf")).unwrap();

        // cap(op) as pattern: instance(ext) missing op → reject
        assert!(!cap.accepts(&request1));
        // request(ext) as pattern: instance(cap) missing ext → reject
        assert!(!request1.accepts(&cap));

        // Routing: request(op) accepts cap(op,ext) — instance has op → match
        let cap2 = CapUrn::from_string(&test_urn("generate;ext=pdf")).unwrap();
        let request2 = CapUrn::from_string(&test_urn("generate")).unwrap();
        assert!(request2.accepts(&cap2));
        // Reverse: cap(op,ext) as pattern rejects request missing ext
        assert!(!cap2.accepts(&request2));
    }

    // TEST020: Specificity is the sum of per-tag truth-table scores
    // across in/out/y. Marker tags (bare segments like `generate`) are
    // must-have-any (score 2), exact `key=value` tags score 4,
    // missing/`?` score 0, `x?=v` 1, `x!=v` 3, `!` 5.
    //
    // test_urn() builds "cap:in=media:void;out=media:record;<tags>"
    // so the directional baseline is:
    //   in:  media:void  -> {void=*}     -> 2
    //   out: media:record -> {record=*}  -> 2
    // Total directional baseline: 4.
    #[test]
    fn test020_specificity() {
        // test_urn() prepends in="media:void" (1 marker, score 2) and
        // out="media:record" (1 marker, score 2). Cap-URN spec is
        // 10_000 * spec_U(out) + 100 * spec_U(in) + spec_U(y).
        let cap1 = CapUrn::from_string(&test_urn("type=general")).unwrap();
        let cap2 = CapUrn::from_string(&test_urn("generate")).unwrap();
        let cap3 = CapUrn::from_string(&test_urn("op;ext=pdf")).unwrap();

        // out=2, in=2, y=4 (type=general exact)
        assert_eq!(cap1.specificity(), 10_000 * 2 + 100 * 2 + 4);
        // out=2, in=2, y=2 (generate marker = must-have-any)
        assert_eq!(cap2.specificity(), 10_000 * 2 + 100 * 2 + 2);
        // out=2, in=2, y=2+4 (op marker, ext=pdf exact)
        assert_eq!(cap3.specificity(), 10_000 * 2 + 100 * 2 + 6);

        // Wildcard in direction normalizes to media: (no tags, score 0).
        let cap4 = CapUrn::from_string(&format!("cap:in=*;out=\"{}\";test", MEDIA_OBJECT)).unwrap();
        // out=2 (record=*), in=0 (media: empty), y=2 (test marker)
        assert_eq!(cap4.specificity(), 10_000 * 2 + 100 * 0 + 2);
    }

    // TEST021: Test builder creates cap URN with correct tags and direction specs
    #[test]
    fn test021_builder() {
        let cap = CapUrnBuilder::new()
            .in_spec(MEDIA_VOID)
            .out_spec(MEDIA_OBJECT)
            .marker("generate")
            .tag("target", "thumbnail")
            .tag("ext", "pdf")
            .build()
            .unwrap();

        assert!(cap.has_marker_tag("generate"));
        assert_eq!(cap.in_spec(), MEDIA_VOID);
        assert_eq!(cap.out_spec(), MEDIA_OBJECT);
    }

    // TEST022: Test builder requires both in_spec and out_spec
    #[test]
    fn test022_builder_requires_direction() {
        // Missing in_spec should fail
        let result = CapUrnBuilder::new()
            .out_spec(MEDIA_OBJECT)
            .tag("op", "test")
            .build();
        assert!(result.is_err());

        // Missing out_spec should fail
        let result = CapUrnBuilder::new()
            .in_spec(MEDIA_VOID)
            .tag("op", "test")
            .build();
        assert!(result.is_err());

        // Both present should succeed
        let result = CapUrnBuilder::new()
            .in_spec(MEDIA_VOID)
            .out_spec(MEDIA_OBJECT)
            .build();
        assert!(result.is_ok());

        let invalid_tag = CapUrnBuilder::new()
            .in_spec(MEDIA_VOID)
            .out_spec(MEDIA_OBJECT)
            .tag("123", "value")
            .build();
        assert!(matches!(invalid_tag, Err(CapUrnError::InvalidCharacter(_))));

        let reserved_tag = std::panic::catch_unwind(|| {
            let _ = CapUrnBuilder::new().tag("in", "media:void");
        });
        assert!(reserved_tag.is_err());

        let reserved_marker = std::panic::catch_unwind(|| {
            let _ = CapUrnBuilder::new().marker("effect");
        });
        assert!(reserved_marker.is_err());
    }

    // TEST023: Test builder lowercases keys but preserves value case
    #[test]
    fn test023_builder_preserves_case() {
        let cap = CapUrnBuilder::new()
            .in_spec(MEDIA_VOID)
            .out_spec(MEDIA_OBJECT)
            .tag("KEY", "ValueWithCase")
            .build()
            .unwrap();

        // Key is lowercase
        assert_eq!(cap.get_tag("key"), Some(&exact("ValueWithCase")));
    }

    // TEST024: Directional accepts — pattern's tags are constraints, instance must satisfy
    #[test]
    fn test024_directional_accepts() {
        let cap1 = CapUrn::from_string(&test_urn("generate;ext=pdf")).unwrap();
        let cap2 = CapUrn::from_string(&test_urn("generate;format=*")).unwrap();
        let cap3 = CapUrn::from_string(&test_urn("type=image;extract")).unwrap();

        // cap1(op,ext) as pattern: cap2 missing ext → reject
        assert!(!cap1.accepts(&cap2));
        // cap2(op,format) as pattern: cap1 missing format → reject
        assert!(!cap2.accepts(&cap1));
        // op mismatch: neither direction accepts
        assert!(!cap1.accepts(&cap3));
        assert!(!cap3.accepts(&cap1));

        // Routing: general request(op) accepts specific cap(op,ext) — instance has op
        let cap4 = CapUrn::from_string(&test_urn("generate")).unwrap();
        assert!(cap4.accepts(&cap1)); // cap4 only requires op, cap1 has it
                                      // Reverse: specific cap(op,ext) rejects general request missing ext
        assert!(!cap1.accepts(&cap4));

        // Different direction specs: neither accepts the other
        let cap5 = CapUrn::from_string(&format!(
            "cap:in=\"media:document;ext=pdf\";out=\"{}\";generate",
            MEDIA_OBJECT
        ))
        .unwrap();
        assert!(!cap1.accepts(&cap5));
        assert!(!cap5.accepts(&cap1));
    }

    // TEST025: find_best_match chooses the serving cap closest to the request: an exact match over a refinement
    #[test]
    fn test025_best_match() {
        let caps = vec![
            CapUrn::from_string(&test_urn("op")).unwrap(),
            CapUrn::from_string(&test_urn("generate;ext=pdf")).unwrap(),
            CapUrn::from_string(&test_urn("generate")).unwrap(),
        ];

        let request = CapUrn::from_string(&test_urn("generate")).unwrap();
        // Both generate caps serve the request; the pdf one is more specific.
        assert!(caps[1].is_dispatchable(&request));
        assert!(caps[2].is_dispatchable(&request));
        assert!(caps[1].specificity() > caps[2].specificity());

        let best = CapMatcher::find_best_match(&caps, &request).unwrap();

        // The exact match wins over the more specific refinement, though it is
        // registered after it.
        assert_eq!(best, &caps[2]);

        // A refinement is chosen when nothing matches exactly.
        let without_exact = vec![caps[0].clone(), caps[1].clone()];
        let best = CapMatcher::find_best_match(&without_exact, &request).unwrap();
        assert_eq!(best.get_tag("ext"), Some(&exact("pdf")));
    }

    // TEST026: Test merge combines tags from both caps, subset keeps only specified tags
    #[test]
    fn test026_merge_and_subset() {
        let cap1 = CapUrn::from_string(&test_urn("generate")).unwrap();
        let cap2 = CapUrn::from_string(&format!(
            "cap:in=media:;out=media:integer;ext=pdf;output=binary"
        ))
        .unwrap();

        let merged = cap1.merge(&cap2);
        // Merged takes in/out from cap2
        assert_eq!(merged.in_spec(), "media:");
        assert_eq!(merged.out_spec(), "media:integer");
        // Has tags from both
        assert!(merged.has_marker_tag("generate"));
        assert_eq!(merged.get_tag("ext"), Some(&exact("pdf")));

        let subset = merged.subset(&["type", "ext"]);
        // subset keeps in/out from merged
        assert_eq!(subset.in_spec(), "media:");
        assert_eq!(subset.get_tag("ext"), Some(&exact("pdf")));
        assert_eq!(subset.get_tag("type"), None);
    }

    // TEST027: Test with_wildcard_tag sets tag to wildcard, including in/out
    #[test]
    fn test027_wildcard_tag() {
        let cap = CapUrn::from_string(&test_urn("ext=pdf")).unwrap();
        let wildcarded = cap.clone().with_wildcard_tag("ext");

        assert_eq!(wildcarded.get_tag("ext"), Some(&Constraint::present()));

        // Test wildcarding in/out
        let wildcard_in = cap.clone().with_wildcard_tag("in");
        assert_eq!(wildcard_in.in_spec(), MEDIA_IDENTITY);

        let wildcard_out = cap.clone().with_wildcard_tag("out");
        assert_eq!(wildcard_out.out_spec(), MEDIA_IDENTITY);
    }

    // TEST28: Test empty cap URN is illegal after effect transition
    #[test]
    fn test28_empty_cap_urn_is_illegal() {
        assert!(matches!(
            CapUrn::from_string("cap:"),
            Err(CapUrnError::IllegalDeclaration(_))
        ));
        assert!(matches!(
            CapUrn::from_string("cap:;"),
            Err(CapUrnError::IllegalDeclaration(_))
        ));
    }

    // TEST029: Test minimal valid cap URN has just in and out, empty tags
    #[test]
    fn test029_minimal_cap_urn() {
        // Minimal valid cap URN has just in and out
        let cap = CapUrn::from_string(&format!(
            "cap:in=\"{}\";out=\"{}\"",
            MEDIA_VOID, MEDIA_OBJECT
        ))
        .unwrap();
        assert_eq!(cap.in_spec(), MEDIA_VOID);
        assert_eq!(cap.out_spec(), MEDIA_OBJECT);
        assert!(cap.tags.is_empty());
    }

    // TEST030: Test extended characters (forward slashes, colons) in tag values
    #[test]
    fn test030_extended_character_support() {
        // Test forward slashes and colons in tag components
        let cap =
            CapUrn::from_string(&test_urn("url=https://example_org/api;path=/some/file")).unwrap();
        assert_eq!(
            cap.get_tag("url"),
            Some(&exact("https://example_org/api"))
        );
        assert_eq!(cap.get_tag("path"), Some(&exact("/some/file")));

        // `=` still needs quotes; `,` stands bare
        let cap = CapUrn::from_string(&test_urn(r#"list=a,b;url="https://example.org/a?b=c""#))
            .unwrap();
        assert_eq!(cap.get_tag("url"), Some(&exact("https://example.org/a?b=c")));
        assert_eq!(cap.get_tag("list"), Some(&exact("a,b")));
        assert!(CapUrn::from_string(&test_urn("url=https://example.org/a?b=c")).is_err());
    }

    // TEST031: Test wildcard rejected in keys but accepted in values
    #[test]
    fn test031_wildcard_restrictions() {
        // Wildcard should be rejected in keys
        assert!(CapUrn::from_string(&test_urn("*=value")).is_err());

        // Wildcard should be accepted in values
        let cap = CapUrn::from_string(&test_urn("key=*")).unwrap();
        assert_eq!(cap.get_tag("key"), Some(&Constraint::present()));
    }

    // TEST7230: a cap-tag may be a set of values, and a value given twice in
    // one set is refused as a DuplicateValue.
    #[test]
    fn test7230_a_cap_tag_set_and_a_value_given_twice() {
        let cap = CapUrn::from_string(&test_urn("format=yaml|json")).unwrap();
        assert_eq!(
            cap.get_tag("format"),
            Some(&Constraint::one_of(["json".to_string(), "yaml".to_string()], false))
        );
        assert!(cap.to_string().contains("format=json|yaml"), "{}", cap);
        match CapUrn::from_string(&test_urn("format=json|json")) {
            Err(CapUrnError::DuplicateValue(msg)) => assert!(msg.contains("json"), "{}", msg),
            other => panic!("expected a duplicate value, got {:?}", other),
        }
    }

    // TEST032: Test duplicate keys are rejected with DuplicateKey error
    #[test]
    fn test032_duplicate_key_rejection() {
        let result = CapUrn::from_string(&test_urn("key=value1;key=value2"));
        assert!(result.is_err());
        if let Err(e) = result {
            assert!(matches!(e, CapUrnError::DuplicateKey(_)));
        }
    }

    // TEST033: Test keys that begin with a digit are rejected, digits after the first letter allowed, numeric values allowed
    #[test]
    fn test033_numeric_key_restriction() {
        // A key begins with a letter
        assert!(matches!(
            CapUrn::from_string(&test_urn("123=value")),
            Err(CapUrnError::InvalidCharacter(_))
        ));
        assert!(matches!(
            CapUrn::from_string(&test_urn("123key=value")),
            Err(CapUrnError::InvalidCharacter(_))
        ));

        // Digits after the first letter are allowed
        assert!(CapUrn::from_string(&test_urn("key123=value")).is_ok());

        // Pure numeric values should be allowed
        assert!(CapUrn::from_string(&test_urn("key=123")).is_ok());
    }

    // TEST034: Test empty values are rejected
    #[test]
    fn test034_empty_value_error() {
        assert!(CapUrn::from_string(&test_urn("key=")).is_err());
        assert!(CapUrn::from_string(&test_urn("key=;other=value")).is_err());
    }

    // TEST035: Test has_tag is case-sensitive for values, case-insensitive for keys, and reads cap-tags only
    #[test]
    fn test035_has_tag_case_sensitive() {
        let cap = CapUrn::from_string(&test_urn(r#"key="Value""#)).unwrap();

        // Exact case match works
        assert!(cap.has_tag("key", "Value"));

        // Different case does not match
        assert!(!cap.has_tag("key", "value"));
        assert!(!cap.has_tag("key", "VALUE"));

        // Key lookup is case-insensitive
        assert!(cap.has_tag("KEY", "Value"));
        assert!(cap.has_tag("Key", "Value"));

        // The direction is not a cap-tag: it is read with in_spec/out_spec
        assert!(!cap.has_tag("in", MEDIA_VOID));
        assert!(!cap.has_tag("out", MEDIA_OBJECT));
        assert_eq!(cap.in_spec(), MEDIA_VOID);
        assert_eq!(cap.out_spec(), MEDIA_OBJECT);
    }

    // TEST036: Test with_tag preserves value case
    #[test]
    fn test036_with_tag_preserves_value() -> Result<(), CapUrnError> {
        let cap = CapUrn::new(
            MEDIA_VOID.to_string(),
            MEDIA_OBJECT.to_string(),
            "declared".to_string(),
            BTreeMap::new(),
        )?
        .with_tag("key", exact("ValueWithCase"))?;
        assert_eq!(cap.get_tag("key"), Some(&exact("ValueWithCase")));
        Ok(())
    }

    // TEST037: Test with_tag rejects empty value
    #[test]
    fn test037_with_tag_rejects_empty_value() -> Result<(), CapUrnError> {
        let cap = CapUrn::new(
            MEDIA_VOID.to_string(),
            MEDIA_OBJECT.to_string(),
            "declared".to_string(),
            BTreeMap::new(),
        )?;
        let result = cap.with_tag("key", exact(""));
        assert!(result.is_err());
        Ok(())
    }

    // TEST038: Test semantic equivalence of unquoted and quoted simple lowercase values
    #[test]
    fn test038_semantic_equivalence() {
        // Unquoted and quoted simple lowercase values are equivalent
        let unquoted = CapUrn::from_string(&test_urn("key=simple")).unwrap();
        let quoted = CapUrn::from_string(&test_urn(r#"key="simple""#)).unwrap();
        assert_eq!(unquoted, quoted);

        // Both serialize the same way (unquoted for simple values)
        assert!(unquoted.to_string().contains("key=simple"));
        assert!(quoted.to_string().contains("key=simple"));
    }

    // TEST039: Test the direction is read with in_spec/out_spec, and get_tag reads cap-tags only
    #[test]
    fn test039_direction_specs_are_not_cap_tags() {
        let in_str = "media:string";
        let out_int = "media:integer";
        let cap = CapUrn::from_string(&format!("cap:in=\"{}\";test;out=\"{}\"", in_str, out_int))
            .unwrap();

        assert_eq!(cap.in_spec(), in_str);
        assert_eq!(cap.out_spec(), out_int);
        assert!(cap.has_marker_tag("test"));

        // in, out and effect are not cap-tags, whatever their case
        for key in ["in", "out", "effect", "IN", "OUT"] {
            assert_eq!(cap.get_tag(key), None, "{}", key);
        }
        assert_eq!(cap.tags().len(), 1);
    }

    // ============================================================================
    // MATCHING SEMANTICS SPECIFICATION TESTS
    // These tests verify the exact matching semantics
    // All implementations (Rust, Go, JS, ObjC) must pass these identically
    // Note: All tests now require in/out direction specs using media URNs
    // ============================================================================

    // TEST040: Matching semantics - exact match succeeds
    #[test]
    fn test040_matching_semantics_test1_exact_match() {
        // Test 1: Exact match
        let cap = CapUrn::from_string(&test_urn("generate;ext=pdf")).unwrap();
        let request = CapUrn::from_string(&test_urn("generate;ext=pdf")).unwrap();
        assert!(cap.accepts(&request), "Test 1: Exact match should succeed");
    }

    // TEST041: Matching semantics - cap missing tag matches (implicit wildcard)
    #[test]
    fn test041_matching_semantics_test2_cap_missing_tag() {
        // Test 2: Cap missing tag (implicit wildcard for other tags, not direction)
        let cap = CapUrn::from_string(&test_urn("generate")).unwrap();
        let request = CapUrn::from_string(&test_urn("generate;ext=pdf")).unwrap();
        assert!(
            cap.accepts(&request),
            "Test 2: Cap missing tag should match (implicit wildcard)"
        );
    }

    // TEST042: Pattern rejects instance missing required tags
    #[test]
    fn test042_matching_semantics_test3_cap_has_extra_tag() {
        let cap = CapUrn::from_string(&test_urn("generate;ext=pdf;version=2")).unwrap();
        let request = CapUrn::from_string(&test_urn("generate;ext=pdf")).unwrap();
        // cap(op,ext,version) as pattern rejects request missing version
        assert!(
            !cap.accepts(&request),
            "Pattern rejects instance missing required tag"
        );
        // Routing: request(op,ext) accepts cap(op,ext,version) — instance has all request needs
        assert!(
            request.accepts(&cap),
            "Request pattern satisfied by more-specific cap"
        );
    }

    // TEST043: A request saying "some ext" is not a pdf
    //
    // `ext` promises presence, not a value, so a pattern requiring ext=pdf does
    // not accept it; reading it as "whatever the pattern wants" made `ext` and
    // `ext=pdf` equivalent (tagged-urn formal, marker_is_not_exact). The other
    // way holds: "some ext" accepts a pdf. The test is kept so this path is not
    // taken again.
    #[test]
    fn test043_matching_semantics_test4_request_has_wildcard() {
        let cap = CapUrn::from_string(&test_urn("generate;ext=pdf")).unwrap();
        let request = CapUrn::from_string(&test_urn("generate;ext=*")).unwrap();
        assert!(!cap.accepts(&request), "a pdf pattern does not accept \"some ext\"");
        assert!(request.accepts(&cap), "\"some ext\" accepts a pdf");
    }

    // TEST044: Matching semantics - cap wildcard matches specific request value
    #[test]
    fn test044_matching_semantics_test5_cap_has_wildcard() {
        // Test 5: Cap has wildcard
        let cap = CapUrn::from_string(&test_urn("generate;ext=*")).unwrap();
        let request = CapUrn::from_string(&test_urn("generate;ext=pdf")).unwrap();
        assert!(cap.accepts(&request), "Test 5: Cap wildcard should match");
    }

    // TEST045: Matching semantics - value mismatch does not match
    #[test]
    fn test045_matching_semantics_test6_value_mismatch() {
        // Test 6: Value mismatch
        let cap = CapUrn::from_string(&test_urn("generate;ext=pdf")).unwrap();
        let request = CapUrn::from_string(&test_urn("generate;ext=docx")).unwrap();
        assert!(
            !cap.accepts(&request),
            "Test 6: Value mismatch should not match"
        );
    }

    // TEST046: Matching semantics - fallback pattern (cap missing tag = implicit wildcard)
    #[test]
    fn test046_matching_semantics_test7_fallback_pattern() {
        // Test 7: Fallback pattern
        let in_bin = "media:binary";
        let cap = CapUrn::from_string(&format!(
            "cap:in=\"{}\";generate-thumbnail;out=\"{}\"",
            in_bin, in_bin
        ))
        .unwrap();
        let request = CapUrn::from_string(&format!(
            "cap:ext=wav;in=\"{}\";generate-thumbnail;out=\"{}\"",
            in_bin, in_bin
        ))
        .unwrap();
        assert!(
            cap.accepts(&request),
            "Test 7: Fallback pattern should match (cap missing ext = implicit wildcard)"
        );
    }

    // TEST047: Matching semantics - thumbnail fallback with void input
    #[test]
    fn test047_matching_semantics_test7b_thumbnail_void_input() {
        // Test 7b: Thumbnail fallback with void input (real-world scenario)
        let out_bin = "media:binary";
        let cap = CapUrn::from_string(&format!(
            "cap:in=\"{}\";generate-thumbnail;out=\"{}\"",
            MEDIA_VOID, out_bin
        ))
        .unwrap();
        let request = CapUrn::from_string(&format!(
            "cap:ext=wav;in=\"{}\";generate-thumbnail;out=\"{}\"",
            MEDIA_VOID, out_bin
        ))
        .unwrap();
        assert!(
            cap.accepts(&request),
            "Test 7b: Thumbnail fallback with void input should match"
        );
    }

    // TEST048: A pattern that leaves a side open asks nothing of it
    //
    // `cap:generate` as a pattern says nothing of what a cap takes or gives:
    // both are unknown, not the type "anything", so it fits a cap that takes a
    // string and gives a record. Read as a type, its open output would be
    // covered only by a cap that gives `media:` — which is how a pattern
    // search came to find nothing (../formal, Query.ofPattern and
    // fits_asks_what_the_cap_gives). The test is kept so this path is not taken
    // again.
    #[test]
    fn test048_matching_semantics_test8_wildcard_direction_matches_anything() {
        let cap = CapUrn::from_string("cap:generate").unwrap();
        let request = CapUrn::from_string(&format!(
            "cap:ext=pdf;in=media:string;generate;out=\"{}\"",
            MEDIA_OBJECT
        ))
        .unwrap();
        assert!(
            cap.accepts(&request),
            "a pattern with open sides fits a cap whatever it takes and gives"
        );
        // As descriptions the two are not the same cap, and a cap that gives
        // `media:` does not SERVE a request that needs the record.
        assert!(!cap.is_equivalent(&request));
        assert!(!cap.is_dispatchable(&request), "media: out guarantees no record");
        let any_output_request =
            CapUrn::from_string("cap:ext=pdf;in=media:string;generate").unwrap();
        assert!(
            cap.accepts(&any_output_request),
            "a generic handler accepts a more specific request that asks for no particular output"
        );
    }

    // TEST049: Non-overlapping tags — neither direction accepts
    #[test]
    fn test049_matching_semantics_test9_cross_dimension_independence() {
        let cap = CapUrn::from_string(&test_urn("generate")).unwrap();
        let request = CapUrn::from_string(&test_urn("ext=pdf")).unwrap();
        // cap(op) rejects request missing op; request(ext) rejects cap missing ext
        assert!(
            !cap.accepts(&request),
            "Pattern rejects instance missing required tag"
        );
        assert!(
            !request.accepts(&cap),
            "Reverse also rejects — non-overlapping tags"
        );
    }

    // TEST050: Matching semantics - direction mismatch prevents matching
    #[test]
    fn test050_matching_semantics_test10_direction_mismatch() {
        // Test 10: Direction mismatch prevents matching
        // media:string has tags {enc=utf8, form:scalar}, media: has no tags (wildcard)
        // Neither can provide input for the other (completely different marker tags)
        let cap = CapUrn::from_string(&format!(
            "cap:in=media:string;generate;out=\"{}\"",
            MEDIA_OBJECT
        ))
        .unwrap();
        let request =
            CapUrn::from_string(&format!("cap:in=media:;generate;out=\"{}\"", MEDIA_OBJECT))
                .unwrap();
        assert!(
            !cap.accepts(&request),
            "Test 10: Direction mismatch should not match"
        );
    }

    // TEST890: Semantic direction matching - generic candidate matches specific request
    #[test]
    fn test890_direction_semantic_matching() {
        // A cap accepting media: (generic wildcard) should match a request with media:document;ext=pdf (specific)
        // because media:document;ext=pdf has the media: wildcard pattern (accepts everything)
        let generic_cap = CapUrn::from_string(
            "cap:generate-thumbnail;in=media:;out=\"media:ext=png;image;thumbnail\"",
        )
        .unwrap();
        let pdf_request = CapUrn::from_string(
            "cap:generate-thumbnail;in=\"media:document;ext=pdf\";out=\"media:ext=png;image;thumbnail\"",
        )
        .unwrap();
        assert!(
            generic_cap.accepts(&pdf_request),
            "Generic wildcard candidate must match specific pdf request"
        );

        // Generic cap also matches epub (any media subtype)
        let epub_request = CapUrn::from_string(
            "cap:generate-thumbnail;in=media:epub;out=\"media:ext=png;image;thumbnail\"",
        )
        .unwrap();
        assert!(
            generic_cap.accepts(&epub_request),
            "Generic wildcard candidate must match epub request"
        );

        // Reverse: specific cap does NOT match generic request
        // A pdf-only handler cannot accept arbitrary bytes
        let pdf_cap = CapUrn::from_string(
            "cap:generate-thumbnail;in=\"media:document;ext=pdf\";out=\"media:ext=png;image;thumbnail\"",
        )
        .unwrap();
        let generic_request = CapUrn::from_string(
            "cap:generate-thumbnail;in=media:;out=\"media:ext=png;image;thumbnail\"",
        )
        .unwrap();
        assert!(
            !pdf_cap.accepts(&generic_request),
            "Specific pdf cap must NOT match generic wildcard request"
        );

        // Incompatible types: pdf cap does NOT match epub request
        assert!(
            !pdf_cap.accepts(&epub_request),
            "PDF-specific cap must NOT match epub request (epub lacks pdf marker)"
        );

        // Output direction: a pattern asking for an image fits a cap that gives
        // png thumbnails, since everything it gives is an image
        let specific_out_cap = CapUrn::from_string(
            "cap:generate-thumbnail;in=media:;out=\"media:ext=png;image;thumbnail\"",
        )
        .unwrap();
        let generic_out_request =
            CapUrn::from_string("cap:generate-thumbnail;in=media:;out=media:image").unwrap();
        assert!(
            generic_out_request.accepts(&specific_out_cap),
            "a pattern asking for an image fits a cap producing image;png;thumbnail"
        );

        // Reverse output: a pattern asking for png thumbnails does not fit a cap
        // whose declared output is an image of no file type
        let generic_out_cap =
            CapUrn::from_string("cap:generate-thumbnail;in=media:;out=media:image").unwrap();
        let specific_out_request = CapUrn::from_string(
            "cap:generate-thumbnail;in=media:;out=\"media:ext=png;image;thumbnail\"",
        )
        .unwrap();
        assert!(
            !specific_out_request.accepts(&generic_out_cap),
            "a pattern requiring image;png;thumbnail does not fit a cap producing an image of no file type"
        );
    }

    // TEST891: Semantic direction specificity — more constraints in
    // either axis means a higher score under the truth-table-driven
    // sum. media: (top, no tags) scores 0; each marker tag scores 2;
    // each exact tag scores 4.
    #[test]
    fn test891_direction_semantic_specificity() {
        let generic_cap = CapUrn::from_string(
            "cap:generate-thumbnail;in=media:;out=\"media:ext=png;image;thumbnail\"",
        )
        .unwrap();
        let specific_cap = CapUrn::from_string(
            "cap:generate-thumbnail;in=\"media:document;ext=pdf\";out=\"media:ext=png;image;thumbnail\"",
        )
        .unwrap();

        // generic:
        //   out=media:ext=png;image;thumbnail -> 4 (ext=png exact-value) + 2 + 2 = 8
        //   in=media:                     -> 0
        //   y: generate-thumbnail marker  -> 2
        //   spec_C = 10_000*8 + 100*0 + 2 = 80002
        assert_eq!(generic_cap.specificity(), 10_000 * 8 + 100 * 0 + 2);
        // specific:
        //   out=media:ext=png;image;thumbnail -> 8
        //   in=media:document;ext=pdf              -> 6 (ext=pdf is an exact-value tag: 4; document is a marker: 2)
        //   y: generate-thumbnail marker  -> 2
        //   spec_C = 10_000*8 + 100*6 + 2 = 80602
        assert_eq!(specific_cap.specificity(), 10_000 * 8 + 100 * 6 + 2);

        assert!(
            specific_cap.specificity() > generic_cap.specificity(),
            "pdf cap must be more specific than wildcard cap"
        );

        // CapMatcher should prefer the more specific cap when both match
        let pdf_request = CapUrn::from_string(
            "cap:generate-thumbnail;in=\"media:document;ext=pdf\";out=\"media:ext=png;image;thumbnail\"",
        )
        .unwrap();
        let caps = vec![generic_cap.clone(), specific_cap.clone()];
        let best = CapMatcher::find_best_match(&caps, &pdf_request).unwrap();
        assert_eq!(
            best.in_spec(),
            "media:document;ext=pdf",
            "CapMatcher must prefer the more specific pdf candidate"
        );
    }
}

// TEST639: bare/default top-to-top declared form is illegal
#[test]
fn test639_wildcard_001_empty_cap_is_illegal() {
    assert!(matches!(
        CapUrn::from_string("cap:"),
        Err(CapUrnError::IllegalDeclaration(_))
    ));
}

// TEST640: cap:in defaults to the same illegal bare top form
#[test]
fn test640_wildcard_002_in_only_is_illegal() {
    assert!(matches!(
        CapUrn::from_string("cap:in"),
        Err(CapUrnError::IllegalDeclaration(_))
    ));
}

// TEST641: cap:out defaults to the same illegal bare top form
#[test]
fn test641_wildcard_003_out_only_is_illegal() {
    assert!(matches!(
        CapUrn::from_string("cap:out"),
        Err(CapUrnError::IllegalDeclaration(_))
    ));
}

// TEST642: cap:in;out becomes the same illegal bare top form
#[test]
fn test642_wildcard_004_in_out_no_values_is_illegal() {
    assert!(matches!(
        CapUrn::from_string("cap:in;out"),
        Err(CapUrnError::IllegalDeclaration(_))
    ));
}

// TEST643: cap:in=*;out=* is the same illegal bare top form
#[test]
fn test643_wildcard_005_explicit_asterisk_is_illegal() {
    assert!(matches!(
        CapUrn::from_string("cap:in=*;out=*"),
        Err(CapUrnError::IllegalDeclaration(_))
    ));
}

// TEST644: cap:in=media:;out=* is the same illegal bare top form
#[test]
fn test644_wildcard_006_specific_in_wildcard_out_is_illegal() {
    assert!(matches!(
        CapUrn::from_string("cap:in=media:;out=*"),
        Err(CapUrnError::IllegalDeclaration(_))
    ));
}

// TEST645: cap:in=*;out=media:text has wildcard in, specific out
#[test]
fn test645_wildcard_007_wildcard_in_specific_out() {
    let cap =
        CapUrn::from_string("cap:in=*;out=media:text").expect("Wildcard in with specific out");
    assert_eq!(cap.in_spec(), "media:");
    assert_eq!(cap.out_spec(), "media:text");
}

// TEST646: cap:in=foo fails (invalid media URN)
#[test]
fn test646_wildcard_008_invalid_in_spec_fails() {
    let result = CapUrn::from_string("cap:in=foo;out=media:");
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(matches!(err, CapUrnError::InvalidInSpec(_)));
}

// TEST647: cap:in=media:;out=bar fails (invalid media URN)
#[test]
fn test647_wildcard_009_invalid_out_spec_fails() {
    let result = CapUrn::from_string("cap:in=media:;out=bar");
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(matches!(err, CapUrnError::InvalidOutSpec(_)));
}

// TEST648: An open pattern fits specific caps; fitting is not serving
//
// `cap:raw` as a pattern leaves both sides open, so it fits a cap that gives
// text and one that takes text. Whether `cap:raw`, as a CANDIDATE, serves a
// request that needs text out is a different question with a different
// answer: a `media:` output guarantees nothing.
#[test]
fn test648_wildcard_010_wildcard_accepts_specific() {
    let wildcard = CapUrn::from_string("cap:raw").unwrap();
    let specific_out = CapUrn::from_string("cap:out=media:text;raw").unwrap();
    let specific_in = CapUrn::from_string("cap:in=media:text;raw").unwrap();

    assert!(
        wildcard.accepts(&specific_out),
        "an open pattern fits a cap that gives text"
    );
    assert!(
        specific_out.conforms_to(&wildcard),
        "the same, asked from the cap's side"
    );
    assert!(
        !wildcard.is_dispatchable(&specific_out),
        "a media:-output candidate does not serve a request that needs text"
    );
    assert!(
        !specific_out.accepts(&wildcard),
        "a pattern asking for text out does not fit a cap whose declared output names no tag: it gives a thing with none"
    );
    assert!(
        wildcard.accepts(&specific_in),
        "a handler taking any input accepts a request that sends text"
    );
    assert!(
        specific_in.conforms_to(&wildcard),
        "the text-sending request conforms to the generic handler"
    );
}

// TEST649: Specificity - wildcard has 0, specific has tag count
#[test]
fn test649_wildcard_011_specificity_scoring() {
    let wildcard = CapUrn::from_string("cap:raw").unwrap();
    let specific = CapUrn::from_string("cap:out=media:text;raw").unwrap();

    assert_eq!(
        wildcard.specificity(),
        2,
        "Marker-only wildcard cap should have y-axis specificity only"
    );
    assert!(
        specific.specificity() > 0,
        "Specific cap should have non-zero specificity"
    );
}

// TEST650: cap:in=media:;out=media:;test preserves other tags
#[test]
fn test650_wildcard_012_preserve_other_tags() {
    let cap = CapUrn::from_string("cap:in=media:;out=media:;test").unwrap();
    assert_eq!(cap.in_spec(), "media:");
    assert_eq!(cap.out_spec(), "media:");
    assert!(cap.has_marker_tag("test"));
}

// TEST651: All bare/default top-to-top forms are rejected
#[test]
fn test651_wildcard_013_generic_forms_rejected() {
    let forms = [
        "cap:",
        "cap:in;out",
        "cap:in=*;out=*",
        "cap:in=media:;out=media:",
        "cap:in;out=media:",
        "cap:in=*;out=media:",
        "cap:in=media:;out",
        "cap:in=media:;out=*",
    ];
    for form in &forms {
        assert!(matches!(
            CapUrn::from_string(form),
            Err(CapUrnError::IllegalDeclaration(_))
        ));
    }
}

// TEST652: CAP_IDENTITY constant matches identity caps regardless of string form
#[test]
fn test652_wildcard_014_cap_identity_constant_works() {
    use crate::standard::caps::CAP_IDENTITY;
    let identity = CapUrn::from_string(CAP_IDENTITY).unwrap();
    assert_eq!(identity.to_string(), "cap:effect=none");
    assert_eq!(identity.kind().unwrap(), CapKind::Identity);

    // Identity accepts itself
    assert!(identity.accepts(&identity));

    // Identity parsed from different string forms is equivalent
    let long_form = CapUrn::from_string("cap:in=media:;out=media:;effect=none").unwrap();
    assert!(identity.accepts(&long_form));
    assert!(long_form.accepts(&identity));

    assert!(matches!(
        CapUrn::from_string("cap:"),
        Err(CapUrnError::IllegalDeclaration(_))
    ));
}

// TEST653: invalid effect=none declarations fail at construction
#[test]
fn test653_effect_none_illegal_declaration_rejected() {
    assert!(matches!(
        CapUrn::from_string("cap:in=\"media:document;ext=pdf\";out=\"media:enc=utf8\";effect=none"),
        Err(CapUrnError::IllegalDeclaration(_))
    ));
}

// TEST0125: effect=none preserves runtime media identity
#[test]
fn test0125_effect_none_preserves_runtime_media() {
    let decimate = CapUrn::from_string("cap:decimate-sequence;effect=none").unwrap();
    let png = MediaUrn::from_string("media:ext=png;image").unwrap();
    let pdf = MediaUrn::from_string("media:document;ext=pdf").unwrap();
    assert_eq!(
        decimate
            .apply_to_runtime_input_media(&png)
            .unwrap()
            .to_string(),
        png.to_string()
    );
    assert_eq!(
        decimate
            .apply_to_runtime_input_media(&pdf)
            .unwrap()
            .to_string(),
        pdf.to_string()
    );
}

// TEST0126: default effect=declared uses the declared output
#[test]
fn test0126_effect_declared_uses_declared_output() {
    let resize = CapUrn::from_string("cap:in=media:image;out=media:image;resize").unwrap();
    let png = MediaUrn::from_string("media:ext=png;image;width=4000").unwrap();
    assert_eq!(
        resize.apply_to_runtime_input_media(&png).unwrap().to_string(),
        "media:image"
    );
}

// TEST0127: invalid effect=none declarations fail hard
#[test]
fn test0127_invalid_effect_none_fails_hard() {
    assert!(matches!(
        CapUrn::from_string("cap:in=\"media:document;ext=pdf\";out=\"media:enc=utf8\";effect=none"),
        Err(CapUrnError::IllegalDeclaration(_))
    ));
}

// TEST0128: omitted effect means declared; unconstrained effect must be explicit
#[test]
fn test0128_effect_dispatch_requires_explicit_wildcard() {
    let none_candidate = CapUrn::from_string("cap:effect=none").unwrap();
    let declared_request = CapUrn::from_string("cap:raw").unwrap();
    let any_request = CapUrn::from_string("cap:?effect").unwrap();
    assert!(!none_candidate.is_dispatchable(&declared_request));
    assert!(none_candidate.is_dispatchable(&any_request));
}

// TEST8121: is_conformant_runtime_output — effect=declared holds an emission to
// the declared output read complete: what it does not mention, the cap does not
// give
#[test]
fn test8121_effect_conformance_declared_output_is_complete() {
    let cap = CapUrn::from_string("cap:extract;in=\"media:document;ext=pdf\";out=\"media:record\"").unwrap();
    let input = MediaUrn::from_string("media:document;ext=pdf").unwrap();

    // Emitting exactly the declared out is conformant.
    let declared = MediaUrn::from_string("media:record").unwrap();
    assert!(cap.is_conformant_runtime_output(&input, &declared).unwrap());

    // An emission that says more than the declared out — an encoding and a
    // format it never promised — is not what the cap gives: the declaration
    // says what the cap gives, not a lower bound of it.
    let says_more = MediaUrn::from_string("media:enc=utf8;fmt=json;record").unwrap();
    assert!(!cap
        .is_conformant_runtime_output(&input, &says_more)
        .unwrap());

    // Emitting something more GENERIC than the declared out is a contract
    // violation: downstream plan refinement relied on `record`.
    let more_generic = MediaUrn::from_string("media:").unwrap();
    assert!(!cap
        .is_conformant_runtime_output(&input, &more_generic)
        .unwrap());

    // Emitting an unrelated type is a violation.
    let unrelated = MediaUrn::from_string("media:ext=png;image").unwrap();
    assert!(!cap.is_conformant_runtime_output(&input, &unrelated).unwrap());
}

// TEST8122: is_conformant_runtime_output — effect=none requires the emission
// to be tag-equivalent to the runtime input; MORE specific is still a lie
#[test]
fn test8122_effect_conformance_none_requires_equivalence() {
    let cap = CapUrn::from_string("cap:decimate-sequence;effect=none").unwrap();
    let input = MediaUrn::from_string("media:ext=png;image").unwrap();

    // Exactly the runtime input type: conformant.
    assert!(cap.is_conformant_runtime_output(&input, &input).unwrap());

    // A MORE specific emission is nonconformant: effect=none promises the
    // output type IS the input type, fully determined — not merely bounded.
    let more_specific = MediaUrn::from_string("media:ext=png;image;width=64").unwrap();
    assert!(!cap
        .is_conformant_runtime_output(&input, &more_specific)
        .unwrap());

    // A more generic emission is nonconformant.
    let more_generic = MediaUrn::from_string("media:image").unwrap();
    assert!(!cap
        .is_conformant_runtime_output(&input, &more_generic)
        .unwrap());

    // A runtime input that does not conform to the declared in= is an
    // upstream contract break, surfaced as an error — not as `false`.
    let strict = CapUrn::from_string("cap:effect=none;in=\"media:image\";out=\"media:image\"")
        .unwrap();
    let non_image = MediaUrn::from_string("media:document;ext=pdf").unwrap();
    assert!(strict
        .is_conformant_runtime_output(&non_image, &non_image)
        .is_err());
}

// TEST8123: is_conformant_runtime_output — effect=patch requires exactly the
// delta-patched input type
#[test]
fn test8123_effect_conformance_patch_requires_patched_input() {
    let cap = CapUrn::from_string(
        "cap:convert;effect=patch;in=\"media:ext=jpeg;image\";out=\"media:ext=png;image\"",
    )
    .unwrap();
    let input = MediaUrn::from_string("media:ext=jpeg;image;width=64").unwrap();

    // The patched input (ext replaced, other tags preserved) is conformant.
    let patched = MediaUrn::from_string("media:ext=png;image;width=64").unwrap();
    assert!(cap.is_conformant_runtime_output(&input, &patched).unwrap());

    // Emitting the bare declared out= drops the preserved width tag — the
    // patch effect promised it survives, so this is a violation.
    let bare_declared = MediaUrn::from_string("media:ext=png;image").unwrap();
    assert!(!cap
        .is_conformant_runtime_output(&input, &bare_declared)
        .unwrap());

    // Emitting the unpatched input type (ext still jpeg) is a violation.
    assert!(!cap.is_conformant_runtime_output(&input, &input).unwrap());
}

// TEST7213: a declared output says what the cap gives, read complete: a cap
// declaring out=media: gives a thing with no tags, so it serves no call that
// needs some ext and could not; an effect=none cap gives what it is sent, so it
// could
#[test]
fn test7213_declared_output_is_read_complete_in_dispatch() {
    let declared = CapUrn::from_string("cap:op=a").unwrap();
    let call = CapUrn::from_string(r#"cap:op=a;out="media:ext""#).unwrap();
    assert!(!declared.is_dispatchable(&call));
    assert!(!declared.may_dispatch(&call));

    let passes_through = CapUrn::from_string("cap:effect=none;op=a").unwrap();
    let any_effect = CapUrn::from_string(r#"cap:?effect;op=a;out="media:ext""#).unwrap();
    assert!(!passes_through.is_dispatchable(&any_effect), "it is sent anything");
    assert!(passes_through.may_dispatch(&any_effect), "what it is sent may have an ext");
}

// TEST7214: what a cap gives is what its effect makes of what the call sends:
// the identity gives what it is sent, a patch converter keeps the shape it is
// sent, and an identity on pdfs cannot give a png
#[test]
fn test7214_dispatch_compares_what_the_cap_gives_for_what_is_sent() {
    let identity = CapUrn::from_string("cap:effect=none;op=a").unwrap();
    let ext_call = CapUrn::from_string(r#"cap:effect=none;in="media:ext";op=a;out="media:ext""#).unwrap();
    assert!(identity.is_dispatchable(&ext_call));

    let json_to_yaml = CapUrn::from_string(
        r#"cap:effect=patch;in="media:enc=utf8;fmt=json";op=a;out="media:enc=utf8;fmt=yaml""#,
    )
    .unwrap();
    let list_call = CapUrn::from_string(
        r#"cap:effect=patch;in="media:enc=utf8;fmt=json;list";op=a;out="media:enc=utf8;fmt=yaml;list""#,
    )
    .unwrap();
    assert!(json_to_yaml.is_dispatchable(&list_call), "a list converted is a list");

    let pdf_identity = CapUrn::from_string(r#"cap:effect=none;in="media:ext=pdf";op=a"#).unwrap();
    let png_call = CapUrn::from_string(r#"cap:?effect;in="media:ext";op=a;out="media:ext=png""#).unwrap();
    assert!(!pdf_identity.may_dispatch(&png_call), "what it gives is a pdf");
}

// TEST7215: a pattern over caps fits a cap when everything the cap gives is of
// the type the pattern's output names; a pattern that names no output asks
// nothing of it
//
// It is kept so this path is not taken again: the old rule asked a cap's output
// to cover the pattern's, and skipped a pattern's `media:` output. It accepted a
// cap that gives nothing named for a pattern asking for pdfs, refused one that
// gives pdf documents, and was not transitive (../formal, fits_asks_what_the_cap_gives).
#[test]
fn test7215_a_pattern_fits_what_a_cap_gives() {
    let gives_pdf = CapUrn::from_string(r#"cap:op=a;out="media:ext=pdf""#).unwrap();
    let gives_pdf_document = CapUrn::from_string(r#"cap:op=a;out="media:document;ext=pdf""#).unwrap();
    let gives_anything = CapUrn::from_string("cap:op=a").unwrap();

    let wants_pdf = CapUrn::from_string(r#"cap:op=a;out="media:ext=pdf""#).unwrap();
    assert!(wants_pdf.accepts(&gives_pdf));
    assert!(wants_pdf.accepts(&gives_pdf_document));
    assert!(!wants_pdf.accepts(&gives_anything), "a thing with no tags is no pdf");

    let any = CapUrn::from_string("cap:op=a").unwrap();
    for cap in [&gives_pdf, &gives_pdf_document, &gives_anything] {
        assert!(any.accepts(cap), "{cap}");
    }
}

#[cfg(test)]
mod tier_tests {
    use super::tests::exact;
    use super::*;
    use crate::urn::media_urn::MEDIA_VOID;

    // TEST559: without_tag removes tag, rejects structural keys, case-insensitive for keys
    #[test]
    fn test559_without_tag() {
        let cap = CapUrn::from_string(r#"cap:ext=pdf;in=media:void;out=media:void;test"#).unwrap();
        let removed = cap.clone().without_tag("ext");
        assert_eq!(removed.get_tag("ext"), None);
        assert!(removed.has_marker_tag("test"));

        // Case-insensitive removal
        let removed2 = cap.clone().without_tag("EXT");
        assert_eq!(removed2.get_tag("ext"), None);

        // Removing structural coordinates fails hard
        let remove_in = std::panic::catch_unwind(|| cap.clone().without_tag("in"));
        assert!(remove_in.is_err());
        let remove_out = std::panic::catch_unwind(|| cap.clone().without_tag("out"));
        assert!(remove_out.is_err());
        let remove_effect = std::panic::catch_unwind(|| cap.clone().without_tag("effect"));
        assert!(remove_effect.is_err());

        // Removing non-existent tag is no-op
        let same3 = cap.clone().without_tag("nonexistent");
        assert_eq!(same3, cap);
    }

    // TEST560: with_in_spec and with_out_spec change direction specs
    #[test]
    fn test560_with_in_out_spec() {
        let cap = CapUrn::from_string(r#"cap:in=media:void;out=media:void;test"#).unwrap();

        let changed_in = cap.clone().with_in_spec("media:".to_string());
        assert_eq!(changed_in.in_spec(), "media:");
        assert_eq!(changed_in.out_spec(), MEDIA_VOID);
        assert!(changed_in.has_marker_tag("test"));

        let changed_out = cap.clone().with_out_spec("media:string".to_string());
        assert_eq!(changed_out.in_spec(), MEDIA_VOID);
        assert_eq!(changed_out.out_spec(), "media:string");

        // Chain both
        let changed_both = cap
            .with_in_spec("media:document;ext=pdf".to_string())
            .with_out_spec("media:enc=utf8;ext=txt;text=prose".to_string());
        assert_eq!(changed_both.in_spec(), "media:document;ext=pdf");
        assert_eq!(changed_both.out_spec(), "media:enc=utf8;ext=txt;text=prose");

        let identity = CapUrn::from_string("cap:effect=none").unwrap();
        let illegal =
            std::panic::catch_unwind(|| identity.with_out_spec("media:document;ext=pdf".to_string()));
        assert!(
            illegal.is_err(),
            "with_out_spec must revalidate admissibility"
        );
    }

    // TEST561: in_media_urn and out_media_urn parse direction specs into MediaUrn
    #[test]
    fn test561_in_out_media_urn() {
        let cap =
            CapUrn::from_string(r#"cap:extract;in="media:document;ext=pdf";out="media:enc=utf8;ext=txt;text=prose""#)
                .unwrap();

        let in_urn = cap
            .in_media_urn()
            .expect("in_spec should parse as MediaUrn");
        // pdf file input declares no text encoding (no enc= tag).
        assert!(in_urn.get_tag("enc").is_none());
        assert!(in_urn.has_tag("ext", "pdf"));

        let out_urn = cap
            .out_media_urn()
            .expect("out_spec should parse as MediaUrn");
        // digitized-text output is a UTF-8 text file (enc=utf8;ext=txt).
        assert!(out_urn.get_tag("enc").is_some());
        assert!(out_urn.has_tag("ext", "txt"));

        // Wildcard media: fails to parse (no tags, just prefix)
        let wildcard_cap = CapUrn::from_string("cap:raw").unwrap();
        // "media:" is valid but has no tags
        let wildcard_in = wildcard_cap.in_media_urn();
        assert!(
            wildcard_in.is_ok(),
            "bare media: should parse as valid MediaUrn"
        );
    }

    // TEST562: canonical_option returns None for None input, canonical string for Some
    #[test]
    fn test562_canonical_option() {
        // None input → Ok(None)
        let result = CapUrn::canonical_option(None).unwrap();
        assert_eq!(result, None);

        // Some valid input → Ok(Some(canonical))
        let input = r#"cap:in=media:void;out=media:void;test"#;
        let result = CapUrn::canonical_option(Some(input)).unwrap();
        assert!(result.is_some());
        let canonical = result.unwrap();
        // Parse both and verify they represent the same cap
        let original = CapUrn::from_string(input).unwrap();
        let reparsed = CapUrn::from_string(&canonical).unwrap();
        assert_eq!(original, reparsed);

        // Some invalid input → Err
        let result = CapUrn::canonical_option(Some("invalid"));
        assert!(result.is_err());
    }

    // TEST563: CapMatcher::find_all_matches returns every serving cap in ranking order, closest to the request first
    #[test]
    fn test563_find_all_matches() {
        let caps = vec![
            CapUrn::from_string(r#"cap:ext=pdf;in=media:void;out=media:void;test"#).unwrap(),
            CapUrn::from_string(r#"cap:in=media:void;out=media:void;test"#).unwrap(),
            CapUrn::from_string(r#"cap:different;in=media:void;out=media:void"#).unwrap(),
        ];

        let request = CapUrn::from_string(r#"cap:in=media:void;out=media:void;test"#).unwrap();
        let matches = CapMatcher::find_all_matches(&caps, &request);

        // The two test caps serve the request; the different one does not.
        // The exact match ranks before the more specific refinement.
        assert_eq!(matches, vec![&caps[1], &caps[0]]);
    }

    // TEST477: CapMatcher keeps the first registered of candidates the ranking cannot tell apart
    #[test]
    fn test477_matcher_first_registered_of_equal_rank_wins() {
        let zeta = CapUrn::from_string(
            r#"cap:engine=zeta;in="media:document;ext=pdf";out="media:ext=png;image";thumbnail"#,
        )
        .unwrap();
        let alpha = CapUrn::from_string(
            r#"cap:engine=alpha;in="media:document;ext=pdf";out="media:ext=png;image";thumbnail"#,
        )
        .unwrap();
        let request = CapUrn::from_string(
            r#"cap:in="media:document;ext=pdf";out="media:ext=png;image";thumbnail"#,
        )
        .unwrap();
        // Both serve the request, and they rank alike.
        assert!(zeta.is_dispatchable(&request));
        assert!(alpha.is_dispatchable(&request));
        assert_eq!(zeta.specificity(), alpha.specificity());

        let caps = vec![zeta.clone(), alpha.clone()];
        assert_eq!(CapMatcher::find_best_match(&caps, &request), Some(&zeta));
        assert_eq!(CapMatcher::find_all_matches(&caps, &request), vec![&zeta, &alpha]);

        let caps = vec![alpha.clone(), zeta.clone()];
        assert_eq!(CapMatcher::find_best_match(&caps, &request), Some(&alpha));
        assert_eq!(CapMatcher::find_all_matches(&caps, &request), vec![&alpha, &zeta]);
    }

    // TEST484: CapMatcher chooses among the caps that serve the request, never among those the request accepts as a pattern
    #[test]
    fn test484_matcher_ranks_serving_caps_not_accepted_ones() {
        let request = CapUrn::from_string(
            r#"cap:extract;in="media:document;ext=pdf";out=media:record"#,
        )
        .unwrap();
        // Takes any document, so it takes the pdf the request sends.
        let broader = CapUrn::from_string(r#"cap:extract;in=media:document;out=media:record"#)
            .unwrap();
        // Takes only a version-2 pdf, so not every pdf the request may send.
        let narrower = CapUrn::from_string(
            r#"cap:extract;in="media:document;ext=pdf;v=2";out=media:record"#,
        )
        .unwrap();

        assert!(broader.is_dispatchable(&request));
        assert!(!narrower.is_dispatchable(&request));
        // Read as a pattern, the request fits the narrower cap and not the
        // broader one, and the narrower one is the more specific.
        assert!(request.accepts(&narrower));
        assert!(!request.accepts(&broader));
        assert!(narrower.specificity() > broader.specificity());

        let caps = vec![broader.clone(), narrower.clone()];
        assert_eq!(CapMatcher::find_best_match(&caps, &request), Some(&broader));
        assert_eq!(CapMatcher::find_all_matches(&caps, &request), vec![&broader]);

        // Nothing serves when only the narrower cap is registered.
        let caps = vec![narrower.clone()];
        assert_eq!(CapMatcher::find_best_match(&caps, &request), None);
        assert!(CapMatcher::find_all_matches(&caps, &request).is_empty());
    }

    // TEST564: CapMatcher::are_compatible detects bidirectional overlap
    #[test]
    fn test564_are_compatible() {
        let caps1 = vec![CapUrn::from_string(r#"cap:in=media:void;out=media:void;test"#).unwrap()];
        let caps2 =
            vec![CapUrn::from_string(r#"cap:ext=pdf;in=media:void;out=media:void;test"#).unwrap()];
        let caps3 =
            vec![CapUrn::from_string(r#"cap:different;in=media:void;out=media:void"#).unwrap()];

        // caps1 (test) accepts caps2 (test;ext=pdf) → compatible
        assert!(CapMatcher::are_compatible(&caps1, &caps2));

        // caps1 (test) vs caps3 (different) → not compatible
        assert!(!CapMatcher::are_compatible(&caps1, &caps3));

        // Empty sets are not compatible
        assert!(!CapMatcher::are_compatible(&[], &caps1));
        assert!(!CapMatcher::are_compatible(&caps1, &[]));
    }

    // TEST565: tags_to_string returns only tags portion without prefix
    #[test]
    fn test565_tags_to_string() {
        let cap = CapUrn::from_string(r#"cap:in=media:void;out=media:void;test"#).unwrap();
        let tags_str = cap.tags_to_string();
        // Should NOT start with "cap:"
        assert!(!tags_str.starts_with("cap:"));
        // Should contain in, out, op tags
        assert!(tags_str.contains("test"));
    }

    // TEST566: with_tag rejects structural keys
    #[test]
    fn test566_with_tag_rejects_structural_keys() {
        let cap = CapUrn::from_string(r#"cap:in=media:void;out=media:void;test"#).unwrap();
        let same = cap
            .clone()
            .with_tag("in", exact("media:"))
            .unwrap_err();
        assert!(matches!(same, CapUrnError::InvalidTagFormat(_)));

        let same2 = cap
            .clone()
            .with_tag("out", exact("media:"))
            .unwrap_err();
        assert!(matches!(same2, CapUrnError::InvalidTagFormat(_)));

        let same3 = cap
            .with_tag("effect", exact("none"))
            .unwrap_err();
        assert!(matches!(same3, CapUrnError::InvalidTagFormat(_)));
    }

    // TEST567: conforms_to_str and accepts_str work with string arguments
    #[test]
    fn test567_str_variants() {
        let cap = CapUrn::from_string(r#"cap:in=media:void;out=media:void;test"#).unwrap();

        // accepts_str
        assert!(cap
            .accepts_str(r#"cap:ext=pdf;in=media:void;out=media:void;test"#)
            .unwrap());
        assert!(!cap
            .accepts_str(r#"cap:different;in=media:void;out=media:void"#)
            .unwrap());

        // conforms_to_str
        assert!(cap
            .conforms_to_str(r#"cap:in=media:void;out=media:void;test"#)
            .unwrap());

        // Invalid URN string → error
        assert!(cap.accepts_str("invalid").is_err());
        assert!(cap.conforms_to_str("invalid").is_err());
    }

    // TEST568: is_dispatchable with different tag order in output spec
    #[test]
    fn test568_dispatch_output_tag_order() {
        // Candidate has: enc=utf8;record
        let candidate = CapUrn::from_string(
            r#"cap:in="media:enc=utf8;model-spec";download-model;out="media:enc=utf8;download-result;record""#
        ).unwrap();
        // Request has: record;enc=utf8 (same tags, different order)
        let request = CapUrn::from_string(
            r#"cap:in="media:enc=utf8;model-spec";download-model;out="media:enc=utf8;download-result;record""#
        ).unwrap();

        // After parsing, both should be normalized to same canonical form
        assert_eq!(
            candidate.out_spec(),
            request.out_spec(),
            "Output specs should be normalized to same canonical form"
        );

        // And dispatch should work
        assert!(
            candidate.is_dispatchable(&request),
            "Candidate should dispatch request with same tags in different order"
        );
    }

    // TEST823: is_dispatchable — exact match candidate dispatches request
    #[test]
    fn test823_dispatch_exact_match() {
        let candidate =
            CapUrn::from_string(r#"cap:extract;in="media:document;ext=pdf";out="media:enc=utf8;record""#)
                .unwrap();
        let request =
            CapUrn::from_string(r#"cap:extract;in="media:document;ext=pdf";out="media:enc=utf8;record""#)
                .unwrap();
        assert!(candidate.is_dispatchable(&request));
    }

    // TEST824: is_dispatchable — candidate with broader input handles specific request (contravariance)
    #[test]
    fn test824_dispatch_contravariant_input() {
        let candidate =
            CapUrn::from_string(r#"cap:analyze;in=media:;out="media:enc=utf8;record""#).unwrap();
        let request =
            CapUrn::from_string(r#"cap:analyze;in="media:document;ext=pdf";out="media:enc=utf8;record""#)
                .unwrap();
        assert!(candidate.is_dispatchable(&request));
    }

    // TEST825: a call always says what it sends: one that sends `media:` sends
    // anything, and only a candidate that takes anything serves it
    //
    // A call that did not say what it sent was routed to a candidate that might
    // not take it (../formal, serves_needs_what_is_sent). An unknown input is a
    // search's ("what gives this?", `CapQuery::producing`), never a call's. The
    // test is kept so this path is not taken again.
    #[test]
    fn test825_dispatch_request_unconstrained_input() {
        let pdf_only =
            CapUrn::from_string(r#"cap:analyze;in="media:document;ext=pdf";out="media:enc=utf8;record""#)
                .unwrap();
        let accepts_anything =
            CapUrn::from_string(r#"cap:analyze;in=media:;out="media:enc=utf8;record""#).unwrap();
        let request =
            CapUrn::from_string(r#"cap:analyze;in=media:;out="media:enc=utf8;record""#).unwrap();
        assert!(
            !pdf_only.is_dispatchable(&request),
            "the call sends anything: a PDF-only candidate does not take it"
        );
        assert!(accepts_anything.is_dispatchable(&request));
        // A request that DOES say what it sends is held to it.
        let png_request =
            CapUrn::from_string(r#"cap:analyze;in="media:ext=png";out="media:enc=utf8;record""#)
                .unwrap();
        assert!(!pdf_only.is_dispatchable(&png_request));
        assert!(accepts_anything.is_dispatchable(&png_request));
        assert!(!pdf_only.is_equivalent(&request), "serving a request is not being it");
    }

    // TEST826: is_dispatchable — candidate output must satisfy request output (covariance)
    #[test]
    fn test826_dispatch_covariant_output() {
        let candidate =
            CapUrn::from_string(r#"cap:extract;in="media:document;ext=pdf";out="media:enc=utf8;record""#)
                .unwrap();
        let request =
            CapUrn::from_string(r#"cap:extract;in="media:document;ext=pdf";out="media:enc=utf8""#).unwrap();
        assert!(
            candidate.is_dispatchable(&request),
            "Candidate output enc=utf8;record conforms to request output enc=utf8"
        );
    }

    // TEST827: is_dispatchable — candidate with generic output cannot satisfy specific request
    #[test]
    fn test827_dispatch_generic_output_fails() {
        let candidate =
            CapUrn::from_string(r#"cap:extract;in="media:document;ext=pdf";out=media:"#).unwrap();
        let request =
            CapUrn::from_string(r#"cap:extract;in="media:document;ext=pdf";out="media:enc=utf8;record""#)
                .unwrap();
        assert!(
            !candidate.is_dispatchable(&request),
            "Candidate out=media: cannot guarantee specific output"
        );
    }

    // TEST828: is_dispatchable — wildcard * tag in request, candidate missing tag → reject
    #[test]
    fn test828_dispatch_wildcard_requires_tag_presence() {
        let candidate = CapUrn::from_string(
            r#"cap:in=media:model-spec;out="media:enc=utf8;record";run-inference"#,
        )
        .unwrap();
        let request = CapUrn::from_string(
            r#"cap:candle;in=media:model-spec;out="media:enc=utf8;record";run-inference"#,
        )
        .unwrap();
        assert!(
            !candidate.is_dispatchable(&request),
            "Wildcard * means tag must be present — candidate has no candle tag"
        );
    }

    // TEST829: is_dispatchable — wildcard * tag in request, candidate has tag → accept
    #[test]
    fn test829_dispatch_wildcard_with_tag_present() {
        let candidate = CapUrn::from_string(
            r#"cap:candle=metal;in=media:model-spec;out="media:enc=utf8;record";run-inference"#,
        )
        .unwrap();
        let request = CapUrn::from_string(
            r#"cap:candle;in=media:model-spec;out="media:enc=utf8;record";run-inference"#,
        )
        .unwrap();
        assert!(
            candidate.is_dispatchable(&request),
            "Candidate has candle=metal, request has candle=* — tag present, any value OK"
        );
    }

    // TEST830: is_dispatchable — candidate extra tags are refinement, always OK
    #[test]
    fn test830_dispatch_candidate_extra_tags() {
        let candidate = CapUrn::from_string(
            r#"cap:candle=metal;in=media:model-spec;out="media:enc=utf8;record";run-inference"#,
        )
        .unwrap();
        let request = CapUrn::from_string(
            r#"cap:in=media:model-spec;out="media:enc=utf8;record";run-inference"#,
        )
        .unwrap();
        assert!(
            candidate.is_dispatchable(&request),
            "Candidate extra tag candle=metal is refinement — always OK"
        );
    }

    // TEST831: is_dispatchable — cross-backend mismatch prevented
    #[test]
    fn test831_dispatch_cross_backend_mismatch() {
        let gguf_candidate = CapUrn::from_string(
            r#"cap:gguf=q4_k_m;in=media:model-spec;out="media:enc=utf8;record";run-inference"#,
        )
        .unwrap();
        let candle_request = CapUrn::from_string(
            r#"cap:candle;in=media:model-spec;out="media:enc=utf8;record";run-inference"#,
        )
        .unwrap();
        assert!(
            !gguf_candidate.is_dispatchable(&candle_request),
            "GGUF candidate has no candle tag — cross-backend mismatch"
        );
    }

    // TEST832: is_dispatchable is NOT symmetric
    #[test]
    fn test832_dispatch_asymmetric() {
        let broad =
            CapUrn::from_string(r#"cap:in=media:;out="media:enc=utf8;record";process"#).unwrap();
        let narrow =
            CapUrn::from_string(r#"cap:in="media:document;ext=pdf";out="media:enc=utf8";process"#).unwrap();
        // broad candidate CAN dispatch narrow request:
        //   input:  candidate in=media: accepts anything → OK
        //   output: candidate out=media:enc=utf8;record conforms to request out=media:enc=utf8 → OK
        assert!(broad.is_dispatchable(&narrow));
        // narrow candidate CANNOT dispatch broad request:
        //   input:  the call sends anything (in=media:), and the candidate
        //           takes only a pdf → FAIL
        //   output: candidate out=media:enc=utf8, request out=media:enc=utf8;record
        //           enc=utf8 does NOT conform to enc=utf8;record → FAIL
        assert!(!narrow.is_dispatchable(&broad));
    }

    // TEST833: is_comparable — both directions checked
    #[test]
    fn test833_comparable_symmetric() {
        let a =
            CapUrn::from_string(r#"cap:extract;in="media:document;ext=pdf";out="media:enc=utf8""#).unwrap();
        let b =
            CapUrn::from_string(r#"cap:extract;in="media:document;ext=pdf";out="media:enc=utf8;record""#)
                .unwrap();
        assert!(a.is_comparable(&b));
        assert!(b.is_comparable(&a));
    }

    // TEST834: is_comparable — unrelated caps are NOT comparable
    #[test]
    fn test834_comparable_unrelated() {
        let a =
            CapUrn::from_string(r#"cap:extract;in="media:document;ext=pdf";out="media:enc=utf8""#).unwrap();
        let b =
            CapUrn::from_string(r#"cap:in=media:audio;out="media:enc=utf8;record";transcribe"#)
                .unwrap();
        assert!(!a.is_comparable(&b));
        assert!(!b.is_comparable(&a));
    }

    // TEST835: is_equivalent — identical caps
    #[test]
    fn test835_equivalent_identical() {
        let a =
            CapUrn::from_string(r#"cap:extract;in="media:document;ext=pdf";out="media:enc=utf8;record""#)
                .unwrap();
        let b =
            CapUrn::from_string(r#"cap:extract;in="media:document;ext=pdf";out="media:enc=utf8;record""#)
                .unwrap();
        assert!(a.is_equivalent(&b));
        assert!(b.is_equivalent(&a));
    }

    // TEST836: is_equivalent — non-equivalent comparable caps
    #[test]
    fn test836_equivalent_non_equivalent() {
        let a =
            CapUrn::from_string(r#"cap:extract;in="media:document;ext=pdf";out="media:enc=utf8""#).unwrap();
        let b =
            CapUrn::from_string(r#"cap:extract;in="media:document;ext=pdf";out="media:enc=utf8;record""#)
                .unwrap();
        assert!(a.is_comparable(&b));
        assert!(!a.is_equivalent(&b));
    }

    // TEST837: is_dispatchable — op tag mismatch rejects
    #[test]
    fn test837_dispatch_op_mismatch() {
        let candidate =
            CapUrn::from_string(r#"cap:extract;in="media:document;ext=pdf";out="media:enc=utf8;record""#)
                .unwrap();
        let request =
            CapUrn::from_string(r#"cap:in="media:document;ext=pdf";out="media:enc=utf8;record";summarize"#)
                .unwrap();
        assert!(!candidate.is_dispatchable(&request));
    }

    // TEST838: is_dispatchable — request with wildcard output accepts any candidate output
    #[test]
    fn test838_dispatch_request_wildcard_output() {
        let candidate =
            CapUrn::from_string(r#"cap:extract;in="media:document;ext=pdf";out="media:enc=utf8;record""#)
                .unwrap();
        let request = CapUrn::from_string(r#"cap:extract;in="media:document;ext=pdf";out=media:"#).unwrap();
        assert!(
            candidate.is_dispatchable(&request),
            "Request out=media: is unconstrained — any candidate output accepted"
        );
    }

    // -------------------------------------------------------------------
    // CapKind classifier tests (test1800–test1805).
    //
    // These tests are mirrored across every language port (Rust, Go,
    // Python, Swift/ObjC, JS) under the SAME numbers. Any divergence
    // is a wire-level inconsistency — the kind taxonomy is part of
    // the protocol's public surface, not a per-port detail.
    // -------------------------------------------------------------------

    // TEST1800: Identity classifier — and only explicit effect=none
    // qualifies.
    #[test]
    fn test1800_kind_identity_only_for_bare_cap() {
        let identity = CapUrn::from_string("cap:effect=none").unwrap();
        assert_eq!(identity.kind().unwrap(), CapKind::Identity);

        for spelling in &[
            "cap:in=media:;out=media:;effect=none",
            "cap:effect=none;in=*;out=*",
            "cap:effect=none;in=media:",
            "cap:effect=none;out=media:",
        ] {
            let cap = CapUrn::from_string(spelling).unwrap();
            assert_eq!(
                cap.kind().unwrap(),
                CapKind::Identity,
                "{spelling} should classify as Identity"
            );
        }

        assert!(matches!(
            CapUrn::from_string("cap:"),
            Err(CapUrnError::IllegalDeclaration(_))
        ));

        // Any non-directional tag demotes Identity to Transform.
        let with_op = CapUrn::from_string("cap:passthrough").unwrap();
        assert_eq!(
            with_op.kind().unwrap(),
            CapKind::Transform,
            "cap:passthrough specifies the operation axis — not Identity"
        );
    }

    // TEST1801: Source classifier — in=media:void, out non-void.
    // The y dimension may carry any tags; void on the input alone is
    // what matters.
    #[test]
    fn test1801_kind_source_when_input_is_void() {
        let warm =
            CapUrn::from_string(r#"cap:in=media:void;out="media:model-artifact";warm"#).unwrap();
        assert_eq!(warm.kind().unwrap(), CapKind::Source);

        // Output need not be a leaf type — even out=media: counts as
        // non-void, and that pairing with in=void is a Source. (The
        // protocol does not privilege out=media: here; the
        // classifier looks for `void` specifically.)
        let generator = CapUrn::from_string("cap:in=media:void;out=\"media:enc=utf8\"").unwrap();
        assert_eq!(generator.kind().unwrap(), CapKind::Source);
    }

    // TEST1802: Sink classifier — out=media:void, in non-void.
    #[test]
    fn test1802_kind_sink_when_output_is_void() {
        let discard = CapUrn::from_string("cap:discard;in=media:;out=media:void").unwrap();
        assert_eq!(discard.kind().unwrap(), CapKind::Sink);

        let log = CapUrn::from_string(r#"cap:in="media:enc=utf8;fmt=json";log;out=media:void"#).unwrap();
        assert_eq!(log.kind().unwrap(), CapKind::Sink);
    }

    // TEST1803: Effect classifier — both sides void. Reads as `() → ()`.
    #[test]
    fn test1803_kind_effect_when_both_sides_void() {
        let ping = CapUrn::from_string("cap:in=media:void;out=media:void;ping").unwrap();
        assert_eq!(ping.kind().unwrap(), CapKind::Effect);

        // Effect is decided by the directional axes alone — y may be
        // empty (no other tags), but a fully bare `cap:in=void;out=void`
        // is still an Effect. The y axis carries identity, not kind.
        let bare_effect = CapUrn::from_string("cap:in=media:void;out=media:void").unwrap();
        assert_eq!(bare_effect.kind().unwrap(), CapKind::Effect);
    }

    // TEST1804: Transform classifier — at least one side non-void,
    // and the cap is not the bare identity. The default kind for
    // ordinary data-processing caps.
    #[test]
    fn test1804_kind_transform_for_normal_data_processors() {
        let extract =
            CapUrn::from_string(r#"cap:extract;in="media:document;ext=pdf";out="media:enc=utf8;record""#)
                .unwrap();
        assert_eq!(extract.kind().unwrap(), CapKind::Transform);

        // Adding any tag to a fully generic shape is also a Transform —
        // op tag is just metadata, but its presence makes y non-empty
        // so the cap is no longer Identity.
        let labeled = CapUrn::from_string("cap:passthrough;in=media:;out=media:").unwrap();
        assert_eq!(labeled.kind().unwrap(), CapKind::Transform);
    }

    // TEST1805: Kind is invariant under canonicalization. The same
    // morphism written in many surface forms must classify the same
    // way once parsed. This pins the rule that kind is a property of
    // the cap as a structured object, not of any particular spelling.
    #[test]
    fn test1805_kind_invariant_under_canonical_spellings() {
        // Each tuple: (spelling_a, spelling_b, expected kind).
        // The two spellings parse to canonically-equal URNs.
        let cases: &[(&str, &str, CapKind)] = &[
            (
                "cap:effect=none",
                "cap:in=media:;out=media:;effect=none",
                CapKind::Identity,
            ),
            // Transform — quoted vs unquoted single-tag media URN.
            (
                "cap:extract;in=\"media:document;ext=pdf\";out=\"media:enc=utf8\"",
                r#"cap:extract;in="media:document;ext=pdf";out="media:enc=utf8""#,
                CapKind::Transform,
            ),
            // Source — segment order at parse time must not change kind.
            (
                "cap:in=media:void;out=\"media:enc=utf8\";warm",
                "cap:warm;out=\"media:enc=utf8\";in=media:void",
                CapKind::Source,
            ),
        ];

        for (a, b, expected) in cases {
            let kind_a = CapUrn::from_string(a).unwrap().kind().unwrap();
            let kind_b = CapUrn::from_string(b).unwrap().kind().unwrap();
            assert_eq!(
                kind_a, *expected,
                "{a} should classify as {expected:?}, got {kind_a:?}"
            );
            assert_eq!(
                kind_b, *expected,
                "{b} should classify as {expected:?}, got {kind_b:?}"
            );
            assert_eq!(
                kind_a, kind_b,
                "{a} and {b} parse to the same cap and must classify identically"
            );
        }
    }

    // -------------------------------------------------------------------
    // Truth-table specificity tests (test1820–test1824).
    //
    // Mirrored across every language port (Rust, Go, Python, Swift/ObjC,
    // JS) under the SAME numbers. Specificity must be the truth-table
    // sum across all three axes, with no axis-specific carve-out:
    //
    //   ? or missing      -> 0   (no constraint)
    //   x?=v              -> 1   (absent or not v)
    //   * (incl. marker)  -> 2   (must-have-any)
    //   x!=v              -> 3   (present and not v)
    //   exact x=v         -> 4   (must-have-this-value)
    //   !                 -> 5   (must-not-have)
    //
    // Each test exercises one row of the truth table on the y axis,
    // alone, so a regression in any single form fails its dedicated
    // test rather than being absorbed by a sibling. test1824 then
    // composes all forms at once on a single cap.
    // -------------------------------------------------------------------

    // TEST1820: A `?`-valued cap-tag scores 0. Same as missing.
    #[test]
    fn test1820_specificity_question_is_zero() {
        // `?effect` is the legal fully unconstrained request baseline.
        let bare = CapUrn::from_string("cap:?effect").unwrap();
        assert_eq!(bare.specificity(), 0);

        // Adding `?target` (canonical of `target=?`) does NOT change
        // the score: explicit no-constraint contributes 0, exactly
        // like a missing key.
        let with_q = CapUrn::from_string("cap:?target").unwrap();
        assert_eq!(
            with_q.specificity(),
            0,
            "?x must score 0 (explicit no-constraint, same as missing)"
        );
    }

    // TEST1821: A `!`-valued cap-tag scores 5 (top of negative chain).
    #[test]
    fn test1821_specificity_must_not_have_is_five() {
        let cap = CapUrn::from_string("cap:!constrained").unwrap();
        assert_eq!(
            cap.specificity(),
            5,
            "!constrained (must-not-have) must score 5"
        );
    }

    // TEST1822: A `*`-valued cap-tag (including bare markers) scores 2.
    #[test]
    fn test1822_specificity_must_have_any_is_two() {
        // Bare segment.
        let bare_marker = CapUrn::from_string("cap:extract").unwrap();
        assert_eq!(
            bare_marker.specificity(),
            2,
            "bare `extract` parses as extract=* (must-have-any) and scores 2"
        );

        // Explicit key=*.
        let explicit_star = CapUrn::from_string("cap:extract=*").unwrap();
        assert_eq!(
            explicit_star.specificity(),
            2,
            "explicit key=* must score 2 (same as bare marker)"
        );

        // The two forms must agree byte-for-byte on score.
        assert_eq!(
            bare_marker.specificity(),
            explicit_star.specificity(),
            "bare marker and explicit key=* are the same form and must score identically"
        );
    }

    // TEST1823: An exact-valued cap-tag scores 4.
    #[test]
    fn test1823_specificity_exact_value_is_four() {
        let cap = CapUrn::from_string("cap:target=metadata").unwrap();
        assert_eq!(
            cap.specificity(),
            4,
            "target=metadata (exact value) must score 4"
        );
    }

    // TEST1824: All six forms compose additively on a single cap.
    // This pins the truth-table sum across the y axis as a whole.
    #[test]
    fn test1824_specificity_combined_y_axis() {
        // y carries one of each form:
        //   ?target          -> 0  (no constraint)
        //   ver?=draft       -> 1  (absent OR not draft)
        //   extract          -> 2  (bare marker, must-have-any)
        //   stage!=alpha     -> 3  (present and not alpha)
        //   target2=metadata -> 4  (exact)
        //   !constrained     -> 5  (must-not-have)
        // Total y score: 0+1+2+3+4+5 = 15.
        // in=media:(0) + out=media:(0) + y(15) = 15.
        let cap = CapUrn::from_string(
            "cap:!constrained;?target;extract;stage!=alpha;target2=metadata;ver?=draft",
        )
        .unwrap();
        assert_eq!(
            cap.specificity(),
            15,
            "y combining all six forms (0+1+2+3+4+5) must sum to 15"
        );
    }

    // -----------------------------------------------------------------
    // Six-form canonicalization tests (test1830–test1835).
    //
    // Mirrored across every language port (Rust, Go, Python,
    // Swift/ObjC, JS) under the SAME numbers. Each test enumerates
    // the authored aliases for one canonical form and verifies that
    // ALL of them parse to the same canonical serialization.
    // -----------------------------------------------------------------

    // TEST1830: ?x ≡ x? ≡ x=? all canonicalize to ?x.
    #[test]
    fn test1830_canonicalize_no_constraint() {
        let canonical = "cap:?x";
        for input in ["cap:?x", "cap:x?", "cap:x=?"] {
            let cap = CapUrn::from_string(input).unwrap();
            assert_eq!(
                cap.to_string(),
                canonical,
                "input '{}' must canonicalize to '{}'",
                input,
                canonical
            );
        }
    }

    // TEST1831: ?x=v, x?=v and x=?v all canonicalize to x?=v; a quoted
    // x="?v" is the exact value ?v.
    #[test]
    fn test1831_canonicalize_absent_or_not_value() {
        let canonical = "cap:x?=foo";
        for input in ["cap:?x=foo", "cap:x?=foo", "cap:x=?foo"] {
            let cap = CapUrn::from_string(input).unwrap();
            assert_eq!(
                cap.to_string(),
                canonical,
                "input '{}' must canonicalize to '{}'",
                input,
                canonical
            );
        }

        // A quoted value is literal: the exact value `?foo`.
        let literal = CapUrn::from_string(r#"cap:x="?foo""#).unwrap();
        assert_eq!(literal.to_string(), r#"cap:x="?foo""#);
        assert_eq!(literal.get_tag("x"), Some(&exact("?foo")));
    }

    // TEST1832: x ≡ x=* both canonicalize to bare x.
    #[test]
    fn test1832_canonicalize_must_have_any() {
        let canonical = "cap:x";
        for input in ["cap:x", "cap:x=*"] {
            let cap = CapUrn::from_string(input).unwrap();
            assert_eq!(
                cap.to_string(),
                canonical,
                "input '{}' must canonicalize to '{}'",
                input,
                canonical
            );
        }
    }

    // TEST1833: !x=v, x!=v and x=!v all canonicalize to x!=v; a quoted
    // x="!v" is the exact value !v.
    #[test]
    fn test1833_canonicalize_present_not_value() {
        let canonical = "cap:x!=foo";
        for input in ["cap:!x=foo", "cap:x!=foo", "cap:x=!foo"] {
            let cap = CapUrn::from_string(input).unwrap();
            assert_eq!(
                cap.to_string(),
                canonical,
                "input '{}' must canonicalize to '{}'",
                input,
                canonical
            );
        }

        // A quoted value is literal: the exact value `!foo`.
        let literal = CapUrn::from_string(r#"cap:x="!foo""#).unwrap();
        assert_eq!(literal.to_string(), r#"cap:x="!foo""#);
        assert_eq!(literal.get_tag("x"), Some(&exact("!foo")));
    }

    // TEST1834: x=v stays as x=v (the lone exact-value form).
    #[test]
    fn test1834_canonicalize_exact_value() {
        let cap = CapUrn::from_string("cap:x=foo").unwrap();
        assert_eq!(cap.to_string(), "cap:x=foo");
    }

    // TEST1835: !x ≡ x! ≡ x=! all canonicalize to !x.
    #[test]
    fn test1835_canonicalize_must_not_have() {
        let canonical = "cap:!x";
        for input in ["cap:!x", "cap:x!", "cap:x=!"] {
            let cap = CapUrn::from_string(input).unwrap();
            assert_eq!(
                cap.to_string(),
                canonical,
                "input '{}' must canonicalize to '{}'",
                input,
                canonical
            );
        }
    }

    // TEST1842: Full 6×6 truth table — every cell must match the
    // matrix in 04-PREDICATES.md §2.5. Treats prefix `cap:` as the
    // host for a single-key URN (key `x`), pairing every instance form
    // with every pattern form.
    #[test]
    fn test1842_truth_table_full_cross_product() {
        // Forms keyed by the URN string used for the single-key URN.
        // "" represents "missing" (no entry for x).
        let forms = [
            "",     // missing
            "?x",   // no-constraint
            "x?=v", // absent-or-not-v
            "x",    // must-have-any
            "x!=v", // present-not-v
            "x=v",  // exact v
            "!x",   // must-not-have
        ];

        // Expected matrix: rows are instances, columns are patterns.
        // Read from 04-PREDICATES.md §2.5.
        // Rows below correspond to forms: missing, ?x, x?=v, x,
        // x!=v, x=v, !x — same order as `forms` above. Block-comment
        // labels are spaced so a leading `!` is not interpreted as
        // an inner doc comment.
        let expected: [[bool; 7]; 7] = [
            // Each form means the set of states it allows; the cap fits when,
            // key by key, its set lies inside the pattern's (tagged-urn formal,
            // `tagMatch_iff_allows`). The cap's own tags are complete, so a key
            // it does not mention it does not have: its "miss" row is the row
            // of `!x` (`Constraint.closed`), not of "anything".
            //          miss   ?x    x?=v   x      x!=v   x=v    !x
            /* miss */
            [true, true, true, false, false, false, true],
            /* ?x   */ [true, true, false, false, false, false, false],
            /* x?=v */ [true, true, true, false, false, false, false],
            /* x    */ [true, true, false, true, false, false, false],
            /* x!=v */ [true, true, true, true, true, false, false],
            /* x=v  */ [true, true, false, true, false, true, false],
            /* !x   */ [true, true, true, false, false, false, true],
        ];

        for (i, inst_form) in forms.iter().enumerate() {
            for (j, patt_form) in forms.iter().enumerate() {
                let inst_str = if inst_form.is_empty() {
                    "cap:base".to_string()
                } else {
                    format!("cap:base;{}", inst_form)
                };
                let patt_str = if patt_form.is_empty() {
                    "cap:base".to_string()
                } else {
                    format!("cap:base;{}", patt_form)
                };
                let inst = CapUrn::from_string(&inst_str).unwrap();
                let patt = CapUrn::from_string(&patt_str).unwrap();
                let actual = patt.accepts(&inst);
                assert_eq!(
                    actual, expected[i][j],
                    "truth-table cell (inst={}, patt={}) expected {} got {}",
                    inst_form, patt_form, expected[i][j], actual
                );
            }
        }
    }

    // TEST6734: Invalid combinations of qualifiers must be rejected
    // by the parser. These are hard parse errors, not silently
    // accepted shorthands.
    #[test]
    fn test6734_reject_invalid_combinations() {
        // Each input must fail to parse.
        let invalid = [
            "cap:?x?=v", // prefix and infix ? together
            "cap:!x!=v", // prefix and infix ! together
            "cap:?!x",   // mixing ? and ! prefixes
            "cap:!?x",   // mixing ! and ? prefixes
            "cap:?x=*",  // ? qualifier with * sigil value
            "cap:!x=*",  // ! qualifier with * sigil value
            "cap:?x=?",  // ? qualifier with ? sigil value
            "cap:?x=!",  // ? qualifier with ! sigil value
            "cap:!x=?",  // ! qualifier with ? sigil value
            "cap:!x=!",  // ! qualifier with ! sigil value
            "cap:?",     // bare ? with no key
            "cap:!",     // bare ! with no key
        ];
        for input in invalid {
            let result = CapUrn::from_string(input);
            assert!(
                result.is_err(),
                "input '{}' must be rejected by the parser",
                input
            );
        }
    }

    // TEST6735: Cap-URN axis weighting is lexicographic. A cap with
    // greater out-axis specificity always outranks one with greater
    // in-axis specificity, regardless of y-axis.
    #[test]
    fn test6735_axis_weighting_out_dominates() {
        // out=4 (enc=utf8;record), in=0 (media:), y=0
        let big_out = CapUrn::from_string("cap:in=media:;out=\"media:enc=utf8;record\"").unwrap();
        // out=2 (record), in=2 (pdf), y=15 (loaded y axis)
        let big_in_and_y = CapUrn::from_string(
            "cap:in=\"media:document;ext=pdf\";out=media:record;!constrained;?target;extract;stage!=alpha;target2=metadata;ver?=draft",
        )
        .unwrap();
        assert!(
            big_out.specificity() > big_in_and_y.specificity(),
            "out-axis difference must dominate combined in+y differences"
        );
    }

    // TEST1845: With equal out-axis, in-axis dominates over y-axis.
    #[test]
    fn test1845_axis_weighting_in_dominates_y() {
        // out=2 (record), in=2 (pdf), y=0
        let big_in = CapUrn::from_string("cap:in=\"media:document;ext=pdf\";out=media:record").unwrap();
        // out=2 (record), in=0 (media:), y=15 (loaded y axis)
        let big_y = CapUrn::from_string(
            "cap:in=media:;out=media:record;!constrained;?target;extract;stage!=alpha;target2=metadata;ver?=draft",
        )
        .unwrap();
        assert!(
            big_in.specificity() > big_y.specificity(),
            "in-axis difference must dominate y-axis"
        );
    }

    // TEST6736: Specificity composes uniformly across all three axes.
    // For a fully-loaded cap with one of each form per axis, the
    // total reads as out_score, in_score, y_score in distinct digit
    // slots.
    #[test]
    fn test6736_axis_weighting_decoded_layout() {
        // Construct a cap where every axis has a controlled score.
        //
        // out=media:a;b;c;d (4 markers, score 4*2 = 8)
        // in =media:a;b (2 markers, score 4)
        // y  = one marker (score 2)
        let cap =
            CapUrn::from_string("cap:in=\"media:a;b\";out=\"media:a;b;c;d\";extract").unwrap();
        // 10000*8 + 100*4 + 2 = 80402
        assert_eq!(cap.specificity(), 10_000 * 8 + 100 * 4 + 2);
    }

    // TEST6759: CapUrn::new and from_tags read direction tags as parsing does: * is media:, an empty spec is refused, and a cap-tag map naming a structural key is refused
    #[test]
    fn test6759_constructors_normalize_directions_like_parsing() {
        let op = |c: Constraint| -> BTreeMap<String, Constraint> {
            std::iter::once(("op".to_string(), c)).collect()
        };
        let made = CapUrn::new(
            "*".to_string(),
            "media:record".to_string(),
            "declared".to_string(),
            op(Constraint::present()),
        )
        .unwrap();
        assert_eq!(made, CapUrn::from_string("cap:op;out=media:record").unwrap());

        let mut tags = op(Constraint::present());
        tags.insert("in".to_string(), Constraint::present());
        tags.insert("out".to_string(), Constraint::present());
        assert_eq!(
            CapUrn::from_tags(tags).unwrap(),
            CapUrn::from_string("cap:in=*;op;out=*").unwrap()
        );

        assert!(matches!(
            CapUrn::new(
                String::new(),
                "media:record".to_string(),
                "declared".to_string(),
                op(Constraint::present())
            ),
            Err(CapUrnError::InvalidInSpec(_))
        ));

        let mut structural = op(Constraint::present());
        structural.insert("in".to_string(), exact("media:pdf"));
        assert!(matches!(
            CapUrn::new(
                "media:pdf".to_string(),
                "media:record".to_string(),
                "declared".to_string(),
                structural
            ),
            Err(CapUrnError::InvalidTagFormat(_))
        ));
    }

    // TEST6760: A quoted * in a direction tag and a quoted ? as the effect are literal values, which a cap refuses
    #[test]
    fn test6760_quoted_structural_sigils_are_literal() {
        assert!(matches!(
            CapUrn::from_string(r#"cap:in="*";op"#),
            Err(CapUrnError::InvalidInSpec(_))
        ));
        assert!(matches!(
            CapUrn::from_string(r#"cap:effect="?";op"#),
            Err(CapUrnError::InvalidEffect(_))
        ));
        // Unquoted, they are the marker and the unconstrained effect.
        assert_eq!(CapUrn::from_string("cap:in=*;op").unwrap().in_spec(), "media:");
        assert_eq!(
            CapUrn::from_string("cap:effect=?;op").unwrap().effect(),
            CapEffect::Any
        );
    }

    // TEST6761: A missing direction and a direction that is no media URN say what the validation rules say
    #[test]
    fn test6761_cu1_cu2_messages() {
        let missing_in = CapUrnBuilder::new().out_spec("media:").build().unwrap_err();
        assert_eq!(missing_in.to_string(), "Cap URN requires 'in' tag");
        let missing_out = CapUrnBuilder::new().in_spec("media:").build().unwrap_err();
        assert_eq!(missing_out.to_string(), "Cap URN requires 'out' tag");

        let not_media = CapUrn::from_string("cap:in=invalid;op").unwrap_err();
        assert_eq!(
            not_media.to_string(),
            "Invalid 'in' media URN: invalid. Must start with 'media:' or be '*'"
        );
        let not_parsing = CapUrn::from_string(r#"cap:in="media:void;x";op"#).unwrap_err();
        assert!(
            not_parsing
                .to_string()
                .starts_with("Invalid 'in' media URN: media:void;x: "),
            "{not_parsing}"
        );
        let out_not_media = CapUrn::from_string("cap:op;out=invalid").unwrap_err();
        assert_eq!(
            out_not_media.to_string(),
            "Invalid 'out' media URN: invalid. Must start with 'media:' or be '*'"
        );
    }

    // TEST6762: Every surface form the cap URN docs give canonicalizes to the canonical form they give, which reads back as itself
    #[test]
    fn test6762_documented_canonical_forms() {
        let pairs = [
            ("cap:test", "cap:test"),
            ("cap:in=media:;test;out=media:", "cap:test"),
            ("cap:in=*;test;out=*", "cap:test"),
            (
                "cap:in=media:pdf;extract;out=media:record",
                "cap:extract;in=media:pdf;out=media:record",
            ),
            ("cap:in=media:;out=media:;effect=none", "cap:effect=none"),
            ("cap:effect=none", "cap:effect=none"),
            (
                r#"cap:extract;in="media:document;ext=pdf";out=media:record"#,
                r#"cap:extract;in="media:document;ext=pdf";out=media:record"#,
            ),
            (
                r#"cap:in="media:enc=utf8";out="media:enc=utf8;fmt=json;record";prompt"#,
                r#"cap:in="media:enc=utf8";out="media:enc=utf8;fmt=json;record";prompt"#,
            ),
            ("cap:in=media:;out=media:;transform", "cap:transform"),
            (
                r#"cap:in="media:document;ext=pdf";extract;out="media:record""#,
                r#"cap:extract;in="media:document;ext=pdf";out=media:record"#,
            ),
            (
                r#"cap:in=media:;generate;out="media:enc=utf8""#,
                r#"cap:generate;out="media:enc=utf8""#,
            ),
        ];
        for (surface, canonical) in pairs {
            let cap = CapUrn::from_string(surface).unwrap_or_else(|e| panic!("{surface}: {e}"));
            assert_eq!(cap.to_string(), canonical, "{surface}");
            assert_eq!(CapUrn::from_string(canonical).unwrap(), cap, "{canonical} reads back");
        }

        assert!(matches!(
            CapUrn::from_string(r#"cap:effect=none;in="media:document;ext=pdf";out="media:enc=utf8""#),
            Err(CapUrnError::IllegalDeclaration(_))
        ));

        // The accessor example: the direction specs and the kind.
        let cap =
            CapUrn::from_string(r#"cap:extract;in="media:document;ext=pdf";out=media:record"#).unwrap();
        assert_eq!(cap.in_spec(), "media:document;ext=pdf");
        assert_eq!(cap.out_spec(), "media:record");
        assert!(cap.has_marker_tag("extract"));
        assert_eq!(cap.kind().unwrap(), CapKind::Transform);
    }

    // TEST6763: The ranking docs' worked examples hold: each candidate's specificity, that it serves the request, the order find_all_matches gives and the choice select makes
    #[test]
    fn test6763_documented_ranking_examples() {
        let p = |s: &str| CapUrn::from_string(s).unwrap_or_else(|e| panic!("{s}: {e}"));

        // Exact match preferred.
        let request = p("cap:extract;in=media:pdf;out=media:record");
        let a = p("cap:extract;in=media:pdf;out=media:record");
        let b = p("cap:extract;in=media:pdf;out=media:record;v=2");
        let c = p("cap:extract;out=media:record");
        assert_eq!(request.specificity(), 20202);
        assert_eq!((a.specificity(), b.specificity(), c.specificity()), (20202, 20206, 20002));
        let caps = vec![c.clone(), b.clone(), a.clone()];
        assert!(caps.iter().all(|cap| cap.is_dispatchable(&request)));
        assert_eq!(CapMatcher::find_all_matches(&caps, &request), vec![&a, &b, &c]);
        assert_eq!(CapUrn::select(&caps, &request), Some(2));

        // Refinement when no exact match.
        let request = p("cap:convert;in=media:image;out=media:image");
        let a = p(r#"cap:convert;in=media:image;out="media:ext=png;image""#);
        let b = p(r#"cap:convert;in=media:image;out="media:ext=jpeg;image""#);
        let c = p("cap:convert;in=media:image;out=media:image");
        assert_eq!(request.specificity(), 20202);
        assert_eq!((a.specificity(), b.specificity(), c.specificity()), (60202, 60202, 20202));
        let caps = vec![a.clone(), b.clone(), c.clone()];
        assert!(caps.iter().all(|cap| cap.is_dispatchable(&request)));
        // A cap that takes only PDFs does not serve a request that sends any image.
        assert!(!p("cap:convert;in=media:pdf;out=media:image").is_dispatchable(&request));
        assert_eq!(CapMatcher::find_all_matches(&caps, &request), vec![&c, &a, &b]);
        assert_eq!(CapUrn::select(&caps, &request), Some(2));
        // Without C, A and B tie, and the first in the list is chosen.
        assert_eq!(CapUrn::select(&[a.clone(), b.clone()], &request), Some(0));
        assert_eq!(CapUrn::select(&[b.clone(), a.clone()], &request), Some(0));

        // Fallback only.
        let request = p(r#"cap:extract;format=json;in="media:pdf;v=2.0";out=media:record"#);
        let a = p("cap:extract;format=json;in=media:pdf;out=media:record");
        let b = p("cap:extract;format=json;out=media:record");
        assert_eq!(request.specificity(), 20606);
        assert_eq!((a.specificity(), b.specificity()), (20206, 20006));
        let caps = vec![b.clone(), a.clone()];
        assert!(caps.iter().all(|cap| cap.is_dispatchable(&request)));
        assert_eq!(CapMatcher::find_all_matches(&caps, &request), vec![&a, &b]);
        assert_eq!(CapUrn::select(&caps, &request), Some(1));
    }

    // TEST7410: A concrete cap specializes an abstract cap when it serves the abstract cap read as a call on the input both take, with any effect: a pass-through that takes anything, a patch converter and a converter that takes anything specialize an image umbrella; a converter from JPEG does not specialize an umbrella over PNG
    #[test]
    fn test7410_specializes_on_the_input_both_take_with_any_effect() {
        let p = |s: &str| CapUrn::from_string(s).unwrap_or_else(|e| panic!("{s}: {e}"));
        let umbrella = p("cap:convert-image;in=media:image;out=media:image");
        for concrete in [
            "cap:convert-image;effect=none;in=media:;out=media:",
            r#"cap:convert-image;effect=patch;in=media:image;out="media:ext=png;image""#,
            "cap:convert-image;in=media:;out=media:image",
        ] {
            assert!(p(concrete).specializes(&umbrella), "{concrete} specializes {umbrella}");
        }
        let png_umbrella = p(r#"cap:convert-image;in="media:ext=png;image";out=media:image"#);
        let from_jpeg = p(r#"cap:convert-image;in="media:ext=jpeg;image";out=media:image"#);
        assert!(!from_jpeg.specializes(&png_umbrella), "they share no input");
        // The umbrella's own call, with the pass-through's input, asks for the
        // effect the umbrella writes, which the pass-through does not have.
        let pass_through = p("cap:convert-image;effect=none;in=media:;out=media:");
        assert!(!pass_through.is_dispatchable(&umbrella.clone().with_in_spec("media:".to_string())));
    }

}
