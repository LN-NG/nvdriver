//! Clean-room `#![no_std]` NVKMS 580.178.04 UAPI validation and device/ownership/swap-group
//! state machine, wired via FFI into `kernel-open/nvidia-modeset/nvidia_rs_modeset.c`.
//!
//! Reference table verified directly from `target/stock-580-kmods/nvidia-modeset.ko`
//! (`nvKmsIoctl` `.rodata+0x25ee0`, 66 entries, stride 72, `paramsSize` at `+0x18`).

pub const EINVAL: i32 = -22;
pub const EPERM: i32 = -1;
pub const EBUSY: i32 = -16;
pub const ENOSPC: i32 = -28;
pub const EOPNOTSUPP: i32 = -95;

/// Stock `NV_MAX_DEVICES` upper bound on `rm_device_id`.
pub const MAX_RM_DEVICES: u32 = 32;

/// Minimum `ALLOC_DEVICE` size covering the reply header (`offset 624 + 52 bytes`).
pub const ALLOC_DEVICE_MIN_SIZE: u32 = 624 + 52;
pub const ALLOC_DEVICE_MAX_SIZE: u32 = 65536;

/// Exact 66-entry 580.178.04 `sizeof(struct NvKms*Params)` table dumped from
/// `target/stock-580-kmods/nvidia-modeset.ko` (`.rodata+0x25ee0`).
pub const NVKMS_PARAM_SIZES_580: [u32; 66] = [
    1512, 8, 172, 44, 20, 92, 37160, 720, 640, 171936, 52, 20, 72, 20, 36, 3112, 20, 152, 16, 16,
    12, 12, 32, 24, 40, 32, 24, 40, 20, 24, 16, 32, 48, 8, 8, 32, 24, 1196, 8, 8, 144, 140, 144,
    36, 12, 12, 40, 12, 2568, 1032, 32, 16, 12, 12, 24, 16, 12, 20, 20, 20, 328, 32, 16, 16, 12, 8,
];

/// Returns the exact stock 580.178.04 `paramsSize` for `cmd` (0 if out of range).
pub const fn param_size_580(cmd: u32) -> u32 {
    if (cmd as usize) < NVKMS_PARAM_SIZES_580.len() {
        NVKMS_PARAM_SIZES_580[cmd as usize]
    } else {
        0
    }
}

/// Validates `NVKMS_IOCTL_ALLOC_DEVICE` (`cmd = 0`) request parameters.
pub const fn validate_alloc_device(
    address: u64,
    size: u32,
    rm_device_id: u32,
    mig_device: u32,
) -> Result<(), i32> {
    if address == 0 || size < ALLOC_DEVICE_MIN_SIZE || size > ALLOC_DEVICE_MAX_SIZE {
        return Err(EINVAL);
    }
    if address > u64::MAX - (size as u64) {
        return Err(EINVAL);
    }
    if rm_device_id >= MAX_RM_DEVICES || mig_device != 0 {
        return Err(EINVAL);
    }
    Ok(())
}

/// Validates `NVKMS_IOCTL_FREE_DEVICE` (`cmd = 1`, 8 bytes) request parameters.
pub const fn validate_free_device(address: u64, size: u32, device_handle: u32) -> Result<(), i32> {
    if address == 0 || size < 4 || size > 65536 || device_handle == 0 {
        return Err(EINVAL);
    }
    Ok(())
}

/// Validates `NVKMS_IOCTL_QUERY_DISP` (`cmd = 2`, 172 bytes) on a headless
/// device (`numDisps == 0`): validates buffer size/alignment and rejects unknown
/// `dispHandle` with `-EINVAL` (matching stock `nvKmsQueryDisp`).
pub const fn validate_query_disp(
    address: u64,
    size: u32,
    device_exists: bool,
    disp_handle: u32,
    num_disps: u32,
) -> Result<(), i32> {
    if address == 0 || size != 172 || !device_exists || disp_handle == 0 || num_disps == 0 {
        return Err(EINVAL);
    }
    Ok(())
}

/// Validates `NVKMS_IOCTL_QUERY_FRAMELOCK` (`cmd = 28`, 20 bytes): stock
/// `nvKmsQueryFrameLock` takes `NvKmsFrameLockHandle` (not a device handle) and
/// rejects unknown handles with `-EINVAL` when no Quadro Sync board is present.
pub const fn validate_query_framelock(
    address: u64,
    size: u32,
    framelock_handle: u32,
    num_framelocks: u32,
) -> Result<(), i32> {
    if address == 0 || size != 20 || framelock_handle == 0 || num_framelocks == 0 {
        return Err(EINVAL);
    }
    Ok(())
}

/// Validates `NVKMS_IOCTL_GET_NEXT_EVENT` (`cmd = 32`, 48 bytes) request parameters.
pub const fn validate_get_next_event(address: u64, size: u32) -> Result<(), i32> {
    if address == 0 || size != 48 {
        return Err(EINVAL);
    }
    Ok(())
}

/// Validates `NVKMS_IOCTL_FREE_SWAP_GROUP` (`cmd = 47`, 12 bytes) request parameters.
pub const fn validate_free_swap_group(
    address: u64,
    size: u32,
    device_handle: u32,
    swap_group_handle: u32,
) -> Result<(), i32> {
    if address == 0 || size != 12 || device_handle == 0 || swap_group_handle == 0 {
        return Err(EINVAL);
    }
    Ok(())
}

/// Validates `NVKMS_IOCTL_DECLARE_EVENT_INTEREST` (`cmd = 33`) request parameters.
pub const fn validate_event_interest(address: u64, size: u32, mask: u32) -> Result<(), i32> {
    if address == 0 || size != 8 {
        return Err(EINVAL);
    }
    if mask != 0 {
        return Err(EOPNOTSUPP);
    }
    Ok(())
}

/// Validates `NVKMS_IOCTL_ALLOC_SWAP_GROUP` (`cmd = 46`, 40 bytes in 580.178.04)
/// request parameters on a headless (`numDisps == 0`) device.
pub const fn validate_alloc_swap_group(
    address: u64,
    size: u32,
    head_masks: &[u32; 8],
) -> Result<(), i32> {
    if address == 0 || size != 40 {
        return Err(EINVAL);
    }
    let mut i = 0;
    while i < 8 {
        if head_masks[i] != 0 {
            return Err(EINVAL);
        }
        i += 1;
    }
    Ok(())
}

/// Validates `NVKMS_IOCTL_FRAMEBUFFER_CONSOLE_DISABLED` (`cmd = 65`) from userspace:
/// stock 580.178.04 (`_nv000413kms`) restricts this ioctl to kernel-mode clients.
pub const fn validate_fbcon_disabled_userspace(
    address: u64,
    size: u32,
    device_exists: bool,
) -> Result<(), i32> {
    if address == 0 || size != 8 || !device_exists {
        return Err(EINVAL);
    }
    Err(EPERM)
}

/// Module-wide exclusive display ownership table indexed by `rm_device_id < 32`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OwnerEntry {
    pub in_use: bool,
    pub owner_file_id: u64,
    pub owner_device_handle: u32,
}

#[derive(Debug, Clone, Copy)]
pub struct OwnershipTable {
    entries: [OwnerEntry; MAX_RM_DEVICES as usize],
}

impl Default for OwnershipTable {
    fn default() -> Self {
        Self::new()
    }
}

impl OwnershipTable {
    pub const fn new() -> Self {
        Self {
            entries: [OwnerEntry {
                in_use: false,
                owner_file_id: 0,
                owner_device_handle: 0,
            }; MAX_RM_DEVICES as usize],
        }
    }

    pub fn grab(&mut self, rm_device_id: u32, file_id: u64, device_handle: u32) -> Result<(), i32> {
        if rm_device_id >= MAX_RM_DEVICES || device_handle == 0 {
            return Err(EINVAL);
        }
        let slot = &mut self.entries[rm_device_id as usize];
        if slot.in_use {
            if slot.owner_file_id == file_id && slot.owner_device_handle == device_handle {
                return Ok(());
            }
            return Err(EBUSY);
        }
        slot.in_use = true;
        slot.owner_file_id = file_id;
        slot.owner_device_handle = device_handle;
        Ok(())
    }

    pub fn release(
        &mut self,
        rm_device_id: u32,
        file_id: u64,
        device_handle: u32,
    ) -> Result<(), i32> {
        if rm_device_id >= MAX_RM_DEVICES || device_handle == 0 {
            return Err(EINVAL);
        }
        let slot = &mut self.entries[rm_device_id as usize];
        if !slot.in_use
            || slot.owner_file_id != file_id
            || slot.owner_device_handle != device_handle
        {
            return Err(EPERM);
        }
        slot.in_use = false;
        slot.owner_file_id = 0;
        slot.owner_device_handle = 0;
        Ok(())
    }

    pub fn is_owner(&self, rm_device_id: u32, file_id: u64, device_handle: u32) -> bool {
        if rm_device_id >= MAX_RM_DEVICES || device_handle == 0 {
            return false;
        }
        let slot = &self.entries[rm_device_id as usize];
        slot.in_use && slot.owner_file_id == file_id && slot.owner_device_handle == device_handle
    }

    pub fn release_device(&mut self, file_id: u64, device_handle: u32) {
        for slot in &mut self.entries {
            if slot.in_use
                && slot.owner_file_id == file_id
                && slot.owner_device_handle == device_handle
            {
                slot.in_use = false;
                slot.owner_file_id = 0;
                slot.owner_device_handle = 0;
            }
        }
    }

    pub fn release_all_for_file(&mut self, file_id: u64) {
        for slot in &mut self.entries {
            if slot.in_use && slot.owner_file_id == file_id {
                slot.in_use = false;
                slot.owner_file_id = 0;
                slot.owner_device_handle = 0;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stock_580_nvkms_param_sizes_match_binary_table() {
        assert_eq!(NVKMS_PARAM_SIZES_580.len(), 66);
        assert_eq!(param_size_580(0), 1512); // ALLOC_DEVICE
        assert_eq!(param_size_580(1), 8); // FREE_DEVICE
        assert_eq!(param_size_580(13), 20); // CHECK_LUT_NOTIFIER (retained in 580.178.04)
        assert_eq!(param_size_580(17), 152); // REGISTER_SURFACE
        assert_eq!(param_size_580(32), 48); // GET_NEXT_EVENT
        assert_eq!(param_size_580(33), 8); // DECLARE_EVENT_INTEREST
        assert_eq!(param_size_580(34), 8); // CLEAR_UNICAST_EVENT
        assert_eq!(param_size_580(38), 8); // GRAB_OWNERSHIP
        assert_eq!(param_size_580(39), 8); // RELEASE_OWNERSHIP
        assert_eq!(param_size_580(46), 40); // ALLOC_SWAP_GROUP (8 head masks + reply@36)
        assert_eq!(param_size_580(47), 12); // FREE_SWAP_GROUP
        assert_eq!(param_size_580(65), 8); // FRAMEBUFFER_CONSOLE_DISABLED
        assert_eq!(param_size_580(66), 0); // out of range
    }

    #[test]
    fn test_alloc_device() {
        assert_eq!(validate_alloc_device(0, 1512, 0, 0), Err(EINVAL));
        assert_eq!(validate_alloc_device(0x1000, 100, 0, 0), Err(EINVAL));
        assert_eq!(validate_alloc_device(0x1000, 1512, 32, 0), Err(EINVAL));
        assert_eq!(validate_alloc_device(0x1000, 1512, 0, 1), Err(EINVAL));
        assert_eq!(validate_alloc_device(0x1000, 1512, 0, 0), Ok(()));
    }

    #[test]
    fn test_declare_event_interest() {
        assert_eq!(validate_event_interest(0x1000, 8, 0), Ok(()));
        assert_eq!(validate_event_interest(0x1000, 8, 1), Err(EOPNOTSUPP));
        assert_eq!(validate_event_interest(0x1000, 12, 0), Err(EINVAL));
    }

    #[test]
    fn test_alloc_swap_group() {
        let zero_masks = [0u32; 8];
        let mut nonzero = [0u32; 8];
        nonzero[0] = 1;
        assert_eq!(validate_alloc_swap_group(0x1000, 40, &zero_masks), Ok(()));
        assert_eq!(
            validate_alloc_swap_group(0x1000, 12, &zero_masks),
            Err(EINVAL)
        );
        assert_eq!(validate_alloc_swap_group(0x1000, 40, &nonzero), Err(EINVAL));
    }

    #[test]
    fn test_fbcon_disabled_userspace() {
        assert_eq!(
            validate_fbcon_disabled_userspace(0x1000, 8, false),
            Err(EINVAL)
        );
        assert_eq!(
            validate_fbcon_disabled_userspace(0x1000, 8, true),
            Err(EPERM)
        );
    }

    #[test]
    fn test_free_device() {
        assert_eq!(validate_free_device(0, 8, 1), Err(EINVAL));
        assert_eq!(validate_free_device(0x1000, 2, 1), Err(EINVAL));
        assert_eq!(validate_free_device(0x1000, 8, 0), Err(EINVAL));
        assert_eq!(validate_free_device(0x1000, 8, 1), Ok(()));
    }

    #[test]
    fn test_query_disp() {
        assert_eq!(validate_query_disp(0, 172, true, 1, 1), Err(EINVAL));
        assert_eq!(validate_query_disp(0x1000, 168, true, 1, 1), Err(EINVAL));
        assert_eq!(validate_query_disp(0x1000, 172, false, 1, 1), Err(EINVAL));
        assert_eq!(validate_query_disp(0x1000, 172, true, 0, 1), Err(EINVAL));
        assert_eq!(validate_query_disp(0x1000, 172, true, 1, 0), Err(EINVAL));
        assert_eq!(validate_query_disp(0x1000, 172, true, 1, 1), Ok(()));
    }

    #[test]
    fn test_query_framelock() {
        assert_eq!(validate_query_framelock(0, 20, 1, 1), Err(EINVAL));
        assert_eq!(validate_query_framelock(0x1000, 16, 1, 1), Err(EINVAL));
        assert_eq!(validate_query_framelock(0x1000, 20, 0, 1), Err(EINVAL));
        assert_eq!(validate_query_framelock(0x1000, 20, 1, 0), Err(EINVAL));
        assert_eq!(validate_query_framelock(0x1000, 20, 1, 1), Ok(()));
    }

    #[test]
    fn test_get_next_event() {
        assert_eq!(validate_get_next_event(0, 48), Err(EINVAL));
        assert_eq!(validate_get_next_event(0x1000, 40), Err(EINVAL));
        assert_eq!(validate_get_next_event(0x1000, 48), Ok(()));
    }

    #[test]
    fn test_free_swap_group() {
        assert_eq!(validate_free_swap_group(0, 12, 1, 1), Err(EINVAL));
        assert_eq!(validate_free_swap_group(0x1000, 40, 1, 1), Err(EINVAL));
        assert_eq!(validate_free_swap_group(0x1000, 12, 0, 1), Err(EINVAL));
        assert_eq!(validate_free_swap_group(0x1000, 12, 1, 0), Err(EINVAL));
        assert_eq!(validate_free_swap_group(0x1000, 12, 1, 2), Ok(()));
    }

    #[test]
    fn test_grab_ownership() {
        let mut tbl = OwnershipTable::new();
        assert_eq!(tbl.grab(32, 1, 1), Err(EINVAL));
        assert_eq!(tbl.grab(0, 1, 0), Err(EINVAL));
        assert_eq!(tbl.grab(0, 1, 1), Ok(()));
        assert!(tbl.is_owner(0, 1, 1));
        assert_eq!(tbl.grab(0, 1, 1), Ok(()));
        assert_eq!(tbl.grab(0, 2, 1), Err(EBUSY));
    }

    #[test]
    fn test_release_ownership() {
        let mut tbl = OwnershipTable::new();
        assert_eq!(tbl.grab(0, 1, 1), Ok(()));
        assert_eq!(tbl.release(0, 2, 1), Err(EPERM));
        assert!(tbl.is_owner(0, 1, 1));
        assert_eq!(tbl.release(0, 1, 1), Ok(()));
        assert!(!tbl.is_owner(0, 1, 1));
        assert_eq!(tbl.grab(0, 2, 7), Ok(()));
        tbl.release_device(2, 7);
        assert!(!tbl.is_owner(0, 2, 7));
        assert_eq!(tbl.grab(0, 2, 9), Ok(()));
        tbl.release_all_for_file(2);
        assert!(!tbl.is_owner(0, 2, 9));
    }
}
