//! GP106 SEC2 HS run, BAR2 removal and the 580.178.04 acceptance.
//!
//! This is the offline owner of `gp106_sec2_run::run`: MC prepare, the three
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
//!
//! Nothing here is attached to a real PCI probe or first-open entry.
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

use nv_rs_core::mmu::gp106_bootstrap::Heap;

use nv_rs_core::gpu::gp106_early::EarlyHooks;

use crate::gp106_acr_resources::Prepared;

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
    /// The owner declares that the sysmem flush page was already prepared and
    /// programmed by the flush owner. `WprMetadata::flush_present` is the
    /// normal proof; this flag exists because the offline harness has no DMA
    /// backend to run `FlushPage::new`, and the adapter contract admits an
    /// explicit state marker here.
    pub flush_page_ready: bool,
    /// The result of `_nv031156rm(gpu, 0, 0)`, the precondition
    /// `_nv016974rm` runs before it reads either region. The GP106 owner has no
    /// implementation of that check, so the caller passes the admission it
    /// already made (or a nonzero status to drive the refusal path) instead of
    /// this module inventing a hardware read.
    pub wpr_check: NvStatus,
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

/// The retained state of one run. All fields are `Copy`, so the owner can keep
/// it in its CPU metadata and hand out a working copy per call.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Run {
    pub state: run::State,
    pub removal: Removal,
    pub bar2_slots: Bar2Slots,
    pub fields: control::ResetFields,
    pub diagnostics: Diagnostics,
}
impl Run {
    pub(crate) fn needs_stop(&self) -> bool {
        self.state.resources.running || self.irq_pending()
    }

    fn irq_pending(&self) -> bool {
        self.state.saved_irq.is_some() && !self.state.irq_restored
    }

    pub const fn new() -> Self {
        Self {
            state: run::State::new(),
            removal: Removal::new(),
            bar2_slots: Bar2Slots::empty(),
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
pub(crate) struct Session<'a, R: RegisterIo> {
    acr: &'a mut Prepared,
    heap: &'a mut Heap,
    registers: &'a mut R,
    hooks: &'a mut EarlyHooks,
    gpu: GpuId,
    pci: *mut c_void,
    default_us: u32,
    bar2_deadline_ns: u64,
    mapping: Mapping,
    removal: Removal,
    bar2_slots: Bar2Slots,
    pre_flush: Option<NvStatus>,
    bar2: Binding,
}
impl<'a, R: RegisterIo> Session<'a, R> {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        acr: &'a mut Prepared,
        heap: &'a mut Heap,
        registers: &'a mut R,
        hooks: &'a mut EarlyHooks,
        gpu: GpuId,
        pci: *mut c_void,
        default_us: u32,
        mapping: Mapping,
        removal: Removal,
        bar2_slots: Bar2Slots,
        bar2: Binding,
    ) -> Self {
        Self {
            acr,
            heap,
            registers,
            hooks,
            gpu,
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
    fn check_deadline(&mut self, deadline_ns: u64, line: u32) -> Result<NvStatus, NvStatus> {
        if crate::clock::LinuxClock.monotonic_ns() < deadline_ns {
            return Ok(NvStatus::OK);
        }
        // _nv059505rm's expiry path: the journal record first (discarded when
        // OBJJSNV is absent), then the 0x65 the caller keeps.
        self.hooks.journal_timeout(Some(self.gpu), line)?;
        Ok(control::TIMEOUT)
    }
}
impl<R: RegisterIo> RegisterIo for Session<'_, R> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.registers.read32(offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.registers.write32(offset, value)
    }
}
impl<R: RegisterIo> control::Io for Session<'_, R> {
    type Timer = u64;
    fn timeout_start(&mut self) -> Result<Self::Timer, NvStatus> {
        Ok(self.start_deadline())
    }
    fn timeout_check(&mut self, timer: &mut Self::Timer, line: u32) -> Result<NvStatus, NvStatus> {
        self.check_deadline(*timer, line)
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
impl<R: RegisterIo> tlb::Io for Session<'_, R> {
    type Timer = u64;
    fn timeout_start(&mut self, _flags: u32) -> Result<Self::Timer, NvStatus> {
        Ok(self.start_deadline())
    }
    fn timeout_check(&mut self, timer: &mut Self::Timer, line: u32) -> Result<NvStatus, NvStatus> {
        self.check_deadline(*timer, line)
    }
    fn reset_thread_timeout(&mut self) -> Result<NvStatus, NvStatus> {
        Ok(NvStatus::OK)
    }
    fn flush_timeout_diagnostic(&mut self) -> Result<(), NvStatus> {
        let gpu = self.gpu;
        let registers = &mut *self.registers;
        self.hooks.flush_timeout_diagnostic(registers, gpu)
    }
}
impl<R: RegisterIo> bar2_setup::Io for Session<'_, R> {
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
fn bar2_unmap<R: RegisterIo>(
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

impl<R: RegisterIo> run::Services for Session<'_, R> {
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
impl<R: RegisterIo> control::Retire for Session<'_, R> {
    fn unmap_image(&mut self) -> Result<(), NvStatus> {
        let plan = self.plan()?;
        let mut removal = self.removal;
        let mut slots = self.bar2_slots;
        let outcome = bar2_unmap(self, &plan, &mut removal, &mut slots, true);
        self.removal = removal;
        self.bar2_slots = slots;
        outcome
    }
    fn unpin_space(&mut self) -> Result<(), NvStatus> {
        let plan = self.plan()?;
        let mut removal = self.removal;
        let mut slots = self.bar2_slots;
        let outcome = {
            let binding = self.bar2;
            let mut tables =
                Bar2Tables::with_slots(self, &plan, self.mapping, binding, MAPPING_BASE, slots)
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

impl<R: RegisterIo> Session<'_, R> {
    /// The BAR2 plan by value: copying it out lets the tables borrow this
    /// session as their device view.
    fn plan(&self) -> Result<bar2_setup::Plan, NvStatus> {
        self.acr.bar2_plan().ok_or(INVALID_STATE)
    }
    /// Give the SEC2 backings of `range` back to the owner's heap. A failed
    /// release keeps the token, so the owner can retry instead of leaking it.
    fn release_pages(&mut self, range: core::ops::Range<usize>) -> Result<(), NvStatus> {
        let (acr, heap) = (&mut *self.acr, &mut *self.heap);
        let metadata = acr.metadata_mut();
        let pages = metadata
            .sec2_pages
            .get_mut(range)
            .ok_or(NvStatus::INVALID_ARGUMENT)?;
        for slot in pages.iter_mut().rev() {
            let Some(allocation) = slot.take() else {
                continue;
            };
            if let Err((_, allocation)) = heap.release(allocation) {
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

const fn status_errno(status: NvStatus) -> i32 {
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
    let mut run = acr.run_state().copied().unwrap_or_else(Run::new);
    let resume = run.state.submitted;
    if resume
        && !(run.state.resources.running || (run.state.completion.is_some() && run.irq_pending()))
    {
        return Err(-16);
    }
    // Preconditions: no MMIO before all of them hold.
    let (engine_mask, mapping, descriptor, expect) = {
        let metadata = acr.metadata_mut();
        if !metadata.uploaded || !(metadata.flush_present || admission.flush_page_ready) {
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
        (engine.enable_mask, mapping, metadata.dma_descriptor, expect)
    };
    if acr.bar2_state() != Some(nv_rs_core::mmu::gp106_bar2_tables::State::Bound) {
        return Err(-16);
    }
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

    let mut hooks = EarlyHooks::default();
    run.diagnostics.ran = true;
    let mut state = run.state;
    let mut fields = run.fields;
    let mut removal = run.removal;
    let mut bar2_slots = run.bar2_slots;
    let outcome = {
        let mut session = Session::new(
            acr,
            heap,
            registers,
            &mut hooks,
            gpu,
            pci,
            default_us,
            mapping,
            removal,
            bar2_slots,
            Binding::Bound,
        );
        let outcome = if let Some((loader, inputs)) = launch {
            run::run(
                &mut session,
                &mut state,
                &mut fields,
                inputs,
                &mapping,
                &descriptor,
                &loader,
            )
        } else {
            state.finish(&mut session)
        };
        removal = session.take_removal();
        bar2_slots = session.take_bar2_slots();
        if !resume {
            run.diagnostics.pre_flush = session.pre_flush();
        }
        outcome
    };
    run.state = state;
    run.fields = fields;
    run.removal = removal;
    run.bar2_slots = bar2_slots;
    run.diagnostics.reset = state.reset;
    run.diagnostics.binding = state.binding;
    run.diagnostics.completion = state.completion;
    run.diagnostics.journal_absent = run
        .diagnostics
        .journal_absent
        .saturating_add(hooks.audit.journal_absent);
    run.diagnostics.recovery_requested = run
        .diagnostics
        .recovery_requested
        .saturating_add(hooks.audit.recovery_requested);
    run.diagnostics.recovery_already_set = run
        .diagnostics
        .recovery_already_set
        .saturating_add(hooks.audit.recovery_already_set);

    let executed = match outcome {
        Ok(status) => status,
        Err(run::Error::Executed(status)) => status,
        Err(run::Error::Service(status)) => status,
        Err(run::Error::State) => return Err(-16),
        Err(run::Error::EnableMask) => NvStatus::INVALID_ARGUMENT,
        Err(run::Error::Loader(_)) => {
            run.diagnostics.run = Some(NvStatus(0x56));
            store_run(acr, run, false);
            return Err(-5);
        }
    };
    run.diagnostics.run = Some(executed);
    // Persist the submitted state and retirement progress immediately before
    // any acceptance register reads, so a transport error below can never
    // leave `run_present == false` after SEC2 pages have been freed.
    store_run(acr, run, false);

    if executed != NvStatus::OK {
        return Err(status_errno(executed));
    }
    // 580.178.04 acceptance: _nv016730rm / _nv016938rm first; on nonzero
    // MAILBOX0 original `acr_load` returns immediately without reading WPR.
    let (mailbox_status, mailbox) = gp106_acr_verify::check_mailbox(registers).map_err(|_| -5)?;
    run.diagnostics.mailbox_status = Some(mailbox_status);
    run.diagnostics.mailbox = Some(mailbox);
    store_run(acr, run, false);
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
    store_run(acr, run, certified);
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
}
impl<R: RegisterIo> RegisterIo for StopIo<'_, R> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.registers.read32(offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.registers.write32(offset, value)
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
    let Some(mut run) = acr.run_state().copied() else {
        return Ok(());
    };
    if !run.needs_stop() {
        return Ok(());
    }
    let mut hooks = EarlyHooks::default();
    let mut io = StopIo {
        registers,
        hooks: &mut hooks,
        gpu,
        default_us,
    };
    let outcome = (|| {
        if run.state.resources.running {
            let engine_mask = acr.cpu.wpr_meta().sec2_engine.ok_or(-22)?.enable_mask;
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
            if let Some(scrub) = status.interface_scrub
                && scrub != NvStatus::OK
            {
                return Err(status_errno(scrub));
            }
            run.state.resources.running = false;
        }
        run.state.restore_irq(&mut io).map_err(|error| match error {
            run::Error::Service(status) => status_errno(status),
            _ => -5,
        })
    })();
    run.diagnostics.journal_absent = run
        .diagnostics
        .journal_absent
        .saturating_add(hooks.audit.journal_absent);
    store_run(acr, run, false);
    outcome
}

fn store_run(acr: &mut Prepared, run: Run, certified: bool) {
    let metadata = acr.metadata_mut();
    metadata.run.write(run);
    metadata.run_present = true;
    metadata.acr_certified = certified;
}
