//! A world: everything a scenario host serves the capdag command, with no
//! fabric, cartridge or network behind it.
//!
//! Its fabric is a snapshot of a real one (`scenarios/fabric/*.json`, written
//! by `capdag-tuikit world fabric` from what a published fabric holds), so
//! every cap, media type and alias a command shows is one the fabric
//! publishes. A snapshot keeps every cap and alias and only the media types
//! the command reads; its manifest names only what it holds. The rest is the
//! world's own: the cartridges bundled, installed, refused and in the
//! registry, the files in the working directory, and a script for each run
//! the world's machines make.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use capdag::fabric::alias::StoredAlias;
use capdag::{Cap, CapUrn, FabricRegistry, MediaUrn, RegistryConfig, StoredMediaDef};
use serde::{Deserialize, Serialize};

use super::script::RunScript;

/// A world, as `scenarios/worlds/<name>.json` declares it.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct World {
    /// What the world is for, in a sentence.
    pub description: String,
    /// The fabric snapshot it serves: a file of `scenarios/fabric/`.
    pub fabric: String,
    /// When given, the fabric cannot be reached, for this reason, and nothing
    /// of it is cached.
    #[serde(default)]
    pub unreachable: Option<String>,
    /// How long opening the fabric takes, in milliseconds (at speed 1): what
    /// the first command in a fresh home waits for. Nothing when it is cached.
    #[serde(default)]
    pub fabric_ms: u64,
    /// The cartridge registry the command is bound to; none for a build bound
    /// to none.
    #[serde(default)]
    pub cartridge_registry: Option<String>,
    /// The cartridges bundled with the command.
    #[serde(default)]
    pub bundled: Vec<WorldCartridge>,
    /// The cartridges installed in the per-user folder.
    #[serde(default)]
    pub installed: Vec<WorldCartridge>,
    /// Installed cartridges discovery refuses.
    #[serde(default)]
    pub refused: Vec<RefusedCartridge>,
    /// The cartridges the registry offers, to install.
    #[serde(default)]
    pub store: Vec<WorldCartridge>,
    /// The files of the working directory, by path: their text.
    #[serde(default)]
    pub files: BTreeMap<String, String>,
    /// The machine files among `files` that are there to be refused — wrong
    /// notation, a cap no fabric has. Every other machine file plans against
    /// the world's fabric snapshot.
    #[serde(default)]
    pub refused_machines: BTreeSet<String>,
    /// How each run goes, by the caps its strand runs, in order: `words >
    /// shout`, or one cap's alias.
    #[serde(default)]
    pub runs: BTreeMap<String, RunScript>,
    /// How long the cartridge registry takes to give its list, in milliseconds
    /// (at speed 1).
    #[serde(default)]
    pub registry_ms: u64,
    /// What `capdag self update` finds.
    #[serde(default)]
    pub update: Option<UpdateScript>,
    /// The cartridge projects of the working directory, by the directory
    /// `capdag dev install` is given (`.` for the working directory itself):
    /// built, with the manifest the built cartridge gives, or not built.
    #[serde(default)]
    pub dev_projects: BTreeMap<String, DevProject>,
    /// Staged cartridges that do not start when a build asks them for their
    /// caps (`capdag dev bundle-manifest`), and why. Every other staged
    /// cartridge answers with the caps the world's cartridge of that id and
    /// version provides.
    #[serde(default)]
    pub unstartable: Vec<RefusedCartridge>,
}

/// A cartridge project of a world.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum DevProject {
    /// Built: what the built cartridge says of itself when started.
    Built {
        name: String,
        version: String,
        /// Caps of the fabric it provides, by alias.
        #[serde(default)]
        caps: Vec<String>,
        /// Caps of its own, which the fabric need not have.
        #[serde(default)]
        own_caps: Vec<OwnCap>,
    },
    /// Not built: why the engine finds no cartridge to install.
    Unbuilt(String),
}

/// A cap a dev cartridge or project declares itself.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnCap {
    pub urn: String,
    pub title: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    /// What its input takes from the stream, when it is not the cap's `in=`
    /// itself: the URN of the input's stdin source.
    #[serde(default)]
    pub accepts: Option<String>,
}

impl OwnCap {
    /// The cap it declares, as the simplest cartridge declares one: its one
    /// input taken from the stream (what `accepts` names, else its `in=`),
    /// when its `in=` is not `media:void`, and its one output.
    pub fn cap(&self) -> Result<Cap, String> {
        let urn = CapUrn::from_string(&self.urn).map_err(|e| format!("{}: {e}", self.urn))?;
        let void = MediaUrn::from_string(capdag::MEDIA_VOID).expect("MEDIA_VOID is a media URN");
        let takes = urn.in_media_urn().map_err(|e| format!("{}: {e}", self.urn))?;
        let (in_spec, out_spec) = (urn.in_spec().to_string(), urn.out_spec().to_string());
        let args = if takes.is_equivalent(&void) {
            Vec::new()
        } else {
            let accepted = self.accepts.clone().unwrap_or_else(|| in_spec.clone());
            vec![serde_json::json!({
                "media_urn": in_spec, "name": "input", "required": true, "is_sequence": false,
                "streaming": false, "sources": [{ "stdin": accepted }],
            })]
        };
        serde_json::from_value(serde_json::json!({
            "urn": self.urn, "version": 0, "title": self.title, "aliases": self.aliases, "args": args,
            "outputs": [{
                "media_urn": out_spec, "name": "output", "output_description": self.title, "optional": false,
                "is_sequence": false, "streaming": false,
            }],
        }))
        .map_err(|e| format!("{}: {e}", self.urn))
    }
}

/// A cartridge of a world.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorldCartridge {
    pub id: String,
    pub version: String,
    /// The caps it provides, by alias.
    pub caps: Vec<String>,
    /// Caps of its own, which the fabric need not have: a dev cartridge's.
    #[serde(default)]
    pub own_caps: Vec<OwnCap>,
    /// A dev cartridge (`capdag dev install`), not the registry's.
    #[serde(default)]
    pub dev: bool,
    /// The registry an installed cartridge came from, when it is not the one
    /// the command is bound to.
    #[serde(default)]
    pub registry: Option<String>,
    /// The media its content adapter inspects files of, by URN.
    #[serde(default)]
    pub adapters: Vec<String>,
    /// How long installing it takes, in milliseconds at speed 1.
    #[serde(default)]
    pub install_ms: u64,
    /// How many bytes installing it downloads.
    #[serde(default)]
    pub bytes: u64,
    /// Why the registry has no build of it for this machine, when it has none.
    #[serde(default)]
    pub no_build: Option<String>,
}

/// An installed cartridge discovery refuses.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefusedCartridge {
    pub id: String,
    pub version: String,
    pub reason: String,
    /// Whether it is the registry's, built for an earlier capdag's fabric: it
    /// needs an update, and nothing else is wrong with it.
    #[serde(default)]
    pub outdated: bool,
    /// A dev cartridge (`capdag dev install`), not the registry's.
    #[serde(default)]
    pub dev: bool,
    /// How much of the disk it takes.
    #[serde(default)]
    pub bytes: u64,
}

/// What `capdag self update` finds: a release to update to, or a failure.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum UpdateScript {
    Latest { version: String },
    Fails { reason: String },
}

/// A snapshot of a published fabric: what `capdag-tuikit world fabric`
/// writes, and what a world's registry holds.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FabricSnapshot {
    /// The fabric it was taken of.
    pub anchor: String,
    /// The manifest version it was taken at.
    pub manifest_version: u32,
    pub caps: Vec<Cap>,
    pub media: Vec<StoredMediaDef>,
    pub aliases: Vec<StoredAlias>,
}

impl FabricSnapshot {
    /// A registry holding exactly this snapshot, which fetches nothing. A
    /// snapshot whose aliases or caps the registry's cache refuses is refused,
    /// saying why, and so is one that lacks the definition of a media shape
    /// one of its caps is held with: a registry would refuse that cap.
    pub fn registry(&self) -> Result<Arc<FabricRegistry>, String> {
        let registry = FabricRegistry::new_for_test_with_config_and_version(
            RegistryConfig::new().with_anchor(&self.anchor),
            self.manifest_version,
        );
        for media in &self.media {
            registry
                .insert_cached_media_def_for_test(media.clone())
                .map_err(|e| format!("the fabric snapshot's media '{}' cannot be held: {e}", media.urn))?;
            registry
                .list_media_in_manifest_for_test(&media.urn, media.version)
                .map_err(|e| format!("the fabric snapshot's media '{}' cannot be listed: {e}", media.urn))?;
        }
        registry
            .add_aliases_to_cache(self.aliases.clone())
            .map_err(|e| format!("the fabric snapshot's aliases cannot be held: {e}"))?;
        registry
            .add_caps_to_cache(self.caps.clone())
            .map_err(|e| format!("the fabric snapshot's caps cannot be held: {e}"))?;
        let mut unpublished = Vec::new();
        for cap in &self.caps {
            unpublished.extend(
                registry
                    .unpublished_shapes(cap)
                    .map_err(|e| format!("the fabric snapshot's cap '{}' cannot be read: {e}", cap.urn))?,
            );
        }
        if !unpublished.is_empty() {
            return Err(format!("the fabric snapshot lacks what its caps are held with: {}", unpublished.join("; ")));
        }
        registry.set_offline(true);
        Ok(Arc::new(registry))
    }

    /// The media types a snapshot of a manifest keeps of the `published` ones:
    /// every file type (what a file's extension is told by) and live source,
    /// every type a concrete cap's input or output ends on (what planning
    /// reads), every shape a cap is held with ([`capdag::held_with_shapes`],
    /// the rule a registry holds a cap by, abstract caps and concrete alike,
    /// the universal type `media:` among them), and every published type an
    /// alias names. A cap held with a shape the manifest does not publish is
    /// refused, saying which.
    pub fn media_to_keep(
        caps: &[Cap],
        aliases: &[StoredAlias],
        published: &[MediaUrn],
        manifest_version: u32,
    ) -> Result<BTreeSet<String>, String> {
        let in_manifest: BTreeSet<String> = published.iter().map(|urn| urn.to_string()).collect();
        // The universal type `media:` ends no plan: every type conforms to it.
        // It is kept only as what a cap is held with.
        let bookends: Vec<MediaUrn> = published.iter().filter(|urn| !urn.is_top()).cloned().collect();
        let mut keep: BTreeSet<String> = bookends
            .iter()
            .filter(|urn| urn.get_tag("ext").is_some() || urn.is_live_feed())
            .map(|urn| urn.to_string())
            .collect();
        let mut unpublished = Vec::new();
        for cap in caps {
            if !cap.is_abstract {
                for node in [cap.urn.in_media_urn(), cap.urn.out_media_urn()] {
                    let node = node.map_err(|e| format!("{}: {e}", cap.urn))?;
                    if let Some(shapes) = node.ends_on(&bookends) {
                        keep.extend(shapes.iter().map(|shape| shape.to_string()));
                    }
                }
            }
            for shape in capdag::held_with_shapes(cap).map_err(|e| format!("{}: {e}", cap.urn))? {
                if in_manifest.contains(&shape) {
                    keep.insert(shape);
                } else {
                    unpublished.push(format!("cap '{}' is held with media '{shape}', which manifest v{manifest_version} does not publish", cap.urn));
                }
            }
        }
        if !unpublished.is_empty() {
            return Err(unpublished.join("; "));
        }
        for alias in aliases {
            match capdag::classify_alias_target(&alias.target) {
                Some(capdag::AliasTargetKind::Media) => {
                    let urn = MediaUrn::from_string(&alias.target).map_err(|e| format!("{}: {e}", alias.target))?.to_string();
                    if in_manifest.contains(&urn) {
                        keep.insert(urn);
                    }
                }
                Some(capdag::AliasTargetKind::Cap) => {}
                None => return Err(format!("the alias '{}' names '{}', no cap or media URN", alias.name, alias.target)),
            }
        }
        Ok(keep)
    }

    /// The cap of alias `alias`.
    pub fn cap(&self, alias: &str) -> Option<&Cap> {
        let target = self.aliases.iter().find(|stored| stored.name == alias).map(|stored| stored.target.as_str());
        self.caps
            .iter()
            .find(|cap| cap.aliases.iter().any(|a| a == alias) || Some(cap.urn.to_string().as_str()) == target)
    }
}

/// The scenarios: worlds, their fabric snapshots, and journeys, under one
/// folder.
#[derive(Debug, Clone)]
pub struct Scenarios {
    pub dir: PathBuf,
}

impl Scenarios {
    /// The scenarios kept beside this crate's sources.
    pub fn bundled() -> Self {
        Self { dir: Path::new(env!("CARGO_MANIFEST_DIR")).join("scenarios") }
    }

    pub fn at(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// The names of the worlds, in order.
    pub fn worlds(&self) -> Result<Vec<String>, String> {
        names_in(&self.dir.join("worlds"))
    }

    /// The world `name`.
    pub fn world(&self, name: &str) -> Result<World, String> {
        let path = self.dir.join("worlds").join(format!("{name}.json"));
        let text = std::fs::read_to_string(&path).map_err(|e| {
            let known = self.worlds().map(|names| names.join(", ")).unwrap_or_default();
            format!("there is no world '{name}' ({}: {e}); the worlds are {known}", path.display())
        })?;
        serde_json::from_str(&text).map_err(|e| format!("the world '{name}' ({}) is not valid: {e}", path.display()))
    }

    /// The fabric snapshot `file`.
    pub fn fabric(&self, file: &str) -> Result<FabricSnapshot, String> {
        let path = self.dir.join("fabric").join(file);
        let text = std::fs::read_to_string(&path)
            .map_err(|e| format!("the fabric snapshot {} could not be read: {e}", path.display()))?;
        serde_json::from_str(&text).map_err(|e| format!("the fabric snapshot {} is not valid: {e}", path.display()))
    }
}

/// The names of the `.json` files in `dir`, without the extension, in order.
pub fn names_in(dir: &Path) -> Result<Vec<String>, String> {
    let entries = std::fs::read_dir(dir).map_err(|e| format!("{} could not be read: {e}", dir.display()))?;
    let mut names: Vec<String> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let path = entry.path();
            (path.extension().and_then(|e| e.to_str()) == Some("json"))
                .then(|| path.file_stem().map(|stem| stem.to_string_lossy().into_owned()))
                .flatten()
        })
        .collect();
    names.sort();
    Ok(names)
}

impl World {
    /// Write the world's files into `dir`, the working directory of its runs.
    pub fn write_files(&self, dir: &Path) -> Result<(), String> {
        for (path, text) in &self.files {
            let file = dir.join(path);
            if let Some(parent) = file.parent() {
                std::fs::create_dir_all(parent).map_err(|e| format!("{} could not be made: {e}", parent.display()))?;
            }
            std::fs::write(&file, text).map_err(|e| format!("{} could not be written: {e}", file.display()))?;
        }
        Ok(())
    }
}
