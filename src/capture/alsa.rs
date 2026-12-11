//! alsa — the microphones a Linux machine has, as ALSA lists them.
//!
//! A sound card's capture device is named by the card's id, which ALSA keeps
//! across reboots and a reordered card list (`PCH`, `Device`, `Webcam`), not
//! by its number: `plughw:CARD=<id>,DEV=<n>`. That name is what the feed's
//! `device` holds and what ffmpeg's alsa input opens; `plughw` converts the
//! device's own rate and channel count to the ones capture asks for.
//!
//! ALSA's `default` — the PCM the system's sound server (PipeWire,
//! PulseAudio) or its configuration routes to the input chosen in its
//! settings — is the system default, listed first whenever the machine has a
//! capture device at all.

use super::devices::{microphone_settings, LiveDevice, LiveDeviceList};
use crate::bifaci::cartridge_runtime::RuntimeError;

/// One capture device of a sound card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CardCapture {
    /// The card's id (`PCH`), stable across reboots.
    pub card_id: String,
    /// The card's name (`HDA Intel PCH`).
    pub card_name: String,
    /// The device's number on the card.
    pub device: u32,
    /// The device's own name (`ALC257 Analog`).
    pub device_name: String,
}

/// The microphones of `captures`: the system default first, when there is any,
/// then each card's capture devices by name.
pub(crate) fn listing(captures: &[CardCapture]) -> Result<LiveDeviceList, RuntimeError> {
    if captures.is_empty() {
        return LiveDeviceList::of("microphone", Vec::new());
    }
    let mut devices = vec![LiveDevice {
        id: "default".to_string(),
        name: "System default input".to_string(),
        is_default: true,
        settings: microphone_settings(),
        part: None,
    }];
    for capture in captures {
        devices.push(LiveDevice {
            id: format!("plughw:CARD={},DEV={}", capture.card_id, capture.device),
            name: if capture.device_name.is_empty() || capture.device_name == capture.card_name {
                capture.card_name.clone()
            } else {
                format!("{}: {}", capture.card_name, capture.device_name)
            },
            is_default: false,
            settings: microphone_settings(),
            part: None,
        });
    }
    LiveDeviceList::of("microphone", devices)
}

#[cfg(all(feature = "capture", target_os = "linux"))]
mod sys {
    use super::CardCapture;
    use crate::bifaci::cartridge_runtime::RuntimeError;
    use std::ffi::{c_void, CStr, CString};
    use std::os::raw::{c_char, c_int, c_uint};

    const SND_PCM_STREAM_CAPTURE: c_int = 1;
    const ENOENT: c_int = 2;

    #[link(name = "asound")]
    extern "C" {
        fn snd_card_next(card: *mut c_int) -> c_int;
        fn snd_ctl_open(ctl: *mut *mut c_void, name: *const c_char, mode: c_int) -> c_int;
        fn snd_ctl_close(ctl: *mut c_void) -> c_int;
        fn snd_ctl_card_info_malloc(info: *mut *mut c_void) -> c_int;
        fn snd_ctl_card_info_free(info: *mut c_void);
        fn snd_ctl_card_info(ctl: *mut c_void, info: *mut c_void) -> c_int;
        fn snd_ctl_card_info_get_id(info: *const c_void) -> *const c_char;
        fn snd_ctl_card_info_get_name(info: *const c_void) -> *const c_char;
        fn snd_ctl_pcm_next_device(ctl: *mut c_void, device: *mut c_int) -> c_int;
        fn snd_ctl_pcm_info(ctl: *mut c_void, info: *mut c_void) -> c_int;
        fn snd_pcm_info_malloc(info: *mut *mut c_void) -> c_int;
        fn snd_pcm_info_free(info: *mut c_void);
        fn snd_pcm_info_set_device(info: *mut c_void, device: c_uint);
        fn snd_pcm_info_set_subdevice(info: *mut c_void, subdevice: c_uint);
        fn snd_pcm_info_set_stream(info: *mut c_void, stream: c_int);
        fn snd_pcm_info_get_name(info: *const c_void) -> *const c_char;
        fn snd_strerror(errnum: c_int) -> *const c_char;
    }

    fn text(ptr: *const c_char) -> String {
        if ptr.is_null() {
            return String::new();
        }
        // SAFETY: ALSA returns NUL-terminated strings owned by the info record,
        // read here before the record is freed.
        unsafe { CStr::from_ptr(ptr).to_string_lossy().trim().to_string() }
    }

    fn failure(what: &str, rc: c_int) -> RuntimeError {
        // SAFETY: snd_strerror returns a static string for any code.
        RuntimeError::Handler(format!("listing microphones: {what} failed: {}", text(unsafe { snd_strerror(rc) })))
    }

    /// Every capture device of every sound card ALSA has.
    pub(crate) fn captures() -> Result<Vec<CardCapture>, RuntimeError> {
        let mut found = Vec::new();
        let mut card: c_int = -1;
        // SAFETY: each ALSA record is allocated by its own malloc, used only
        // through ALSA's accessors, and freed on every path out of the loop.
        unsafe {
            loop {
                let rc = snd_card_next(&mut card);
                if rc < 0 {
                    return Err(failure("reading the sound cards", rc));
                }
                if card < 0 {
                    break;
                }
                let name = CString::new(format!("hw:{card}")).expect("no NUL in a card name");
                let mut ctl: *mut c_void = std::ptr::null_mut();
                let rc = snd_ctl_open(&mut ctl, name.as_ptr(), 0);
                if rc < 0 {
                    return Err(failure(&format!("opening sound card {card}"), rc));
                }
                let listed = card_captures(ctl, card);
                snd_ctl_close(ctl);
                found.extend(listed?);
            }
        }
        Ok(found)
    }

    unsafe fn card_captures(ctl: *mut c_void, card: c_int) -> Result<Vec<CardCapture>, RuntimeError> {
        let mut card_info: *mut c_void = std::ptr::null_mut();
        let rc = snd_ctl_card_info_malloc(&mut card_info);
        if rc < 0 {
            return Err(failure("allocating a card record", rc));
        }
        let rc = snd_ctl_card_info(ctl, card_info);
        if rc < 0 {
            snd_ctl_card_info_free(card_info);
            return Err(failure(&format!("reading sound card {card}"), rc));
        }
        let card_id = text(snd_ctl_card_info_get_id(card_info));
        let card_name = text(snd_ctl_card_info_get_name(card_info));
        snd_ctl_card_info_free(card_info);

        let mut pcm_info: *mut c_void = std::ptr::null_mut();
        let rc = snd_pcm_info_malloc(&mut pcm_info);
        if rc < 0 {
            return Err(failure("allocating a device record", rc));
        }
        let mut found = Vec::new();
        let mut device: c_int = -1;
        let result = loop {
            let rc = snd_ctl_pcm_next_device(ctl, &mut device);
            if rc < 0 {
                break Err(failure(&format!("reading the devices of sound card {card_id}"), rc));
            }
            if device < 0 {
                break Ok(());
            }
            snd_pcm_info_set_device(pcm_info, device as c_uint);
            snd_pcm_info_set_subdevice(pcm_info, 0);
            snd_pcm_info_set_stream(pcm_info, SND_PCM_STREAM_CAPTURE);
            let rc = snd_ctl_pcm_info(ctl, pcm_info);
            if rc == -ENOENT {
                // A device that plays only.
                continue;
            }
            if rc < 0 {
                break Err(failure(&format!("reading device {device} of sound card {card_id}"), rc));
            }
            found.push(CardCapture {
                card_id: card_id.clone(),
                card_name: card_name.clone(),
                device: device as u32,
                device_name: text(snd_pcm_info_get_name(pcm_info)),
            });
        };
        snd_pcm_info_free(pcm_info);
        result.map(|()| found)
    }
}

#[cfg(all(feature = "capture", target_os = "linux"))]
pub(crate) use sys::captures;

#[cfg(test)]
mod tests {
    use super::*;

    fn capture(card_id: &str, card_name: &str, device: u32, device_name: &str) -> CardCapture {
        CardCapture {
            card_id: card_id.to_string(),
            card_name: card_name.to_string(),
            device,
            device_name: device_name.to_string(),
        }
    }

    // TEST23703: ALSA's capture devices are listed by their card's id, which
    // survives a reordered card list, with the system's `default` first and
    // marked; a machine with no capture device lists none, not a `default`
    // that opens nothing.
    #[test]
    fn test23703_alsa_listing_names_cards_by_id() {
        let list = listing(&[
            capture("Webcam", "C920 HD Pro Webcam", 0, "USB Audio"),
            capture("PCH", "HDA Intel PCH", 0, "ALC257 Analog"),
            capture("PCH", "HDA Intel PCH", 2, "ALC257 Alt Analog"),
        ])
        .expect("a valid list");
        let ids: Vec<&str> = list.devices.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(
            ids,
            ["default", "plughw:CARD=Webcam,DEV=0", "plughw:CARD=PCH,DEV=2", "plughw:CARD=PCH,DEV=0"]
        );
        assert!(list.devices[0].is_default);
        assert_eq!(list.devices[1].name, "C920 HD Pro Webcam: USB Audio");
        assert!(list.devices.iter().skip(1).all(|d| !d.is_default));
        assert!(list.devices.iter().all(|d| d.settings.len() == 2));

        let none = listing(&[]).expect("no device is an answer");
        assert!(none.devices.is_empty() && none.unavailable.is_none());
    }
}
