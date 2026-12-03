use super::*;
use nv_rs_core::gpu::timeout::GpuId;
use std::sync::atomic::Ordering;

unsafe extern "C" {
    fn fixture_pci_create() -> *mut c_void;
    fn fixture_pci_close(pci: *mut c_void) -> i32;
    fn fixture_flush_address(address: u64);
    fn fixture_live_dma() -> u32;
    fn fixture_fail_nth_dma(n: u32);
}

const DMA: u32 = 0x123450;

struct Runtime {
    lease: gpu::GpuLease,
}

impl Runtime {
    fn new() -> Self {
        let pci = unsafe { fixture_pci_create() };
        assert!(!pci.is_null());
        Self::attach(pci)
    }

    /// First-open preparation of an existing device: bootstrap memory, firmware,
    /// the retained ACR owner and the register model.
    fn attach(pci: *mut c_void) -> Self {
        PRIMARY_PCI.store(pci as usize, Ordering::Relaxed);
        unsafe { fixture_flush_address(u64::from(DMA) << 8) };
        Bar2World::reset();
        LOCKS.lock().unwrap().listed_gpus.insert(0);
        unsafe { gp106_owner::prepare_memory(pci, facts()) }.unwrap();
        let bytes = std::fs::read("target/firmware/nvidia-rs/580.178.04/gp106-acr.fw").unwrap();
        {
            let mut firmware = FIRMWARE.lock().unwrap();
            firmware.0 = bytes;
            firmware.1 = 0;
        }
        gp106_bringup::prepare(&gpu::GpuLease::for_prepare(pci)).unwrap();
        let (primary, bytes, mask) = unsafe {
            gp106_owner::with_acr(pci, |owner| {
                let metadata = owner.cpu.wpr_meta();
                (
                    metadata.primary.as_ref().unwrap().address(),
                    metadata.request.allocation_bytes,
                    metadata.request.attributes[1],
                )
            })
        }
        .unwrap();
        let mut bus = RunBus::new();
        bus.regs.insert(0x100c10, 0x7654321);
        bus.regs.insert(0x2a78, 0x80);
        bus.region_data[1] = mask;
        bus.region_data[2] = (primary >> 12) as u32;
        bus.region_data[3] = ((primary + u64::from(bytes) - 0x20000) >> 12) as u32;
        bus.region_data[4] = 1;
        install(bus);
        Self {
            lease: gpu::GpuLease::for_run(pci),
        }
    }

    fn boot(&self) -> Result<(), i32> {
        let gpu = GpuId(0);
        let default_us = 2_000;
        gp106_bringup::boot(&self.lease, gpu, default_us, |acr, heap, registers| {
            gp106_sec2_exec::execute(
                acr,
                heap,
                registers,
                self.lease.pci,
                gpu,
                default_us,
                gp106_sec2_exec::Admission::physical_pf(),
            )
        })
    }

    fn certified(&self) -> bool {
        unsafe { gp106_owner::acr_certified(self.lease.pci) }
    }

    fn cleanup_pending(&self) -> bool {
        unsafe { gp106_owner::with_acr(self.lease.pci, |acr| acr.cpu.wpr_meta().runtime_cleanup) }
            .unwrap()
    }

    fn diagnostics(&self) -> Option<gp106_sec2_exec::Diagnostics> {
        unsafe { gp106_owner::diagnostics(self.lease.pci) }
    }

    fn verify_clean(&self) {
        assert!(!self.cleanup_pending());
        assert!(!BAR2.lock().unwrap().mapped);
        assert_eq!(unsafe { gp106_owner::bar2_state(self.lease.pci) }, None);
        assert_eq!(unsafe { fixture_live_dma() }, 0);
    }

    fn finish(self) {
        self.verify_clean();
        unsafe {
            nv_rs_rmapi_node_lock();
            gp106_owner::deactivate_gpu_locked(0);
            nv_rs_rmapi_node_unlock();
        }
        assert!(STORAGE.lock().unwrap().is_empty());
        assert_eq!(unsafe { fixture_pci_close(self.lease.pci) }, 0);
        PRIMARY_PCI.store(1, Ordering::Relaxed);
    }
}

fn change(f: impl FnOnce(&mut RunBus)) {
    with_run_bus(f).unwrap()
}

fn cpu_starts(bus: &RunBus) -> usize {
    bus.writes
        .iter()
        .filter(|&&(offset, value)| offset == 0x87100 && value == 2)
        .count()
}

#[test]
fn first_open_uploads_flushes_binds_executes_verifies_and_retires_once() {
    let gpu = Runtime::new();
    LOCKS.lock().unwrap().trace.clear();
    assert_eq!(gpu.boot(), Ok(()));
    assert_eq!(
        LOCKS.lock().unwrap().trace,
        ["node_lock", "reg_lock", "reg_unlock", "node_unlock"]
    );
    assert!(gpu.certified());
    assert_eq!(gpu.diagnostics().unwrap().wpr_status, Some(NvStatus::OK));
    let count = model(|bus| {
        let find = |address, value| {
            bus.writes
                .iter()
                .position(|&write| write == (address, value))
                .unwrap()
        };
        let upload = bus
            .writes
            .iter()
            .position(|&(address, _)| (0x700000..0x800000).contains(&address))
            .unwrap();
        let flush = find(0x100c10, DMA);
        let bar2 = bus
            .writes
            .iter()
            .position(|&(address, value)| address == 0x1714 && value >> 30 == 3)
            .unwrap();
        let start = find(0x87100, 2);
        let irq = find(0x87004, SAVED_IRQ);
        let wpr = find(0x100cd4, 2);
        let release = find(0x100c10, 0);
        assert!(
            upload < flush
                && flush < bar2
                && bar2 < start
                && start < irq
                && irq < wpr
                && wpr < release
        );
        assert_eq!(cpu_starts(bus), 1);
        assert_eq!(bus.get(0x87004), SAVED_IRQ);
        let mailbox1 = bus
            .reads
            .iter()
            .position(|&address| address == 0x87044)
            .unwrap();
        assert_eq!(bus.reads[mailbox1 - 1], 0x87040);
        assert!(bus.reads[mailbox1 + 1..].contains(&0x100cd4));
        bus.writes.len()
    });
    assert_eq!(gpu.boot(), Ok(()));
    assert_eq!(model(|bus| bus.writes.len()), count);
    gpu.finish();
}

/// The runtime worker kthread turns a successful open that never parked into
/// -EIO, so the GP106 acceptance path has to park, both on the first open and
/// on a re-entry that only reruns the already certified owner.
#[test]
fn first_open_parks_the_runtime_worker_after_acceptance_and_on_reentry() {
    let gpu = Runtime::new();
    let events = std::cell::RefCell::new(vec![2, 1, 3, 2, 0]);
    let ticks = std::cell::Cell::new(0);
    let gr = std::cell::RefCell::new(Vec::new());
    let hshub = std::cell::RefCell::new(Vec::new());
    let park = |boot: Result<(), i32>| {
        gp106_bringup::park_after_boot(
            boot,
            || events.borrow_mut().remove(0),
            |rc| gr.borrow_mut().push(rc),
            |rc| hshub.borrow_mut().push(rc),
            || ticks.set(ticks.get() + 1),
        )
    };
    assert_eq!(park(gpu.boot()), Ok(()));
    assert!(gpu.certified());
    assert_eq!(ticks.get(), 2, "the silent seconds are served as ticks");
    assert_eq!(gr.borrow().as_slice(), &[-95], "no GP106 GR reset owner");
    assert_eq!(
        hshub.borrow().as_slice(),
        &[-95],
        "no GP106 display-hub owner"
    );
    assert!(
        events.borrow().is_empty(),
        "the park ends on the stop request"
    );
    // Re-entry hits the certified owner: the run does no MMIO and still parks.
    let untouched = model(|bus| (bus.total_writes, bus.total_reads));
    events.borrow_mut().extend([1, 0]);
    assert_eq!(park(gpu.boot()), Ok(()));
    assert_eq!(model(|bus| (bus.total_writes, bus.total_reads)), untouched);
    assert_eq!(gr.borrow().as_slice(), &[-95, -95]);
    // A failed boot keeps its errno and never parks.
    let polled = std::cell::Cell::new(false);
    assert_eq!(
        gp106_bringup::park_after_boot(
            Err(-110),
            || {
                polled.set(true);
                0
            },
            |_| polled.set(true),
            |_| polled.set(true),
            || polled.set(true),
        ),
        Err(-110)
    );
    assert!(!polled.get(), "a failed first open is reported, not parked");
    gpu.finish();
}

/// A power transition loses the SEC2 HS image, so the acceptance the host
/// cached cannot be reused: the next open must re-run the ACR rather than skip
/// the upload on the old certificate.
#[test]
fn pm_power_transition_invalidates_the_cached_acceptance() {
    let gpu = Runtime::new();
    assert_eq!(gpu.boot(), Ok(()));
    assert!(gpu.certified());
    assert_eq!(model(cpu_starts), 1);
    let pci = gpu.lease.pci;
    // The GPU powers down: the retained owner and its acceptance are dropped.
    unsafe { gp106_owner::invalidate_power_state(pci) };
    assert!(!unsafe { gp106_owner::memory_ready(pci) });
    assert!(!gpu.certified());
    assert!(
        STORAGE.lock().unwrap().is_empty(),
        "the retained images are released with the slot"
    );
    // The resumed device discovers memory and runs the ACR again. The register
    // model is rebuilt here, so a single HS start is the whole re-run: trusting
    // the old certificate would have left this bus untouched.
    let gpu = Runtime::attach(pci);
    assert!(!gpu.certified());
    assert_eq!(model(cpu_starts), 0);
    assert_eq!(gpu.boot(), Ok(()));
    assert!(gpu.certified());
    assert_eq!(model(cpu_starts), 1, "the resumed device runs the HS image");
    gpu.finish();

    // A run that was never retired keeps its resources and its re-entry guard:
    // a power transition must not turn a failed open into a success.
    let gpu = Runtime::new();
    change(|bus| {
        bus.halt_ok = false;
        bus.fail_stop = true;
        bus.flush_lodged = true;
    });
    assert_eq!(gpu.boot(), Err(-110));
    assert!(gpu.cleanup_pending());
    unsafe { gp106_owner::invalidate_power_state(gpu.lease.pci) };
    assert!(
        unsafe { gp106_owner::memory_ready(gpu.lease.pci) },
        "an unretired slot is kept"
    );
    change(|bus| {
        bus.fail_stop = false;
        bus.flush_lodged = false;
        bus.flush_busy = 0;
    });
    assert_eq!(gpu.boot(), Err(-110), "the stored failure still wins");
    gpu.finish();
}

#[test]
fn first_open_retries_pre_submission_after_flush_and_bar2_errors() {
    for scenario in 0..4 {
        let gpu = Runtime::new();
        change(|bus| match scenario {
            0 => unsafe { fixture_fail_nth_dma(1) },
            1 => bus.fail_write_at = Some((0x100c10, DMA)),
            2 => bus.fail_bar2_map = Some(-6),
            _ => bus.fail_write_at = Some((0x100cbc, 0x80000005)),
        });
        assert_eq!(gpu.boot(), Err([-12, -5, -6, -5][scenario]));
        assert!(gpu.diagnostics().is_none());
        assert!(!gpu.certified());
        assert_eq!(model(cpu_starts), 0);
        gpu.verify_clean();
        change(|bus| {
            bus.fail_write_at = None;
            bus.fail_bar2_map = None;
        });
        assert_eq!(gpu.boot(), Ok(()));
        assert_eq!(model(cpu_starts), 1);
        gpu.finish();
    }
}

#[test]
fn first_open_rejects_mailbox_wpr_and_loader_failures_without_resubmission() {
    for scenario in 0..3 {
        let gpu = Runtime::new();
        change(|bus| match scenario {
            0 => bus.mailboxes = (0xb, 7),
            1 => bus.region_data[3] += 1,
            _ => bus.fail_read_at = Some(0x87108),
        });
        assert_eq!(gpu.boot(), Err(-5));
        let observed = gpu.diagnostics().unwrap();
        assert_eq!(
            observed.wpr_status,
            (scenario == 1).then_some(NvStatus(0xffff))
        );
        assert_eq!(
            observed.mailbox_status,
            [Some(NvStatus(0xffff)), Some(NvStatus::OK), None][scenario]
        );
        if scenario == 0 {
            assert_eq!(observed.mailbox.unwrap().secondary, Some(7));
            assert!(!model(|bus| bus.reads.contains(&0x100cd4)));
        }
        assert_eq!(model(|bus| bus.get(0x87004)), SAVED_IRQ);
        assert_eq!(model(cpu_starts), usize::from(scenario < 2));
        assert!(!gpu.certified());
        gpu.verify_clean();
        change(|bus| bus.fail_read_at = None);
        let count = model(|bus| bus.writes.len());
        assert_eq!(gpu.boot(), Err(-5));
        assert_eq!(model(|bus| bus.writes.len()), count);
        gpu.finish();
    }
}

#[test]
fn first_open_retains_resources_until_stop_or_flush_quiescence_succeeds() {
    for halt in [true, false] {
        let gpu = Runtime::new();
        change(|bus| {
            bus.halt_ok = !halt;
            bus.fail_stop = halt;
            bus.flush_lodged = !halt;
        });
        assert_eq!(gpu.boot(), Err(-110));
        assert!(gpu.cleanup_pending());
        assert!(!gpu.certified());
        assert!(BAR2.lock().unwrap().mapped);
        assert_eq!(unsafe { fixture_live_dma() }, 1);
        change(|bus| {
            bus.fail_stop = false;
            bus.flush_lodged = false;
            bus.flush_busy = 0;
        });
        assert_eq!(gpu.boot(), Err(-110));
        assert_eq!(model(cpu_starts), usize::from(halt));
        assert_eq!(model(|bus| bus.get(0x87004)), SAVED_IRQ);
        gpu.finish();
    }
}

#[test]
fn first_open_withholds_certification_until_dma_register_can_be_cleared() {
    let gpu = Runtime::new();
    change(|bus| bus.fail_write_at = Some((0x100c10, 0)));
    assert_eq!(gpu.boot(), Err(-5));
    assert!(gpu.cleanup_pending());
    assert!(!gpu.certified());
    assert!(!BAR2.lock().unwrap().mapped);
    assert_eq!(unsafe { fixture_live_dma() }, 1);
    change(|bus| bus.fail_write_at = None);
    assert_eq!(gpu.boot(), Ok(()));
    assert!(gpu.certified());
    assert_eq!(model(cpu_starts), 1);
    gpu.finish();
}
