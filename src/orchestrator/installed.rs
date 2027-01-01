//! What a command makes of the cartridges installed on this machine.
//!
//! One decider: a cartridge is used exactly when a look at the installed cartridges
//! attaches it ([`crate::cartridge_discovery`]), which is what `capdag cartridge
//! list` shows. Here is what that means for a capability that is needed: who
//! provides it, which refused cartridge is named for it, and which one ends the
//! command. An unknown is never taken for a no: a cartridge that has never said what
//! it can do may provide anything.

use crate::bifaci::trust::DEV_SLUG;
use crate::bifaci::relay_switch::{CartridgeAttachmentError, CartridgeAttachmentErrorKind};
use crate::cartridge_discovery::DiscoveredCartridge;
use crate::cartridge_greetings::Greetings;
use crate::CapUrn;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// What is known of the installed cartridges before a run asks: what the command's
/// own look found, and where what they said is kept. With no look, whoever needs one
/// makes it.
#[derive(Debug, Clone, Default)]
pub struct KnownInstalled {
    pub(crate) greetings: Arc<Greetings>,
    pub(crate) found: Option<Vec<DiscoveredCartridge>>,
}

impl KnownInstalled {
    /// What a look found, whose cartridges say what they can do in `greetings`.
    pub fn found(found: Vec<DiscoveredCartridge>, greetings: Arc<Greetings>) -> Self {
        Self { greetings, found: Some(found) }
    }
}

/// A capability that is needed, and which provided ones meet the need.
#[derive(Debug, Clone, Copy)]
pub enum Need<'a> {
    /// This very capability: a run's own, which names one.
    Cap(&'a CapUrn),
    /// Any that serves this request: a cartridge's call.
    Call(&'a CapUrn),
}

impl Need<'_> {
    fn urn(&self) -> &CapUrn {
        match self {
            Need::Cap(urn) | Need::Call(urn) => urn,
        }
    }

    fn met_by(&self, provided: &CapUrn) -> bool {
        match self {
            Need::Cap(urn) => provided.is_equivalent(urn),
            Need::Call(request) => provided.is_dispatchable(request),
        }
    }
}

/// An installed cartridge that is not used, and that a needed capability is, or may
/// be, provided by.
#[derive(Debug, Clone, PartialEq)]
pub struct NotUsed {
    pub id: String,
    pub version: String,
    pub version_dir: PathBuf,
    pub why: CartridgeAttachmentError,
    /// The capability that is needed.
    pub cap_urn: String,
    /// Whether the cartridge is known to provide it; otherwise nobody knows, since it
    /// has never said what it can do.
    pub known: bool,
    /// What a person does about it.
    pub hint: String,
}

impl NotUsed {
    /// [`why_said`] of it, on one line.
    pub fn why_on_one_line(&self) -> String {
        why_said(&self.why).split_whitespace().collect::<Vec<_>>().join(" ")
    }

    /// Whether it is for what it did, or has yet to do, when it was started.
    pub fn is_of_its_start(&self) -> bool {
        is_of_its_start(&self.why)
    }

    /// Where it was installed from, as `--from` names it: `dev`, or its registry's
    /// folder.
    pub fn from(&self) -> &str {
        folder_of(&self.version_dir).unwrap_or_default()
    }
}

impl std::fmt::Display for NotUsed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { id, version, cap_urn, .. } = self;
        match self.known {
            true => write!(f, "the installed {id} {version}, which provides {cap_urn}, is not used: {}", why_said(&self.why)),
            false => write!(
                f,
                "nothing in use here provides {cap_urn}, and the installed {id} {version}, which may, is not used: {}",
                why_said(&self.why)
            ),
        }
    }
}

/// Why a cartridge is not used, as a person is told it. Every kind but these is
/// said by its message alone; what a cartridge did when it was started is said
/// plainly first, and its host's own words are the details.
pub fn why_said(error: &CartridgeAttachmentError) -> String {
    let plainly = match error.kind {
        CartridgeAttachmentErrorKind::HandshakeFailed => "It did not answer when it was started.",
        CartridgeAttachmentErrorKind::IdentityRejected => "It did not pass the check capdag makes when it starts a cartridge.",
        // A command waits for the greetings; one it left has not had its turn.
        CartridgeAttachmentErrorKind::AwaitsGreeting => {
            return "It was never used, and its turn to say what it can do has not come yet. The next command starts it.".to_string()
        }
        _ => return error.message.clone(),
    };
    format!("{plainly} `capdag cartridge list` tries it again. {}", error.message)
}

/// Whether `error` is of what a cartridge did, or has yet to do, when it was
/// started; its files are then as they should be.
pub(crate) fn is_of_its_start(error: &CartridgeAttachmentError) -> bool {
    use CartridgeAttachmentErrorKind::{AwaitsGreeting, HandshakeFailed, IdentityRejected};
    matches!(error.kind, HandshakeFailed | IdentityRejected | AwaitsGreeting)
}

/// The name of the folder of the cartridges root that `version_dir`
/// (`{folder}/v{n}/{channel}/{id}/{version}`) is under: `dev`, or its registry's.
fn folder_of(version_dir: &Path) -> Option<&str> {
    version_dir.ancestors().nth(4)?.file_name()?.to_str()
}

/// Whether it was installed from a developer's project, and not from a registry.
pub fn is_dev(found: &DiscoveredCartridge) -> bool {
    folder_of(found.version_dir()) == Some(DEV_SLUG)
}

/// The ones that are meant of `installed`, in its order: of several installs of one
/// cartridge, by its registry, channel and id, the attached one, whatever refused copy
/// or misplaced one lies in a folder that sorts before its own; and where none is
/// attached, the one in the folder of its name.
fn meant<'a>(installed: impl Iterator<Item = &'a DiscoveredCartridge>) -> Vec<&'a DiscoveredCartridge> {
    let all: Vec<&DiscoveredCartridge> = installed.collect();
    let of_one = |found: &DiscoveredCartridge| -> Vec<&'a DiscoveredCartridge> {
        all.iter().copied().filter(|other| other.install() == found.install()).collect()
    };
    let attached = |found: &DiscoveredCartridge| matches!(found, DiscoveredCartridge::Directory { .. });
    let in_own_folder = |found: &DiscoveredCartridge| {
        crate::cartridge_discovery::in_its_own_folder(found.version_dir(), &found.address().id)
    };
    all.iter()
        .copied()
        .filter(|found| {
            let several = of_one(found);
            let one = several
                .iter()
                .find(|other| attached(other))
                .or_else(|| several.iter().find(|other| in_own_folder(other)))
                .unwrap_or(&several[0]);
            attached(found) || std::ptr::eq(*one, *found)
        })
        .collect()
}

/// The dev cartridges that are meant of `installed`.
fn dev(installed: &[DiscoveredCartridge]) -> Vec<&DiscoveredCartridge> {
    meant(installed.iter().filter(|found| is_dev(found)))
}

/// Those of the registry at `registry_url` that are meant of `installed`.
fn of_registry<'a>(registry_url: Option<&str>, installed: &'a [DiscoveredCartridge]) -> Vec<&'a DiscoveredCartridge> {
    meant(installed.iter().filter(|found| {
        !is_dev(found) && registry_url.is_some() && found.address().registry_url.as_deref() == registry_url
    }))
}

/// Whether it may meet `need`: `None` when nobody knows.
fn provides(found: &DiscoveredCartridge, need: Need) -> Option<bool> {
    match found {
        DiscoveredCartridge::Directory { cap_groups, .. } => {
            Some(cap_groups.iter().flat_map(|group| &group.caps).any(|cap| need.met_by(&cap.urn)))
        }
        DiscoveredCartridge::Incompatible { declared_caps, .. } if declared_caps.is_empty() => None,
        DiscoveredCartridge::Incompatible { declared_caps, .. } => Some(declared_caps.iter().any(|cap| need.met_by(cap))),
    }
}

/// `found`, where it is refused or held back, as the one that what needs `cap_urn` is
/// without.
pub(crate) fn not_used(found: &DiscoveredCartridge, cap_urn: &str, known: bool) -> Option<NotUsed> {
    let DiscoveredCartridge::Incompatible { id, version, version_dir, error, .. } = found else { return None };
    let again = match error.kind {
        CartridgeAttachmentErrorKind::AwaitsGreeting => "run the command again",
        _ if is_of_its_start(error) => "capdag cartridge list, which tries it again",
        _ => "",
    };
    // A command removes a cartridge by its name, and so the folder of that name: one
    // in another folder is named by it.
    let own_folder = crate::cartridge_discovery::in_its_own_folder(version_dir, id);
    let replace = match (own_folder, is_dev(found)) {
        (true, true) => format!("to run without it: capdag cartridge remove {id} --from={}", DEV_SLUG),
        (true, false) => format!(
            "replace it with the registry's: {}",
            super::executor::replace_refused_cartridge(id, version_dir)
        ),
        (false, _) => format!("remove the folder {}", version_dir.parent().unwrap_or(version_dir).display()),
    };
    let hint = if again.is_empty() { replace } else { format!("{again}; or {replace}") };
    Some(NotUsed {
        id: id.clone(),
        version: version.clone(),
        version_dir: version_dir.clone(),
        why: error.clone(),
        cap_urn: cap_urn.to_string(),
        known,
        hint,
    })
}

/// The dev cartridge that a needed capability is taken from.
#[derive(Debug)]
pub enum FromDev<'a> {
    /// One the command line names, by its place among those given.
    Given(usize),
    Installed(&'a DiscoveredCartridge),
    /// None is known to provide it.
    Nobody,
}

/// The dev cartridge `need` is met by: one of `given`, by what each provides, or one
/// of `installed`. It comes before the bundle and the registry; so where it is
/// refused, the need is not met by another in its place, and that one is the error.
pub fn from_dev<'a>(
    given: &[Vec<CapUrn>],
    installed: &'a [DiscoveredCartridge],
    need: Need,
) -> Result<FromDev<'a>, Box<NotUsed>> {
    enum Who<'a> {
        Given(usize),
        Installed(&'a DiscoveredCartridge),
    }
    let given = given.iter().enumerate().flat_map(|(at, caps)| caps.iter().map(move |cap| (Who::Given(at), cap.clone())));
    let installed = dev(installed).into_iter().flat_map(|found| {
        let caps: Vec<CapUrn> = match found {
            DiscoveredCartridge::Directory { cap_groups, .. } => crate::cartridge_greetings::cap_urns(cap_groups),
            DiscoveredCartridge::Incompatible { declared_caps, .. } => declared_caps.clone(),
        };
        caps.into_iter().map(move |cap| (Who::Installed(found), cap))
    });
    let (who, caps): (Vec<Who>, Vec<CapUrn>) = given.chain(installed).unzip();
    let chosen = match need {
        Need::Cap(_) => caps.iter().position(|cap| need.met_by(cap)),
        Need::Call(request) => CapUrn::select(&caps, request),
    };
    match chosen.map(|at| &who[at]) {
        None => Ok(FromDev::Nobody),
        Some(Who::Given(at)) => Ok(FromDev::Given(*at)),
        Some(Who::Installed(found)) => match not_used(found, &need.urn().to_string(), true) {
            Some(refused) => Err(Box::new(refused)),
            None => Ok(FromDev::Installed(found)),
        },
    }
}

/// The dev cartridges of `installed` that nobody knows to provide what is needed, or
/// not to: one of them may be the one that was meant.
pub fn unknown_dev(installed: &[DiscoveredCartridge], need: Need) -> Vec<NotUsed> {
    dev(installed)
        .into_iter()
        .filter(|found| provides(found, need).is_none())
        .filter_map(|found| not_used(found, &need.urn().to_string(), false))
        .collect()
}

/// The same of the cartridges installed from the registry at `registry_url`, where what
/// that lists is not known either: no network, and no manifest of it kept here.
pub fn unknown_of_registry(registry_url: Option<&str>, installed: &[DiscoveredCartridge], need: Need) -> Vec<NotUsed> {
    of_registry(registry_url, installed)
        .into_iter()
        .filter(|found| provides(found, need).is_none())
        .filter_map(|found| not_used(found, &need.urn().to_string(), false))
        .collect()
}

/// Which of a registry's cartridges that provide a needed capability it is met by.
#[derive(Debug, PartialEq)]
pub enum FromRegistry {
    /// These, which are installed.
    Installed(Vec<String>),
    /// None that runs as it is: these are installed for another capdag, and are
    /// brought up to date.
    Outdated(Vec<String>),
    /// None is installed.
    Nobody,
}

/// What meets `need` of the cartridges `listed`, by their ids, which the registry at
/// `registry_url` says provide it, and the refused ones among them that it is met
/// without. Where only refused ones are installed, the first is the error.
pub fn from_registry(
    listed: &[String],
    registry_url: Option<&str>,
    installed: &[DiscoveredCartridge],
    need: Need,
) -> Result<(FromRegistry, Vec<NotUsed>), Box<NotUsed>> {
    let here = of_registry(registry_url, installed);
    let (mut runs, mut outdated, mut refused) = (Vec::new(), Vec::new(), Vec::new());
    for id in listed {
        match here.iter().copied().find(|found| found.address().id == *id) {
            None => {}
            Some(found) if found.needs_update() => outdated.push(id.clone()),
            Some(found) => match not_used(found, &need.urn().to_string(), true) {
                Some(one) => refused.push(one),
                None => runs.push(id.clone()),
            },
        }
    }
    if !runs.is_empty() {
        return Ok((FromRegistry::Installed(runs), refused));
    }
    if !outdated.is_empty() {
        return Ok((FromRegistry::Outdated(outdated), refused));
    }
    match refused.into_iter().next() {
        Some(refused) => Err(Box::new(refused)),
        None => Ok((FromRegistry::Nobody, Vec::new())),
    }
}

/// The cartridges installed from the registry at `registry_url`, by their ids, that
/// are known to meet `need`, whether or not they are used.
pub fn known_of_registry(registry_url: Option<&str>, installed: &[DiscoveredCartridge], need: Need) -> Vec<String> {
    of_registry(registry_url, installed)
        .into_iter()
        .filter(|found| provides(found, need) == Some(true))
        .map(|found| found.address().id)
        .collect()
}

/// The capability an installed dev cartridge calls `alias`, and the cartridge's version
/// folder. One a run does not use is not looked in: what it may call so is
/// [`refused_dev`]'s to say.
pub fn dev_cap_named<'a>(installed: &'a [DiscoveredCartridge], alias: &str) -> Option<(&'a crate::Cap, &'a Path)> {
    installed.iter().filter(|found| is_dev(found)).find_map(|found| match found {
        DiscoveredCartridge::Directory { cap_groups, version_dir, .. } => cap_groups
            .iter()
            .flat_map(|group| &group.caps)
            .find(|cap| cap.get_aliases().iter().any(|own| own == alias))
            .map(|cap| (cap, version_dir.as_path())),
        DiscoveredCartridge::Incompatible { .. } => None,
    })
}

/// The dev cartridges that are not used, any of which may be the one that calls a
/// capability `alias`: what a refused one calls its own is not known.
pub fn refused_dev(installed: &[DiscoveredCartridge], alias: &str) -> Vec<NotUsed> {
    dev(installed).into_iter().filter_map(|found| not_used(found, alias, false)).collect()
}

/// Of `listed`, the cartridges of the registry at `registry_url` that are installed and
/// did not answer, or not as they have to, when they were started.
pub(crate) fn silent_of_registry(listed: &[String], registry_url: Option<&str>, installed: &[DiscoveredCartridge]) -> Vec<String> {
    use CartridgeAttachmentErrorKind::{HandshakeFailed, IdentityRejected};
    of_registry(registry_url, installed)
        .into_iter()
        .filter(|found| matches!(found, DiscoveredCartridge::Incompatible { error, .. } if matches!(error.kind, HandshakeFailed | IdentityRejected)))
        .map(|found| found.address().id)
        .filter(|id| listed.contains(id))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bifaci::cartridge_repo::CartridgeChannel;

    const REGISTRY: &str = "https://cartridges.example/manifest";
    const WANTED: &str = r#"cap:in="media:enc=utf8";shout;out="media:enc=utf8""#;
    const WIDER: &str = r#"cap:in="media:";shout;out="media:enc=utf8""#;
    const OTHER: &str = r#"cap:in="media:enc=utf8";whisper;out="media:enc=utf8""#;

    fn urn(text: &str) -> CapUrn {
        CapUrn::from_string(text).unwrap()
    }

    /// The cartridge `id`, installed from the registry unless it is a `dev` one, which
    /// said it has `caps`, or nothing yet; refused for `kind`, or attached.
    fn cartridge(id: &str, dev: bool, caps: &[&str], kind: Option<CartridgeAttachmentErrorKind>) -> DiscoveredCartridge {
        let version_dir = PathBuf::from(format!("/capdag/cartridges/{}/v7/nightly/{id}/1.0.0", if dev { "dev" } else { "cartridges.example" }));
        let (id, version, channel) = (id.to_string(), "1.0.0".to_string(), CartridgeChannel::Nightly);
        let (registry_url, sha256) = ((!dev).then(|| REGISTRY.to_string()), "a".repeat(64));
        match kind {
            None => DiscoveredCartridge::Directory {
                entry_point: version_dir.join("cart"),
                interpreter: None,
                version_dir,
                id,
                channel,
                registry_url,
                version,
                cap_groups: vec![crate::CapGroup {
                    name: "own".to_string(),
                    caps: caps.iter().map(|cap| crate::Cap::new(urn(cap), "Cap".to_string(), Vec::new())).collect(),
                    adapter_urns: Vec::new(),
                }],
                sha256,
                bundled: false,
                replaced: false,
            },
            Some(kind) => DiscoveredCartridge::Incompatible {
                version_dir,
                id,
                channel,
                registry_url,
                version,
                sha256,
                declared_caps: caps.iter().map(|cap| urn(cap)).collect(),
                error: CartridgeAttachmentError { kind, message: format!("its words for {kind:?}"), detected_at_unix_seconds: 1 },
            },
        }
    }

    // TEST25300: who provides a capability that is needed, and which refused cartridge
    // is named for it. A refused dev cartridge known to provide it ends the need,
    // whoever else does; one that may is never taken for one that does not; one known
    // not to is not named. Of the registry's, those refused are gone without while
    // another serves, and end the need where none does. A run's own capability is met
    // by that one alone, and a cartridge's call by any that serves it. Every kind a
    // cartridge is refused for is said in the words a list says it in.
    #[test]
    fn test25300_a_need_is_met_or_says_which_refused_cartridge_it_is_for() {
        use CartridgeAttachmentErrorKind::*;
        let wanted = urn(WANTED);
        let need = Need::Cap(&wanted);
        let refused = |id: &str, dev: bool, caps: &[&str]| cartridge(id, dev, caps, Some(HandshakeFailed));

        let sound = cartridge("b", true, &[WANTED], None);
        let taken = |given: &[Vec<CapUrn>], here: &[DiscoveredCartridge]| match from_dev(given, here, need) {
            Ok(FromDev::Given(at)) => format!("given {at}"),
            Ok(FromDev::Installed(found)) => found.address().id,
            Ok(FromDev::Nobody) => "nobody".to_string(),
            Err(stop) => format!("stops for {}, {}", stop.id, stop.known),
        };
        assert_eq!(taken(&[], &[sound.clone()]), "b");
        assert_eq!(taken(&[], &[refused("a", true, &[WANTED]), sound.clone()]), "stops for a, true");
        assert_eq!(taken(&[vec![wanted.clone()]], &[refused("a", true, &[WANTED])]), "given 0");
        assert_eq!(taken(&[], &[refused("a", true, &[OTHER]), refused("c", true, &[]), cartridge("r", false, &[WANTED], None)]), "nobody");

        // Whom nobody knows: one that never said what it can do, held back or not.
        let here = [
            refused("quiet", true, &[]),
            cartridge("waits", true, &[], Some(AwaitsGreeting)),
            refused("whispers", true, &[OTHER]),
            refused("registrys", false, &[]),
            sound.clone(),
        ];
        let unknown: Vec<(String, bool)> = unknown_dev(&here, need).into_iter().map(|one| (one.id, one.known)).collect();
        assert_eq!(unknown, [("quiet".to_string(), false), ("waits".to_string(), false)]);

        let listed = ["r1".to_string(), "r2".to_string(), "r3".to_string()];
        let of_registry = |here: &[DiscoveredCartridge]| match from_registry(&listed, Some(REGISTRY), here, need) {
            Ok((from, without)) => (format!("{from:?}"), without.into_iter().map(|one| one.id).collect::<Vec<_>>()),
            Err(stop) => (format!("stops for {}, {}", stop.id, stop.known), Vec::new()),
        };
        let (runs, old) = (cartridge("r2", false, &[WANTED], None), cartridge("r3", false, &[], Some(FabricManifestVersionMismatch)));
        let quiet = refused("r1", false, &[]);
        assert_eq!(of_registry(&[quiet.clone(), runs, old.clone()]), (r#"Installed(["r2"])"#.to_string(), vec!["r1".to_string()]));
        assert_eq!(of_registry(&[quiet.clone(), old]), (r#"Outdated(["r3"])"#.to_string(), vec!["r1".to_string()]));
        assert_eq!(of_registry(&[quiet]).0, "stops for r1, true");
        assert_eq!(of_registry(&[refused("r1", true, &[]), cartridge("else", false, &[WANTED], None)]).0, "Nobody");

        // A copy, or a misplaced one, in a folder that sorts first is not what is meant
        // where the cartridge itself is installed: not when it is attached, and not as
        // the reason when it is refused too. Only its own folder is named to be removed.
        let in_folder = |folder: &str, mut found: DiscoveredCartridge| {
            let (DiscoveredCartridge::Directory { version_dir, .. } | DiscoveredCartridge::Incompatible { version_dir, .. }) = &mut found;
            *version_dir = version_dir.parent().unwrap().with_file_name(folder).join("1.0.0");
            found
        };
        for dev in [true, false] {
            let other = |kind| in_folder("a-copy", cartridge("r1", dev, &[WANTED], Some(kind)));
            let decides = |here: &[DiscoveredCartridge]| match dev {
                true => from_dev(&[], here, need).map(|from| matches!(from, FromDev::Installed(_))),
                false => from_registry(&listed, Some(REGISTRY), here, need)
                    .map(|(from, without)| from == FromRegistry::Installed(vec!["r1".to_string()]) && without.is_empty()),
            };
            for kind in [Duplicate, Misplaced] {
                let with_own = [other(kind), cartridge("r1", dev, &[WANTED], None)];
                assert!(decides(&with_own).unwrap());
                assert!(unknown_dev(&with_own, need).is_empty() && refused_dev(&with_own, "shout").is_empty());
                let both_refused = [other(kind), cartridge("r1", dev, &[WANTED], Some(Disabled))];
                assert_eq!(decides(&both_refused).unwrap_err().why.kind, Disabled);
                let alone = decides(&[other(kind)]).unwrap_err();
                assert!(alone.hint.starts_with("remove the folder ") && alone.hint.ends_with("/a-copy"), "{}", alone.hint);
            }
        }

        let wider = [cartridge("wider", true, &[WIDER], None)];
        assert!(matches!(from_dev(&[], &wider, need), Ok(FromDev::Nobody)), "a run's own capability is that one");
        assert!(matches!(from_dev(&[], &wider, Need::Call(&wanted)), Ok(FromDev::Installed(_))), "any that serves answers a call");

        for kind in [
            Incompatible, ManifestInvalid, HandshakeFailed, IdentityRejected, EntryPointMissing, Quarantined, Misplaced, NotListed,
            Disabled, RegistryUnverified, AwaitsGreeting, FabricManifestVersionMismatch, Duplicate,
        ] {
            let found = [cartridge("one", true, &[WANTED], Some(kind))];
            let DiscoveredCartridge::Incompatible { error, .. } = &found[0] else { unreachable!() };
            let stop = from_dev(&[], &found, need).expect_err("it is refused");
            assert!(stop.to_string().ends_with(&format!("is not used: {}", why_said(error))), "{stop}");
            assert!(stop.hint.contains("capdag cartridge remove one --from=dev"), "{}", stop.hint);
            let own_words = why_said(error).contains(&error.message);
            assert_eq!(own_words, kind != AwaitsGreeting, "{kind:?}");
            assert_eq!(why_said(error) != error.message, is_of_its_start(error), "{kind:?}");
        }
    }
}
