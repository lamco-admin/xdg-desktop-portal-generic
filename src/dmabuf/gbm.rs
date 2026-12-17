//! The few libgbm calls capture needs, loaded when first used.
//!
//! A buffer is allocated, its planes exported as descriptors, and the object
//! destroyed: The descriptors keep the memory.

use std::{
    ffi::{c_int, c_void},
    os::fd::{FromRawFd, OwnedFd},
    path::Path,
    rc::Rc,
    sync::OnceLock,
};

use libloading::Library;

use super::{DmaBuffer, Plane};
use crate::error::PortalError;

/// `GBM_BO_USE_RENDERING`: The GPU renders into the buffer.
const USE_RENDERING: u32 = 1 << 2;

type CreateDevice = unsafe extern "C" fn(c_int) -> *mut c_void;
type DestroyDevice = unsafe extern "C" fn(*mut c_void);
type CreateWithModifiers2 =
    unsafe extern "C" fn(*mut c_void, u32, u32, u32, *const u64, u32, u32) -> *mut c_void;
type DestroyObject = unsafe extern "C" fn(*mut c_void);
type ObjectModifier = unsafe extern "C" fn(*mut c_void) -> u64;
type ObjectPlaneCount = unsafe extern "C" fn(*mut c_void) -> c_int;
type ObjectPlaneU32 = unsafe extern "C" fn(*mut c_void, c_int) -> u32;
type ObjectPlaneFd = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;

/// The libgbm functions, and the library keeping them loaded.
///
/// One copy is loaded for the life of the process, so a device that is dropped never closes the library.
/// A driver library can keep state that a closed library leaves dangling: A closed libEGL_nvidia crashed lamco-rdp-server
/// on NVIDIA 595.112 that way.
/// libgbm loads driver backends too, so it is kept loaded as well.
struct Api {
    create_device: CreateDevice,
    destroy_device: DestroyDevice,
    create_with_modifiers2: CreateWithModifiers2,
    destroy_object: DestroyObject,
    modifier: ObjectModifier,
    plane_count: ObjectPlaneCount,
    stride: ObjectPlaneU32,
    offset: ObjectPlaneU32,
    fd: ObjectPlaneFd,
    _library: Library,
}

static API: OnceLock<Option<Api>> = OnceLock::new();

impl Api {
    /// The loaded library, or `None` when libgbm isn't available.
    fn shared() -> Option<&'static Self> {
        API.get_or_init(Self::load).as_ref()
    }

    #[expect(unsafe_code, reason = "loading libgbm and its symbols")]
    fn load() -> Option<Self> {
        // SAFETY: libgbm has no initializer with side effects, and each symbol
        // is cast to the type its header declares.
        unsafe {
            let library = Library::new("libgbm.so.1").ok()?;
            Some(Self {
                create_device: *library.get::<CreateDevice>(b"gbm_create_device\0").ok()?,
                destroy_device: *library.get::<DestroyDevice>(b"gbm_device_destroy\0").ok()?,
                create_with_modifiers2: *library
                    .get::<CreateWithModifiers2>(b"gbm_bo_create_with_modifiers2\0")
                    .ok()?,
                destroy_object: *library.get::<DestroyObject>(b"gbm_bo_destroy\0").ok()?,
                modifier: *library
                    .get::<ObjectModifier>(b"gbm_bo_get_modifier\0")
                    .ok()?,
                plane_count: *library
                    .get::<ObjectPlaneCount>(b"gbm_bo_get_plane_count\0")
                    .ok()?,
                stride: *library
                    .get::<ObjectPlaneU32>(b"gbm_bo_get_stride_for_plane\0")
                    .ok()?,
                offset: *library.get::<ObjectPlaneU32>(b"gbm_bo_get_offset\0").ok()?,
                fd: *library
                    .get::<ObjectPlaneFd>(b"gbm_bo_get_fd_for_plane\0")
                    .ok()?,
                _library: library,
            })
        }
    }
}

/// A render device that buffers can be allocated on.
pub(crate) struct GbmDevice {
    api: &'static Api,
    device: *mut c_void,
    /// The device's descriptor, which libgbm keeps using.
    _node: OwnedFd,
}

impl std::fmt::Debug for GbmDevice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GbmDevice").finish_non_exhaustive()
    }
}

impl GbmDevice {
    /// Open the render node `node`.
    #[expect(unsafe_code, reason = "creating a gbm device")]
    pub(crate) fn open(node: &Path) -> Result<Rc<Self>, PortalError> {
        let fail = |what: String| PortalError::PipeWire(format!("DMA-BUF: {what}"));
        let api = Api::shared().ok_or_else(|| fail("libgbm isn't available".to_owned()))?;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(node)
            .map_err(|e| fail(format!("can't open {}: {e}", node.display())))?;
        let node_fd = OwnedFd::from(file);
        // SAFETY: The descriptor is open, and `_node` keeps it so.
        let device = unsafe { (api.create_device)(std::os::fd::AsRawFd::as_raw_fd(&node_fd)) };
        if device.is_null() {
            return Err(fail(format!("libgbm can't use {}", node.display())));
        }
        Ok(Rc::new(Self {
            api,
            device,
            _node: node_fd,
        }))
    }

    /// Allocate a buffer of `fourcc` and `modifiers`, of which the driver
    /// picks one.
    #[expect(unsafe_code, reason = "allocating through libgbm")]
    pub(crate) fn allocate(
        &self,
        width: u32,
        height: u32,
        fourcc: u32,
        modifiers: &[u64],
    ) -> Result<DmaBuffer, PortalError> {
        let fail = |what: &str| {
            PortalError::PipeWire(format!(
                "DMA-BUF: {what} for {width}x{height} {fourcc:#010x} {modifiers:#x?}"
            ))
        };
        let count = u32::try_from(modifiers.len()).map_err(|_| fail("too many modifiers"))?;
        // SAFETY: `device` is live, and `modifiers` holds `count` values.
        let object = unsafe {
            (self.api.create_with_modifiers2)(
                self.device,
                width,
                height,
                fourcc,
                modifiers.as_ptr(),
                count,
                USE_RENDERING,
            )
        };
        if object.is_null() {
            return Err(fail("libgbm allocated nothing"));
        }
        let result = self.export(object, width, height, fourcc);
        // SAFETY: `object` is live; the descriptors exported from it keep the
        // memory.
        unsafe { (self.api.destroy_object)(object) };
        result.map_err(|what| fail(&what))
    }

    #[expect(unsafe_code, reason = "reading a gbm object's planes")]
    fn export(
        &self,
        object: *mut c_void,
        width: u32,
        height: u32,
        fourcc: u32,
    ) -> Result<DmaBuffer, String> {
        // SAFETY: `object` is a live gbm object, and plane indexes stay below
        // the count libgbm gave.
        unsafe {
            let count = (self.api.plane_count)(object);
            let modifier = (self.api.modifier)(object);
            let mut planes = Vec::new();
            for plane in 0..count.max(0) {
                let fd = (self.api.fd)(object, plane);
                if fd < 0 {
                    return Err(format!("no descriptor for plane {plane}"));
                }
                let fd = OwnedFd::from_raw_fd(fd);
                let stride = (self.api.stride)(object, plane);
                // A dma-buf's size is where its end is.
                let size = nix::unistd::lseek(&fd, 0, nix::unistd::Whence::SeekEnd)
                    .ok()
                    .and_then(|size| u64::try_from(size).ok())
                    .unwrap_or_else(|| u64::from(stride) * u64::from(height));
                planes.push(Plane {
                    fd,
                    offset: (self.api.offset)(object, plane),
                    stride,
                    size,
                });
            }
            if planes.is_empty() {
                return Err("no planes".to_owned());
            }
            Ok(DmaBuffer {
                fourcc,
                width,
                height,
                modifier,
                planes,
            })
        }
    }
}

impl Drop for GbmDevice {
    #[expect(unsafe_code, reason = "destroying a gbm device")]
    fn drop(&mut self) {
        // SAFETY: `device` is live and nothing allocated from it is used after
        // this: Buffers hold descriptors, not the device.
        unsafe { (self.api.destroy_device)(self.device) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The first render node, where there is one.
    fn first_render_node() -> Option<std::path::PathBuf> {
        std::fs::read_dir("/dev/dri").ok().and_then(|dir| {
            dir.filter_map(Result::ok)
                .map(|entry| entry.path())
                .find(|path| path.to_string_lossy().contains("renderD"))
        })
    }

    /// Every device shares the one loaded library, so no device closes it.
    #[test]
    fn the_library_is_loaded_once() {
        let (Some(first), Some(second)) = (Api::shared(), Api::shared()) else {
            return;
        };
        assert!(std::ptr::eq(first, second));
    }

    /// A device opened after another was dropped, as a second client does, allocates as the first did.
    #[test]
    fn a_device_opened_after_another_was_dropped_allocates() {
        let Some(node) = first_render_node() else {
            return;
        };
        let Ok(first) = GbmDevice::open(&node) else {
            return;
        };
        drop(first);
        let Ok(second) = GbmDevice::open(&node) else {
            panic!("the second device didn't open after the first was dropped");
        };
        if let Ok(buffer) = second.allocate(64, 32, super::super::XRGB8888, &[0]) {
            assert!(!buffer.planes.is_empty());
        }
    }

    /// Allocating on the first render node, where there is one a user can open.
    #[test]
    fn a_render_node_allocates_a_buffer_with_planes() {
        let Some(node) = first_render_node() else {
            return;
        };
        let Ok(device) = GbmDevice::open(&node) else {
            return;
        };
        // Linear is the one modifier every driver takes.
        let Ok(buffer) = device.allocate(64, 32, super::super::XRGB8888, &[0]) else {
            return;
        };
        assert_eq!((buffer.width, buffer.height), (64, 32));
        assert!(!buffer.planes.is_empty());
        assert!(buffer.planes[0].stride >= 64 * 4);
        assert!(buffer.planes[0].size >= u64::from(buffer.planes[0].stride) * 32);
    }
}
