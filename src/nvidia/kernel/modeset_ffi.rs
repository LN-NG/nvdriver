//! Kernel C-ABI FFI bridge for `nvidia-modeset` (`nv-modeset-interface.h`, 580.178.04).
//!
//! Exposes `nv_rs_modeset_*` entry points backed by `nv_rs_core::gpu::display::ModesetRegistry`,
//! synchronized via `nv_rs_rm_api_lock`/`unlock`. Prefixed `nv_rs_modeset_*` so `nvidia_rs.ko`
//! can coexist with stock `nvidia.ko` during side-by-side Dual-GPU Parity runs without
//! colliding on Linux's global `EXPORT_SYMBOL(nvidia_get_rm_ops)` namespace.

use core::{ptr, slice};
use nv_rs_abi::NvStatus;
use nv_rs_core::gpu::display::display_channels::{
    DispIrqCallback, DispIrqEventKind, DispIrqRegistry, DisplayEngineState, RmKernelOp, NV_OK,
};
use nv_rs_core::gpu::display::{
    DisplayProfile, ModesetRegistry, NvGpuInfo, NvGpuPciInfo, NvModesetCallbacks, NvModesetRmOps,
    NvModesetSystemInfo, NV_MAX_GPUS, NV_MODESET_VERSION_STRING,
};

unsafe extern "C" {
    fn nv_rs_rm_api_lock();
    fn nv_rs_rm_api_unlock();
    fn nv_rs_rmapi_kernel_open_gpu(gpu_id: u32) -> i32;
    fn nv_rs_rmapi_kernel_close_gpu(gpu_id: u32);
}

static mut MODESET_REG: ModesetRegistry = ModesetRegistry::new();
static mut DISP_IRQS: DispIrqRegistry = DispIrqRegistry::new();
static mut DISP_ENGINE: DisplayEngineState = DisplayEngineState::new_headless();
static mut MODESET_VERSION_CSTR: [u8; 64] = [0; 64];

/// Configures the live `DisplayEngineState` when a GPU's `NV_FUSE_STATUS_OPT_DISPLAY`
/// (`0x21c04`, REA `_nv030372rm`) reports display hardware is NOT fused off (`bit 0 == 0`).
///
/// # Safety
/// Must be called while `nv_rs_rm_api_lock` is already held (identical to `register_live_gpu`).
#[inline(never)]
pub(crate) unsafe fn configure_live_display(boot0: u32, opt_display_fuse: u32) {
    unsafe {
        if (opt_display_fuse & 1) != 0 {
            return;
        }
        use nv_rs_core::gpu::chip_arch::ArchFamily;
        let arch_id = (boot0 >> 20) & 0x1ff;
        let family = match arch_id {
            0x110..=0x11f => ArchFamily::Maxwell1,
            0x120..=0x12f => ArchFamily::Maxwell2,
            0x130..=0x13f => ArchFamily::Pascal,
            0x140..=0x14f => ArchFamily::Volta,
            0x160..=0x16f => ArchFamily::Turing,
            0x170..=0x17f => ArchFamily::Ampere,
            0x190..=0x19f => ArchFamily::Ada,
            0x180..=0x18f => ArchFamily::Hopper,
            0x1a0..=0x1af => ArchFamily::Blackwell1,
            0x1b0..=0x1bf => ArchFamily::Blackwell2,
            0x1c0..=0x1cf => ArchFamily::Rubin,
            _ => ArchFamily::Volta,
        };
        // Standard 4-head NVDisplay configuration (Titan V / Quadro GV100 / Turing-Blackwell desktop).
        disp_mut().configure_display(family, 4, 0xff, 0x0f, &[]);
    }
}

struct LockGuard;

impl LockGuard {
    #[inline(always)]
    unsafe fn acquire() -> Self {
        unsafe {
            nv_rs_rm_api_lock();
            Self
        }
    }
}

impl Drop for LockGuard {
    #[inline(always)]
    fn drop(&mut self) {
        unsafe { nv_rs_rm_api_unlock() };
    }
}

#[inline(always)]
unsafe fn reg_mut() -> &'static mut ModesetRegistry {
    unsafe { &mut *ptr::addr_of_mut!(MODESET_REG) }
}

#[inline(always)]
unsafe fn irqs_mut() -> &'static mut DispIrqRegistry {
    unsafe { &mut *ptr::addr_of_mut!(DISP_IRQS) }
}

#[inline(always)]
unsafe fn disp_mut() -> &'static mut DisplayEngineState {
    unsafe { &mut *ptr::addr_of_mut!(DISP_ENGINE) }
}

/// Registers a live probed GPU in the `nvidia-modeset` RM registry.
///
/// # Safety
/// Must be called while `nv_rs_rm_api_lock` is already held (e.g., from `activate_runtime`
/// on `nvidia_rs_rt` while the opener thread holds `nv_rs_rm_api_lock`). Re-acquiring the
/// lock here would self-deadlock.
#[inline(never)]
pub(crate) unsafe fn register_live_gpu(gpu_id: u32) {
    unsafe {
        let info = NvGpuInfo {
            gpu_id,
            pci_info: NvGpuPciInfo {
                domain: (gpu_id >> 16) & 0xffff,
                bus: ((gpu_id >> 8) & 0xff) as u8,
                slot: (gpu_id & 0xff) as u8,
                function: 0,
            },
            needs_numa_setup: 0,
            os_device_ptr: 0,
        };
        let _ = reg_mut().register_gpu(info);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_modeset_register_gpu(
    gpu_id: u32,
    domain: u32,
    bus: u8,
    slot: u8,
    function: u8,
    os_device_ptr: *mut core::ffi::c_void,
) -> bool {
    unsafe {
        let info = NvGpuInfo {
            gpu_id,
            pci_info: NvGpuPciInfo {
                domain,
                bus,
                slot,
                function,
            },
            needs_numa_setup: 0,
            os_device_ptr: os_device_ptr as usize,
        };
        let (ok, probe_fn) = {
            let _guard = LockGuard::acquire();
            let existed = reg_mut().gpu_info(gpu_id).is_some();
            let ok = reg_mut().register_gpu(info);
            let probe_fn = if ok && !existed {
                reg_mut().callbacks().map_or(0, |cb| cb.probe)
            } else {
                0
            };
            (ok, probe_fn)
        };
        if probe_fn != 0 {
            let cb: extern "C" fn(*const NvGpuInfo) = core::mem::transmute(probe_fn);
            cb(&info);
        }
        ok
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_modeset_unregister_gpu(gpu_id: u32) -> bool {
    unsafe {
        let (removed, remove_fn) = {
            let _guard = LockGuard::acquire();
            let removed = reg_mut().unregister_gpu(gpu_id);
            let remove_fn = if removed {
                reg_mut().callbacks().map_or(0, |cb| cb.remove)
            } else {
                0
            };
            (removed, remove_fn)
        };
        if remove_fn != 0 {
            let cb: extern "C" fn(u32) = core::mem::transmute(remove_fn);
            cb(gpu_id);
        }
        removed
    }
}

/// Dispatches `nvidia_modeset_callbacks_t::suspend` matching `nv-modeset-interface.c`
/// and marks the GPU suspended in `DISP_IRQS`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_modeset_notify_suspend(gpu_id: u32) {
    unsafe {
        let suspend_fn = {
            let _guard = LockGuard::acquire();
            irqs_mut().set_gpu_suspended(gpu_id & 0x1f, true);
            reg_mut().callbacks().map_or(0, |cb| cb.suspend)
        };
        if suspend_fn != 0 {
            let cb: extern "C" fn(u32) = core::mem::transmute(suspend_fn);
            cb(gpu_id);
        }
    }
}

/// Dispatches `nvidia_modeset_callbacks_t::resume` matching `nv-modeset-interface.c`
/// and clears the GPU suspended flag in `DISP_IRQS`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_modeset_notify_resume(gpu_id: u32) {
    unsafe {
        let resume_fn = {
            let _guard = LockGuard::acquire();
            irqs_mut().set_gpu_suspended(gpu_id & 0x1f, false);
            reg_mut().callbacks().map_or(0, |cb| cb.resume)
        };
        if resume_fn != 0 {
            let cb: extern "C" fn(u32) = core::mem::transmute(resume_fn);
            cb(gpu_id);
        }
    }
}

/// Registers a hotplug (`1`), vblank (`2`), or RG-line (`3`) display IRQ callback.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_modeset_register_irq_callback(
    kind: u32,
    gpu_id: u32,
    head_or_dpy_mask: u32,
    rg_line_num: u32,
    callback_fn: usize,
    user_data: usize,
) -> i32 {
    unsafe {
        let ev = match kind {
            1 => DispIrqEventKind::Hotplug,
            2 => DispIrqEventKind::Vblank,
            3 => DispIrqEventKind::RgLine,
            _ => return -22,
        };
        let _guard = LockGuard::acquire();
        match irqs_mut().register(
            ev,
            gpu_id,
            head_or_dpy_mask,
            rg_line_num,
            callback_fn,
            user_data,
        ) {
            Ok(slot) => slot as i32,
            Err(_) => -22,
        }
    }
}

/// Unregisters a display IRQ callback slot.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_modeset_unregister_irq_callback(slot: u32) -> bool {
    unsafe {
        let _guard = LockGuard::acquire();
        irqs_mut().unregister(slot as usize)
    }
}

/// Dispatches hotplug (`1`), vblank (`2`), or RG-line (`3`) display IRQ callbacks
/// without holding `nv_rs_rm_api_lock` during callback invocation.
#[unsafe(no_mangle)]
#[inline(never)]
pub unsafe extern "C" fn nv_rs_modeset_dispatch_irq(
    kind: u32,
    gpu_id: u32,
    head_or_dpy: u32,
    extra_unplug_mask: u32,
) -> u32 {
    unsafe {
        let ev = match kind {
            1 => DispIrqEventKind::Hotplug,
            2 => DispIrqEventKind::Vblank,
            3 => DispIrqEventKind::RgLine,
            _ => return 0,
        };
        let mut batch = [DispIrqCallback::default(); 4];
        let count = {
            let _guard = LockGuard::acquire();
            match ev {
                DispIrqEventKind::Hotplug => {
                    irqs_mut().record_hotplug(head_or_dpy, extra_unplug_mask)
                }
                DispIrqEventKind::Vblank => {
                    let _ = irqs_mut().increment_vblank(head_or_dpy);
                }
                DispIrqEventKind::RgLine => {}
            }
            irqs_mut().collect_matching(ev, gpu_id, head_or_dpy, &mut batch)
        };
        let mut i = 0;
        while i < count {
            if batch[i].callback_fn != 0 {
                let cb: extern "C" fn(usize, u32) = core::mem::transmute(batch[i].callback_fn);
                cb(batch[i].user_data, head_or_dpy);
            }
            i += 1;
        }
        count as u32
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_modeset_alloc_stack(sp: *mut *mut core::ffi::c_void) -> i32 {
    unsafe {
        if !sp.is_null() {
            *sp = ptr::null_mut();
        }
        0
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_modeset_free_stack(_sp: *mut core::ffi::c_void) {}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_modeset_enumerate_gpus(gpu_info: *mut NvGpuInfo) -> u32 {
    unsafe {
        if gpu_info.is_null() {
            return 0;
        }
        let _guard = LockGuard::acquire();
        let out = slice::from_raw_parts_mut(gpu_info, NV_MAX_GPUS);
        reg_mut().enumerate_gpus(out)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_modeset_open_gpu(gpu_id: u32, _sp: *mut core::ffi::c_void) -> i32 {
    unsafe {
        let rc = nv_rs_rmapi_kernel_open_gpu(gpu_id);
        if rc != 0 {
            return rc;
        }
        let open_res = {
            let _guard = LockGuard::acquire();
            reg_mut().open_gpu(gpu_id)
        };
        match open_res {
            Ok(_) => 0,
            Err(errno) => {
                nv_rs_rmapi_kernel_close_gpu(gpu_id);
                errno
            }
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_modeset_close_gpu(gpu_id: u32, _sp: *mut core::ffi::c_void) {
    unsafe {
        let was_open = {
            let _guard = LockGuard::acquire();
            reg_mut().close_gpu(gpu_id).is_ok()
        };
        if was_open {
            nv_rs_rmapi_kernel_close_gpu(gpu_id);
        }
    }
}

/// Handles `NV0073` (`DispCommon`) RM control commands directly when invoked via
/// `nv_rs_modeset_op` (`RM_CONTROL` = `0x36`), returning `Some(status)` if handled.
#[inline(never)]
unsafe fn try_handle_disp_ctrl(cmd: u32, params_ptr: *mut u8, params_size: u32) -> Option<u32> {
    unsafe {
        if (cmd >> 16) != 0x0073 {
            return None;
        }
        if params_ptr.is_null() {
            return Some(nv_rs_core::gpu::display::display_channels::NV_ERR_INVALID_ARGUMENT);
        }
        let buf = slice::from_raw_parts_mut(params_ptr, params_size as usize);
        disp_mut().handle_nv0073_ctrl(cmd, buf, irqs_mut())
    }
}

/// Handles Display RM class allocation (`DispCommon`, `DispSfUser`, Core/Window/WindowImm/
/// Cursor/Overlay channels) via `nv_rs_modeset_op` (`RM_ALLOC` = `0x15`).
#[inline(never)]
unsafe fn try_handle_disp_alloc(nvos21: *mut u8) -> Option<u32> {
    unsafe {
        // NVOS21_PARAMETERS at ops_cmd + 8:
        // +0x00 hRoot, +0x04 hObjectParent, +0x08 hObjectNew, +0x0c hClass,
        // +0x10 pAllocParms (u64), +0x18 status (u32)
        let h_object_new = *(nvos21.add(0x08) as *const u32);
        let h_class = *(nvos21.add(0x0c) as *const u32);
        if !DisplayProfile::is_display_rm_class(h_class) {
            return None;
        }
        let alloc_parms = *(nvos21.add(0x10) as *const u64) as *const u32;
        let instance = if alloc_parms.is_null() {
            0
        } else {
            ptr::read_unaligned(alloc_parms)
        };
        let status = match disp_mut().alloc_object(h_object_new, h_class, instance, 0) {
            Ok(_) => NV_OK,
            Err(e) => e,
        };
        Some(status)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_modeset_op(
    _sp: *mut core::ffi::c_void,
    ops_cmd: *mut core::ffi::c_void,
) {
    unsafe {
        if ops_cmd.is_null() {
            return;
        }
        let _guard = LockGuard::acquire();
        let op_raw = *(ops_cmd as *const u32);
        match RmKernelOp::from_u32(op_raw) {
            Some(RmKernelOp::Control) => {
                // NVOS54_PARAMETERS at ops_cmd + 8:
                // +0x00 hClient, +0x04 hObject, +0x08 cmd, +0x0c flags,
                // +0x10 params (u64), +0x18 paramsSize (u32), +0x1c status (u32)
                let nvos54 = (ops_cmd as *mut u8).add(8);
                let cmd = *(nvos54.add(0x08) as *const u32);
                let params_ptr = *(nvos54.add(0x10) as *const u64) as *mut u8;
                let params_size = *(nvos54.add(0x18) as *const u32);
                if let Some(status) = try_handle_disp_ctrl(cmd, params_ptr, params_size) {
                    *(nvos54.add(0x1c) as *mut u32) = status;
                    return;
                }
            }
            Some(RmKernelOp::Alloc) => {
                let nvos21 = (ops_cmd as *mut u8).add(8);
                if let Some(status) = try_handle_disp_alloc(nvos21) {
                    *(nvos21.add(0x18) as *mut u32) = status;
                    return;
                }
            }
            Some(RmKernelOp::Free) => {
                // NVOS00_PARAMETERS at ops_cmd + 8:
                // +0x00 hRoot, +0x04 hObjectParent, +0x08 hObjectOld, +0x0c status
                let nvos00 = (ops_cmd as *mut u8).add(8);
                let h_object_old = *(nvos00.add(0x08) as *const u32);
                if disp_mut().free_object(h_object_old) {
                    *(nvos00.add(0x0c) as *mut u32) = NV_OK;
                    return;
                }
            }
            _ => {}
        }
        crate::rmapi_node::execute_kernel_rmapi_op(ops_cmd);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_modeset_set_callbacks(cb: *const NvModesetCallbacks) -> i32 {
    unsafe {
        let _guard = LockGuard::acquire();
        let val = if cb.is_null() { None } else { Some(*cb) };
        reg_mut().set_callbacks(val)
    }
}

unsafe fn publish_modeset_version_cstr(ver: &[u8]) -> usize {
    unsafe {
        let len = ver.len().min(63);
        let dst = ptr::addr_of_mut!(MODESET_VERSION_CSTR).cast::<u8>();
        let mut i = 0usize;
        while i < len {
            ptr::write_volatile(dst.add(i), ver[i]);
            i += 1;
        }
        ptr::write_volatile(dst.add(len), 0);
        dst as usize
    }
}

/// Fills `nvidia_modeset_rm_ops_t` after validating `version_string` against the exact
/// in-kernel callback ABI implemented by this table (`NV_MODESET_VERSION_STRING`).
///
/// Permissive userspace RMAPI negotiation (`strict_version_check=0`) intentionally does NOT
/// relax this kernel-to-kernel callback handshake: newer `nvidia-modeset.ko` releases (e.g.
/// 610+/620+) declare incompatible `open_gpu`/`close_gpu` signatures (`reset_aware` arg) that
/// this 580-ABI table does not implement.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_modeset_get_rm_ops(rm_ops: *mut NvModesetRmOps) -> u32 {
    unsafe {
        if rm_ops.is_null() {
            return NvStatus(0x1f).0; // NV_ERR_INVALID_ARGUMENT
        }
        let ver_ptr = (*rm_ops).version_string as *const u8;
        if ver_ptr.is_null() {
            return NvStatus(0x1f).0;
        }
        let mut caller = [0u8; 64];
        let mut caller_len = 0usize;
        let mut found_nul = false;
        while caller_len < caller.len() {
            let b = *ver_ptr.add(caller_len);
            caller[caller_len] = b;
            if b == 0 {
                found_nul = true;
                break;
            }
            caller_len += 1;
        }
        let _guard = LockGuard::acquire();
        let expected = NV_MODESET_VERSION_STRING.as_bytes();
        let mut matched = found_nul && caller_len == expected.len();
        if matched {
            let mut i = 0usize;
            while i < caller_len {
                if core::hint::black_box(caller[i]) != expected[i] {
                    matched = false;
                    break;
                }
                i += 1;
            }
        }
        (*rm_ops).version_string = publish_modeset_version_cstr(expected);
        if !matched {
            return NvStatus(0xffff).0; // NV_ERR_GENERIC (matches nv-modeset-interface.c)
        }
        (*rm_ops).system_info = NvModesetSystemInfo {
            allow_write_combining: 1,
        };
        (*rm_ops).alloc_stack = nv_rs_modeset_alloc_stack as *const () as usize;
        (*rm_ops).free_stack = nv_rs_modeset_free_stack as *const () as usize;
        (*rm_ops).enumerate_gpus = nv_rs_modeset_enumerate_gpus as *const () as usize;
        (*rm_ops).open_gpu = nv_rs_modeset_open_gpu as *const () as usize;
        (*rm_ops).close_gpu = nv_rs_modeset_close_gpu as *const () as usize;
        (*rm_ops).op = nv_rs_modeset_op as *const () as usize;
        (*rm_ops).set_callbacks = nv_rs_modeset_set_callbacks as *const () as usize;
        0
    }
}

/// FFI entry point for `nvidia_rs_modeset.ko`: returns the exact 580.178.04
/// `paramsSize` for `cmd` (0 if out of range).
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_param_size_580(cmd: u32) -> u32 {
    nv_rs_core::nvkms::param_size_580(cmd)
}

/// FFI entry point for `nvidia_rs_modeset.ko`: validates `NVKMS_IOCTL_ALLOC_DEVICE`.
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_alloc_device(
    address: u64,
    size: u32,
    rm_device_id: u32,
    mig_device: u32,
) -> i32 {
    match nv_rs_core::nvkms::validate_alloc_device(address, size, rm_device_id, mig_device) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

/// FFI entry point for `nvidia_rs_modeset.ko`: validates `NVKMS_IOCTL_DECLARE_EVENT_INTEREST`.
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_event_interest(address: u64, size: u32, mask: u32) -> i32 {
    match nv_rs_core::nvkms::validate_event_interest(address, size, mask) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

/// FFI entry point for `nvidia_rs_modeset.ko`: validates `NVKMS_IOCTL_ALLOC_SWAP_GROUP`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_validate_alloc_swap_group(
    address: u64,
    size: u32,
    head_masks: *const u32,
) -> i32 {
    if head_masks.is_null() {
        return nv_rs_core::nvkms::EINVAL;
    }
    let mut masks = [0u32; 8];
    let mut i = 0;
    while i < 8 {
        masks[i] = unsafe { *head_masks.add(i) };
        i += 1;
    }
    match nv_rs_core::nvkms::validate_alloc_swap_group(address, size, &masks) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

/// Global NVKMS exclusive display ownership table; caller (`nvidia_rs_modeset.c`)
/// serializes all mutations under `nv_rs_modeset_owner_lock`.
static mut NVKMS_OWNERSHIP: nv_rs_core::nvkms::OwnershipTable =
    nv_rs_core::nvkms::OwnershipTable::new();

/// FFI entry point for `nvidia_rs_modeset.ko`: validates `NVKMS_IOCTL_FREE_DEVICE`.
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_free_device(
    address: u64,
    size: u32,
    device_handle: u32,
) -> i32 {
    match nv_rs_core::nvkms::validate_free_device(address, size, device_handle) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

/// FFI entry point for `nvidia_rs_modeset.ko`: validates `NVKMS_IOCTL_QUERY_DISP`.
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_query_disp(
    address: u64,
    size: u32,
    device_exists: u8,
    disp_handle: u32,
    num_disps: u32,
) -> i32 {
    match nv_rs_core::nvkms::validate_query_disp(
        address,
        size,
        device_exists != 0,
        disp_handle,
        num_disps,
    ) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

/// FFI entry point for `nvidia_rs_modeset.ko`: validates `NVKMS_IOCTL_QUERY_FRAMELOCK`.
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_query_framelock(
    address: u64,
    size: u32,
    framelock_handle: u32,
    num_framelocks: u32,
) -> i32 {
    match nv_rs_core::nvkms::validate_query_framelock(
        address,
        size,
        framelock_handle,
        num_framelocks,
    ) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

/// FFI entry point for `nvidia_rs_modeset.ko`: validates `NVKMS_IOCTL_GET_NEXT_EVENT`.
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_get_next_event(address: u64, size: u32) -> i32 {
    match nv_rs_core::nvkms::validate_get_next_event(address, size) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

/// FFI entry point for `nvidia_rs_modeset.ko`: validates `NVKMS_IOCTL_FREE_SWAP_GROUP`.
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_free_swap_group(
    address: u64,
    size: u32,
    device_handle: u32,
    swap_group_handle: u32,
) -> i32 {
    match nv_rs_core::nvkms::validate_free_swap_group(
        address,
        size,
        device_handle,
        swap_group_handle,
    ) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

/// FFI entry point for `nvidia_rs_modeset.ko`: grabs exclusive display ownership.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_ownership_grab(
    rm_device_id: u32,
    file_id: u64,
    device_handle: u32,
) -> i32 {
    let tbl = unsafe { &mut *core::ptr::addr_of_mut!(NVKMS_OWNERSHIP) };
    match tbl.grab(rm_device_id, file_id, device_handle) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

/// FFI entry point for `nvidia_rs_modeset.ko`: releases exclusive display ownership.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_ownership_release(
    rm_device_id: u32,
    file_id: u64,
    device_handle: u32,
) -> i32 {
    let tbl = unsafe { &mut *core::ptr::addr_of_mut!(NVKMS_OWNERSHIP) };
    match tbl.release(rm_device_id, file_id, device_handle) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

/// FFI entry point for `nvidia_rs_modeset.ko`: checks exclusive display ownership.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_ownership_is_owner(
    rm_device_id: u32,
    file_id: u64,
    device_handle: u32,
) -> u8 {
    let tbl = unsafe { &*core::ptr::addr_of!(NVKMS_OWNERSHIP) };
    u8::from(tbl.is_owner(rm_device_id, file_id, device_handle))
}

/// FFI entry point for `nvidia_rs_modeset.ko`: clears ownership for one device handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_ownership_release_device(file_id: u64, device_handle: u32) {
    let tbl = unsafe { &mut *core::ptr::addr_of_mut!(NVKMS_OWNERSHIP) };
    tbl.release_device(file_id, device_handle);
}

/// FFI entry point for `nvidia_rs_modeset.ko`: clears all ownership for a closed file.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_nvkms_ownership_release_file(file_id: u64) {
    let tbl = unsafe { &mut *core::ptr::addr_of_mut!(NVKMS_OWNERSHIP) };
    tbl.release_all_for_file(file_id);
}

/// FFI entry point for `nvidia_rs_modeset.ko`: validates `NVKMS_IOCTL_FRAMEBUFFER_CONSOLE_DISABLED`.
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_nvkms_validate_fbcon_disabled_userspace(
    address: u64,
    size: u32,
    device_exists: u8,
) -> i32 {
    match nv_rs_core::nvkms::validate_fbcon_disabled_userspace(address, size, device_exists != 0) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

/// FFI entry point for `nvidia_rs_drm.ko`: validates `DRM_IOCTL_NVIDIA_GEM_ALLOC_NVKMS_MEMORY`
/// via the unit-tested `nv_rs_core::drm::validate_gem_alloc_nvkms_with_page_size` implementation.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_drm_validate_gem_alloc_nvkms(
    modeset_enabled: u8,
    pad0: u16,
    pad1: u32,
    memory_size: u64,
    page_size: u64,
    out_aligned_size: *mut u64,
) -> i32 {
    match nv_rs_core::drm::validate_gem_alloc_nvkms_with_page_size(
        modeset_enabled != 0,
        pad0,
        pad1,
        memory_size,
        page_size,
    ) {
        Ok(aligned) => {
            if !out_aligned_size.is_null() {
                unsafe { *out_aligned_size = aligned };
            }
            0
        }
        Err(err) => err,
    }
}

/// FFI entry point for `nvidia_rs_drm.ko`: validates `DRM_IOCTL_NVIDIA_GEM_IMPORT_USERSPACE_MEMORY`
/// via the unit-tested `nv_rs_core::drm::validate_gem_import_userspace_with_page_size`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_drm_validate_gem_import_userspace(
    address: u64,
    size: u64,
    page_size: u64,
    out_pages_count: *mut u64,
) -> i32 {
    match nv_rs_core::drm::validate_gem_import_userspace_with_page_size(address, size, page_size) {
        Ok(pages_count) => {
            if !out_pages_count.is_null() {
                unsafe { *out_pages_count = pages_count };
            }
            0
        }
        Err(err) => err,
    }
}
