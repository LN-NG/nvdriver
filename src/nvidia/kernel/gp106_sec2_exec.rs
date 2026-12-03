//! GP106 SEC2 HS run, BAR2 removal and the 580.178.04 acceptance.
//!
//! This is the kernel adapter for `gp106_sec2_run::run`: MC prepare, the three
//! SEC2 reset phases with the FIFO-derived enable mask, space creation, image
//! publication through `gp106_sec2_tlb`, VID binding, loader transfer, CPU
//! start and the halt/completion path. The retirement half runs the walker's
//! nine removal steps and the root unpin on the bound BAR2 space (never the
//! PRAMIN window), then gives the SEC2 backings back to the owner's heap only
//! when the halt actually succeeded.
//!
//! After a successful run the two 580.178.04 acceptance steps run: the SEC2
//! mailboxes (`_nv016730rm` / `_nv016938rm`) and both WPR regions
//! (`_nv016974rm`). Only a full match sets `acr_certified`.
use core::ffi::c_void;

use nv_rs_abi::NvStatus;
use nv_rs_core::{
    gpu::{
        acr_wpr_region,
        gp106_acr_verify::{self, Mailbox, WprExpectation},
        gp106_sec2_boot as boot, gp106_sec2_control as control, gp106_sec2_run as run,
        gp106_sec2_tlb as tlb,
        registers::RegisterIo,
        timeout::GpuId,
    },
    mmu::{
        bar2_setup,
        gp106_bar2_tables::{Bar2Slots, Bar2Tables, Binding, FifoRootPolicy},
        gp106_sec2::Mapping,
        gp106_sec2_remove::Removal,
    },
};

use nv_rs_core::mmu::{
    gp106_bootstrap::{Allocation, Heap},
    gp106_sec2::PAGES,
};

use nv_rs_core::gpu::gp106_early::{Audit, EarlyHooks};

use crate::gp106_acr_resources::Prepared;

pub(crate) trait TimedIo: control::Io + tlb::Io {
    fn audit(&self) -> Audit;
}

#[cfg(not(test))]
impl<R: RegisterIo, S: nv_rs_core::gpu::thread_timeout::Services> TimedIo
    for crate::gp106_wait::Wait<'_, '_, R, S, EarlyHooks>
{
    fn audit(&self) -> Audit {
        self.early_audit()
    }
}

/// First BAR2 offset the SEC2 page-table mappings use (same base as the BAR2
/// owner's own mappings, above the two instance-block mappings).
const MAPPING_BASE: u32 = 0x2000;

/// `NV_ERR_INVALID_STATE`: the space or the run is not in an admitted state.
const INVALID_STATE: NvStatus = NvStatus(0x40);

/// What the owner admits about this run besides the metadata it already holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Admission {
    /// Falcon+3a6, `bInterruptsManagedByFalcon`, supplied by the owner.
    pub interrupt_managed: bool,
    /// Standalone SEC2 tests can supply their own flush backing.
    #[cfg(test)]
    pub flush_page_ready: bool,
    /// The result of `_nv031156rm(gpu, 0, 0)`, the precondition
    /// `_nv016974rm` runs before it reads either region.
    pub wpr_check: NvStatus,
}

impl Admission {
    /// The first-open guards admit an initialized, attached, physical GPU.
    /// GP106 GPU+2c8 binds _nv031157rm and SEC2 construction sets +3a6.
    pub(crate) fn physical_pf() -> Self {
        use nv_rs_core::gpu::acr_inputs::{gpu_check, GpuCheck};
        let check = GpuCheck {
            byte_915: true,
            ..GpuCheck::default()
        };
        Self {
            interrupt_managed: true,
            #[cfg(test)]
            flush_page_ready: false,
            wpr_check: gpu_check(check).map_or(INVALID_STATE, |(status, _)| status),
        }
    }

    fn flush_ready(self, acr: &Prepared) -> bool {
        #[cfg(test)]
        if self.flush_page_ready {
            return true;
        }
        acr.flush_programmed()
    }
}

/// Everything one run observed, kept for the owner and the tests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Diagnostics {
    pub ran: bool,
    pub run: Option<NvStatus>,
    pub reset: [Option<control::ResetStatus>; 3],
    pub binding: Option<control::BindStatus>,
    pub completion: Option<NvStatus>,
    /// The bus-flush status the original discards before invalidating.
    pub pre_flush: Option<NvStatus>,
    pub mailbox_status: Option<NvStatus>,
    pub mailbox: Option<Mailbox>,
    pub wpr_status: Option<NvStatus>,
    /// Journal records skipped because OBJJSNV is absent (never replaces 0x65).
    pub journal_absent: u32,
    /// First flush timeouts that asked for the recovery action.
    pub recovery_requested: u32,
    /// Subsequent flush timeouts that saw 0x15f8 bit 0 already set (idempotent).
    pub recovery_already_set: u32,
}

/// How far a failed SEC2 disable phase got, so a retry finishes it instead of
/// trusting the PMC enable bit it already cleared.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DisableProgress {
    /// No disable step has reached the hardware.
    Idle,
    /// The PMC engine bit was cleared (or may have been); the pulse, its scrub
    /// kick and the scrub confirmation are still owed.
    PulsePending,
    /// The pulse fell; the scrub kick and its confirmation are still owed.
    KickPending,
    /// The kick is in; only the scrub confirmation is owed.
    ScrubPending,
}

/// The retained state of one run, updated in the owner's CPU metadata.
#[derive(Debug)]
pub(crate) struct Run {
    pub state: run::State,
    pub removal: Removal,
    pub bar2_slots: Bar2Slots,
    pub fields: control::ResetFields,
    pub diagnostics: Diagnostics,
    disabled_for_cleanup: bool,
    /// How far the disable phase of `_nv028467rm` got. Kept separately from the
    /// PMC enable bit it clears, so a retry completes the pulse and the scrub
    /// instead of reading the cleared bit as "stopped". One byte on the owner's
    /// metadata, `Idle` is zero.
    pub(crate) disable_progress: DisableProgress,
}
impl Run {
    pub(crate) fn needs_stop(&self) -> bool {
        self.needs_disable() || self.disable_progress != DisableProgress::Idle || self.irq_pending()
    }

    fn needs_disable(&self) -> bool {
        let resources = self.state.resources;
        !self.disabled_for_cleanup && (resources.running || resources.mapped)
    }

    fn irq_pending(&self) -> bool {
        self.state.saved_irq.is_some() && !self.state.irq_restored
    }

    pub const fn new() -> Self {
        Self {
            state: run::State::new(),
            removal: Removal::new(),
            bar2_slots: Bar2Slots::empty(),
            disabled_for_cleanup: false,
            disable_progress: DisableProgress::Idle,
            fields: control::ResetFields {
                capable: false,
                flag_3ab: false,
                byte_5d4: 0,
                byte_5d5: 0,
                word_582: 0,
            },
            diagnostics: Diagnostics {
                ran: false,
                run: None,
                reset: [None; 3],
                binding: None,
                completion: None,
                pre_flush: None,
                mailbox_status: None,
                mailbox: None,
                wpr_status: None,
                journal_absent: 0,
                recovery_requested: 0,
                recovery_already_set: 0,
            },
        }
    }
}

/// The device view of one run: registers, the hook receiver, the BAR2 space and
/// the heap that owns the SEC2 page tokens.
///
/// It implements every trait the run needs, so the BAR2 removal borrows this
/// same view instead of a second register path.
pub(crate) struct Session<'a, R: TimedIo> {
    plan: &'a bar2_setup::Plan,
    pages: &'a mut [Option<Allocation>; PAGES],
    heap: &'a mut Heap,
    registers: &'a mut R,
    pci: *mut c_void,
    default_us: u32,
    bar2_deadline_ns: u64,
    mapping: Mapping,
    removal: Removal,
    bar2_slots: Bar2Slots,
    pre_flush: Option<NvStatus>,
    bar2: Binding,
}
impl<'a, R: TimedIo> Session<'a, R> {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        plan: &'a bar2_setup::Plan,
        pages: &'a mut [Option<Allocation>; PAGES],
        heap: &'a mut Heap,
        registers: &'a mut R,
        pci: *mut c_void,
        default_us: u32,
        mapping: Mapping,
        removal: Removal,
        bar2_slots: Bar2Slots,
        bar2: Binding,
    ) -> Self {
        Self {
            plan,
            pages,
            heap,
            registers,
            pci,
            default_us,
            bar2_deadline_ns: 0,
            mapping,
            removal,
            bar2_slots,
            pre_flush: None,
            bar2,
        }
    }
    pub(crate) fn take_removal(&self) -> Removal {
        self.removal
    }
    pub(crate) fn take_bar2_slots(&self) -> Bar2Slots {
        self.bar2_slots
    }
    pub(crate) fn pre_flush(&self) -> Option<NvStatus> {
        self.pre_flush
    }
    fn start_deadline(&self) -> u64 {
        crate::clock::LinuxClock
            .monotonic_ns()
            .saturating_add(u64::from(self.default_us) * 1000)
    }
}
impl<R: TimedIo> RegisterIo for Session<'_, R> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.registers.read32(offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.registers.write32(offset, value)
    }
}
impl<R: TimedIo> control::Io for Session<'_, R> {
    type Timer = <R as control::Io>::Timer;
    fn timeout_start(&mut self) -> Result<Self::Timer, NvStatus> {
        control::Io::timeout_start(self.registers)
    }
    fn timeout_check(&mut self, timer: &mut Self::Timer, line: u32) -> Result<NvStatus, NvStatus> {
        control::Io::timeout_check(self.registers, timer, line)
    }
    fn delay_us(&mut self, us: u32) -> Result<(), NvStatus> {
        self.registers.delay_us(us)
    }
}
impl<R: TimedIo> tlb::Io for Session<'_, R> {
    type Timer = <R as tlb::Io>::Timer;
    fn timeout_start(&mut self, flags: u32) -> Result<Self::Timer, NvStatus> {
        tlb::Io::timeout_start(self.registers, flags)
    }
    fn timeout_check(&mut self, timer: &mut Self::Timer, line: u32) -> Result<NvStatus, NvStatus> {
        tlb::Io::timeout_check(self.registers, timer, line)
    }
    fn reset_thread_timeout(&mut self) -> Result<NvStatus, NvStatus> {
        self.registers.reset_thread_timeout()
    }
    fn flush_timeout_diagnostic(&mut self) -> Result<(), NvStatus> {
        self.registers.flush_timeout_diagnostic()
    }
}
impl<R: TimedIo> bar2_setup::Io for Session<'_, R> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.registers.read32(offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.registers.write32(offset, value)
    }
    fn bar2_read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        let mut value = 0;
        match unsafe { crate::gp106_bar2::bar2_read32(self.pci, u64::from(offset), &mut value) } {
            0 => Ok(value),
            _ => Err(NvStatus(0xffff)),
        }
    }
    fn bar2_write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        match unsafe { crate::gp106_bar2::bar2_write32(self.pci, u64::from(offset), value) } {
            0 => Ok(()),
            _ => Err(NvStatus(0xffff)),
        }
    }
    fn write_combine_flush(&mut self) {}
    fn timeout_start(&mut self, _wait: bar2_setup::Wait) {
        self.bar2_deadline_ns = self.start_deadline();
    }
    fn timeout_check(&mut self, _wait: bar2_setup::Wait) -> NvStatus {
        if crate::clock::LinuxClock.monotonic_ns() >= self.bar2_deadline_ns {
            bar2_setup::TIMEOUT
        } else {
            NvStatus::OK
        }
    }
    fn l2_invalidate_evict(&mut self, _flags: u32) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
}

/// BAR2 removal and invalidate of the image mapping. Persists both walker step
/// progress and live BAR2 slot mappings across failure or the later `unpin`.
fn bar2_unmap<R: TimedIo>(
    session: &mut Session<'_, R>,
    plan: &bar2_setup::Plan,
    removal: &mut Removal,
    slots: &mut Bar2Slots,
    invalidate: bool,
) -> Result<(), NvStatus> {
    let mapping = session.mapping;
    {
        let binding = session.bar2;
        let mut tables =
            Bar2Tables::with_slots(session, plan, mapping, binding, MAPPING_BASE, *slots)
                .map_err(|_| INVALID_STATE)?;
        // Early bootstrap: no OBJFIFO exists, so the original's `obj2 == NULL`
        // branch applies and the root-change callback has nothing to notify.
        tables.set_fifo_root_policy(FifoRootPolicy::NoFifoConstructed);
        let outcome = removal.unmap(&mapping, &mut tables);
        *slots = tables.into_slots();
        outcome?;
    }
    if invalidate {
        tlb::invalidate(session, &mapping).map_err(|error| match error {
            tlb::Error::Service(status) => status,
            tlb::Error::Executed { status, .. } => status,
        })?;
    }
    Ok(())
}

impl<R: TimedIo> run::Services for Session<'_, R> {
    fn create_space(&mut self) -> Result<NvStatus, NvStatus> {
        // The owner checked that the prepared mapping and all six backings
        // exist before entering the run; nothing is allocated here.
        Ok(NvStatus::OK)
    }
    fn map_image(&mut self) -> Result<NvStatus, NvStatus> {
        let mapping = self.mapping;
        match tlb::publish(self, &mapping) {
            Ok(publication) => {
                self.pre_flush = Some(publication.pre_flush);
                Ok(NvStatus::OK)
            }
            Err(tlb::Error::Executed { status, .. }) => Ok(status),
            Err(tlb::Error::Service(status)) => Err(status),
        }
    }
}
impl<R: TimedIo> control::Retire for Session<'_, R> {
    fn unmap_image(&mut self) -> Result<(), NvStatus> {
        let plan = self.plan;
        let mut removal = self.removal;
        let mut slots = self.bar2_slots;
        let outcome = bar2_unmap(self, plan, &mut removal, &mut slots, true);
        self.removal = removal;
        self.bar2_slots = slots;
        outcome
    }
    fn unpin_space(&mut self) -> Result<(), NvStatus> {
        let plan = self.plan;
        let mut removal = self.removal;
        let mut slots = self.bar2_slots;
        let outcome = {
            let binding = self.bar2;
            let mut tables =
                Bar2Tables::with_slots(self, plan, self.mapping, binding, MAPPING_BASE, slots)
                    .map_err(|_| INVALID_STATE)?;
            tables.set_fifo_root_policy(FifoRootPolicy::NoFifoConstructed);
            let outcome = removal.unpin(&mut tables);
            slots = tables.into_slots();
            outcome
        };
        self.removal = removal;
        self.bar2_slots = slots;
        outcome
    }
    fn destroy_space(&mut self) -> Result<(), NvStatus> {
        // The five page levels go back to the same heap the owner reserved them
        // from; the instance block is retired by `release_instance`.
        self.release_pages(1..nv_rs_core::mmu::gp106_sec2::PAGES)
    }
    fn release_instance(&mut self) -> Result<(), NvStatus> {
        self.release_pages(0..1)
    }
}

impl<R: TimedIo> Session<'_, R> {
    /// Give the SEC2 backings of `range` back to the owner's heap. A failed
    /// release keeps the token, so the owner can retry instead of leaking it.
    fn release_pages(&mut self, range: core::ops::Range<usize>) -> Result<(), NvStatus> {
        let pages = self
            .pages
            .get_mut(range)
            .ok_or(NvStatus::INVALID_ARGUMENT)?;
        for slot in pages.iter_mut().rev() {
            let Some(allocation) = slot.take() else {
                continue;
            };
            if let Err((_, allocation)) = self.heap.release(allocation) {
                *slot = Some(allocation);
                return Err(INVALID_STATE);
            }
        }
        Ok(())
    }
}

/// `_nv031156rm`/`_nv047869rm` stand-in for the region reader: the register
/// access goes to the run's own view, the precondition is the admission.
struct RegionView<'a, R: RegisterIo> {
    registers: &'a mut R,
    check: NvStatus,
}
impl<R: RegisterIo> RegisterIo for RegionView<'_, R> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.registers.read32(offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.registers.write32(offset, value)
    }
}
impl<R: RegisterIo> acr_wpr_region::Services for RegionView<'_, R> {
    fn nv031156(&mut self) -> Result<NvStatus, NvStatus> {
        Ok(self.check)
    }
    fn log_region(&mut self, _module: u32, _location: u32, _region: u32) -> Result<(), NvStatus> {
        Ok(())
    }
}

pub(crate) const fn status_errno(status: NvStatus) -> i32 {
    match status.0 {
        0 => 0,
        0x65 => -110,
        0x1f => -22,
        0x40 => -16,
        _ => -5,
    }
}

/// Run the HS image, retire it through the bound BAR2 space and certify the
/// 580.178.04 acceptance.
///
/// Every precondition is checked before the first device access. Any failure
/// records diagnostics, leaves `acr_certified` false, retains whatever
/// resources the corresponding original stage kept, and returns a nonzero
/// errno (`-110` on `0x65` timeout, `-5` on execution/transport/acceptance
/// failure) rather than reporting `Ok(())`.
#[inline(never)]
pub(crate) fn execute<R: RegisterIo>(
    acr: &mut Prepared,
    heap: &mut Heap,
    registers: &mut R,
    pci: *mut c_void,
    gpu: GpuId,
    default_us: u32,
    admission: Admission,
) -> Result<(), i32> {
    let mut hooks = EarlyHooks::default();
    // The run path starts the engine; only `stop_sec2` clears it, so no PMC
    // engine bit and no disable progress belong to this view.
    let mut progress = DisableProgress::Idle;
    let mut timed = StopIo {
        registers,
        hooks: &mut hooks,
        gpu,
        default_us,
        engine_mask: 0,
        progress: &mut progress,
    };
    execute_timed(acr, heap, &mut timed, pci, default_us, admission)
}

#[inline(never)]
pub(crate) fn execute_timed<R: TimedIo>(
    acr: &mut Prepared,
    heap: &mut Heap,
    registers: &mut R,
    pci: *mut c_void,
    default_us: u32,
    admission: Admission,
) -> Result<(), i32> {
    if !admission.flush_ready(acr)
        || acr.bar2_state() != Some(nv_rs_core::mmu::gp106_bar2_tables::State::Bound)
    {
        return Err(-16);
    }
    let resume = match acr.run_state() {
        Some(run) if run.state.submitted => {
            if !run.state.resources.running
                && !(run.state.completion.is_some() && run.irq_pending())
            {
                return Err(-16);
            }
            true
        }
        _ => false,
    };
    // Preconditions: no MMIO before all of them hold.
    let (engine_mask, mapping, expect) = {
        let metadata = acr.cpu.wpr_meta();
        if !metadata.uploaded {
            return Err(-16);
        }
        if !resume && !metadata.sec2_pages.iter().all(Option::is_some) {
            return Err(-16);
        }
        let engine = metadata.sec2_engine.ok_or(-22)?;
        let mapping = metadata.sec2_mapping.ok_or(-22)?;
        let primary = metadata.primary.as_ref().ok_or(-22)?;
        let expect = WprExpectation {
            primary: primary.address(),
            allocation_bytes: metadata.request.allocation_bytes,
            write_mask: metadata.request.attributes[1],
        };
        (engine.enable_mask, mapping, expect)
    };
    let launch = if resume {
        None
    } else {
        let boot0 = registers.read32(0).map_err(|_| -5)?;
        // The loader borrows the retained decoded image.
        let cpu = &acr.cpu;
        let code = unsafe {
            core::slice::from_raw_parts(
                cpu.loader.pointer.as_ptr().cast::<u8>(),
                cpu.loader_bytes as usize,
            )
        };
        let loader =
            boot::Loader::new(code, cpu.loader_entry, cpu.loader_bytes / 4).map_err(|_| -22)?;
        let inputs = control::ResetInputs {
            enable_mask: engine_mask,
            boot0,
            interrupt_managed: admission.interrupt_managed,
        };
        Some((loader, inputs))
    };

    let metadata = acr.metadata_mut();
    metadata.acr_certified = false;
    if !metadata.run_present {
        metadata.run.write(Run::new());
        metadata.run_present = true;
    }
    let run = unsafe { metadata.run.assume_init_mut() };
    let plan = unsafe { metadata.bar2.assume_init_ref() }.plan();
    run.diagnostics.ran = true;
    let outcome = {
        let mut session = Session::new(
            plan,
            &mut metadata.sec2_pages,
            heap,
            registers,
            pci,
            default_us,
            mapping,
            run.removal,
            run.bar2_slots,
            Binding::Bound,
        );
        let outcome = if let Some((loader, inputs)) = launch {
            run::run(
                &mut session,
                &mut run.state,
                &mut run.fields,
                inputs,
                &mapping,
                &metadata.dma_descriptor,
                &loader,
            )
        } else {
            run.state.finish(&mut session)
        };
        run.removal = session.take_removal();
        run.bar2_slots = session.take_bar2_slots();
        if !resume {
            run.diagnostics.pre_flush = session.pre_flush();
        }
        outcome
    };
    run.diagnostics.reset = run.state.reset;
    run.diagnostics.binding = run.state.binding;
    run.diagnostics.completion = run.state.completion;
    let audit = registers.audit();
    run.diagnostics.journal_absent = run
        .diagnostics
        .journal_absent
        .saturating_add(audit.journal_absent);
    run.diagnostics.recovery_requested = run
        .diagnostics
        .recovery_requested
        .saturating_add(audit.recovery_requested);
    run.diagnostics.recovery_already_set = run
        .diagnostics
        .recovery_already_set
        .saturating_add(audit.recovery_already_set);

    let executed = match outcome {
        Ok(status) => status,
        Err(run::Error::Executed(status)) => status,
        Err(run::Error::Service(status)) => status,
        Err(run::Error::State) => return Err(-16),
        Err(run::Error::EnableMask) => NvStatus::INVALID_ARGUMENT,
        Err(run::Error::Loader(_)) => {
            run.diagnostics.run = Some(NvStatus(0x56));
            return Err(-5);
        }
    };
    run.diagnostics.run = Some(executed);
    if executed != NvStatus::OK {
        return Err(status_errno(executed));
    }
    // 580.178.04 acceptance: _nv016730rm / _nv016938rm first; on nonzero
    // MAILBOX0 original `acr_load` returns immediately without reading WPR.
    let (mailbox_status, mailbox) = gp106_acr_verify::check_mailbox(registers).map_err(|_| -5)?;
    run.diagnostics.mailbox_status = Some(mailbox_status);
    run.diagnostics.mailbox = Some(mailbox);
    if mailbox_status != NvStatus::OK {
        return Err(status_errno(mailbox_status));
    }
    let mut view = RegionView {
        registers,
        check: admission.wpr_check,
    };
    let wpr_status = gp106_acr_verify::check_regions(&mut view, expect).map_err(|_| -5)?;
    run.diagnostics.wpr_status = Some(wpr_status);
    let certified = wpr_status == NvStatus::OK;
    metadata.acr_certified = certified;
    if certified {
        Ok(())
    } else {
        Err(status_errno(wpr_status))
    }
}

struct StopIo<'a, R: RegisterIo> {
    registers: &'a mut R,
    hooks: &'a mut EarlyHooks,
    gpu: GpuId,
    default_us: u32,
    /// The PMC bit this run clears, or `0` when the owner never recorded one.
    engine_mask: u32,
    /// Progress of the disable phase, written through even when a transfer
    /// fails, so the retry knows which steps already reached the hardware.
    progress: &'a mut DisableProgress,
}
impl<R: RegisterIo> StopIo<'_, R> {
    /// The pulse and its scrub reported completion: nothing is outstanding.
    fn settled(&mut self) {
        *self.progress = DisableProgress::Idle;
    }
}
impl<R: RegisterIo> RegisterIo for StopIo<'_, R> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.registers.read32(offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        if self.engine_mask == 0 {
            return self.registers.write32(offset, value);
        }
        // The cleared PMC engine bit counts even when the store reports an
        // error: the retry must never assume the hardware still holds it.
        if offset == 0x200 && value & self.engine_mask == 0 {
            if *self.progress == DisableProgress::Idle {
                *self.progress = DisableProgress::PulsePending;
            }
            return self.registers.write32(offset, value);
        }
        // The pulse fall and the scrub kick only count once they landed, so a
        // failed store keeps the step that issued them outstanding.
        let result = self.registers.write32(offset, value);
        if result.is_ok()
            && offset == boot::BASE + 0x3c0
            && value & 1 == 0
            && *self.progress == DisableProgress::PulsePending
        {
            *self.progress = DisableProgress::KickPending;
        } else if result.is_ok()
            && offset == boot::BASE + 0x40
            && *self.progress == DisableProgress::KickPending
        {
            *self.progress = DisableProgress::ScrubPending;
        }
        result
    }
}
impl<R: RegisterIo> control::Io for StopIo<'_, R> {
    type Timer = u64;
    fn timeout_start(&mut self) -> Result<Self::Timer, NvStatus> {
        Ok(crate::clock::LinuxClock
            .monotonic_ns()
            .saturating_add(u64::from(self.default_us) * 1000))
    }
    fn timeout_check(&mut self, timer: &mut Self::Timer, line: u32) -> Result<NvStatus, NvStatus> {
        if crate::clock::LinuxClock.monotonic_ns() < *timer {
            return Ok(NvStatus::OK);
        }
        self.hooks.journal_timeout(Some(self.gpu), line)?;
        Ok(control::TIMEOUT)
    }
    fn delay_us(&mut self, us: u32) -> Result<(), NvStatus> {
        let status = crate::scheduling::LinuxScheduling.delay_us(us)?;
        if status == NvStatus::OK {
            Ok(())
        } else {
            Err(status)
        }
    }
}

impl<R: RegisterIo> TimedIo for StopIo<'_, R> {
    fn audit(&self) -> Audit {
        self.hooks.audit
    }
}
impl<R: RegisterIo> tlb::Io for StopIo<'_, R> {
    type Timer = u64;
    fn timeout_start(&mut self, _flags: u32) -> Result<Self::Timer, NvStatus> {
        control::Io::timeout_start(self)
    }
    fn timeout_check(&mut self, timer: &mut Self::Timer, line: u32) -> Result<NvStatus, NvStatus> {
        control::Io::timeout_check(self, timer, line)
    }
    fn reset_thread_timeout(&mut self) -> Result<NvStatus, NvStatus> {
        Ok(NvStatus::OK)
    }
    fn flush_timeout_diagnostic(&mut self) -> Result<(), NvStatus> {
        self.hooks
            .flush_timeout_diagnostic(self.registers, self.gpu)
    }
}

/// The interface-scrub busy bits of the SEC2 interface (`BASE + 0x10c`, bits
/// 2:1) that the disable phase of `_nv028467rm` waits on.
const INTERFACE_SCRUB_STATUS: u32 = boot::BASE + 0x10c;
const INTERFACE_SCRUB_BUSY: u32 = 6;
/// Timeout line of the original interface-scrub wait, reused for the retry.
const INTERFACE_SCRUB_LINE: u32 = 0x56;

/// Waits for the interface scrub of an earlier disable phase to complete
/// without pulsing the interface again. Only the status poll of that sequence
/// is repeated: the PMC enable bit is already clear, so a second
/// `control::reset` would skip the scrub and report it as never started.
fn confirm_interface_scrub<I: control::Io>(io: &mut I) -> Result<NvStatus, i32> {
    let mut timer = io.timeout_start().map_err(|_| -5)?;
    loop {
        if io.read32(INTERFACE_SCRUB_STATUS).map_err(|_| -5)? & INTERFACE_SCRUB_BUSY == 0 {
            return Ok(NvStatus::OK);
        }
        let status = io
            .timeout_check(&mut timer, INTERFACE_SCRUB_LINE)
            .map_err(|_| -5)?;
        if status != NvStatus::OK {
            return Ok(status);
        }
    }
}

/// Finishes the interface pulse and its scrub kick a failed disable phase left
/// pending: the two `BASE + 0x3c0` steps `control::reset` issues. The PMC engine
/// bit is already clear, so `control::reset` cannot reach them a second time.
fn resume_disable_pulse<R: RegisterIo>(io: &mut StopIo<'_, R>) -> Result<(), i32> {
    let kick = io.read32(boot::BASE + 0x3c0).map_err(|_| -5)?;
    io.write32(boot::BASE + 0x3c0, kick | 1).map_err(|_| -5)?;
    let kick = io.read32(boot::BASE + 0x3c0).map_err(|_| -5)?;
    io.write32(boot::BASE + 0x3c0, kick & !1).map_err(|_| -5)?;
    resume_scrub_kick(io)
}

/// Finishes the scrub kick a failed disable phase left pending, then confirms
/// the interface scrub. No second pulse is issued.
fn resume_scrub_kick<R: RegisterIo>(io: &mut StopIo<'_, R>) -> Result<(), i32> {
    let value = io.read32(boot::BASE + 0x40).map_err(|_| -5)?;
    io.write32(boot::BASE + 0x40, value).map_err(|_| -5)?;
    confirm_scrub(io)
}

/// Confirms the interface scrub this attempt issued and settles the run.
fn confirm_scrub<R: RegisterIo>(io: &mut StopIo<'_, R>) -> Result<(), i32> {
    let scrub = confirm_interface_scrub(&mut *io)?;
    if scrub != NvStatus::OK {
        return Err(status_errno(scrub));
    }
    io.settled();
    Ok(())
}

/// Completes the disable step an earlier attempt left outstanding at `pending`.
fn resume_disable<R: RegisterIo>(
    io: &mut StopIo<'_, R>,
    pending: DisableProgress,
) -> Result<(), i32> {
    match pending {
        DisableProgress::PulsePending => resume_disable_pulse(io),
        DisableProgress::KickPending => resume_scrub_kick(io),
        DisableProgress::ScrubPending => confirm_scrub(io),
        DisableProgress::Idle => Ok(()),
    }
}

/// Explicit recovery after a halt timeout: run the disable phase of
/// `_nv028467rm(gpu, falcon, 0)` so SEC2 is confirmed stopped before the owner
/// tears down BAR2 or deactivates the slot.
#[inline(never)]
pub(crate) fn stop_sec2<R: RegisterIo>(
    acr: &mut Prepared,
    registers: &mut R,
    gpu: GpuId,
    default_us: u32,
    interrupt_managed: bool,
) -> Result<(), i32> {
    let metadata = acr.metadata_mut();
    if !metadata.run_present {
        return Ok(());
    }
    let run = unsafe { metadata.run.assume_init_mut() };
    if !run.needs_stop() {
        return Ok(());
    }
    let mut hooks = EarlyHooks::default();
    // `pending` is the state this attempt starts from; `progress` is what the
    // stores below actually send, and whichever step is still outstanding is
    // what the run keeps for the next attempt.
    let pending = run.disable_progress;
    let mut progress = pending;
    let engine_mask = metadata.sec2_engine.map_or(0, |engine| engine.enable_mask);
    let mut io = StopIo {
        registers,
        hooks: &mut hooks,
        gpu,
        default_us,
        engine_mask,
        progress: &mut progress,
    };
    let outcome = (|| {
        if run.needs_disable() {
            let engine_mask = metadata.sec2_engine.ok_or(-22)?.enable_mask;
            let boot0 = io.read32(0).map_err(|_| -5)?;
            let inputs = control::ResetInputs {
                enable_mask: engine_mask,
                boot0,
                interrupt_managed,
            };
            let status = control::reset(&mut io, &mut run.fields, inputs, false).map_err(
                |error| match error {
                    control::ResetError::EnableMask => -22,
                    control::ResetError::Service(status) => status_errno(status),
                },
            )?;
            // `reset` runs its disable block only while the PMC engine bit is
            // set. A cleared bit means an earlier attempt already reached the
            // hardware, so finish the step that attempt left outstanding.
            match status.interface_scrub {
                Some(scrub) => {
                    if scrub != NvStatus::OK {
                        return Err(status_errno(scrub));
                    }
                    io.settled();
                }
                None => resume_disable(&mut io, pending)?,
            }
            if io.read32(0x200).map_err(|_| -5)? & engine_mask != 0 {
                return Err(-5);
            }
            run.state.resources.running = false;
            run.disabled_for_cleanup = true;
        } else if pending != DisableProgress::Idle {
            // Nothing is left to disable, but a step of an earlier attempt may
            // still be outstanding: complete it before owning the stop.
            let engine_mask = metadata.sec2_engine.ok_or(-22)?.enable_mask;
            resume_disable(&mut io, pending)?;
            if io.read32(0x200).map_err(|_| -5)? & engine_mask != 0 {
                return Err(-5);
            }
            run.state.resources.running = false;
            run.disabled_for_cleanup = true;
        }
        run.state.restore_irq(&mut io).map_err(|error| match error {
            run::Error::Service(status) => status_errno(status),
            _ => -5,
        })
    })();
    // A confirmed stop owes nothing; anything else keeps the step that may
    // still be outstanding so the retry completes it instead of trusting the
    // cleared PMC bit.
    run.disable_progress = if run.disabled_for_cleanup {
        DisableProgress::Idle
    } else {
        progress
    };
    run.diagnostics.journal_absent = run
        .diagnostics
        .journal_absent
        .saturating_add(hooks.audit.journal_absent);
    metadata.acr_certified = false;
    outcome
}
