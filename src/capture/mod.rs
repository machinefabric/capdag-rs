//! capture — DEVICE-reference transport resolution (13.2 §Reference Media,
//! live family; 13.2 §Live feeds).
//!
//! The device analog of file-path reading: a cap declares an arg whose urn
//! is the live REFERENCE and whose `stdin` source is the CONTENT the feed
//! delivers, or takes the content at its main input. The HOST that runs the
//! plan — the engine, the CLI — opens every device feed of a run when the run
//! starts and streams the content to the cap that consumes it as that cap's
//! ordinary input stream; a cartridge never opens a device. The op (or the
//! engine's region driver) is transport-blind.
//!
//! The set of DEVICE backends is closed and known at compile time,
//! dispatched by reference-URN family in plain code below — exactly as file
//! paths are read by plain code. A live family that is not a device is a
//! cartridge's own: it registers the family and its opener with its
//! runtime (`bifaci::live_feed::LiveFamilies`), which opens it. The hardware
//! backends (microphone, webcam) sit behind the `capture` cargo feature (they
//! carry the vendored ffmpeg device stack), which only hosts are built with;
//! the deterministic synthetic feed is always built. A reference whose family
//! has no backend — or a hardware family in a build without the feature — is
//! a HARD, named error, never a silent empty feed.
//!
//! A family can be WITHHELD from a release ([`withheld`]): it keeps its name
//! and its content, so nothing else can take them, and this release neither
//! lists, plans from nor opens it. The webcam is, and [`NO_CAMERA`] says so.

pub mod devices;
pub mod synthetic;

// The Linux listings' logic is built everywhere, so its tests run on every
// platform; only a Linux capture build reads real devices with it.
#[cfg_attr(not(all(feature = "capture", target_os = "linux")), allow(dead_code))]
mod alsa;
#[cfg(all(feature = "capture", target_os = "macos"))]
mod avfoundation;
#[cfg_attr(not(all(feature = "capture", target_os = "linux")), allow(dead_code))]
mod v4l2;
#[cfg(feature = "capture")]
pub mod microphone;
#[cfg(feature = "capture")]
pub mod webcam;

use std::sync::atomic::AtomicU64;
use std::sync::Arc;

use crate::bifaci::cartridge_runtime::RuntimeError;
use crate::bifaci::live_feed::{bridge_feed, LiveFeedSelector, OpenedFeed, MEDIA_LIVE_SYNTHETIC};
use crate::urn::media_urn::MediaUrn;

pub use devices::{CaptureChoice, CaptureSetting, DevicePart, LiveDevice, LiveDeviceList};
pub use synthetic::MEDIA_FEED_FRAMES;

/// The microphone reference family (stable regardless of the `capture`
/// feature — content pairing must be answerable in every build).
pub const MICROPHONE_REFERENCE: &str = "media:audio;live;microphone";
/// The content a resolved microphone feed delivers.
pub const MICROPHONE_CONTENT: &str = "media:audio;audio-frames;pcm";
/// The webcam reference family.
pub const WEBCAM_REFERENCE: &str = "media:image;live;webcam";
/// The content a resolved webcam feed delivers.
pub const WEBCAM_CONTENT: &str = "media:image;video-frame";

/// The reference of every device family this codebase resolves: the families a
/// cartridge's own live family may not cover.
pub const DEVICE_FAMILIES: [&str; 3] = [MEDIA_LIVE_SYNTHETIC, MICROPHONE_REFERENCE, WEBCAM_REFERENCE];

/// Why nothing runs on a camera in this release: the one text every refusal
/// of it says.
pub const NO_CAMERA: &str = "this release has no camera";

/// The device families this release withholds, each with the content its feed
/// would deliver and why it is refused. THE one place that decides it: the
/// fabric's live sources ([`FabricRegistry::live_source_defs`]), the devices
/// listed, and every opening of a device ask [`withheld`]. A family offered
/// again is taken out of here, and nothing else changes.
///
/// [`FabricRegistry::live_source_defs`]: crate::FabricRegistry::live_source_defs
const WITHHELD: &[(&str, &str, &str)] = &[(WEBCAM_REFERENCE, WEBCAM_CONTENT, NO_CAMERA)];

fn covers(pattern: &str, urn: &MediaUrn) -> bool {
    MediaUrn::from_string(pattern)
        .expect("BUG: capture family constant is an invalid media URN")
        .accepts(urn)
}

/// Why this release refuses the live reference `reference`, when it names a
/// device family the release withholds; `None` for every other reference.
pub fn withheld(reference: &MediaUrn) -> Option<&'static str> {
    WITHHELD.iter().find(|(family, _, _)| covers(family, reference)).map(|(_, _, why)| *why)
}

/// Why nothing can be given to an input that takes `media`, when what it takes
/// is what only a withheld device family delivers: a machine made for the
/// device. `None` for every other type.
pub fn withheld_content(media: &MediaUrn) -> Option<&'static str> {
    WITHHELD.iter().find(|(_, content, _)| covers(content, media)).map(|(_, _, why)| *why)
}

/// The closed set of device families this codebase can resolve.
enum Backend {
    Synthetic,
    Microphone,
    Webcam,
}

fn backend_for(reference: &MediaUrn) -> Option<Backend> {
    let matches = |pattern: &str| covers(pattern, reference);
    if matches(MEDIA_LIVE_SYNTHETIC) {
        Some(Backend::Synthetic)
    } else if matches(MICROPHONE_REFERENCE) {
        Some(Backend::Microphone)
    } else if matches(WEBCAM_REFERENCE) {
        Some(Backend::Webcam)
    } else {
        None
    }
}

/// The CONTENT urn a reference's resolved feed delivers, when the
/// reference belongs to a known device family. Used by main-input
/// resolution: the content urn must conform to the consuming arg's
/// declared urn. Answerable in EVERY build (the pairing is knowledge, the
/// device stack is not needed to state it).
pub fn content_urn_for(reference: &MediaUrn) -> Option<&'static str> {
    match backend_for(reference)? {
        Backend::Synthetic => Some(MEDIA_FEED_FRAMES),
        Backend::Microphone => Some(MICROPHONE_CONTENT),
        Backend::Webcam => Some(WEBCAM_CONTENT),
    }
}

/// A device a live reference names that cannot be used until a person acts: it
/// is not there, the system does not allow it, or another app holds it. The
/// device is what the run was given, so the failure is the input's
/// (docs/failure-taxonomy.md): trying again changes nothing.
#[cfg(feature = "capture")]
pub(crate) fn device_unavailable(message: String) -> RuntimeError {
    RuntimeError::Classified {
        code: crate::EngineCode::LiveDeviceUnavailable.as_str().to_string(),
        class: crate::failure::AttributionClass::Input,
        message,
        arg_urn: None,
        hint: None,
    }
}

/// A capture setting the device's family does not take: the run's
/// configuration is what is wrong, so the failure is the input's.
#[cfg(feature = "capture")]
pub(crate) fn setting_refused(message: String) -> RuntimeError {
    RuntimeError::Classified {
        code: crate::EngineCode::InvalidRequest.as_str().to_string(),
        class: crate::failure::AttributionClass::Input,
        message,
        arg_urn: None,
        hint: None,
    }
}

/// Open the device a live reference names: refuse a family this release
/// withholds ([`withheld`]), else dispatch to the family's backend and bridge
/// capture → bounded delivery (ring, overrun policy, stop conditions — see
/// [`bridge_feed`]). `overruns_total` is the opening
/// host's overrun counter for the feed; the feed's own count is in its tally.
pub fn open(
    reference_urn: &str,
    selector: LiveFeedSelector,
    overruns_total: Arc<AtomicU64>,
) -> Result<OpenedFeed, RuntimeError> {
    let reference = MediaUrn::from_string(reference_urn).map_err(|e| {
        RuntimeError::Handler(format!(
            "live-feed reference URN '{}' is not a valid media URN: {}",
            reference_urn, e
        ))
    })?;
    let backend = backend_for(&reference).ok_or_else(|| {
        RuntimeError::Handler(format!(
            "no capture backend exists for live reference '{}' — it is not a \
             known device family (microphone, webcam, synthetic)",
            reference_urn
        ))
    })?;
    if let Some(why) = withheld(&reference) {
        return Err(RuntimeError::Classified {
            code: crate::EngineCode::InvalidRequest.as_str().to_string(),
            class: crate::failure::AttributionClass::Input,
            message: why.to_string(),
            arg_urn: None,
            hint: None,
        });
    }
    match backend {
        Backend::Synthetic => bridge_feed(selector, overruns_total, synthetic::open),
        #[cfg(feature = "capture")]
        Backend::Microphone => bridge_feed(selector, overruns_total, microphone::open),
        #[cfg(feature = "capture")]
        Backend::Webcam => bridge_feed(selector, overruns_total, webcam::open),
        #[cfg(not(feature = "capture"))]
        Backend::Microphone | Backend::Webcam => Err(RuntimeError::Handler(format!(
            "this build has no device capture (capdag built without the 'capture' \
             feature) — live reference '{}' cannot be opened here; run it through \
             a capture-capable host",
            reference_urn
        ))),
    }
}

/// The devices of the kind a live reference names, on this machine: what a
/// client offers for the selector's `device`, with the capture settings each
/// accepts. A family with no capture backend here — a platform or build
/// without one — or that this release withholds answers why it is
/// unavailable; a reference that is not a device family is a hard, named error (a cartridge's own family is listed
/// by its `listed_by` cap, not here).
pub fn list_devices(reference_urn: &str) -> Result<LiveDeviceList, RuntimeError> {
    let reference = MediaUrn::from_string(reference_urn).map_err(|e| {
        RuntimeError::Handler(format!(
            "live-feed reference URN '{}' is not a valid media URN: {}",
            reference_urn, e
        ))
    })?;
    let backend = backend_for(&reference).ok_or_else(|| {
        RuntimeError::Handler(format!(
            "no capture backend lists devices for live reference '{}' — it is not a \
             known device family (microphone, webcam, synthetic)",
            reference_urn
        ))
    })?;
    if let Some(why) = withheld(&reference) {
        let noun = match backend {
            Backend::Synthetic => "synthetic feed",
            Backend::Microphone => "microphone",
            Backend::Webcam => "camera",
        };
        return Ok(LiveDeviceList::unavailable(noun, why));
    }
    match backend {
        Backend::Synthetic => LiveDeviceList::of("synthetic feed", vec![LiveDevice {
            id: "synthetic".to_string(),
            name: "Synthetic test feed".to_string(),
            is_default: true,
            settings: Vec::new(),
            part: None,
        }]),
        #[cfg(feature = "capture")]
        Backend::Microphone => microphone::list_devices(),
        #[cfg(feature = "capture")]
        Backend::Webcam => webcam::list_devices(),
        #[cfg(not(feature = "capture"))]
        Backend::Microphone => Ok(LiveDeviceList::unavailable(
            "microphone",
            "this build has no device capture (capdag built without the 'capture' feature)",
        )),
        #[cfg(not(feature = "capture"))]
        Backend::Webcam => Ok(LiveDeviceList::unavailable(
            "camera",
            "this build has no device capture (capdag built without the 'capture' feature)",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // TEST1457: the capture dispatch is a CLOSED set — a live reference
    // outside the known device families is a hard, NAMED error (never a
    // silent empty feed), and the reference→content pairings are stable
    // knowledge answerable in every build.
    #[tokio::test]
    async fn test1457_capture_dispatch_is_closed_and_named() {
        let err = open(
            "media:live;doesnotexist",
            crate::bifaci::live_feed::LiveFeedSelector::default(),
            Arc::new(AtomicU64::new(0)),
        )
        .expect_err("an unknown device family must refuse");
        let msg = err.to_string();
        assert!(
            msg.contains("no capture backend") && msg.contains("media:live;doesnotexist"),
            "the refusal names the cause and the reference: {msg}"
        );

        let urn = |s: &str| MediaUrn::from_string(s).unwrap();
        assert_eq!(
            content_urn_for(&urn(MICROPHONE_REFERENCE)),
            Some(MICROPHONE_CONTENT)
        );
        assert_eq!(content_urn_for(&urn(WEBCAM_REFERENCE)), Some(WEBCAM_CONTENT));
        assert_eq!(
            content_urn_for(&urn(MEDIA_LIVE_SYNTHETIC)),
            Some(MEDIA_FEED_FRAMES)
        );
        assert_eq!(content_urn_for(&urn("media:live;doesnotexist")), None);
    }

    // TEST23709: every device family lists its devices; the synthetic feed
    // lists its one, and a reference outside the device families is refused,
    // naming it (a cartridge's family is listed by its own cap).
    #[test]
    fn test23709_list_devices_dispatches_by_family() {
        let synthetic = list_devices(MEDIA_LIVE_SYNTHETIC).expect("the synthetic feed lists");
        assert_eq!(synthetic.devices.len(), 1);
        assert!(synthetic.devices[0].is_default);
        let err = list_devices("media:live;market-quotes").unwrap_err().to_string();
        assert!(err.contains("media:live;market-quotes") && err.contains("not a known device family"), "{err}");
        let list = list_devices(MICROPHONE_REFERENCE).expect("a device family lists");
        if cfg!(all(feature = "capture", any(target_os = "macos", target_os = "linux"))) {
            assert!(list.unavailable.is_none(), "a microphone is captured here");
        } else {
            assert!(list.unavailable.is_some() && list.devices.is_empty(), "it says why it is not");
        }
    }

    // TEST24738: this release has no camera: its family lists no device and
    // opens none, however the reference is spelt, each saying the one refusal,
    // as the input's; the microphone and the synthetic feed are not withheld,
    // and neither is an input that takes any image.
    #[tokio::test]
    async fn test24738_this_release_lists_and_opens_no_camera() {
        for reference in [WEBCAM_REFERENCE, "media:webcam;live;image"] {
            let list = list_devices(reference).expect("the family answers why it has none");
            assert_eq!((list.noun.as_str(), list.unavailable.as_deref()), ("camera", Some(NO_CAMERA)), "{reference}");
            assert!(list.devices.is_empty(), "{reference}");
            let refused = open(reference, LiveFeedSelector::default(), Arc::new(AtomicU64::new(0)))
                .expect_err("no camera opens");
            assert!(
                matches!(&refused, RuntimeError::Classified { class: crate::failure::AttributionClass::Input, message, .. }
                    if message == NO_CAMERA),
                "{reference}: {refused:?}"
            );
        }
        let urn = |s: &str| MediaUrn::from_string(s).unwrap();
        assert_eq!(withheld(&urn(MICROPHONE_REFERENCE)), None);
        assert_eq!(withheld(&urn(MEDIA_LIVE_SYNTHETIC)), None);
        assert_eq!(withheld_content(&urn(WEBCAM_CONTENT)), Some(NO_CAMERA));
        assert_eq!(withheld_content(&urn("media:image")), None, "an image input takes files");
        assert_eq!(withheld_content(&urn(MICROPHONE_CONTENT)), None);
    }

    // TEST1458: the synthetic backend delivers through the same bridge every
    // real device uses — deterministic items, feed ends on its own, zero
    // overruns for a keeping-up consumer.
    #[tokio::test]
    async fn test1458_synthetic_backend_bridges_end_to_end() {
        let overruns = Arc::new(AtomicU64::new(0));
        let selector = crate::bifaci::live_feed::LiveFeedSelector::parse(
            br#"{"params":{"items":4,"interval_ms":0,"item_bytes":3}}"#,
        )
        .expect("selector parses");
        let opened = open(MEDIA_LIVE_SYNTHETIC, selector, overruns.clone())
            .expect("synthetic feed opens");
        let mut rx = opened.rx;
        let mut got: Vec<Vec<u8>> = Vec::new();
        while let Some(item) = rx.recv().await {
            let (value, _meta) = item.expect("synthetic items deliver cleanly");
            match value {
                ciborium::Value::Bytes(b) => got.push(b),
                other => panic!("feed items are raw bytes, got {other:?}"),
            }
        }
        assert_eq!(
            got,
            vec![vec![0u8; 3], vec![1u8; 3], vec![2u8; 3], vec![3u8; 3]]
        );
        assert_eq!(opened.handle.overruns(), 0);
        assert_eq!(overruns.load(std::sync::atomic::Ordering::Relaxed), 0);
    }
}
