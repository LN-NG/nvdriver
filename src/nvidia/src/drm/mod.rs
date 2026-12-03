//! Clean-room `#![no_std]` DRM GEM, PRIME fence, and semaphore-surface (semsurf)
//! UAPI validation and state logic matching stock NVIDIA 580.178.04 `nvidia-drm.ko`.
//!
//! Reference symbols verified in `target/stock-580-kmods/nvidia-drm.ko`:
//! - `nv_drm_gem_alloc_nvkms_memory_ioctl`
//! - `nv_drm_gem_import_nvkms_memory_ioctl`
//! - `nv_drm_gem_export_nvkms_memory_ioctl`
//! - `nv_drm_gem_export_dmabuf_memory_ioctl`
//! - `nv_drm_gem_import_userspace_memory_ioctl`
//! - `nv_drm_prime_fence_context_create_ioctl`
//! - `nv_drm_gem_prime_fence_attach_ioctl`
//! - `nv_drm_semsurf_fence_ctx_create_ioctl`
//! - `nv_drm_semsurf_fence_create_ioctl`
//! - `nv_drm_semsurf_fence_wait_ioctl`
//! - `nv_drm_semsurf_fence_attach_ioctl`

/// Linux errno constants returned by `nvidia-drm.ko` ioctl handlers.
pub const EINVAL: i32 = -22;
pub const ENOENT: i32 = -2;
pub const ENOMEM: i32 = -12;
pub const EOPNOTSUPP: i32 = -95;

/// Standard 4 KiB page size used for userspace GEM alignment checks.
pub const PAGE_SIZE: u64 = 4096;

/// Hard cap on single userspace/NVKMS GEM allocation size (4 GiB) to prevent
/// unbounded kernel page-array allocation from untrusted ioctl parameters.
pub const MAX_GEM_ALLOC_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// Exact `drm_nvidia_gem_object_type` values from stock 580.178.04 `nvidia-drm-ioctl.h`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum GemObjectType {
    NvkmsMemory = 0,
    DmaBuf = 1,
    UserMemory = 2,
    SemSurf = 3,
    PrimeFenceCtx = 4,
    Unknown = 0x7fff_ffff,
}

impl GemObjectType {
    /// Returns the userspace-visible `NV_DRM_GEM_OBJECT_*` identifier for
    /// `DRM_IOCTL_NVIDIA_GEM_IDENTIFY_OBJECT`.
    pub const fn to_uapi(self) -> u32 {
        match self {
            Self::NvkmsMemory => 0,
            Self::DmaBuf => 1,
            Self::UserMemory => 2,
            Self::SemSurf => 3,
            Self::PrimeFenceCtx | Self::Unknown => 0x7fff_ffff,
        }
    }
}

/// Validates `DRM_IOCTL_NVIDIA_GEM_ALLOC_NVKMS_MEMORY` parameters matching stock
/// `nv_drm_gem_alloc_nvkms_memory_ioctl` (`nvidia-drm-gem-nvkms-memory.c:615`),
/// using the caller's host kernel `page_size` (4 KiB on x86_64, 4/16/64 KiB on ARM64).
pub const fn validate_gem_alloc_nvkms_with_page_size(
    modeset_enabled: bool,
    pad0: u16,
    pad1: u32,
    memory_size: u64,
    page_size: u64,
) -> Result<u64, i32> {
    if page_size == 0 || !page_size.is_power_of_two() {
        return Err(EINVAL);
    }
    if !modeset_enabled {
        return Err(EOPNOTSUPP);
    }
    if pad0 != 0 || pad1 != 0 {
        return Err(EINVAL);
    }
    if memory_size == 0 || memory_size > MAX_GEM_ALLOC_BYTES {
        return Err(EINVAL);
    }
    // Round up to host page_size without overflow and keep within MAX_GEM_ALLOC_BYTES.
    match memory_size.checked_add(page_size - 1) {
        Some(v) => {
            let aligned = v & !(page_size - 1);
            if aligned == 0 || aligned > MAX_GEM_ALLOC_BYTES {
                Err(EINVAL)
            } else {
                Ok(aligned)
            }
        }
        None => Err(EINVAL),
    }
}

/// Convenience 4 KiB-page wrapper around [`validate_gem_alloc_nvkms_with_page_size`].
pub const fn validate_gem_alloc_nvkms(
    modeset_enabled: bool,
    pad0: u16,
    pad1: u32,
    memory_size: u64,
) -> Result<u64, i32> {
    validate_gem_alloc_nvkms_with_page_size(modeset_enabled, pad0, pad1, memory_size, PAGE_SIZE)
}

/// Validates `DRM_IOCTL_NVIDIA_GEM_IMPORT_NVKMS_MEMORY` parameters matching stock
/// `nv_drm_gem_import_nvkms_memory_ioctl` (`nvidia-drm-gem-nvkms-memory.c:515`).
pub const fn validate_gem_import_nvkms(
    modeset_enabled: bool,
    mem_size: u64,
    nvkms_params_ptr: u64,
    nvkms_params_size: u64,
) -> Result<u64, i32> {
    if !modeset_enabled {
        return Err(EOPNOTSUPP);
    }
    if mem_size == 0 || mem_size > MAX_GEM_ALLOC_BYTES {
        return Err(EINVAL);
    }
    if nvkms_params_ptr == 0 || nvkms_params_size == 0 || nvkms_params_size > 65536 {
        return Err(EINVAL);
    }
    match mem_size.checked_add(PAGE_SIZE - 1) {
        Some(v) => Ok(v & !(PAGE_SIZE - 1)),
        None => Err(EINVAL),
    }
}

/// Validates `DRM_IOCTL_NVIDIA_GEM_EXPORT_NVKMS_MEMORY` parameters matching stock
/// `nv_drm_gem_export_nvkms_memory_ioctl` (`nvidia-drm-gem-nvkms-memory.c:566`).
pub const fn validate_gem_export_nvkms(
    modeset_enabled: bool,
    pad: u32,
    obj_type: Option<GemObjectType>,
    nvkms_params_ptr: u64,
    nvkms_params_size: u64,
) -> Result<(), i32> {
    if !modeset_enabled {
        return Err(EOPNOTSUPP);
    }
    if pad != 0 {
        return Err(EINVAL);
    }
    if !matches!(obj_type, Some(GemObjectType::NvkmsMemory)) {
        return Err(EINVAL);
    }
    if nvkms_params_ptr == 0 || nvkms_params_size == 0 || nvkms_params_size > 65536 {
        return Err(EINVAL);
    }
    Ok(())
}

/// Validates `DRM_IOCTL_NVIDIA_GEM_EXPORT_DMABUF_MEMORY` parameters matching stock
/// `nv_drm_gem_export_dmabuf_memory_ioctl` (`nvidia-drm-gem-dma-buf.c:168`).
pub const fn validate_gem_export_dmabuf(
    modeset_enabled: bool,
    pad: u32,
    obj_type: Option<GemObjectType>,
    nvkms_params_ptr: u64,
    nvkms_params_size: u64,
) -> Result<(), i32> {
    if !modeset_enabled {
        return Err(EINVAL);
    }
    if pad != 0 {
        return Err(EINVAL);
    }
    if !matches!(obj_type, Some(GemObjectType::DmaBuf)) {
        return Err(EINVAL);
    }
    if nvkms_params_ptr == 0 || nvkms_params_size == 0 || nvkms_params_size > 65536 {
        return Err(EINVAL);
    }
    Ok(())
}

/// Validates `DRM_IOCTL_NVIDIA_GEM_IMPORT_USERSPACE_MEMORY` parameters matching
/// stock `nv_drm_gem_import_userspace_memory_ioctl` (`nvidia-drm-gem-user-memory.c:187`),
/// using the caller's host kernel `page_size` (4 KiB on x86_64, 4/16/64 KiB on ARM64).
pub const fn validate_gem_import_userspace_with_page_size(
    address: u64,
    size: u64,
    page_size: u64,
) -> Result<u64, i32> {
    if page_size == 0 || !page_size.is_power_of_two() {
        return Err(EINVAL);
    }
    if (address & (page_size - 1)) != 0 {
        return Err(EINVAL);
    }
    if size == 0 || (size & (page_size - 1)) != 0 || size > MAX_GEM_ALLOC_BYTES {
        return Err(EINVAL);
    }
    if address.checked_add(size).is_none() {
        return Err(EINVAL);
    }
    Ok(size / page_size)
}

/// Convenience 4 KiB-page wrapper around [`validate_gem_import_userspace_with_page_size`].
pub const fn validate_gem_import_userspace(address: u64, size: u64) -> Result<u64, i32> {
    validate_gem_import_userspace_with_page_size(address, size, PAGE_SIZE)
}

/// Validates `DRM_IOCTL_NVIDIA_PRIME_FENCE_CONTEXT_CREATE` parameters matching
/// stock `nv_drm_prime_fence_context_create_ioctl` (`nvidia-drm-fence.c:462`).
pub const fn validate_prime_fence_ctx_create(
    modeset_enabled: bool,
    size: u64,
    import_ptr: u64,
    import_size: u64,
    event_ptr: u64,
    event_size: u64,
) -> Result<(), i32> {
    if !modeset_enabled {
        return Err(EOPNOTSUPP);
    }
    if size == 0 || import_ptr == 0 || import_size == 0 || event_ptr == 0 || event_size == 0 {
        return Err(EINVAL);
    }
    Ok(())
}

/// Validates `DRM_IOCTL_NVIDIA_GEM_PRIME_FENCE_ATTACH` parameters matching stock
/// `nv_drm_gem_prime_fence_attach_ioctl` (`nvidia-drm-fence.c:519`).
pub const fn validate_gem_prime_fence_attach(
    modeset_enabled: bool,
    pad: u32,
    target_present: bool,
    ctx_type: Option<GemObjectType>,
) -> Result<(), i32> {
    if !modeset_enabled {
        return Err(EOPNOTSUPP);
    }
    if pad != 0 || !target_present {
        return Err(EINVAL);
    }
    if !matches!(ctx_type, Some(GemObjectType::PrimeFenceCtx)) {
        return Err(EINVAL);
    }
    Ok(())
}

/// Validates `DRM_IOCTL_NVIDIA_SEMSURF_FENCE_CTX_CREATE` parameters matching stock
/// `nv_drm_semsurf_fence_ctx_create_ioctl` (`nvidia-drm-fence.c:1312`).
pub const fn validate_semsurf_fence_ctx_create(
    modeset_enabled: bool,
    nvkms_params_ptr: u64,
    nvkms_params_size: u64,
) -> Result<(), i32> {
    if !modeset_enabled {
        return Err(EOPNOTSUPP);
    }
    if nvkms_params_ptr == 0 || nvkms_params_size == 0 || nvkms_params_size > 65536 {
        return Err(EINVAL);
    }
    Ok(())
}

/// Validates `DRM_IOCTL_NVIDIA_SEMSURF_FENCE_CREATE` parameters matching stock
/// `nv_drm_semsurf_fence_create_ioctl` (`nvidia-drm-fence.c:1475`).
pub const fn validate_semsurf_fence_create(
    modeset_enabled: bool,
    pad: u32,
    ctx_type: Option<GemObjectType>,
) -> Result<(), i32> {
    if !modeset_enabled {
        return Err(EOPNOTSUPP);
    }
    if pad != 0 || !matches!(ctx_type, Some(GemObjectType::SemSurf)) {
        return Err(EINVAL);
    }
    Ok(())
}

/// Validates `DRM_IOCTL_NVIDIA_SEMSURF_FENCE_WAIT` parameters matching stock
/// `nv_drm_semsurf_fence_wait_ioctl` (`nvidia-drm-fence.c:1639`).
pub const fn validate_semsurf_fence_wait(
    modeset_enabled: bool,
    fd: i32,
    ctx_type: Option<GemObjectType>,
) -> Result<(), i32> {
    if !modeset_enabled {
        return Err(EOPNOTSUPP);
    }
    if fd < 0 || !matches!(ctx_type, Some(GemObjectType::SemSurf)) {
        return Err(EINVAL);
    }
    Ok(())
}

/// Validates `DRM_IOCTL_NVIDIA_SEMSURF_FENCE_ATTACH` parameters matching stock
/// `nv_drm_semsurf_fence_attach_ioctl` (`nvidia-drm-fence.c:1752`).
pub const fn validate_semsurf_fence_attach(
    modeset_enabled: bool,
    target_present: bool,
    ctx_type: Option<GemObjectType>,
) -> Result<(), i32> {
    if !modeset_enabled {
        return Err(EOPNOTSUPP);
    }
    if !target_present || !matches!(ctx_type, Some(GemObjectType::SemSurf)) {
        return Err(EINVAL);
    }
    Ok(())
}

/// Monotonic 64-bit semaphore-surface timeline tracker used by semsurf fences.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SemSurfTimeline {
    current: u64,
}

impl SemSurfTimeline {
    pub const fn new(initial: u64) -> Self {
        Self { current: initial }
    }

    pub const fn current(&self) -> u64 {
        self.current
    }

    pub const fn is_signaled(&self, wait_value: u64) -> bool {
        self.current >= wait_value
    }

    /// Advances the timeline monotonically to `new_value` (never regresses).
    pub fn signal(&mut self, new_value: u64) -> bool {
        if new_value > self.current {
            self.current = new_value;
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gem_alloc_nvkms_validation_matches_stock_580() {
        assert_eq!(validate_gem_alloc_nvkms(false, 0, 0, 4096), Err(EOPNOTSUPP));
        assert_eq!(validate_gem_alloc_nvkms(true, 1, 0, 4096), Err(EINVAL));
        assert_eq!(validate_gem_alloc_nvkms(true, 0, 1, 4096), Err(EINVAL));
        assert_eq!(validate_gem_alloc_nvkms(true, 0, 0, 0), Err(EINVAL));
        assert_eq!(validate_gem_alloc_nvkms(true, 0, 0, 1), Ok(4096));
        assert_eq!(validate_gem_alloc_nvkms(true, 0, 0, 8192), Ok(8192));
        assert_eq!(
            validate_gem_alloc_nvkms(true, 0, 0, MAX_GEM_ALLOC_BYTES + 1),
            Err(EINVAL)
        );
        // ARM64 64 KiB page size support
        assert_eq!(
            validate_gem_alloc_nvkms_with_page_size(true, 0, 0, 1, 65536),
            Ok(65536)
        );
        assert_eq!(
            validate_gem_alloc_nvkms_with_page_size(true, 0, 0, 65536, 65536),
            Ok(65536)
        );
        assert_eq!(
            validate_gem_alloc_nvkms_with_page_size(true, 0, 0, 4096, 0),
            Err(EINVAL)
        );
        assert_eq!(
            validate_gem_alloc_nvkms_with_page_size(true, 0, 0, 4096, 3),
            Err(EINVAL)
        );
    }

    #[test]
    fn gem_import_export_nvkms_and_dmabuf_validation() {
        assert_eq!(
            validate_gem_import_nvkms(false, 4096, 0x1000, 64),
            Err(EOPNOTSUPP)
        );
        assert_eq!(validate_gem_import_nvkms(true, 0, 0x1000, 64), Err(EINVAL));
        assert_eq!(validate_gem_import_nvkms(true, 4096, 0, 64), Err(EINVAL));
        assert_eq!(
            validate_gem_import_nvkms(true, 4096, 0x1000, 0),
            Err(EINVAL)
        );
        assert_eq!(validate_gem_import_nvkms(true, 5000, 0x1000, 64), Ok(8192));

        assert_eq!(
            validate_gem_export_nvkms(false, 0, Some(GemObjectType::NvkmsMemory), 0x1000, 64),
            Err(EOPNOTSUPP)
        );
        assert_eq!(
            validate_gem_export_nvkms(true, 1, Some(GemObjectType::NvkmsMemory), 0x1000, 64),
            Err(EINVAL)
        );
        assert_eq!(
            validate_gem_export_nvkms(true, 0, Some(GemObjectType::UserMemory), 0x1000, 64),
            Err(EINVAL)
        );
        assert_eq!(
            validate_gem_export_nvkms(true, 0, Some(GemObjectType::NvkmsMemory), 0x1000, 64),
            Ok(())
        );

        assert_eq!(
            validate_gem_export_dmabuf(false, 0, Some(GemObjectType::DmaBuf), 0x1000, 64),
            Err(EINVAL)
        );
        assert_eq!(
            validate_gem_export_dmabuf(true, 0, Some(GemObjectType::NvkmsMemory), 0x1000, 64),
            Err(EINVAL)
        );
        assert_eq!(
            validate_gem_export_dmabuf(true, 0, Some(GemObjectType::DmaBuf), 0x1000, 64),
            Ok(())
        );
    }

    #[test]
    fn gem_import_userspace_validation_enforces_page_alignment() {
        assert_eq!(validate_gem_import_userspace(0x1001, 4096), Err(EINVAL));
        assert_eq!(validate_gem_import_userspace(0x1000, 4095), Err(EINVAL));
        assert_eq!(validate_gem_import_userspace(0x1000, 0), Err(EINVAL));
        assert_eq!(
            validate_gem_import_userspace(u64::MAX - 4095, 8192),
            Err(EINVAL)
        );
        assert_eq!(validate_gem_import_userspace(0x7000_0000, 16384), Ok(4));
        // ARM64 64 KiB page size support
        assert_eq!(
            validate_gem_import_userspace_with_page_size(0x7000_0000, 65536, 65536),
            Ok(1)
        );
        assert_eq!(
            validate_gem_import_userspace_with_page_size(0x7000_1000, 65536, 65536),
            Err(EINVAL)
        );
    }

    #[test]
    fn prime_and_semsurf_fence_validation_and_timeline() {
        assert_eq!(
            validate_prime_fence_ctx_create(false, 4096, 1, 16, 2, 16),
            Err(EOPNOTSUPP)
        );
        assert_eq!(
            validate_prime_fence_ctx_create(true, 4096, 1, 16, 2, 16),
            Ok(())
        );
        assert_eq!(
            validate_gem_prime_fence_attach(true, 0, true, Some(GemObjectType::SemSurf)),
            Err(EINVAL)
        );
        assert_eq!(
            validate_gem_prime_fence_attach(true, 0, true, Some(GemObjectType::PrimeFenceCtx)),
            Ok(())
        );

        assert_eq!(validate_semsurf_fence_ctx_create(true, 0x1000, 32), Ok(()));
        assert_eq!(
            validate_semsurf_fence_create(true, 0, Some(GemObjectType::SemSurf)),
            Ok(())
        );
        assert_eq!(
            validate_semsurf_fence_wait(true, -1, Some(GemObjectType::SemSurf)),
            Err(EINVAL)
        );
        assert_eq!(
            validate_semsurf_fence_wait(true, 5, Some(GemObjectType::SemSurf)),
            Ok(())
        );
        assert_eq!(
            validate_semsurf_fence_attach(true, true, Some(GemObjectType::SemSurf)),
            Ok(())
        );

        let mut tl = SemSurfTimeline::new(10);
        assert!(tl.is_signaled(10));
        assert!(!tl.is_signaled(11));
        assert!(!tl.signal(9));
        assert!(tl.signal(15));
        assert!(tl.is_signaled(15));
        assert_eq!(GemObjectType::NvkmsMemory.to_uapi(), 0);
        assert_eq!(GemObjectType::DmaBuf.to_uapi(), 1);
        assert_eq!(GemObjectType::UserMemory.to_uapi(), 2);
        assert_eq!(GemObjectType::SemSurf.to_uapi(), 3);
        assert_eq!(GemObjectType::PrimeFenceCtx.to_uapi(), 0x7fff_ffff);
    }
}
