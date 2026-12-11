//! Where a fabric registry's definitions are kept on disk, and how an entry is
//! written and read there.
//!
//! The cache is shared: every capdag process on a machine that reads the same
//! fabric reads and writes the same folder, and they run at once (a test run
//! starts many builds within milliseconds of each other). Two rules follow.
//!
//! - **One folder per fabric manifest version.** A registry pinned at manifest
//!   `N` keeps everything under `<registry folder>/v<N>/`:
//!
//!   ```text
//!   <os cache>/capdag/<charter slug>/        the registry's folder; its charter
//!     v<N>/manifest.json                     manifest N, as the registry served it
//!     v<N>/media_index.json                  which of manifest N's media are file types and which
//!                                            live feeds, worked out once from manifest.json (and
//!                                            its hash)
//!     v<N>/ends_on.json                      which of manifest N's media each graph node asked
//!                                            about ends on (the proved endsOn's answer), worked
//!                                            out once per node, with the manifest file's hash
//!     v<N>/caps/<sha256 of URN>/<defver>.json
//!     v<N>/media/<sha256 of URN>/<defver>.json
//!     v<N>/aliases/<sha256 of name>/<defver>.json
//!     v<N>/dims/<sha256 of name>/<defver>.json
//!   ```
//!
//!   capdag releases built against different manifests can be installed side
//!   by side; each reads and writes only its own `v<N>`, so none ever reads a
//!   definition another wrote under other rules.
//!
//! - **An entry is replaced whole.** It is written to a temporary file in the
//!   folder it belongs in and renamed over the entry in one step, so a reader
//!   finds the old entry or the new one, never part of one and never none:
//!   with `rename(2)` on Unix, and on Windows with a rename of POSIX
//!   semantics, which, unlike the ordinary replacing rename, never lets a
//!   reader find the entry missing or pending deletion ([`crate::cache_file`]
//!   says how). A temporary file is named `.<entry>.<pid>-<n>.tmp`; one a
//!   killed writer left behind is never read, and `capdag cache clear`
//!   removes it.
//!
//! An entry that is there and cannot be read, or does not parse, or is not
//! the definition its path names, is corrupt: it is an error naming the file,
//! never treated as missing.
//!
//! Before this layout, every manifest version shared the registry's folder
//! (`<charter slug>/{caps,media,aliases,dims,manifests}`). This library
//! neither reads nor writes those folders: capdag releases from before it
//! still do. `capdag cache clear` removes them.

use super::registry::FabricRegistryError;
use serde::de::DeserializeOwned;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

/// The folders a manifest version's definitions live in, one per kind.
pub(crate) const KIND_FOLDERS: [&str; 4] = ["caps", "media", "aliases", "dims"];

/// The file a manifest version's manifest is kept in, in its folder.
pub(crate) const MANIFEST_FILE: &str = "manifest.json";

/// The file a manifest version's media index is kept in, in its folder: which
/// of its manifest's media definitions carry the `ext=` tag and which the
/// `live` marker, with the hash of the manifest file they were worked out from.
pub(crate) const MEDIA_INDEX_FILE: &str = "media_index.json";

/// The file a manifest version's ends-on answers are kept in, in its folder:
/// for each graph node asked about, what the proved `endsOn` answers against
/// the media its manifest publishes, with the hash of the manifest file they
/// were worked out from.
pub(crate) const ENDS_ON_FILE: &str = "ends_on.json";

/// The folders the shared layout before this one kept in a registry's folder.
/// Nothing reads them; clearing the cache removes them.
pub(crate) const LEGACY_FOLDERS: [&str; 5] = ["caps", "media", "aliases", "dims", "manifests"];

/// The folder manifest `manifest_version` of a registry keeps its cache in.
pub(crate) fn version_dir(registry_dir: &Path, manifest_version: u32) -> PathBuf {
    registry_dir.join(format!("v{manifest_version}"))
}

/// The file the definition `key` (a normalized URN, or an alias or dim name)
/// of `kind` at `defver` is kept in, under a manifest version's folder.
pub(crate) fn entry_path(version_dir: &Path, kind: &str, key: &str, defver: u32) -> PathBuf {
    hashed_entry_path(&version_dir.join(kind), &key_hash(key), defver)
}

/// The file of the entry filed under `hash` at `defver`, in a kind's folder.
fn hashed_entry_path(kind_dir: &Path, hash: &str, defver: u32) -> PathBuf {
    kind_dir.join(hash).join(format!("{defver}.json"))
}

/// The hash a definition is filed under, in the cache as in the registry.
pub(crate) fn key_hash(key: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(key.as_bytes());
    format!("{:x}", hasher.finalize())
}

/// The entries of one kind a manifest version's folder holds, from one
/// listing of the kind's folder: the hash folders in it, each an entry's
/// [`key_hash`]. A manifest pins far more definitions than a cache holds, so
/// a reader asks this before opening an entry instead of trying a file for
/// every pin.
pub(crate) struct HeldEntries {
    kind_dir: PathBuf,
    hashes: HashSet<String>,
}

impl HeldEntries {
    /// List the `kind` folder of `version_dir`. A folder that is not there
    /// holds nothing; one that cannot be listed is an error naming it.
    pub(crate) fn list(version_dir: &Path, kind: &str) -> Result<Self, FabricRegistryError> {
        let kind_dir = version_dir.join(kind);
        let listing = match fs::read_dir(&kind_dir) {
            Ok(listing) => listing,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self { kind_dir, hashes: HashSet::new() })
            }
            Err(e) => {
                return Err(FabricRegistryError::CacheError(format!(
                    "the cache folder {} cannot be listed: {e}",
                    kind_dir.display()
                )))
            }
        };
        let mut hashes = HashSet::new();
        for entry in listing {
            let entry = entry.map_err(|e| {
                FabricRegistryError::CacheError(format!(
                    "the cache folder {} cannot be listed: {e}",
                    kind_dir.display()
                ))
            })?;
            // A name that is not text is no key's hash: no pin names it.
            if let Ok(name) = entry.file_name().into_string() {
                hashes.insert(name);
            }
        }
        Ok(Self { kind_dir, hashes })
    }

    /// The file the definition `key` at `defver` is kept in
    /// ([`entry_path`]), when the folder holds an entry for `key`.
    pub(crate) fn entry_path(&self, key: &str, defver: u32) -> Option<PathBuf> {
        let hash = key_hash(key);
        self.hashes
            .contains(&hash)
            .then(|| hashed_entry_path(&self.kind_dir, &hash, defver))
    }
}

#[cfg(test)]
thread_local! {
    /// How many entries [`read_entry`] has opened on this thread.
    static ENTRIES_OPENED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// How many entries [`read_entry`] has opened on this thread: what a test of
/// what is read counts.
#[cfg(test)]
pub(crate) fn entries_opened() -> usize {
    ENTRIES_OPENED.with(|opened| opened.get())
}

/// Put `bytes` at `path` whole ([`crate::cache_file::write_atomically`]): a
/// reader opening `path` meanwhile reads what was there before, or `bytes`,
/// never part of them.
pub(crate) fn write_atomically(path: &Path, bytes: &[u8]) -> Result<(), FabricRegistryError> {
    crate::cache_file::write_atomically(path, bytes)
        .map_err(|e| FabricRegistryError::CacheError(e.to_string()))
}

/// Serialize `entry` and put it at `path` whole ([`write_atomically`]).
pub(crate) fn store_entry<T: Serialize>(
    path: &Path,
    entry: &T,
    what: &str,
) -> Result<(), FabricRegistryError> {
    let bytes = serde_json::to_vec_pretty(entry).map_err(|e| {
        FabricRegistryError::CacheError(format!("failed to serialize the {what} cache entry: {e}"))
    })?;
    write_atomically(path, &bytes)
}

/// The entry at `path`: `None` when there is none, the entry when it parses,
/// and an error naming the file when it is there and cannot be read or does
/// not parse. `what` names the kind of entry in the error.
pub(crate) fn read_entry<T: DeserializeOwned>(
    path: &Path,
    what: &str,
) -> Result<Option<T>, FabricRegistryError> {
    #[cfg(test)]
    ENTRIES_OPENED.with(|opened| opened.set(opened.get() + 1));
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(FabricRegistryError::CacheError(format!(
                "the cached {what} {} cannot be read: {e}",
                path.display()
            )))
        }
    };
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|e| corrupt(path, what, &e.to_string()))
}

/// The error for a cache entry that is there and is not what its path says.
pub(crate) fn corrupt(path: &Path, what: &str, detail: &str) -> FabricRegistryError {
    FabricRegistryError::CacheError(format!(
        "the cached {what} {} is corrupt: {detail}; remove the file, or run `capdag cache clear`",
        path.display()
    ))
}
