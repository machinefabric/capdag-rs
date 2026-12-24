//! devices — the choices a live feed's kind offers on this machine.
//!
//! A live-feed selector's `device` is a STABLE id: what a backend lists here
//! and resolves when it opens the feed. A client never asks a person to type
//! it; it offers this list. The id survives a device being renamed or the
//! system's list being reordered, so a saved selector never opens another
//! device than the one chosen.
//!
//! Each device carries the capture settings it accepts, each a closed set of
//! choices: what a choice sets in the selector's `params`, and the params it
//! requires to be offered (a camera's frame rates depend on the size it
//! captures at). A setting left unchosen is the device's own default.
//!
//! The same record is what a cartridge's own live family answers to its
//! family's `listed_by` cap: instruments of a quote stream are listed exactly
//! as microphones are.

use std::collections::BTreeMap;

use crate::bifaci::cartridge_runtime::RuntimeError;

/// One choice of a capture setting.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaptureChoice {
    /// What a person reads: "48 kHz", "1280 × 720", "30 fps".
    pub label: String,
    /// The selector params this choice sets.
    pub params: BTreeMap<String, u64>,
    /// The params that must hold for this choice to be offered; empty when
    /// it is offered whatever else is chosen. A required param left unchosen
    /// does not withhold the choice: the device's own default may hold it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub requires: BTreeMap<String, u64>,
}

/// A capture setting a device accepts: a closed set of choices.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaptureSetting {
    /// The setting's name: `sample_rate`, `channels`, `size`, `framerate`.
    pub name: String,
    /// What a person reads: "Sample rate", "Resolution".
    pub title: String,
    pub choices: Vec<CaptureChoice>,
}

/// One device (or, for a cartridge's own family, one source) of a live
/// feed's kind.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LiveDevice {
    /// The stable id the selector's `device` holds.
    pub id: String,
    /// What a person reads: the device's own name.
    pub name: String,
    /// Whether this is the one the system gives as its default — the device
    /// a selector that names none opens.
    pub is_default: bool,
    #[serde(default)]
    pub settings: Vec<CaptureSetting>,
    /// What completes the id, for a source whose own choices cannot be
    /// listed (a quote source's symbols): the selector's `device` is then
    /// `<id><separator><part>`. Absent, the id is the whole device.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part: Option<DevicePart>,
}

/// The typed part that completes a device's id.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DevicePart {
    /// What the part is called: "Symbol".
    pub label: String,
    /// How it is written for this device: "A Coinbase product, as BTC-USD".
    pub hint: String,
    /// What joins the id and the part: "/".
    pub separator: String,
    /// A regular expression the whole part must match, when the device
    /// takes only some spellings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
}

/// What a live feed's kind offers on this machine.
///
/// `noun` is what one device of the kind is called (`microphone`, `camera`,
/// `instrument`), for a client to say "no microphone is connected".
/// `unavailable` says why this machine cannot capture the kind at all (a
/// platform with no capture backend for it, a build without device capture);
/// it is then the only answer and `devices` is empty. Otherwise `devices` is
/// every device of the kind, the default first and the rest by name; an empty
/// list means the machine has none.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LiveDeviceList {
    pub noun: String,
    pub devices: Vec<LiveDevice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable: Option<String>,
}

impl LiveDeviceList {
    /// The kind cannot be captured on this machine, for `reason`.
    pub fn unavailable(noun: &str, reason: impl Into<String>) -> Self {
        Self {
            noun: noun.to_string(),
            devices: Vec::new(),
            unavailable: Some(reason.into()),
        }
    }

    /// The devices found, put in the order a person is offered them: the
    /// default first, then the others by name. A list that breaks the
    /// record's rules (see [`LiveDeviceList::check`]) is an error.
    pub fn of(noun: &str, mut devices: Vec<LiveDevice>) -> Result<Self, RuntimeError> {
        devices.sort_by(|a, b| {
            b.is_default
                .cmp(&a.is_default)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                .then_with(|| a.id.cmp(&b.id))
        });
        let list = Self {
            noun: noun.to_string(),
            devices,
            unavailable: None,
        };
        list.check()?;
        Ok(list)
    }

    /// Read the list a cartridge's `listed_by` cap answered. It must be this
    /// record, by these rules, already in order.
    pub fn parse(bytes: &[u8]) -> Result<Self, RuntimeError> {
        let list: Self = serde_json::from_slice(bytes).map_err(|e| {
            RuntimeError::Handler(format!(
                "a live feed's device list is not a device-list record: {e} (value: {})",
                String::from_utf8_lossy(bytes)
            ))
        })?;
        list.answered()
    }

    /// A list a lister answered, held to the record's rules and order.
    pub fn answered(self) -> Result<Self, RuntimeError> {
        self.check()?;
        if self.unavailable.is_none() && Self::of(&self.noun, self.devices.clone())?.devices != self.devices {
            return Err(RuntimeError::Handler(
                "a live feed's device list must give the default device first and the \
                 others by name"
                    .to_string(),
            ));
        }
        Ok(self)
    }

    /// The record's rules: `noun` names the kind; `unavailable` stands alone;
    /// every device has an id and a name; no two share an id; at most one is
    /// the default; a typed part has a label, a hint, a separator and, when it
    /// has one, a pattern that is a regular expression; every
    /// setting has a name, a title and choices, each choice a label and at
    /// least one param, and no two choices of a setting set the same params
    /// under the same requirements.
    pub fn check(&self) -> Result<(), RuntimeError> {
        let fail = |what: String| Err(RuntimeError::Handler(format!("live feed device list: {what}")));
        if self.noun.trim().is_empty() {
            return fail("`noun` must say what one device of the kind is called".to_string());
        }
        if let Some(reason) = &self.unavailable {
            if reason.trim().is_empty() {
                return fail("`unavailable` must say why".to_string());
            }
            if !self.devices.is_empty() {
                return fail("a kind that is unavailable lists no devices".to_string());
            }
            return Ok(());
        }
        let mut ids = std::collections::BTreeSet::new();
        let mut defaults = 0;
        for device in &self.devices {
            if device.id.is_empty() {
                return fail(format!("device '{}' has no id", device.name));
            }
            if device.name.trim().is_empty() {
                return fail(format!("device '{}' has no name", device.id));
            }
            if !ids.insert(device.id.as_str()) {
                return fail(format!("two devices share the id '{}'", device.id));
            }
            if device.is_default {
                defaults += 1;
            }
            if let Some(part) = &device.part {
                if part.label.trim().is_empty() || part.hint.trim().is_empty() || part.separator.is_empty() {
                    return fail(format!("device '{}' has a part with no label, hint or separator", device.id));
                }
                if let Some(pattern) = &part.pattern {
                    if let Err(e) = regex::Regex::new(&format!("^(?:{pattern})$")) {
                        return fail(format!("device '{}' has a part pattern that is no regular expression: {e}", device.id));
                    }
                }
            }
            let mut names = std::collections::BTreeSet::new();
            for setting in &device.settings {
                if setting.name.is_empty() || setting.title.trim().is_empty() {
                    return fail(format!("device '{}' has a setting with no name or title", device.id));
                }
                if !names.insert(setting.name.as_str()) {
                    return fail(format!("device '{}' lists the setting '{}' twice", device.id, setting.name));
                }
                if setting.choices.is_empty() {
                    return fail(format!("setting '{}' of device '{}' offers no choice", setting.name, device.id));
                }
                let mut seen = std::collections::BTreeSet::new();
                for choice in &setting.choices {
                    if choice.label.trim().is_empty() || choice.params.is_empty() {
                        return fail(format!(
                            "a choice of setting '{}' of device '{}' has no label or sets no param",
                            setting.name, device.id
                        ));
                    }
                    if !seen.insert((&choice.params, &choice.requires)) {
                        return fail(format!(
                            "setting '{}' of device '{}' offers '{}' twice",
                            setting.name, device.id, choice.label
                        ));
                    }
                }
            }
        }
        if defaults > 1 {
            return fail("more than one device is the default".to_string());
        }
        Ok(())
    }
}

/// The sample rates a microphone feed delivers. Capture resamples whatever
/// the device gives to the rate asked for, so every device offers each.
const SAMPLE_RATES: [u64; 7] = [8_000, 16_000, 22_050, 24_000, 32_000, 44_100, 48_000];

/// The settings every microphone offers: the rate and channel count its PCM
/// is delivered at (capture converts to them).
pub fn microphone_settings() -> Vec<CaptureSetting> {
    let khz = |rate: u64| {
        if rate % 1000 == 0 {
            format!("{} kHz", rate / 1000)
        } else {
            format!("{} kHz", rate as f64 / 1000.0)
        }
    };
    vec![
        CaptureSetting {
            name: "sample_rate".to_string(),
            title: "Sample rate".to_string(),
            choices: SAMPLE_RATES
                .iter()
                .map(|&rate| CaptureChoice {
                    label: khz(rate),
                    params: BTreeMap::from([("sample_rate".to_string(), rate)]),
                    requires: BTreeMap::new(),
                })
                .collect(),
        },
        CaptureSetting {
            name: "channels".to_string(),
            title: "Channels".to_string(),
            choices: [(1u64, "Mono"), (2, "Stereo")]
                .iter()
                .map(|&(channels, label)| CaptureChoice {
                    label: label.to_string(),
                    params: BTreeMap::from([("channels".to_string(), channels)]),
                    requires: BTreeMap::new(),
                })
                .collect(),
        },
    ]
}

/// One capture mode a camera offers: a size and the frame rates it gives at
/// that size.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CameraMode {
    pub width: u64,
    pub height: u64,
    pub framerates: Vec<u64>,
}

/// A camera's settings from the modes it offers: its sizes, largest first,
/// and for each size the frame rates it gives there, fastest first. A camera
/// that reports no mode offers no setting: it captures at its own.
pub fn camera_settings(modes: &[CameraMode]) -> Vec<CaptureSetting> {
    let mut sizes: BTreeMap<(u64, u64), std::collections::BTreeSet<u64>> = BTreeMap::new();
    for mode in modes {
        if mode.width == 0 || mode.height == 0 {
            continue;
        }
        sizes
            .entry((mode.width, mode.height))
            .or_default()
            .extend(mode.framerates.iter().copied().filter(|&rate| rate > 0));
    }
    if sizes.is_empty() {
        return Vec::new();
    }
    let mut ordered: Vec<_> = sizes.into_iter().collect();
    ordered.sort_by(|((aw, ah), _), ((bw, bh), _)| (bw * bh, bw).cmp(&(aw * ah, aw)));
    let size_params = |w: u64, h: u64| {
        BTreeMap::from([("width".to_string(), w), ("height".to_string(), h)])
    };
    let size = CaptureSetting {
        name: "size".to_string(),
        title: "Resolution".to_string(),
        choices: ordered
            .iter()
            .map(|((w, h), _)| CaptureChoice {
                label: format!("{w} × {h}"),
                params: size_params(*w, *h),
                requires: BTreeMap::new(),
            })
            .collect(),
    };
    let rates: Vec<CaptureChoice> = ordered
        .iter()
        .flat_map(|((w, h), rates)| {
            rates.iter().rev().map(move |&rate| CaptureChoice {
                label: format!("{rate} fps"),
                params: BTreeMap::from([("framerate".to_string(), rate)]),
                requires: size_params(*w, *h),
            })
        })
        .collect();
    let mut settings = vec![size];
    if !rates.is_empty() {
        settings.push(CaptureSetting {
            name: "framerate".to_string(),
            title: "Frame rate".to_string(),
            choices: rates,
        });
    }
    settings
}

/// What the system answers when asked whether this app may use a kind of
/// device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureAccess {
    Granted,
    /// Denied by its person, or by a policy of the machine.
    Denied,
    /// Nobody has been asked yet.
    NotAsked,
}

/// Why macOS did not give the `noun` called `device`, in a person's words.
/// `said` is macOS's own reason, when it gave one. Permission, and the `pane`
/// of its settings, are named only when macOS answered that it is what is
/// missing.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn refusal_words(
    noun: &str,
    device: &str,
    pane: &str,
    access: CaptureAccess,
    said: Option<&str>,
) -> String {
    let why = said.map(|said| format!(": {said}")).unwrap_or_default();
    match access {
        CaptureAccess::Denied => format!(
            "this app is not allowed to use the {noun} '{device}': allow it under System Settings › Privacy & \
             Security › {pane}, and run again"
        ),
        CaptureAccess::NotAsked => format!(
            "macOS did not give the {noun} '{device}'{why}. It has not been asked yet whether this app may use \
             it: run again and answer its question"
        ),
        CaptureAccess::Granted => format!(
            "macOS did not give the {noun} '{device}'{why}. This app is allowed to use it: another app may hold \
             it, or it was disconnected"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // TEST7478: a device macOS does not give is reported for what macOS
    // answered about access, each of its three answers: permission is named as
    // what is missing only when it was denied or not yet asked for, and the
    // settings page only when it was denied.
    #[test]
    fn test7478_permission_is_named_only_when_it_is_what_is_missing() {
        let words = |access| refusal_words("microphone", "Jabra", "Microphone", access, Some("Cannot use Jabra"));
        let granted = words(CaptureAccess::Granted);
        assert!(granted.contains("Jabra") && granted.contains("Cannot use Jabra"), "{granted}");
        assert!(granted.contains("is allowed") && !granted.contains("Privacy"), "{granted}");
        let denied = words(CaptureAccess::Denied);
        assert!(denied.contains("not allowed") && denied.contains("Privacy & Security › Microphone"), "{denied}");
        let not_asked = words(CaptureAccess::NotAsked);
        assert!(not_asked.contains("has not been asked") && !not_asked.contains("Privacy"), "{not_asked}");
    }

    fn device(id: &str, name: &str, is_default: bool) -> LiveDevice {
        LiveDevice {
            id: id.to_string(),
            name: name.to_string(),
            is_default,
            settings: Vec::new(),
            part: None,
        }
    }

    // TEST23700: a device list puts the system default first and the others
    // by name, whatever order the system gave them in, and refuses a list
    // with two defaults or two devices sharing an id.
    #[test]
    fn test23700_device_list_orders_default_first_then_by_name() {
        let list = LiveDeviceList::of("microphone", vec![
            device("usb-b", "Zoom H1", false),
            device("usb-a", "Blue Yeti", false),
            device("builtin", "MacBook Pro Microphone", true),
            device("usb-c", "airPods", false),
        ])
        .expect("a valid list");
        let ids: Vec<&str> = list.devices.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(ids, ["builtin", "usb-c", "usb-a", "usb-b"]);

        let two_defaults = LiveDeviceList::of("microphone", vec![device("a", "A", true), device("b", "B", true)]);
        assert!(two_defaults.unwrap_err().to_string().contains("more than one device is the default"));
        let shared_id = LiveDeviceList::of("microphone", vec![device("a", "A", false), device("a", "B", false)]);
        assert!(shared_id.unwrap_err().to_string().contains("two devices share the id 'a'"));
    }

    // TEST23701: a camera's settings offer its sizes largest first and, per
    // size, the frame rates it gives there, each rate requiring its size; a
    // microphone offers the rates and channel counts capture converts to.
    #[test]
    fn test23701_capture_settings_are_closed_choices() {
        let settings = camera_settings(&[
            CameraMode { width: 640, height: 480, framerates: vec![15, 30] },
            CameraMode { width: 1920, height: 1080, framerates: vec![5] },
            CameraMode { width: 640, height: 480, framerates: vec![30, 60] },
        ]);
        assert_eq!(settings.len(), 2);
        let labels = |s: &CaptureSetting| s.choices.iter().map(|c| c.label.clone()).collect::<Vec<_>>();
        assert_eq!(settings[0].name, "size");
        assert_eq!(labels(&settings[0]), ["1920 × 1080", "640 × 480"]);
        assert_eq!(settings[1].name, "framerate");
        assert_eq!(labels(&settings[1]), ["5 fps", "60 fps", "30 fps", "15 fps"]);
        let sixty = &settings[1].choices[1];
        assert_eq!(sixty.params, BTreeMap::from([("framerate".to_string(), 60)]));
        assert_eq!(
            sixty.requires,
            BTreeMap::from([("width".to_string(), 640), ("height".to_string(), 480)])
        );
        assert!(camera_settings(&[]).is_empty(), "a camera with no reported mode offers no setting");

        let mic = microphone_settings();
        assert_eq!(mic[0].name, "sample_rate");
        assert!(labels(&mic[0]).contains(&"44.1 kHz".to_string()));
        assert!(labels(&mic[0]).contains(&"48 kHz".to_string()));
        assert_eq!(labels(&mic[1]), ["Mono", "Stereo"]);
        LiveDeviceList::of("microphone", vec![LiveDevice {
            id: "m".to_string(),
            name: "Mic".to_string(),
            is_default: true,
            settings: mic,
            part: None,
        }])
        .expect("the microphone settings keep the record's rules");
    }

    // TEST23702: a cartridge's answer is read by the same rules: in order,
    // `unavailable` alone, nothing unknown, a typed part well formed — and a
    // misordered or malformed answer is refused, saying what is wrong.
    #[test]
    fn test23702_listed_answer_is_checked() {
        let ok = br#"{"noun":"instrument","devices":[{"id":"coinbase/BTC-USD","name":"Bitcoin (Coinbase)","is_default":true},{"id":"coinbase/ETH-USD","name":"Ether (Coinbase)","is_default":false}]}"#;
        let list = LiveDeviceList::parse(ok).expect("an ordered answer reads");
        assert_eq!(list.devices[0].id, "coinbase/BTC-USD");

        let misordered = br#"{"noun":"instrument","devices":[{"id":"b","name":"B","is_default":false},{"id":"a","name":"A","is_default":false}]}"#;
        assert!(LiveDeviceList::parse(misordered).unwrap_err().to_string().contains("the others by name"));
        let both = br#"{"noun":"instrument","devices":[{"id":"a","name":"A","is_default":false}],"unavailable":"no network"}"#;
        assert!(LiveDeviceList::parse(both).unwrap_err().to_string().contains("lists no devices"));
        let unknown = br#"{"noun":"instrument","devices":[],"extra":1}"#;
        assert!(LiveDeviceList::parse(unknown).unwrap_err().to_string().contains("not a device-list record"));
        let sources = br#"{"noun":"quote source","devices":[{"id":"coinbase","name":"Coinbase","is_default":false,"part":{"label":"Symbol","hint":"A Coinbase product, as BTC-USD","separator":"/"}},{"id":"kraken","name":"Kraken","is_default":false,"part":{"label":"Symbol","hint":"A pair, as BTC/USD","separator":"/","pattern":"[A-Z0-9]+/[A-Z0-9]+"}}]}"#;
        let list = LiveDeviceList::parse(sources).expect("sources completed by a typed symbol read");
        assert_eq!(list.devices[1].part.as_ref().and_then(|p| p.pattern.as_deref()), Some("[A-Z0-9]+/[A-Z0-9]+"));
        let bad_pattern = br#"{"noun":"quote source","devices":[{"id":"x","name":"X","is_default":false,"part":{"label":"Symbol","hint":"h","separator":"/","pattern":"[unclosed"}}]}"#;
        assert!(LiveDeviceList::parse(bad_pattern).unwrap_err().to_string().contains("no regular expression"));
        let empty = LiveDeviceList::parse(br#"{"noun":"instrument","devices":[]}"#).expect("no device is an answer");
        assert!(empty.devices.is_empty() && empty.unavailable.is_none());
    }
}
