use core::ffi::c_void;
use nv_rs_abi::NvStatus;
use nv_rs_core::gpu::registers::RegisterIo;
use nv_rs_core::mmu::{pramin::Registers, vram};
#[path = "../../src/nvidia/kernel/dma.rs"]
#[allow(dead_code)]
mod dma;
mod execution;
#[path = "../../src/nvidia/kernel/firmware_pack.rs"]
#[allow(dead_code)]
mod firmware_pack;
#[path = "../../src/nvidia/kernel/gp106_acr_resources.rs"]
#[allow(dead_code)]
mod gp106_acr_resources;
#[path = "../../src/nvidia/kernel/gp106_bar2.rs"]
#[allow(dead_code)]
mod gp106_bar2;
#[path = "../../src/nvidia/kernel/gp106_bringup.rs"]
mod gp106_bringup;
#[path = "../../src/nvidia/kernel/gp106_flush.rs"]
#[allow(dead_code)]
mod gp106_flush;
#[path = "../../src/nvidia/kernel/gp106_owner.rs"]
#[allow(dead_code)]
mod gp106_owner;
#[path = "../../src/nvidia/kernel/gp106_sec2_exec.rs"]
#[allow(dead_code)]
mod gp106_sec2_exec;
mod pramin;

mod clock {
    use std::sync::atomic::{AtomicU64, Ordering};
    /// Monotonic and advancing: every read moves the clock by 1 ms, so the
    /// deadline-based timeout services of the run really expire.
    static NOW: AtomicU64 = AtomicU64::new(1_000_000);
    pub struct LinuxClock;
    impl LinuxClock {
        pub fn monotonic_ns(&self) -> u64 {
            NOW.fetch_add(1_000_000, Ordering::Relaxed)
        }
    }
}

mod scheduling {
    use nv_rs_abi::NvStatus;
    use std::sync::Mutex;
    pub static DELAYS: Mutex<Vec<u32>> = Mutex::new(Vec::new());
    pub struct LinuxScheduling;
    impl LinuxScheduling {
        pub fn delay_us(&mut self, us: u32) -> Result<NvStatus, NvStatus> {
            DELAYS.lock().unwrap().push(us);
            Ok(NvStatus::OK)
        }
    }
}

/// The BAR2 aperture and the BAR0 registers of one GP106 PF, as the bring-up
/// and the SEC2 page-table access see them. The FFI below is the aperture the
/// production driver maps with `nv_rs_pci_bar2_map`.
struct Bar2World {
    mapped: bool,
    mapped_bytes: u64,
    registers: std::collections::BTreeMap<u32, u32>,
    bar2: std::collections::BTreeMap<u32, u32>,
    pramin: std::collections::BTreeMap<u64, u32>,
    events: Vec<(&'static str, u32, u32)>,
    fail_on_register: Option<u32>,
}
static BAR2: Mutex<Bar2World> = Mutex::new(Bar2World {
    mapped: false,
    mapped_bytes: 0,
    registers: std::collections::BTreeMap::new(),
    bar2: std::collections::BTreeMap::new(),
    pramin: std::collections::BTreeMap::new(),
    events: Vec::new(),
    fail_on_register: None,
});
static PRIMARY_PCI: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1);
fn primary_pci() -> usize {
    PRIMARY_PCI.load(std::sync::atomic::Ordering::Relaxed)
}
impl Bar2World {
    fn reset() {
        let mut world = BAR2.lock().unwrap();
        world.mapped = false;
        world.mapped_bytes = 0;
        world.registers.clear();
        world.bar2.clear();
        world.pramin.clear();
        world.events.clear();
        world.fail_on_register = None;
    }
    fn window(&self) -> u64 {
        (u64::from(self.registers.get(&0x1700).copied().unwrap_or(0) & 0x00ff_ffff)) << 16
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn nv_rs_pci_bar2_map(pci: *mut c_void, bytes: u64) -> i32 {
    assert_eq!(pci as usize, primary_pci());
    if let Some(errno) = with_run_bus(|bus| bus.fail_bar2_map).flatten() {
        return errno;
    }
    let mut world = BAR2.lock().unwrap();
    if world.mapped || bytes == 0 || bytes & 0xfff != 0 {
        return -16;
    }
    world.mapped = true;
    world.mapped_bytes = bytes;
    world.events.push(("map", 0, bytes as u32));
    0
}
#[unsafe(no_mangle)]
unsafe extern "C" fn nv_rs_pci_bar2_unmap(pci: *mut c_void) {
    assert_eq!(pci as usize, primary_pci());
    let mut world = BAR2.lock().unwrap();
    if world.mapped {
        world.mapped = false;
        world.mapped_bytes = 0;
        world.events.push(("unmap", 0, 0));
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn nv_rs_pci_bar2_read32(pci: *mut c_void, offset: u64, value: *mut u32) -> i32 {
    assert_eq!(pci as usize, primary_pci());
    let world = BAR2.lock().unwrap();
    if !world.mapped || offset & 3 != 0 || offset + 4 > world.mapped_bytes {
        return -5;
    }
    unsafe {
        *value = world.bar2.get(&(offset as u32)).copied().unwrap_or(0);
    }
    0
}
#[unsafe(no_mangle)]
unsafe extern "C" fn nv_rs_pci_bar2_write32(pci: *mut c_void, offset: u64, value: u32) -> i32 {
    assert_eq!(pci as usize, primary_pci());
    let mut world = BAR2.lock().unwrap();
    if !world.mapped || offset & 3 != 0 || offset + 4 > world.mapped_bytes {
        return -5;
    }
    world.bar2.insert(offset as u32, value);
    0
}

// CPU storage, firmware-loader, and RM API node lock boundaries.
use std::{
    alloc::{alloc_zeroed, dealloc, Layout},
    collections::{BTreeMap, BTreeSet},
    sync::Mutex,
};
static STORAGE: Mutex<BTreeMap<usize, Layout>> = Mutex::new(BTreeMap::new());
static FIRMWARE: Mutex<(Vec<u8>, i32, usize, usize)> = Mutex::new((Vec::new(), 0, 0, 0));
static NOTES: Mutex<Vec<(u32, u32)>> = Mutex::new(Vec::new());

struct LockState {
    node_held: bool,
    reg_held: bool,
    node_acquires: usize,
    trace: Vec<&'static str>,
    listed_gpus: BTreeSet<u32>,
    published_facts: BTreeMap<u32, u64>,
}
impl LockState {
    const fn new() -> Self {
        Self {
            node_held: false,
            reg_held: false,
            node_acquires: 0,
            trace: Vec::new(),
            listed_gpus: BTreeSet::new(),
            published_facts: BTreeMap::new(),
        }
    }
}
static LOCKS: Mutex<LockState> = Mutex::new(LockState::new());

#[unsafe(no_mangle)]
unsafe extern "C" fn nv_rs_rmapi_node_lock() {
    let mut state = LOCKS.lock().unwrap();
    assert!(!state.node_held, "recursive nv_rs_rmapi_node_lock");
    assert!(
        !state.reg_held,
        "lock inversion: nv_rs_rmapi_node_lock acquired while holding p->access"
    );
    state.node_held = true;
    state.node_acquires += 1;
    state.trace.push("node_lock");
}

#[unsafe(no_mangle)]
unsafe extern "C" fn nv_rs_rmapi_node_unlock() {
    let mut state = LOCKS.lock().unwrap();
    assert!(state.node_held, "unbalanced nv_rs_rmapi_node_unlock");
    assert!(
        !state.reg_held,
        "unlock order violation: releasing node_lock while holding p->access"
    );
    state.node_held = false;
    state.trace.push("node_unlock");
}

#[unsafe(no_mangle)]
unsafe extern "C" fn nv_rs_pci_gpu_id(pci: *mut c_void) -> u32 {
    let raw = pci as usize;
    if raw == primary_pci() {
        0
    } else if raw == 0 {
        u32::MAX
    } else {
        (raw - 1) as u32
    }
}

mod rmapi_node {
    use super::*;
    pub unsafe fn gp106_publish_facts_locked(
        gpu_id: u32,
        usable_bytes: u64,
        publish: impl FnOnce() -> Result<(), i32>,
    ) -> Result<(), i32> {
        {
            let state = LOCKS.lock().unwrap();
            assert!(
                state.node_held,
                "gp106_publish_facts_locked called without nv_rs_rmapi_node_lock"
            );
            if !state.listed_gpus.contains(&gpu_id) {
                return Err(-19);
            }
        }
        publish()?;
        let mut state = LOCKS.lock().unwrap();
        assert!(state.node_held);
        state.published_facts.insert(gpu_id, usable_bytes);
        Ok(())
    }
}

mod gpu {
    use super::*;
    pub enum RegMode {
        Prepare,
        Upload(core::cell::RefCell<pramin::Memory>),
        /// The GP106 BAR2 bring-up: BAR0 registers and the PRAMIN window of the
        /// shared model, BAR2 through the aperture FFI.
        Bar2,
        /// The SEC2 HS run and its BAR2 retirement; the register model lives in
        /// the test-side `RUN_BUS` slot.
        Run,
    }
    pub struct GpuLease {
        pub pci: *mut c_void,
        pub reads: core::cell::Cell<usize>,
        pub mode: RegMode,
    }
    pub struct Guard<'a>(&'a GpuLease);
    pub type LockedGpuRegisters<'a> = Guard<'a>;
    impl Guard<'_> {
        pub fn pci_token(&self) -> *mut c_void {
            self.0.pci_token()
        }
    }
    impl Drop for Guard<'_> {
        fn drop(&mut self) {
            let mut state = LOCKS.lock().unwrap();
            assert!(state.reg_held);
            state.reg_held = false;
            state.trace.push("reg_unlock");
        }
    }
    impl GpuLease {
        pub fn for_prepare(pci: *mut c_void) -> Self {
            Self {
                pci,
                reads: core::cell::Cell::new(0),
                mode: RegMode::Prepare,
            }
        }
        pub fn for_upload(pci: *mut c_void, memory: pramin::Memory) -> Self {
            Self {
                pci,
                reads: core::cell::Cell::new(0),
                mode: RegMode::Upload(core::cell::RefCell::new(memory)),
            }
        }
        pub fn for_run(pci: *mut c_void) -> Self {
            Self {
                pci,
                reads: core::cell::Cell::new(0),
                mode: RegMode::Run,
            }
        }
        pub fn for_bar2(pci: *mut c_void) -> Self {
            Self {
                pci,
                reads: core::cell::Cell::new(0),
                mode: RegMode::Bar2,
            }
        }
        pub fn try_clone(&self) -> Result<Self, i32> {
            Ok(Self {
                pci: self.pci,
                reads: core::cell::Cell::new(0),
                mode: RegMode::Prepare,
            })
        }
        pub fn pci_token(&self) -> *mut c_void {
            self.pci
        }
        pub unsafe fn lock_register_io(&self) -> Result<Guard<'_>, i32> {
            let mut state = LOCKS.lock().unwrap();
            assert!(!state.reg_held, "recursive lock_register_io");
            state.reg_held = true;
            state.trace.push("reg_lock");
            Ok(Guard(self))
        }
    }
    impl nv_rs_core::gpu::registers::RegisterIo for Guard<'_> {
        fn read32(&mut self, address: u32) -> Result<u32, NvStatus> {
            match &self.0.mode {
                RegMode::Prepare => {
                    let index = self.0.reads.get();
                    self.0.reads.set(index + 1);
                    assert_eq!(
                        (index, address),
                        [
                            (0, 0x10ac08),
                            (1, 0x10ac08),
                            (2, 0x10ac08),
                            (3, 0x10a108),
                            (4, 0x87108)
                        ][index]
                    );
                    Ok(if index == 0 {
                        0
                    } else if index < 3 {
                        1 << 20
                    } else {
                        0x20000
                    })
                }
                RegMode::Upload(mem) => mem.borrow_mut().read32(address),
                RegMode::Run => with_run_bus(|bus| bus.read32(address)).unwrap(),
                RegMode::Bar2 => {
                    let world = BAR2.lock().unwrap();
                    Ok(match address {
                        0x1700 => world.registers.get(&0x1700).copied().unwrap_or(0),
                        0x1710 => 0,
                        0x1714 => world.registers.get(&0x1714).copied().unwrap_or(0),
                        0x70000 => 0,
                        0x10_0c80 => 0x20_8001,
                        0x70_0000..=0x7f_ffff => {
                            let address = world.window() + u64::from(address - 0x70_0000);
                            world.pramin.get(&address).copied().unwrap_or(0)
                        }
                        other => panic!("unexpected BAR0 read {other:x}"),
                    })
                }
            }
        }
        fn write32(&mut self, address: u32, value: u32) -> Result<(), NvStatus> {
            match &self.0.mode {
                RegMode::Prepare => panic!("unexpected GPU write"),
                RegMode::Upload(mem) => mem.borrow_mut().write32(address, value),
                RegMode::Run => with_run_bus(|bus| bus.write32(address, value)).unwrap(),
                RegMode::Bar2 => {
                    let mut world = BAR2.lock().unwrap();
                    if world.fail_on_register == Some(address) {
                        return Err(NvStatus(0xffff));
                    }
                    match address {
                        0x1700 | 0x1714 | 0x70000 | 0x10_0cb8 | 0x10_0cec | 0x10_0cbc => {
                            world.registers.insert(address, value);
                        }
                        0x70_0000..=0x7f_ffff => {
                            let address = world.window() + u64::from(address - 0x70_0000);
                            world.pramin.insert(address, value);
                        }
                        other => panic!("unexpected BAR0 write {other:x}"),
                    }
                    Ok(())
                }
            }
        }
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn nv_rs_bringup_note(pci: *mut c_void, code: u32, value: u32) {
    assert_eq!(pci as usize, primary_pci());
    assert_eq!(code, 0x4c47_000b);
    NOTES.lock().unwrap().push((code, value));
}

#[unsafe(no_mangle)]
unsafe extern "C" fn nv_rs_clock_store_alloc(bytes: usize) -> *mut c_void {
    let layout = Layout::from_size_align(bytes.max(1), 16).unwrap();
    let pointer = unsafe { alloc_zeroed(layout) };
    assert!(!pointer.is_null());
    STORAGE.lock().unwrap().insert(pointer as usize, layout);
    pointer.cast()
}
#[unsafe(no_mangle)]
unsafe extern "C" fn nv_rs_clock_store_free(pointer: *mut c_void) -> i32 {
    let layout = STORAGE.lock().unwrap().remove(&(pointer as usize)).unwrap();
    unsafe { dealloc(pointer.cast(), layout) };
    0
}
#[unsafe(no_mangle)]
unsafe extern "C" fn nv_rs_firmware_request(
    _: *mut c_void,
    name: *const u8,
    data: *mut *const u8,
    size: *mut usize,
    handle: *mut *mut c_void,
) -> i32 {
    assert_eq!(
        unsafe { std::ffi::CStr::from_ptr(name.cast()) }.to_bytes(),
        b"nvidia-rs/580.178.04/gp106-acr.fw"
    );
    let mut state = FIRMWARE.lock().unwrap();
    state.2 += 1;
    if state.1 != 0 {
        return state.1;
    }
    unsafe {
        data.write(state.0.as_ptr());
        size.write(state.0.len());
        handle.write(42usize as *mut c_void);
    }
    0
}
#[unsafe(no_mangle)]
unsafe extern "C" fn nv_rs_firmware_release(handle: *mut c_void) {
    assert_eq!(handle as usize, 42);
    FIRMWARE.lock().unwrap().3 += 1;
}

fn cpu_image() -> gp106_acr_resources::CpuImage {
    let metadata =
        firmware_pack::Storage::zeroed(core::mem::size_of::<gp106_acr_resources::WprMetadata>())
            .unwrap();
    let value = unsafe {
        &mut *metadata
            .pointer
            .cast::<gp106_acr_resources::WprMetadata>()
            .as_ptr()
    };
    value.request =
        nv_rs_core::gpu::lsf_entry::AllocationRequest::for_lsf(0x82000, false, false, false)
            .unwrap();
    value.inputs = nv_rs_core::gpu::gp106_wpr::Inputs {
        region_base: 0,
        debug_word: 0,
        pmu_hwcfg: 0x20000,
        sec2_hwcfg: 0x20000,
    };
    gp106_acr_resources::CpuImage {
        image: firmware_pack::Storage::zeroed(0x4300).unwrap(),
        loader: firmware_pack::Storage::zeroed(0x300).unwrap(),
        wpr: firmware_pack::Storage::zeroed(0xa0000).unwrap(),
        wpr_metadata: metadata,
        sec2: firmware_pack::Storage::zeroed(nv_rs_core::mmu::gp106_sec2::STORAGE_BYTES).unwrap(),
        layout: nv_rs_core::gpu::nvdec_hs_run::Layout([
            0, 0x100, 0x2b00, 0x1000, 1, 0x100, 0x2a00, 0x100, 0,
        ]),
        image_bytes: 0x4300,
        loader_entry: 0xfd,
        loader_bytes: 0x200,
    }
}

fn firmware_loader_lifecycle() {
    let bytes = std::fs::read("target/firmware/nvidia-rs/580.178.04/gp106-acr.fw").unwrap();
    FIRMWARE.lock().unwrap().0 = bytes.clone();
    FIRMWARE.lock().unwrap().1 = 0;
    let before_releases = FIRMWARE.lock().unwrap().3;
    {
        let pack =
            unsafe { firmware_pack::LoadedPack::request_gp106_acr(1usize as *mut c_void) }.unwrap();
        assert_eq!(pack.pack().unwrap().len(), 14);
    }
    assert_eq!(FIRMWARE.lock().unwrap().3, before_releases + 1);
    FIRMWARE.lock().unwrap().0[0] = 0;
    assert!(matches!(
        unsafe { firmware_pack::LoadedPack::request_gp106_acr(1usize as *mut c_void) },
        Err(firmware_pack::Error::Format(_))
    ));
    assert_eq!(FIRMWARE.lock().unwrap().3, before_releases + 2);
    FIRMWARE.lock().unwrap().0 = bytes[..bytes.len() - 1].to_vec();
    assert!(matches!(
        unsafe { firmware_pack::LoadedPack::request_gp106_acr(1usize as *mut c_void) },
        Err(firmware_pack::Error::Format(_))
    ));
    FIRMWARE.lock().unwrap().0 = bytes;
    // Structurally valid pack with the SEC2 loader header's selector changed.
    FIRMWARE.lock().unwrap().0[48 + 64 * 7 + 8] = 0x13;
    assert!(matches!(
        unsafe { firmware_pack::LoadedPack::request_gp106_acr(1usize as *mut c_void) },
        Err(firmware_pack::Error::Format(
            nv_rs_core::gpu::firmware_pack::Error::Gp106Descriptor(0x1153d78)
        ))
    ));
    assert_eq!(FIRMWARE.lock().unwrap().3, before_releases + 4);
    FIRMWARE.lock().unwrap().1 = -2;
    assert!(matches!(
        unsafe { firmware_pack::LoadedPack::request_gp106_acr(1usize as *mut c_void) },
        Err(firmware_pack::Error::Request(-2))
    ));
    assert_eq!(FIRMWARE.lock().unwrap().3, before_releases + 4);
}

struct Card {
    wpr: u32,
    vpr: u32,
}
impl Registers for Card {
    fn read32(&mut self, register: u32) -> Result<u32, NvStatus> {
        Ok(match register {
            0x100ce0 => 0x6a,
            0x12006c => 6,
            0x100cd0 => self.vpr,
            0x100cd4 => match self.wpr {
                2 => ((0x40000000u64 >> 12) as u32) << 4 | 2,
                3 => (((0x42000000u64 - 0x20000) >> 12) as u32) << 4 | 3,
                4 => ((0x17ff00000u64 >> 12) as u32) << 4 | 4,
                5 => (((0x180000000u64 - 0x20000) >> 12) as u32) << 4 | 5,
                selector => selector,
            },
            other => panic!("unexpected register {other:x}"),
        })
    }
    fn write32(&mut self, register: u32, value: u32) -> Result<(), NvStatus> {
        match register {
            0x100cd0 => self.vpr = value,
            0x100cd4 => self.wpr = value,
            other => panic!("unexpected write {other:x}"),
        }
        Ok(())
    }
}
fn facts() -> vram::Discovered {
    let mut card = Card { wpr: 7, vpr: 0 };
    let facts = vram::Probe::new().discover(&mut card).unwrap();
    assert_eq!((card.wpr, card.vpr), (7, 0));
    facts
}

fn sec2_allocation_failures() {
    for available in 0..6 {
        let mut heap = nv_rs_core::mmu::gp106_bootstrap::Heap::empty();
        heap.initialize(facts()).unwrap();
        let image = heap.allocate(0x4300, 0x100).unwrap();
        let mut sizes: Vec<_> = heap.free_ranges().iter().map(|&(a, b)| b - a).collect();
        sizes.sort_by(|a, b| b.cmp(a));
        let mut held = Vec::new();
        let last = sizes.len() - 1;
        for (index, bytes) in sizes.into_iter().enumerate() {
            let bytes = bytes - if index == last { available * 4096 } else { 0 };
            if bytes != 0 {
                held.push(heap.allocate(bytes, 4096).unwrap());
            }
        }
        let before = heap.free_ranges().to_vec();
        let cpu = cpu_image();
        let metadata = unsafe {
            &mut *cpu
                .wpr_metadata
                .pointer
                .cast::<gp106_acr_resources::WprMetadata>()
                .as_ptr()
        };
        assert_eq!(
            gp106_acr_resources::prepare_sec2(&cpu, metadata, &mut heap, &image),
            Err(-12)
        );
        assert!(metadata.sec2_mapping.is_none());
        assert!(metadata.sec2_pages.iter().all(Option::is_none));
        assert_eq!(heap.free_ranges(), before);
        drop(cpu);
        assert!(STORAGE.lock().unwrap().is_empty());
    }
}

#[test]
fn gp106_production_pool_preserves_owner_and_does_not_start_graphics() {
    firmware_loader_lifecycle();
    sec2_allocation_failures();
    let mut pool = Box::new(gp106_owner::Pool::new());
    for id in 0..8 {
        let pci = (id as usize + 1) as *mut c_void;
        pool.prepare_memory(id, pci, facts()).unwrap();
        assert!(pool.memory_ready(id, pci));
    }
    assert_eq!(
        pool.prepare_memory(9, 10usize as *mut c_void, facts()),
        Err(-28)
    );
    assert_eq!(
        pool.prepare_memory(0, 1usize as *mut c_void, facts()),
        Err(-16)
    );
    assert!(!pool.acr_prepared(0, 1usize as *mut c_void));
    let pack_bytes = std::fs::read("target/firmware/nvidia-rs/580.178.04/gp106-acr.fw").unwrap();
    let pack = nv_rs_core::gpu::firmware_pack::Pack::parse(&pack_bytes).unwrap();
    let mut workspace = Box::new(nv_rs_core::gpu::firmware_unpack::Workspace::new());
    let mut scratch = vec![0; nv_rs_core::gpu::gp106_wpr::scratch_bytes(&pack).unwrap()];
    assert_eq!(
        pool.prepare_acr(
            0,
            9usize as *mut c_void,
            cpu_image(),
            &pack,
            &mut workspace,
            &mut scratch
        ),
        Err(-19)
    );
    assert!(STORAGE.lock().unwrap().is_empty());
    // A composition failure occurs after all three VRAM reservations. None
    // may survive, and CPU resources must be dropped before a retry.
    let probe = pool
        .allocate_memory(0, 1usize as *mut c_void, 0xa0000, 0x20000)
        .unwrap();
    let before = probe.address();
    pool.release_memory(0, 1usize as *mut c_void, probe)
        .unwrap_or_else(|_| panic!("release"));
    assert_eq!(
        pool.prepare_acr(
            0,
            1usize as *mut c_void,
            cpu_image(),
            &pack,
            &mut workspace,
            &mut []
        ),
        Err(-22)
    );
    assert!(!pool.acr_prepared(0, 1usize as *mut c_void));
    assert!(STORAGE.lock().unwrap().is_empty());
    let probe = pool
        .allocate_memory(0, 1usize as *mut c_void, 0xa0000, 0x20000)
        .unwrap();
    assert_eq!(probe.address(), before);
    pool.release_memory(0, 1usize as *mut c_void, probe)
        .unwrap_or_else(|_| panic!("release"));
    // Reject a DMA range outside the HS image after all six SEC2 allocations;
    // both the partial SEC2 state and the three image/WPR reservations unwind.
    let mut malformed = cpu_image();
    malformed.layout = nv_rs_core::gpu::nvdec_hs_run::Layout([u32::MAX; 9]);
    assert_eq!(
        pool.prepare_acr(
            0,
            1usize as *mut c_void,
            malformed,
            &pack,
            &mut workspace,
            &mut scratch
        ),
        Err(-22)
    );
    assert!(!pool.acr_prepared(0, 1usize as *mut c_void));
    assert!(STORAGE.lock().unwrap().is_empty());
    let probe = pool
        .allocate_memory(0, 1usize as *mut c_void, 0xa0000, 0x20000)
        .unwrap();
    assert_eq!(probe.address(), before);
    pool.release_memory(0, 1usize as *mut c_void, probe)
        .unwrap_or_else(|_| panic!("release"));
    let cpu = {
        let mut temp = cpu_image();
        let expected = std::fs::read("target/gp106-acr/image-1.bin").unwrap();
        let loader = std::fs::read("target/gp106-acr/loader-code.bin").unwrap();
        assert_eq!(
            expected.len(),
            temp.image_bytes as usize,
            "image-1.bin must be exactly the decoded image the owner copies"
        );
        assert!(
            loader.len() >= temp.loader_bytes as usize,
            "loader-code.bin must hold every byte the owner copies"
        );
        unsafe {
            core::ptr::copy_nonoverlapping(
                expected.as_ptr(),
                temp.image.pointer.as_ptr().cast(),
                expected.len(),
            );
            core::ptr::copy_nonoverlapping(
                loader.as_ptr(),
                temp.loader.pointer.as_ptr().cast(),
                temp.loader_bytes as usize,
            );
        }
        let meta = unsafe {
            &mut *temp
                .wpr_metadata
                .pointer
                .cast::<gp106_acr_resources::WprMetadata>()
                .as_ptr()
        };
        meta.inputs.debug_word = 1 << 20;
        meta.upload_window = nv_rs_core::mmu::pramin::Window::new();
        let prep_lease = gpu::GpuLease::for_prepare(1usize as *mut c_void);
        let mut prep_guard = unsafe { prep_lease.lock_register_io() }.unwrap();
        temp.layout = nv_rs_core::gpu::gp106_acr::prepare(
            &mut prep_guard,
            &pack,
            &mut workspace,
            &mut vec![0; nv_rs_core::gpu::gp106_acr::scratch_bytes(&pack).unwrap()],
        )
        .unwrap()
        .unwrap()
        .layout;
        drop(prep_guard);
        temp
    };
    pool.prepare_acr(
        0,
        1usize as *mut c_void,
        cpu,
        &pack,
        &mut workspace,
        &mut scratch,
    )
    .unwrap();
    assert!(pool.acr_prepared(0, 1usize as *mut c_void));
    assert_eq!(
        pool.prepare_acr(
            0,
            1usize as *mut c_void,
            cpu_image(),
            &pack,
            &mut workspace,
            &mut scratch
        ),
        Err(-16)
    );
    assert_eq!(STORAGE.lock().unwrap().len(), 5);
    let image = pool.acr_resources(0, 1usize as *mut c_void).unwrap();
    let reserved = (image.allocation.address(), image.allocation.bytes());
    let mut ranges = vec![reserved];
    let sec2 = image.cpu.wpr_meta().sec2_mapping.unwrap();
    for (index, allocation) in image.cpu.wpr_meta().sec2_pages.iter().enumerate() {
        let allocation = allocation.as_ref().unwrap();
        assert_eq!(allocation.address(), sec2.address(index));
        assert_eq!(allocation.bytes(), 0x1000);
        ranges.push((allocation.address(), allocation.bytes()));
    }
    let mut expected_pages = vec![0; nv_rs_core::mmu::gp106_sec2::STORAGE_BYTES];
    sec2.prepare(&mut expected_pages).unwrap();
    assert_eq!(
        unsafe {
            core::slice::from_raw_parts(
                image.cpu.sec2.pointer.as_ptr().cast::<u8>(),
                expected_pages.len(),
            )
        },
        expected_pages
    );
    for allocation in [
        image.cpu.wpr_meta().primary.as_ref().unwrap(),
        image.cpu.wpr_meta().shadow.as_ref().unwrap(),
    ] {
        assert_eq!(allocation.address() & 0x1ffff, 0);
        assert_eq!(allocation.bytes(), 0xa0000);
        ranges.push((allocation.address(), allocation.bytes()));
    }
    for (i, (start, bytes)) in ranges.iter().enumerate() {
        for (other, size) in &ranges[..i] {
            assert!(start + bytes <= *other || other + size <= *start);
        }
    }
    assert_eq!(
        image.cpu.wpr_meta().inputs.region_base,
        image.cpu.wpr_meta().primary.as_ref().unwrap().address()
    );
    let composed = &image.cpu.wpr_meta().composed;
    assert_eq!((composed.total_bytes, composed.count), (0x82000, 2));
    let mut expected_wpr = vec![0; 0x82000];
    let mut expected_meta = nv_rs_core::gpu::wpr_blob::Composed::EMPTY;
    nv_rs_core::gpu::gp106_wpr::compose_into(
        &pack,
        &image.cpu.wpr_meta().inputs,
        &mut workspace,
        &mut scratch,
        &mut expected_wpr,
        &mut expected_meta,
    )
    .unwrap();
    assert_eq!(
        unsafe {
            core::slice::from_raw_parts(image.cpu.wpr.pointer.as_ptr().cast::<u8>(), 0x82000)
        },
        expected_wpr
    );
    assert_eq!(composed, &expected_meta);
    let mut expected = std::fs::read("target/gp106-acr/image-1.bin").unwrap();
    nv_rs_core::gpu::gp106_acr::patch_wpr(
        &mut expected,
        image.cpu.layout,
        nv_rs_core::gpu::gp106_acr::WprRegion {
            primary: image.cpu.wpr_meta().primary.as_ref().unwrap().address(),
            shadow: image.cpu.wpr_meta().shadow.as_ref().unwrap().address(),
            bytes: image.cpu.wpr_meta().request.allocation_bytes,
            attributes: image.cpu.wpr_meta().request.attributes,
        },
    )
    .unwrap();
    let retained = unsafe {
        core::slice::from_raw_parts(
            image.cpu.image.pointer.as_ptr().cast::<u8>(),
            image.cpu.image_bytes as usize,
        )
    };
    assert_eq!(retained, expected);
    let expected = std::fs::read("target/gp106-acr/loader-code.bin").unwrap();
    let retained = unsafe {
        core::slice::from_raw_parts(
            image.cpu.loader.pointer.as_ptr().cast::<u8>(),
            image.cpu.loader_bytes as usize,
        )
    };
    assert_eq!(retained, &expected[..image.cpu.loader_bytes as usize]);
    assert!(reserved.1 >= u64::from(image.cpu.image_bytes));
    assert_eq!(
        (image.cpu.loader_entry, image.cpu.loader_bytes),
        (0xfd, 0x200)
    );
    struct LoaderBus(Vec<(u32, u32)>);
    impl RegisterIo for LoaderBus {
        fn read32(&mut self, address: u32) -> Result<u32, NvStatus> {
            assert_eq!(address, 0x87108);
            Ok(0x100)
        }
        fn write32(&mut self, address: u32, value: u32) -> Result<(), NvStatus> {
            self.0.push((address, value));
            Ok(())
        }
    }
    assert!(image.cpu.sec2_loader(127).is_err());
    let mut bus = LoaderBus(Vec::new());
    image
        .cpu
        .sec2_loader(128)
        .unwrap()
        .load(&mut bus, &image.cpu.wpr_meta().dma_descriptor)
        .unwrap();
    let imem: Vec<_> = bus
        .0
        .iter()
        .filter(|&&(address, _)| address == 0x87184)
        .map(|&(_, word)| word)
        .collect();
    let expected_words: Vec<_> = expected[..0x200]
        .chunks_exact(4)
        .map(|bytes| u32::from_le_bytes(bytes.try_into().unwrap()))
        .collect();
    assert_eq!(imem, expected_words);
    assert_eq!(bus.0.last(), Some(&(0x87104, 0xfd00)));
    assert!(!bus
        .0
        .iter()
        .any(|&(address, _)| [0x87100, 0x87130].contains(&address)));
    let primary = image.cpu.wpr_meta().primary.as_ref().unwrap().address();
    let shadow = image.cpu.wpr_meta().shadow.as_ref().unwrap().address();
    let image_bytes = image.cpu.image_bytes as usize;
    let expected_hs = unsafe {
        core::slice::from_raw_parts(image.cpu.image.pointer.as_ptr().cast::<u8>(), image_bytes)
    }
    .to_vec();
    let mut memory = pramin::Memory::new();
    assert_eq!(
        pool.upload_acr(0, 9usize as *mut c_void, &mut memory),
        Err(-19)
    );
    assert_eq!(memory.calls, 0);
    memory.registers.insert(0x22704, 0x80000003); // valid GR record, no SEC2
    assert_eq!(
        pool.upload_acr(0, 1usize as *mut c_void, &mut memory),
        Err(-22)
    );
    assert!(pool
        .acr_resources(0, 1usize as *mut c_void)
        .unwrap()
        .cpu
        .wpr_meta()
        .sec2_engine
        .is_none());
    assert!(memory.words.is_empty());
    memory.registers.insert(0x22704, 0x80000037);
    memory.calls = 0;
    memory.fail_at = Some(12);
    assert_eq!(
        pool.upload_acr(0, 1usize as *mut c_void, &mut memory),
        Err(-5)
    );
    assert_eq!(memory.raw, 0xa0000020);
    assert!(
        !pool
            .acr_resources(0, 1usize as *mut c_void)
            .unwrap()
            .cpu
            .wpr_meta()
            .uploaded
    );
    memory.fail_at = None;
    pool.upload_acr(0, 1usize as *mut c_void, &mut memory)
        .unwrap();
    let engine = pool
        .acr_resources(0, 1usize as *mut c_void)
        .unwrap()
        .cpu
        .wpr_meta()
        .sec2_engine
        .unwrap();
    assert_eq!(
        (engine.mc_engine, engine.enable_mask, engine.reset_bit),
        (0x2f, 1 << 14, 14)
    );
    let calls = memory.calls;
    pool.upload_acr(0, 1usize as *mut c_void, &mut memory)
        .unwrap();
    assert_eq!(memory.calls, calls);
    assert_eq!(memory.raw, 0xa0000020);
    assert_eq!(memory.bytes(primary, expected_wpr.len()), expected_wpr);
    assert_eq!(
        memory.bytes(primary, 0xa0000),
        memory.bytes(shadow, 0xa0000)
    );
    assert_eq!(
        memory.bytes(shadow + 0x82000, 4),
        0xdecafbadu32.to_le_bytes()
    );
    assert_eq!(memory.bytes(reserved.0, image_bytes), expected_hs);
    for index in 0..nv_rs_core::mmu::gp106_sec2::PAGES {
        assert_eq!(
            memory.bytes(sec2.address(index), 4096),
            expected_pages[index * 4096..(index + 1) * 4096]
        );
    }
    assert!(
        pool.acr_resources(0, 1usize as *mut c_void)
            .unwrap()
            .cpu
            .wpr_meta()
            .uploaded
    );
    let first = pool
        .allocate_memory(0, 1usize as *mut c_void, 0xe0000, 0x20000)
        .unwrap();
    assert!(first.address() + first.bytes() <= 0x17ff00000);
    let second = pool
        .allocate_memory(0, 1usize as *mut c_void, 0x1000, 0x1000)
        .unwrap();
    assert!(
        second.address() + second.bytes() <= first.address()
            || first.address() + first.bytes() <= second.address()
    );
    for allocation in [&first, &second] {
        for (start, bytes) in ranges.iter() {
            assert!(
                allocation.address() + allocation.bytes() <= *start
                    || start + bytes <= allocation.address()
            );
        }
    }
    let (error, second) = pool
        .release_memory(1, 2usize as *mut c_void, second)
        .err()
        .unwrap();
    assert_eq!(error, nv_rs_core::mmu::placement::Error::Foreign);
    pool.release_memory(0, 1usize as *mut c_void, second)
        .unwrap_or_else(|_| panic!("release"));
    pool.release_memory(0, 1usize as *mut c_void, first)
        .unwrap_or_else(|_| panic!("release"));
    let retired = pool
        .allocate_memory(0, 1usize as *mut c_void, 0x1000, 0x1000)
        .unwrap();
    pool.deactivate_gpu(0);
    assert!(STORAGE.lock().unwrap().is_empty());
    assert!(!pool.acr_prepared(0, 1usize as *mut c_void));
    assert!(!pool.memory_ready(0, 1usize as *mut c_void));
    pool.prepare_memory(0, 1usize as *mut c_void, facts())
        .unwrap();
    let (error, _) = pool
        .release_memory(0, 1usize as *mut c_void, retired)
        .err()
        .unwrap();
    assert_eq!(error, nv_rs_core::mmu::placement::Error::Foreign);
    pool.deactivate_all();
    for id in 0..8 {
        assert!(!pool.memory_ready(id, (id as usize + 1) as *mut c_void));
    }
}

#[test]
fn gp106_locked_owner_enforces_node_lock_order_and_removal_safety() {
    {
        let mut state = LOCKS.lock().unwrap();
        state.listed_gpus.clear();
        state.published_facts.clear();
        state.trace.clear();
    }
    NOTES.lock().unwrap().clear();
    let pci = 1usize as *mut c_void;

    // Concurrent GPU removal: unlisted GPU must fail -ENODEV without reserving a slot.
    assert_eq!(
        unsafe { gp106_owner::prepare_memory(pci, facts()) },
        Err(-19)
    );
    assert!(!unsafe { gp106_owner::memory_ready(pci) });
    assert!(LOCKS.lock().unwrap().published_facts.is_empty());

    // Register GPU 0 on the RM API node, then publish bootstrap memory atomically under lock.
    LOCKS.lock().unwrap().listed_gpus.insert(0);
    unsafe { gp106_owner::prepare_memory(pci, facts()) }.unwrap();
    assert!(unsafe { gp106_owner::memory_ready(pci) });
    assert_eq!(
        LOCKS.lock().unwrap().published_facts.get(&0),
        Some(&(6 << 30))
    );

    // Production gp106_bringup::prepare handles firmware failure without touching registers.
    FIRMWARE.lock().unwrap().1 = -2;
    let prep_lease = gpu::GpuLease::for_prepare(pci);
    assert_eq!(gp106_bringup::prepare(&prep_lease), Err(-2));
    assert_eq!(prep_lease.reads.get(), 0);
    assert!(STORAGE.lock().unwrap().is_empty());

    // Production gp106_bringup::prepare succeeds, records note, and reuses on second call.
    FIRMWARE.lock().unwrap().0 =
        std::fs::read("target/firmware/nvidia-rs/580.178.04/gp106-acr.fw").unwrap();
    FIRMWARE.lock().unwrap().1 = 0;
    gp106_bringup::prepare(&prep_lease).unwrap();
    assert_eq!(prep_lease.reads.get(), 5);
    let requests = FIRMWARE.lock().unwrap().2;
    gp106_bringup::prepare(&prep_lease).unwrap();
    assert_eq!(FIRMWARE.lock().unwrap().2, requests);
    assert_eq!(prep_lease.reads.get(), 5);
    assert_eq!(NOTES.lock().unwrap().as_slice(), &[(0x4c47_000b, 0x4300)]);
    assert!(unsafe { gp106_owner::acr_prepared(pci) });

    // Production gp106_bringup::upload MUST acquire nv_rs_rmapi_node_lock BEFORE
    // lease.lock_register_io() and release in LIFO order.
    LOCKS.lock().unwrap().trace.clear();
    let mut mem = pramin::Memory::new();
    mem.registers.insert(0x22704, 0x80000037);
    let upload_lease = gpu::GpuLease::for_upload(pci, mem);
    gp106_bringup::upload(&upload_lease).unwrap();
    assert_eq!(
        LOCKS.lock().unwrap().trace.as_slice(),
        &["node_lock", "reg_lock", "reg_unlock", "node_unlock"]
    );
    let uploaded =
        unsafe { gp106_owner::with_acr(pci, |owner| owner.cpu.wpr_meta().uploaded) }.unwrap();
    assert!(uploaded);

    // Locked removal hook retires the idle owner and releases all CPU storage.
    unsafe {
        nv_rs_rmapi_node_lock();
        gp106_owner::deactivate_gpu_locked(0);
        nv_rs_rmapi_node_unlock();
    }
    assert!(!unsafe { gp106_owner::memory_ready(pci) });
    assert!(!unsafe { gp106_owner::acr_prepared(pci) });
    assert!(STORAGE.lock().unwrap().is_empty());
}

/// Selector restores are kept per device instance under the node lock, so a new
/// card on the same BDF cannot inherit one and a full table refuses the
/// reservation instead of dropping it silently.
#[test]
fn gp106_vram_selector_slots_are_per_device_and_refused_when_full() {
    let tokens: Vec<*mut c_void> = (200..216).map(|n| n as *mut c_void).collect();
    let mut slots = Vec::new();
    for &pci in &tokens {
        let (slot, owed) = unsafe { gp106_owner::begin_vram_selector(pci) }.unwrap();
        assert_eq!(owed, (None, None));
        slots.push(slot);
    }
    // Every slot is in flight: the next device is refused before it can switch
    // a selector.
    assert_eq!(
        unsafe { gp106_owner::begin_vram_selector(300usize as *mut c_void) },
        Err(-28)
    );
    // A concurrent discovery on a device whose slot is already in flight is
    // refused instead of sharing the slot or clearing a pending drop.
    assert_eq!(
        unsafe { gp106_owner::begin_vram_selector(tokens[5]) },
        Err(-16)
    );
    // A restore that could not be finished stays owed on that same slot.
    unsafe { gp106_owner::finish_vram_selector(slots[3], tokens[3], (Some(7), Some(2))) };
    let (reused, owed) = unsafe { gp106_owner::begin_vram_selector(tokens[3]) }.unwrap();
    assert_eq!(reused, slots[3]);
    assert_eq!(owed, (Some(7), Some(2)));
    // Settling them frees the slots for a new device.
    for (slot, &pci) in slots.iter().zip(tokens.iter()) {
        unsafe { gp106_owner::finish_vram_selector(*slot, pci, (None, None)) };
    }
    let (free, _) = unsafe { gp106_owner::begin_vram_selector(300usize as *mut c_void) }.unwrap();
    unsafe { gp106_owner::finish_vram_selector(free, 300usize as *mut c_void, (None, None)) };
}

/// A removal that runs while a discovery is in flight must not hand that slot to
/// another device, and the discovery frees it when it finishes.
#[test]
fn gp106_vram_selector_removal_keeps_an_in_flight_slot_until_it_finishes() {
    // The fixture's identity map keeps `pci == 1` for gpu 0.
    let removed = 1usize as *mut c_void;
    let other = 2usize as *mut c_void;
    let (slot, _) = unsafe { gp106_owner::begin_vram_selector(removed) }.unwrap();
    // Removal arrives while that discovery holds the slot.
    unsafe {
        nv_rs_rmapi_node_lock();
        gp106_owner::deactivate_gpu_locked(0);
        nv_rs_rmapi_node_unlock();
    }
    // A different device is given its own slot, not the in-flight one.
    let (next, owed) = unsafe { gp106_owner::begin_vram_selector(other) }.unwrap();
    assert_ne!(next, slot);
    assert_eq!(owed, (None, None));
    // The in-flight attempt finishes: its restore is dropped, not replayed.
    unsafe { gp106_owner::finish_vram_selector(slot, removed, (Some(7), None)) };
    let (freed, owed) = unsafe { gp106_owner::begin_vram_selector(removed) }.unwrap();
    assert_eq!(freed, slot);
    assert_eq!(owed, (None, None));
    unsafe { gp106_owner::finish_vram_selector(freed, removed, (None, None)) };
    // A restore recorded before the removal is cleared outright.
    unsafe { gp106_owner::finish_vram_selector(next, other, (Some(3), None)) };
    let (held, owed) = unsafe { gp106_owner::begin_vram_selector(other) }.unwrap();
    assert_eq!(held, next);
    assert_eq!(owed, (Some(3), None));
    unsafe { gp106_owner::finish_vram_selector(held, other, (Some(3), None)) };
    unsafe {
        nv_rs_rmapi_node_lock();
        gp106_owner::deactivate_gpu_locked(1);
        nv_rs_rmapi_node_unlock();
    }
    let (cleared, owed) = unsafe { gp106_owner::begin_vram_selector(other) }.unwrap();
    assert_eq!(owed, (None, None), "a removed device owes nothing");
    unsafe { gp106_owner::finish_vram_selector(cleared, other, (None, None)) };
    assert!(STORAGE.lock().unwrap().is_empty());
}

/// A slot whose retirement failed keeps its PCI token; a replacement device on
/// the same BDF (same `gpu_id`, new token) must still be admitted, while the
/// retained slot keeps blocking only its own device.
#[test]
fn gp106_owner_retained_slot_does_not_block_a_new_token_for_the_same_bdf() {
    let retained = 1usize as *mut c_void;
    chain(true);
    assert_eq!(
        unsafe { gp106_owner::bar2_state(retained) },
        Some(nv_rs_core::mmu::gp106_bar2_tables::State::Bound)
    );
    // The bound BAR2 space cannot be retired here, so removal retains the slot.
    unsafe {
        nv_rs_rmapi_node_lock();
        gp106_owner::deactivate_gpu_locked(0);
        nv_rs_rmapi_node_unlock();
    }
    assert!(unsafe { gp106_owner::memory_ready(retained) });
    // The same device is still refused: the retained slot is its own owner.
    assert_eq!(
        unsafe { gp106_owner::prepare_memory(retained, facts()) },
        Err(-16)
    );
    // The replacement device reports the same BDF through a new PCI token.
    let replacement = 2usize as *mut c_void;
    PRIMARY_PCI.store(replacement as usize, std::sync::atomic::Ordering::Relaxed);
    assert_eq!(
        unsafe { gp106_owner::prepare_memory(replacement, facts()) },
        Ok(())
    );
    assert!(unsafe { gp106_owner::memory_ready(replacement) });
    assert!(
        unsafe { gp106_owner::memory_ready(retained) },
        "the retained slot is retained, not reused"
    );
    assert_eq!(
        unsafe { gp106_owner::prepare_memory(retained, facts()) },
        Err(-16)
    );
    assert_eq!(
        unsafe { gp106_owner::prepare_memory(replacement, facts()) },
        Err(-16)
    );
    // Retiring the replacement frees its own slot and leaves nothing behind
    // once the retained aperture is gone too.
    PRIMARY_PCI.store(1, std::sync::atomic::Ordering::Relaxed);
    retire(retained);
    assert!(!unsafe { gp106_owner::memory_ready(retained) });
    unsafe {
        nv_rs_rmapi_node_lock();
        gp106_owner::deactivate_gpu_locked(0);
        nv_rs_rmapi_node_unlock();
    }
    assert!(!unsafe { gp106_owner::memory_ready(replacement) });
    assert!(STORAGE.lock().unwrap().is_empty());
}

/// The measured GP106 6 GiB address inputs, at a layout small enough to keep
/// the emulated PRAMIN traffic tiny.
fn bar2_inputs() -> nv_rs_core::mmu::gp106_bar2_tables::Inputs {
    nv_rs_core::mmu::gp106_bar2_tables::Inputs {
        visible_limit: 0x3f_ffff,
        hidden_base: 0x40_0000,
        hidden_limit: 0x50_0fff,
        rm_aperture_limit: 0x3f_ffff,
        default_window: 0x0001_7ff0_0000,
    }
}

#[test]
fn gp106_bar2_lifecycle_maps_clears_and_retires_under_the_node_lock() {
    use nv_rs_core::mmu::gp106_bar2_tables::State;
    {
        let mut state = LOCKS.lock().unwrap();
        state.listed_gpus.clear();
        state.published_facts.clear();
        state.trace.clear();
    }
    NOTES.lock().unwrap().clear();
    scheduling::DELAYS.lock().unwrap().clear();
    Bar2World::reset();
    let pci = 1usize as *mut c_void;

    // Bootstrap memory and the prepared ACR owner this reservation belongs to.
    LOCKS.lock().unwrap().listed_gpus.insert(0);
    unsafe { gp106_owner::prepare_memory(pci, facts()) }.unwrap();
    FIRMWARE.lock().unwrap().0 =
        std::fs::read("target/firmware/nvidia-rs/580.178.04/gp106-acr.fw").unwrap();
    FIRMWARE.lock().unwrap().1 = 0;
    let prepare_lease = gpu::GpuLease::for_prepare(pci);
    gp106_bringup::prepare(&prepare_lease).unwrap();

    // Reserve the plan and its two framebuffer ranges from the same heap.
    let before = unsafe { gp106_owner::bar2_state(pci) };
    assert!(before.is_none());
    unsafe { gp106_bar2::prepare(pci, bar2_inputs()) }.unwrap();
    assert_eq!(
        unsafe { gp106_owner::bar2_state(pci) },
        Some(State::Unmapped)
    );
    // A reservation exists, so the slot may not be retired yet.
    unsafe {
        nv_rs_rmapi_node_lock();
        gp106_owner::deactivate_gpu_locked(0);
        nv_rs_rmapi_node_unlock();
    }
    assert!(
        unsafe { gp106_owner::memory_ready(pci) },
        "a retained BAR2 reservation keeps the slot"
    );

    // Activate: aperture, default window, GPU VA space, commit.
    LOCKS.lock().unwrap().trace.clear();
    let lease = gpu::GpuLease::for_bar2(pci);
    unsafe { gp106_bar2::activate_owned(&lease, 1_000_000) }.unwrap();
    let activated = LOCKS.lock().unwrap().trace.clone();
    assert_eq!(
        activated.as_slice(),
        &["node_lock", "reg_lock", "reg_unlock", "node_unlock"],
        "node lock precedes the register lease"
    );
    assert_eq!(unsafe { gp106_owner::bar2_state(pci) }, Some(State::Bound));
    {
        let world = BAR2.lock().unwrap();
        assert!(world.mapped, "the aperture is mapped");
        assert_eq!(world.mapped_bytes, 0x40_0000, "RM aperture bytes");
        // Commit bound the instance block with a virtual instance descriptor.
        let block = world.registers.get(&0x1714).copied().unwrap();
        assert_eq!(block >> 30, 3, "virtual mode");
        // GP106 binds no bus-flush pointer: no flush page was ever mapped, so
        // the only BAR2 traffic is the page-level self-map and the invalidates.
        assert!(
            !world.events.iter().any(|event| event.0 == "flush-page"),
            "no flush page"
        );
    }

    // Clear sixteen bytes of the page table through the bound space.
    let pages: Vec<u64> = (0..6)
        .map(|_| unsafe { gp106_owner::allocate_memory(pci, 0x1000, 0x1000) })
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
        .iter()
        .map(|allocation| allocation.address())
        .collect();
    let image = unsafe { gp106_owner::allocate_memory(pci, 0x1000, 0x1000) }
        .unwrap()
        .address();
    let mut addresses = [0u64; 6];
    addresses.copy_from_slice(&pages);
    let mapping = nv_rs_core::mmu::gp106_sec2::Mapping::new(addresses, image, 0x1000).unwrap();
    {
        let mut world = BAR2.lock().unwrap();
        assert!(world.bar2.is_empty(), "GP106 commit uses PRAMIN only");
        for offset in (0x2000u32..=0x2018).step_by(4) {
            world.bar2.insert(offset, 0xdead_beef);
        }
    }
    unsafe { gp106_owner::clear_bar2(&lease, 1_000_000, &mapping, 5, 8, 16) }.unwrap();
    {
        let world = BAR2.lock().unwrap();
        // Only bytes 8..24 of the mapped page were zeroed; neighbours stay intact.
        assert_eq!(world.bar2.get(&0x2000), Some(&0xdead_beef));
        assert_eq!(world.bar2.get(&0x2004), Some(&0xdead_beef));
        for offset in [0x2008u32, 0x200c, 0x2010, 0x2014] {
            assert_eq!(world.bar2.get(&offset), Some(&0), "word {offset:x} cleared");
        }
        assert_eq!(world.bar2.get(&0x2018), Some(&0xdead_beef));
        // One-shot clear_bar2 must also scrub its temporary BAR2 PTE back to SPARSE_PTE.
        let pte_words: Vec<(u32, u32)> = world
            .bar2
            .iter()
            .filter(|&(&offset, _)| !(0x2000..0x3000).contains(&offset))
            .map(|(&offset, &value)| (offset, value))
            .collect();
        assert_eq!(
            pte_words.len(),
            2,
            "one 64-bit BAR2 PTE written and unmapped"
        );
        assert_eq!(pte_words[1].0, pte_words[0].0 + 4);
        let pte = u64::from(pte_words[0].1) | (u64::from(pte_words[1].1) << 32);
        assert_eq!(
            pte,
            nv_rs_core::mmu::bar2_setup::SPARSE_PTE,
            "temporary BAR2 PTE scrubbed back to SPARSE_PTE"
        );
    }

    // Teardown: unbind, default window, drop the aperture, release the tokens.
    let free_before = unsafe { gp106_owner::bar2_state(pci) };
    assert_eq!(free_before, Some(State::Bound));
    unsafe { gp106_bar2::teardown_owned(&lease, 1_000_000) }.unwrap();
    // Torn down *and* retired: the reservation no longer exists, so its ranges
    // are back in the heap and nothing can be activated behind the caller.
    assert_eq!(unsafe { gp106_owner::bar2_state(pci) }, None);
    {
        let world = BAR2.lock().unwrap();
        assert!(!world.mapped, "the aperture is gone");
        assert!(
            world.events.iter().any(|event| event.0 == "unmap"),
            "the PCI mapping was dropped"
        );
        // The space is back in physical mode and the window names the default.
        assert_eq!(
            world.registers.get(&0x1714).copied().unwrap() >> 31,
            0,
            "physical mode again"
        );
        assert_eq!(
            world.registers.get(&0x1700).copied().unwrap() & 0x00ff_ffff,
            0x17ff0
        );
    }

    // With the reservation retired the slot retires as before.
    unsafe {
        nv_rs_rmapi_node_lock();
        gp106_owner::deactivate_gpu_locked(0);
        nv_rs_rmapi_node_unlock();
    }
    assert!(
        !unsafe { gp106_owner::memory_ready(pci) },
        "an idle slot is retired"
    );
    assert!(STORAGE.lock().unwrap().is_empty());
}

#[test]
fn gp106_bar2_clear_refuses_an_unbound_space_and_never_touches_pramin() {
    use nv_rs_core::mmu::gp106_bar2_tables::State;
    {
        let mut state = LOCKS.lock().unwrap();
        state.listed_gpus.clear();
        state.published_facts.clear();
        state.trace.clear();
    }
    Bar2World::reset();
    let pci = 1usize as *mut c_void;
    LOCKS.lock().unwrap().listed_gpus.insert(0);
    unsafe { gp106_owner::prepare_memory(pci, facts()) }.unwrap();
    FIRMWARE.lock().unwrap().0 =
        std::fs::read("target/firmware/nvidia-rs/580.178.04/gp106-acr.fw").unwrap();
    FIRMWARE.lock().unwrap().1 = 0;
    gp106_bringup::prepare(&gpu::GpuLease::for_prepare(pci)).unwrap();
    unsafe { gp106_bar2::prepare(pci, bar2_inputs()) }.unwrap();
    let pages: Vec<u64> = (0..6)
        .map(|_| unsafe { gp106_owner::allocate_memory(pci, 0x1000, 0x1000) })
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
        .iter()
        .map(|allocation| allocation.address())
        .collect();
    let image = unsafe { gp106_owner::allocate_memory(pci, 0x1000, 0x1000) }
        .unwrap()
        .address();
    let mut addresses = [0u64; 6];
    addresses.copy_from_slice(&pages);
    let mapping = nv_rs_core::mmu::gp106_sec2::Mapping::new(addresses, image, 0x1000).unwrap();
    let lease = gpu::GpuLease::for_bar2(pci);
    // Reserved but never activated: the clear must fail without any access.
    assert_eq!(
        unsafe { gp106_owner::bar2_state(pci) },
        Some(State::Unmapped)
    );
    assert!(unsafe { gp106_owner::clear_bar2(&lease, 1_000_000, &mapping, 5, 0, 8) }.is_err());
    {
        let world = BAR2.lock().unwrap();
        assert!(!world.mapped);
        assert!(world.bar2.is_empty(), "no BAR2 access");
        assert!(world.pramin.is_empty(), "no PRAMIN access either");
        assert!(
            !world.registers.contains_key(&0x1700),
            "the window register is untouched"
        );
    }
    unsafe { gp106_bar2::teardown_owned(&lease, 1_000_000) }.unwrap();
    unsafe {
        nv_rs_rmapi_node_lock();
        gp106_owner::deactivate_gpu_locked(0);
        nv_rs_rmapi_node_unlock();
    }
}

#[test]
fn gp106_bar2_partial_activate_failure_still_unbinds_on_teardown() {
    use nv_rs_core::mmu::gp106_bar2_tables::State;
    {
        let mut state = LOCKS.lock().unwrap();
        state.listed_gpus.clear();
        state.published_facts.clear();
        state.trace.clear();
    }
    NOTES.lock().unwrap().clear();
    scheduling::DELAYS.lock().unwrap().clear();
    Bar2World::reset();
    let pci = 1usize as *mut c_void;
    LOCKS.lock().unwrap().listed_gpus.insert(0);
    unsafe { gp106_owner::prepare_memory(pci, facts()) }.unwrap();
    FIRMWARE.lock().unwrap().0 =
        std::fs::read("target/firmware/nvidia-rs/580.178.04/gp106-acr.fw").unwrap();
    FIRMWARE.lock().unwrap().1 = 0;
    gp106_bringup::prepare(&gpu::GpuLease::for_prepare(pci)).unwrap();
    unsafe { gp106_bar2::prepare(pci, bar2_inputs()) }.unwrap();

    // Fail commit right at the MMU invalidate write (0x10_0cbc), which runs
    // after bind has already switched 0x1714 into virtual mode.
    BAR2.lock().unwrap().fail_on_register = Some(0x10_0cbc);
    let lease = gpu::GpuLease::for_bar2(pci);
    assert_eq!(
        unsafe { gp106_bar2::activate_owned(&lease, 1_000_000) },
        Err(-5)
    );
    assert_eq!(unsafe { gp106_owner::bar2_state(pci) }, Some(State::Failed));
    {
        let world = BAR2.lock().unwrap();
        assert!(world.mapped, "aperture stays mapped for explicit teardown");
        assert_eq!(
            world.registers.get(&0x1714).copied().unwrap() >> 30,
            3,
            "bind already wrote virtual mode before commit failed"
        );
    }

    // Failed activation cannot be reused. A failed teardown still retains
    // both allocations and leaves the aperture mapped.
    assert_eq!(
        unsafe { gp106_bar2::activate_owned(&lease, 1_000_000) },
        Err(-5)
    );
    BAR2.lock().unwrap().fail_on_register = Some(0x1714);
    assert_eq!(
        unsafe { gp106_bar2::teardown_owned(&lease, 1_000_000) },
        Err(-5)
    );
    assert_eq!(unsafe { gp106_owner::bar2_state(pci) }, Some(State::Failed));
    assert_eq!(
        unsafe { gp106_owner::with_acr(pci, |owner| owner.can_deactivate()) },
        Ok(false)
    );
    assert!(BAR2.lock().unwrap().mapped);
    BAR2.lock().unwrap().fail_on_register = None;
    unsafe { gp106_bar2::teardown_owned(&lease, 1_000_000) }.unwrap();
    assert_eq!(unsafe { gp106_owner::bar2_state(pci) }, None);
    {
        let world = BAR2.lock().unwrap();
        assert!(!world.mapped, "PCI BAR2 unmapped");
        assert_eq!(
            world.registers.get(&0x1714).copied().unwrap() >> 31,
            0,
            "teardown restored physical mode from Failed state"
        );
        assert_eq!(
            world.registers.get(&0x1700).copied().unwrap() & 0x00ff_ffff,
            0x17ff0,
            "teardown restored the default PRAMIN window"
        );
    }

    unsafe {
        nv_rs_rmapi_node_lock();
        gp106_owner::deactivate_gpu_locked(0);
        nv_rs_rmapi_node_unlock();
    }
    assert!(!unsafe { gp106_owner::memory_ready(pci) });
    assert!(STORAGE.lock().unwrap().is_empty());
}

// ---------------------------------------------------------------------------
// 2b-2: the SEC2 HS run, BAR2 removal and the 580.178.04 acceptance.
// ---------------------------------------------------------------------------

/// Register and mailbox model of one GP106 SEC2 run. Everything the original
/// sequences read is derived from a small state, so a test can make exactly one
/// stage fail.
pub struct RunBus {
    pub regs: std::collections::BTreeMap<u32, u32>,
    pub writes: Vec<(u32, u32)>,
    pub reads: Vec<u32>,
    /// Every register access, including the offsets `reads`/`writes` do not
    /// journal. A no-MMIO claim has to cover the whole bus, not the journal.
    pub total_reads: u32,
    pub total_writes: u32,
    pub flush_busy: u32,
    pub flush_lodged: bool,
    pub fail_stop: bool,
    pub halt_ok: bool,
    pub mailboxes: (u32, u32),
    pub region_data: [u32; 6],
    pub index: u32,
    pub bind_stage: u8,
    pub reads_100: u32,
    pub fail_read_at: Option<u32>,
    pub fail_write_at: Option<(u32, u32)>,
    pub fail_bar2_map: Option<i32>,
    pub fail_bar2_invalidate: Option<usize>,
    pub bar2_invalidates: usize,
}
const SAVED_IRQ: u32 = 0x1248;

impl RunBus {
    pub fn new() -> Self {
        let mut regs = std::collections::BTreeMap::new();
        regs.insert(0, 0x1360_00a1); // PMC_BOOT_0
        regs.insert(0x80, 0x70);
        regs.insert(0x2004, 1);
        regs.insert(0x2390, 1 << 14 | 1);
        regs.insert(0x22700, 0x8000_002d);
        regs.insert(0x22704, 0x8000_0037);
        regs.insert(0x22708, 0x1c3e);
        regs.insert(0x87004, SAVED_IRQ);
        regs.insert(0x87008, 8); // bind request pending
        regs.insert(0x870dc, 0x5000); // bind state 5
        regs.insert(0x87100, 0x10); // HALTED
        regs.insert(0x87108, 0x100); // IMEM HWCFG: 256 x 256-byte pages (64 KiB)
        Self {
            regs,
            writes: Vec::new(),
            reads: Vec::new(),
            total_reads: 0,
            total_writes: 0,
            flush_busy: 0,
            flush_lodged: false,
            fail_stop: false,
            halt_ok: true,
            mailboxes: (0, 0),
            region_data: [0; 6],
            index: 0,
            bind_stage: 0,
            reads_100: 0,
            fail_read_at: None,
            fail_write_at: None,
            fail_bar2_map: None,
            fail_bar2_invalidate: None,
            bar2_invalidates: 0,
        }
    }
    fn get(&self, offset: u32) -> u32 {
        self.regs.get(&offset).copied().unwrap_or(0)
    }
}
impl RegisterIo for RunBus {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.total_reads += 1;
        if matches!(offset, 0x87040 | 0x87044 | 0x100cd4 | 0x70000) {
            self.reads.push(offset);
        }
        if self.fail_read_at == Some(offset) {
            return Err(NvStatus(0x43));
        }
        Ok(match offset {
            0x100c80 => 0xff_8000,
            0x70000 => {
                if self.flush_busy > 0 {
                    self.flush_busy -= 1;
                    3
                } else {
                    0
                }
            }
            0x0008_7040 => self.mailboxes.0,
            0x0008_7044 => self.mailboxes.1,
            0x10_0cd4 => (self.region_data[self.index as usize] << 4) | self.index,
            0x87100 => {
                self.reads_100 += 1;
                assert!(self.reads_100 < 1_000_000, "the halt loop must time out");
                if self.halt_ok {
                    0x10
                } else {
                    0
                }
            }
            other => self.get(other),
        })
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.total_writes += 1;
        self.writes.push((offset, value));
        if self.fail_write_at == Some((offset, value)) {
            return Err(NvStatus(0x43));
        }
        if offset == 0x200 && self.fail_stop && self.get(0x87100) == 2 {
            return Err(NvStatus(0x43));
        }
        if (offset, value) == (0x100cbc, 0x80000005) {
            self.bar2_invalidates += 1;
            if self.fail_bar2_invalidate == Some(self.bar2_invalidates) {
                return Err(NvStatus(0x43));
            }
        }
        match offset {
            0x10_0cd4 => self.index = value & 0xf,
            0x100cbc if value == 0x8000_0081 && self.flush_lodged => {
                self.flush_busy = u32::MAX;
            }
            0x87058 => {
                // The bind request completed: the finish wait now sees "done".
                self.regs.insert(0x870dc, 0);
                self.bind_stage = 1;
            }
            other => {
                self.regs.insert(other, value);
            }
        }
        Ok(())
    }
}

thread_local! {
    /// The register model of the SEC2 run under way.
    static MODEL: std::cell::RefCell<Option<RunBus>> = const { std::cell::RefCell::new(None) };
}

/// Run `f` against the run model, if the test installed one.
fn with_run_bus<R>(f: impl FnOnce(&mut RunBus) -> R) -> Option<R> {
    MODEL.with(|cell| cell.borrow_mut().as_mut().map(f))
}
fn install(bus: RunBus) {
    MODEL.with(|cell| *cell.borrow_mut() = Some(bus));
}
fn model<R>(f: impl FnOnce(&RunBus) -> R) -> R {
    MODEL.with(|cell| f(cell.borrow().as_ref().unwrap()))
}

/// The owner with memory, a prepared and uploaded ACR owner, and optionally an
/// active BAR2 space.
/// Give this GPU's slot back so each test starts from an empty owner.
fn retire(pci: *mut c_void) {
    let lease = gpu::GpuLease::for_bar2(pci);
    unsafe {
        let _ = gp106_bar2::teardown_owned(&lease, 1_000_000);
        nv_rs_rmapi_node_lock();
        gp106_owner::deactivate_gpu_locked(0);
        nv_rs_rmapi_node_unlock();
    }
}
fn chain(activate: bool) -> (u64, u32, u32) {
    let pci = 1usize as *mut c_void;
    retire(pci);
    let mut bus = RunBus::new();
    {
        let mut state = LOCKS.lock().unwrap();
        state.listed_gpus.clear();
        state.published_facts.clear();
        state.trace.clear();
    }
    NOTES.lock().unwrap().clear();
    scheduling::DELAYS.lock().unwrap().clear();
    Bar2World::reset();
    let pci = 1usize as *mut c_void;
    LOCKS.lock().unwrap().listed_gpus.insert(0);
    unsafe { gp106_owner::prepare_memory(pci, facts()) }.unwrap();
    FIRMWARE.lock().unwrap().0 =
        std::fs::read("target/firmware/nvidia-rs/580.178.04/gp106-acr.fw").unwrap();
    FIRMWARE.lock().unwrap().1 = 0;
    gp106_bringup::prepare(&gpu::GpuLease::for_prepare(pci)).unwrap();
    let mut mem = pramin::Memory::new();
    mem.registers.insert(0x22704, 0x80000037);
    gp106_bringup::upload(&gpu::GpuLease::for_upload(pci, mem)).unwrap();
    let (primary, bytes, mask) = unsafe {
        gp106_owner::with_acr(pci, |owner| {
            let meta = owner.cpu.wpr_meta();
            (
                meta.primary.as_ref().unwrap().address(),
                meta.request.allocation_bytes,
                meta.request.attributes[1],
            )
        })
    }
    .unwrap();
    // Region 1 exactly as `0x100cd4` encodes it; region 2 empty.
    bus.region_data[2] = (primary >> 12) as u32;
    bus.region_data[3] = ((primary + u64::from(bytes) - 1 - 0x1_ffff) >> 12) as u32;
    bus.region_data[1] = mask & 0xf;
    bus.region_data[4] = 1;
    bus.region_data[5] = 0;
    install(bus);
    unsafe { gp106_bar2::prepare(pci, bar2_inputs()) }.unwrap();
    if activate {
        unsafe { gp106_bar2::activate_owned(&gpu::GpuLease::for_bar2(pci), 1_000_000) }.unwrap();
    }
    (primary, bytes, mask)
}
fn admission() -> gp106_sec2_exec::Admission {
    gp106_sec2_exec::Admission {
        interrupt_managed: true,
        wpr_check: NvStatus::OK,
        flush_page_ready: true,
    }
}
fn run(pci: *mut c_void) -> Result<(), i32> {
    let lease = gpu::GpuLease::for_run(pci);
    unsafe {
        gp106_owner::run_acr(
            &lease,
            nv_rs_core::gpu::timeout::GpuId(0),
            1_000_000,
            admission(),
        )
    }
}

#[test]
fn gp106_sec2_run_retires_through_bar2_and_certifies_the_acceptance() {
    let pci = 1usize as *mut c_void;
    let (primary, bytes, mask) = chain(true);
    assert_eq!(
        unsafe { gp106_owner::bar2_state(pci) },
        Some(nv_rs_core::mmu::gp106_bar2_tables::State::Bound)
    );
    LOCKS.lock().unwrap().trace.clear();
    run(pci).unwrap();
    // Node lock then register lease, released in LIFO order.
    assert_eq!(
        LOCKS.lock().unwrap().trace.as_slice(),
        &["node_lock", "reg_lock", "reg_unlock", "node_unlock"]
    );
    // Real microsecond delays ran for MC prepare and the three reset phases.
    let delays = scheduling::DELAYS.lock().unwrap().clone();
    assert!(
        delays.len() >= 4 && delays.contains(&2) && delays.contains(&1),
        "expected MC/reset microsecond delays, got {delays:?}"
    );
    // MC prepare, three reset phases, bind, IMEM transfer, BOOTVEC, CPU start.
    let writes = model(|bus| bus.writes.clone());
    assert!(writes
        .iter()
        .any(|&(offset, value)| offset == 0x200 && value & (1 << 14) != 0));
    assert!(writes.iter().any(|&(offset, _)| offset == 0x871c0));
    assert!(writes
        .iter()
        .any(|&(offset, value)| offset == 0x87040 && value == 0xfe));
    assert!(writes.iter().any(|&(offset, _)| offset == 0x87104));
    assert!(writes
        .iter()
        .any(|&(offset, value)| offset == 0x87100 && value == 2));
    // The retirement went through BAR2, scrubbed EVERY temporary BAR2 PTE
    // (including the root page PTE during `unpin_space`) back to SPARSE_PTE,
    // touched no PRAMIN window, and returned all 6 SEC2 pages to the heap.
    {
        let world = BAR2.lock().unwrap();
        assert!(!world.bar2.is_empty(), "page tables written through BAR2");
        assert!(
            !world.pramin.is_empty(),
            "the page-level self map still uses PRAMIN, as the bring-up does"
        );
        let pte_words: Vec<(u32, u32)> = world
            .bar2
            .iter()
            .filter(|&(&offset, _)| !(0x2000..0x8000).contains(&offset))
            .map(|(&offset, &value)| (offset, value))
            .collect();
        assert_eq!(
            pte_words.len(),
            4,
            "two 64-bit BAR2 PTE slots (0x2000 and 0x3000) used and unmapped"
        );
        for pair in pte_words.chunks_exact(2) {
            assert_eq!(pair[1].0, pair[0].0 + 4);
            let pte = u64::from(pair[0].1) | (u64::from(pair[1].1) << 32);
            assert_eq!(
                pte,
                nv_rs_core::mmu::bar2_setup::SPARSE_PTE,
                "BAR2 PTE at {:x} must be scrubbed back to SPARSE_PTE",
                pair[0].0
            );
        }
    }
    let remaining_pages = unsafe {
        gp106_owner::with_acr(pci, |owner| {
            assert!(
                owner.run_state().unwrap().bar2_slots.is_empty(),
                "no live BAR2 slots retained after unpin"
            );
            owner
                .cpu
                .wpr_meta()
                .sec2_pages
                .iter()
                .filter(|slot| slot.is_some())
                .count()
        })
    }
    .unwrap();
    assert_eq!(remaining_pages, 0, "all 6 SEC2 pages returned to the heap");
    let after = model(|bus| bus.writes.clone());
    assert!(!after.iter().any(|&(offset, _)| offset == 0x1700));
    // Acceptance: MAILBOX0 zero, region 1 inclusive, region 2 empty.
    let diagnostics = unsafe { gp106_owner::diagnostics(pci) }.unwrap();
    assert_eq!(diagnostics.mailbox_status, Some(NvStatus::OK));
    assert_eq!(diagnostics.wpr_status, Some(NvStatus::OK));
    assert_eq!(diagnostics.run, Some(NvStatus::OK));
    assert!(unsafe { gp106_owner::acr_certified(pci) });
    assert_eq!(diagnostics.mailbox.unwrap().first, 0);
    let _ = (primary, bytes, mask);
    // Teardown and a clean slot release: nothing is left holding the aperture.
    unsafe { gp106_bar2::teardown_owned(&gpu::GpuLease::for_bar2(pci), 1_000_000) }.unwrap();
    retire(pci);
    assert!(!unsafe { gp106_owner::memory_ready(pci) });
    assert!(STORAGE.lock().unwrap().is_empty());
}

#[test]
fn gp106_sec2_run_refuses_an_unbound_space_without_any_mmio() {
    let pci = 1usize as *mut c_void;
    chain(false);
    let before = model(|bus| (bus.total_writes, bus.total_reads));
    assert_eq!(run(pci), Err(-16));
    assert_eq!(
        model(|bus| (bus.total_writes, bus.total_reads)),
        before,
        "no register read and no register write"
    );
    assert!(BAR2.lock().unwrap().events.is_empty());
    assert!(!unsafe { gp106_owner::acr_certified(pci) });
    retire(pci);
}

#[test]
fn gp106_sec2_halt_timeout_keeps_the_resources_and_is_not_certified() {
    let pci = 1usize as *mut c_void;
    chain(true);
    MODEL.with(|cell| cell.borrow_mut().as_mut().unwrap().halt_ok = false);
    assert_eq!(run(pci), Err(-110));
    let diagnostics = unsafe { gp106_owner::diagnostics(pci) }.unwrap();
    // The wait timed out: 0x65 is the recorded status, the journal record was
    // skipped (no OBJJSNV) and the acceptance never ran.
    assert_eq!(
        diagnostics.run,
        Some(nv_rs_core::gpu::gp106_sec2_control::TIMEOUT)
    );
    assert!(diagnostics.journal_absent >= 1);
    assert_eq!(diagnostics.mailbox_status, None);
    assert_eq!(diagnostics.wpr_status, None);
    assert!(!unsafe { gp106_owner::acr_certified(pci) });
    // Every SEC2 backing is still owned by the heap.
    let pages = unsafe {
        gp106_owner::with_acr(pci, |owner| {
            owner
                .cpu
                .wpr_meta()
                .sec2_pages
                .iter()
                .filter(|slot| slot.is_some())
                .count()
        })
    }
    .unwrap();
    assert_eq!(pages, nv_rs_core::mmu::gp106_sec2::PAGES);
    assert_eq!(
        unsafe { gp106_bar2::teardown_owned(&gpu::GpuLease::for_bar2(pci), 1_000_000) },
        Err(-16)
    );
    unsafe {
        nv_rs_rmapi_node_lock();
        gp106_owner::deactivate_gpu_locked(0);
        nv_rs_rmapi_node_unlock();
    }
    assert!(
        unsafe { gp106_owner::memory_ready(pci) },
        "unhalted SEC2 must block slot retirement"
    );
    // Explicit disable-reset stops SEC2, allowing safe slot retirement.
    unsafe {
        gp106_owner::stop_sec2(
            &gpu::GpuLease::for_run(pci),
            nv_rs_core::gpu::timeout::GpuId(0),
            1_000_000,
            true,
        )
    }
    .unwrap();
    let writes = model(|bus| bus.writes.clone());
    assert!(writes.iter().any(|&(offset, _)| offset == 0x873c0));
    retire(pci);
    assert!(!unsafe { gp106_owner::memory_ready(pci) });
    assert!(STORAGE.lock().unwrap().is_empty());
}

#[test]
fn gp106_sec2_flush_timeout_sets_the_recovery_bit_once_and_keeps_0x65() {
    let pci = 1usize as *mut c_void;
    chain(true);
    // The FB flush never completes: the publication's pre-flush and the
    // invalidate both time out.
    MODEL.with(|cell| cell.borrow_mut().as_mut().unwrap().flush_busy = u32::MAX);
    assert_eq!(run(pci), Err(-110));
    let diagnostics = unsafe { gp106_owner::diagnostics(pci) }.unwrap();
    // Both the publication's own flush and the invalidate's flush time out; the
    // invalidate one is the status the run keeps.
    assert_eq!(
        diagnostics.run,
        Some(nv_rs_core::gpu::gp106_sec2_control::TIMEOUT)
    );
    assert_eq!(
        diagnostics.recovery_requested, 1,
        "one queued recovery action"
    );
    assert!(
        diagnostics.recovery_already_set >= 1,
        "second timeout saw 0x15f8 bit 0 already set"
    );
    // Both timeouts wrote 0x15f8 = 1; only the first requested recovery.
    let writes = model(|bus| bus.writes.clone());
    let recovery: Vec<u32> = writes
        .iter()
        .filter(|&&(offset, _)| offset == nv_rs_core::gpu::gp106_early::FLUSH_RECOVERY)
        .map(|&(_, value)| value)
        .collect();
    assert!(
        recovery.len() >= 2 && recovery.iter().all(|&value| value == 1),
        "expected >=2 idempotent 0x15f8 writes, got {recovery:?}"
    );
    assert!(!unsafe { gp106_owner::acr_certified(pci) });
    let pages = unsafe {
        gp106_owner::with_acr(pci, |owner| {
            owner
                .cpu
                .wpr_meta()
                .sec2_pages
                .iter()
                .filter(|slot| slot.is_some())
                .count()
        })
    }
    .unwrap();
    assert_eq!(pages, nv_rs_core::mmu::gp106_sec2::PAGES, "resources kept");
    // The native map-status exit leaves the interrupt mask cleared.
    assert_eq!(model(|bus| bus.get(0x87004)), 0);
    assert_eq!(stop(pci), Ok(()));
    assert_eq!(model(|bus| bus.get(0x87004)), SAVED_IRQ);
    retire(pci);
    assert!(!unsafe { gp106_owner::memory_ready(pci) });
    assert!(STORAGE.lock().unwrap().is_empty());
}

#[test]
fn gp106_sec2_mailbox_and_wpr_failures_are_not_certified() {
    // MAILBOX0 == 0xb reads MAILBOX1 twice, fails -EIO, and short-circuits
    // before reading WPR regions (matching original 580 acr_load).
    let pci = 1usize as *mut c_void;
    chain(true);
    MODEL.with(|cell| {
        let mut held = cell.borrow_mut();
        let bus = held.as_mut().unwrap();
        bus.mailboxes = (0xb, 0x7);
    });
    assert_eq!(run(pci), Err(-5));
    let diagnostics = unsafe { gp106_owner::diagnostics(pci) }.unwrap();
    assert_eq!(diagnostics.run, Some(NvStatus::OK));
    assert_eq!(diagnostics.mailbox_status, Some(NvStatus(0xffff)));
    assert_eq!(diagnostics.mailbox.unwrap().secondary, Some(0x7));
    assert_eq!(
        diagnostics.wpr_status, None,
        "nonzero MAILBOX0 short-circuits before WPR region reads"
    );
    assert!(!unsafe { gp106_owner::acr_certified(pci) });
    retire(pci);

    // MAILBOX0 == 0 but region 1 does not match: fails -EIO, not certified.
    let pci = 1usize as *mut c_void;
    chain(true);
    MODEL.with(|cell| cell.borrow_mut().as_mut().unwrap().region_data[3] += 1);
    assert_eq!(run(pci), Err(-5));
    let diagnostics = unsafe { gp106_owner::diagnostics(pci) }.unwrap();
    assert_eq!(diagnostics.mailbox_status, Some(NvStatus::OK));
    assert_eq!(diagnostics.wpr_status, Some(NvStatus(0xffff)));
    assert!(!unsafe { gp106_owner::acr_certified(pci) });
    retire(pci);

    // Transport error during MAILBOX1 read after run::run freed SEC2 pages:
    // submitted state is already persisted so a second call refuses with -EBUSY
    // without issuing any MMIO. (0x87040 is also read by reset scrub; 0x87044
    // is read only by post-run check_mailbox.)
    let pci = 1usize as *mut c_void;
    chain(true);
    MODEL.with(|cell| cell.borrow_mut().as_mut().unwrap().fail_read_at = Some(0x87044));
    assert_eq!(run(pci), Err(-5));
    let diagnostics = unsafe { gp106_owner::diagnostics(pci) }.unwrap();
    assert_eq!(diagnostics.run, Some(NvStatus::OK));
    assert_eq!(diagnostics.mailbox_status, None);
    assert!(!unsafe { gp106_owner::acr_certified(pci) });
    let remaining_pages = unsafe {
        gp106_owner::with_acr(pci, |owner| {
            owner
                .cpu
                .wpr_meta()
                .sec2_pages
                .iter()
                .filter(|slot| slot.is_some())
                .count()
        })
    }
    .unwrap();
    assert_eq!(remaining_pages, 0, "run::run already freed SEC2 pages");
    MODEL.with(|cell| cell.borrow_mut().as_mut().unwrap().fail_read_at = None);
    let access_before = model(|bus| (bus.total_writes, bus.total_reads));
    assert_eq!(run(pci), Err(-16));
    assert_eq!(
        model(|bus| (bus.total_writes, bus.total_reads)),
        access_before,
        "resubmission refused with zero MMIO"
    );
    retire(pci);
    assert!(STORAGE.lock().unwrap().is_empty());
}

fn stop(pci: *mut c_void) -> Result<(), i32> {
    unsafe {
        gp106_owner::stop_sec2(
            &gpu::GpuLease::for_run(pci),
            nv_rs_core::gpu::timeout::GpuId(0),
            1_000_000,
            true,
        )
    }
}

#[test]
fn gp106_sec2_finish_retries_pending_map_and_unmap_without_resubmission() {
    let pci = 1usize as *mut c_void;
    // The first BAR invalidate publishes the leaf slot; the third unmaps it.
    for invalidate in [1, 3] {
        chain(true);
        with_run_bus(|bus| bus.fail_bar2_invalidate = Some(invalidate));
        assert_eq!(run(pci), Err(-5));
        unsafe {
            gp106_owner::with_acr(pci, |owner| {
                let run = owner.run_state().unwrap();
                assert!(run.state.resources.running);
                assert!(!run.bar2_slots.is_empty());
                assert_eq!(run.bar2_slots.offset(5), None);
            })
        }
        .unwrap();
        assert_eq!(model(|bus| bus.get(0x87004)), SAVED_IRQ);
        let starts = |bus: &RunBus| {
            bus.writes
                .iter()
                .filter(|&&(r, v)| r == 0x87100 && v & 2 != 0)
                .count()
        };
        assert_eq!(model(starts), 1);
        assert_eq!(run(pci), Ok(()));
        assert_eq!(model(starts), 1);
        unsafe {
            gp106_owner::with_acr(pci, |owner| {
                let run = owner.run_state().unwrap();
                assert!(run.bar2_slots.is_empty());
                assert!(run.removal.unpinned());
                assert!(run.state.irq_restored);
                assert!(owner.acr_certified());
            })
        }
        .unwrap();
        retire(pci);
    }
}

#[test]
fn gp106_sec2_restore_failure_keeps_the_owner_until_irq_retry() {
    let pci = 1usize as *mut c_void;
    for retry in [run, stop] {
        chain(true);
        with_run_bus(|bus| bus.fail_write_at = Some((0x87004, SAVED_IRQ)));
        assert_eq!(run(pci), Err(-5));
        unsafe {
            gp106_owner::with_acr(pci, |owner| {
                let run = owner.run_state().unwrap();
                assert!(!run.state.resources.running);
                assert_eq!(run.state.completion, Some(NvStatus::OK));
                assert!(!run.state.irq_restored);
                assert!(owner.sec2_needs_stop());
                assert!(owner.cpu.wpr_meta().sec2_pages.iter().all(Option::is_none));
            })
        }
        .unwrap();
        retire(pci);
        assert!(unsafe { gp106_owner::memory_ready(pci) });
        with_run_bus(|bus| bus.fail_write_at = None);
        let writes_before = model(|bus| bus.writes.len());
        assert_eq!(retry(pci), Ok(()));
        assert_eq!(
            model(|bus| bus.writes[writes_before..]
                .iter()
                .filter(|&&(r, _)| r != 0x100cd4)
                .copied()
                .collect::<Vec<_>>()),
            [(0x87004, SAVED_IRQ)]
        );
        retire(pci);
        assert!(!unsafe { gp106_owner::memory_ready(pci) });
    }
}

/// The interface scrub follows from the cleared PMC enable bit: a timeout must
/// not be read as "SEC2 stopped" by the next cleanup retry.
#[test]
fn gp106_sec2_scrub_timeout_keeps_the_stop_pending_until_the_scrub_completes() {
    let pci = 1usize as *mut c_void;
    chain(true);
    // The halt never completes, so the cleanup has to disable a running SEC2.
    with_run_bus(|bus| bus.halt_ok = false);
    assert_eq!(run(pci), Err(-110));
    // The interface scrub stays busy for the whole wait.
    with_run_bus(|bus| {
        bus.regs.insert(0x87_10c, 6);
    });
    let pulses = |bus: &RunBus| {
        bus.writes
            .iter()
            .filter(|&&(offset, _)| offset == 0x87_3c0)
            .count()
    };
    // The run's own reset phases already pulsed the interface.
    let pulses_before = model(pulses);
    assert_eq!(stop(pci), Err(-110));
    assert_eq!(
        model(pulses),
        pulses_before + 2,
        "the disable phase pulses the interface once"
    );
    unsafe {
        gp106_owner::with_acr(pci, |owner| {
            let run = owner.run_state().unwrap();
            assert!(
                run.state.resources.running,
                "a scrubbed-but-busy interface is not a stopped engine"
            );
            assert!(owner.sec2_needs_stop());
            assert!(!owner.can_deactivate());
        })
    }
    .unwrap();
    // A retry must wait for the same scrub instead of finding the cleared PMC
    // enable bit and reporting the stop as complete.
    let writes_before = model(|bus| bus.writes.len());
    assert_eq!(stop(pci), Err(-110));
    assert_eq!(
        model(pulses),
        pulses_before + 2,
        "the retry never pulses the interface again"
    );
    assert_eq!(
        model(|bus| bus.writes[writes_before..]
            .iter()
            .filter(|&&(offset, _)| offset == 0x87_3c0 || offset == 0x87_040)
            .count()),
        0,
        "the retry only polls the scrub status"
    );
    assert!(
        !model(|bus| bus.writes[writes_before..]
            .iter()
            .any(|&(offset, value)| offset == 0x87004 && value == SAVED_IRQ)),
        "the IRQ is not restored before the scrub completes"
    );
    // The scrub completes: the same retry now owns the stop.
    with_run_bus(|bus| {
        bus.regs.insert(0x87_10c, 0);
    });
    assert_eq!(stop(pci), Ok(()));
    unsafe {
        gp106_owner::with_acr(pci, |owner| {
            let run = owner.run_state().unwrap();
            assert!(!run.state.resources.running);
            assert!(run.state.irq_restored);
            assert!(!owner.sec2_needs_stop());
        })
    }
    .unwrap();
    retire(pci);
    assert!(!unsafe { gp106_owner::memory_ready(pci) });
    assert!(STORAGE.lock().unwrap().is_empty());
}

/// A transfer error part-way through the disable phase must not leave the run
/// looking stopped: the next attempt finishes the pulse and the scrub instead of
/// trusting the PMC enable bit the hardware already cleared.
#[test]
fn gp106_sec2_disable_transfer_errors_keep_the_pending_step() {
    let pci = 1usize as *mut c_void;
    let pulses = |bus: &RunBus| {
        bus.writes
            .iter()
            .filter(|&&(offset, _)| offset == 0x87_3c0)
            .count()
    };
    let progress = || {
        unsafe { gp106_owner::with_acr(pci, |owner| owner.run_state().unwrap().disable_progress) }
            .unwrap()
    };
    // The transfer fails while polling the interface scrub: the engine bit is
    // already clear on the hardware.
    chain(true);
    with_run_bus(|bus| bus.halt_ok = false);
    assert_eq!(run(pci), Err(-110));
    with_run_bus(|bus| {
        bus.regs.insert(0x87_10c, 6);
        bus.fail_read_at = Some(0x87_10c);
    });
    assert_eq!(stop(pci), Err(-5));
    assert_eq!(
        model(|bus| bus.get(0x200)),
        0,
        "the cleared engine bit reached the hardware"
    );
    unsafe {
        gp106_owner::with_acr(pci, |owner| {
            assert!(owner.sec2_needs_stop());
            assert!(!owner.can_deactivate());
        })
    }
    .unwrap();
    // Drain the transport error, keep the scrub busy: the retry keeps waiting
    // and never reports the stop it did not confirm.
    with_run_bus(|bus| bus.fail_read_at = None);
    let pulsed = model(pulses);
    assert_eq!(stop(pci), Err(-110));
    assert_eq!(model(pulses), pulsed, "the retry does not pulse again");
    unsafe { gp106_owner::with_acr(pci, |owner| assert!(owner.sec2_needs_stop())) }.unwrap();
    // The scrub completes and the same retry owns the stop.
    with_run_bus(|bus| bus.regs.insert(0x87_10c, 0));
    assert_eq!(stop(pci), Ok(()));
    unsafe {
        gp106_owner::with_acr(pci, |owner| {
            let run = owner.run_state().unwrap();
            assert!(!run.state.resources.running);
            assert!(run.state.irq_restored);
            assert!(!owner.sec2_needs_stop());
        })
    }
    .unwrap();
    retire(pci);
    assert!(!unsafe { gp106_owner::memory_ready(pci) });
    assert!(STORAGE.lock().unwrap().is_empty());

    // The pulse rise fails after the engine bit was cleared: the pulse is still
    // owed, so the retry has to issue it.
    chain(true);
    with_run_bus(|bus| bus.halt_ok = false);
    assert_eq!(run(pci), Err(-110));
    with_run_bus(|bus| bus.fail_write_at = Some((0x87_3c0, 1)));
    assert_eq!(stop(pci), Err(-5));
    assert_eq!(model(|bus| bus.get(0x200)), 0);
    assert_eq!(progress(), gp106_sec2_exec::DisableProgress::PulsePending);
    with_run_bus(|bus| bus.fail_write_at = None);
    let pulsed = model(pulses);
    assert_eq!(stop(pci), Ok(()));
    assert_eq!(
        model(pulses),
        pulsed + 2,
        "the retry issues the owed interface pulse"
    );
    assert_eq!(model(|bus| bus.get(0x87004)), SAVED_IRQ);
    retire(pci);
    assert!(!unsafe { gp106_owner::memory_ready(pci) });
    assert!(STORAGE.lock().unwrap().is_empty());

    // The pulse fall fails: the step only counts once it landed, so the pulse
    // stays pending and the retry re-issues both stores.
    chain(true);
    with_run_bus(|bus| bus.halt_ok = false);
    assert_eq!(run(pci), Err(-110));
    with_run_bus(|bus| bus.fail_write_at = Some((0x87_3c0, 0)));
    assert_eq!(stop(pci), Err(-5));
    assert_eq!(progress(), gp106_sec2_exec::DisableProgress::PulsePending);
    with_run_bus(|bus| bus.fail_write_at = None);
    let pulsed = model(pulses);
    assert_eq!(stop(pci), Ok(()));
    assert_eq!(model(pulses), pulsed + 2, "the retry re-issues the pulse");
    retire(pci);
    assert!(!unsafe { gp106_owner::memory_ready(pci) });
    assert!(STORAGE.lock().unwrap().is_empty());

    // The scrub kick fails after the pulse landed: only the kick is owed, so
    // the retry must not pulse again.
    chain(true);
    with_run_bus(|bus| bus.halt_ok = false);
    assert_eq!(run(pci), Err(-110));
    with_run_bus(|bus| bus.fail_write_at = Some((0x87_040, 0)));
    assert_eq!(stop(pci), Err(-5));
    assert_eq!(progress(), gp106_sec2_exec::DisableProgress::KickPending);
    with_run_bus(|bus| bus.fail_write_at = None);
    let pulsed = model(pulses);
    let kicks = |bus: &RunBus| {
        bus.writes
            .iter()
            .filter(|&&(offset, _)| offset == 0x87_040)
            .count()
    };
    let kicked = model(kicks);
    assert_eq!(stop(pci), Ok(()));
    assert_eq!(model(pulses), pulsed, "the retry does not pulse again");
    assert_eq!(model(kicks), kicked + 1, "the retry issues the owed kick");
    retire(pci);
    assert!(!unsafe { gp106_owner::memory_ready(pci) });
    assert!(STORAGE.lock().unwrap().is_empty());
}

#[test]
fn gp106_sec2_reset_error_mapping_preserves_the_owner() {
    let pci = 1usize as *mut c_void;
    chain(true);
    let engine = unsafe {
        gp106_owner::with_acr(pci, |owner| {
            let engine = owner.metadata_mut().sec2_engine.as_mut().unwrap();
            let saved = *engine;
            engine.enable_mask = 0;
            saved
        })
    }
    .unwrap();
    assert_eq!(run(pci), Err(-22));
    assert!(model(|bus| bus.writes.is_empty()));
    unsafe { gp106_owner::with_acr(pci, |owner| owner.metadata_mut().sec2_engine = Some(engine)) }
        .unwrap();
    with_run_bus(|bus| bus.halt_ok = false);
    assert_eq!(run(pci), Err(-110));
    unsafe {
        gp106_owner::with_acr(pci, |owner| {
            owner
                .metadata_mut()
                .sec2_engine
                .as_mut()
                .unwrap()
                .enable_mask = 0
        })
    }
    .unwrap();
    let writes_before = model(|bus| bus.writes.len());
    assert_eq!(stop(pci), Err(-22));
    assert_eq!(model(|bus| bus.writes.len()), writes_before);
    unsafe { gp106_owner::with_acr(pci, |owner| owner.metadata_mut().sec2_engine = Some(engine)) }
        .unwrap();
    with_run_bus(|bus| bus.fail_read_at = Some(0x200));
    assert_eq!(stop(pci), Err(-5));
    retire(pci);
    assert!(unsafe { gp106_owner::memory_ready(pci) });
    with_run_bus(|bus| bus.fail_read_at = None);
    assert_eq!(stop(pci), Ok(()));
    retire(pci);
    assert!(!unsafe { gp106_owner::memory_ready(pci) });
}
