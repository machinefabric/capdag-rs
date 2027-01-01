//! CartridgeJson — install-context metadata for installed cartridges.
//!
//! Every installed cartridge version directory contains a `cartridge.json` file
//! that records how the cartridge was installed and where its entry point is.
//! This is analogous to `provenance.json` for run artifacts.
//!
//! Layout:
//! ```text
//! cartridges/{name}/{version}/
//!   cartridge.json       ← this file
//!   <entry_point_binary>
//!   <supporting_files>
//! ```

use crate::bifaci::cartridge_repo::CartridgeChannel;
use crate::bifaci::charter::RegistryFolder;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// The name of the install record in every installed version's folder.
pub const CARTRIDGE_JSON_FILENAME: &str = "cartridge.json";

/// How a cartridge was installed. Pure metadata — not consulted for
/// any host or engine routing decision. Kept around so downstream
/// telemetry / audit / inventory tooling can record install
/// provenance without growing a parallel data structure.
///
/// Exactly ONE value is semantic: `bundle` selects the
/// bundled-cartridge integrity path at discovery. Every other value is
/// provenance telemetry, and the vocabulary GROWS as installers do — so an
/// unrecognized spelling is preserved verbatim (`Other`) and round-trips,
/// never failing the cartridge.json parse. A telemetry hint that could
/// invalidate an otherwise-sound install would make every vocabulary
/// addition brick older hosts against newer installers' records: that is
/// the cascade this type exists to prevent, and it is why unknown values
/// are representable rather than rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CartridgeInstallSource {
    /// Pulled from a remote cartridge registry (a workspace cartridge install from a registry).
    Registry,
    /// Built locally from the developer's source tree (a workspace cartridge install with no registry).
    Dev,
    /// Shipped pre-installed under the engine's `bundled-cartridges/` tree at app build time.
    /// The ONE semantic value: selects the bundled-integrity check at discovery.
    Bundle,
    /// Written by the macOS .pkg installer's release path.
    /// Distinct from `Bundle` (engine-bundled cartridges) and
    /// `Registry` (remote-pulled).
    AppInstaller,
    /// A provenance spelling this build does not know. Preserved verbatim so
    /// the record round-trips and the UI can still show where the install
    /// came from; carries no semantics.
    Other(String),
}

impl CartridgeInstallSource {
    /// The wire spelling (snake_case for the named variants; `Other`
    /// verbatim).
    pub fn as_wire(&self) -> &str {
        match self {
            CartridgeInstallSource::Registry => "registry",
            CartridgeInstallSource::Dev => "dev",
            CartridgeInstallSource::Bundle => "bundle",
            CartridgeInstallSource::AppInstaller => "app_installer",
            CartridgeInstallSource::Other(raw) => raw,
        }
    }

    fn from_wire(raw: String) -> Self {
        match raw.as_str() {
            "registry" => CartridgeInstallSource::Registry,
            "dev" => CartridgeInstallSource::Dev,
            "bundle" => CartridgeInstallSource::Bundle,
            "app_installer" => CartridgeInstallSource::AppInstaller,
            _ => CartridgeInstallSource::Other(raw),
        }
    }
}

impl Serialize for CartridgeInstallSource {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_wire())
    }
}

impl<'de> Deserialize<'de> for CartridgeInstallSource {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(CartridgeInstallSource::from_wire(String::deserialize(deserializer)?))
    }
}

/// Install-context metadata stored in `cartridge.json` inside each cartridge
/// version directory.
///
/// Identity tuple: `(registry_url, channel, name, version)`. A `v1.0.0`
/// of cartridge X published to two different registries are two
/// distinct installs that coexist on disk under different top-level
/// folders. Dev cartridges (built locally without a registry URL)
/// carry `registry_url == None` and live exclusively under the
/// reserved `dev/` folder.
///
/// All four identity fields are required-but-`registry_url` may be
/// null. A missing `registry_url` field in the JSON is a parse error
/// (forces the new schema across every install path); only `null`
/// means dev. The `Deserialize` impl is manual to enforce this
/// stricter "key must be present, value may be null" contract —
/// stock serde collapses absent and explicit-null for `Option<T>`.
#[derive(Debug, Clone, Serialize)]
pub struct CartridgeJson {
    /// Cartridge name (e.g., "pdfcartridge").
    pub name: String,
    /// Version string (e.g., "0.168.411").
    pub version: String,
    /// Distribution channel. The .pkg installer (pkg.sh) writes this
    /// based on which channel was passed at publish time. Required —
    /// no default; reading a cartridge.json without `channel` is a
    /// publish-pipeline bug we want to surface.
    pub channel: CartridgeChannel,
    /// The anchor of the registry the cartridge was published from,
    /// byte-for-byte as its charter states it. `None` ⇔ dev install (the
    /// cartridge was built locally and installed without a registry). The
    /// top-level folder it lives under is `dev` or the registry's charter
    /// slug; the host holds this field to the charter stored in that folder
    /// at scan time.
    ///
    /// The field is required-but-nullable: missing `registry_url` in
    /// the JSON is a parse error so an old-schema cartridge.json
    /// surfaces immediately. Only `null` means dev.
    pub registry_url: Option<String>,
    /// Relative path from the version directory to the executable entry point.
    /// For single-binary cartridges this is just the binary filename.
    /// For directory cartridges it may be a nested path.
    pub entry: String,
    /// RFC3339 timestamp of when the cartridge was installed.
    pub installed_at: String,
    /// Optional install-provenance hint. **Not consulted for any
    /// routing or attachment decision** — the dev-vs-not-dev signal
    /// the host actually uses is `registry_url` (null ⇔ dev). This
    /// field is kept around as opaque metadata for future telemetry
    /// or audit tooling. May be omitted entirely from on-disk
    /// `cartridge.json` files; absence is not a parse error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installed_from: Option<CartridgeInstallSource>,
    /// URL the package was downloaded from (empty for dev/bundle installs).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source_url: String,
    /// SHA256 hash of the original package (tarball or binary).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub package_sha256: String,
    /// Size in bytes of the original package.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub package_size: u64,
    /// Fabric registry manifest version this cartridge was built against.
    ///
    /// 0 (the default for absent / legacy cartridge.json files) means
    /// the cartridge predates the fabric registry's versioning protocol
    /// and only understands the frozen flat-path v0 registry layout.
    /// >= 1 means the cartridge was built against manifest version N
    /// of the fabric registry and resolves URNs via the versioned-path
    /// layout strictly pinned at N.
    ///
    /// The host engine pins to its own baked-in `FABRIC_MANIFEST_VERSION`
    /// at build time and only attaches cartridges whose `fabric_manifest_version`
    /// equals its own. A mismatch surfaces the cartridge as
    /// "discovered but incompatible" without loading it.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub fabric_manifest_version: u32,
    /// The interpreter that runs a script entry, as an absolute path.
    ///
    /// `capdag dev install` records it for a script cartridge: the
    /// interpreter of the project's own venv (`.venv`), else the one PATH
    /// held when it read the cartridge's manifest. It is the interpreter that
    /// has the cartridge's runtime installed, so every host starts the entry
    /// under it ([`crate::bifaci::launch::launcher`]), from any shell and
    /// under any app. Only a dev install records one; absent means the entry
    /// is a program itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interpreter: Option<String>,
}

fn is_zero(v: &u64) -> bool {
    *v == 0
}

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

/// Render `installed_at` for a cartridge being installed right now.
///
/// The field is declared RFC3339 and every reader (and every fixture) treats
/// it as one, so every producer goes through this one function — a bare epoch
/// count with a `Z` stuck on the end parses as neither a number nor a
/// timestamp, and would leave the field readable only by a human who already
/// knew what it was.
///
/// Implemented against `SystemTime` rather than a date crate: this is the only
/// place capdag formats a calendar date, and a dependency for it would be paid
/// by every consumer of the library.
pub fn install_timestamp_now() -> String {
    use std::time::SystemTime;
    let secs = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .expect("system clock before the Unix epoch")
        .as_secs();
    format_rfc3339_utc(secs)
}

/// Format Unix seconds as `YYYY-MM-DDTHH:MM:SSZ`.
///
/// Uses Howard Hinnant's `civil_from_days`, which is exact for the whole
/// proleptic Gregorian calendar — no leap-year special-casing to get wrong.
pub(crate) fn format_rfc3339_utc(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let time_of_day = secs % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        year,
        month,
        day,
        time_of_day / 3600,
        (time_of_day % 3600) / 60,
        time_of_day % 60
    )
}

/// Days since 1970-01-01 → (year, month, day), civil Gregorian.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11], March-based
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12]
    (if m <= 2 { y + 1 } else { y }, m, d)
}

impl<'de> Deserialize<'de> for CartridgeJson {
    /// Manual deserializer that enforces "required-but-nullable" for
    /// `registry_url` — the JSON key MUST be present (otherwise parse
    /// fails); the value MAY be null (dev install) or a string
    /// (registry install). Stock `derive(Deserialize)` would treat
    /// missing-key and explicit-null identically for `Option<T>`,
    /// silently accepting old-schema files. Going through
    /// `serde_json::Value` once lets us check key presence directly.
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::Error as _;

        let value = serde_json::Value::deserialize(deserializer)?;
        let obj = value
            .as_object()
            .ok_or_else(|| D::Error::custom("cartridge.json must be a JSON object"))?;
        if !obj.contains_key("registry_url") {
            return Err(D::Error::missing_field("registry_url"));
        }

        // Re-deserialize via a derive-like inner type. Mirroring the
        // public struct's fields keeps the field defaults and
        // skip_serializing_if on the public type while letting us
        // do the upstream key-presence check first.
        #[derive(Deserialize)]
        struct CartridgeJsonInner {
            name: String,
            version: String,
            channel: CartridgeChannel,
            registry_url: Option<String>,
            entry: String,
            installed_at: String,
            #[serde(default)]
            installed_from: Option<CartridgeInstallSource>,
            #[serde(default)]
            source_url: String,
            #[serde(default)]
            package_sha256: String,
            #[serde(default)]
            package_size: u64,
            #[serde(default)]
            fabric_manifest_version: u32,
            #[serde(default)]
            interpreter: Option<String>,
        }
        let inner =
            serde_json::from_value::<CartridgeJsonInner>(value).map_err(D::Error::custom)?;
        Ok(CartridgeJson {
            name: inner.name,
            version: inner.version,
            channel: inner.channel,
            registry_url: inner.registry_url,
            entry: inner.entry,
            installed_at: inner.installed_at,
            installed_from: inner.installed_from,
            source_url: inner.source_url,
            package_sha256: inner.package_sha256,
            package_size: inner.package_size,
            fabric_manifest_version: inner.fabric_manifest_version,
            interpreter: inner.interpreter,
        })
    }
}

/// Errors when reading or validating a `cartridge.json`.
#[derive(Debug, thiserror::Error)]
pub enum CartridgeJsonError {
    #[error("cartridge.json not found at {0}")]
    NotFound(PathBuf),
    #[error("failed to read cartridge.json at {path}: {source}")]
    ReadFailed {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("invalid cartridge.json at {path}: {source}")]
    InvalidJson {
        path: PathBuf,
        source: serde_json::Error,
    },
    #[error("cartridge.json at {path}: entry point '{entry}' does not exist")]
    EntryPointMissing { path: PathBuf, entry: String },
    #[error("cartridge.json at {path}: entry point '{entry}' is not executable")]
    EntryPointNotExecutable { path: PathBuf, entry: String },
    #[error("cartridge.json at {path}: entry path '{entry}' escapes version directory")]
    EntryPathEscape { path: PathBuf, entry: String },
    /// `interpreter` is recorded by a dev install alone: a published
    /// cartridge's entry is what its registry signed, and runs as itself.
    #[error(
        "cartridge.json at {path}: interpreter '{interpreter}' is recorded, but only a dev install \
         records one, and this one names the registry {registry_url}"
    )]
    InterpreterNotDev { path: PathBuf, interpreter: String, registry_url: String },
    #[error("cartridge.json at {path}: interpreter '{interpreter}' is not an absolute path")]
    InterpreterNotAbsolute { path: PathBuf, interpreter: String },
    #[error(
        "cartridge.json at {path}: interpreter '{interpreter}' does not exist; run \
         `capdag dev install` in the project again"
    )]
    InterpreterMissing { path: PathBuf, interpreter: String },
    #[error("failed to write cartridge.json at {path}: {source}")]
    WriteFailed {
        path: PathBuf,
        source: std::io::Error,
    },
    /// The cartridge's `registry_url` is not the anchor of the folder it
    /// sits in. This is the charter rule: the top-level folder's charter (or
    /// `dev`), the provenance's `registry_url`, and the cartridge's own HELLO
    /// manifest must all name one registry. A failure here means the
    /// cartridge was copied between registries by hand or the installer is
    /// buggy — either way the engine refuses to attach it.
    #[error(
        "cartridge.json at {path}: registry_url={registry_url:?}, but it sits in the folder \
         '{folder}', which holds {folder_registry}"
    )]
    RegistryFolderMismatch {
        path: PathBuf,
        registry_url: Option<String>,
        folder: String,
        /// What the folder holds, in words: the anchor its charter states, or
        /// that it is the dev folder.
        folder_registry: String,
    },
}

impl CartridgeJson {
    /// Where the cartridge in `version_dir` says it was installed from, with
    /// nothing else of it judged; `None` when it says nothing that reads.
    pub fn installed_from_in(version_dir: &Path) -> Option<CartridgeInstallSource> {
        let contents = std::fs::read_to_string(version_dir.join(CARTRIDGE_JSON_FILENAME)).ok()?;
        serde_json::from_str::<CartridgeJson>(&contents).ok()?.installed_from
    }

    /// Read and validate a `cartridge.json` from a version directory.
    ///
    /// `folder` is the top-level folder the host reached the version
    /// directory through, already opened — `dev`, or a registry whose stored
    /// charter verified. Passing it in enforces the charter rule (folder ⇔
    /// provenance `registry_url` ⇔ cartridge HELLO manifest's `registry_url`)
    /// inside the parser instead of leaving it to every caller to remember.
    ///
    /// Validates:
    /// - File exists and is valid JSON
    /// - Entry point path does not escape the version directory
    /// - Entry point binary exists and is executable
    /// - `registry_url` is the folder's anchor, or null in `dev` (the HELLO
    ///   manifest comparison is checked by the host once the cartridge
    ///   process responds, since that data isn't on disk).
    pub fn read_from_dir(
        version_dir: &Path,
        folder: &RegistryFolder,
    ) -> Result<Self, CartridgeJsonError> {
        let json_path = version_dir.join(CARTRIDGE_JSON_FILENAME);

        if !json_path.exists() {
            return Err(CartridgeJsonError::NotFound(json_path));
        }

        let contents =
            std::fs::read_to_string(&json_path).map_err(|e| CartridgeJsonError::ReadFailed {
                path: json_path.clone(),
                source: e,
            })?;

        let cartridge_json: CartridgeJson =
            serde_json::from_str(&contents).map_err(|e| CartridgeJsonError::InvalidJson {
                path: json_path.clone(),
                source: e,
            })?;

        // The charter rule (places 1 + 2): the cartridge records exactly the
        // anchor its folder's charter states, or no registry in `dev`. Any
        // other pairing — a null registry_url in a registry's folder, a URL
        // in `dev`, or another registry's anchor — is an installer bug or a
        // tampered tree.
        if cartridge_json.registry_url.as_deref() != folder.anchor() {
            return Err(CartridgeJsonError::RegistryFolderMismatch {
                path: json_path,
                registry_url: cartridge_json.registry_url.clone(),
                folder: folder.slug().to_string(),
                folder_registry: match folder.anchor() {
                    Some(anchor) => format!("the registry chartered for {anchor}"),
                    None => "the cartridges built with no registry".to_string(),
                },
            });
        }

        if let Some(interpreter) = &cartridge_json.interpreter {
            if let Some(registry_url) = &cartridge_json.registry_url {
                return Err(CartridgeJsonError::InterpreterNotDev {
                    path: json_path,
                    interpreter: interpreter.clone(),
                    registry_url: registry_url.clone(),
                });
            }
            if !Path::new(interpreter).is_absolute() {
                return Err(CartridgeJsonError::InterpreterNotAbsolute {
                    path: json_path,
                    interpreter: interpreter.clone(),
                });
            }
            if !Path::new(interpreter).is_file() {
                return Err(CartridgeJsonError::InterpreterMissing {
                    path: json_path,
                    interpreter: interpreter.clone(),
                });
            }
        }

        // Validate entry point exists
        let entry_path = version_dir.join(&cartridge_json.entry);
        if !entry_path.exists() {
            return Err(CartridgeJsonError::EntryPointMissing {
                path: json_path,
                entry: cartridge_json.entry,
            });
        }

        // Validate entry path does not escape version directory
        let canonical_dir = version_dir
            .canonicalize()
            .unwrap_or_else(|_| version_dir.to_path_buf());
        let canonical_entry = entry_path
            .canonicalize()
            .unwrap_or_else(|_| entry_path.clone());

        if !canonical_entry.starts_with(&canonical_dir) {
            return Err(CartridgeJsonError::EntryPathEscape {
                path: json_path,
                entry: cartridge_json.entry,
            });
        }

        // Validate entry point is executable
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let meta =
                std::fs::metadata(&entry_path).map_err(|e| CartridgeJsonError::ReadFailed {
                    path: json_path.clone(),
                    source: e,
                })?;
            if meta.permissions().mode() & 0o111 == 0 {
                return Err(CartridgeJsonError::EntryPointNotExecutable {
                    path: json_path,
                    entry: cartridge_json.entry,
                });
            }
        }

        Ok(cartridge_json)
    }

    /// Returns true when this cartridge was installed as a dev build
    /// (no registry URL). Convenience for hosts that need to gate
    /// dev-only behavior — the folder it sits in is held to it by
    /// [`read_from_dir`](Self::read_from_dir); this method only reports the
    /// provenance side.
    pub fn is_dev_install(&self) -> bool {
        self.registry_url.is_none()
    }

    /// Resolve the absolute path to the entry point binary.
    pub fn resolve_entry_point(&self, version_dir: &Path) -> PathBuf {
        version_dir.join(&self.entry)
    }

    /// The interpreter the entry runs under, when the install recorded one.
    pub fn interpreter_path(&self) -> Option<PathBuf> {
        self.interpreter.as_ref().map(PathBuf::from)
    }

    /// Write this `cartridge.json` to a version directory.
    pub fn write_to_dir(&self, version_dir: &Path) -> Result<(), CartridgeJsonError> {
        let json_path = version_dir.join(CARTRIDGE_JSON_FILENAME);
        let contents =
            serde_json::to_string_pretty(self).expect("CartridgeJson serialization cannot fail");
        std::fs::write(&json_path, contents.as_bytes()).map_err(|e| {
            CartridgeJsonError::WriteFailed {
                path: json_path,
                source: e,
            }
        })
    }
}

/// Compute a deterministic SHA256 hash of a directory tree.
///
/// Walks all files in the directory recursively, sorts them by relative path,
/// then hashes each file's relative path (UTF-8 bytes) followed by its contents.
/// This produces a stable identity hash regardless of filesystem ordering.
/// Files are read in pieces: none is held in memory whole, however large.
///
/// Symbolic links are followed (their targets are hashed, not the links).
/// `cartridge.json` itself is excluded from the hash — it contains install-time
/// metadata (like `installed_at`) that changes between installs of the same content.
pub fn hash_cartridge_directory(dir: &Path) -> Result<String, std::io::Error> {
    use sha2::{Digest, Sha256};

    let mut files: Vec<(String, PathBuf)> = Vec::new();
    collect_files(dir, dir, &mut files)?;
    files.sort_by(|a, b| a.0.cmp(&b.0));

    let mut hasher = Sha256::new();
    for (relative_path, full_path) in &files {
        hasher.update(relative_path.as_bytes());
        std::io::copy(&mut std::fs::File::open(full_path)?, &mut hasher)?;
    }

    Ok(format!("{:x}", hasher.finalize()))
}

/// Recursively collect all files in a directory with their relative paths.
fn collect_files(
    base: &Path,
    current: &Path,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<(), std::io::Error> {
    for entry in std::fs::read_dir(current)? {
        let entry = entry?;
        let path = entry.path();
        let file_type = entry.file_type()?;

        if file_type.is_dir() {
            collect_files(base, &path, out)?;
        } else if file_type.is_file() || file_type.is_symlink() {
            let relative = path
                .strip_prefix(base)
                .expect("BUG: path must be under base");
            let relative_str = relative.to_string_lossy().to_string();

            // Exclude cartridge.json from identity hash — it contains
            // install-time metadata that varies between installs of identical content.
            if relative_str == CARTRIDGE_JSON_FILENAME {
                continue;
            }

            out.push((relative_str, path));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bifaci::trust::{RegistryKind, CHARTER_FORMAT, FABRIC_FIELD};
    use mg_srel::{Charter, VerifiedCharter};
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    const TEST_REGISTRY: &str = "https://cartridges.machinefabric.com";

    /// A registry folder as discovery hands it over: opened through a charter.
    /// `read_from_dir` reads only the anchor and the slug from it — the
    /// charter's signature is the opener's business, verified before this
    /// point — so an unsigned one stands in here.
    fn chartered_folder(anchor: &str, slug: &str) -> RegistryFolder {
        RegistryFolder::Chartered(VerifiedCharter {
            charter: Charter {
                format: CHARTER_FORMAT.to_string(),
                anchor: anchor.to_string(),
                kind: RegistryKind::Cartridges.wire_name().to_string(),
                slug: slug.to_string(),
                environment: "prod".to_string(),
                experiment: None,
                locations: [("manifest".to_string(), format!("{anchor}/v{{registry_version}}/manifest"))]
                    .into_iter()
                    .collect(),
                fields: [(FABRIC_FIELD.to_string(), Some("https://fabric.capdag.com".to_string()))]
                    .into_iter()
                    .collect(),
                issued_at: 0,
                not_after: None,
            },
            body: Vec::new(),
            envelope: Vec::new(),
        })
    }

    fn registry_folder() -> RegistryFolder {
        chartered_folder(TEST_REGISTRY, "cartridges.machinefabric.com")
    }

    // TEST1243: Cartridge JSON round-trips through serde without losing required fields.
    #[test]
    fn test1243_roundtrip_serialize_deserialize() {
        let cj = CartridgeJson {
            name: "pdfcartridge".to_string(),
            version: "0.168.411".to_string(),
            entry: "pdfcartridge".to_string(),
            installed_at: "2026-04-12T10:00:00Z".to_string(),
            installed_from: Some(CartridgeInstallSource::Registry),
            channel: CartridgeChannel::Release,
            registry_url: Some(TEST_REGISTRY.to_string()),
            source_url:
                "https://cartridges.machinefabric.com/release/pdfcartridge/0.168.411/pdfcartridge-0.168.411.pkg"
                    .to_string(),
            package_sha256: "abc123".to_string(),
            package_size: 12345,
            fabric_manifest_version: 0,
            interpreter: None,
        };

        let json = serde_json::to_string_pretty(&cj).unwrap();
        let parsed: CartridgeJson = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.name, "pdfcartridge");
        assert_eq!(parsed.version, "0.168.411");
        assert_eq!(parsed.entry, "pdfcartridge");
        assert_eq!(
            parsed.installed_from,
            Some(CartridgeInstallSource::Registry)
        );
        assert_eq!(parsed.channel, CartridgeChannel::Release);
        assert_eq!(parsed.registry_url.as_deref(), Some(TEST_REGISTRY));
    }

    // TEST1506: Channel round-trips correctly. A nightly cartridge.json
    // must deserialize back to the Nightly variant — channels are
    // independent namespaces, conflating them would be a real bug.
    #[test]
    fn test1506_channel_roundtrip_nightly() {
        let cj = CartridgeJson {
            name: "pdfcartridge".to_string(),
            version: "0.168.411".to_string(),
            entry: "pdfcartridge".to_string(),
            installed_at: "2026-04-12T10:00:00Z".to_string(),
            installed_from: Some(CartridgeInstallSource::Registry),
            channel: CartridgeChannel::Nightly,
            registry_url: Some(TEST_REGISTRY.to_string()),
            source_url: "https://cartridges.machinefabric.com/nightly/pdfcartridge/0.168.411/pdfcartridge-0.168.411.pkg".to_string(),
            package_sha256: "abc123".to_string(),
            package_size: 12345,
            fabric_manifest_version: 0,
            interpreter: None,
        };
        let json = serde_json::to_string(&cj).unwrap();
        // Wire form is lowercase (matches CartridgeChannel's
        // serde rename_all = "lowercase"). Verify the literal is in
        // there so the .pkg installer's jq output is compatible.
        assert!(
            json.contains("\"channel\":\"nightly\""),
            "expected channel='nightly' in serialized form, got: {}",
            json
        );
        let parsed: CartridgeJson = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.channel, CartridgeChannel::Nightly);
    }

    // TEST1507: Reading a cartridge.json without `channel` is a hard
    // error. We never assume a default — that would let an
    // unrecognized install silently masquerade as release.
    #[test]
    fn test1507_missing_channel_fails_to_parse() {
        let json = r#"{
            "name": "pdfcartridge",
            "version": "0.168.411",
            "entry": "pdfcartridge",
            "installed_at": "2026-04-12T10:00:00Z",
            "installed_from": "registry",
            "registry_url": null
        }"#;
        let result: Result<CartridgeJson, _> = serde_json::from_str(json);
        assert!(
            result.is_err(),
            "cartridge.json without `channel` must fail to parse, got: {:?}",
            result
        );
    }

    // TEST1508: Reading a cartridge.json without `registry_url` is a
    // hard error too. The field is required-but-nullable; absence
    // means the file was written by a pre-registry-aware installer
    // and we can't tell whether it was meant to be dev or registry —
    // both cases fail the three-place check, so we surface the
    // schema gap immediately.
    #[test]
    fn test1508_missing_registry_url_fails_to_parse() {
        let json = r#"{
            "name": "pdfcartridge",
            "version": "0.168.411",
            "channel": "nightly",
            "entry": "pdfcartridge",
            "installed_at": "2026-04-12T10:00:00Z",
            "installed_from": "registry"
        }"#;
        let result: Result<CartridgeJson, _> = serde_json::from_str(json);
        assert!(
            result.is_err(),
            "cartridge.json without `registry_url` must fail to parse, got: {:?}",
            result
        );
    }

    // TEST1244: Dev-installed cartridge metadata omits registry-only package fields when serialized.
    #[test]
    fn test1244_dev_install_omits_optional_fields() {
        let cj = CartridgeJson {
            name: "testcartridge".to_string(),
            version: "0.1.0".to_string(),
            entry: "testcartridge".to_string(),
            installed_at: "2026-04-12T10:00:00Z".to_string(),
            installed_from: Some(CartridgeInstallSource::Dev),
            channel: CartridgeChannel::Nightly,
            registry_url: None,
            source_url: String::new(),
            package_sha256: String::new(),
            package_size: 0,
            fabric_manifest_version: 0,
            interpreter: None,
        };

        let json = serde_json::to_string(&cj).unwrap();
        assert!(!json.contains("source_url"));
        assert!(!json.contains("package_sha256"));
        assert!(!json.contains("package_size"));
        // `registry_url` MUST be present-and-null on the wire even
        // for dev installs — its absence triggers a parse error
        // (test1243d) so a downstream reader can't accidentally
        // treat a missing field as "dev".
        assert!(
            json.contains("\"registry_url\":null"),
            "dev install must serialize registry_url=null explicitly, got: {}",
            json
        );
    }

    // TEST1513: `installed_from` is opaque optional metadata. A
    // cartridge.json that omits the field MUST parse cleanly with
    // `installed_from == None`, and a CartridgeJson with
    // `installed_from == None` MUST NOT emit the key on serialize.
    // Pins the new contract that nothing in the host or engine
    // branches on this field — it's audit/telemetry hint only and
    // the absence-vs-Some distinction must round-trip.
    #[test]
    fn test1513_installed_from_optional_round_trip() {
        // Parse: missing key → None.
        let json_without = r#"{
            "name": "pdfcartridge",
            "version": "0.168.411",
            "channel": "nightly",
            "registry_url": null,
            "entry": "pdfcartridge",
            "installed_at": "2026-04-12T10:00:00Z"
        }"#;
        let parsed: CartridgeJson = serde_json::from_str(json_without)
            .expect("cartridge.json without installed_from must parse");
        assert!(
            parsed.installed_from.is_none(),
            "missing installed_from must deserialize to None, got: {:?}",
            parsed.installed_from
        );

        // Serialize: None must NOT emit the key. Without
        // `skip_serializing_if = "Option::is_none"` we'd write
        // `"installed_from":null`, which would re-introduce a
        // distinction between absent-and-null on the wire that
        // nothing in the codebase cares about and that downstream
        // tooling could misread.
        let cj = CartridgeJson {
            name: "x".to_string(),
            version: "0.1.0".to_string(),
            channel: CartridgeChannel::Nightly,
            registry_url: None,
            entry: "x".to_string(),
            installed_at: "2026-01-01T00:00:00Z".to_string(),
            installed_from: None,
            source_url: String::new(),
            package_sha256: String::new(),
            package_size: 0,
            fabric_manifest_version: 0,
            interpreter: None,
        };
        let serialized = serde_json::to_string(&cj).unwrap();
        assert!(
            !serialized.contains("installed_from"),
            "None installed_from must not appear in JSON, got: {}",
            serialized
        );

        // Round-trip: Some(variant) → JSON → Some(same variant).
        let cj_some = CartridgeJson {
            installed_from: Some(CartridgeInstallSource::Bundle),
            ..cj
        };
        let s2 = serde_json::to_string(&cj_some).unwrap();
        let p2: CartridgeJson = serde_json::from_str(&s2).unwrap();
        assert_eq!(p2.installed_from, Some(CartridgeInstallSource::Bundle));
    }

    // TEST1514: the provenance vocabulary grows with installers. A workspace
    // build install parses to its named variant; a spelling this build does
    // not know parses to `Other`, round-trips VERBATIM, and is not `Bundle`
    // (the one semantic value) — an unknown telemetry hint can never fail
    // the cartridge.json parse and take the cartridge (or, through roster
    // admission, the whole relay) down with it.
    #[test]
    fn test1514_install_source_vocabulary_tolerance() {
        let base = r#"{
            "name": "candlecartridge",
            "version": "1.227.800",
            "channel": "nightly",
            "registry_url": "https://cartridges-staging.machinefabric.com/v1/manifest",
            "entry": "candlecartridge",
            "installed_at": "2026-08-14T22:26:59Z",
            "installed_from": "VALUE",
            "fabric_manifest_version": 4
        }"#;

        // A drifted installer's spelling is tolerated but NOT blessed: the
        // protocol's vocabulary is registry/dev/bundle/app_installer, and a
        // writer's mistake never becomes a named case. "build" parses like
        // any other unknown — preserved verbatim.
        let built: CartridgeJson =
            serde_json::from_str(&base.replace("VALUE", "build")).expect("build parses");
        assert_eq!(
            built.installed_from,
            Some(CartridgeInstallSource::Other("build".to_string()))
        );

        // An unknown spelling parses, is preserved verbatim, and round-trips.
        let unknown: CartridgeJson = serde_json::from_str(&base.replace("VALUE", "quantum_courier"))
            .expect("an unknown provenance spelling must never fail the parse");
        assert_eq!(
            unknown.installed_from,
            Some(CartridgeInstallSource::Other("quantum_courier".to_string()))
        );
        assert_ne!(unknown.installed_from, Some(CartridgeInstallSource::Bundle));
        let rewritten = serde_json::to_string(&unknown).unwrap();
        assert!(
            rewritten.contains("\"installed_from\":\"quantum_courier\""),
            "unknown spellings round-trip verbatim, got: {rewritten}"
        );
    }

    // TEST1245: Reading cartridge metadata fails when the declared entry binary is missing.
    #[test]
    fn test1245_read_from_dir_validates_entry_exists() {
        let dir = tempfile::tempdir().unwrap();
        let cj = CartridgeJson {
            name: "test".to_string(),
            version: "1.0".to_string(),
            entry: "nonexistent_binary".to_string(),
            installed_at: "2026-04-12T10:00:00Z".to_string(),
            installed_from: Some(CartridgeInstallSource::Dev),
            channel: CartridgeChannel::Nightly,
            registry_url: None,
            source_url: String::new(),
            package_sha256: String::new(),
            package_size: 0,
            fabric_manifest_version: 0,
            interpreter: None,
        };
        let json = serde_json::to_string_pretty(&cj).unwrap();
        std::fs::write(dir.path().join("cartridge.json"), &json).unwrap();

        let err = CartridgeJson::read_from_dir(dir.path(), &RegistryFolder::Dev).unwrap_err();
        assert!(matches!(err, CartridgeJsonError::EntryPointMissing { .. }));
    }

    // TEST1246: Cartridge entry points cannot escape the cartridge directory with relative paths.
    #[test]
    #[cfg(unix)]
    fn test1246_read_from_dir_rejects_path_escape() {
        let dir = tempfile::tempdir().unwrap();

        // Create a binary outside the version dir
        let outside = dir.path().parent().unwrap().join("escaped_binary");
        std::fs::write(&outside, b"#!/bin/sh").unwrap();
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o755)).unwrap();

        let cj = CartridgeJson {
            name: "test".to_string(),
            version: "1.0".to_string(),
            entry: "../escaped_binary".to_string(),
            installed_at: "2026-04-12T10:00:00Z".to_string(),
            installed_from: Some(CartridgeInstallSource::Dev),
            channel: CartridgeChannel::Nightly,
            registry_url: None,
            source_url: String::new(),
            package_sha256: String::new(),
            package_size: 0,
            fabric_manifest_version: 0,
            interpreter: None,
        };
        let json = serde_json::to_string_pretty(&cj).unwrap();
        std::fs::write(dir.path().join("cartridge.json"), &json).unwrap();

        let err = CartridgeJson::read_from_dir(dir.path(), &RegistryFolder::Dev).unwrap_err();
        assert!(matches!(err, CartridgeJsonError::EntryPathEscape { .. }));

        // Cleanup
        let _ = std::fs::remove_file(&outside);
    }

    // TEST1247: Valid cartridge directories load successfully and resolve their entry point.
    #[test]
    #[cfg(unix)]
    fn test1247_read_from_dir_succeeds_with_valid_cartridge() {
        let dir = tempfile::tempdir().unwrap();
        let binary_path = dir.path().join("mycartridge");
        std::fs::write(&binary_path, b"#!/bin/sh\necho hello").unwrap();
        std::fs::set_permissions(&binary_path, std::fs::Permissions::from_mode(0o755)).unwrap();

        let cj = CartridgeJson {
            name: "mycartridge".to_string(),
            version: "1.0.0".to_string(),
            entry: "mycartridge".to_string(),
            installed_at: "2026-04-12T10:00:00Z".to_string(),
            installed_from: Some(CartridgeInstallSource::Bundle),
            channel: CartridgeChannel::Release,
            registry_url: Some(TEST_REGISTRY.to_string()),
            source_url: String::new(),
            package_sha256: String::new(),
            package_size: 0,
            fabric_manifest_version: 0,
            interpreter: None,
        };
        cj.write_to_dir(dir.path()).unwrap();

        let loaded = CartridgeJson::read_from_dir(dir.path(), &registry_folder()).unwrap();
        assert_eq!(loaded.name, "mycartridge");
        assert_eq!(loaded.version, "1.0.0");
        assert_eq!(loaded.resolve_entry_point(dir.path()), binary_path);
    }

    // TEST1509: Charter rule — a registry cartridge sitting in the folder
    // of another registry is rejected: its `registry_url` is not the
    // folder charter's anchor. This catches a cartridge tree hand-copied
    // between registry folders, or a buggy installer writing into the
    // wrong one. The error names the folder and what it holds, so the
    // operator can tell at a glance which side is wrong.
    #[test]
    #[cfg(unix)]
    fn test1509_read_from_dir_rejects_slug_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let binary_path = dir.path().join("mycartridge");
        std::fs::write(&binary_path, b"#!/bin/sh\necho hello").unwrap();
        std::fs::set_permissions(&binary_path, std::fs::Permissions::from_mode(0o755)).unwrap();

        let cj = CartridgeJson {
            name: "mycartridge".to_string(),
            version: "1.0.0".to_string(),
            entry: "mycartridge".to_string(),
            installed_at: "2026-04-12T10:00:00Z".to_string(),
            installed_from: Some(CartridgeInstallSource::Registry),
            channel: CartridgeChannel::Release,
            registry_url: Some(TEST_REGISTRY.to_string()),
            source_url: String::new(),
            package_sha256: String::new(),
            package_size: 0,
            fabric_manifest_version: 0,
            interpreter: None,
        };
        cj.write_to_dir(dir.path()).unwrap();

        // The host walked through the folder of ANOTHER registry. This
        // mimics "someone copied a registry tree into another registry's
        // folder" or "installer wrote into the wrong folder".
        let elsewhere = chartered_folder("https://other.example/cartridges", "other-cartridges");
        let err = CartridgeJson::read_from_dir(dir.path(), &elsewhere).unwrap_err();
        match err {
            CartridgeJsonError::RegistryFolderMismatch {
                registry_url,
                folder,
                folder_registry,
                ..
            } => {
                assert_eq!(registry_url.as_deref(), Some(TEST_REGISTRY));
                assert_eq!(folder, "other-cartridges");
                assert!(folder_registry.contains("https://other.example/cartridges"), "{folder_registry}");
            }
            other => panic!("expected RegistryFolderMismatch, got: {:?}", other),
        }
    }

    // TEST1510: Charter rule — a dev cartridge.json under a
    // non-dev folder is rejected. Equivalent to a dev-built
    // cartridge being moved into a registry's folder; the host
    // refuses because the binary was never built/signed for that
    // registry.
    #[test]
    #[cfg(unix)]
    fn test1510_read_from_dir_rejects_dev_in_registry_folder() {
        let dir = tempfile::tempdir().unwrap();
        let binary_path = dir.path().join("mycartridge");
        std::fs::write(&binary_path, b"#!/bin/sh\necho hello").unwrap();
        std::fs::set_permissions(&binary_path, std::fs::Permissions::from_mode(0o755)).unwrap();

        let cj = CartridgeJson {
            name: "mycartridge".to_string(),
            version: "1.0.0".to_string(),
            entry: "mycartridge".to_string(),
            installed_at: "2026-04-12T10:00:00Z".to_string(),
            installed_from: Some(CartridgeInstallSource::Dev),
            channel: CartridgeChannel::Nightly,
            registry_url: None, // dev provenance
            source_url: String::new(),
            package_sha256: String::new(),
            package_size: 0,
            fabric_manifest_version: 0,
            interpreter: None,
        };
        cj.write_to_dir(dir.path()).unwrap();

        let err = CartridgeJson::read_from_dir(dir.path(), &registry_folder()).unwrap_err();
        assert!(
            matches!(err, CartridgeJsonError::RegistryFolderMismatch { .. }),
            "expected RegistryFolderMismatch for dev provenance under registry folder, got: {:?}",
            err
        );
    }

    // TEST1511: Charter rule — a registry cartridge.json under
    // the dev folder is rejected. Equivalent to a published
    // cartridge being dropped into the dev tree; the dev tree is
    // explicitly the only place a null `registry_url` is allowed,
    // so a non-null one here means the layout is corrupted.
    #[test]
    #[cfg(unix)]
    fn test1511_read_from_dir_rejects_registry_in_dev_folder() {
        let dir = tempfile::tempdir().unwrap();
        let binary_path = dir.path().join("mycartridge");
        std::fs::write(&binary_path, b"#!/bin/sh\necho hello").unwrap();
        std::fs::set_permissions(&binary_path, std::fs::Permissions::from_mode(0o755)).unwrap();

        let cj = CartridgeJson {
            name: "mycartridge".to_string(),
            version: "1.0.0".to_string(),
            entry: "mycartridge".to_string(),
            installed_at: "2026-04-12T10:00:00Z".to_string(),
            installed_from: Some(CartridgeInstallSource::Registry),
            channel: CartridgeChannel::Release,
            registry_url: Some(TEST_REGISTRY.to_string()),
            source_url: String::new(),
            package_sha256: String::new(),
            package_size: 0,
            fabric_manifest_version: 0,
            interpreter: None,
        };
        cj.write_to_dir(dir.path()).unwrap();

        let err = CartridgeJson::read_from_dir(dir.path(), &RegistryFolder::Dev).unwrap_err();
        assert!(
            matches!(err, CartridgeJsonError::RegistryFolderMismatch { .. }),
            "expected RegistryFolderMismatch for registry provenance under dev folder, got: {:?}",
            err
        );
    }

    // TEST1512: A dev cartridge.json under the dev folder is
    // accepted. This is the only path that ends with a successful
    // dev install; together with 1510/1511 it pins the rule that
    // dev provenance and the dev folder are an inseparable pair.
    #[test]
    #[cfg(unix)]
    fn test1512_read_from_dir_accepts_dev_in_dev_folder() {
        let dir = tempfile::tempdir().unwrap();
        let binary_path = dir.path().join("mycartridge");
        std::fs::write(&binary_path, b"#!/bin/sh\necho hello").unwrap();
        std::fs::set_permissions(&binary_path, std::fs::Permissions::from_mode(0o755)).unwrap();

        let cj = CartridgeJson {
            name: "mycartridge".to_string(),
            version: "1.0.0".to_string(),
            entry: "mycartridge".to_string(),
            installed_at: "2026-04-12T10:00:00Z".to_string(),
            installed_from: Some(CartridgeInstallSource::Dev),
            channel: CartridgeChannel::Nightly,
            registry_url: None,
            source_url: String::new(),
            package_sha256: String::new(),
            package_size: 0,
            fabric_manifest_version: 0,
            interpreter: None,
        };
        cj.write_to_dir(dir.path()).unwrap();

        let loaded = CartridgeJson::read_from_dir(dir.path(), &RegistryFolder::Dev).unwrap();
        assert!(loaded.is_dev_install());
    }

    // TEST7452: the interpreter a dev install records is held to what it is:
    // an absolute path to an interpreter that is there, in a dev install. One
    // that is gone says to install again; a relative one, or one in a
    // registry's install (whose entry is the program its registry signed), is
    // refused, naming the field.
    #[test]
    #[cfg(unix)]
    fn test7452_a_recorded_interpreter_is_held_to_a_dev_install_and_an_absolute_path_that_is_there() {
        let dir = tempfile::tempdir().unwrap();
        let entry = dir.path().join("cartridge.py");
        std::fs::write(&entry, b"print('manifest')\n").unwrap();
        std::fs::set_permissions(&entry, std::fs::Permissions::from_mode(0o755)).unwrap();
        let interpreter = dir.path().join("python");
        std::fs::write(&interpreter, b"#!/bin/sh\n").unwrap();
        let record = |interpreter: &str, registry_url: Option<&str>| CartridgeJson {
            name: "tagger".to_string(),
            version: "0.1.0".to_string(),
            entry: "cartridge.py".to_string(),
            installed_at: "2026-12-15T00:00:00Z".to_string(),
            installed_from: Some(CartridgeInstallSource::Dev),
            channel: CartridgeChannel::Nightly,
            registry_url: registry_url.map(str::to_string),
            source_url: String::new(),
            package_sha256: String::new(),
            package_size: 0,
            fabric_manifest_version: 0,
            interpreter: Some(interpreter.to_string()),
        };

        let recorded = interpreter.display().to_string();
        record(&recorded, None).write_to_dir(dir.path()).unwrap();
        let loaded = CartridgeJson::read_from_dir(dir.path(), &RegistryFolder::Dev).unwrap();
        assert_eq!(loaded.interpreter_path(), Some(interpreter.clone()));

        record("python3", None).write_to_dir(dir.path()).unwrap();
        let err = CartridgeJson::read_from_dir(dir.path(), &RegistryFolder::Dev).unwrap_err();
        assert!(matches!(err, CartridgeJsonError::InterpreterNotAbsolute { .. }), "{err}");

        let gone = dir.path().join("gone").join("python").display().to_string();
        record(&gone, None).write_to_dir(dir.path()).unwrap();
        let err = CartridgeJson::read_from_dir(dir.path(), &RegistryFolder::Dev).unwrap_err();
        assert!(matches!(err, CartridgeJsonError::InterpreterMissing { .. }), "{err}");
        assert!(err.to_string().contains("capdag dev install"), "{err}");

        record(&recorded, Some(TEST_REGISTRY)).write_to_dir(dir.path()).unwrap();
        let err = CartridgeJson::read_from_dir(dir.path(), &registry_folder()).unwrap_err();
        assert!(matches!(err, CartridgeJsonError::InterpreterNotDev { .. }), "{err}");
    }

    // TEST1248: Cartridge directory hashes stay stable across metadata changes and change on content edits.
    #[test]
    fn test1248_hash_cartridge_directory_is_deterministic() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("binary"), b"executable content").unwrap();
        std::fs::write(dir.path().join("data.bin"), b"some data").unwrap();
        std::fs::create_dir(dir.path().join("subdir")).unwrap();
        std::fs::write(dir.path().join("subdir/nested.txt"), b"nested file").unwrap();

        // Write cartridge.json — should be excluded from hash
        std::fs::write(dir.path().join("cartridge.json"), b"{}").unwrap();

        let hash1 = hash_cartridge_directory(dir.path()).unwrap();
        let hash2 = hash_cartridge_directory(dir.path()).unwrap();
        assert_eq!(hash1, hash2);

        // Changing cartridge.json should NOT change the hash
        std::fs::write(dir.path().join("cartridge.json"), b"{\"different\": true}").unwrap();
        let hash3 = hash_cartridge_directory(dir.path()).unwrap();
        assert_eq!(hash1, hash3);

        // Changing actual content SHOULD change the hash
        std::fs::write(dir.path().join("binary"), b"different content").unwrap();
        let hash4 = hash_cartridge_directory(dir.path()).unwrap();
        assert_ne!(hash1, hash4);
    }

    // TEST1249: A flat single-binary cartridge directory still produces a SHA-256 content hash.
    #[test]
    fn test1249_hash_single_binary_matches_flat_layout() {
        // A directory with just one binary should hash consistently
        let dir = tempfile::tempdir().unwrap();
        let content = b"binary content here";
        std::fs::write(dir.path().join("pdfcartridge"), content).unwrap();

        let hash = hash_cartridge_directory(dir.path()).unwrap();
        assert!(!hash.is_empty());
        assert_eq!(hash.len(), 64); // SHA256 hex length
    }

    // TEST7153: `installed_at` is a real RFC3339 UTC timestamp, at known
    // epoch instants and at the instants that break naive date arithmetic —
    // a leap day, the day after one, and a century year that is NOT a leap
    // year. Emitting a bare epoch count with a `Z` appended would satisfy
    // "some string ending in Z" and satisfy nothing else; every reader and
    // every fixture in the tree treats this field as a parseable timestamp.
    #[test]
    fn test7153_install_timestamp_is_rfc3339_utc() {
        for (secs, want) in [
            (0u64, "1970-01-01T00:00:00Z"),
            (1_000_000_000, "2001-09-09T01:46:40Z"),
            // 2024-02-29 — a leap day in a leap year divisible by 4.
            (1_709_164_800, "2024-02-29T00:00:00Z"),
            // The instant after it: the rollover a naive +1 gets wrong.
            (1_709_251_199, "2024-02-29T23:59:59Z"),
            // 2100-03-01 — 2100 is divisible by 100 but not 400, so it has
            // NO Feb 29. A leap rule of "divisible by 4" lands a day early.
            (4_107_542_400, "2100-03-01T00:00:00Z"),
        ] {
            assert_eq!(format_rfc3339_utc(secs), want, "epoch {secs}");
        }

        // The live producer emits the same shape, and a plausible present
        // instant — a broken epoch-to-civil conversion typically lands in
        // 1970 or the far future rather than producing a malformed string.
        let now = install_timestamp_now();
        assert_eq!(now.len(), 20, "not RFC3339-shaped: {now}");
        assert!(now.ends_with('Z'), "not UTC-marked: {now}");
        let year: i64 = now[..4].parse().expect("year is not numeric");
        assert!(
            (2020..2200).contains(&year),
            "the current year came out as {year}: {now}"
        );
    }
}
