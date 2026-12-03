//! GP106 BAR2 lifecycle: PCI mapping, the three bring-up steps, teardown and
//! the page-table access the SEC2 removal needs.
//!
//! The order is the original's: `nv_rs_pci_bar2_map` publishes the aperture,
//! `_nv039592rm`'s kernel half then runs `set_default_window` ->
//! `setup_gpu_va_space` -> `commit` (`_nv039325rm`), which binds the instance
//! block and maps the page levels and the pattern-test pages. `commit` on this
//! chip stops after the page levels because `KernelBus+1c0` binds 039578
//! (`return 0`) instead of the GV100 flush-pointer setup; the module never
//! asserts otherwise, and it never runs the pattern test, whose level-2 cache
//! service `_nv041683rm` is not implemented (see `adapter_start`'s `Bar2Io`,
//! which keeps `l2_invalidate_evict` returning NOT_SUPPORTED).
//!
//! The plan and its two framebuffer allocations live in `WprMetadata` on the
//! CPU side, never in the slot's by-value publication, and the whole lifecycle
//! runs under `nv_rs_rmapi_node_lock -> lease.lock_register_io()` in that order.
use core::ffi::c_void;

use nv_rs_abi::NvStatus;
use nv_rs_core::{
    gpu::registers::RegisterIo,
    mmu::{
        bar2_setup::{self, Plan},
        gp106,
        gp106_bar2_tables::{Bar2Tables, Inputs, Reservation, State},
        gp106_sec2::Mapping,
        placement,
    },
};

#[cfg(not(nv_rs_edu_guest))]
use crate::gpu::GpuLease;

/// BAR2 aperture access for other owners of the same bound space.
/// # Safety
/// The aperture must be mapped by this owner and the caller must hold the
/// register lease that serializes it.
pub(crate) unsafe fn bar2_read32(pci: *mut c_void, offset: u64, value: &mut u32) -> i32 {
    unsafe { nv_rs_pci_bar2_read32(pci, offset, value) }
}

/// # Safety
/// Same contract as `bar2_read32`.
pub(crate) unsafe fn bar2_write32(pci: *mut c_void, offset: u64, value: u32) -> i32 {
    unsafe { nv_rs_pci_bar2_write32(pci, offset, value) }
}

/// First BAR2 offset the SEC2 page-table mappings use. The traced bring-up
/// leaves the two instance-block mappings at 0 and 0x1000 and the page levels
/// at the top of the aperture; everything above 0x2000 is free for this owner,
/// which is the same base `acr_load_bar2` uses for its own mappings.
const MAPPING_BASE: u32 = 0x2000;

unsafe extern "C" {
    fn nv_rs_pci_bar2_map(pci: *mut c_void, bytes: u64) -> i32;
    fn nv_rs_pci_bar2_unmap(pci: *mut c_void);
    fn nv_rs_pci_bar2_read32(pci: *mut c_void, offset: u64, value: *mut u32) -> i32;
    fn nv_rs_pci_bar2_write32(pci: *mut c_void, offset: u64, value: u32) -> i32;
}

/// What this module needs from the caller's locked register view: the register
/// access itself plus the PCI token the BAR2 aperture is mapped through. The
/// owner of the view implements it (`gpu::LockedGpuRegisters` in the driver,
/// the fixture's guard in the runtime test).
pub(crate) trait LockedDevice: RegisterIo {
    fn pci_token(&self) -> *mut c_void;
}

/// _nv039315rm / _nv039317rm aperture inputs and the _nv039600rm
/// default window for an attached, normal GP106 physical function.
pub(crate) fn inputs<R: RegisterIo>(registers: &mut R, framebuffer: u64) -> Result<Inputs, i32> {
    let hidden = gp106::hidden_aperture_bytes(
        |offset| registers.read32(offset),
        gp106::HiddenConfig::PHYSICAL,
    )
    .map_err(|_| -5)?;
    let ranges = placement::hidden_range(
        placement::Bar2Ranges {
            visible_limit: placement::DEFAULT_VISIBLE_LIMIT,
            hidden_base: 0,
            hidden_limit: 0,
        },
        || Ok(hidden),
    )
    .map_err(|_| -22)?;
    Ok(Inputs {
        visible_limit: ranges.visible_limit,
        hidden_base: ranges.hidden_base,
        hidden_limit: ranges.hidden_limit,
        rm_aperture_limit: placement::DEFAULT_RM_APERTURE_LIMIT,
        default_window: (framebuffer.div_ceil(0x10_0000) << 20)
            .checked_sub(0x10_0000)
            .ok_or(-22)?,
    })
}

/// Device access of the three bring-up steps: BAR0 registers through the
/// caller's locked view, BAR2 through the aperture `activate` mapped.
pub(crate) struct Bar2Io<'a, R: RegisterIo> {
    registers: &'a mut R,
    pci: *mut c_void,
    default_us: u32,
    deadline_ns: u64,
}
impl<'a, R: RegisterIo> Bar2Io<'a, R> {
    pub(crate) fn new(registers: &'a mut R, pci: *mut c_void, default_us: u32) -> Self {
        Self {
            registers,
            pci,
            default_us,
            deadline_ns: 0,
        }
    }
}
impl<R: RegisterIo> bar2_setup::Io for Bar2Io<'_, R> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        RegisterIo::read32(self.registers, offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        RegisterIo::write32(self.registers, offset, value)
    }
    fn bar2_read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        let mut value = 0;
        match unsafe { nv_rs_pci_bar2_read32(self.pci, u64::from(offset), &mut value) } {
            0 => Ok(value),
            _ => Err(NvStatus(0xffff)),
        }
    }
    fn bar2_write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        match unsafe { nv_rs_pci_bar2_write32(self.pci, u64::from(offset), value) } {
            0 => Ok(()),
            _ => Err(NvStatus(0xffff)),
        }
    }
    /// The aperture is mapped uncached, so stores are not buffered.
    fn write_combine_flush(&mut self) {}
    fn timeout_start(&mut self, _wait: bar2_setup::Wait) {
        self.deadline_ns = crate::clock::LinuxClock
            .monotonic_ns()
            .saturating_add(u64::from(self.default_us) * 1000);
    }
    fn timeout_check(&mut self, _wait: bar2_setup::Wait) -> NvStatus {
        if crate::clock::LinuxClock.monotonic_ns() < self.deadline_ns {
            NvStatus::OK
        } else {
            bar2_setup::TIMEOUT
        }
    }
    /// `_nv041683rm` is not implemented. The bring-up above never calls it;
    /// reporting success here would be a fake.
    fn l2_invalidate_evict(&mut self, _flags: u32) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
}

fn code(error: bar2_setup::Error) -> i32 {
    match error {
        bar2_setup::Error::Unsupported | bar2_setup::Error::Layout => -22,
        bar2_setup::Error::Address => -34,
        bar2_setup::Error::Register(_) => -5,
        bar2_setup::Error::Window(_) => -5,
        bar2_setup::Error::Timeout(_) | bar2_setup::Error::Wait(_, _) => -110,
        bar2_setup::Error::Verify(_) | bar2_setup::Error::Cache(_) => -5,
    }
}

/// Publish the aperture and run the three steps that do not need the pattern
/// test. A failure after mapping retains the aperture and backing in
/// `Failed` for explicit teardown.
#[inline(never)]
pub(crate) fn activate<R: RegisterIo>(
    reservation: &mut Reservation,
    registers: &mut R,
    pci: *mut c_void,
    default_us: u32,
) -> Result<(), i32> {
    match reservation.state() {
        State::Bound => return Ok(()),
        State::Failed => return Err(-5),
        State::Unmapped | State::Mapped => {}
    }
    if !reservation.state().retained() {
        let errno = unsafe { nv_rs_pci_bar2_map(pci, reservation.plan().bar2_mapping_bytes()) };
        if errno != 0 {
            return Err(errno);
        }
        reservation.set_state(State::Mapped);
    }
    let mut io = Bar2Io::new(registers, pci, default_us);
    let (plan, window) = reservation.parts();
    let outcome = bar2_setup::set_default_window(&mut io, window, plan)
        .and_then(|()| bar2_setup::setup_gpu_va_space(&mut io, window, plan))
        .and_then(|()| bar2_setup::commit(&mut io, window, plan));
    match outcome {
        Ok(()) => {
            reservation.set_state(State::Bound);
            Ok(())
        }
        Err(error) => {
            reservation.set_state(State::Failed);
            Err(code(error))
        }
    }
}

/// Unbind the space, drop the PCI mapping and leave the reservation without
/// tokens. Runs `bar2_setup::teardown` whenever the aperture is retained
/// (including a failed activation that may have written `0x1700` or
/// `0x1714`). A failed teardown retains the aperture for a retry.
#[inline(never)]
pub(crate) fn teardown<R: RegisterIo>(
    reservation: &mut Reservation,
    registers: &mut R,
    pci: *mut c_void,
    default_us: u32,
) -> Result<(), i32> {
    if reservation.state().retained() {
        let mut io = Bar2Io::new(registers, pci, default_us);
        let (plan, window) = reservation.parts();
        if let Err(error) = bar2_setup::teardown(&mut io, window, plan) {
            reservation.set_state(State::Failed);
            return Err(code(error));
        }
        unsafe { nv_rs_pci_bar2_unmap(pci) };
        reservation.set_state(State::Unmapped);
    }
    Ok(())
}

/// Clear `[offset, offset + bytes)` of one page of `mapping` through the bound
/// BAR2 space.
///
/// This is the `_nv044025rm`/`_nv043773rm` half of the SEC2 removal: the page
/// table is mapped, written as plain memory and released. The reservation must
/// be `Bound`; an unbound space refuses instead of using the PRAMIN window.
#[inline(never)]
pub(crate) fn clear<R: RegisterIo>(
    reservation: &mut Reservation,
    registers: &mut R,
    pci: *mut c_void,
    default_us: u32,
    mapping: &Mapping,
    page: usize,
    offset: u32,
    bytes: u32,
) -> Result<(), i32> {
    let state = reservation.state();
    if !state.bound() {
        return Err(-5);
    }
    let mut io = Bar2Io::new(registers, pci, default_us);
    let plan: &Plan = reservation.plan();
    let tables = Bar2Tables::new(&mut io, plan, *mapping, state.binding(), MAPPING_BASE);
    let mut tables = match tables {
        Ok(tables) => tables,
        Err(_) => return Err(-22),
    };
    let clear_result = tables.clear_range(page, offset, bytes);
    let unmap_result = tables.unmap(page);
    // An uncertain slot in a one-shot clear requires tearing down the whole
    // aperture before any caller can reuse its offset.
    if !tables.into_slots().is_empty() {
        reservation.set_state(State::Failed);
    }
    clear_result.and(unmap_result).map_err(errno)
}

/// The errno a refused page-table transfer reports. The NV status itself stays
/// with the core layer; this only has to be distinguishable at the ioctl edge.
const fn errno(status: NvStatus) -> i32 {
    match status.0 {
        0 => 0,
        0x65 => -110,
        0x1f => -22,
        0x40 => -16,
        _ => -5,
    }
}

/// Prepare the reservation for this GPU from the caller's address inputs.
/// Allocations come from the owner's single bootstrap heap; a partial failure
/// releases what this call took.
///
/// The GP106 slot pool is a production owner, so these three entries follow the
/// same `nv_rs_edu_guest` condition as `crate::gp106_owner`; the EDU guest build
/// compiles this module but has no pool to route them to.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) unsafe fn prepare(pci: *mut c_void, inputs: Inputs) -> Result<(), i32> {
    unsafe { crate::gp106_owner::prepare_bar2(pci, inputs) }
}

/// Activate the GPU's reservation under the node lock, taking the register
/// lease inside it.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) unsafe fn activate_owned(lease: &GpuLease, default_us: u32) -> Result<(), i32> {
    unsafe { crate::gp106_owner::activate_bar2(lease, default_us) }
}

/// Tear the GPU's reservation down and release its tokens.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) unsafe fn teardown_owned(lease: &GpuLease, default_us: u32) -> Result<(), i32> {
    unsafe { crate::gp106_owner::teardown_bar2(lease, default_us) }
}
