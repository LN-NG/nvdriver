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
use core::{ffi::c_void, ptr};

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

/// The WPR/VPR selectors one discovery still owes the hardware. A slot is
/// `in_flight` from the moment discovery may switch a selector until the owner
/// has recorded what it could not restore, so removal cannot hand the same slot
/// to another device. Reached only under `nv_rs_rmapi_node_lock`.
struct VramSelectorRecord {
    pci: *mut c_void,
    gpu_id: u32,
    wpr: Option<u32>,
    vpr: Option<u32>,
    in_flight: bool,
    dropped: bool,
}

const EMPTY_VRAM_SELECTOR_RECORD: VramSelectorRecord = VramSelectorRecord {
    pci: ptr::null_mut(),
    gpu_id: u32::MAX,
    wpr: None,
    vpr: None,
    in_flight: false,
    dropped: false,
};

/// Same capacity as `RETAINED_GDDR5X_BASELINES`: `.bss` only, no stack.
static mut VRAM_SELECTOR_RECORDS: [VramSelectorRecord; 16] = [EMPTY_VRAM_SELECTOR_RECORD; 16];

#[inline]
unsafe fn selector_records() -> &'static mut [VramSelectorRecord; 16] {
    unsafe { &mut *ptr::addr_of_mut!(VRAM_SELECTOR_RECORDS) }
}

/// Marks this device's slot in flight and hands back the restore a previous
/// attempt left. Must run before the register lease is taken; `-ENOSPC` when all
/// 16 slots are in flight or still owe a restore.
/// # Safety
/// Caller must not hold `nv_rs_rmapi_node_lock` or `lease.lock_register_io()`.
pub(crate) unsafe fn begin_vram_selector(
    pci: *mut c_void,
) -> Result<(usize, (Option<u32>, Option<u32>)), i32> {
    if pci.is_null() {
        return Err(-22);
    }
    let _guard = unsafe { NodeLockGuard::acquire() };
    let records = unsafe { selector_records() };
    let slot = match records.iter().position(|record| record.pci == pci) {
        Some(slot) => slot,
        None => records
            .iter()
            .position(|record| record.pci.is_null())
            .ok_or(-28)?,
    };
    let record = &mut records[slot];
    if record.in_flight {
        return Err(-16);
    }
    record.pci = pci;
    record.gpu_id = unsafe { nv_rs_pci_gpu_id(pci) };
    record.in_flight = true;
    record.dropped = false;
    Ok((slot, (record.wpr, record.vpr)))
}

/// Records what this attempt could not restore, or frees the slot when it owes
/// nothing. A slot a removal dropped meanwhile is freed here, not before.
/// # Safety
/// Caller must not hold `nv_rs_rmapi_node_lock` or `lease.lock_register_io()`.
pub(crate) unsafe fn finish_vram_selector(
    slot: usize,
    pci: *mut c_void,
    pending: (Option<u32>, Option<u32>),
) {
    let _guard = unsafe { NodeLockGuard::acquire() };
    let Some(record) = unsafe { selector_records() }.get_mut(slot) else {
        return;
    };
    if record.pci != pci || !record.in_flight {
        return;
    }
    if record.dropped || (pending.0.is_none() && pending.1.is_none()) {
        *record = EMPTY_VRAM_SELECTOR_RECORD;
        return;
    }
    record.wpr = pending.0;
    record.vpr = pending.1;
    record.in_flight = false;
}

/// Drops the restore record of one device. An in-flight discovery keeps its
/// token and frees the slot itself, so a removal cannot reuse it underneath.
fn drop_vram_selector_record(pci: *mut c_void) {
    if pci.is_null() {
        return;
    }
    for record in unsafe { selector_records() }.iter_mut() {
        if record.pci == pci {
            if record.in_flight {
                record.dropped = true;
            } else {
                *record = EMPTY_VRAM_SELECTOR_RECORD;
            }
        }
    }
}

/// Same for every record of one BDF, including one whose device never got a
/// slot because discovery failed first.
fn drop_vram_selector_records_of_gpu(gpu_id: u32) {
    if gpu_id == u32::MAX {
        return;
    }
    for record in unsafe { selector_records() }.iter_mut() {
        if record.gpu_id == gpu_id {
            if record.in_flight {
                record.dropped = true;
            } else {
                *record = EMPTY_VRAM_SELECTOR_RECORD;
            }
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
        drop_vram_selector_record(self.pci);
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
        drop_vram_selector_records_of_gpu(gpu_id);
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
        for record in unsafe { selector_records() }.iter_mut() {
            if record.pci.is_null() {
                continue;
            }
            if record.in_flight {
                record.dropped = true;
            } else {
                *record = EMPTY_VRAM_SELECTOR_RECORD;
            }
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
