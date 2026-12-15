//! DMA-BUF buffers for capture: Allocated through libgbm on the render device a
//! compositor names, handed to it as `wl_buffer`s and to a `PipeWire` consumer as
//! DMA-BUF data blocks.
//!
//! libgbm is loaded when first needed, so the portal runs, with shared memory
//! only, where it isn't installed.

mod feedback;
mod gbm;

use std::{os::fd::OwnedFd, path::PathBuf};

pub(crate) use self::{feedback::Feedback, gbm::GbmDevice};

/// `DRM_FORMAT_MOD_LINEAR`.
#[cfg(test)]
pub(crate) const MODIFIER_LINEAR: u64 = 0;
/// `DRM_FORMAT_MOD_INVALID`: No modifier is known, the driver chooses.
#[cfg(test)]
pub(crate) const MODIFIER_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

/// The DRM fourcc of `a`, `b`, `c` and `d`.
const fn fourcc(code: [u8; 4]) -> u32 {
    u32::from_le_bytes(code)
}

/// `DRM_FORMAT_XRGB8888`: The bytes of `SPA_VIDEO_FORMAT_BGRx`.
pub(crate) const XRGB8888: u32 = fourcc(*b"XR24");
/// `DRM_FORMAT_ARGB8888`.
pub(crate) const ARGB8888: u32 = fourcc(*b"AR24");
/// `DRM_FORMAT_XBGR8888`: The bytes of `SPA_VIDEO_FORMAT_RGBx`.
pub(crate) const XBGR8888: u32 = fourcc(*b"XB24");
/// `DRM_FORMAT_ABGR8888`.
pub(crate) const ABGR8888: u32 = fourcc(*b"AB24");

/// Whether DMA-BUFs are used at all: `XDG_DESKTOP_PORTAL_GENERIC_DMABUF=0` (or
/// `off`) keeps capture to shared memory.
pub(crate) fn enabled() -> bool {
    !matches!(
        std::env::var("XDG_DESKTOP_PORTAL_GENERIC_DMABUF").as_deref(),
        Ok("0" | "off" | "no" | "false")
    )
}

/// What a compositor takes as DMA-BUFs for a capture session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct DmabufConstraints {
    /// The device buffers are to be allocated on (`dev_t`), when the compositor
    /// named one.
    pub device: Option<u64>,
    /// Each DRM format offered, with the modifiers it takes.
    pub formats: Vec<(u32, Vec<u64>)>,
}

impl DmabufConstraints {
    /// Whether nothing was offered.
    #[must_use]
    pub(crate) fn is_empty(&self) -> bool {
        self.formats.is_empty()
    }

    /// Read the `dmabuf_device` event's array: A `dev_t`.
    pub(crate) fn set_device(&mut self, bytes: &[u8]) {
        self.device = match bytes.len() {
            8 => bytes.try_into().ok().map(u64::from_ne_bytes),
            4 => bytes
                .try_into()
                .ok()
                .map(|bytes| u64::from(u32::from_ne_bytes(bytes))),
            _ => None,
        };
    }

    /// Read a `dmabuf_format` event: A format and an array of `u64` modifiers.
    pub(crate) fn add_format(&mut self, format: u32, modifiers: &[u8]) {
        let modifiers: Vec<u64> = modifiers
            .as_chunks::<8>()
            .0
            .iter()
            .map(|chunk| u64::from_ne_bytes(*chunk))
            .collect();
        match self.formats.iter_mut().find(|(known, _)| *known == format) {
            Some((_, known)) => known.extend(modifiers),
            None => self.formats.push((format, modifiers)),
        }
    }
}

/// The render node of the device `dev` (a `dev_t`) names, which may be the
/// device's primary node or its render node.
pub(crate) fn render_node_of(dev: u64) -> Option<PathBuf> {
    let (major, minor) = (libc_major(dev), libc_minor(dev));
    let link = std::fs::read_link(format!("/sys/dev/char/{major}:{minor}")).ok()?;
    let name = link.file_name()?.to_str()?;
    if name.starts_with("renderD") {
        return Some(PathBuf::from("/dev/dri").join(name));
    }
    // A primary node: Its render node is beside it.
    let siblings = std::fs::read_dir(link_dir(&link)?).ok()?;
    siblings
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().into_string().ok())
        .find(|name| name.starts_with("renderD"))
        .map(|name| PathBuf::from("/dev/dri").join(name))
}

/// The directory of `drm` nodes a sysfs link out of `/sys/dev/char` leads to.
fn link_dir(link: &std::path::Path) -> Option<PathBuf> {
    let resolved = PathBuf::from("/sys/dev/char")
        .join(link)
        .canonicalize()
        .ok()?;
    resolved.parent().map(std::path::Path::to_path_buf)
}

/// The major number of a `dev_t`, as glibc encodes it.
const fn libc_major(dev: u64) -> u64 {
    ((dev >> 8) & 0xfff) | ((dev >> 32) & !0xfff)
}

/// The minor number of a `dev_t`, as glibc encodes it.
const fn libc_minor(dev: u64) -> u64 {
    (dev & 0xff) | ((dev >> 12) & !0xff)
}

/// One plane of a buffer.
#[derive(Debug)]
pub(crate) struct Plane {
    /// A descriptor of the buffer's memory (each plane has its own).
    pub(crate) fd: OwnedFd,
    /// Where the plane starts in the buffer.
    pub(crate) offset: u32,
    /// The bytes between the starts of two rows.
    pub(crate) stride: u32,
    /// The size of the memory the descriptor names.
    pub(crate) size: u64,
}

/// A buffer allocated for capture.
#[derive(Debug)]
pub(crate) struct DmaBuffer {
    pub(crate) fourcc: u32,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) modifier: u64,
    pub(crate) planes: Vec<Plane>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_fourcc_codes_are_the_drm_ones() {
        assert_eq!(XRGB8888, 0x3432_5258);
        assert_eq!(ARGB8888, 0x3432_5241);
        assert_eq!(XBGR8888, 0x3432_4258);
        assert_eq!(ABGR8888, 0x3432_4241);
    }

    #[test]
    fn event_arrays_are_read_as_native_integers() {
        let mut constraints = DmabufConstraints::default();
        constraints.set_device(&0x1234_5678_u64.to_ne_bytes());
        assert_eq!(constraints.device, Some(0x1234_5678));
        let modifiers: Vec<u8> = [MODIFIER_LINEAR, 0x0100_0000_0000_0001_u64]
            .iter()
            .flat_map(|m| m.to_ne_bytes())
            .collect();
        constraints.add_format(XRGB8888, &modifiers);
        constraints.add_format(XRGB8888, &MODIFIER_INVALID.to_ne_bytes());
        assert_eq!(
            constraints.formats,
            [(
                XRGB8888,
                vec![MODIFIER_LINEAR, 0x0100_0000_0000_0001, MODIFIER_INVALID]
            )]
        );
    }

    #[test]
    fn a_dev_t_splits_into_major_and_minor_as_glibc_does() {
        // makedev(226, 128), the first render node.
        let dev = (226 << 8) | 128;
        assert_eq!((libc_major(dev), libc_minor(dev)), (226, 128));
    }
}
