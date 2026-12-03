//! GP106 ACR prerequisites independent of the GV100/GR first-open object graph.
use crate::{
    firmware_pack::{LoadedPack, Storage},
    gp106_acr_resources::{CpuImage, WprMetadata},
    gpu::GpuLease,
};
use nv_rs_core::gpu::{firmware_unpack::Workspace, gp106_acr, gp106_wpr, registers::RegisterIo};

const NOTE_PREPARED: u32 = 0x4c47_000b;

/// Prepare HS/loader/WPR and SEC2 page images and reserve their VRAM backings
/// from the existing bootstrap owner. This stage starts no hardware consumer.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn prepare(lease: &GpuLease) -> Result<(), i32> {
    let pci = lease.pci_token();
    if unsafe { crate::gp106_owner::acr_prepared(pci) } {
        return Ok(());
    }
    // GP106's selected original callback has no MMIO or wait. This is not a
    // generic PMU-stop implementation and does not grant a halted-state token.
    let status = gp106_acr::pmu_pre_acr();
    if status != nv_rs_abi::NvStatus::OK {
        return Err(-5);
    }
    // Firmware requests and CPU allocations precede the register lock.
    let loaded = unsafe { LoadedPack::request_gp106_acr(pci) }.map_err(|error| match error {
        crate::firmware_pack::Error::Request(errno) => errno,
        crate::firmware_pack::Error::Format(_) => -22,
    })?;
    let pack = loaded.pack().map_err(|_| -22)?;
    if !gp106_acr::records_present(&pack) {
        return Err(-22);
    }
    let image_size = gp106_acr::scratch_bytes(&pack).map_err(|_| -22)?;
    let loader_size = gp106_acr::loader_scratch_bytes(&pack).map_err(|_| -22)?;
    let workspace = Storage::zeroed(core::mem::size_of::<Workspace>())
        .filter(|value| value.aligned_for::<Workspace>())
        .ok_or(-12)?;
    let wpr_scratch_size = gp106_wpr::scratch_bytes(&pack).map_err(|_| -22)?;
    let wpr_scratch = Storage::zeroed(wpr_scratch_size).ok_or(-12)?;
    let image = Storage::zeroed(image_size).ok_or(-12)?;
    let loader = Storage::zeroed(loader_size).ok_or(-12)?;
    let sec2 = Storage::zeroed(nv_rs_core::mmu::gp106_sec2::STORAGE_BYTES).ok_or(-12)?;
    let workspace = unsafe { &mut *workspace.pointer.cast::<Workspace>().as_ptr() };
    let wpr_scratch = unsafe {
        core::slice::from_raw_parts_mut(wpr_scratch.pointer.as_ptr().cast(), wpr_scratch_size)
    };
    let wpr_request = gp106_wpr::request(&pack, workspace, wpr_scratch).map_err(|_| -22)?;
    let wpr = Storage::zeroed(wpr_request.allocation_bytes as usize).ok_or(-12)?;
    let wpr_metadata = Storage::zeroed(core::mem::size_of::<WprMetadata>())
        .filter(|value| value.aligned_for::<WprMetadata>())
        .ok_or(-12)?;
    let loader_scratch =
        unsafe { core::slice::from_raw_parts_mut(loader.pointer.as_ptr().cast(), loader_size) };
    // Only data bounds are checked here. Actual Falcon IMEM capacity is a
    // launch-stage input; this stage performs no IMEM transfer.
    let decoded_loader = gp106_acr::prepare_loader(&pack, workspace, loader_scratch, u32::MAX)
        .map_err(|_| -22)?
        .map_err(|_| -5)?;
    let loader_entry = decoded_loader.entry;
    let loader_bytes = decoded_loader.code.len() as u32;
    let image_scratch =
        unsafe { core::slice::from_raw_parts_mut(image.pointer.as_ptr().cast(), image_size) };
    let mut registers = unsafe { lease.lock_register_io() }?;
    let decoded_image = gp106_acr::prepare(&mut registers, &pack, workspace, image_scratch)
        .map_err(|_| -5)?
        .map_err(|_| -5)?;
    let layout = decoded_image.layout;
    let image_bytes = decoded_image.bytes.len() as u32;
    let wpr_inputs = gp106_wpr::Inputs {
        region_base: 0, // Filled only after the owning heap reserves the primary.
        debug_word: registers.read32(0x10ac08).map_err(|_| -5)?,
        pmu_hwcfg: registers.read32(0x10a108).map_err(|_| -5)?,
        sec2_hwcfg: registers.read32(0x87108).map_err(|_| -5)?,
    };
    drop(registers);
    // WprMetadata's integer records and absent MaybeUninit flush slot admit
    // zero initialization. Populate the CPU fields before publication.
    let metadata = unsafe { &mut *wpr_metadata.pointer.cast::<WprMetadata>().as_ptr() };
    metadata.request = wpr_request;
    metadata.inputs = wpr_inputs;
    metadata.upload_window = nv_rs_core::mmu::pramin::Window::new();
    let cpu = CpuImage {
        image,
        loader,
        wpr,
        wpr_metadata,
        sec2,
        layout,
        image_bytes,
        loader_entry,
        loader_bytes,
    };
    // Validate the retained loader provider before publishing this owner.
    // The live IMEM capacity is read by the loader after reset and binding.
    let _ = cpu.sec2_loader(loader_bytes / 4)?;
    unsafe {
        crate::gp106_owner::prepare_acr(pci, cpu, &pack, workspace, wpr_scratch)?;
    }
    unsafe extern "C" {
        fn nv_rs_bringup_note(pci: *mut core::ffi::c_void, code: u32, value: u32);
    }
    unsafe {
        nv_rs_bringup_note(pci, NOTE_PREPARED, image_bytes);
    }
    Ok(())
}

/// GP106 level 2: transfer the owned images while SEC2 remains unbound.
/// Acquires `nv_rs_rmapi_node_lock` before `lease.lock_register_io()` to keep
/// the module's lock hierarchy acyclic.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn upload(lease: &GpuLease) -> Result<(), i32> {
    unsafe { crate::gp106_owner::upload_acr(lease) }
}
