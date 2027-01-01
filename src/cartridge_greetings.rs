//! What installed cartridges said when they greeted, kept so that none is
//! started again only to be asked what it can do.
//!
//! A host keeps it in a folder of its own, in [`GREETINGS_FILE`]: after a restart
//! a cartridge it knows is attached without being started, and one that is
//! disabled, held back or refused is named by what it can do. The file holds
//! nothing that a greeting does not give again, so one that cannot be read is
//! begun anew, and of two processes that write it in the same moment the later
//! one's words stand.

use crate::bifaci::manifest::CapGroup;
use serde::{Deserialize, Serialize};
use crate::cartridge_discovery::InstallMark;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// The file, in the folder a host gives.
pub const GREETINGS_FILE: &str = "cartridge-greetings.json";

/// The form of the file this reads and writes.
const FORMAT: u32 = 1;

/// The cartridge a greeting is of: its bytes, and how it is started, which its
/// `cartridge.json` says and its bytes' hash leaves out. Where it is installed is
/// no part of it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct GreetingKey {
    pub sha256: String,
    /// The entry, as `cartridge.json` names it.
    pub entry: String,
    /// The interpreter, as `cartridge.json` names it.
    pub interpreter: Option<String>,
}

/// What came of starting a cartridge once to hear what it can do.
#[derive(Debug, Clone, PartialEq)]
pub enum Greeted {
    /// It said this.
    Said(Vec<CapGroup>),
    /// It did not greet, and why.
    Failed { message: String, at_unix_seconds: i64 },
}

/// The greetings a host keeps.
#[derive(Debug, Default)]
pub struct Greetings {
    held: Mutex<BTreeMap<GreetingKey, Greeted>>,
    file: Option<PathBuf>,
    /// What is held could not be written last: it is then what the next change is laid
    /// over, and not the file.
    unwritten: std::sync::atomic::AtomicBool,
    ends: Mutex<Ends>,
    /// The hash each install was decided under that this process knows what it can do
    /// of. It keeps it, whatever the cartridge writes beside itself later.
    decided: Mutex<HashMap<InstallMark, String>>,
}

/// The greetings that have ended in this process, for a look that read the folders
/// before one did and is done after it.
#[derive(Debug, Default)]
struct Ends {
    count: u64,
    /// The hash each install's folder had when its greeting ended, and which end, of
    /// all, that was.
    of: HashMap<InstallMark, (u64, String)>,
}

impl Greetings {
    /// The greetings kept in `folder`, which is made when something is kept. With
    /// [`Greetings::default`] they are kept in memory alone.
    pub fn kept_in(folder: &Path) -> Self {
        let file = folder.join(GREETINGS_FILE);
        let held = read(&file).unwrap_or_default();
        Self { held: Mutex::new(held), file: Some(file), unwritten: Default::default(), ends: Mutex::default(), decided: Mutex::default() }
    }

    fn held(&self) -> std::sync::MutexGuard<'_, BTreeMap<GreetingKey, Greeted>> {
        self.held.lock().expect("the greetings lock is never poisoned")
    }

    /// What came of the greeting of `key`, when it was greeted.
    pub fn of(&self, key: &GreetingKey) -> Option<Greeted> {
        self.held().get(key).cloned()
    }

    /// The caps the cartridge of these bytes said it has, however it was started.
    pub fn declared(&self, sha256: &str) -> Vec<crate::CapUrn> {
        self.held()
            .iter()
            .find_map(|(key, greeted)| match greeted {
                Greeted::Said(groups) if key.sha256 == sha256 => Some(cap_urns(groups)),
                _ => None,
            })
            .unwrap_or_default()
    }

    /// The hashes of the cartridges it holds.
    pub(crate) fn hashes(&self) -> HashSet<String> {
        self.held().keys().map(|key| key.sha256.clone()).collect()
    }

    /// Keep what came of a greeting.
    pub fn keep(&self, key: GreetingKey, greeted: Greeted) {
        self.change(|held| {
            held.insert(key.clone(), greeted.clone());
        });
    }

    /// Keep what came of the greeting of `install`, whose folder has the hash of `key`
    /// by now.
    pub(crate) fn keep_of(&self, install: InstallMark, key: GreetingKey, greeted: Greeted) {
        {
            // Said first: what is kept is then known to be of an install that is there.
            let mut ends = self.ends();
            ends.count += 1;
            let end = (ends.count, key.sha256.clone());
            ends.of.insert(install, end);
        }
        self.keep(key, greeted);
    }

    fn ends(&self) -> std::sync::MutexGuard<'_, Ends> {
        self.ends.lock().expect("the ends of the greetings are never poisoned")
    }

    /// The install was decided under this hash, by what it said when it greeted.
    pub(crate) fn decided(&self, install: InstallMark, sha256: &str) {
        self.decided.lock().expect("the decided installs are never poisoned").insert(install, sha256.to_string());
    }

    /// The hash the install was decided under, where it has been.
    pub(crate) fn decided_under(&self, install: &InstallMark) -> Option<String> {
        self.decided.lock().expect("the decided installs are never poisoned").get(install).cloned()
    }

    /// How many greetings have ended.
    pub(crate) fn ended(&self) -> u64 {
        self.ends().count
    }

    /// The hash the folder of `install` had when its greeting ended, where that was
    /// after the first `since` ends.
    pub(crate) fn ended_since(&self, install: &InstallMark, since: u64) -> Option<String> {
        self.ends().of.get(install).filter(|(end, _)| *end > since).map(|(_, now)| now.clone())
    }

    /// Forget which did not greet, so that they are tried again.
    pub fn forget_failures(&self) {
        self.change(|held| held.retain(|_, greeted| matches!(greeted, Greeted::Said(_))));
    }

    /// Forget that the cartridge of these bytes did not greet.
    pub fn forget_failure_of(&self, sha256: &str) {
        self.change(|held| held.retain(|key, greeted| key.sha256 != sha256 || matches!(greeted, Greeted::Said(_))));
    }

    /// Forget every cartridge whose bytes are not among `installed`.
    pub fn retain(&self, installed: &HashSet<String>) {
        self.change(|held| held.retain(|key, _| installed.contains(&key.sha256)));
    }

    /// Change what is held, here and in the file. The change is laid over the file
    /// as it is now, which another process may have written since; where the file could
    /// not be written, over what is held, and nothing of that is lost.
    fn change(&self, change: impl Fn(&mut BTreeMap<GreetingKey, Greeted>)) {
        let mut held = self.held();
        let Some(file) = &self.file else {
            return change(&mut held);
        };
        let kept = read(file);
        let unwritten = self.unwritten.load(std::sync::atomic::Ordering::SeqCst);
        let mut now = kept.clone().filter(|_| !unwritten).unwrap_or_else(|| held.clone());
        change(&mut now);
        if kept.as_ref() != Some(&now) && !(kept.is_none() && now.is_empty()) {
            let written = write(file, &now);
            self.unwritten.store(written.is_err(), std::sync::atomic::Ordering::SeqCst);
            if let Err(e) = written {
                tracing::error!(file = %file.display(), error = %e, "what cartridges said when they greeted could not be kept; they are started again after a restart");
            }
        }
        *held = now;
    }
}

/// The caps of `groups`.
pub(crate) fn cap_urns(groups: &[CapGroup]) -> Vec<crate::CapUrn> {
    groups.iter().flat_map(|group| group.caps.iter().map(|cap| cap.urn.clone())).collect()
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Kept {
    format: u32,
    greetings: Vec<KeptGreeting>,
}

/// Exactly one of `greeted` and `failed`.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct KeptGreeting {
    sha256: String,
    entry: String,
    interpreter: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    greeted: Option<KeptSaid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    failed: Option<KeptFailure>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct KeptSaid {
    cap_groups: Vec<CapGroup>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct KeptFailure {
    message: String,
    at_unix_seconds: i64,
}

impl TryFrom<KeptGreeting> for (GreetingKey, Greeted) {
    type Error = String;

    fn try_from(kept: KeptGreeting) -> Result<Self, String> {
        let greeted = match (kept.greeted, kept.failed) {
            (Some(said), None) => Greeted::Said(said.cap_groups),
            (None, Some(failed)) => Greeted::Failed { message: failed.message, at_unix_seconds: failed.at_unix_seconds },
            _ => return Err(format!("what is kept of {} is not one of 'greeted' and 'failed'", kept.sha256)),
        };
        Ok((GreetingKey { sha256: kept.sha256, entry: kept.entry, interpreter: kept.interpreter }, greeted))
    }
}

/// What the bytes of the file hold.
fn parse(bytes: &[u8]) -> Result<BTreeMap<GreetingKey, Greeted>, String> {
    let kept: Kept = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    if kept.format != FORMAT {
        return Err(format!("its form is {}, and this reads {FORMAT}", kept.format));
    }
    kept.greetings.into_iter().map(TryInto::try_into).collect()
}

/// What `file` holds; `None` when it is not there, or holds something else, which
/// is said.
fn read(file: &Path) -> Option<BTreeMap<GreetingKey, Greeted>> {
    let held = match std::fs::read(file) {
        Ok(bytes) => parse(&bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => Err(e.to_string()),
    };
    held.inspect_err(|e| {
        tracing::error!(file = %file.display(), error = %e, "what cartridges said when they greeted cannot be read, and is begun anew");
    })
    .ok()
}

/// Write `held` beside `file` and put it in its place, whole.
fn write(file: &Path, held: &BTreeMap<GreetingKey, Greeted>) -> std::io::Result<()> {
    let greetings = held.iter().map(|(key, greeted)| {
        let (said, failed) = match greeted.clone() {
            Greeted::Said(cap_groups) => (Some(KeptSaid { cap_groups }), None),
            Greeted::Failed { message, at_unix_seconds } => (None, Some(KeptFailure { message, at_unix_seconds })),
        };
        KeptGreeting {
            sha256: key.sha256.clone(),
            entry: key.entry.clone(),
            interpreter: key.interpreter.clone(),
            greeted: said,
            failed,
        }
    });
    let kept = serde_json::to_vec(&Kept { format: FORMAT, greetings: greetings.collect() })?;
    let folder = file.parent().expect("the file is in a folder");
    std::fs::create_dir_all(folder)?;
    let beside = folder.join(format!("{GREETINGS_FILE}.{}", std::process::id()));
    std::fs::write(&beside, kept)?;
    std::fs::rename(&beside, file).inspect_err(|_| {
        let _ = std::fs::remove_file(&beside);
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(sha256: &str) -> GreetingKey {
        GreetingKey { sha256: sha256.to_string(), entry: "bin/cart".to_string(), interpreter: None }
    }

    fn said() -> Greeted {
        Greeted::Said(vec![CapGroup {
            name: "own".to_string(),
            caps: vec![crate::standard::caps::identity_cap()],
            adapter_urns: vec!["media:ext=pdf".to_string()],
        }])
    }

    fn failed() -> Greeted {
        Greeted::Failed { message: "a library is missing".to_string(), at_unix_seconds: 7 }
    }

    // TEST25254: what is kept is there for the next process, as it was said, with
    // those that did not greet; what one process forgets or adds is laid over what
    // another wrote meanwhile; and the file has the form every host writes.
    #[test]
    fn test25254_greetings_are_kept_for_the_next_process() {
        let folder = tempfile::tempdir().unwrap();
        let folder = folder.path().join("made when it is needed");
        let first = Greetings::kept_in(&folder);
        first.keep(key("a"), said());
        let second = Greetings::kept_in(&folder);
        assert_eq!(second.of(&key("a")), Some(said()));
        assert_eq!(second.declared("a").len(), 1);
        assert_eq!(second.of(&GreetingKey { interpreter: Some("/venv/python".to_string()), ..key("a") }), None);

        first.keep(key("b"), failed());
        second.keep(key("c"), failed());
        let third = Greetings::kept_in(&folder);
        assert_eq!((third.of(&key("b")), third.of(&key("c"))), (Some(failed()), Some(failed())));
        let written: serde_json::Value = serde_json::from_slice(&std::fs::read(folder.join(GREETINGS_FILE)).unwrap()).unwrap();
        assert_eq!(written["format"], 1);
        assert_eq!(written["greetings"][1], serde_json::json!({
            "sha256": "b", "entry": "bin/cart", "interpreter": null,
            "failed": { "message": "a library is missing", "at_unix_seconds": 7 },
        }));
        assert!(written["greetings"][0]["greeted"]["cap_groups"][0]["caps"].is_array(), "{written}");

        third.forget_failure_of("b");
        assert_eq!((third.of(&key("b")), third.of(&key("c"))), (None, Some(failed())));
        third.forget_failures();
        third.retain(&HashSet::from(["d".to_string()]));
        let last = Greetings::kept_in(&folder);
        assert!(["a", "b", "c"].iter().all(|sha256| last.of(&key(sha256)).is_none()));
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 1, "nothing is left beside the file");
    }

    // TEST25317: where the file cannot be written, though what it holds can be read,
    // nothing that is held since is lost; and it is all written once it can be.
    #[test]
    fn test25317_what_cannot_be_written_is_held() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("kept");
        let greetings = Greetings::kept_in(&folder);
        let here = |greetings: &Greetings| ["a", "b", "c", "d"].map(|one| greetings.of(&key(one)).is_some());
        greetings.keep(key("a"), said());
        // What is written first is written beside the file, where a folder is now.
        let beside = folder.join(format!("{GREETINGS_FILE}.{}", std::process::id()));
        std::fs::create_dir(&beside).unwrap();
        greetings.keep(key("b"), said());
        greetings.keep(key("c"), failed());
        assert_eq!(here(&greetings), [true, true, true, false]);
        greetings.forget_failures();
        assert_eq!(here(&greetings), [true, true, false, false]);
        assert_eq!(here(&Greetings::kept_in(&folder)), [true, false, false, false]);

        std::fs::remove_dir(&beside).unwrap();
        greetings.keep(key("d"), said());
        assert_eq!(here(&greetings), [true, true, false, true]);
        assert_eq!(here(&Greetings::kept_in(&folder)), [true, true, false, true]);
        // From then on what another process writes is taken in again.
        Greetings::kept_in(&folder).keep(key("c"), said());
        greetings.forget_failures();
        assert_eq!(here(&greetings), [true; 4]);
    }

    // TEST25255: a file that holds something else, or another form, is begun anew.
    #[test]
    fn test25255_a_file_that_cannot_be_read_is_begun_anew() {
        for holds in [
            "{",
            r#"{"format": 2, "greetings": [{"sha256": "a", "entry": "bin/cart", "interpreter": null, "greeted": {"cap_groups": []}}]}"#,
            r#"{"format": 1, "greetings": [{"sha256": "a", "entry": "e", "interpreter": null}]}"#,
        ] {
            let folder = tempfile::tempdir().unwrap();
            std::fs::write(folder.path().join(GREETINGS_FILE), holds).unwrap();
            let greetings = Greetings::kept_in(folder.path());
            assert_eq!(greetings.of(&key("a")), None, "{holds}");
            greetings.keep(key("b"), said());
            assert_eq!(Greetings::kept_in(folder.path()).of(&key("b")), Some(said()), "{holds}");
        }
    }
}
