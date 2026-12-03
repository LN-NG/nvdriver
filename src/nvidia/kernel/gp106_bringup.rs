//! GP106 ACR first-open transaction independent of the GV100/GR object graph.
use crate::{
    firmware_pack::{LoadedPack, Storage},
    gp106_acr_resources::{CpuImage, Prepared, WprMetadata},
    gp106_bar2, gp106_flush,
    gp106_sec2_exec::{self, Admission},
    gpu::{GpuLease, LockedGpuRegisters},
};
use nv_rs_core::{
    gpu::{
        firmware_unpack::Workspace, gp106_acr, gp106_wpr, registers::RegisterIo, timeout::GpuId,
    },
    mmu::gp106_bootstrap::Heap,
};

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

/// Keeps the GP106 runtime worker parked after its acceptance run, the way the
/// legacy pre-GSP path does for Maxwell/Pascal. `nv_rs_runtime_park_wait` drops
/// the caller's RM API lock while parked and takes it back when stop is
/// requested, so the caller must hold that lock across this call; the worker
/// kthread turns a successful open that never parked into `-EIO`, which is why
/// the park belongs to the success path and not to the cleanup path.
///
/// A failed boot returns its own errno without parking, and an already
/// certified re-entry reaches the park the same way: `boot` reports success
/// without touching the hardware.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) fn park_after_boot<W, G, H, T>(
    boot: Result<(), i32>,
    mut event: W,
    mut gr_reset: G,
    mut hshub: H,
    mut tick: T,
) -> Result<(), i32>
where
    W: FnMut() -> i32,
    G: FnMut(i32),
    H: FnMut(i32),
    T: FnMut(),
{
    boot?;
    loop {
        match event() {
            // Stop request served: the RM API lock is held again.
            0 => return Ok(()),
            // GR reset and display-hub updates have no GP106 owner in this
            // memory-only path, so they are completed unsupported, as the
            // legacy pre-GSP loop completes them.
            1 => gr_reset(-95),
            3 => hshub(-95),
            // No request this second.
            2 => tick(),
            _ => return Ok(()),
        }
    }
}

#[cfg(not(any(test, nv_rs_edu_guest)))]
pub(crate) fn boot_with_wait<S: nv_rs_core::gpu::thread_timeout::Services>(
    lease: &GpuLease,
    inputs: crate::gp106_wait::Inputs,
    registry: &crate::thread_state::Registry,
    current: &mut crate::thread_state::Entry<'_>,
    services: &mut S,
) -> Result<(), i32> {
    let (gpu, default_us) = inputs.timing().map_err(gp106_sec2_exec::status_errno)?;
    boot(lease, gpu, default_us, |acr, heap, registers| {
        let pci = registers.pci_token();
        let mut hooks = nv_rs_core::gpu::gp106_early::EarlyHooks::default();
        let mut wait = unsafe {
            crate::gp106_wait::Wait::new(registers, inputs, registry, current, services, &mut hooks)
        }
        .map_err(gp106_sec2_exec::status_errno)?;
        gp106_sec2_exec::execute_timed(
            acr,
            heap,
            &mut wait,
            pci,
            default_us,
            Admission::physical_pf(),
        )
    })
}

/// The owner holds the node lock and the same GPU's operation lock through
/// submission and cleanup. Results from a submitted run are terminal for this
/// owner, even if a later first-open has to finish cleanup.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn boot(
    lease: &GpuLease,
    gpu: GpuId,
    default_us: u32,
    run: impl FnOnce(&mut Prepared, &mut Heap, &mut LockedGpuRegisters) -> Result<(), i32>,
) -> Result<(), i32> {
    let mut retired_pin = None;
    let outcome = unsafe {
        crate::gp106_owner::with_acr_heap(lease.pci_token(), |acr, heap| {
            let mut registers = lease.lock_register_io()?;
            execute(
                acr,
                heap,
                lease,
                &mut registers,
                gpu,
                default_us,
                &mut retired_pin,
                run,
            )
        })?
    };
    // The DMA owner's final GPU reference can enter the cleanup path.
    drop(retired_pin);
    outcome
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn execute(
    acr: &mut Prepared,
    heap: &mut Heap,
    lease: &GpuLease,
    registers: &mut LockedGpuRegisters,
    gpu: GpuId,
    default_us: u32,
    retired_pin: &mut Option<GpuLease>,
    run: impl FnOnce(&mut Prepared, &mut Heap, &mut LockedGpuRegisters) -> Result<(), i32>,
) -> Result<(), i32> {
    if !acr.cpu.wpr_meta().runtime_cleanup {
        if acr.acr_certified() {
            return Ok(());
        }
        if acr.run_state().is_some_and(|run| run.state.submitted) {
            let errno = acr.cpu.wpr_meta().runtime_error;
            return Err(if errno == 0 { -16 } else { errno });
        }
        acr.upload(registers)?;
        let outcome =
            bind(acr, heap, lease, registers, default_us).and_then(|()| run(acr, heap, registers));
        let metadata = acr.metadata_mut();
        metadata.runtime_error = outcome.err().unwrap_or(0);
        metadata.runtime_cleanup = true;
        // SEC2 has recorded the hardware acceptance. Publish it after
        // first-open has retired its temporary aperture and DMA resources.
        metadata.acr_certified = false;
    }

    let errno = acr.cpu.wpr_meta().runtime_error;
    let cleanup = retire(acr, heap, registers, gpu, default_us, retired_pin);
    if cleanup.is_ok() {
        let metadata = acr.metadata_mut();
        metadata.runtime_cleanup = false;
        metadata.acr_certified = errno == 0;
    }
    if errno != 0 {
        Err(errno)
    } else {
        cleanup
    }
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn bind(
    acr: &mut Prepared,
    heap: &mut Heap,
    lease: &GpuLease,
    registers: &mut LockedGpuRegisters,
    default_us: u32,
) -> Result<(), i32> {
    let pci = lease.pci_token();
    unsafe { acr.prepare_flush(lease, registers) }.map_err(gp106_flush::Error::errno)?;
    acr.program_flush(registers)
        .map_err(gp106_flush::Error::errno)?;
    let inputs = gp106_bar2::inputs(registers, heap.bytes())?;
    acr.prepare_bar2(heap, inputs)?;
    let reservation = acr.bar2_mut().ok_or(-16)?;
    gp106_bar2::activate(reservation, registers, pci, default_us)
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn retire(
    acr: &mut Prepared,
    heap: &mut Heap,
    registers: &mut LockedGpuRegisters,
    gpu: GpuId,
    default_us: u32,
    retired_pin: &mut Option<GpuLease>,
) -> Result<(), i32> {
    gp106_sec2_exec::stop_sec2(
        acr,
        registers,
        gpu,
        default_us,
        Admission::physical_pf().interrupt_managed,
    )?;
    // Keep both resource owners if DMA may still be using either of them.
    acr.wait_flush_idle(registers, default_us)
        .map_err(gp106_flush::Error::errno)?;
    let pci = registers.pci_token();
    if let Some(reservation) = acr.bar2_mut() {
        gp106_bar2::teardown(reservation, registers, pci, default_us)?;
        acr.retire_bar2(heap)?;
    }
    *retired_pin =
        unsafe { acr.close_flush(registers, false) }.map_err(gp106_flush::Error::errno)?;
    Ok(())
}
