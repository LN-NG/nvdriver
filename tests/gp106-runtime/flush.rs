use core::ffi::c_void;
use nv_rs_abi::NvStatus;
use nv_rs_core::gpu::registers::RegisterIo;
use std::{cell::RefCell, rc::Rc};
#[path = "../../src/nvidia/kernel/dma.rs"]
#[allow(dead_code)]
mod dma;
#[path = "../../src/nvidia/kernel/gp106_flush.rs"]
mod gp106_flush;
unsafe extern "C" {
    fn fixture_pci_create() -> *mut c_void;
    fn fixture_pci_close(pci: *mut c_void) -> i32;
    fn fixture_live_dma() -> u32;
    fn fixture_fail_nth_dma(n: u32);
    fn fixture_fail_context_closes(n: u32);
    fn fixture_flush_address(address: u64);
    fn fixture_flush_fail_unmap(n: u32);
    fn fixture_flush_fail_release(n: u32);
}
mod gpu {
    use super::*;
    pub struct GpuLease {
        pub pci: *mut c_void,
        pub pins: Rc<RefCell<usize>>,
    }
    impl GpuLease {
        pub fn try_clone(&self) -> Result<Self, i32> {
            *self.pins.borrow_mut() += 1;
            Ok(Self {
                pci: self.pci,
                pins: self.pins.clone(),
            })
        }
        pub fn pci_token(&self) -> *mut c_void {
            self.pci
        }
        pub unsafe fn lock_register_io(&self) -> Result<LockedGpuRegisters, i32> {
            Err(-95)
        }
    }
    impl Drop for GpuLease {
        fn drop(&mut self) {
            *self.pins.borrow_mut() -= 1;
        }
    }
    pub struct LockedGpuRegisters {
        pub pci: *mut c_void,
        pub value: u32,
        pub calls: Vec<String>,
        pub fail_at: Option<usize>,
    }
    impl LockedGpuRegisters {
        pub fn pci_token(&self) -> *mut c_void {
            self.pci
        }
        fn event(&mut self, text: String) -> Result<(), NvStatus> {
            self.calls.push(text);
            if self.fail_at == Some(self.calls.len()) {
                Err(NvStatus(0x40))
            } else {
                Ok(())
            }
        }
    }
    impl RegisterIo for LockedGpuRegisters {
        fn read32(&mut self, at: u32) -> Result<u32, NvStatus> {
            assert_eq!(at, 0x100c10);
            self.event(format!("r {at:x} {:x}", self.value))?;
            Ok(self.value)
        }
        fn write32(&mut self, at: u32, value: u32) -> Result<(), NvStatus> {
            assert_eq!(at, 0x100c10);
            // Model an executed write whose transport reports failure afterwards.
            self.value = value;
            self.event(format!("w {at:x} {value:x}"))
        }
    }
}
fn context() -> (gpu::GpuLease, gpu::LockedGpuRegisters) {
    let pci = unsafe { fixture_pci_create() };
    assert!(!pci.is_null());
    unsafe {
        fixture_flush_address(0x12345000);
    }
    (
        gpu::GpuLease {
            pci,
            pins: Rc::new(RefCell::new(1)),
        },
        gpu::LockedGpuRegisters {
            pci,
            value: 0x76543210,
            calls: vec![],
            fail_at: None,
        },
    )
}
fn finish(lease: gpu::GpuLease) {
    assert_eq!(*lease.pins.borrow(), 1);
    assert_eq!(unsafe { fixture_live_dma() }, 0);
    assert_eq!(unsafe { fixture_pci_close(lease.pci) }, 0);
}
#[test]
fn native_programming_reuse_and_retirement() {
    let (lease, mut io) = context();
    let mut page = unsafe { gp106_flush::FlushPage::new(&lease, &io) }.unwrap();
    page.prepare().unwrap();
    assert_eq!(page.address(), Some(0x12345000));
    assert_eq!(unsafe { fixture_live_dma() }, 1);
    assert_eq!(*lease.pins.borrow(), 2);
    page.program(&mut io).unwrap();
    // The original GP106 _nv041589rm trace with this DMA address and initial register.
    assert_eq!(io.calls, ["r 100c10 76543210", "w 100c10 123450"]);
    let count = io.calls.len();
    page.prepare().unwrap();
    assert_eq!(io.calls.len(), count);
    page.program(&mut io).unwrap();
    assert_eq!(io.calls[count..], ["r 100c10 123450", "w 100c10 123450"]);
    let pin = unsafe { page.close_after_quiescence(&mut io) }.unwrap();
    assert_eq!(io.value, 0x76543210);
    assert_eq!(unsafe { fixture_live_dma() }, 0);
    drop(pin);
    assert!(unsafe { page.close_after_quiescence(&mut io) }
        .unwrap()
        .is_none());
    assert!(page.prepare().is_err());
    finish(lease);
}
#[test]
fn publication_failures_keep_backing_until_restoration_and_retry_cleanup() {
    for fail in 1..=2 {
        let (lease, mut io) = context();
        let mut page = unsafe { gp106_flush::FlushPage::new(&lease, &io) }.unwrap();
        page.prepare().unwrap();
        io.fail_at = Some(fail);
        assert!(page.program(&mut io).is_err());
        assert_eq!(unsafe { fixture_live_dma() }, 1);
        assert_eq!(*lease.pins.borrow(), 2);
        // A read failure cannot have exposed the page. A write failure may have.
        io.fail_at = if fail == 2 {
            Some(io.calls.len() + 1)
        } else {
            None
        };
        if fail == 2 {
            assert!(unsafe { page.close_after_quiescence(&mut io) }.is_err());
            assert_eq!(unsafe { fixture_live_dma() }, 1);
            assert!(page.program(&mut io).is_err());
        }
        io.fail_at = None;
        drop(unsafe { page.close_after_quiescence(&mut io) }.unwrap());
        finish(lease);
    }
    let (lease, mut io) = context();
    let mut page = unsafe { gp106_flush::FlushPage::new(&lease, &io) }.unwrap();
    unsafe {
        fixture_fail_nth_dma(1);
    }
    assert!(page.prepare().is_err());
    assert_eq!(unsafe { fixture_live_dma() }, 0);
    page.prepare().unwrap();
    page.program(&mut io).unwrap();
    unsafe {
        fixture_flush_fail_unmap(1);
    }
    assert!(unsafe { page.close_after_quiescence(&mut io) }.is_err());
    assert_eq!(io.value, 0x76543210);
    assert_eq!(unsafe { fixture_live_dma() }, 1);
    let restored_calls = io.calls.len();
    unsafe {
        fixture_flush_fail_release(1);
    }
    assert!(unsafe { page.close_after_quiescence(&mut io) }.is_err());
    assert_eq!(io.calls.len(), restored_calls);
    assert_eq!(unsafe { fixture_live_dma() }, 1);
    unsafe {
        fixture_fail_context_closes(1);
    }
    assert!(unsafe { page.close_after_quiescence(&mut io) }.is_err());
    assert_eq!(unsafe { fixture_live_dma() }, 0);
    assert_eq!(*lease.pins.borrow(), 2);
    drop(unsafe { page.close_after_quiescence(&mut io) }.unwrap());
    finish(lease);
}
#[test]
fn foreign_register_guard_cannot_publish_or_retire_owner() {
    let (lease, mut io) = context();
    let other = unsafe { fixture_pci_create() };
    let mut page = unsafe { gp106_flush::FlushPage::new(&lease, &io) }.unwrap();
    page.prepare().unwrap();
    io.pci = other;
    assert!(page.program(&mut io).is_err());
    assert!(unsafe { page.close_after_quiescence(&mut io) }.is_err());
    assert!(io.calls.is_empty());
    assert_eq!(unsafe { fixture_live_dma() }, 1);
    io.pci = lease.pci;
    drop(unsafe { page.close_after_quiescence(&mut io) }.unwrap());
    assert_eq!(unsafe { fixture_pci_close(other) }, 0);
    finish(lease);
}

#[path = "../../src/nvidia/kernel/firmware_pack.rs"]
#[allow(dead_code)]
mod firmware_pack;
#[path = "../../src/nvidia/kernel/gp106_acr_resources.rs"]
#[allow(dead_code)]
mod gp106_acr_resources;
#[path = "../../src/nvidia/kernel/gp106_bar2.rs"]
#[allow(dead_code)]
mod gp106_bar2;
#[path = "../../src/nvidia/kernel/gp106_owner.rs"]
#[allow(dead_code)]
mod gp106_owner;
#[path = "../../src/nvidia/kernel/gp106_sec2_exec.rs"]
#[allow(dead_code)]
mod gp106_sec2_exec;

mod clock {
    pub struct LinuxClock;
    impl LinuxClock {
        pub fn monotonic_ns(&self) -> u64 {
            1
        }
    }
}
mod scheduling {
    use nv_rs_abi::NvStatus;
    pub struct LinuxScheduling;
    impl LinuxScheduling {
        pub fn delay_us(&mut self, _us: u32) -> Result<NvStatus, NvStatus> {
            Ok(NvStatus::OK)
        }
    }
}

mod rmapi_node {
    pub unsafe fn gp106_publish_facts_locked(
        _: u32,
        _: u64,
        publish: impl FnOnce() -> Result<(), i32>,
    ) -> Result<(), i32> {
        publish()
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn nv_rs_pci_gpu_id(_: *mut c_void) -> u32 {
    0
}
#[unsafe(no_mangle)]
unsafe extern "C" fn nv_rs_rmapi_node_lock() {}
#[unsafe(no_mangle)]
unsafe extern "C" fn nv_rs_rmapi_node_unlock() {}
#[unsafe(no_mangle)]
unsafe extern "C" fn nv_rs_pci_bar2_map(_: *mut c_void, _: u64) -> i32 {
    -95
}
#[unsafe(no_mangle)]
unsafe extern "C" fn nv_rs_pci_bar2_unmap(_: *mut c_void) {}
#[unsafe(no_mangle)]
unsafe extern "C" fn nv_rs_pci_bar2_read32(_: *mut c_void, _: u64, _: *mut u32) -> i32 {
    -95
}
#[unsafe(no_mangle)]
unsafe extern "C" fn nv_rs_pci_bar2_write32(_: *mut c_void, _: u64, _: u32) -> i32 {
    -95
}

fn prepared() -> gp106_acr_resources::Prepared {
    use firmware_pack::Storage;
    use gp106_acr_resources::{CpuImage, Prepared, WprMetadata};
    use nv_rs_core::{
        gpu::{
            firmware_pack::Pack, firmware_unpack::Workspace, gp106_wpr,
            lsf_entry::AllocationRequest, nvdec_hs_run::Layout,
        },
        mmu::{gp106_bootstrap::Heap, gp106_sec2, pramin, vram},
    };
    struct Card;
    impl pramin::Registers for Card {
        fn read32(&mut self, at: u32) -> Result<u32, NvStatus> {
            Ok(match at {
                0x100ce0 => 0x6a,
                0x12006c => 6,
                0x100cd0 | 0x100cd4 => 0,
                _ => panic!("read {at:x}"),
            })
        }
        fn write32(&mut self, at: u32, _: u32) -> Result<(), NvStatus> {
            assert!(matches!(at, 0x100cd0 | 0x100cd4));
            Ok(())
        }
    }
    let facts = vram::Probe::new().discover(&mut Card).unwrap();
    let mut heap = Heap::new(facts).unwrap();
    let bytes = std::fs::read("target/firmware/nvidia-rs/580.178.04/gp106-acr.fw").unwrap();
    let pack = Pack::parse(&bytes).unwrap();
    let mut workspace = Box::new(Workspace::new());
    let mut scratch = vec![0; gp106_wpr::scratch_bytes(&pack).unwrap()];
    let meta = Storage::zeroed(core::mem::size_of::<WprMetadata>()).unwrap();
    let metadata = unsafe { &mut *meta.pointer.cast::<WprMetadata>().as_ptr() };
    metadata.request = AllocationRequest::for_lsf(0x82000, false, false, false).unwrap();
    metadata.inputs = gp106_wpr::Inputs {
        region_base: 0,
        debug_word: 0,
        pmu_hwcfg: 0x20000,
        sec2_hwcfg: 0x20000,
    };
    metadata.upload_window = pramin::Window::new();
    let cpu = CpuImage {
        image: Storage::zeroed(0x4300).unwrap(),
        loader: Storage::zeroed(0x300).unwrap(),
        wpr: Storage::zeroed(0xa0000).unwrap(),
        wpr_metadata: meta,
        sec2: Storage::zeroed(gp106_sec2::STORAGE_BYTES).unwrap(),
        layout: Layout([0, 0x100, 0x2b00, 0x1000, 1, 0x100, 0x2a00, 0x100, 0]),
        image_bytes: 0x4300,
        loader_entry: 0xfd,
        loader_bytes: 0x200,
    };
    Prepared::reserve(cpu, &mut heap, &pack, &mut workspace, &mut scratch).unwrap()
}

#[test]
fn acr_owner_retains_partial_flush_and_blocks_idle_deactivation() {
    let (lease, mut io) = context();
    let mut acr = prepared();
    assert!(acr.can_deactivate());
    unsafe {
        fixture_fail_nth_dma(1);
    }
    assert!(unsafe { acr.prepare_flush(&lease, &io) }.is_err());
    assert!(!acr.can_deactivate());
    assert_eq!(unsafe { fixture_live_dma() }, 0);
    unsafe { acr.prepare_flush(&lease, &io) }.unwrap();
    assert_eq!(unsafe { fixture_live_dma() }, 1);
    assert_eq!(*lease.pins.borrow(), 2);
    let foreign = gpu::GpuLease {
        pci: 2usize as *mut c_void,
        pins: Rc::new(RefCell::new(1)),
    };
    assert_eq!(
        unsafe { acr.prepare_flush(&foreign, &io) },
        Err(gp106_flush::Error::Foreign)
    );
    io.pci = foreign.pci;
    assert_eq!(
        unsafe { acr.prepare_flush(&foreign, &io) },
        Err(gp106_flush::Error::Foreign)
    );
    io.pci = lease.pci;
    assert_eq!(unsafe { fixture_live_dma() }, 1);
    // Uploaded is a controlled CPU-state fixture here; production uploading is
    // exercised by the separate full runtime-pool fixture.
    assert_eq!(acr.program_flush(&mut io), Err(gp106_flush::Error::State));
    assert!(io.calls.is_empty());
    unsafe {
        (&mut *acr
            .cpu
            .wpr_metadata
            .pointer
            .cast::<gp106_acr_resources::WprMetadata>()
            .as_ptr())
            .uploaded = true;
    }
    acr.program_flush(&mut io).unwrap();
    io.fail_at = Some(io.calls.len() + 1);
    assert!(unsafe { acr.retire_flush(&mut io) }.is_err());
    assert!(!acr.can_deactivate());
    assert_eq!(unsafe { fixture_live_dma() }, 1);
    io.fail_at = None;
    drop(unsafe { acr.retire_flush(&mut io) }.unwrap());
    assert!(acr.can_deactivate());
    assert!(unsafe { acr.retire_flush(&mut io) }.unwrap().is_none());
    drop(acr);
    finish(lease);
}

#[test]
fn owner_pool_retains_slot_with_unretired_flush_across_deactivate() {
    use firmware_pack::Storage;
    use gp106_acr_resources::{CpuImage, WprMetadata};
    use nv_rs_core::{
        gpu::{
            firmware_pack::Pack, firmware_unpack::Workspace, gp106_wpr,
            lsf_entry::AllocationRequest, nvdec_hs_run::Layout,
        },
        mmu::{gp106_sec2, pramin, vram},
    };
    struct Card;
    impl pramin::Registers for Card {
        fn read32(&mut self, at: u32) -> Result<u32, NvStatus> {
            Ok(match at {
                0x100ce0 => 0x6a,
                0x12006c => 6,
                0x100cd0 | 0x100cd4 => 0,
                _ => panic!("read {at:x}"),
            })
        }
        fn write32(&mut self, at: u32, _: u32) -> Result<(), NvStatus> {
            assert!(matches!(at, 0x100cd0 | 0x100cd4));
            Ok(())
        }
    }
    let (lease, mut io) = context();
    let facts = vram::Probe::new().discover(&mut Card).unwrap();
    let mut pool = Box::new(gp106_owner::Pool::new());
    pool.prepare_memory(0, lease.pci, facts).unwrap();
    let bytes = std::fs::read("target/firmware/nvidia-rs/580.178.04/gp106-acr.fw").unwrap();
    let pack = Pack::parse(&bytes).unwrap();
    let mut workspace = Box::new(Workspace::new());
    let mut scratch = vec![0; gp106_wpr::scratch_bytes(&pack).unwrap()];
    let meta = Storage::zeroed(core::mem::size_of::<WprMetadata>()).unwrap();
    let metadata = unsafe { &mut *meta.pointer.cast::<WprMetadata>().as_ptr() };
    metadata.request = AllocationRequest::for_lsf(0x82000, false, false, false).unwrap();
    metadata.inputs = gp106_wpr::Inputs {
        region_base: 0,
        debug_word: 0,
        pmu_hwcfg: 0x20000,
        sec2_hwcfg: 0x20000,
    };
    metadata.upload_window = pramin::Window::new();
    let cpu = CpuImage {
        image: Storage::zeroed(0x4300).unwrap(),
        loader: Storage::zeroed(0x300).unwrap(),
        wpr: Storage::zeroed(0xa0000).unwrap(),
        wpr_metadata: meta,
        sec2: Storage::zeroed(gp106_sec2::STORAGE_BYTES).unwrap(),
        layout: Layout([0, 0x100, 0x2b00, 0x1000, 1, 0x100, 0x2a00, 0x100, 0]),
        image_bytes: 0x4300,
        loader_entry: 0xfd,
        loader_bytes: 0x200,
    };
    pool.prepare_acr(0, lease.pci, cpu, &pack, &mut workspace, &mut scratch)
        .unwrap();
    pool.with_acr(0, lease.pci, |owner| unsafe {
        owner.prepare_flush(&lease, &io)
    })
    .unwrap()
    .unwrap();
    assert_eq!(unsafe { fixture_live_dma() }, 1);
    // Both per-GPU removal and shutdown must retain the slot while flush DMA is live.
    pool.deactivate_gpu(0);
    pool.deactivate_all();
    assert!(pool.memory_ready(0, lease.pci));
    assert!(pool.acr_prepared(0, lease.pci));
    assert_eq!(pool.prepare_memory(0, lease.pci, facts), Err(-16));
    let pin = pool
        .with_acr(0, lease.pci, |owner| unsafe { owner.retire_flush(&mut io) })
        .unwrap()
        .unwrap();
    drop(pin);
    pool.deactivate_gpu(0);
    assert!(!pool.memory_ready(0, lease.pci));
    assert!(!pool.acr_prepared(0, lease.pci));
    finish(lease);
}
