//! The installed versions of one registry cartridge: which of them a host
//! takes, and what becomes of the ones its own build replaces.
//!
//! A registry's folder can hold builds of a cartridge for several fabric
//! manifests, since hosts of different manifests may share it. Which one a
//! host takes, and which its own build replaces, is decided by the proved
//! model (`CapDAG.Registry.Held`); this reads the folder for it and does what
//! it says. A version is removed only while no host uses it: a host holds a
//! shared lock on the version it runs ([`hold`]), and a version some program
//! was started from is in use whoever started it.

use std::fs::File;
use std::path::{Path, PathBuf};

use crate::bifaci::cartridge_json::{CartridgeInstallSource, CartridgeJson};
use crate::bifaci::cartridge_repo::compare_versions;
use crate::bifaci::charter::RegistryFolder;
use crate::formal::registry::held as model;

/// What a host makes of a cartridge's installed versions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeldVersion {
    /// The newest version built for the host's own manifest.
    Runs(PathBuf),
    /// A version that cannot be read, or is not one this folder may hold, and
    /// no newer one is the host's own: refused, never looked past.
    Unreadable(PathBuf),
    /// The newest version, when all are for other manifests: the cartridge is
    /// installed, and needs an update for this host.
    OtherManifest { version_dir: PathBuf, built_for: u32 },
}

/// A version directory's name: the version it holds.
pub fn version_of(version_dir: &Path) -> String {
    version_dir.file_name().unwrap_or_default().to_string_lossy().into_owned()
}

/// Those of `version_dirs` that hold a version: a folder with no record
/// (`cartridge.json`) is none yet, as while an installer is writing it, and is
/// looked past while another stands beside it. Where none has a record they are
/// given back as they are, for the cartridge to be refused for that.
pub fn with_record(version_dirs: &[PathBuf]) -> Vec<PathBuf> {
    let recorded: Vec<PathBuf> = version_dirs
        .iter()
        .filter(|dir| dir.join(crate::bifaci::cartridge_json::CARTRIDGE_JSON_FILENAME).symlink_metadata().is_ok())
        .cloned()
        .collect();
    if recorded.is_empty() {
        return version_dirs.to_vec();
    }
    recorded
}

/// The installed versions newest first, each with what its record says it was
/// built for.
fn read(version_dirs: &[PathBuf], folder: &RegistryFolder) -> Vec<(PathBuf, Option<u32>)> {
    let mut dirs = with_record(version_dirs);
    dirs.sort_by(|a, b| compare_versions(&version_of(b), &version_of(a)));
    dirs.into_iter()
        .map(|dir| {
            let built_for = CartridgeJson::read_from_dir(&dir, folder)
                .ok()
                // Where it came from decides what a bundled one is held to, and
                // that is for admission to say.
                .filter(|record| record.installed_from != Some(CartridgeInstallSource::Bundle))
                .map(|record| record.fabric_manifest_version);
            (dir, built_for)
        })
        .collect()
}

fn as_model(versions: &[(PathBuf, Option<u32>)]) -> lungo::List<model::InstalledVersion> {
    versions
        .iter()
        .map(|(_, built_for)| match built_for {
            Some(manifest) => model::InstalledVersion::BuiltFor { manifest: lungo::Nat::from(*manifest) },
            None => model::InstalledVersion::Unreadable,
        })
        .collect()
}

fn place(n: &lungo::Nat) -> usize {
    n.to_u64()
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or_else(|| panic!("the model gave back a place {n:?} that no list holds"))
}

/// The version a host reading fabric manifest `pin` takes of a registry
/// cartridge's `version_dirs` in `folder`; none when there is none.
pub fn held_version(version_dirs: &[PathBuf], folder: &RegistryFolder, pin: u32) -> Option<HeldVersion> {
    let versions = read(version_dirs, folder);
    let dir = |at: &lungo::Nat| versions[place(at)].0.clone();
    match model::take_version(as_model(&versions), lungo::Nat::from(pin)) {
        model::TakenVersion::Nothing => None,
        model::TakenVersion::Runs { at } => Some(HeldVersion::Runs(dir(&at))),
        model::TakenVersion::Unreadable { at } => Some(HeldVersion::Unreadable(dir(&at))),
        model::TakenVersion::OtherManifest { at } => Some(HeldVersion::OtherManifest {
            version_dir: dir(&at),
            built_for: versions[place(&at)].1.expect("the model calls only a version that was read another manifest's"),
        }),
    }
}

/// The version directories a build for fabric manifest `pin` replaces, newest
/// first: those for an earlier manifest. One for a later manifest is a newer
/// host's.
pub fn replaced_versions(version_dirs: &[PathBuf], folder: &RegistryFolder, pin: u32) -> Vec<PathBuf> {
    let versions = read(version_dirs, folder);
    model::replaced_versions(as_model(&versions), lungo::Nat::from(pin))
        .iter()
        .map(|at| versions[place(at)].0.clone())
        .collect()
}

/// A version that was removed, and how much of the disk that gave back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemovedVersion {
    pub version: String,
    pub bytes: u64,
}

/// Say that this host uses the version in `version_dir`, for as long as the
/// answer is held: no host removes it meanwhile.
pub fn hold(version_dir: &Path) -> std::io::Result<File> {
    let record = File::open(version_dir.join(crate::bifaci::cartridge_json::CARTRIDGE_JSON_FILENAME))?;
    record.lock_shared()?;
    Ok(record)
}

/// Whether some host uses the version in `version_dir`: it holds it, or a
/// program was started from it. What cannot be told is taken for in use.
pub fn in_use(version_dir: &Path) -> bool {
    let held = match File::open(version_dir.join(crate::bifaci::cartridge_json::CARTRIDGE_JSON_FILENAME)) {
        Ok(record) => !matches!(record.try_lock(), Ok(())),
        Err(_) => true,
    };
    held || started_from(version_dir)
}

/// How a version's folder begins its name while it is being removed.
const REMOVING: &str = ".replaced-";

/// Remove `version_dir`, unless some host uses it; `None` when it stays.
///
/// It is renamed out of its place first, to a folder under `root` where no host
/// looks, and deleted there: no host ever sees part of a version. When the rename
/// fails — on Windows it does while a file of the version is open — it is an
/// error, and the version is whole where it was. When the deletion fails part
/// way, or this process ends in the middle of it, what is left stays in that
/// folder, and the next removal deletes it ([`finish_removals`]); `bytes` is then
/// what was freed so far.
pub fn remove_version(root: &Path, version_dir: &Path) -> std::io::Result<Option<RemovedVersion>> {
    finish_removals(root);
    if in_use(version_dir) {
        return Ok(None);
    }
    let version = version_of(version_dir);
    let cartridge = version_dir.parent().map(version_of).unwrap_or_default();
    let bytes = size_of(version_dir)?;
    let aside = root.join(format!("{REMOVING}{cartridge}-{version}-{}", std::process::id()));
    std::fs::rename(version_dir, &aside)?;
    let left = match std::fs::remove_dir_all(&aside) {
        Ok(()) => 0,
        Err(error) => {
            tracing::warn!(left = %aside.display(), %error, "a replaced version was not deleted whole; the next removal goes on with it");
            size_of(&aside).unwrap_or(bytes)
        }
    };
    Ok(Some(RemovedVersion { version, bytes: bytes.saturating_sub(left) }))
}

/// Delete what earlier removals left under `root`. What still cannot be deleted
/// stays for the next one.
pub fn finish_removals(root: &Path) {
    let Ok(entries) = std::fs::read_dir(root) else { return };
    for entry in entries.filter_map(Result::ok) {
        if entry.file_name().to_string_lossy().starts_with(REMOVING) {
            if let Err(error) = std::fs::remove_dir_all(entry.path()) {
                tracing::warn!(left = %entry.path().display(), %error, "a replaced version is still not deleted whole");
            }
        }
    }
}

fn size_of(dir: &Path) -> std::io::Result<u64> {
    let mut bytes = 0;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let what = entry.metadata()?;
        bytes += if what.is_dir() { size_of(&entry.path())? } else { what.len() };
    }
    Ok(bytes)
}

/// Whether a program that is running was started from a file in `dir`.
#[cfg(target_os = "linux")]
fn started_from(dir: &Path) -> bool {
    let (Ok(dir), Ok(processes)) = (dir.canonicalize(), std::fs::read_dir("/proc")) else { return true };
    processes
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().bytes().all(|b| b.is_ascii_digit()))
        // A process of another person's, or one that has just ended, says nothing.
        .filter_map(|entry| std::fs::read_link(entry.path().join("exe")).ok())
        .any(|program| program.starts_with(&dir))
}

#[cfg(target_os = "macos")]
fn started_from(dir: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(dir) = dir.canonicalize() else { return true };
    // SAFETY: with no buffer the call only says how many processes there are;
    // with one, it writes at most the bytes it is told the buffer has.
    let there = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    let Ok(there) = usize::try_from(there) else { return true };
    // Room for those that start between the two calls.
    let mut pids = vec![0 as libc::pid_t; there + 64];
    let size = (pids.len() * std::mem::size_of::<libc::pid_t>()) as libc::c_int;
    let listed = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), size) };
    let Ok(listed) = usize::try_from(listed) else { return true };
    pids.truncate(listed);
    pids.into_iter().any(|pid| {
        let mut path = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        // SAFETY: the buffer is as long as it is said to be.
        let written = unsafe { libc::proc_pidpath(pid, path.as_mut_ptr().cast(), path.len() as u32) };
        usize::try_from(written)
            .is_ok_and(|written| written > 0 && Path::new(std::ffi::OsStr::from_bytes(&path[..written])).starts_with(&dir))
    })
}

/// Windows lets nobody write to a program or a library while it is loaded.
#[cfg(windows)]
fn started_from(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else { return true };
    entries.filter_map(Result::ok).any(|entry| {
        entry.path().extension().is_some_and(|ext| ext.eq_ignore_ascii_case("exe") || ext.eq_ignore_ascii_case("dll"))
            && std::fs::OpenOptions::new().write(true).open(entry.path()).is_err()
    })
}
