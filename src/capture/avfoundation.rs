//! avfoundation — which capture device macOS gives as its default.
//!
//! ffmpeg's avfoundation input opens the device its url names: an index into
//! AVFoundation's device list, a name, or `default`. Only `default` is the
//! device the system itself uses — `+[AVCaptureDevice
//! defaultDeviceWithMediaType:]`, the input chosen in System Settings › Sound.
//! An index is a position in a list whose order is AVFoundation's own: device
//! 0 can be an iPhone's Continuity microphone or a virtual camera, which is
//! not what a capture that names no device means.
//!
//! ffmpeg does not say which device it opened, so the backends ask
//! AVFoundation the same question ffmpeg asks for `default`, and record the
//! answer's name in the stream meta.

use crate::bifaci::cartridge_runtime::RuntimeError;
use std::ffi::{c_void, CStr};
use std::os::raw::c_char;

#[link(name = "AVFoundation", kind = "framework")]
extern "C" {
    static AVMediaTypeAudio: *const c_void;
    static AVMediaTypeVideo: *const c_void;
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

/// The name of the device macOS gives as its default `media` device — the one
/// ffmpeg's avfoundation input opens for `default`. A Mac with no such device
/// is an error naming what is missing.
pub(crate) fn default_device_name(media: DeviceMedia) -> Result<String, RuntimeError> {
    // SAFETY: the messages sent are AVFoundation's and NSString's documented
    // class and instance methods, each called through objc_msgSend cast to its
    // exact signature; every object they return is autoreleased into the pool
    // pushed here and read before it is popped.
    unsafe {
        let pool = objc_autoreleasePoolPush();
        let name = default_device_name_in_pool(media);
        objc_autoreleasePoolPop(pool);
        name
    }
}

unsafe fn default_device_name_in_pool(media: DeviceMedia) -> Result<String, RuntimeError> {
    type SendObject = unsafe extern "C" fn(*mut c_void, *mut c_void, *const c_void) -> *mut c_void;
    type Send = unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void;
    type SendCString = unsafe extern "C" fn(*mut c_void, *mut c_void) -> *const c_char;
    let msg_send = objc_msgSend as unsafe extern "C" fn();
    let send_object: SendObject = std::mem::transmute(msg_send);
    let send: Send = std::mem::transmute(msg_send);
    let send_c_string: SendCString = std::mem::transmute(msg_send);

    let class = objc_getClass(b"AVCaptureDevice\0".as_ptr().cast());
    if class.is_null() {
        return Err(RuntimeError::Handler(
            "AVFoundation's AVCaptureDevice class is not loaded in this process".to_string(),
        ));
    }
    let media_type = match media {
        DeviceMedia::Audio => AVMediaTypeAudio,
        DeviceMedia::Video => AVMediaTypeVideo,
    };
    let device = send_object(
        class,
        sel_registerName(b"defaultDeviceWithMediaType:\0".as_ptr().cast()),
        media_type,
    );
    if device.is_null() {
        return Err(RuntimeError::Handler(format!(
            "this Mac has no default {}: macOS names none in System Settings",
            media.noun()
        )));
    }
    let name = send(device, sel_registerName(b"localizedName\0".as_ptr().cast()));
    if name.is_null() {
        return Err(RuntimeError::Handler(format!(
            "the default {} has no name",
            media.noun()
        )));
    }
    let utf8 = send_c_string(name, sel_registerName(b"UTF8String\0".as_ptr().cast()));
    if utf8.is_null() {
        return Err(RuntimeError::Handler(format!(
            "the default {}'s name is not UTF-8",
            media.noun()
        )));
    }
    Ok(CStr::from_ptr(utf8).to_string_lossy().into_owned())
}
