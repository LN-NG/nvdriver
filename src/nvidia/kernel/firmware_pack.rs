//! Owner of the packed firmware container loaded through the Linux firmware
//! loader. The container replaces the read-only data the original driver
//! carries: tools/extract_gv100_firmware.py and tools/gp106/acr_firmware.py
//! copy stored descriptor bytes out of the user's own 580.178.04 driver.
//! Loading checks the container format. The payloads remain packed and untrusted.
use core::{ffi::c_void, ptr::NonNull};
use nv_rs_core::gpu::firmware_pack::{self, Pack};

/// Path below the firmware search directories, NUL terminated.
const GV100: &[u8] = b"nvidia-rs/580.178.04/gv100.fw\0";
const GP106_ACR: &[u8] = b"nvidia-rs/580.178.04/gp106-acr.fw\0";
const GM20X: &[u8] = b"nvidia-rs/580.178.04/gm20x.fw\0";
const GP100: &[u8] = b"nvidia-rs/580.178.04/gp100.fw\0";
const GP10X: &[u8] = b"nvidia-rs/580.178.04/gp10x.fw\0";

unsafe extern "C" {
    fn nv_rs_firmware_request(
        pci: *mut c_void,
        name: *const u8,
        data: *mut *const u8,
        size: *mut usize,
        handle: *mut *mut c_void,
    ) -> i32;
    fn nv_rs_firmware_release(handle: *mut c_void);
    fn nv_rs_clock_store_alloc(bytes: usize) -> *mut c_void;
    fn nv_rs_clock_store_free(buffer: *mut c_void) -> i32;
}

/// CPU scratch storage shared by firmware paths; construction starts no engine.
pub(crate) struct Storage {
    pub(crate) pointer: NonNull<c_void>,
}
impl Storage {
    pub(crate) fn zeroed(bytes: usize) -> Option<Self> {
        Some(Self {
            pointer: NonNull::new(unsafe { nv_rs_clock_store_alloc(bytes) })?,
        })
    }
    pub(crate) fn aligned_for<T>(&self) -> bool {
        (self.pointer.as_ptr() as usize).is_multiple_of(core::mem::align_of::<T>())
    }
}
impl Drop for Storage {
    fn drop(&mut self) {
        let _ = unsafe { nv_rs_clock_store_free(self.pointer.as_ptr()) };
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The Linux firmware loader's errno; -2 when the file is not installed.
    Request(i32),
    Format(firmware_pack::Error),
}

pub struct LoadedPack {
    handle: NonNull<c_void>,
    data: NonNull<u8>,
    size: usize,
}

impl LoadedPack {
    /// Load and validate a named packed firmware container for this PCI function.
    /// # Safety
    /// `pci` is the live adapter token of the calling owner, `path_cstr` is NUL-terminated,
    /// and the caller is in sleepable process context without spinlocks held.
    pub unsafe fn request_named(pci: *mut c_void, path_cstr: &[u8]) -> Result<Self, Error> {
        unsafe {
            let mut data = core::ptr::null();
            let mut size = 0;
            let mut handle = core::ptr::null_mut();
            let error =
                nv_rs_firmware_request(pci, path_cstr.as_ptr(), &mut data, &mut size, &mut handle);
            if error != 0 {
                return Err(Error::Request(error));
            }
            let (Some(handle), Some(data)) = (NonNull::new(handle), NonNull::new(data.cast_mut()))
            else {
                if !handle.is_null() {
                    nv_rs_firmware_release(handle);
                }
                return Err(Error::Request(-5));
            };
            let loaded = Self { handle, data, size };
            // Validate once here; `pack` relies on it.
            Pack::parse(loaded.bytes()).map_err(Error::Format)?;
            Ok(loaded)
        }
    }

    /// Load and validate the GV100 container for this PCI function.
    /// # Safety
    /// `pci` is the live adapter token of the calling owner and the caller is
    /// in sleepable process context without spinlocks held.
    pub unsafe fn request_gv100(pci: *mut c_void) -> Result<Self, Error> {
        unsafe { Self::request_named(pci, GV100) }
    }

    /// GP106 HS/LS ACR data and SEC2 bootstrap loader, without GR dependencies.
    /// # Safety
    /// Same PCI owner and process-context contract as [`Self::request_gv100`].
    pub unsafe fn request_gp106_acr(pci: *mut c_void) -> Result<Self, Error> {
        let loaded = unsafe { Self::request_named(pci, GP106_ACR) }?;
        loaded.pack()?.check_gp106_acr().map_err(Error::Format)?;
        Ok(loaded)
    }

    /// Load and validate the Maxwell/Pascal pre-GSP container for `chip_id`.
    /// # Safety
    /// Same requirements as [`Self::request_gv100`].
    pub unsafe fn request_legacy(
        pci: *mut c_void,
        chip_id: nv_rs_core::gpu::legacy_hal::chip::ChipId,
    ) -> Result<Self, Error> {
        use nv_rs_core::gpu::legacy_hal::chip::ChipId;
        let path = match chip_id {
            ChipId::Gm107 | ChipId::Gm108 | ChipId::Gm200 | ChipId::Gm204 | ChipId::Gm206 => GM20X,
            ChipId::Gp100 => GP100,
            ChipId::Gp102 | ChipId::Gp104 | ChipId::Gp106 | ChipId::Gp107 | ChipId::Gp108 => GP10X,
        };
        unsafe { Self::request_named(pci, path) }
    }

    fn bytes(&self) -> &[u8] {
        // The loader keeps the buffer alive and unchanged until release.
        unsafe { core::slice::from_raw_parts(self.data.as_ptr(), self.size) }
    }

    pub fn size(&self) -> usize {
        self.size
    }

    pub fn pack(&self) -> Result<Pack<'_>, Error> {
        Pack::parse(self.bytes()).map_err(Error::Format)
    }
}

impl Drop for LoadedPack {
    fn drop(&mut self) {
        unsafe { nv_rs_firmware_release(self.handle.as_ptr()) };
    }
}
