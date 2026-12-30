//! The check a relay switch makes of a cartridge host before it routes to it.
//!
//! The switch calls the identity cap of the host's cartridges and compares the
//! echoes. Which cartridge is checked next, and when the host is ready, is the
//! proved model's (`formal/CapDAG/Bifaci/Ready.lean`); [`HostCheck`] keeps what
//! that is decided from: the checks made, what each came to, and the time. It
//! sends and reads nothing: a host being joined is checked on its connection,
//! one already joined through the switch's routing, and both say here which
//! probe was sent and which frame came.

use std::time::Duration;

use tokio::time::Instant;

use crate::bifaci::frame::{Frame, MessageId};
use crate::bifaci::io::IdentityEcho;
use crate::bifaci::relay_switch::{CartridgeAddress, InstalledCartridgeRecord, IDENTITY_PROBE_TIMEOUT};
use crate::formal::bifaci::ready::{self as model, Standing};

/// How long a host is asked one cartridge at a time, from its first check.
/// Past it every attached cartridge not yet asked is asked at once, so
/// cartridges that say nothing cost their host this long and no longer,
/// however many there are. A cartridge that works is started and answers in far
/// less, so a host whose first one works starts no other for its check.
pub(crate) const HOST_PATIENCE: Duration = Duration::from_secs(2);

/// What a switch does next about a host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HostNext {
    /// Check these cartridges, side by side.
    Check(Vec<CartridgeAddress>),
    /// Wait for a frame, at most until then.
    Wait(Instant),
    Ready,
    /// The host answered no check at all, with why for each.
    Unanswered(String),
}

/// A cartridge that did not pass its check, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CheckFailure {
    pub cartridge: CartridgeAddress,
    pub why: String,
}

#[derive(Debug)]
struct Check {
    cartridge: CartridgeAddress,
    key: (MessageId, MessageId),
    echo: IdentityEcho,
    asked: Instant,
    standing: Standing,
}

/// The checks made of one host.
#[derive(Debug, Default)]
pub(crate) struct HostCheck {
    checks: Vec<Check>,
    reasons: Vec<String>,
}

impl HostCheck {
    /// When the host's patience ends, once a check was made.
    fn patience_ends(&self) -> Option<Instant> {
        self.checks.first().map(|check| check.asked + HOST_PATIENCE)
    }

    /// What to do next, of a host that holds `cartridges` now.
    pub fn next(&self, cartridges: &[InstalledCartridgeRecord]) -> HostNext {
        let now = Instant::now();
        let spent = self.patience_ends().is_some_and(|ends| ends <= now);
        // Each cartridge the host lists, and then each checked that it no
        // longer lists: its check still ends, and still says of the host
        // whether it answers.
        let listed = cartridges.iter().map(|cartridge| {
            match self.checks.iter().find(|check| check.cartridge.names(cartridge)) {
                Some(check) => check.standing.clone(),
                None if cartridge.attachment_error.is_none() => Standing::Unasked,
                None => Standing::Refused,
            }
        });
        let unlisted = self
            .checks
            .iter()
            .filter(|check| !cartridges.iter().any(|cartridge| check.cartridge.names(cartridge)))
            .map(|check| check.standing.clone());
        let host: Vec<Standing> = listed.chain(unlisted).collect();
        match model::next(spent, host.into()) {
            model::Next::Ready => HostNext::Ready,
            model::Next::Unanswered => HostNext::Unanswered(self.reasons.join("; ")),
            model::Next::Check { places } => HostNext::Check(
                places
                    .into_iter()
                    .map(|place| {
                        let place = place.to_u64().expect("a place in the host's own list") as usize;
                        CartridgeAddress::of(&cartridges[place])
                    })
                    .collect(),
            ),
            model::Next::Wait => {
                let limits = self.open().map(|check| check.asked + IDENTITY_PROBE_TIMEOUT);
                let patience = self.patience_ends().filter(|_| !spent);
                HostNext::Wait(limits.chain(patience).min().expect("a switch waits only for a check it made"))
            }
        }
    }

    /// `cartridge` is asked, by the request `key` (its XID and RID).
    pub fn asked(&mut self, cartridge: CartridgeAddress, key: (MessageId, MessageId)) {
        self.checks.push(Check {
            cartridge,
            key,
            echo: IdentityEcho::default(),
            asked: Instant::now(),
            standing: Standing::Asked,
        });
    }

    /// A frame came: what it says of the check it answers. One that answers
    /// none under way says nothing.
    pub fn answered(&mut self, frame: &Frame) -> Option<CheckFailure> {
        let check =
            self.checks.iter_mut().find(|check| check.standing == Standing::Asked && check.key.1 == frame.id)?;
        match check.echo.accept(frame) {
            Ok(None) => None,
            Ok(Some(())) => {
                check.standing = Standing::Passed;
                None
            }
            Err(e) => {
                check.standing = Standing::Failed;
                let why = format!("identity verification failed: {e}");
                self.reasons.push(why.clone());
                Some(CheckFailure { cartridge: check.cartridge.clone(), why })
            }
        }
    }

    /// End the checks nothing has answered in time.
    pub fn overdue(&mut self) -> Vec<CheckFailure> {
        let now = Instant::now();
        let mut failures = Vec::new();
        for check in &mut self.checks {
            if check.standing == Standing::Asked && check.asked + IDENTITY_PROBE_TIMEOUT <= now {
                check.standing = Standing::Silent;
                let why = format!("identity verification timed out after {IDENTITY_PROBE_TIMEOUT:?}");
                self.reasons.push(why.clone());
                failures.push(CheckFailure { cartridge: check.cartridge.clone(), why });
            }
        }
        failures
    }

    fn open(&self) -> impl Iterator<Item = &Check> {
        self.checks.iter().filter(|check| check.standing == Standing::Asked)
    }

    /// The checks nothing has answered yet: the cartridge and the request.
    pub fn unanswered(&self) -> Vec<(CartridgeAddress, (MessageId, MessageId))> {
        self.open().map(|check| (check.cartridge.clone(), check.key.clone())).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bifaci::relay_switch::{CartridgeAttachmentError, CartridgeAttachmentErrorKind};
    use crate::AttributionClass;

    fn record(id: &str) -> InstalledCartridgeRecord {
        serde_json::from_value(serde_json::json!({
            "registry_url": null,
            "channel": "release",
            "id": id,
            "version": "1.0.0",
            "sha256": "a".repeat(64),
            "cap_groups": []
        }))
        .expect("the record parses")
    }

    fn refused(id: &str) -> InstalledCartridgeRecord {
        let mut record = record(id);
        record.attachment_error = Some(CartridgeAttachmentError {
            kind: CartridgeAttachmentErrorKind::Duplicate,
            message: format!("{id} is refused"),
            detected_at_unix_seconds: 0,
        });
        record
    }

    /// Ask every cartridge `next` says to, and answer their ids.
    fn ask(check: &mut HostCheck, host: &[InstalledCartridgeRecord]) -> Vec<String> {
        let HostNext::Check(targets) = check.next(host) else { return Vec::new() };
        targets
            .into_iter()
            .map(|target| {
                let id = target.id.clone();
                check.asked(target, (MessageId::Uint(1), MessageId::new_uuid()));
                id
            })
            .collect()
    }

    fn broken(check: &HostCheck, id: &str) -> Frame {
        let (_, (_, rid)) = check.unanswered().into_iter().find(|(cartridge, _)| cartridge.id == id).expect("it was asked");
        Frame::err(rid, "BROKEN", AttributionClass::Environment, "it is broken", None)
    }

    // TEST7424: whether a host is ready, and which of its cartridges are
    // checked next. The first attached one is, in attach order, past those the
    // host refused; one that fails leaves the next to be checked. A host with
    // none left to check is ready; one that answered no check is not.
    #[tokio::test(start_paused = true)]
    async fn test7424_a_host_is_checked_by_its_attached_cartridges_in_turn() {
        let host = [refused("twin"), record("first"), record("second")];
        let mut check = HostCheck::default();
        assert_eq!(HostCheck::default().next(&host[..1]), HostNext::Ready, "nothing attached is not checked");
        assert_eq!(ask(&mut check, &host), ["first"]);
        assert!(matches!(check.next(&host), HostNext::Wait(_)), "one at a time");
        let failure = check.answered(&broken(&check, "first")).expect("it did not pass");
        assert_eq!(failure.cartridge.id, "first");
        assert!(failure.why.contains("it is broken"), "{}", failure.why);
        assert_eq!(ask(&mut check, &host), ["second"]);

        // Nothing answers the second: the host answered one check, so it is
        // ready with nothing attached.
        let HostNext::Wait(until) = check.next(&host) else { panic!("the second is waited for") };
        tokio::time::sleep_until(until).await;
        assert!(check.overdue().is_empty(), "its patience ends before the check does");
        let HostNext::Wait(until) = check.next(&host) else { panic!("the second is still waited for") };
        tokio::time::sleep_until(until).await;
        assert_eq!(check.overdue().len(), 1);
        assert_eq!(check.next(&host), HostNext::Ready);

        // A host that answers none is not ready, also when it stops listing
        // the one that was asked.
        let mut check = HostCheck::default();
        assert_eq!(ask(&mut check, &host[1..2]), ["first"]);
        tokio::time::sleep(IDENTITY_PROBE_TIMEOUT).await;
        check.overdue();
        for held in [&host[1..2], &host[..1]] {
            assert!(matches!(check.next(held), HostNext::Unanswered(why) if why.contains("timed out")));
        }
    }

    // TEST25068: past a host's patience every cartridge not yet asked is asked
    // at once, so what silent ones cost does not grow with their number.
    #[tokio::test(start_paused = true)]
    async fn test25068_past_its_patience_a_host_is_asked_every_cartridge_at_once() {
        let host: Vec<_> = (0..20).map(|n| record(&format!("c{n}"))).collect();
        let mut check = HostCheck::default();
        let began = Instant::now();
        assert_eq!(ask(&mut check, &host), ["c0"]);
        let HostNext::Wait(until) = check.next(&host) else { panic!("the first is waited for") };
        assert_eq!(until, began + HOST_PATIENCE);
        tokio::time::sleep_until(until).await;
        assert_eq!(ask(&mut check, &host).len(), 19, "all the others, at once");
        assert!(matches!(check.next(&host), HostNext::Wait(_)));
    }

    // TEST25069: the check keeps the model's rule: for every host of up to
    // three cartridges, within its patience and past it, it does next what the
    // model's table says.
    #[tokio::test(start_paused = true)]
    async fn test25069_a_host_check_does_what_the_model_says() {
        let rows = crate::bifaci::conformance_tests::rows("ready");
        assert_eq!(rows.len(), 518);
        for row in rows {
            let standings: Vec<&str> = row["host"].as_array().unwrap().iter().map(|s| s.as_str().unwrap()).collect();
            let host: Vec<_> = standings
                .iter()
                .enumerate()
                .map(|(n, standing)| if *standing == "refused" { refused(&format!("c{n}")) } else { record(&format!("c{n}")) })
                .collect();
            let spent = row["spent"].as_bool().unwrap();
            let mut check = HostCheck::default();
            for (cartridge, standing) in host.iter().zip(&standings) {
                let standing = match *standing {
                    "unasked" | "refused" => continue,
                    "asked" => Standing::Asked,
                    "passed" => Standing::Passed,
                    "failed" => Standing::Failed,
                    "silent" => Standing::Silent,
                    other => panic!("no standing '{other}'"),
                };
                check.asked(CartridgeAddress::of(cartridge), (MessageId::Uint(1), MessageId::new_uuid()));
                check.checks.last_mut().unwrap().standing = standing;
            }
            // A host's patience runs from its first check: one not asked yet
            // has all of it.
            if spent && check.checks.is_empty() {
                continue;
            }
            if spent {
                tokio::time::sleep(HOST_PATIENCE).await;
            }
            let next = match check.next(&host) {
                HostNext::Ready => serde_json::json!("ready"),
                HostNext::Unanswered(_) => serde_json::json!("unanswered"),
                HostNext::Wait(_) => serde_json::json!("wait"),
                HostNext::Check(targets) => {
                    let places: Vec<usize> = targets
                        .iter()
                        .map(|target| host.iter().position(|cartridge| target.names(cartridge)).unwrap())
                        .collect();
                    serde_json::json!({ "check": places })
                }
            };
            assert_eq!(next, row["next"], "{row}");
        }
    }
}
