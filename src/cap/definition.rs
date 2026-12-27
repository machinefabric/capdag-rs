//! Formal cap definition
//!
//! This module defines the structure for formal cap definitions that include
//! the cap URN, versioning, and metadata. Caps are general-purpose
//! and do not assume any specific domain like files or documents.
//!
//! ## Cap Definition Format
//!
//! Caps use media URNs in `media_urn` fields. Every media URN is looked up
//! through the unified `FabricRegistry` — there is no inline media def
//! storage on a cap.
//!
//! Example:
//!
//! ```json
//! {
//!   "urn": "cap:in=\"media:string\";conversation;out=\"media:enc=utf8;fmt=json;my-output;record\"",
//!   "args": [
//!     { "media_urn": "media:string", "required": true, "sources": [{"cli_flag": "--input"}] }
//!   ],
//!   "output": { "media_urn": "media:enc=utf8;fmt=json;my-output;record", ... }
//! }
//! ```

use crate::urn::cap_urn::CapUrn;
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::HashMap;

/// Source specification for argument input
///
/// Each variant serializes to a distinct JSON object with a unique key:
/// - `{"stdin": "media:..."}`
/// - `{"position": 0}`
/// - `{"cli_flag": "--flag-name"}`
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged, deny_unknown_fields)]
pub enum ArgSource {
    /// Argument can be provided via stdin
    Stdin {
        /// Media URN for stdin input
        stdin: String,
    },
    /// Argument is positional
    Position {
        /// 0-based position in argument list
        position: usize,
    },
    /// Argument uses a CLI flag
    CliFlag {
        /// CLI flag (e.g., "--input" or "-i")
        cli_flag: String,
    },
}

impl ArgSource {
    pub fn get_type(&self) -> &'static str {
        match self {
            ArgSource::Stdin { .. } => "stdin",
            ArgSource::Position { .. } => "position",
            ArgSource::CliFlag { .. } => "cli_flag",
        }
    }

    pub fn stdin_media_urn(&self) -> Option<&str> {
        match self {
            ArgSource::Stdin { stdin } => Some(stdin),
            _ => None,
        }
    }

    pub fn position(&self) -> Option<usize> {
        match self {
            ArgSource::Position { position } => Some(*position),
            _ => None,
        }
    }

    pub fn cli_flag(&self) -> Option<&str> {
        match self {
            ArgSource::CliFlag { cli_flag } => Some(cli_flag),
            _ => None,
        }
    }
}

/// Cap argument definition - media_urn is the unique identifier
///
/// `deny_unknown_fields`: a definition carrying a key this type does not know
/// is a fabric NEWER than this capdag — a contract this build cannot honour.
/// Dropping the key would let a cartridge advertise a contract the fabric
/// never made (this is how a `streaming` argument once went out as bounded).
/// It is refused at the parse, with the key named.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct CapArg {
    /// Unique media URN for this argument: its identity. Bindings, stream
    /// delivery, run-time values and equivalence are all keyed by it.
    pub media_urn: String,

    /// The label a machine selects this argument by (`name = source`), unique
    /// within the cap (RULE17). A label and nothing more: it identifies
    /// nothing, and nothing about `media_urn` may be read from it or the
    /// reverse.
    pub name: String,

    /// The media type a value bound to this argument must conform to, when
    /// that is not `media_urn` itself. What lets two arguments take values of
    /// one type while keeping distinct identities (RULE1). Never beside a
    /// `stdin` source, which says the same for the main input (RULE18).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accepts: Option<String>,

    /// Whether this argument is required
    pub required: bool,

    /// Whether this argument carries a sequence of items (is_sequence=true)
    /// or a single item (is_sequence=false, the default).
    /// When true, the argument data is a sequence of values of the media type,
    /// not a single value. This is independent of the media type — e.g.,
    /// media:enc=utf8;question with is_sequence=true means "multiple questions".
    #[serde(default)]
    pub is_sequence: bool,

    /// Whether this argument is consumed WITHOUT a length promise — incrementally,
    /// item by item or chunk by chunk, as the stream arrives (streaming=true) — or
    /// only as a complete value (streaming=false, the default).
    ///
    /// This is the consumer's capability with respect to boundedness (12.4
    /// §Unbounded Streams, L16), orthogonal to `is_sequence` (cardinality): a
    /// scalar input can stream (a transcriber windowing an open-ended wav) and a
    /// sequence input can fold (a concat that needs every item). It is a
    /// definition-level property, not a URN property — it changes how the data
    /// path is delivered, not what the cap produces. The executor forwards an
    /// unbounded upstream live only into a streaming argument; into a
    /// non-streaming argument the hop is a split boundary and the consumer is
    /// fed the bounded whole once the upstream ends (15.2 §Streaming Contracts).
    /// RULE14: only the main input may stream — side arguments are values.
    #[serde(default)]
    pub streaming: bool,

    /// How this argument can be provided
    pub sources: Vec<ArgSource>,

    /// Human-readable description
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arg_description: Option<String>,

    /// Default value for optional arguments
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_value: Option<serde_json::Value>,

    /// Arbitrary metadata
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<serde_json::Value>,
}

impl CapArg {
    /// Declare this argument a streaming consumer (see `streaming`).
    pub fn streaming(mut self, streaming: bool) -> Self {
        self.streaming = streaming;
        self
    }

    /// The media URN the runtime demuxes this arg's input stream by: its `Stdin`
    /// source URN if it declares one, otherwise its declared slot media URN. A cap
    /// need not declare any `Stdin` source at all — a producer-fed arg may be
    /// delivered by its declared URN — so this never assumes a stdin source exists.
    pub fn stream_urn(&self) -> &str {
        self.sources
            .iter()
            .find_map(|s| match s {
                ArgSource::Stdin { stdin } => Some(stdin.as_str()),
                _ => None,
            })
            .unwrap_or(&self.media_urn)
    }

    /// The media type a value bound to this arg must conform to: its `Stdin`
    /// source URN when it declares one (the main input), else `accepts` when the
    /// definition gives one, else its own `media_urn`. This is what a wiring's
    /// source is matched against; [`Self::stream_urn`] is what the value is then
    /// delivered under, which for an arg with `accepts` is its own URN, so two
    /// args accepting one type stay distinct on the wire.
    pub fn accepted_urn(&self) -> &str {
        self.sources
            .iter()
            .find_map(|s| match s {
                ArgSource::Stdin { stdin } => Some(stdin.as_str()),
                _ => None,
            })
            .or(self.accepts.as_deref())
            .unwrap_or(&self.media_urn)
    }

    /// The label a machine selects this arg by.
    pub fn get_name(&self) -> &str {
        &self.name
    }

    /// Declare the type this arg accepts (see `accepts`).
    pub fn accepting(mut self, accepts: impl Into<String>) -> Self {
        self.accepts = Some(accepts.into());
        self
    }

    /// Whether this arg is the cap's MAIN input relative to `in_spec` (the cap URN's
    /// `in=` value): it declares a `Stdin` source whose URN is `in=`. The main input
    /// is always the value piped in on stdin (like a Unix command's stdin), so the
    /// main arg always declares a `Stdin` source carrying `in=`. Its DECLARED slot URN
    /// may differ from that stdin URN (e.g. a `file-path` slot whose piped content is a
    /// `pdf-stream`) — the stdin URN, not the slot URN, is `in=`. The main input may
    /// ALSO be delivered by position/cli-flag, but stdin is the defining route.
    /// Compared by tagged-URN equivalence, never as strings.
    pub fn is_main_input(&self, in_spec: &crate::urn::media_urn::MediaUrn) -> bool {
        use crate::urn::media_urn::MediaUrn;
        self.sources.iter().any(|s| match s {
            ArgSource::Stdin { stdin } => MediaUrn::from_string(stdin)
                .map(|u| u.is_equivalent(in_spec))
                .unwrap_or(false),
            _ => false,
        })
    }

    /// Create a new cap argument
    pub fn new(
        media_urn: impl Into<String>,
        name: impl Into<String>,
        required: bool,
        sources: Vec<ArgSource>,
    ) -> Self {
        Self {
            media_urn: media_urn.into(),
            name: name.into(),
            accepts: None,
            required,
            is_sequence: false,
            streaming: false,
            sources,
            arg_description: None,
            default_value: None,
            metadata: None,
        }
    }

    /// Create a new cap argument with description
    pub fn with_description(
        media_urn: impl Into<String>,
        name: impl Into<String>,
        required: bool,
        sources: Vec<ArgSource>,
        description: impl Into<String>,
    ) -> Self {
        Self {
            media_urn: media_urn.into(),
            name: name.into(),
            accepts: None,
            required,
            is_sequence: false,
            streaming: false,
            sources,
            arg_description: Some(description.into()),
            default_value: None,
            metadata: None,
        }
    }

    /// Create a fully specified argument
    pub fn with_full_definition(
        media_urn: impl Into<String>,
        name: impl Into<String>,
        accepts: Option<String>,
        required: bool,
        is_sequence: bool,
        streaming: bool,
        sources: Vec<ArgSource>,
        description: Option<String>,
        default: Option<serde_json::Value>,
        metadata: Option<serde_json::Value>,
    ) -> Self {
        Self {
            media_urn: media_urn.into(),
            name: name.into(),
            accepts,
            required,
            is_sequence,
            streaming,
            sources,
            arg_description: description,
            default_value: default,
            metadata,
        }
    }

    /// Get the media URN
    pub fn get_media_urn(&self) -> &str {
        &self.media_urn
    }

    /// Get metadata JSON
    pub fn get_metadata(&self) -> Option<&serde_json::Value> {
        self.metadata.as_ref()
    }

    /// Set metadata JSON
    pub fn set_metadata(&mut self, metadata: serde_json::Value) {
        self.metadata = Some(metadata);
    }

    /// Clear metadata JSON
    pub fn clear_metadata(&mut self) {
        self.metadata = None;
    }
}

/// Output definition
///
/// The `media_urn` field contains a media URN (e.g., "media:object") that
/// the unified `FabricRegistry` resolves on demand.
///
/// `deny_unknown_fields` for the same reason as `CapArg`: an unknown key is a
/// newer fabric, refused rather than silently narrowed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct CapOutput {
    /// Media URN of this output: its identity, unique within the cap (RULE20).
    /// The main output's is the cap URN's `out=` (RULE21).
    pub media_urn: String,

    /// The label a machine selects this output by (`name = node`), unique
    /// within the cap (RULE19). A label and nothing more.
    pub name: String,

    pub output_description: String,

    /// Whether this output may not fire: the cap ends without opening its
    /// stream, and whatever it would have fed sees it as absent. `false` (the
    /// default) is a contract: the output always has a stream.
    #[serde(default)]
    pub optional: bool,

    /// What a non-main output carries when that is not its own `media_urn`
    /// (RULE22). Absent on the main output, whose type the cap URN's effect
    /// decides.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub carries: Option<OutputCarries>,

    /// Whether this output produces a sequence of items (is_sequence=true)
    /// or a single item (is_sequence=false, the default).
    #[serde(default)]
    pub is_sequence: bool,

    /// Whether this output MAY be emitted without a length promise — an
    /// unbounded stream (`STREAM_START` `unbounded=true`, 12.4 §Unbounded
    /// Streams): an open-ended capture, a transcription of one, a generator.
    /// `false` (the default) is a contract: every stream this output emits is
    /// bounded, and the executor audits each `STREAM_START` against it at
    /// receipt (a violation is `internal`, named at the cap). Orthogonal to
    /// `is_sequence`; a definition-level property, not a URN property.
    #[serde(default)]
    pub streaming: bool,

    /// Arbitrary metadata as JSON object
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<serde_json::Value>,
}

/// What an output's stream carries, when not its own media URN.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OutputCarries {
    /// The main input's runtime type, unchanged: what a router's outputs carry.
    Input,
}

impl CapOutput {
    /// Create a new output definition with media URN
    ///
    /// # Arguments
    /// * `media_urn` - Media URN resolved through the FabricRegistry (e.g., "media:object")
    /// * `description` - Human-readable description of the output
    pub fn new(
        media_urn: impl Into<String>,
        name: impl Into<String>,
        description: impl Into<String>,
    ) -> Self {
        Self {
            media_urn: media_urn.into(),
            name: name.into(),
            output_description: description.into(),
            optional: false,
            carries: None,
            is_sequence: false,
            streaming: false,
            metadata: None,
        }
    }

    /// Create a fully specified output
    pub fn with_full_definition(
        media_urn: impl Into<String>,
        name: impl Into<String>,
        description: impl Into<String>,
        is_sequence: bool,
        streaming: bool,
        metadata: Option<serde_json::Value>,
    ) -> Self {
        Self {
            media_urn: media_urn.into(),
            name: name.into(),
            output_description: description.into(),
            optional: false,
            carries: None,
            is_sequence,
            streaming,
            metadata,
        }
    }

    /// Declare that this output may not fire (see `optional`).
    pub fn optional(mut self, optional: bool) -> Self {
        self.optional = optional;
        self
    }

    /// Declare that this output carries the main input's type unchanged.
    pub fn carrying_input(mut self) -> Self {
        self.carries = Some(OutputCarries::Input);
        self
    }

    /// The label a machine selects this output by.
    pub fn get_name(&self) -> &str {
        &self.name
    }

    /// Declare this output a possibly-unbounded emitter (see `streaming`).
    pub fn streaming(mut self, streaming: bool) -> Self {
        self.streaming = streaming;
        self
    }

    /// Get the media URN
    pub fn get_media_urn(&self) -> &str {
        &self.media_urn
    }

    /// Get metadata JSON
    pub fn get_metadata(&self) -> Option<&serde_json::Value> {
        self.metadata.as_ref()
    }

    /// Set metadata JSON
    pub fn set_metadata(&mut self, metadata: serde_json::Value) {
        self.metadata = Some(metadata);
    }

    /// Clear metadata JSON
    pub fn clear_metadata(&mut self) {
        self.metadata = None;
    }
}

/// Registration attribution - who registered this capability and when
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RegisteredBy {
    /// Username of the user who registered this capability
    pub username: String,

    /// ISO 8601 timestamp of when the capability was registered
    pub registered_at: String,
}

impl RegisteredBy {
    /// Create a new registration attribution
    pub fn new(username: impl Into<String>, registered_at: impl Into<String>) -> Self {
        Self {
            username: username.into(),
            registered_at: registered_at.into(),
        }
    }
}

/// Formal cap definition
///
/// A cap definition includes:
/// - URN with tags (including `op`, `in`, `out` which use media URNs)
/// - Arguments with media URN references (resolved through `FabricRegistry`)
/// - Output with media URN reference (resolved through `FabricRegistry`)
#[derive(Debug, Clone, PartialEq)]
pub struct Cap {
    /// Formal cap URN with hierarchical naming
    /// Tags can include `op`, `in`, `out` (which should be media URNs)
    pub urn: CapUrn,

    /// Per-definition version. 0 means v0 (the implicit pre-versioning
    /// state at the frozen flat R2 path). >= 1 means the cap is published
    /// at `caps/<sha256-of-urn>/<version>.json` and pinned by the manifest
    /// at that defver. Source TOMLs always declare >= 1.
    pub version: u32,

    /// Human-readable title of the capability (required)
    pub title: String,

    /// Optional short plain-text description
    pub cap_description: Option<String>,

    /// Optional long-form markdown documentation.
    ///
    /// Rendered in capability info panels, the cap navigator,
    /// capdag-dot-com, and anywhere else a rich-text explanation of
    /// the cap is useful. Authored in TOML sources as a triple-quoted
    /// literal string (`'''...'''`) so markdown punctuation and
    /// newlines pass through unchanged; the JSON generator escapes
    /// newlines per JSON rules on output.
    ///
    /// Only what is specific to this cap: what the dims it was built from
    /// mean is documented with each dim (see `dims`).
    pub documentation: Option<String>,

    /// The dims this cap was built from, and the value chosen from each, in
    /// the order its source references them. Each dim is published on its own
    /// (`FabricRegistry::get_dim`) with its documentation and each value's; a
    /// reader shows that beside `documentation`. Empty when the cap was built
    /// from no dim. Descriptive only: matching and dispatch never read it.
    pub dims: Vec<crate::DimRef>,

    /// Optional metadata as key-value pairs
    pub metadata: HashMap<String, String>,

    /// Globally-unique human-facing names that select this cap in both the
    /// capdag CLI (fabric-wide) and the direct cartridge CLI. Replaces the
    /// former non-unique `command` field. At least one; uniqueness across the
    /// whole catalogue (and against media aliases) is enforced at publish.
    pub aliases: Vec<String>,

    /// True when this cap is a generic-input dispatch umbrella: a valid alias
    /// target that is never backed by a cartridge and never a runnable graph
    /// edge. The capdag CLI narrows an abstract cap to a concrete
    /// specialization by the detected input media (`is_dispatchable`).
    pub is_abstract: bool,

    /// Cap arguments
    pub args: Vec<CapArg>,

    /// The outputs this cap produces: none when `out=` is `media:void`,
    /// otherwise exactly one main output (the one whose URN is `out=`) and any
    /// number of others.
    pub outputs: Vec<CapOutput>,

    /// Arbitrary metadata as JSON object
    pub metadata_json: Option<serde_json::Value>,

    /// Registration attribution - who registered this capability and when
    pub registered_by: Option<RegisteredBy>,

    /// Architectures (HuggingFace `config.json` `model_type` values) the
    /// cap can run. Drives cap-aware UI filtering: model pickers and
    /// search wizards forward this list to modelcartridge so users only
    /// see runnable models. Empty means the cap accepts any
    /// architecture (or has no model dependency).
    pub supported_model_types: Vec<String>,
}

/// Why a cap's model-spec argument cannot be told: the cap declares more than
/// one, an argument's media URN does not parse, or the default it declares is
/// not a string.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ModelSpecArgError {
    #[error("cap '{cap_urn}' declares two model-spec arguments, '{first}' and '{second}'")]
    TwoModelSpecArgs {
        cap_urn: String,
        first: String,
        second: String,
    },
    #[error("cap '{cap_urn}' argument '{arg}' has a media URN that does not parse: {error}")]
    UnparseableArg {
        cap_urn: String,
        arg: String,
        error: String,
    },
    #[error("cap '{cap_urn}' model-spec argument '{arg}' declares a default that is not a string")]
    DefaultNotAString { cap_urn: String, arg: String },
}

impl Serialize for Cap {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeStruct;
        let mut state = serializer.serialize_struct("Cap", 13)?;

        // Serialize urn as canonical string format
        state.serialize_field("urn", &self.urn.to_string())?;

        // Emit version only when non-zero; absent ⇒ 0 in the wire form
        // (matches the wire-schema's optional integer-with-default-0 rule).
        if self.version != 0 {
            state.serialize_field("version", &self.version)?;
        }

        state.serialize_field("title", &self.title)?;
        state.serialize_field("aliases", &self.aliases)?;

        // Emit `abstract` only when true; absent ⇒ false in the wire form.
        if self.is_abstract {
            state.serialize_field("abstract", &self.is_abstract)?;
        }

        if self.cap_description.is_some() {
            state.serialize_field("cap_description", &self.cap_description)?;
        }

        if self.documentation.is_some() {
            state.serialize_field("documentation", &self.documentation)?;
        }

        // Emit `dims` only when the cap was built from some; absent ⇒ none,
        // exactly as the registry publishes it.
        if !self.dims.is_empty() {
            state.serialize_field("dims", &self.dims)?;
        }

        if !self.metadata.is_empty() {
            state.serialize_field("metadata", &self.metadata)?;
        }

        if !self.args.is_empty() {
            state.serialize_field("args", &self.args)?;
        }

        if !self.outputs.is_empty() {
            state.serialize_field("outputs", &self.outputs)?;
        }

        if self.metadata_json.is_some() {
            state.serialize_field("metadata_json", &self.metadata_json)?;
        }

        if self.registered_by.is_some() {
            state.serialize_field("registered_by", &self.registered_by)?;
        }

        if !self.supported_model_types.is_empty() {
            state.serialize_field("supported_model_types", &self.supported_model_types)?;
        }

        state.end()
    }
}

impl<'de> Deserialize<'de> for Cap {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct CapWire {
            urn: serde_json::Value,
            #[serde(default)]
            version: u32,
            title: String,
            cap_description: Option<String>,
            documentation: Option<String>,
            #[serde(default)]
            dims: Vec<crate::DimRef>,
            #[serde(default)]
            metadata: HashMap<String, String>,
            aliases: Vec<String>,
            #[serde(rename = "abstract", default)]
            is_abstract: bool,
            #[serde(default)]
            args: Vec<CapArg>,
            #[serde(default)]
            outputs: Vec<CapOutput>,
            metadata_json: Option<serde_json::Value>,
            registered_by: Option<RegisteredBy>,
            #[serde(default)]
            supported_model_types: Vec<String>,
        }

        let wire = CapWire::deserialize(deserializer)?;

        // URN must be a string in canonical format
        let urn = match wire.urn {
            serde_json::Value::String(urn_str) => {
                CapUrn::from_string(&urn_str).map_err(serde::de::Error::custom)?
            },
            _ => return Err(serde::de::Error::custom("urn must be a string in canonical format (e.g., 'cap:in=\"media:...\";op=...;out=\"media:...\"')")),
        };

        // A cap must declare at least one alias — it is how the cap is
        // selected in both CLIs. An empty (or absent) list is a hard error,
        // never silently defaulted.
        if wire.aliases.is_empty() {
            return Err(serde::de::Error::custom(format!(
                "cap '{}' must declare at least one alias (the `aliases` field is required and non-empty)",
                urn
            )));
        }
        // RULE13: each alias is a name as written, never lowered, holding only
        // `a`-`z`, `0`-`9`, `.`, `_` and `-`.
        for alias in &wire.aliases {
            if crate::fabric::alias::check_alias_name(alias).is_err() {
                return Err(serde::de::Error::custom(format!(
                    "RULE13: Capability '{}' has alias '{}', which is not lowercase [a-z0-9._-]+",
                    urn, alias
                )));
            }
        }

        // A dim is named at most once: a definition cannot have been built
        // with two values of one dim.
        crate::check_dim_refs(&wire.dims).map_err(|e| {
            serde::de::Error::custom(format!("cap '{}' dims: {}", urn, e))
        })?;

        Ok(Cap {
            urn,
            version: wire.version,
            title: wire.title,
            cap_description: wire.cap_description,
            documentation: wire.documentation,
            dims: wire.dims,
            metadata: wire.metadata,
            aliases: wire.aliases,
            is_abstract: wire.is_abstract,
            args: wire.args,
            outputs: wire.outputs,
            metadata_json: wire.metadata_json,
            registered_by: wire.registered_by,
            supported_model_types: wire.supported_model_types,
        })
    }
}

impl Cap {
    /// The cap's model-spec argument: the one whose media URN conforms to
    /// `MEDIA_MODEL_SPEC`, or `None` when the cap takes no model spec. A cap
    /// that declares two is an error naming it.
    pub fn model_spec_arg(&self) -> Result<Option<&CapArg>, ModelSpecArgError> {
        let model_spec = crate::urn::media_urn::MediaUrn::from_string(crate::urn::media_urn::MEDIA_MODEL_SPEC)
            .expect("MEDIA_MODEL_SPEC is a valid media URN");
        let mut found: Option<&CapArg> = None;
        for arg in &self.args {
            let urn = crate::urn::media_urn::MediaUrn::from_string(&arg.media_urn).map_err(|e| {
                ModelSpecArgError::UnparseableArg {
                    cap_urn: self.urn.to_string(),
                    arg: arg.media_urn.clone(),
                    error: e.to_string(),
                }
            })?;
            if !urn.conforms_to(&model_spec) {
                continue;
            }
            if let Some(first) = found {
                return Err(ModelSpecArgError::TwoModelSpecArgs {
                    cap_urn: self.urn.to_string(),
                    first: first.media_urn.clone(),
                    second: arg.media_urn.clone(),
                });
            }
            found = Some(arg);
        }
        Ok(found)
    }

    /// The model a run of this cap uses when none is named: its model-spec
    /// argument's `default_value`, the value a run applies. `None` when the cap
    /// takes no model spec, or its model-spec argument declares no default.
    pub fn default_model_spec(&self) -> Result<Option<String>, ModelSpecArgError> {
        let Some(arg) = self.model_spec_arg()? else {
            return Ok(None);
        };
        match &arg.default_value {
            None => Ok(None),
            Some(serde_json::Value::String(spec)) => Ok(Some(spec.clone())),
            Some(_) => Err(ModelSpecArgError::DefaultNotAString {
                cap_urn: self.urn.to_string(),
                arg: arg.media_urn.clone(),
            }),
        }
    }

    /// Create a new cap
    pub fn new(urn: CapUrn, title: String, aliases: Vec<String>) -> Self {
        Self {
            urn,
            version: 0,
            title,
            cap_description: None,
            documentation: None,
            dims: Vec::new(),
            metadata: HashMap::new(),
            aliases,
            is_abstract: false,
            args: Vec::new(),
            outputs: Vec::new(),
            metadata_json: None,
            registered_by: None,
            supported_model_types: Vec::new(),
        }
    }

    /// Create a new cap with description
    pub fn with_description(
        urn: CapUrn,
        title: String,
        aliases: Vec<String>,
        description: String,
    ) -> Self {
        Self {
            urn,
            version: 0,
            title,
            cap_description: Some(description),
            documentation: None,
            dims: Vec::new(),
            metadata: HashMap::new(),
            aliases,
            is_abstract: false,
            args: Vec::new(),
            outputs: Vec::new(),
            metadata_json: None,
            registered_by: None,
            supported_model_types: Vec::new(),
        }
    }

    /// Create a new cap with metadata
    pub fn with_metadata(
        urn: CapUrn,
        title: String,
        aliases: Vec<String>,
        metadata: HashMap<String, String>,
    ) -> Self {
        Self {
            urn,
            version: 0,
            title,
            cap_description: None,
            documentation: None,
            dims: Vec::new(),
            metadata,
            aliases,
            is_abstract: false,
            args: Vec::new(),
            outputs: Vec::new(),
            metadata_json: None,
            registered_by: None,
            supported_model_types: Vec::new(),
        }
    }

    /// Create a new cap with description and metadata
    pub fn with_description_and_metadata(
        urn: CapUrn,
        title: String,
        aliases: Vec<String>,
        description: String,
        metadata: HashMap<String, String>,
    ) -> Self {
        Self {
            urn,
            version: 0,
            title,
            cap_description: Some(description),
            documentation: None,
            dims: Vec::new(),
            metadata,
            aliases,
            is_abstract: false,
            args: Vec::new(),
            outputs: Vec::new(),
            metadata_json: None,
            registered_by: None,
            supported_model_types: Vec::new(),
        }
    }

    /// Create a new cap with args
    pub fn with_args(urn: CapUrn, title: String, aliases: Vec<String>, args: Vec<CapArg>) -> Self {
        Self {
            urn,
            version: 0,
            title,
            cap_description: None,
            documentation: None,
            dims: Vec::new(),
            metadata: HashMap::new(),
            aliases,
            is_abstract: false,
            args,
            outputs: Vec::new(),
            metadata_json: None,
            registered_by: None,
            supported_model_types: Vec::new(),
        }
    }

    /// Create a fully specified cap
    pub fn with_full_definition(
        urn: CapUrn,
        title: String,
        description: Option<String>,
        metadata: HashMap<String, String>,
        aliases: Vec<String>,
        args: Vec<CapArg>,
        outputs: Vec<CapOutput>,
        metadata_json: Option<serde_json::Value>,
    ) -> Self {
        Self {
            urn,
            version: 0,
            title,
            cap_description: description,
            documentation: None,
            dims: Vec::new(),
            metadata,
            aliases,
            is_abstract: false,
            args,
            outputs,
            metadata_json,
            registered_by: None,
            supported_model_types: Vec::new(),
        }
    }

    /// Get the long-form markdown documentation, if any.
    pub fn get_documentation(&self) -> Option<&str> {
        self.documentation.as_deref()
    }

    /// Set the long-form markdown documentation.
    pub fn set_documentation(&mut self, documentation: impl Into<String>) {
        self.documentation = Some(documentation.into());
    }

    /// Clear the long-form markdown documentation.
    pub fn clear_documentation(&mut self) {
        self.documentation = None;
    }

    /// Get the stdin media URN from args (first stdin source found)
    pub fn get_stdin_media_urn(&self) -> Option<&str> {
        for arg in &self.args {
            for source in &arg.sources {
                if let ArgSource::Stdin { stdin } = source {
                    return Some(stdin);
                }
            }
        }
        None
    }

    /// Check if this cap accepts stdin
    pub fn accepts_stdin(&self) -> bool {
        self.get_stdin_media_urn().is_some()
    }

    /// Cardinality shape of this cap's primary data path:
    /// `(input_is_sequence, output_is_sequence)`.
    ///
    /// `input_is_sequence` is the `is_sequence` flag of the arg whose `Stdin`
    /// source matches the cap URN's `in=` spec — argument declaration order has
    /// no semantics. `output_is_sequence` is the output's `is_sequence` flag.
    ///
    /// This is THE single definition of cap cardinality. Path search
    /// (`planner::live_cap_fab::get_outgoing_edges`), editor realization
    /// (`realize_runtime_linear_machine_strand`), and notation resolution
    /// (`machine::resolve`) all read it here so they can never diverge — the
    /// distinction that decides whether a ForEach is synthesized.
    pub fn sequence_shape(&self) -> (bool, bool) {
        let in_spec = crate::urn::media_urn::MediaUrn::from_string(self.urn.in_spec())
            .expect("cap registry invariant: cap in= is a valid MediaUrn");
        let void_media =
            crate::urn::media_urn::MediaUrn::from_string(crate::urn::media_urn::MEDIA_VOID)
                .expect("MEDIA_VOID is a valid MediaUrn");
        let input_is_sequence = if in_spec.is_equivalent(&void_media) || self.args.is_empty()
        {
            // Void input, or a cap that declares no arguments at all — the
            // published `discard` cap (`cap:out=media:void`, the terminal
            // morphism) is argless by design. Nothing declares a cardinality,
            // so the input is scalar.
            false
        } else {
            match self.args.iter().find(|arg| arg.is_main_input(&in_spec)) {
                Some(arg) => arg.is_sequence,
                // RULE15: a cap that takes an input declares the argument
                // that receives it. Every definition that reaches this
                // library from a registry or a manifest is held to that on
                // arrival, so this one was built in-process and never checked.
                None => panic!(
                    "cap registry invariant: '{}' violates RULE15: it declares arguments \
                     but none is the main input (a stdin source equivalent to in=)",
                    self.urn
                ),
            }
        };
        let output_is_sequence = self.main_output().map_or(false, |o| o.is_sequence);
        (input_is_sequence, output_is_sequence)
    }

    /// The main input argument — the one whose `Stdin` source is equivalent
    /// to the cap URN's `in=` spec. `None` for a void-input or argless cap.
    pub fn main_input_arg(&self) -> Option<&CapArg> {
        let in_spec = crate::urn::media_urn::MediaUrn::from_string(self.urn.in_spec()).ok()?;
        self.args.iter().find(|arg| arg.is_main_input(&in_spec))
    }

    /// Streaming shape of this cap's primary data path:
    /// `(input_streams, output_may_be_unbounded)` — the `streaming` flags of the
    /// main input argument and of the output (15.2 §Streaming Contracts).
    ///
    /// THE single definition, read by the executor's hop rule (a streaming
    /// producer into a non-streaming consumer is a split boundary) and by the
    /// stream-contract audit (an unbounded STREAM_START from an output declared
    /// non-streaming is a violation). A void-input or argless cap has a
    /// non-streaming input: there is nothing to stream into it.
    pub fn streaming_shape(&self) -> (bool, bool) {
        let input_streams = self.main_input_arg().map_or(false, |arg| arg.streaming);
        let output_streams = self.main_output().map_or(false, |o| o.streaming);
        (input_streams, output_streams)
    }

    /// Whether a data position of cardinality `source_is_sequence` feeding this cap's
    /// primary input requires a ForEach (per-item map) to be inserted before it.
    ///
    /// The one rule, shared by every planner/resolver path: a sequence feeding a
    /// scalar-input cap must be mapped. Mirrors `get_outgoing_edges` line 673
    /// (`is_sequence && !input_is_sequence`). The media URN does not change — ForEach
    /// is a shape transition, not a type transition.
    pub fn needs_foreach(&self, source_is_sequence: bool) -> bool {
        let (input_is_sequence, _) = self.sequence_shape();
        source_is_sequence && !input_is_sequence
    }

    /// Check if this cap (candidate) can dispatch the given request.
    ///
    /// Uses `is_dispatchable` which correctly handles the 3-axis Cap URN matching:
    /// - Input axis: candidate can handle request's input (same or more specific)
    /// - Output axis: candidate meets request's output needs (same or more specific)
    /// - Cap-tags axis: candidate satisfies all explicit request constraints
    pub fn accepts_request(&self, request: &str) -> bool {
        let request_urn = CapUrn::from_string(request).expect("Invalid cap URN in request");
        self.urn.is_dispatchable(&request_urn)
    }

    /// Get the cap URN as a string
    pub fn urn_string(&self) -> String {
        self.urn.to_string()
    }

    /// Check if this cap is more specific than another for the same request
    pub fn is_more_specific_than(&self, other: &Cap, request: &str) -> bool {
        if !self.accepts_request(request) || !other.accepts_request(request) {
            return false;
        }
        self.urn.is_more_specific_than(&other.urn)
    }

    /// Get a metadata value by key
    pub fn get_metadata(&self, key: &str) -> Option<&String> {
        self.metadata.get(key)
    }

    /// Set a metadata value
    pub fn set_metadata(&mut self, key: String, value: String) {
        self.metadata.insert(key, value);
    }

    /// Remove a metadata value
    pub fn remove_metadata(&mut self, key: &str) -> Option<String> {
        self.metadata.remove(key)
    }

    /// Check if this cap has specific metadata
    pub fn has_metadata(&self, key: &str) -> bool {
        self.metadata.contains_key(key)
    }

    /// Get the registration attribution
    pub fn get_registered_by(&self) -> Option<&RegisteredBy> {
        self.registered_by.as_ref()
    }

    /// Set the registration attribution
    pub fn set_registered_by(&mut self, registered_by: RegisteredBy) {
        self.registered_by = Some(registered_by);
    }

    /// Clear the registration attribution
    pub fn clear_registered_by(&mut self) {
        self.registered_by = None;
    }

    /// Get the cap's aliases (globally-unique selection names).
    pub fn get_aliases(&self) -> &[String] {
        &self.aliases
    }

    /// Set the cap's aliases.
    pub fn set_aliases(&mut self, aliases: Vec<String>) {
        self.aliases = aliases;
    }

    /// The primary (first) alias — used for single-name display (help text,
    /// listings). A cap always has at least one alias.
    pub fn primary_alias(&self) -> &str {
        self.aliases.first().map(|s| s.as_str()).unwrap_or_default()
    }

    /// Whether `name` is one of this cap's aliases (exact match).
    pub fn has_alias(&self, name: &str) -> bool {
        self.aliases.iter().any(|a| a == name)
    }

    /// Whether the cap's main input is an instruction and not a text to work on
    /// (`metadata.main_input`, whose one value is `instruction`): text generated
    /// from a prompt. The planner takes no such cap as a step by itself, since a
    /// prompt is prose and nothing in its type tells it from a report; a machine
    /// that names it runs it. A cap that says nothing works on what it is given.
    pub fn takes_instruction(&self) -> bool {
        self.metadata.get("main_input").is_some_and(|main_input| main_input == "instruction")
    }

    /// Whether this cap is an abstract dispatch umbrella (never backed by a
    /// cartridge, never a runnable graph edge).
    pub fn is_abstract(&self) -> bool {
        self.is_abstract
    }

    /// Mark this cap abstract or concrete.
    pub fn set_abstract(&mut self, is_abstract: bool) {
        self.is_abstract = is_abstract;
    }

    /// Get the title
    pub fn get_title(&self) -> &String {
        &self.title
    }

    /// Set the title
    pub fn set_title(&mut self, title: String) {
        self.title = title;
    }

    /// Get the args
    pub fn get_args(&self) -> &Vec<CapArg> {
        &self.args
    }

    /// The cap's settings: the arguments it takes with a default that are not
    /// its main input (which a `stdin` source marks). A setting is set once,
    /// for its media URN, and given to every step of a cap that takes it and
    /// that nothing else gives a value; left unset, the default holds.
    pub fn setting_args(&self) -> Vec<&CapArg> {
        self.args
            .iter()
            .filter(|arg| {
                arg.default_value.is_some()
                    && !arg.sources.iter().any(|source| matches!(source, ArgSource::Stdin { .. }))
            })
            .collect()
    }

    /// Set the args
    pub fn set_args(&mut self, args: Vec<CapArg>) {
        self.args = args;
    }

    /// Add an argument
    pub fn add_arg(&mut self, arg: CapArg) {
        self.args.push(arg);
    }

    /// Every output this cap declares.
    pub fn get_outputs(&self) -> &[CapOutput] {
        &self.outputs
    }

    /// The main output: the one whose media URN is the cap URN's `out=`, by
    /// tagged-URN equivalence. `None` for a cap whose `out=` is `media:void`,
    /// which declares none (RULE21).
    pub fn main_output(&self) -> Option<&CapOutput> {
        let out_spec = crate::urn::media_urn::MediaUrn::from_string(self.urn.out_spec()).ok()?;
        self.outputs.iter().find(|output| {
            crate::urn::media_urn::MediaUrn::from_string(&output.media_urn)
                .map(|urn| urn.is_equivalent(&out_spec))
                .unwrap_or(false)
        })
    }

    /// The output a media URN identifies, by tagged-URN equivalence.
    pub fn output_by_urn(&self, media_urn: &str) -> Option<&CapOutput> {
        let wanted = crate::urn::media_urn::MediaUrn::from_string(media_urn).ok()?;
        self.outputs.iter().find(|output| {
            crate::urn::media_urn::MediaUrn::from_string(&output.media_urn)
                .map(|urn| urn.is_equivalent(&wanted))
                .unwrap_or(false)
        })
    }

    /// The output a machine names (`name = node`).
    pub fn output_named(&self, name: &str) -> Option<&CapOutput> {
        self.outputs.iter().find(|output| output.name == name)
    }

    /// The argument a machine names (`name = source`).
    pub fn arg_named(&self, name: &str) -> Option<&CapArg> {
        self.args.iter().find(|arg| arg.name == name)
    }

    /// Replace the outputs this cap declares.
    pub fn set_outputs(&mut self, outputs: Vec<CapOutput>) {
        self.outputs = outputs;
    }

    /// Declare one more output.
    pub fn add_output(&mut self, output: CapOutput) {
        self.outputs.push(output);
    }

    /// Get metadata JSON
    pub fn get_metadata_json(&self) -> Option<&serde_json::Value> {
        self.metadata_json.as_ref()
    }

    /// Set metadata JSON
    pub fn set_metadata_json(&mut self, metadata: serde_json::Value) {
        self.metadata_json = Some(metadata);
    }

    /// Clear metadata JSON
    pub fn clear_metadata_json(&mut self) {
        self.metadata_json = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Helper to create test URN with required in/out specs
    fn test_urn(tags: &str) -> String {
        format!(r#"cap:in="media:void";out="media:record";{}"#, tags)
    }

    // TEST108: Test creating new cap with URN, title, and command verifies correct initialization
    #[test]
    fn test108_cap_creation() {
        let urn = CapUrn::from_string(&test_urn("transform;format=json;data-processing")).unwrap();
        let cap = Cap::new(
            urn,
            "Transform JSON Data".to_string(),
            vec!["test-command".to_string()],
        );

        assert!(cap.urn_string().contains("transform"));
        // Check that in/out specs are present (format may vary due to canonicalization)
        assert!(cap.urn_string().contains("in="));
        assert!(cap.urn_string().contains("media:void"));
        assert!(cap.urn_string().contains("out="));
        assert!(cap.urn_string().contains("record"));
        assert_eq!(cap.title, "Transform JSON Data");
        assert!(cap.metadata.is_empty());
    }

    // TEST109: Test creating cap with metadata initializes and retrieves metadata correctly
    #[test]
    fn test109_cap_with_metadata() {
        let urn = CapUrn::from_string(&test_urn("arithmetic;compute;subtype=math")).unwrap();
        let mut metadata = HashMap::new();
        metadata.insert("precision".to_string(), "double".to_string());
        metadata.insert(
            "operations".to_string(),
            "add,subtract,multiply,divide".to_string(),
        );

        let cap = Cap::with_metadata(
            urn,
            "Perform Mathematical Operations".to_string(),
            vec!["test-command".to_string()],
            metadata,
        );

        assert_eq!(cap.title, "Perform Mathematical Operations");
        assert_eq!(cap.get_metadata("precision"), Some(&"double".to_string()));
        assert_eq!(
            cap.get_metadata("operations"),
            Some(&"add,subtract,multiply,divide".to_string())
        );
        assert!(cap.has_metadata("precision"));
        assert!(!cap.has_metadata("nonexistent"));
    }

    // TEST110: Test cap matching with subset semantics for request fulfillment
    #[test]
    fn test110_cap_matching() {
        // Use type=data-processing key-value instead of flag for proper matching
        let urn =
            CapUrn::from_string(&test_urn("transform;format=json;type=data-processing")).unwrap();
        let cap = Cap::new(
            urn,
            "Transform JSON Data".to_string(),
            vec!["test-command".to_string()],
        );

        assert!(cap.accepts_request(&test_urn("transform;format=json;type=data-processing")));
        assert!(cap.accepts_request(&test_urn("transform;format=*;type=data-processing")));
        assert!(cap.accepts_request(&test_urn("type=data-processing")));
        assert!(!cap.accepts_request(&test_urn("type=compute")));
    }

    // TEST111: Test getting and setting cap title updates correctly
    #[test]
    fn test111_cap_title() {
        let urn = CapUrn::from_string(&test_urn("extract;target=metadata")).unwrap();
        let mut cap = Cap::new(
            urn,
            "Extract Document Metadata".to_string(),
            vec!["extract-metadata".to_string()],
        );

        assert_eq!(cap.get_title(), &"Extract Document Metadata".to_string());
        assert_eq!(cap.title, "Extract Document Metadata");

        cap.set_title("Extract File Metadata".to_string());
        assert_eq!(cap.get_title(), &"Extract File Metadata".to_string());
        assert_eq!(cap.title, "Extract File Metadata");
    }

    // TEST112: Test cap equality based on URN and title matching
    #[test]
    fn test112_cap_definition_equality() {
        let urn1 = CapUrn::from_string(&test_urn("transform;format=json")).unwrap();
        let urn2 = CapUrn::from_string(&test_urn("transform;format=json")).unwrap();

        let cap1 = Cap::new(
            urn1,
            "Transform JSON Data".to_string(),
            vec!["transform".to_string()],
        );
        let cap2 = Cap::new(
            urn2.clone(),
            "Transform JSON Data".to_string(),
            vec!["transform".to_string()],
        );
        let cap3 = Cap::new(
            urn2,
            "Convert JSON Format".to_string(),
            vec!["transform".to_string()],
        );

        assert_eq!(cap1, cap2);
        assert_ne!(cap1, cap3);
        assert_ne!(cap2, cap3);
    }

    // TEST113: Test cap stdin support via args with stdin source and serialization roundtrip
    #[test]
    fn test113_cap_stdin() {
        let urn = CapUrn::from_string(&test_urn("generate;target=embeddings")).unwrap();
        let mut cap = Cap::new(
            urn,
            "Generate Embeddings".to_string(),
            vec!["generate".to_string()],
        );

        // By default, caps should not accept stdin
        assert!(!cap.accepts_stdin());
        assert!(cap.get_stdin_media_urn().is_none());

        // Enable stdin support by adding an arg with a stdin source
        let stdin_arg = CapArg {
            media_urn: "media:enc=utf8".to_string(),
            name: "input".to_string(),
            accepts: None,
            required: true,
            is_sequence: false,
            streaming: false,
            sources: vec![ArgSource::Stdin {
                stdin: "media:enc=utf8".to_string(),
            }],
            arg_description: Some("Input text".to_string()),
            default_value: None,
            metadata: None,
        };
        cap.add_arg(stdin_arg);

        assert!(cap.accepts_stdin());
        assert_eq!(cap.get_stdin_media_urn(), Some("media:enc=utf8"));

        // Test serialization/deserialization preserves the args
        let serialized = serde_json::to_string(&cap).unwrap();
        assert!(serialized.contains("\"args\""));
        assert!(serialized.contains("\"stdin\""));
        let deserialized: Cap = serde_json::from_str(&serialized).unwrap();
        assert!(deserialized.accepts_stdin());
        assert_eq!(deserialized.get_stdin_media_urn(), Some("media:enc=utf8"));
    }

    // TEST114: Test ArgSource type variants stdin, position, and cli_flag with their accessors
    #[test]
    fn test114_arg_source_types() {
        // Test stdin source
        let stdin_source = ArgSource::Stdin {
            stdin: "media:text".to_string(),
        };
        assert_eq!(stdin_source.get_type(), "stdin");
        assert_eq!(stdin_source.stdin_media_urn(), Some("media:text"));
        assert_eq!(stdin_source.position(), None);
        assert_eq!(stdin_source.cli_flag(), None);

        // Test position source
        let position_source = ArgSource::Position { position: 0 };
        assert_eq!(position_source.get_type(), "position");
        assert_eq!(position_source.stdin_media_urn(), None);
        assert_eq!(position_source.position(), Some(0));
        assert_eq!(position_source.cli_flag(), None);

        // Test cli_flag source
        let cli_flag_source = ArgSource::CliFlag {
            cli_flag: "--input".to_string(),
        };
        assert_eq!(cli_flag_source.get_type(), "cli_flag");
        assert_eq!(cli_flag_source.stdin_media_urn(), None);
        assert_eq!(cli_flag_source.position(), None);
        assert_eq!(cli_flag_source.cli_flag(), Some("--input"));
    }

    // TEST115: Test CapArg serialization and deserialization with multiple sources
    #[test]
    fn test115_cap_arg_serialization() {
        let arg = CapArg {
            media_urn: "media:string".to_string(),
            name: "input".to_string(),
            accepts: None,
            required: true,
            is_sequence: false,
            streaming: false,
            sources: vec![
                ArgSource::CliFlag {
                    cli_flag: "--name".to_string(),
                },
                ArgSource::Position { position: 0 },
            ],
            arg_description: Some("The name argument".to_string()),
            default_value: Some(serde_json::json!(400)),
            metadata: Some(serde_json::json!({
                "kind": "example",
                "flags": [true, false]
            })),
        };

        let serialized = serde_json::to_string(&arg).unwrap();
        assert!(serialized.contains("\"media_urn\":\"media:string\""));
        assert!(serialized.contains("\"required\":true"));
        assert!(serialized.contains("\"cli_flag\":\"--name\""));
        assert!(serialized.contains("\"position\":0"));
        assert!(serialized.contains("\"default_value\":400"));
        let serialized_value: serde_json::Value = serde_json::from_str(&serialized).unwrap();
        assert_eq!(
            serialized_value["metadata"],
            serde_json::json!({
                "kind": "example",
                "flags": [true, false]
            })
        );

        let deserialized: CapArg = serde_json::from_str(&serialized).unwrap();
        assert_eq!(arg, deserialized);
    }

    // TEST116: Test CapArg constructor methods basic and with_description create args correctly
    #[test]
    fn test116_cap_arg_constructors() {
        // Test basic constructor
        let arg = CapArg::new(
            "media:string", "name",
            true,
            vec![ArgSource::CliFlag {
                cli_flag: "--name".to_string(),
            }],
        );
        assert_eq!(arg.media_urn, "media:string");
        assert!(arg.required);
        assert_eq!(arg.sources.len(), 1);
        assert!(arg.arg_description.is_none());

        // Test with description
        let arg = CapArg::with_description(
            "media:integer", "arg0",
            false,
            vec![ArgSource::Position { position: 0 }],
            "The count argument",
        );
        assert_eq!(arg.media_urn, "media:integer");
        assert!(!arg.required);
        assert_eq!(arg.arg_description, Some("The count argument".to_string()));
    }

    // TEST591: is_more_specific_than returns true when self has more tags for same request
    #[test]
    fn test591_is_more_specific_than() {
        let general = Cap::new(
            CapUrn::from_string(&test_urn("transform")).unwrap(),
            "General".to_string(),
            vec!["cmd".to_string()],
        );
        let specific = Cap::new(
            CapUrn::from_string(&test_urn("transform;format=json")).unwrap(),
            "Specific".to_string(),
            vec!["cmd".to_string()],
        );
        let unrelated = Cap::new(
            CapUrn::from_string(&test_urn("convert")).unwrap(),
            "Unrelated".to_string(),
            vec!["cmd".to_string()],
        );

        // Specific is more specific than general for the general request
        assert!(
            specific.is_more_specific_than(&general, &test_urn("transform")),
            "specific cap must be more specific than general"
        );
        assert!(
            !general.is_more_specific_than(&specific, &test_urn("transform")),
            "general cap must not be more specific than specific"
        );

        // If either doesn't accept the request, returns false
        assert!(
            !general.is_more_specific_than(&unrelated, &test_urn("transform")),
            "unrelated cap doesn't accept request, so no comparison possible"
        );
    }

    // TEST592: remove_metadata adds then removes metadata correctly
    #[test]
    fn test592_remove_metadata() {
        let urn = CapUrn::from_string(&test_urn("test")).unwrap();
        let mut cap = Cap::new(urn, "Test".to_string(), vec!["cmd".to_string()]);

        cap.set_metadata("key1".to_string(), "val1".to_string());
        cap.set_metadata("key2".to_string(), "val2".to_string());
        assert!(cap.has_metadata("key1"));
        assert!(cap.has_metadata("key2"));

        let removed = cap.remove_metadata("key1");
        assert_eq!(removed, Some("val1".to_string()));
        assert!(!cap.has_metadata("key1"));
        assert!(cap.has_metadata("key2"));

        // Removing non-existent returns None
        assert_eq!(cap.remove_metadata("nonexistent"), None);
    }

    // TEST593: registered_by lifecycle — set, get, clear
    #[test]
    fn test593_registered_by_lifecycle() {
        let urn = CapUrn::from_string(&test_urn("test")).unwrap();
        let mut cap = Cap::new(urn, "Test".to_string(), vec!["cmd".to_string()]);

        // Initially None
        assert!(cap.get_registered_by().is_none());

        // Set
        let reg = RegisteredBy::new("alice", "2026-02-19T10:00:00Z");
        cap.set_registered_by(reg);
        let got = cap.get_registered_by().expect("should have registered_by");
        assert_eq!(got.username, "alice");
        assert_eq!(got.registered_at, "2026-02-19T10:00:00Z");

        // Clear
        cap.clear_registered_by();
        assert!(cap.get_registered_by().is_none());
    }

    // TEST594: metadata_json lifecycle — set, get, clear
    #[test]
    fn test594_metadata_json_lifecycle() {
        let urn = CapUrn::from_string(&test_urn("test")).unwrap();
        let mut cap = Cap::new(urn, "Test".to_string(), vec!["cmd".to_string()]);

        // Initially None
        assert!(cap.get_metadata_json().is_none());

        // Set
        let json = serde_json::json!({"version": 2, "tags": ["experimental"]});
        cap.set_metadata_json(json.clone());
        assert_eq!(cap.get_metadata_json(), Some(&json));

        // Clear
        cap.clear_metadata_json();
        assert!(cap.get_metadata_json().is_none());
    }

    // TEST595: with_args constructor stores args correctly
    #[test]
    fn test595_with_args_constructor() {
        let urn = CapUrn::from_string(&test_urn("test")).unwrap();
        let args = vec![
            CapArg::new(
                "media:string", "arg0",
                true,
                vec![ArgSource::Position { position: 0 }],
            ),
            CapArg::new(
                "media:integer", "count",
                false,
                vec![ArgSource::CliFlag {
                    cli_flag: "--count".to_string(),
                }],
            ),
        ];

        let cap = Cap::with_args(urn, "Test".to_string(), vec!["cmd".to_string()], args);
        assert_eq!(cap.get_args().len(), 2);
        assert_eq!(cap.get_args()[0].media_urn, "media:string");
        assert!(cap.get_args()[0].required);
        assert_eq!(cap.get_args()[1].media_urn, "media:integer");
        assert!(!cap.get_args()[1].required);
    }

    // TEST596: with_full_definition constructor stores all fields
    #[test]
    fn test596_with_full_definition_constructor() {
        let urn = CapUrn::from_string(&test_urn("test")).unwrap();
        let mut metadata = HashMap::new();
        metadata.insert("env".to_string(), "prod".to_string());
        let args = vec![CapArg::new("media:string", "option", true, vec![])];
        let output = CapOutput::new("media:object", "output", "Output object");
        let json_meta = serde_json::json!({"v": 1});

        let cap = Cap::with_full_definition(
            urn,
            "Full Cap".to_string(),
            Some("Description".to_string()),
            metadata,
            vec!["full-cmd".to_string()],
            args,
            vec![output],
            Some(json_meta.clone()),
        );

        assert_eq!(cap.title, "Full Cap");
        assert_eq!(cap.cap_description, Some("Description".to_string()));
        assert_eq!(cap.get_metadata("env"), Some(&"prod".to_string()));
        assert_eq!(cap.primary_alias(), "full-cmd");
        assert_eq!(cap.get_args().len(), 1);
        assert_eq!(cap.get_outputs().len(), 1);
        assert_eq!(cap.get_outputs()[0].get_media_urn(), "media:object");
        // `media:object` is not this cap's `out=`, so it is an output and not
        // the main one: the constructor stores what it is given and decides
        // nothing (RULE21 is validation's).
        assert!(cap.main_output().is_none());
        assert_eq!(cap.get_metadata_json(), Some(&json_meta));
        // registered_by is not set by with_full_definition
        assert!(cap.get_registered_by().is_none());
    }

    // TEST597: CapArg::with_full_definition stores all fields including optional ones
    #[test]
    fn test597_cap_arg_with_full_definition() {
        let default_val = serde_json::json!({
            "chunk_size": 400,
            "timestamps": false
        });
        let meta = serde_json::json!({"hint": "enter name"});

        let arg = CapArg::with_full_definition(
            "media:string", "name", None,
            true,
            false,
            false,
            vec![ArgSource::CliFlag {
                cli_flag: "--name".to_string(),
            }],
            Some("User name".to_string()),
            Some(default_val.clone()),
            Some(meta.clone()),
        );

        assert_eq!(arg.media_urn, "media:string");
        assert!(arg.required);
        assert_eq!(arg.arg_description, Some("User name".to_string()));
        assert_eq!(arg.default_value, Some(default_val));
        assert_eq!(arg.get_metadata(), Some(&meta));

        // Metadata lifecycle
        let mut arg2 = arg.clone();
        arg2.clear_metadata();
        assert!(arg2.get_metadata().is_none());
        arg2.set_metadata(serde_json::json!("new"));
        assert_eq!(arg2.get_metadata(), Some(&serde_json::json!("new")));
    }

    // TEST598: CapOutput lifecycle — the outputs list, the main output, lookup by
    // URN and by name, set/clear metadata
    #[test]
    fn test598_cap_output_lifecycle() {
        let urn = CapUrn::from_string(
            r#"cap:in="media:enc=utf8";regress;out="media:enc=utf8;fmt=json;record;regression""#,
        )
        .unwrap();
        let mut cap = Cap::new(urn, "Test".to_string(), vec!["cmd".to_string()]);

        // Initially no outputs, so no main one.
        assert!(cap.get_outputs().is_empty());
        assert!(cap.main_output().is_none());

        // An output that is not the cap's `out=` is an output, and not the main one.
        let mut residuals = CapOutput::new("media:enc=utf8;fmt=json;list;record;residual", "residuals", "Residuals");
        residuals.set_metadata(serde_json::json!({"format": "plain"}));
        cap.add_output(residuals);
        assert_eq!(cap.get_outputs().len(), 1);
        assert!(cap.main_output().is_none(), "no output is the cap's out= yet");

        // The main output is found by URN equivalence with `out=`, wherever it
        // stands in the list and whatever order its tags are written in.
        cap.add_output(CapOutput::new("media:regression;record;fmt=json;enc=utf8", "fit", "The fit"));
        let main = cap.main_output().expect("the output whose URN is out=");
        assert_eq!(main.get_name(), "fit");

        // By the URN that identifies it, and by the name a machine uses.
        let got = cap
            .output_by_urn("media:record;residual;list;fmt=json;enc=utf8")
            .expect("an output is identified by its media URN");
        assert_eq!(got.get_name(), "residuals");
        assert_eq!(got.output_description, "Residuals");
        assert!(got.get_metadata().is_some());
        assert_eq!(cap.output_named("residuals").map(|o| o.get_media_urn()), Some("media:enc=utf8;fmt=json;list;record;residual"));
        assert!(cap.output_named("fmt").is_none(), "a name is not read out of a URN");
        assert!(cap.output_by_urn("media:enc=utf8").is_none());

        // CapOutput with_full_definition
        let output2 = CapOutput::with_full_definition(
            "media:enc=utf8;fmt=json", "output",
            "JSON output",
            false,
            false,
            Some(serde_json::json!({"v": 2})),
        );
        assert_eq!(output2.get_media_urn(), "media:enc=utf8;fmt=json");
        assert!(output2.get_metadata().is_some());

        // Clear metadata on output
        let mut output3 = output2.clone();
        output3.clear_metadata();
        assert!(output3.get_metadata().is_none());
    }

    // TEST7280: RULE13 holds each alias as written: one with an upper-case
    // letter, ASCII or not, is refused naming it, never lowered
    #[test]
    fn test7280_alias_with_upper_case_letter_refused() {
        let body = |alias: &str| {
            format!(r#"{{"urn":"cap:effect=none","title":"Identity","aliases":["{}"]}}"#, alias)
        };
        for alias in ["JSONDoc", "\u{212A}ind"] {
            let refusal = serde_json::from_str::<Cap>(&body(alias))
                .expect_err("an alias with an upper-case letter is refused")
                .to_string();
            assert!(
                refusal.contains(&format!(
                    "RULE13: Capability 'cap:effect=none' has alias '{}', which is not lowercase [a-z0-9._-]+",
                    alias
                )),
                "{refusal}"
            );
        }
        let cap = serde_json::from_str::<Cap>(&body("json-doc")).expect("a lowercase alias parses");
        assert_eq!(cap.aliases, vec!["json-doc".to_string()]);
    }

    // TEST8060: A cap wire body MUST declare at least one alias. Aliases are how
    // a cap is selected in both CLIs; there is no `command` fallback and no
    // silent default — a body without aliases (or with an empty list) is a hard
    // deserialization error. This exposes any producer that emits a cap without
    // the required selection name(s).
    #[test]
    fn test8060_deserialize_requires_non_empty_aliases() {
        // Absent `aliases` → error.
        let no_aliases = r#"{"urn":"cap:effect=none","title":"Identity"}"#;
        assert!(
            serde_json::from_str::<Cap>(no_aliases).is_err(),
            "a cap wire body without `aliases` must fail to deserialize"
        );
        // Empty `aliases` → error.
        let empty_aliases = r#"{"urn":"cap:effect=none","title":"Identity","aliases":[]}"#;
        assert!(
            serde_json::from_str::<Cap>(empty_aliases).is_err(),
            "a cap wire body with an empty `aliases` list must fail to deserialize"
        );
        // A legacy body carrying only `command` (no aliases) must ALSO fail —
        // the old field is gone, not a fallback.
        let legacy_command = r#"{"urn":"cap:effect=none","title":"Identity","command":"identity"}"#;
        assert!(
            serde_json::from_str::<Cap>(legacy_command).is_err(),
            "a legacy `command`-only cap body must fail — `command` is not a fallback for `aliases`"
        );
        // A valid body with one alias round-trips.
        let ok = r#"{"urn":"cap:effect=none","title":"Identity","aliases":["identity"]}"#;
        let cap: Cap = serde_json::from_str(ok).expect("valid cap must deserialize");
        assert_eq!(cap.get_aliases(), &["identity".to_string()]);
        assert_eq!(cap.primary_alias(), "identity");
        assert!(cap.has_alias("identity"));
        assert!(!cap.is_abstract());
    }

    // TEST8061: The `abstract` flag round-trips and is absent-⇒-false. It is
    // emitted ONLY when true (matching the wire schema's optional-with-default),
    // so a concrete cap never carries `"abstract":false`.
    #[test]
    fn test8061_abstract_flag_roundtrip() {
        // Absent → false; serialize omits it. (The URN's media-spec quotes are
        // JSON-escaped as \" so the wire body is valid JSON.)
        let concrete: Cap = serde_json::from_str(
            r#"{"urn":"cap:disbind;in=\"media:document;ext=pdf\";out=\"media:enc=utf8\"","title":"Disbind PDF","aliases":["disbind-pdf"]}"#,
        )
        .expect("concrete cap must deserialize");
        assert!(!concrete.is_abstract());
        let concrete_json = serde_json::to_string(&concrete).unwrap();
        assert!(
            !concrete_json.contains("abstract"),
            "a concrete cap must not serialize an `abstract` field, got: {concrete_json}"
        );

        // Present true → is_abstract, and serialize emits it.
        let abstract_cap: Cap = serde_json::from_str(
            r#"{"urn":"cap:disbind;in=\"media:\";out=\"media:enc=utf8\"","title":"Disbind","aliases":["disbind"],"abstract":true}"#,
        )
        .expect("abstract cap must deserialize");
        assert!(abstract_cap.is_abstract());
        let abstract_json = serde_json::to_string(&abstract_cap).unwrap();
        assert!(
            abstract_json.contains("\"abstract\":true"),
            "an abstract cap must serialize `\"abstract\":true`, got: {abstract_json}"
        );
    }

    // TEST1127: Documentation field round-trips through JSON serialize/deserialize.
    //
    // The documentation field carries an arbitrary markdown body authored
    // in the source TOML via the triple-quoted literal string syntax. The
    // round-trip must preserve every character — including newlines,
    // backticks, double quotes, and Unicode — because consumers (info
    // panels, capdag.com, etc.) render it directly. JSON.stringify on the
    // capfab side and the Rust serializer on this side must agree on
    // escaping; this test fails hard if they don't.
    #[test]
    fn test1127_cap_documentation_round_trip_with_markdown_body() {
        let urn = CapUrn::from_string(&test_urn("documented")).unwrap();
        let mut cap = Cap::new(
            urn,
            "Documented Cap".to_string(),
            vec!["documented".to_string()],
        );

        // A non-trivial markdown body — multi-line, headings, code blocks,
        // backticks, embedded quotes, and a literal CRLF and Unicode dingbat
        // (★) — to make sure escaping is end-to-end correct.
        let body =
            "# Documented Cap\r\n\nDoes the thing.\n\n```bash\necho \"hi\"\n```\n\nSee also: ★\n";
        cap.set_documentation(body);
        assert_eq!(cap.get_documentation(), Some(body));

        let serialized = serde_json::to_string(&cap).unwrap();
        // The serializer must emit the documentation field; if it doesn't,
        // the JSON regression test for the absent case will mask this.
        assert!(
            serialized.contains("\"documentation\""),
            "documentation field absent in JSON output: {}",
            serialized
        );

        let deserialized: Cap = serde_json::from_str(&serialized).unwrap();
        assert_eq!(
            deserialized.get_documentation(),
            Some(body),
            "documentation body mutated during round-trip"
        );

        // Identity through clone/equality
        let cloned = deserialized.clone();
        assert_eq!(cloned, deserialized);
    }

    // TEST1128: When documentation is None, the serializer must skip the
    // field entirely. This matches the behaviour of the JS toJSON, the
    // ObjC toDictionary, and the schema's "if present" semantics — there
    // is no null sentinel, only absence. A bug here would silently start
    // emitting `"documentation":null` and break consumers that distinguish
    // between absent and explicit null.
    #[test]
    fn test1128_cap_documentation_omitted_when_none() {
        let urn = CapUrn::from_string(&test_urn("undocumented")).unwrap();
        let cap = Cap::new(
            urn,
            "Undocumented Cap".to_string(),
            vec!["undocumented".to_string()],
        );
        assert!(cap.get_documentation().is_none());

        let serialized = serde_json::to_string(&cap).unwrap();
        assert!(
            !serialized.contains("documentation"),
            "documentation field must be omitted when None, got: {}",
            serialized
        );

        // Round-trip through deserialize: should still be None.
        let deserialized: Cap = serde_json::from_str(&serialized).unwrap();
        assert!(deserialized.get_documentation().is_none());
    }

    // TEST1129: A JSON document produced by capfab (the canonical source)
    // with a `documentation` field must deserialize into a Cap with the
    // body intact. Models the actual on-disk shape — not a synthetic
    // round-trip — to catch a mismatch between the JSON schema and the
    // Rust struct field naming.
    #[test]
    fn test1129_cap_documentation_parses_from_capfab_json() {
        // Build JSON via serde_json::json! so we don't have to fight raw
        // string escaping rules — the URN value contains both backslashes
        // and embedded double quotes.
        let json = serde_json::json!({
            "urn": "cap:in=\"media:enc=utf8\";docparse;out=\"media:enc=utf8\"",
            "title": "Doc Parse",
            "aliases": ["docparse"],
            "cap_description": "short",
            "documentation": "## Heading\n\nbody text",
            "metadata": {}
        })
        .to_string();
        let cap: Cap = serde_json::from_str(&json).expect("must parse capfab-shaped JSON");
        assert_eq!(cap.get_documentation(), Some("## Heading\n\nbody text"));
        assert_eq!(cap.cap_description.as_deref(), Some("short"));
    }

    // TEST1130: documentation set/clear lifecycle parallels cap_description.
    // Catches a regression where the setter or clearer is wired to the wrong
    // field — for example, set_documentation accidentally writing to
    // cap_description.
    #[test]
    fn test1130_cap_documentation_set_and_clear_lifecycle() {
        let urn = CapUrn::from_string(&test_urn("lifecycle")).unwrap();
        let mut cap = Cap::with_description(
            urn,
            "Lifecycle".to_string(),
            vec!["lifecycle".to_string()],
            "short".to_string(),
        );
        assert_eq!(cap.cap_description.as_deref(), Some("short"));
        assert!(cap.get_documentation().is_none());

        cap.set_documentation("long body");
        assert_eq!(cap.get_documentation(), Some("long body"));
        // setter must not touch cap_description
        assert_eq!(cap.cap_description.as_deref(), Some("short"));

        cap.clear_documentation();
        assert!(cap.get_documentation().is_none());
        // clearer must not touch cap_description
        assert_eq!(cap.cap_description.as_deref(), Some("short"));
    }

    // ==========================================================================
    // MAIN-INPUT CONTRACT (stream_urn / is_main_input) — TEST7100-7104
    // ==========================================================================

    use crate::urn::media_urn::MediaUrn;

    /// TEST7100: stream_urn() returns the Stdin source's URN when it differs
    /// from the declared slot media_urn — the runtime demuxes by the PIPED
    /// media, not the slot type (e.g. a file-path slot fed pdf bytes).
    #[test]
    fn test7100_stream_urn_prefers_stdin_source_over_slot_urn() {
        let arg = CapArg::new(
            "media:enc=utf8;file-path", "input",
            true,
            vec![ArgSource::Stdin {
                stdin: "media:document;ext=pdf".to_string(),
            }],
        );
        assert_eq!(arg.stream_urn(), "media:document;ext=pdf");
        assert_ne!(
            arg.stream_urn(),
            arg.media_urn,
            "the stdin URN, not the slot URN, must win when they differ"
        );
    }

    /// TEST7101: stream_urn() falls back to the declared slot media_urn when
    /// the arg declares no Stdin source (producer-fed args are delivered by
    /// their declared URN).
    #[test]
    fn test7101_stream_urn_falls_back_to_declared_urn_without_stdin() {
        let arg = CapArg::new(
            "media:enc=utf8;model-spec", "model-spec",
            true,
            vec![
                ArgSource::CliFlag {
                    cli_flag: "--model-spec".to_string(),
                },
                ArgSource::Position { position: 0 },
            ],
        );
        assert_eq!(arg.stream_urn(), "media:enc=utf8;model-spec");
    }

    /// TEST7102: is_main_input() is true when the Stdin source URN is
    /// order-theoretically equivalent to the cap's `in=` spec even with the
    /// tags listed in a different string order — the comparison is tagged-URN
    /// equivalence, never a string comparison.
    #[test]
    fn test7102_is_main_input_by_tagged_urn_equivalence_not_strings() {
        let in_spec = MediaUrn::from_string("media:document;ext=pdf").unwrap();
        let stdin_urn = "media:ext=pdf;document";
        assert_ne!(
            stdin_urn,
            in_spec.to_string(),
            "precondition: the raw strings must differ so string comparison would fail"
        );
        let arg = CapArg::new(
            "media:enc=utf8;file-path", "input",
            true,
            vec![ArgSource::Stdin {
                stdin: stdin_urn.to_string(),
            }],
        );
        assert!(
            arg.is_main_input(&in_spec),
            "tag order must not matter — equivalence is order-independent"
        );
    }

    /// TEST7103: is_main_input() is false for cli_flag-only and position-only
    /// args (no Stdin source at all), and false when the arg's Stdin URN is
    /// NOT equivalent to the cap's `in=` spec.
    #[test]
    fn test7103_is_main_input_false_without_matching_stdin() {
        let in_spec = MediaUrn::from_string("media:document;ext=pdf").unwrap();

        let flag_only = CapArg::new(
            "media:document;ext=pdf", "input",
            true,
            vec![ArgSource::CliFlag {
                cli_flag: "--input".to_string(),
            }],
        );
        assert!(
            !flag_only.is_main_input(&in_spec),
            "a cli_flag-only arg is never the main input, even with a matching slot URN"
        );

        let position_only = CapArg::new(
            "media:document;ext=pdf", "arg0",
            true,
            vec![ArgSource::Position { position: 0 }],
        );
        assert!(
            !position_only.is_main_input(&in_spec),
            "a position-only arg is never the main input"
        );

        let wrong_stdin = CapArg::new(
            "media:ext=png", "input-2",
            true,
            vec![ArgSource::Stdin {
                stdin: "media:ext=png".to_string(),
            }],
        );
        assert!(
            !wrong_stdin.is_main_input(&in_spec),
            "a Stdin source whose URN is not `in=` does not mark the main input"
        );
    }

    /// TEST8065: cardinality follows the declared main input even when a
    /// secondary stdin-capable argument appears first in declaration order.
    #[test]
    fn test8065_sequence_shape_uses_main_input_identity_not_arg_order() {
        let urn = CapUrn::from_string(r#"cap:in="media:enc=utf8";ordered;out="media:enc=utf8""#)
            .unwrap();
        let secondary = CapArg::new(
            "media:enc=utf8;context", "input",
            false,
            vec![ArgSource::Stdin {
                stdin: "media:enc=utf8;context".to_string(),
            }],
        );
        let mut main = CapArg::new(
            "media:enc=utf8", "input-2",
            true,
            vec![ArgSource::Stdin {
                stdin: "media:enc=utf8".to_string(),
            }],
        );
        main.is_sequence = true;
        let cap = Cap::with_args(
            urn,
            "Ordered args".to_string(),
            vec!["ordered".to_string()],
            vec![secondary, main],
        );

        assert_eq!(cap.sequence_shape(), (true, false));
        assert!(!cap.needs_foreach(true));
    }

    /// TEST8066: a declared void-input producer has no main-input argument and
    /// therefore has scalar input cardinality without inventing an arg.
    #[test]
    fn test8066_void_input_sequence_shape_is_scalar_without_arguments() {
        let cap = Cap::new(
            CapUrn::from_string(r#"cap:in="media:void";clock;out="media:time""#).unwrap(),
            "Clock".to_string(),
            vec!["clock".to_string()],
        );

        assert_eq!(cap.sequence_shape(), (false, false));
    }

    // TEST1964: a definition field this capdag does not know is a NEWER
    // fabric, not noise — parsing refuses it, naming the key, for arguments
    // and outputs alike. The field being dropped is how a cartridge built on an
    // older capdag once advertised a `streaming` input as bounded.
    #[test]
    fn test1964_unknown_definition_field_is_refused() {
        let arg = r#"{"media_urn":"media:enc=utf8","name":"input","required":true,"sources":[{"stdin":"media:enc=utf8"}],"chunking":"adaptive"}"#;
        let err = serde_json::from_str::<CapArg>(arg).expect_err("unknown arg field must be refused");
        assert!(err.to_string().contains("chunking"), "{err}");
        let known = r#"{"media_urn":"media:enc=utf8","name":"input","required":true,"sources":[{"stdin":"media:enc=utf8"}],"streaming":true}"#;
        assert!(serde_json::from_str::<CapArg>(known).unwrap().streaming);

        let out = r#"{"media_urn":"media:enc=utf8","name":"output","output_description":"x","windowed":true}"#;
        let err = serde_json::from_str::<CapOutput>(out).expect_err("unknown output field must be refused");
        assert!(err.to_string().contains("windowed"), "{err}");
    }

    // TEST1969: a cap's `dims` — the dims it was built from and the value
    // chosen from each — survive a round-trip in order, under the wire key the
    // registry publishes; a cap built from no dim carries no `dims` key; an
    // entry with a key this capdag does not know is refused like an argument's,
    // and so is one dim named twice. A cartridge re-serializes the caps it
    // declares, so a dropped `dims` would leave its copy without them.
    #[test]
    fn test1969_cap_dims_round_trip_in_order_and_refuse_what_they_cannot_hold() {
        let json = r#"{"urn":"cap:ask;constrained;in=\"media:enc=utf8\";language=en;out=\"media:enc=utf8\"","version":3,"title":"Ask","aliases":["ask-en"],"documentation":"Only about asking.","dims":[{"dim":"constrained","value":"constrained"},{"dim":"language","value":"en"}]}"#;
        let cap: Cap = serde_json::from_str(json).expect("a cap with dims parses");
        assert_eq!(
            cap.dims,
            vec![
                crate::DimRef::new("constrained", "constrained"),
                crate::DimRef::new("language", "en"),
            ]
        );
        let back = serde_json::to_value(&cap).expect("serializes");
        assert_eq!(
            back["dims"],
            serde_json::json!([{"dim":"constrained","value":"constrained"},{"dim":"language","value":"en"}])
        );
        let again: Cap = serde_json::from_value(back).expect("parses again");
        assert_eq!(again.dims, cap.dims);

        let bare = Cap::new(
            CapUrn::from_string("cap:effect=none").expect("valid urn"),
            "Identity".to_string(),
            vec!["identity".to_string()],
        );
        assert!(serde_json::to_value(&bare).unwrap().get("dims").is_none());

        let extra = json.replace(r#"{"dim":"language","value":"en"}"#, r#"{"dim":"language","value":"en","version":1}"#);
        let err = serde_json::from_str::<Cap>(&extra).expect_err("an unknown dims key is refused");
        assert!(err.to_string().contains("version"), "{err}");

        let twice = json.replace(r#"{"dim":"constrained","value":"constrained"}"#, r#"{"dim":"language","value":"es"}"#);
        let err = serde_json::from_str::<Cap>(&twice).expect_err("one dim named twice is refused");
        assert!(err.to_string().contains("dim 'language' is named more than once"), "{err}");
    }

    // TEST7150: a cap's OUTPUT survives a manifest round-trip, under the wire
    // key names the other implementations read.
    #[test]
    fn test7150_cap_output_survives_serialization_roundtrip() {
        let mut cap = Cap::new(
            CapUrn::from_string(r#"cap:in="media:enc=utf8;in";out="media:enc=utf8;tag";tag"#)
                .expect("valid urn"),
            "tag".to_string(),
            vec!["tag".to_string()],
        );
        cap.add_output(CapOutput {
            media_urn: "media:enc=utf8;tag".to_string(),
            name: "output".to_string(),
            optional: false,
            carries: None,
            output_description: "One of 'positive', 'neutral', or 'negative'.".to_string(),
            is_sequence: false,
            streaming: false,
            metadata: None,
        });

        let json = serde_json::to_value(&cap).expect("cap serializes");
        let outputs = json
            .get("outputs")
            .and_then(|v| v.as_array())
            .expect("a cap that declares an output must serialize its outputs");
        assert_eq!(outputs.len(), 1);
        assert!(json.get("output").is_none(), "the single-output key is gone");
        let output = &outputs[0];
        assert_eq!(output.get("name").and_then(|v| v.as_str()), Some("output"));
        assert_eq!(output.get("optional").and_then(|v| v.as_bool()), Some(false));
        assert!(
            output.get("carries").is_none(),
            "an output that carries its own URN says nothing about it"
        );
        assert_eq!(
            output.get("media_urn").and_then(|v| v.as_str()),
            Some("media:enc=utf8;tag")
        );
        assert_eq!(
            output.get("output_description").and_then(|v| v.as_str()),
            Some("One of 'positive', 'neutral', or 'negative'.")
        );

        let back: Cap = serde_json::from_value(json).expect("cap deserializes");
        let back_output = back.main_output().expect("output survives the round-trip");
        assert_eq!(back_output.media_urn, "media:enc=utf8;tag");
        assert_eq!(back_output.is_sequence, false);

        // A cap with no output must not carry the key at all.
        let bare = Cap::new(
            CapUrn::from_string("cap:effect=none").expect("valid urn"),
            "Identity".to_string(),
            vec!["identity".to_string()],
        );
        let bare_json = serde_json::to_value(&bare).expect("cap serializes");
        assert!(
            bare_json.get("outputs").is_none(),
            "a cap without an output must omit the key"
        );
    }

    // TEST7151: `is_sequence` is serialized even when false, on both CapArg and
    // CapOutput.
    //
    // It is not a `skip_serializing_if` field. Mirrors that omitted it produced
    // a manifest for the identical cap that differed from this one's bytes,
    // which is how a cross-language manifest comparison finds drift that every
    // per-mirror test passes through.
    #[test]
    fn test7151_is_sequence_is_serialized_even_when_false() {
        let arg = CapArg::new(
            "media:enc=utf8;in", "input",
            true,
            vec![ArgSource::Stdin {
                stdin: "media:enc=utf8;in".to_string(),
            }],
        );
        let arg_json = serde_json::to_value(&arg).expect("arg serializes");
        assert_eq!(
            arg_json.get("is_sequence").and_then(|v| v.as_bool()),
            Some(false),
            "CapArg must write is_sequence even when false"
        );

        let output = CapOutput {
            media_urn: "media:enc=utf8;tag".to_string(),
            name: "output".to_string(),
            optional: false,
            carries: None,
            output_description: "a tag".to_string(),
            is_sequence: false,
            streaming: false,
            metadata: None,
        };
        let output_json = serde_json::to_value(&output).expect("output serializes");
        assert_eq!(
            output_json.get("is_sequence").and_then(|v| v.as_bool()),
            Some(false),
            "CapOutput must write is_sequence even when false"
        );
    }

    // TEST1983: a cap's default model is its model-spec argument's default,
    // the value a run uses; a cap with no model-spec argument has none, and a
    // cap that declares two is an error naming it. A body that still carries a
    // stored `default_model_spec` is read, and the stored value is not used.
    #[test]
    fn test1983_the_default_model_is_the_model_spec_arguments_default() {
        let cap = |args: serde_json::Value, extra: &str| -> Cap {
            serde_json::from_str(&format!(
                r#"{{"urn":"cap:in=\"media:enc=utf8;text=prose\";generate;out=\"media:enc=utf8;ext=txt;text=prose\"","title":"Generate","aliases":["generate"],"args":{args}{extra}}}"#
            ))
            .expect("a cap parses")
        };
        let prompt = serde_json::json!({"media_urn": "media:enc=utf8;text=prose", "name": "prompt", "required": true, "sources": [{"stdin": "media:enc=utf8;text=prose"}]});
        let model = |name: &str, default: Option<&str>| {
            let mut arg = serde_json::json!({"media_urn": "media:candle;enc=utf8;llm;model-spec", "name": name, "required": false, "sources": [{"cli_flag": format!("--{name}")}]});
            if let Some(default) = default {
                arg["default_value"] = serde_json::json!(default);
            }
            arg
        };

        let with_default = cap(serde_json::json!([prompt, model("model-spec", Some("hf:a/b"))]), "");
        assert_eq!(with_default.default_model_spec().unwrap(), Some("hf:a/b".to_string()));
        assert_eq!(with_default.model_spec_arg().unwrap().map(|a| a.name.as_str()), Some("model-spec"));

        let no_model = cap(serde_json::json!([prompt]), "");
        assert_eq!(no_model.default_model_spec().unwrap(), None);
        assert!(no_model.model_spec_arg().unwrap().is_none());

        let two = cap(serde_json::json!([prompt, model("model-a", None), model("model-b", None)]), "");
        assert!(matches!(two.default_model_spec(), Err(ModelSpecArgError::TwoModelSpecArgs { .. })));

        let stored = cap(serde_json::json!([prompt]), r#","default_model_spec":"hf:stored/model""#);
        assert_eq!(stored.default_model_spec().unwrap(), None, "a stored default is not the cap's");
    }
}
