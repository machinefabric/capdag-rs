//! The cartridges installed under a root, for a host that lives on.
//!
//! [`crate::discover_cartridges`] answers once every cartridge it starts has
//! greeted it or run out of time, which is right for a caller that asks once.
//! A host that serves meanwhile asks an [`InstalledCartridges`]: it looks at the
//! disk, greets what it has not greeted yet beside its caller, and says what is
//! known now. A cartridge that never answers holds a look up for
//! [`GREETING_PATIENCE`] in its life and no other cartridge at all.
//!
//! A cartridge is started for what it can do once, for as long as what is
//! installed stays the same, however often it is looked for. Which cartridge is
//! greeted, and when, and what is gone by until it has answered, are the proved
//! model's (`formal/CapDAG/Bifaci/Greet.lean`, `Installed`); here the files are
//! read, the cartridges started and the time kept.

use crate::bifaci::cartridge_json::CartridgeJson;
use crate::bifaci::cartridge_repo::CartridgeChannel;
use crate::bifaci::host_check::HOST_PATIENCE;
use crate::bifaci::host_runtime::CARTRIDGE_START_TIMEOUT;
use crate::cartridge_discovery::{greet, scan, DiscoveredCartridge, DiscoveryIdentity, Scanned, GREETED_TOGETHER};
use crate::formal::bifaci::greet::{installed as model, Asked, Found, GoesBy, Installed, Stage};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};
use tokio::sync::watch;
use tokio::task::AbortHandle;
use tokio::time::Instant;

/// How long a look waits for a cartridge it found, from when it was first
/// found: what a host's check waits for a silent cartridge. One that has not
/// answered by then no longer counts among those greeted together either, so
/// however many are silent, the next is greeted.
pub const GREETING_PATIENCE: Duration = HOST_PATIENCE;

/// An installed cartridge, as far as it is known.
#[derive(Debug, Clone)]
pub enum InstalledCartridge {
    /// Classified: by what is on disk, or by what it said when it was started.
    Known(DiscoveredCartridge),
    /// Being greeted. `until_then` is what was known of the cartridge installed
    /// in its place before (an earlier version, or this one before its files
    /// changed or it was to be greeted anew), which stands until it answers.
    Greeting {
        version_dir: PathBuf,
        id: String,
        channel: CartridgeChannel,
        registry_url: Option<String>,
        version: String,
        until_then: Option<DiscoveredCartridge>,
    },
}

impl InstalledCartridge {
    /// What a host goes by now; `None` for one that has yet to say anything.
    pub fn into_known(self) -> Option<DiscoveredCartridge> {
        match self {
            Self::Known(known) => Some(known),
            Self::Greeting { until_then, .. } => until_then,
        }
    }
}

/// The files in `folder` as they are, in words that differ when one changes.
fn files(folder: &Path) -> String {
    fn add(folder: &Path, found: &mut BTreeMap<PathBuf, (u64, Option<SystemTime>)>) {
        // What cannot be looked at is left out; the next look differs if that
        // changes.
        let Ok(entries) = std::fs::read_dir(folder) else { return };
        for path in entries.filter_map(Result::ok).map(|entry| entry.path()) {
            let Ok(is) = std::fs::symlink_metadata(&path) else { continue };
            if is.is_dir() {
                add(&path, found);
            } else {
                found.insert(path, (is.len(), is.modified().ok()));
            }
        }
    }
    let mut found = BTreeMap::new();
    add(folder, &mut found);
    format!("{:x}", Sha256::digest(format!("{found:?}")))
}

/// The cartridges a host has to do with. Which of them is greeted, and what it
/// goes by meanwhile, is the model's `installed`; the rest is what that is
/// carried out with.
struct Greetings {
    installed: Installed,
    /// The cartridge in each version directory asked.
    cartridges: HashMap<String, (PathBuf, CartridgeJson)>,
    /// When each greeting's cartridge was found.
    found: HashMap<u64, Instant>,
    /// The greetings going on.
    going: HashMap<u64, AbortHandle>,
    /// The last answer of each cartridge.
    answers: HashMap<String, DiscoveredCartridge>,
}

fn nth(asked: &Asked) -> u64 {
    asked.nth.to_u64().expect("a host greets fewer than 2^64 times")
}

fn together() -> lungo::Nat {
    lungo::Nat::from(GREETED_TOGETHER as u64)
}

struct Inner {
    limit: Duration,
    greetings: Mutex<Greetings>,
    /// Counts the answers, for a look that waits.
    answers: watch::Sender<u64>,
    /// How many answers came that a look said were still to come.
    news: watch::Sender<u64>,
}

/// See the [module](self).
pub struct InstalledCartridges(Arc<Inner>);

impl Default for InstalledCartridges {
    fn default() -> Self {
        Self::giving(CARTRIDGE_START_TIMEOUT)
    }
}

impl InstalledCartridges {
    /// Giving each cartridge it starts `limit` to greet.
    fn giving(limit: Duration) -> Self {
        Self(Arc::new(Inner {
            limit,
            greetings: Mutex::new(Greetings {
                installed: model::nothing(),
                cartridges: HashMap::new(),
                found: HashMap::new(),
                going: HashMap::new(),
                answers: HashMap::new(),
            }),
            answers: watch::Sender::new(0),
            news: watch::Sender::new(0),
        }))
    }

    /// What is installed under `cartridges_root`, classified as
    /// [`crate::discover_cartridges`] does. Cartridges found for the first time
    /// are waited for, [`GREETING_PATIENCE`] at most; one that takes longer is
    /// [`InstalledCartridge::Greeting`], and [`news`](Self::news) says when a
    /// later look knows more.
    pub async fn look(&self, cartridges_root: &Path, identity: &DiscoveryIdentity) -> anyhow::Result<Vec<InstalledCartridge>> {
        self.look_at(cartridges_root, identity, false).await
    }

    /// [`look`](Self::look), greeting every cartridge anew that has answered,
    /// for whoever asks to try again.
    pub async fn look_anew(&self, cartridges_root: &Path, identity: &DiscoveryIdentity) -> anyhow::Result<Vec<InstalledCartridge>> {
        self.look_at(cartridges_root, identity, true).await
    }

    /// Changes each time a cartridge answers that a look said was still being
    /// greeted.
    pub fn news(&self) -> watch::Receiver<u64> {
        self.0.news.subscribe()
    }

    async fn look_at(&self, root: &Path, identity: &DiscoveryIdentity, anew: bool) -> anyhow::Result<Vec<InstalledCartridge>> {
        let mut answers = self.0.answers.subscribe();
        // Scanned and taken up as one, so of two looks the later scan stands.
        let places = {
            let mut greetings = self.0.greetings();
            let scanned = scan(root, identity)?;
            self.0.take_up(&mut greetings, scanned, anew)
        };
        loop {
            let now = Instant::now();
            let until = self.0.greetings().patience_ends().filter(|until| *until > now).max();
            let Some(until) = until else { break };
            if let Ok(changed) = tokio::time::timeout_at(until, answers.changed()).await {
                changed.expect("this holds the sender");
            }
        }
        let mut greetings = self.0.greetings();
        let looked = places.into_iter().filter_map(|place| greetings.stands(place)).collect();
        greetings.installed = model::told(greetings.installed.clone());
        Ok(looked)
    }
}

impl Drop for InstalledCartridges {
    fn drop(&mut self) {
        for (_, going) in self.0.greetings().going.drain() {
            going.abort();
        }
    }
}

/// Where a scan's cartridge stands, in the scan's order.
enum Place {
    Classified(DiscoveredCartridge),
    /// By its version directory.
    Asked(String),
}

impl Greetings {
    /// When the patience ends with each cartridge that has not answered.
    fn patience_ends(&self) -> impl Iterator<Item = Instant> + '_ {
        let open = self.installed.asked.iter().filter(|asked| asked.stage != Stage::Answered);
        open.map(|asked| self.found[&nth(asked)] + GREETING_PATIENCE)
    }

    /// How the cartridge at `place` stands now; `None` when a later look found
    /// it gone.
    fn stands(&self, place: Place) -> Option<InstalledCartridge> {
        let place = match place {
            Place::Classified(classified) => return Some(InstalledCartridge::Known(classified)),
            Place::Asked(place) => place,
        };
        let asked = self.installed.asked.iter().find(|asked| asked.found.place == place)?;
        let last_answer = || self.answers[&asked.found.cartridge].clone();
        let until_then = match model::goes_by(self.installed.clone(), asked.clone()) {
            GoesBy::ItsAnswer => return Some(InstalledCartridge::Known(last_answer())),
            GoesBy::TheLastAnswer => Some(last_answer()),
            GoesBy::NothingYet => None,
        };
        let (version_dir, cartridge) = self.cartridges[&place].clone();
        Some(InstalledCartridge::Greeting {
            version_dir,
            id: cartridge.name,
            channel: cartridge.channel,
            registry_url: cartridge.registry_url,
            version: cartridge.version,
            until_then,
        })
    }
}

impl Inner {
    fn greetings(&self) -> MutexGuard<'_, Greetings> {
        self.greetings.lock().expect("no greeting panics while it is written down")
    }

    /// Take up what a scan found.
    fn take_up(self: &Arc<Self>, greetings: &mut Greetings, scanned: Vec<Scanned>, anew: bool) -> Vec<Place> {
        let mut found: Vec<Found> = Vec::new();
        greetings.cartridges.clear();
        let places = scanned
            .into_iter()
            .map(|scanned| match scanned {
                Scanned::Classified(classified) => Place::Classified(classified),
                Scanned::ToGreet { version_dir, cartridge } => {
                    let place = version_dir.to_string_lossy().into_owned();
                    let name_dir = version_dir.parent().expect("a version directory is in its cartridge's name directory");
                    found.push(Found {
                        place: place.clone(),
                        cartridge: name_dir.to_string_lossy().into_owned(),
                        files: files(&version_dir),
                    });
                    greetings.cartridges.insert(place.clone(), (version_dir, cartridge));
                    Place::Asked(place)
                }
            })
            .collect();
        let installed = model::look(together(), anew, found.into_iter().collect(), greetings.installed.clone());
        self.carry_out(greetings, installed);
        places
    }

    /// The model stands at `installed` now: stop the greetings that are not to
    /// go on, and start those that are to and do not.
    fn carry_out(self: &Arc<Self>, greetings: &mut Greetings, installed: Installed) {
        let now = Instant::now();
        let asked: HashSet<u64> = installed.asked.iter().map(nth).collect();
        greetings.found.retain(|nth, _| asked.contains(nth));
        for nth in asked {
            greetings.found.entry(nth).or_insert(now);
        }
        greetings.answers.retain(|cartridge, _| installed.answers.contains(cartridge));

        let running = model::running(installed.clone());
        let to_go_on: HashSet<u64> = running.iter().map(nth).collect();
        greetings.going.retain(|nth, going| {
            let goes_on = to_go_on.contains(nth);
            if !goes_on {
                going.abort();
            }
            goes_on
        });
        for asked in running.iter() {
            let nth = nth(asked);
            if !greetings.going.contains_key(&nth) {
                let (version_dir, cartridge) = greetings.cartridges[&asked.found.place].clone();
                greetings.going.insert(nth, tokio::spawn(self.clone().greet(nth, version_dir, cartridge)).abort_handle());
            }
        }
        greetings.installed = installed;
    }

    /// The `nth` greeting: of the cartridge in `version_dir`.
    async fn greet(self: Arc<Self>, nth: u64, version_dir: PathBuf, cartridge: CartridgeJson) {
        let mut greeting = std::pin::pin!(greet(version_dir, cartridge, self.limit));
        let answer = match tokio::time::timeout(GREETING_PATIENCE, &mut greeting).await {
            Ok(answer) => answer,
            Err(_) => {
                {
                    let mut greetings = self.greetings();
                    let installed = model::late(together(), lungo::Nat::from(nth), greetings.installed.clone());
                    self.carry_out(&mut greetings, installed);
                }
                greeting.await
            }
        };
        let news = {
            let mut greetings = self.greetings();
            // One no longer awaited is of a cartridge that is gone or changed.
            let Some(asked) = model::awaited(lungo::Nat::from(nth), greetings.installed.clone()) else { return };
            greetings.answers.insert(asked.found.cartridge, answer);
            let installed = model::answered(together(), lungo::Nat::from(nth), greetings.installed.clone());
            self.carry_out(&mut greetings, installed);
            greetings.installed.news.to_u64().expect("a host greets fewer than 2^64 times")
        };
        self.answers.send_modify(|count| *count += 1);
        self.news.send_if_modified(|told| std::mem::replace(told, news) != news);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::bifaci::relay_switch::CartridgeAttachmentErrorKind;
    use crate::cartridge_discovery::tests::{dev_cartridge_json, install_fixture, nightly_dev_identity};
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use tempfile::{tempdir, TempDir};

    /// An install directory of shell scripts, and beside it what they say and
    /// how often each was started.
    struct Installed {
        root: TempDir,
        kept: TempDir,
    }

    impl Installed {
        fn new() -> Self {
            Self { root: tempdir().unwrap(), kept: tempdir().unwrap() }
        }

        /// Install version `version` of `name`, a script that `does` this once
        /// it wrote down that it was started.
        fn place(&self, name: &str, version: &str, does: &str) -> PathBuf {
            let json = dev_cartridge_json("nightly", 1)
                .replace(r#""name":"cart""#, &format!(r#""name":"{name}""#))
                .replace(r#""version":"1.0.0""#, &format!(r#""version":"{version}""#));
            install_fixture(self.root.path(), "dev", "nightly", name, version, Some(&json), "cart");
            let version_dir = self
                .root
                .path()
                .join("dev")
                .join(format!("v{}", crate::CARTRIDGE_REGISTRY_VERSION))
                .join("nightly")
                .join(name)
                .join(version);
            let entry = version_dir.join("cart");
            fs::write(&entry, format!("#!/bin/sh\necho {version} >> '{}'\n{does}\n", self.starts_at(name).display())).unwrap();
            fs::set_permissions(&entry, fs::Permissions::from_mode(0o755)).unwrap();
            version_dir
        }

        fn starts_at(&self, name: &str) -> PathBuf {
            self.kept.path().join(format!("{name}.starts"))
        }

        fn starts(&self, name: &str) -> usize {
            fs::read_to_string(self.starts_at(name)).map_or(0, |starts| starts.lines().count())
        }

        /// What a script does that greets its host.
        fn greets(&self) -> String {
            let manifest = serde_json::json!({
                "name": "cart", "version": "1.0.0", "channel": "nightly",
                "registry_url": null, "description": "Greets", "cap_groups": [],
            });
            let hello = crate::Frame::hello_with_manifest(
                &crate::Limits::default(),
                manifest.to_string().as_bytes(),
                &Default::default(),
            );
            let hello = crate::encode_frame(&hello).unwrap();
            let mut said = (hello.len() as u32).to_be_bytes().to_vec();
            said.extend(hello);
            let said_at = self.kept.path().join("hello");
            fs::write(&said_at, said).unwrap();
            format!("cat '{}'\nexec sleep 300", said_at.display())
        }

        async fn look(&self, installed: &InstalledCartridges) -> Vec<InstalledCartridge> {
            installed.look(self.root.path(), &nightly_dev_identity()).await.unwrap()
        }
    }

    /// The version `name` runs as now, if it runs.
    fn runs(looked: &[InstalledCartridge], name: &str) -> Option<String> {
        looked.iter().find_map(|found| match found.clone().into_known()? {
            DiscoveredCartridge::Directory { id, version, .. } if id == name => Some(version),
            _ => None,
        })
    }

    const SILENT: &str = "exec sleep 300";

    // TEST25076: More silent installed cartridges than are greeted together hold no other back: one that greets is found by the news within a few seconds of the first look, which itself takes no longer than its patience, and each was started once
    #[tokio::test]
    async fn test25076_however_many_are_silent_the_next_is_greeted() {
        // Placed at once, it takes the place of the first that is silent; a
        // little later others have taken every place again.
        tokio::join!(the_next_is_greeted(Duration::ZERO), the_next_is_greeted(Duration::from_millis(300)));
    }

    async fn the_next_is_greeted(placed_after: Duration) {
        let on_disk = Installed::new();
        let silent: Vec<String> = (0..GREETED_TOGETHER * 2).map(|n| format!("a-silent-{n}")).collect();
        for name in &silent {
            on_disk.place(name, "1.0.0", SILENT);
        }
        let installed = InstalledCartridges::default();
        let mut news = installed.news();
        let began = Instant::now();
        let first = on_disk.look(&installed).await;
        assert!(began.elapsed() < GREETING_PATIENCE * 2, "{:?}", began.elapsed());
        assert_eq!(first.len(), silent.len());
        assert!(first.iter().all(|found| matches!(found, InstalledCartridge::Greeting { until_then: None, .. })));

        tokio::time::sleep(placed_after).await;
        on_disk.place("good", "1.0.0", &on_disk.greets());
        let ends = Instant::now() + GREETING_PATIENCE * 5;
        loop {
            let looked = on_disk.look(&installed).await;
            if runs(&looked, "good").is_some() {
                break;
            }
            let good: Vec<_> = looked.iter().filter(|found| format!("{found:?}").contains("/good/")).collect();
            assert!(matches!(good[..], [InstalledCartridge::Greeting { .. }]), "it failed: {good:?}");
            let came = tokio::time::timeout_at(ends, news.changed()).await;
            came.unwrap_or_else(|_| panic!("it waited for the silent ones, started {} times", on_disk.starts("good"))).unwrap();
        }
        // Those already waited for cost a later look nothing.
        let began = Instant::now();
        on_disk.look(&installed).await;
        assert!(began.elapsed() < GREETING_PATIENCE / 2, "{:?}", began.elapsed());
        // The disk's order says who comes first, so silent ones may be started
        // after it.
        let names: Vec<&str> = silent.iter().map(String::as_str).chain(["good"]).collect();
        let ends = Instant::now() + GREETING_PATIENCE * 5;
        while names.iter().any(|name| on_disk.starts(name) == 0) && Instant::now() < ends {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        for name in names {
            assert_eq!(on_disk.starts(name), 1, "{name}");
        }
    }

    // TEST25077: An update that has not greeted yet leaves the installed version serving, and replaces it once it has; a version that is removed is gone at once
    #[tokio::test]
    async fn test25077_an_update_being_greeted_leaves_the_earlier_version_serving() {
        let on_disk = Installed::new();
        on_disk.place("cart", "1.0.0", &on_disk.greets());
        let installed = InstalledCartridges::default();
        let mut news = installed.news();
        assert_eq!(runs(&on_disk.look(&installed).await, "cart").as_deref(), Some("1.0.0"));

        let update = on_disk.place("cart", "2.0.0", &format!("sleep 3\n{}", on_disk.greets()));
        let looked = on_disk.look(&installed).await;
        assert!(matches!(&looked[..], [InstalledCartridge::Greeting { version, .. }] if version == "2.0.0"), "{looked:?}");
        assert_eq!(runs(&looked, "cart").as_deref(), Some("1.0.0"));
        tokio::time::timeout(Duration::from_secs(10), news.changed()).await.expect("its answer is news").unwrap();
        assert_eq!(runs(&on_disk.look(&installed).await, "cart").as_deref(), Some("2.0.0"));

        fs::remove_dir_all(update.parent().unwrap()).unwrap();
        assert!(on_disk.look(&installed).await.is_empty());
    }

    // TEST25078: A cartridge that failed to greet is not started again by a look, and is by one made anew or once its files change; what it said before stands meanwhile
    #[tokio::test]
    async fn test25078_a_failed_cartridge_is_tried_again_only_for_a_reason() {
        let on_disk = Installed::new();
        on_disk.place("cart", "1.0.0", "exit 3");
        let installed = InstalledCartridges::giving(Duration::from_secs(4));
        let failed = |looked: &[InstalledCartridge]| match looked[0].clone().into_known() {
            Some(DiscoveredCartridge::Incompatible { error, .. }) => {
                assert_eq!(error.kind, CartridgeAttachmentErrorKind::HandshakeFailed);
                error.message
            }
            other => panic!("it does not run: {other:?}"),
        };
        for _ in 0..3 {
            failed(&on_disk.look(&installed).await);
        }
        assert_eq!(on_disk.starts("cart"), 1);
        installed.look_anew(on_disk.root.path(), &nightly_dev_identity()).await.unwrap();
        assert_eq!(on_disk.starts("cart"), 2);

        // Another way to fail: silent, until the time it is given runs out.
        let mut news = installed.news();
        on_disk.place("cart", "1.0.0", SILENT);
        let looked = on_disk.look(&installed).await;
        assert!(matches!(looked[0], InstalledCartridge::Greeting { .. }), "{looked:?}");
        assert!(!failed(&looked).contains("did not greet"), "what it said before stands");
        tokio::time::timeout(Duration::from_secs(10), news.changed()).await.expect("that it failed is news").unwrap();
        assert!(failed(&on_disk.look(&installed).await).contains("did not greet its host within 4 s"));
        assert_eq!(on_disk.starts("cart"), 3);
    }
}
