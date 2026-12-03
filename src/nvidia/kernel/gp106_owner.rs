//! Independent per-GPU GP106 bootstrap memory and ACR runtime ownership.
//!
//! GP106 bootstrap state lives outside GV100's `LiveEnginePool` and is
//! serialized by `nv_rs_rmapi_node_lock()`, matching the RM API node's remove
//! and shutdown hooks (`nv_rs_rmapi_gpu_remove` / `nv_rs_rmapi_close`).
//!
//! Lock order (strictly acyclic):
//! `nv_rs_rm_api_lock` (optional) -> `nv_rs_rmapi_node_lock` ->
//! `lease.lock_register_io()` (`p->access`) -> `software_manager`.
//! Never call the locking helpers here while holding `lease.lock_register_io()`
//! or `nv_rs_rmapi_node_lock()`.
use core::{
    ffi::c_void,
    ptr,
    sync::atomic::{AtomicU32, AtomicUsize, Ordering},
};

use nv_rs_core::{
    gpu::{firmware_pack::Pack, firmware_unpack::Workspace, registers::RegisterIo},
    mmu::{
        gp106_bar2_tables::{Inputs, State},
        gp106_bootstrap::{Allocation, Heap},
        placement, vram,
    },
};

use crate::gp106_acr_resources::{CpuImage, Prepared};

const MAX_GPUS: usize = 8;

/// A WPR/VPR selector restore a failed discovery still owes the hardware.
/// `NO_VRAM_SELECTOR` means that selector owes nothing.
pub(crate) const NO_VRAM_SELECTOR: u32 = u32::MAX;

/// Which of the two selectors a caller just wrote back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum VramSelector {
    Wpr,
    Vpr,
}

/// One restore record, keyed by the device instance that owes it and by its
/// BDF, so device removal can drop it even when the token is about to be freed.
/// The records are lock-free: they are touched while the caller holds the
/// register lease, which is below `nv_rs_rmapi_node_lock` in the lock order.
struct VramSelectorRecord {
    pci: AtomicUsize,
    gpu_id: AtomicU32,
    wpr: AtomicU32,
    vpr: AtomicU32,
}

#[allow(clippy::declare_interior_mutable_const)]
const EMPTY_VRAM_SELECTOR_RECORD: VramSelectorRecord = VramSelectorRecord {
    pci: AtomicUsize::new(0),
    gpu_id: AtomicU32::new(u32::MAX),
    wpr: AtomicU32::new(NO_VRAM_SELECTOR),
    vpr: AtomicU32::new(NO_VRAM_SELECTOR),
};

/// Same capacity as `RETAINED_GDDR5X_BASELINES`: `.bss` only, no stack.
static VRAM_SELECTOR_RECORDS: [VramSelectorRecord; 16] = [EMPTY_VRAM_SELECTOR_RECORD; 16];

fn record_of(slot: usize) -> Option<&'static VramSelectorRecord> {
    VRAM_SELECTOR_RECORDS.get(slot)
}

/// Reserves this device's restore record before `discover` can switch a
/// selector, so a failed restore always has somewhere to live. A device that
/// already owns a record reuses it; `-ENOSPC` when all 16 still owe a restore.
pub(crate) fn reserve_vram_selector_slot(pci: *mut c_void) -> Result<usize, i32> {
    let key = pci as usize;
    if key == 0 {
        return Err(-22);
    }
    let mut free = None;
    for (index, record) in VRAM_SELECTOR_RECORDS.iter().enumerate() {
        let held = record.pci.load(Ordering::Acquire);
        if held == key {
            return Ok(index);
        }
        if held == 0 && free.is_none() {
            free = Some(index);
        }
    }
    let index = free.ok_or(-28)?;
    let record = &VRAM_SELECTOR_RECORDS[index];
    record
        .pci
        .compare_exchange(0, key, Ordering::AcqRel, Ordering::Acquire)
        .map_err(|_| -28)?;
    record
        .gpu_id
        .store(unsafe { nv_rs_pci_gpu_id(pci) }, Ordering::Release);
    Ok(index)
}

/// Releases a record that owes nothing.
pub(crate) fn release_vram_selector_slot(slot: usize) {
    if let Some(record) = record_of(slot) {
        record.wpr.store(NO_VRAM_SELECTOR, Ordering::Release);
        record.vpr.store(NO_VRAM_SELECTOR, Ordering::Release);
        record.gpu_id.store(u32::MAX, Ordering::Release);
        record.pci.store(0, Ordering::Release);
    }
}

/// The selectors this record still owes, or `None` when the slot is unused.
pub(crate) fn pending_vram_selectors(slot: usize) -> Option<(u32, u32)> {
    let record = record_of(slot)?;
    (record.pci.load(Ordering::Acquire) != 0).then(|| {
        (
            record.wpr.load(Ordering::Acquire),
            record.vpr.load(Ordering::Acquire),
        )
    })
}

/// Clears one selector as soon as its write landed, so a partial restore never
/// writes the same value twice.
pub(crate) fn clear_pending_vram_selector(slot: usize, selector: VramSelector) {
    if let Some(record) = record_of(slot) {
        match selector {
            VramSelector::Wpr => record.wpr.store(NO_VRAM_SELECTOR, Ordering::Release),
            VramSelector::Vpr => record.vpr.store(NO_VRAM_SELECTOR, Ordering::Release),
        }
    }
}

/// Keeps whatever restore this attempt could not finish, or frees the record
/// when nothing is owed.
pub(crate) fn settle_vram_selector_slot(slot: usize, pending: (Option<u32>, Option<u32>)) {
    let wpr = pending.0.unwrap_or(NO_VRAM_SELECTOR);
    let vpr = pending.1.unwrap_or(NO_VRAM_SELECTOR);
    if wpr == NO_VRAM_SELECTOR && vpr == NO_VRAM_SELECTOR {
        release_vram_selector_slot(slot);
        return;
    }
    if let Some(record) = record_of(slot) {
        record.wpr.store(wpr, Ordering::Release);
        record.vpr.store(vpr, Ordering::Release);
    }
}

fn drop_record(record: &VramSelectorRecord) {
    record.wpr.store(NO_VRAM_SELECTOR, Ordering::Release);
    record.vpr.store(NO_VRAM_SELECTOR, Ordering::Release);
    record.gpu_id.store(u32::MAX, Ordering::Release);
    record.pci.store(0, Ordering::Release);
}

/// Drops the restore record of a device instance, so a later allocation at the
/// same address cannot replay a selector restore that instance never made.
pub(crate) fn clear_vram_selector_records(pci: *mut c_void) {
    let key = pci as usize;
    if key == 0 {
        return;
    }
    for record in VRAM_SELECTOR_RECORDS.iter() {
        if record.pci.load(Ordering::Acquire) == key {
            drop_record(record);
        }
    }
}

/// Drops every record of one BDF, including a record whose device never got as
/// far as a slot (discovery failed before `prepare_memory`).
fn clear_vram_selector_records_of_gpu(gpu_id: u32) {
    if gpu_id == u32::MAX {
        return;
    }
    for record in VRAM_SELECTOR_RECORDS.iter() {
        if record.gpu_id.load(Ordering::Acquire) == gpu_id {
            drop_record(record);
        }
    }
}

unsafe extern "C" {
    fn nv_rs_pci_gpu_id(pci: *mut c_void) -> u32;
    fn nv_rs_rmapi_node_lock();
    fn nv_rs_rmapi_node_unlock();
}

struct NodeLockGuard;

impl NodeLockGuard {
    #[inline]
    unsafe fn acquire() -> Self {
        unsafe { nv_rs_rmapi_node_lock() };
        Self
    }
}

impl Drop for NodeLockGuard {
    #[inline]
    fn drop(&mut self) {
        unsafe { nv_rs_rmapi_node_unlock() };
    }
}

struct Slot {
    gpu_id: u32,
    pci: *mut c_void,
    memory: Heap<8>,
    memory_ready: bool,
    acr: Option<Prepared>,
}

impl Slot {
    const fn empty() -> Self {
        Self {
            gpu_id: 0,
            pci: ptr::null_mut(),
            memory: Heap::empty(),
            memory_ready: false,
            acr: None,
        }
    }

    fn deactivate(&mut self) {
        if !self.memory_ready {
            return;
        }
        // A flush owner must be explicitly retired under its operation guard
        // before this slot or its bootstrap heap can be reused.
        if self
            .acr
            .as_ref()
            .is_some_and(|prepared| !prepared.can_deactivate())
        {
            return;
        }
        // A retired device instance owes no selector restore: a new allocation
        // at the same address starts clean.
        clear_vram_selector_records(self.pci);
        self.acr = None;
        self.memory_ready = false;
        self.pci = ptr::null_mut();
        self.gpu_id = 0;
    }
}

/// Fixed-capacity GP106 bootstrap pool (8 GPUs), valid in `.bss`.
pub(crate) struct Pool {
    slots: [Slot; MAX_GPUS],
}

impl Pool {
    pub(crate) const fn new() -> Self {
        Self {
            slots: [const { Slot::empty() }; MAX_GPUS],
        }
    }

    pub(crate) fn memory_ready(&self, gpu_id: u32, pci: *mut c_void) -> bool {
        self.slots
            .iter()
            .any(|s| s.memory_ready && s.gpu_id == gpu_id && s.pci == pci)
    }

    #[inline(never)]
    pub(crate) fn prepare_memory(
        &mut self,
        gpu_id: u32,
        pci: *mut c_void,
        facts: vram::Discovered,
    ) -> Result<(), i32> {
        if pci.is_null() {
            return Err(-22);
        }
        // Idempotence is per device identity, not per BDF: a slot retained
        // across a failed retirement keeps its own PCI token, so a new device on
        // the same BDF (new token, same `gpu_id`) must not be refused by it.
        // The retained slot stays intact until its own owner retires it.
        if self
            .slots
            .iter()
            .any(|s| s.memory_ready && s.gpu_id == gpu_id && s.pci == pci)
        {
            return Err(-16);
        }
        let slot = self.slots.iter_mut().find(|s| !s.memory_ready).ok_or(-28)?;
        slot.memory.initialize(facts).map_err(|_| -12)?;
        slot.gpu_id = gpu_id;
        slot.pci = pci;
        slot.acr = None;
        slot.memory_ready = true;
        Ok(())
    }

    pub(crate) fn acr_prepared(&self, gpu_id: u32, pci: *mut c_void) -> bool {
        self.acr_resources(gpu_id, pci).is_some()
    }

    pub(crate) fn acr_resources(&self, gpu_id: u32, pci: *mut c_void) -> Option<&Prepared> {
        self.slots
            .iter()
            .find(|s| s.memory_ready && s.gpu_id == gpu_id && s.pci == pci)
            .and_then(|s| s.acr.as_ref())
    }

    #[inline(never)]
    pub(crate) fn prepare_acr(
        &mut self,
        gpu_id: u32,
        pci: *mut c_void,
        cpu: CpuImage,
        pack: &Pack<'_>,
        workspace: &mut Workspace,
        scratch: &mut [u8],
    ) -> Result<(), i32> {
        let slot = self
            .slots
            .iter_mut()
            .find(|s| s.memory_ready && s.gpu_id == gpu_id && s.pci == pci)
            .ok_or(-19)?;
        if slot.acr.is_some() {
            return Err(-16);
        }
        slot.acr = Some(Prepared::reserve(
            cpu,
            &mut slot.memory,
            pack,
            workspace,
            scratch,
        )?);
        Ok(())
    }

    pub(crate) fn with_acr<R>(
        &mut self,
        gpu_id: u32,
        pci: *mut c_void,
        use_owner: impl FnOnce(&mut Prepared) -> R,
    ) -> Result<R, i32> {
        let owner = self
            .slots
            .iter_mut()
            .find(|s| s.memory_ready && s.gpu_id == gpu_id && s.pci == pci)
            .and_then(|s| s.acr.as_mut())
            .ok_or(-19)?;
        Ok(use_owner(owner))
    }

    #[inline(never)]
    pub(crate) fn upload_acr<R: RegisterIo>(
        &mut self,
        gpu_id: u32,
        pci: *mut c_void,
        io: &mut R,
    ) -> Result<(), i32> {
        self.with_acr(gpu_id, pci, |owner| owner.upload(io))?
    }

    pub(crate) fn allocate_memory(
        &mut self,
        gpu_id: u32,
        pci: *mut c_void,
        bytes: u64,
        alignment: u64,
    ) -> Result<Allocation, placement::Error> {
        let heap = self
            .slots
            .iter_mut()
            .find(|s| s.memory_ready && s.gpu_id == gpu_id && s.pci == pci)
            .map(|s| &mut s.memory)
            .ok_or(placement::Error::Foreign)?;
        heap.allocate(bytes, alignment)
    }

    pub(crate) fn release_memory(
        &mut self,
        gpu_id: u32,
        pci: *mut c_void,
        allocation: Allocation,
    ) -> Result<(), (placement::Error, Allocation)> {
        let Some(heap) = self
            .slots
            .iter_mut()
            .find(|s| s.memory_ready && s.gpu_id == gpu_id && s.pci == pci)
            .map(|s| &mut s.memory)
        else {
            return Err((placement::Error::Foreign, allocation));
        };
        heap.release(allocation)
    }

    /// Reserve the BAR2 plan and its two framebuffer ranges for this GPU.
    #[inline(never)]
    pub(crate) fn prepare_bar2(
        &mut self,
        gpu_id: u32,
        pci: *mut c_void,
        inputs: Inputs,
    ) -> Result<(), i32> {
        let slot = self
            .slots
            .iter_mut()
            .find(|s| s.memory_ready && s.gpu_id == gpu_id && s.pci == pci)
            .ok_or(-19)?;
        let (acr, memory) = match slot.acr.as_mut() {
            Some(acr) => (acr, &mut slot.memory),
            None => return Err(-19),
        };
        acr.prepare_bar2(memory, inputs)
    }

    /// Activate this GPU's BAR2 reservation. The caller must already hold
    /// `nv_rs_rmapi_node_lock`; `lease.lock_register_io()` is taken inside, so
    /// the order stays node lock -> register lock.
    #[inline(never)]
    pub(crate) fn activate_bar2(
        &mut self,
        gpu_id: u32,
        pci: *mut c_void,
        lease: &crate::gpu::GpuLease,
        default_us: u32,
    ) -> Result<(), i32> {
        let slot = self
            .slots
            .iter_mut()
            .find(|s| s.memory_ready && s.gpu_id == gpu_id && s.pci == pci)
            .ok_or(-19)?;
        let acr = slot.acr.as_mut().ok_or(-19)?;
        let mut registers = unsafe { lease.lock_register_io() }?;
        let reservation = acr.bar2_mut().ok_or(-19)?;
        crate::gp106_bar2::activate(reservation, &mut registers, pci, default_us)
    }

    /// Tear this GPU's BAR2 reservation down, drop the aperture and give the
    /// two ranges back. A failed teardown keeps the state and the tokens.
    #[inline(never)]
    pub(crate) fn teardown_bar2(
        &mut self,
        gpu_id: u32,
        pci: *mut c_void,
        lease: &crate::gpu::GpuLease,
        default_us: u32,
    ) -> Result<(), i32> {
        let slot = self
            .slots
            .iter_mut()
            .find(|s| s.memory_ready && s.gpu_id == gpu_id && s.pci == pci)
            .ok_or(-19)?;
        let acr = slot.acr.as_mut().ok_or(-19)?;
        if acr.sec2_needs_stop() {
            return Err(-16);
        }
        if acr.bar2_mut().is_none() {
            return Ok(());
        }
        {
            let mut registers = unsafe { lease.lock_register_io() }?;
            if let Some(reservation) = acr.bar2_mut() {
                crate::gp106_bar2::teardown(reservation, &mut registers, pci, default_us)?;
            }
        }
        let (acr, memory) = match slot.acr.as_mut() {
            Some(acr) => (acr, &mut slot.memory),
            None => return Err(-19),
        };
        acr.retire_bar2(memory)
    }

    /// Clear a page-table range through this GPU's bound BAR2 space.
    #[inline(never)]
    pub(crate) fn clear_bar2(
        &mut self,
        gpu_id: u32,
        pci: *mut c_void,
        lease: &crate::gpu::GpuLease,
        default_us: u32,
        mapping: &nv_rs_core::mmu::gp106_sec2::Mapping,
        page: usize,
        offset: u32,
        bytes: u32,
    ) -> Result<(), i32> {
        let slot = self
            .slots
            .iter_mut()
            .find(|s| s.memory_ready && s.gpu_id == gpu_id && s.pci == pci)
            .ok_or(-19)?;
        let acr = slot.acr.as_mut().ok_or(-19)?;
        if acr
            .run_state()
            .is_some_and(|run| !run.bar2_slots.is_empty())
        {
            return Err(-16);
        }
        let mut registers = unsafe { lease.lock_register_io() }?;
        let reservation = acr.bar2_mut().ok_or(-19)?;
        crate::gp106_bar2::clear(
            reservation,
            &mut registers,
            pci,
            default_us,
            mapping,
            page,
            offset,
            bytes,
        )
    }

    /// Run the HS image, retire it through BAR2 and certify the acceptance.
    #[inline(never)]
    pub(crate) fn run_acr(
        &mut self,
        gpu_id: u32,
        pci: *mut c_void,
        lease: &crate::gpu::GpuLease,
        gpu: nv_rs_core::gpu::timeout::GpuId,
        default_us: u32,
        admission: crate::gp106_sec2_exec::Admission,
    ) -> Result<(), i32> {
        let slot = self
            .slots
            .iter_mut()
            .find(|s| s.memory_ready && s.gpu_id == gpu_id && s.pci == pci)
            .ok_or(-19)?;
        let (acr, memory) = match slot.acr.as_mut() {
            Some(acr) => (acr, &mut slot.memory),
            None => return Err(-19),
        };
        let mut registers = unsafe { lease.lock_register_io() }?;
        crate::gp106_sec2_exec::execute(
            acr,
            memory,
            &mut registers,
            pci,
            gpu,
            default_us,
            admission,
        )
    }

    /// Stop an unhalted SEC2 after a halt timeout so the slot can retire.
    #[inline(never)]
    pub(crate) fn stop_sec2(
        &mut self,
        gpu_id: u32,
        pci: *mut c_void,
        lease: &crate::gpu::GpuLease,
        gpu: nv_rs_core::gpu::timeout::GpuId,
        default_us: u32,
        interrupt_managed: bool,
    ) -> Result<(), i32> {
        let slot = self
            .slots
            .iter_mut()
            .find(|s| s.memory_ready && s.gpu_id == gpu_id && s.pci == pci)
            .ok_or(-19)?;
        let acr = slot.acr.as_mut().ok_or(-19)?;
        let mut registers = unsafe { lease.lock_register_io() }?;
        crate::gp106_sec2_exec::stop_sec2(acr, &mut registers, gpu, default_us, interrupt_managed)
    }

    pub(crate) fn acr_certified(&self, gpu_id: u32, pci: *mut c_void) -> bool {
        self.slots
            .iter()
            .find(|s| s.memory_ready && s.gpu_id == gpu_id && s.pci == pci)
            .and_then(|s| s.acr.as_ref())
            .is_some_and(|acr| acr.acr_certified())
    }

    pub(crate) fn diagnostics(
        &self,
        gpu_id: u32,
        pci: *mut c_void,
    ) -> Option<crate::gp106_sec2_exec::Diagnostics> {
        self.slots
            .iter()
            .find(|s| s.memory_ready && s.gpu_id == gpu_id && s.pci == pci)
            .and_then(|s| s.acr.as_ref())
            .and_then(|acr| acr.diagnostics())
    }

    pub(crate) fn bar2_state(&self, gpu_id: u32, pci: *mut c_void) -> Option<State> {
        self.slots
            .iter()
            .find(|s| s.memory_ready && s.gpu_id == gpu_id && s.pci == pci)
            .and_then(|s| s.acr.as_ref())
            .and_then(|acr| acr.bar2_state())
    }

    pub(crate) fn deactivate_gpu(&mut self, gpu_id: u32) {
        for slot in &mut self.slots {
            if slot.memory_ready && slot.gpu_id == gpu_id {
                slot.deactivate();
            }
        }
        // A removed device owes no selector restore even when it never got a
        // slot because discovery failed first.
        clear_vram_selector_records_of_gpu(gpu_id);
    }

    /// Retires the slot of one device instance only.
    pub(crate) fn deactivate_device(&mut self, gpu_id: u32, pci: *mut c_void) {
        for slot in &mut self.slots {
            if slot.memory_ready && slot.gpu_id == gpu_id && slot.pci == pci {
                slot.deactivate();
            }
        }
    }

    pub(crate) fn deactivate_all(&mut self) {
        for slot in &mut self.slots {
            slot.deactivate();
        }
        for record in VRAM_SELECTOR_RECORDS.iter() {
            drop_record(record);
        }
    }
}

static mut GP106_OWNERS: Pool = Pool::new();

#[inline]
unsafe fn pool_ref() -> &'static Pool {
    unsafe { &*ptr::addr_of!(GP106_OWNERS) }
}

#[inline]
unsafe fn pool_mut() -> &'static mut Pool {
    unsafe { &mut *ptr::addr_of_mut!(GP106_OWNERS) }
}

/// Reports bootstrap memory ownership without publishing a graphics engine.
/// # Safety
/// Caller must not hold `nv_rs_rmapi_node_lock` or `lease.lock_register_io()`.
pub(crate) unsafe fn memory_ready(pci: *mut c_void) -> bool {
    unsafe {
        let _guard = NodeLockGuard::acquire();
        let gpu_id = nv_rs_pci_gpu_id(pci);
        gpu_id != u32::MAX && pool_ref().memory_ready(gpu_id, pci)
    }
}

/// Publishes only the bootstrap memory owner and usable local-memory fact
/// under `nv_rs_rmapi_node_lock`. User video allocations and modeset remain
/// unavailable until ACR/PMU and the consuming engine are ready.
/// # Safety
/// Caller must not hold `nv_rs_rmapi_node_lock` or `lease.lock_register_io()`.
#[inline(never)]
pub(crate) unsafe fn prepare_memory(
    pci: *mut c_void,
    discovered: vram::Discovered,
) -> Result<(), i32> {
    unsafe {
        let _guard = NodeLockGuard::acquire();
        let gpu_id = nv_rs_pci_gpu_id(pci);
        if gpu_id == u32::MAX {
            return Err(-19);
        }
        let bytes = discovered.bytes();
        crate::rmapi_node::gp106_publish_facts_locked(gpu_id, bytes, || {
            pool_mut().prepare_memory(gpu_id, pci, discovered)
        })
    }
}

/// # Safety
/// Caller must not hold `nv_rs_rmapi_node_lock` or `lease.lock_register_io()`.
pub(crate) unsafe fn allocate_memory(
    pci: *mut c_void,
    bytes: u64,
    alignment: u64,
) -> Result<Allocation, placement::Error> {
    unsafe {
        let _guard = NodeLockGuard::acquire();
        let gpu_id = nv_rs_pci_gpu_id(pci);
        if gpu_id == u32::MAX {
            return Err(placement::Error::Foreign);
        }
        pool_mut().allocate_memory(gpu_id, pci, bytes, alignment)
    }
}

/// # Safety
/// Caller must not hold `nv_rs_rmapi_node_lock` or `lease.lock_register_io()`.
pub(crate) unsafe fn release_memory(
    pci: *mut c_void,
    allocation: Allocation,
) -> Result<(), (placement::Error, Allocation)> {
    unsafe {
        let _guard = NodeLockGuard::acquire();
        let gpu_id = nv_rs_pci_gpu_id(pci);
        if gpu_id == u32::MAX {
            return Err((placement::Error::Foreign, allocation));
        }
        pool_mut().release_memory(gpu_id, pci, allocation)
    }
}

/// # Safety
/// Caller must not hold `nv_rs_rmapi_node_lock` or `lease.lock_register_io()`.
pub(crate) unsafe fn acr_prepared(pci: *mut c_void) -> bool {
    unsafe {
        let _guard = NodeLockGuard::acquire();
        let gpu_id = nv_rs_pci_gpu_id(pci);
        gpu_id != u32::MAX && pool_ref().acr_prepared(gpu_id, pci)
    }
}

/// # Safety
/// Caller must not hold `nv_rs_rmapi_node_lock` or `lease.lock_register_io()`.
#[inline(never)]
pub(crate) unsafe fn prepare_acr(
    pci: *mut c_void,
    cpu: CpuImage,
    pack: &Pack<'_>,
    workspace: &mut Workspace,
    scratch: &mut [u8],
) -> Result<(), i32> {
    unsafe {
        let _guard = NodeLockGuard::acquire();
        let gpu_id = nv_rs_pci_gpu_id(pci);
        if gpu_id == u32::MAX {
            return Err(-19);
        }
        pool_mut().prepare_acr(gpu_id, pci, cpu, pack, workspace, scratch)
    }
}

/// Scoped mutation of this GPU's retained GP106 ACR owner under
/// `nv_rs_rmapi_node_lock`.
/// # Safety
/// Caller must not hold `nv_rs_rmapi_node_lock` or `lease.lock_register_io()`.
/// Inside `use_owner`, the caller may acquire `lease.lock_register_io()` (which
/// follows `nv_rs_rmapi_node_lock` in the lock order) and must drop it before
/// returning. `use_owner` must not reenter `gp106_owner`.
pub(crate) unsafe fn with_acr<R>(
    pci: *mut c_void,
    use_owner: impl FnOnce(&mut Prepared) -> R,
) -> Result<R, i32> {
    unsafe {
        let _guard = NodeLockGuard::acquire();
        let gpu_id = nv_rs_pci_gpu_id(pci);
        if gpu_id == u32::MAX {
            return Err(-19);
        }
        pool_mut().with_acr(gpu_id, pci, use_owner)
    }
}

/// Uploads prepared GP106 ACR/WPR/SEC2 images while holding
/// `nv_rs_rmapi_node_lock` before acquiring `lease.lock_register_io()`.
/// # Safety
/// Caller must not hold `nv_rs_rmapi_node_lock` or `lease.lock_register_io()`.
#[inline(never)]
pub(crate) unsafe fn upload_acr(lease: &crate::gpu::GpuLease) -> Result<(), i32> {
    unsafe {
        with_acr(lease.pci_token(), |owner| {
            let mut registers = lease.lock_register_io()?;
            owner.upload(&mut registers)
        })?
    }
}

/// Reserves the BAR2 plan and its two framebuffer ranges under
/// `nv_rs_rmapi_node_lock`. No hardware access and no aperture mapping.
/// # Safety
/// Caller must not hold `nv_rs_rmapi_node_lock` or `lease.lock_register_io()`.
#[inline(never)]
pub(crate) unsafe fn prepare_bar2(pci: *mut c_void, inputs: Inputs) -> Result<(), i32> {
    unsafe {
        let _guard = NodeLockGuard::acquire();
        let gpu_id = nv_rs_pci_gpu_id(pci);
        if gpu_id == u32::MAX {
            return Err(-19);
        }
        pool_mut().prepare_bar2(gpu_id, pci, inputs)
    }
}

/// Activates the BAR2 space: PCI aperture, default window, GPU VA space and
/// commit. Takes the register lease after the node lock.
/// # Safety
/// Caller must not hold `nv_rs_rmapi_node_lock` or `lease.lock_register_io()`.
#[inline(never)]
pub(crate) unsafe fn activate_bar2(
    lease: &crate::gpu::GpuLease,
    default_us: u32,
) -> Result<(), i32> {
    unsafe {
        let _guard = NodeLockGuard::acquire();
        let pci = lease.pci_token();
        let gpu_id = nv_rs_pci_gpu_id(pci);
        if gpu_id == u32::MAX {
            return Err(-19);
        }
        pool_mut().activate_bar2(gpu_id, pci, lease, default_us)
    }
}

/// Tears the BAR2 space down and gives its ranges back.
/// # Safety
/// Caller must not hold `nv_rs_rmapi_node_lock` or `lease.lock_register_io()`.
#[inline(never)]
pub(crate) unsafe fn teardown_bar2(
    lease: &crate::gpu::GpuLease,
    default_us: u32,
) -> Result<(), i32> {
    unsafe {
        let _guard = NodeLockGuard::acquire();
        let pci = lease.pci_token();
        let gpu_id = nv_rs_pci_gpu_id(pci);
        if gpu_id == u32::MAX {
            return Err(-19);
        }
        pool_mut().teardown_bar2(gpu_id, pci, lease, default_us)
    }
}

/// Clears a SEC2 page-table range through the bound BAR2 space. Takes the
/// register lease after the node lock and never falls back to PRAMIN.
/// # Safety
/// Caller must not hold `nv_rs_rmapi_node_lock` or `lease.lock_register_io()`.
#[inline(never)]
pub(crate) unsafe fn clear_bar2(
    lease: &crate::gpu::GpuLease,
    default_us: u32,
    mapping: &nv_rs_core::mmu::gp106_sec2::Mapping,
    page: usize,
    offset: u32,
    bytes: u32,
) -> Result<(), i32> {
    unsafe {
        let _guard = NodeLockGuard::acquire();
        let pci = lease.pci_token();
        let gpu_id = nv_rs_pci_gpu_id(pci);
        if gpu_id == u32::MAX {
            return Err(-19);
        }
        pool_mut().clear_bar2(gpu_id, pci, lease, default_us, mapping, page, offset, bytes)
    }
}

/// Borrow the prepared ACR resources and their heap under the node lock.
/// The callback may take the GPU operation lock. It must not reenter the pool.
/// # Safety
/// The caller owns the PCI lease and holds neither lock.
#[inline(never)]
pub(crate) unsafe fn with_acr_heap<R>(
    pci: *mut c_void,
    use_owner: impl FnOnce(&mut Prepared, &mut Heap) -> R,
) -> Result<R, i32> {
    unsafe {
        let _guard = NodeLockGuard::acquire();
        let gpu_id = nv_rs_pci_gpu_id(pci);
        let slot = pool_mut()
            .slots
            .iter_mut()
            .find(|s| s.memory_ready && s.gpu_id == gpu_id && s.pci == pci)
            .ok_or(-19)?;
        let acr = slot.acr.as_mut().ok_or(-19)?;
        Ok(use_owner(acr, &mut slot.memory))
    }
}

/// Runs the GP106 SEC2 HS image for a caller that already set up BAR2 and
/// the flush page. Takes the register lease after the node lock.
/// # Safety
/// Caller must not hold `nv_rs_rmapi_node_lock` or `lease.lock_register_io()`.
#[inline(never)]
pub(crate) unsafe fn run_acr(
    lease: &crate::gpu::GpuLease,
    gpu: nv_rs_core::gpu::timeout::GpuId,
    default_us: u32,
    admission: crate::gp106_sec2_exec::Admission,
) -> Result<(), i32> {
    unsafe {
        let _guard = NodeLockGuard::acquire();
        let pci = lease.pci_token();
        let gpu_id = nv_rs_pci_gpu_id(pci);
        if gpu_id == u32::MAX {
            return Err(-19);
        }
        pool_mut().run_acr(gpu_id, pci, lease, gpu, default_us, admission)
    }
}

/// Explicitly stops SEC2 via `_nv028467rm(gpu, falcon, 0)` after a halt
/// timeout so `deactivate_gpu_locked` can retire the slot safely.
/// # Safety
/// Caller must not hold `nv_rs_rmapi_node_lock` or `lease.lock_register_io()`.
#[inline(never)]
pub(crate) unsafe fn stop_sec2(
    lease: &crate::gpu::GpuLease,
    gpu: nv_rs_core::gpu::timeout::GpuId,
    default_us: u32,
    interrupt_managed: bool,
) -> Result<(), i32> {
    unsafe {
        let _guard = NodeLockGuard::acquire();
        let pci = lease.pci_token();
        let gpu_id = nv_rs_pci_gpu_id(pci);
        if gpu_id == u32::MAX {
            return Err(-19);
        }
        pool_mut().stop_sec2(gpu_id, pci, lease, gpu, default_us, interrupt_managed)
    }
}

/// # Safety
/// Caller must not hold `nv_rs_rmapi_node_lock` or `lease.lock_register_io()`.
pub(crate) unsafe fn acr_certified(pci: *mut c_void) -> bool {
    unsafe {
        let _guard = NodeLockGuard::acquire();
        let gpu_id = nv_rs_pci_gpu_id(pci);
        gpu_id != u32::MAX && pool_ref().acr_certified(gpu_id, pci)
    }
}

/// # Safety
/// Caller must not hold `nv_rs_rmapi_node_lock` or `lease.lock_register_io()`.
pub(crate) unsafe fn diagnostics(pci: *mut c_void) -> Option<crate::gp106_sec2_exec::Diagnostics> {
    unsafe {
        let _guard = NodeLockGuard::acquire();
        let gpu_id = nv_rs_pci_gpu_id(pci);
        if gpu_id == u32::MAX {
            return None;
        }
        pool_ref().diagnostics(gpu_id, pci)
    }
}

/// The BAR2 lifecycle state of this GPU, if it ever reserved one.
/// # Safety
/// Caller must not hold `nv_rs_rmapi_node_lock` or `lease.lock_register_io()`.
pub(crate) unsafe fn bar2_state(pci: *mut c_void) -> Option<State> {
    unsafe {
        let _guard = NodeLockGuard::acquire();
        let gpu_id = nv_rs_pci_gpu_id(pci);
        if gpu_id == u32::MAX {
            return None;
        }
        pool_ref().bar2_state(gpu_id, pci)
    }
}

/// Drops this device's bootstrap ownership and its cached ACR acceptance across
/// a power transition. A power cycle discards VRAM contents and the SEC2 HS
/// image, so the next open must discover memory and re-run the ACR instead of
/// trusting the host-side certificate. A slot whose flush/BAR2/SEC2 resources
/// were not retired keeps both its state and its re-entry guard, so a genuinely
/// unfinished run still refuses a new submission.
/// # Safety
/// `pci` is the live lease of a bound device, and the caller holds neither
/// `nv_rs_rmapi_node_lock` nor `lease.lock_register_io()`.
#[inline(never)]
pub(crate) unsafe fn invalidate_power_state(pci: *mut c_void) {
    unsafe {
        if pci.is_null() {
            return;
        }
        let _guard = NodeLockGuard::acquire();
        let gpu_id = nv_rs_pci_gpu_id(pci);
        if gpu_id == u32::MAX {
            return;
        }
        pool_mut().deactivate_device(gpu_id, pci);
    }
}

/// Retires idle GP106 state on GPU removal (`nv_rs_rmapi_gpu_remove`).
/// Slots with unretired DMA/flush owners remain retained until explicitly retired.
/// # Safety
/// Caller already holds `nv_rs_rmapi_node_lock`.
#[inline(never)]
pub(crate) unsafe fn deactivate_gpu_locked(gpu_id: u32) {
    unsafe { pool_mut().deactivate_gpu(gpu_id) };
}

/// Retires all idle GP106 state on RM API node shutdown (`nv_rs_rmapi_close`).
/// # Safety
/// Caller already holds `nv_rs_rmapi_node_lock`.
#[inline(never)]
pub(crate) unsafe fn deactivate_all_locked() {
    unsafe { pool_mut().deactivate_all() };
}
