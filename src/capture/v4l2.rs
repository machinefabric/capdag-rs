//! v4l2 — the cameras a Linux machine has, as Video4Linux lists them.
//!
//! A camera is a `/dev/videoN` node that captures video (a UVC camera also
//! has a metadata node, which does not). Its number follows the order the
//! kernel found the devices in, so the feed's `device` names it by the link
//! udev keeps for it under `/dev/v4l/by-id` (the camera's own vendor, model
//! and serial) or, for one with no such link, `/dev/v4l/by-path` (the port it
//! is plugged into). ffmpeg's v4l2 input opens either link as it opens the
//! node.
//!
//! Linux names no default camera: a feed that names none opens the camera
//! with the lowest node number, which is the one marked default here.

use std::path::{Path, PathBuf};

use super::devices::{camera_settings, CameraMode, LiveDevice, LiveDeviceList};
use crate::bifaci::cartridge_runtime::RuntimeError;

/// One `/dev/videoN` node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VideoNode {
    pub path: PathBuf,
    pub number: u32,
    /// The device's name, as its driver gives it.
    pub card: String,
    /// Whether the node captures video.
    pub captures: bool,
    pub modes: Vec<CameraMode>,
}

/// A udev link to a node: the link's path and the node it resolves to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NodeLink {
    pub link: PathBuf,
    pub target: PathBuf,
}

/// The stable id of `node`: its `by-id` link, else its `by-path` link, else
/// the node itself.
fn stable_id(node: &VideoNode, links: &[NodeLink]) -> String {
    let linked = |kind: &str| {
        let mut found: Vec<&Path> = links
            .iter()
            .filter(|l| l.target == node.path && l.link.parent().is_some_and(|p| p.ends_with(kind)))
            .map(|l| l.link.as_path())
            .collect();
        found.sort();
        found.first().map(|p| p.to_string_lossy().into_owned())
    };
    linked("by-id")
        .or_else(|| linked("by-path"))
        .unwrap_or_else(|| node.path.to_string_lossy().into_owned())
}

/// The cameras among `nodes`: each capture node by its stable id, the one
/// with the lowest number the default.
pub(crate) fn listing(nodes: &[VideoNode], links: &[NodeLink]) -> Result<LiveDeviceList, RuntimeError> {
    let default = nodes.iter().filter(|n| n.captures).map(|n| n.number).min();
    let devices = nodes
        .iter()
        .filter(|n| n.captures)
        .map(|node| LiveDevice {
            id: stable_id(node, links),
            name: if node.card.is_empty() { node.path.to_string_lossy().into_owned() } else { node.card.clone() },
            is_default: Some(node.number) == default,
            settings: camera_settings(&node.modes),
            part: None,
        })
        .collect();
    LiveDeviceList::of("camera", devices)
}

#[cfg(all(feature = "capture", target_os = "linux"))]
mod sys {
    use super::{NodeLink, VideoNode};
    use crate::bifaci::cartridge_runtime::RuntimeError;
    use crate::capture::devices::CameraMode;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::{Path, PathBuf};

    const VIDIOC_QUERYCAP: libc::c_ulong = 0x8068_5600;
    const VIDIOC_ENUM_FMT: libc::c_ulong = 0xC040_5602;
    const VIDIOC_ENUM_FRAMESIZES: libc::c_ulong = 0xC02C_564A;
    const VIDIOC_ENUM_FRAMEINTERVALS: libc::c_ulong = 0xC034_564B;
    const V4L2_CAP_VIDEO_CAPTURE: u32 = 0x0000_0001;
    const V4L2_CAP_DEVICE_CAPS: u32 = 0x8000_0000;
    const V4L2_BUF_TYPE_VIDEO_CAPTURE: u32 = 1;
    const V4L2_FRMSIZE_TYPE_DISCRETE: u32 = 1;
    const V4L2_FRMIVAL_TYPE_DISCRETE: u32 = 1;

    /// The sizes a camera whose sizes are a range is offered, where they fit.
    const STEPPED_SIZES: [(u32, u32); 6] =
        [(320, 240), (640, 480), (800, 600), (1280, 720), (1920, 1080), (3840, 2160)];
    /// The rates a camera whose intervals are a range is offered, where they fit.
    const STEPPED_RATES: [u64; 7] = [5, 10, 15, 24, 25, 30, 60];

    #[repr(C)]
    struct Capability {
        driver: [u8; 16],
        card: [u8; 32],
        bus_info: [u8; 32],
        version: u32,
        capabilities: u32,
        device_caps: u32,
        reserved: [u32; 3],
    }

    #[repr(C)]
    struct FmtDesc {
        index: u32,
        kind: u32,
        flags: u32,
        description: [u8; 32],
        pixelformat: u32,
        mbus_code: u32,
        reserved: [u32; 3],
    }

    #[repr(C)]
    struct FrmSizeEnum {
        index: u32,
        pixel_format: u32,
        kind: u32,
        // discrete: width, height; stepwise: min_w, max_w, step_w, min_h, max_h, step_h
        size: [u32; 6],
        reserved: [u32; 2],
    }

    #[repr(C)]
    struct FrmIvalEnum {
        index: u32,
        pixel_format: u32,
        width: u32,
        height: u32,
        kind: u32,
        // discrete: numerator, denominator; stepwise: min, max, step (each a fraction)
        interval: [u32; 6],
        reserved: [u32; 2],
    }

    fn ioctl<T>(fd: i32, request: libc::c_ulong, arg: &mut T) -> std::io::Result<()> {
        // SAFETY: `arg` is the #[repr(C)] struct `request` reads and writes.
        let rc = unsafe { libc::ioctl(fd, request as _, arg as *mut T) };
        if rc < 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    fn zeroed<T>() -> T {
        // SAFETY: every struct here is plain integers, valid when all zero.
        unsafe { std::mem::zeroed() }
    }

    fn c_text(bytes: &[u8]) -> String {
        let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
        String::from_utf8_lossy(&bytes[..end]).trim().to_string()
    }

    /// Every `/dev/videoN` node, and the udev links to them.
    pub(crate) fn nodes() -> Result<(Vec<VideoNode>, Vec<NodeLink>), RuntimeError> {
        let mut nodes = Vec::new();
        let entries = match std::fs::read_dir("/dev") {
            Ok(entries) => entries,
            Err(e) => return Err(RuntimeError::Handler(format!("listing cameras: reading /dev failed: {e}"))),
        };
        for entry in entries {
            let entry = entry.map_err(|e| RuntimeError::Handler(format!("listing cameras: reading /dev failed: {e}")))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(number) = name.strip_prefix("video").and_then(|n| n.parse::<u32>().ok()) else {
                continue;
            };
            nodes.push(query(&entry.path(), number)?);
        }
        nodes.sort_by_key(|n| n.number);
        let mut links = Vec::new();
        for kind in ["/dev/v4l/by-id", "/dev/v4l/by-path"] {
            let Ok(entries) = std::fs::read_dir(kind) else {
                // udev made no such folder: no device has a link of that kind.
                continue;
            };
            for entry in entries.flatten() {
                if let Ok(target) = std::fs::canonicalize(entry.path()) {
                    links.push(NodeLink { link: entry.path(), target });
                }
            }
        }
        Ok((nodes, links))
    }

    fn query(path: &Path, number: u32) -> Result<VideoNode, RuntimeError> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
            .map_err(|e| {
                RuntimeError::Handler(format!(
                    "listing cameras: cannot open {}: {e}{}",
                    path.display(),
                    if e.kind() == std::io::ErrorKind::PermissionDenied {
                        " (the user must be in the video group)"
                    } else {
                        ""
                    }
                ))
            })?;
        let fd = file.as_raw_fd();
        let mut cap: Capability = zeroed();
        ioctl(fd, VIDIOC_QUERYCAP, &mut cap).map_err(|e| {
            RuntimeError::Handler(format!("listing cameras: {} answers no capabilities: {e}", path.display()))
        })?;
        let caps = if cap.capabilities & V4L2_CAP_DEVICE_CAPS != 0 { cap.device_caps } else { cap.capabilities };
        let captures = caps & V4L2_CAP_VIDEO_CAPTURE != 0;
        Ok(VideoNode {
            path: PathBuf::from(path),
            number,
            card: c_text(&cap.card),
            captures,
            modes: if captures { modes(fd) } else { Vec::new() },
        })
    }

    /// Each size of each pixel format the node captures in, with its rates.
    fn modes(fd: i32) -> Vec<CameraMode> {
        let mut modes = Vec::new();
        for format_index in 0.. {
            let mut format: FmtDesc = zeroed();
            format.index = format_index;
            format.kind = V4L2_BUF_TYPE_VIDEO_CAPTURE;
            if ioctl(fd, VIDIOC_ENUM_FMT, &mut format).is_err() {
                break;
            }
            for size_index in 0.. {
                let mut size: FrmSizeEnum = zeroed();
                size.index = size_index;
                size.pixel_format = format.pixelformat;
                if ioctl(fd, VIDIOC_ENUM_FRAMESIZES, &mut size).is_err() {
                    break;
                }
                let sizes: Vec<(u32, u32)> = if size.kind == V4L2_FRMSIZE_TYPE_DISCRETE {
                    vec![(size.size[0], size.size[1])]
                } else {
                    let [min_w, max_w, step_w, min_h, max_h, step_h] = size.size;
                    STEPPED_SIZES
                        .iter()
                        .copied()
                        .filter(|&(w, h)| {
                            (min_w..=max_w).contains(&w)
                                && (min_h..=max_h).contains(&h)
                                && (step_w == 0 || (w - min_w) % step_w == 0)
                                && (step_h == 0 || (h - min_h) % step_h == 0)
                        })
                        .collect()
                };
                for (width, height) in sizes {
                    modes.push(CameraMode {
                        width: width as u64,
                        height: height as u64,
                        framerates: rates(fd, format.pixelformat, width, height),
                    });
                }
                if size.kind != V4L2_FRMSIZE_TYPE_DISCRETE {
                    break;
                }
            }
        }
        modes
    }

    /// The whole frame rates the node gives at a size.
    fn rates(fd: i32, pixel_format: u32, width: u32, height: u32) -> Vec<u64> {
        let mut rates = Vec::new();
        for index in 0.. {
            let mut interval: FrmIvalEnum = zeroed();
            interval.index = index;
            interval.pixel_format = pixel_format;
            interval.width = width;
            interval.height = height;
            if ioctl(fd, VIDIOC_ENUM_FRAMEINTERVALS, &mut interval).is_err() {
                break;
            }
            if interval.kind == V4L2_FRMIVAL_TYPE_DISCRETE {
                let [numerator, denominator, ..] = interval.interval;
                if numerator > 0 && denominator % numerator == 0 {
                    rates.push((denominator / numerator) as u64);
                }
            } else {
                // A range of intervals: the slowest rate is 1 / the longest.
                let [min_n, min_d, max_n, max_d, ..] = interval.interval;
                let fastest = if min_n == 0 { 0.0 } else { min_d as f64 / min_n as f64 };
                let slowest = if max_n == 0 { 0.0 } else { max_d as f64 / max_n as f64 };
                rates.extend(STEPPED_RATES.iter().copied().filter(|&r| (slowest..=fastest).contains(&(r as f64))));
                break;
            }
        }
        rates
    }
}

#[cfg(all(feature = "capture", target_os = "linux"))]
pub(crate) use sys::nodes;

#[cfg(test)]
mod tests {
    use super::*;

    fn node(number: u32, card: &str, captures: bool) -> VideoNode {
        VideoNode {
            path: PathBuf::from(format!("/dev/video{number}")),
            number,
            card: card.to_string(),
            captures,
            modes: if captures {
                vec![CameraMode { width: 640, height: 480, framerates: vec![30] }]
            } else {
                Vec::new()
            },
        }
    }

    fn link(link: &str, target: &str) -> NodeLink {
        NodeLink { link: PathBuf::from(link), target: PathBuf::from(target) }
    }

    // TEST23705: V4L2 cameras are listed by their udev by-id link (else
    // by-path, else the node), never by a node number the kernel may give
    // another camera; metadata nodes are not cameras; the camera with the
    // lowest node number is the default a feed naming none opens.
    #[test]
    fn test23705_v4l2_listing_names_cameras_stably() {
        let nodes = [
            node(0, "Integrated Camera", true),
            node(1, "Integrated Camera", false),
            node(2, "C920 HD Pro Webcam", true),
            node(4, "Capture Card", true),
        ];
        let links = [
            link("/dev/v4l/by-id/usb-Chicony_Integrated_Camera-video-index0", "/dev/video0"),
            link("/dev/v4l/by-id/usb-Chicony_Integrated_Camera-video-index1", "/dev/video1"),
            link("/dev/v4l/by-path/pci-0000:00:14.0-usb-0:8:1.0-video-index0", "/dev/video0"),
            link("/dev/v4l/by-path/pci-0000:00:14.0-usb-0:1:1.0-video-index0", "/dev/video2"),
        ];
        let list = listing(&nodes, &links).expect("a valid list");
        let ids: Vec<&str> = list.devices.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "/dev/v4l/by-id/usb-Chicony_Integrated_Camera-video-index0",
                "/dev/v4l/by-path/pci-0000:00:14.0-usb-0:1:1.0-video-index0",
                "/dev/video4",
            ]
        );
        assert!(list.devices[0].is_default);
        assert!(!list.devices[1].is_default && !list.devices[2].is_default);
        assert_eq!(list.devices[1].name, "C920 HD Pro Webcam");
        assert_eq!(list.devices[0].settings[0].choices[0].label, "640 × 480");

        let none = listing(&[node(1, "metadata", false)], &[]).expect("no camera is an answer");
        assert!(none.devices.is_empty());
    }
}
