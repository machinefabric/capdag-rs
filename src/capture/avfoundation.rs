//! avfoundation — the capture devices macOS has, and which it gives as its
//! default.
//!
//! ffmpeg's avfoundation input opens the device its url names: an index into
//! AVFoundation's device list, a name, or `default`. Only `default` is the
//! device the system itself uses — `+[AVCaptureDevice
//! defaultDeviceWithMediaType:]`, the input chosen in System Settings › Sound.
//! An index is a position in a list whose order is AVFoundation's own: device
//! 0 can be an iPhone's Continuity microphone or a virtual camera, which is
//! not what a capture that names no device means.
//!
//! A feed names a device by its `uniqueID`, which outlives a rename and a
//! reordered list. ffmpeg cannot open a device by it, so opening resolves the
//! id to the device's name, which ffmpeg matches as a prefix of each name in
//! its list: a name another device's name begins with would open whichever
//! ffmpeg lists first, and is refused instead.
//!
//! The devices listed are those ffmpeg's list holds whatever macOS version it
//! was built for (its device types differ by deployment target): microphones;
//! built-in, external and Continuity cameras (the latter report themselves
//! built-in); and external muxed devices. The prefix check also counts the
//! device types only newer builds list.
//!
//! ffmpeg does not say which device it opened, so the backends ask
//! AVFoundation the same question ffmpeg asks for `default`, and record the
//! answer's name in the stream meta.

use super::devices::CameraMode;
use crate::bifaci::cartridge_runtime::RuntimeError;
use std::ffi::{c_void, CStr};
use std::os::raw::c_char;

#[link(name = "AVFoundation", kind = "framework")]
extern "C" {
    static AVMediaTypeAudio: *const c_void;
    static AVMediaTypeVideo: *const c_void;
    static AVMediaTypeMuxed: *const c_void;
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CMVideoDimensions {
    width: i32,
    height: i32,
}

#[link(name = "CoreMedia", kind = "framework")]
extern "C" {
    fn CMVideoFormatDescriptionGetDimensions(description: *const c_void) -> CMVideoDimensions;
}

#[link(name = "objc")]
extern "C" {
    fn objc_getClass(name: *const c_char) -> *mut c_void;
    fn sel_registerName(name: *const c_char) -> *mut c_void;
    fn objc_msgSend();
    fn objc_autoreleasePoolPush() -> *mut c_void;
    fn objc_autoreleasePoolPop(pool: *mut c_void);
}

/// The kind of capture device.
#[derive(Debug, Clone, Copy)]
pub(crate) enum DeviceMedia {
    Audio,
    Video,
}

impl DeviceMedia {
    fn noun(self) -> &'static str {
        match self {
            DeviceMedia::Audio => "audio input",
            DeviceMedia::Video => "camera",
        }
    }
}

/// One capture device AVFoundation lists.
#[derive(Debug, Clone)]
pub(crate) struct Device {
    pub unique_id: String,
    pub name: String,
    /// The sizes a camera captures at and, for each, the frame rates ffmpeg
    /// can ask of it; empty for an audio input.
    pub modes: Vec<CameraMode>,
}

/// The devices of a kind macOS lists, and the `uniqueID` of the one it gives
/// as its default (none when it gives none).
pub(crate) fn list(media: DeviceMedia) -> Result<(Vec<Device>, Option<String>), RuntimeError> {
    // SAFETY: as in `default_device_name`.
    unsafe {
        let pool = objc_autoreleasePoolPush();
        let listed = list_in_pool(media);
        objc_autoreleasePoolPop(pool);
        listed
    }
}

/// The name ffmpeg's avfoundation input opens the device `unique_id` by. A
/// device that is not connected, or whose name another device's begins with,
/// is an error saying so.
pub(crate) fn capture_name(media: DeviceMedia, unique_id: &str) -> Result<String, RuntimeError> {
    // SAFETY: as in `default_device_name`.
    unsafe {
        let pool = objc_autoreleasePoolPush();
        let name = capture_name_in_pool(media, unique_id);
        objc_autoreleasePoolPop(pool);
        name
    }
}

/// The name of the device macOS gives as its default `media` device — the one
/// ffmpeg's avfoundation input opens for `default`. A Mac with no such device
/// is an error naming what is missing.
pub(crate) fn default_device_name(media: DeviceMedia) -> Result<String, RuntimeError> {
    // SAFETY: the messages sent are AVFoundation's, CoreMedia's, NSArray's and
    // NSString's documented class and instance methods, each called through
    // objc_msgSend cast to its exact signature; every object they return is
    // autoreleased into the pool pushed here and read before it is popped.
    unsafe {
        let pool = objc_autoreleasePoolPush();
        let name = default_device_name_in_pool(media);
        objc_autoreleasePoolPop(pool);
        name
    }
}

type Id = *mut c_void;

unsafe fn sel(name: &[u8]) -> *mut c_void {
    sel_registerName(name.as_ptr().cast())
}

unsafe fn send(receiver: Id, selector: &[u8]) -> Id {
    type F = unsafe extern "C" fn(Id, *mut c_void) -> Id;
    let f: F = std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
    f(receiver, sel(selector))
}

unsafe fn send_object(receiver: Id, selector: &[u8], argument: *const c_void) -> Id {
    type F = unsafe extern "C" fn(Id, *mut c_void, *const c_void) -> Id;
    let f: F = std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
    f(receiver, sel(selector), argument)
}

unsafe fn send_count(receiver: Id, selector: &[u8]) -> usize {
    type F = unsafe extern "C" fn(Id, *mut c_void) -> usize;
    let f: F = std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
    f(receiver, sel(selector))
}

unsafe fn send_f64(receiver: Id, selector: &[u8]) -> f64 {
    type F = unsafe extern "C" fn(Id, *mut c_void) -> f64;
    let f: F = std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
    f(receiver, sel(selector))
}

unsafe fn class(name: &[u8]) -> Result<Id, RuntimeError> {
    let class = objc_getClass(name.as_ptr().cast());
    if class.is_null() {
        return Err(RuntimeError::Handler(format!(
            "AVFoundation's {} class is not loaded in this process",
            String::from_utf8_lossy(&name[..name.len() - 1])
        )));
    }
    Ok(class)
}

/// The objects of an NSArray.
unsafe fn array_items(array: Id) -> Vec<Id> {
    if array.is_null() {
        return Vec::new();
    }
    type At = unsafe extern "C" fn(Id, *mut c_void, usize) -> Id;
    let at: At = std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
    let count = send_count(array, b"count\0");
    (0..count).map(|i| at(array, sel(b"objectAtIndex:\0"), i)).collect()
}

/// An NSString's text.
unsafe fn string(ns: Id) -> Option<String> {
    if ns.is_null() {
        return None;
    }
    type F = unsafe extern "C" fn(Id, *mut c_void) -> *const c_char;
    let f: F = std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
    let utf8 = f(ns, sel(b"UTF8String\0"));
    if utf8.is_null() {
        return None;
    }
    Some(CStr::from_ptr(utf8).to_string_lossy().into_owned())
}

/// The device-type constant AVFoundation exports under `symbol`, when this
/// macOS has it. The types differ by macOS version, so they are looked up
/// rather than linked: a missing one would stop the process from loading.
unsafe fn device_type(symbol: &[u8]) -> Option<Id> {
    let found = libc::dlsym(libc::RTLD_DEFAULT, symbol.as_ptr().cast());
    if found.is_null() {
        return None;
    }
    let value = *(found as *const Id);
    (!value.is_null()).then_some(value)
}

/// The first of `symbols` this macOS exports: synonyms, newest last.
unsafe fn first_type(symbols: &[&[u8]]) -> Option<Id> {
    symbols.iter().find_map(|symbol| device_type(symbol))
}

/// The devices a discovery session finds for `types` and `media_type`.
unsafe fn discover(types: &[Id], media_type: *const c_void) -> Result<Vec<Id>, RuntimeError> {
    if types.is_empty() {
        return Ok(Vec::new());
    }
    type ArrayOf = unsafe extern "C" fn(Id, *mut c_void, *const Id, usize) -> Id;
    let array_of: ArrayOf = std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
    let array = array_of(
        class(b"NSArray\0")?,
        sel(b"arrayWithObjects:count:\0"),
        types.as_ptr(),
        types.len(),
    );
    type Session = unsafe extern "C" fn(Id, *mut c_void, Id, *const c_void, isize) -> Id;
    let session_with: Session = std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
    // Position 0 is AVCaptureDevicePositionUnspecified: every position.
    let session = session_with(
        class(b"AVCaptureDeviceDiscoverySession\0")?,
        sel(b"discoverySessionWithDeviceTypes:mediaType:position:\0"),
        array,
        media_type,
        0,
    );
    if session.is_null() {
        return Err(RuntimeError::Handler(
            "AVFoundation gave no device discovery session".to_string(),
        ));
    }
    Ok(array_items(send(session, b"devices\0")))
}

const EXTERNAL: [&[u8]; 2] = [b"AVCaptureDeviceTypeExternalUnknown\0", b"AVCaptureDeviceTypeExternal\0"];

/// The devices ffmpeg can open, whichever macOS it was built for.
unsafe fn openable(media: DeviceMedia) -> Result<Vec<Id>, RuntimeError> {
    let mut found = Vec::new();
    match media {
        DeviceMedia::Audio => {
            let types: Vec<Id> = first_type(&[
                b"AVCaptureDeviceTypeBuiltInMicrophone\0",
                b"AVCaptureDeviceTypeMicrophone\0",
            ])
            .into_iter()
            .collect();
            found.extend(discover(&types, AVMediaTypeAudio)?);
        }
        DeviceMedia::Video => {
            let types: Vec<Id> = [
                device_type(b"AVCaptureDeviceTypeBuiltInWideAngleCamera\0"),
                first_type(&EXTERNAL),
            ]
            .into_iter()
            .flatten()
            .collect();
            found.extend(discover(&types, AVMediaTypeVideo)?);
            let muxed: Vec<Id> = first_type(&EXTERNAL).into_iter().collect();
            found.extend(discover(&muxed, AVMediaTypeMuxed)?);
        }
    }
    Ok(found)
}

/// Every device a build of ffmpeg for any macOS version might list: what it
/// matches a name against.
unsafe fn every(media: DeviceMedia) -> Result<Vec<Id>, RuntimeError> {
    let mut found = openable(media)?;
    if let DeviceMedia::Video = media {
        let newer: Vec<Id> = [
            device_type(b"AVCaptureDeviceTypeDeskViewCamera\0"),
            device_type(b"AVCaptureDeviceTypeContinuityCamera\0"),
        ]
        .into_iter()
        .flatten()
        .collect();
        found.extend(discover(&newer, AVMediaTypeVideo)?);
    }
    Ok(found)
}

unsafe fn unique_id(device: Id) -> Result<String, RuntimeError> {
    string(send(device, b"uniqueID\0"))
        .ok_or_else(|| RuntimeError::Handler("a capture device has no uniqueID".to_string()))
}

unsafe fn name(device: Id) -> Result<String, RuntimeError> {
    string(send(device, b"localizedName\0"))
        .ok_or_else(|| RuntimeError::Handler("a capture device has no name".to_string()))
}

/// The sizes a camera's formats capture at, each with the frame rates ffmpeg
/// can ask of it: ffmpeg selects a format's rate range by its maximum, so
/// those maxima are the rates, and only whole ones can be asked for.
unsafe fn modes(device: Id) -> Vec<CameraMode> {
    let mut modes = Vec::new();
    for format in array_items(send(device, b"formats\0")) {
        let description = send(format, b"formatDescription\0");
        if description.is_null() {
            continue;
        }
        let dimensions = CMVideoFormatDescriptionGetDimensions(description);
        if dimensions.width <= 0 || dimensions.height <= 0 {
            continue;
        }
        let framerates = array_items(send(format, b"videoSupportedFrameRateRanges\0"))
            .into_iter()
            .map(|range| send_f64(range, b"maxFrameRate\0"))
            .filter(|rate| *rate >= 1.0 && (rate - rate.round()).abs() < 0.01)
            .map(|rate| rate.round() as u64)
            .collect();
        modes.push(CameraMode {
            width: dimensions.width as u64,
            height: dimensions.height as u64,
            framerates,
        });
    }
    modes
}

unsafe fn media_type(media: DeviceMedia) -> *const c_void {
    match media {
        DeviceMedia::Audio => AVMediaTypeAudio,
        DeviceMedia::Video => AVMediaTypeVideo,
    }
}

unsafe fn list_in_pool(media: DeviceMedia) -> Result<(Vec<Device>, Option<String>), RuntimeError> {
    let mut devices: Vec<Device> = Vec::new();
    for device in openable(media)? {
        let id = unique_id(device)?;
        if devices.iter().any(|known| known.unique_id == id) {
            continue;
        }
        devices.push(Device {
            unique_id: id,
            name: name(device)?,
            modes: match media {
                DeviceMedia::Audio => Vec::new(),
                DeviceMedia::Video => modes(device),
            },
        });
    }
    let default = send_object(
        class(b"AVCaptureDevice\0")?,
        b"defaultDeviceWithMediaType:\0",
        media_type(media),
    );
    let default_id = if default.is_null() { None } else { Some(unique_id(default)?) };
    Ok((devices, default_id))
}

unsafe fn capture_name_in_pool(media: DeviceMedia, wanted: &str) -> Result<String, RuntimeError> {
    let mut found: Option<String> = None;
    let mut names: Vec<(String, String)> = Vec::new();
    for device in every(media)? {
        let id = unique_id(device)?;
        let device_name = name(device)?;
        if id == wanted && found.is_none() {
            found = Some(device_name.clone());
        }
        if !names.iter().any(|(known, _)| *known == id) {
            names.push((id, device_name));
        }
    }
    let Some(chosen) = found else {
        let connected: Vec<String> = names.iter().map(|(id, name)| format!("{name} ({id})")).collect();
        return Err(RuntimeError::Handler(format!(
            "no {} with id '{}' is connected to this Mac; connected: {}",
            media.noun(),
            wanted,
            if connected.is_empty() { "none".to_string() } else { connected.join(", ") }
        )));
    };
    if let Some((other_id, other_name)) = names
        .iter()
        .find(|(id, name)| id != wanted && name.starts_with(chosen.as_str()))
    {
        return Err(RuntimeError::Handler(format!(
            "the {} '{}' ({}) cannot be opened on its own: capture opens a device by its \
             name, and '{}' ({}) is named the same or begins with that name — {}",
            media.noun(),
            chosen,
            wanted,
            other_name,
            other_id,
            match media {
                DeviceMedia::Audio => "rename one of them in Audio MIDI Setup, or disconnect the other",
                DeviceMedia::Video => "disconnect the other",
            }
        )));
    }
    Ok(chosen)
}

unsafe fn default_device_name_in_pool(media: DeviceMedia) -> Result<String, RuntimeError> {
    let device = send_object(
        class(b"AVCaptureDevice\0")?,
        b"defaultDeviceWithMediaType:\0",
        media_type(media),
    );
    if device.is_null() {
        return Err(RuntimeError::Handler(format!(
            "this Mac has no default {}: macOS names none in System Settings",
            media.noun()
        )));
    }
    name(device).map_err(|_| {
        RuntimeError::Handler(format!("the default {} has no name", media.noun()))
    })
}

