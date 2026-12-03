//! Production wait adapter + CPU owner + real Entry, with controlled OS/MMIO.
use super::*;
use nv_rs_core::gpu::{
    gp106_sec2_control as control, gp106_sec2_tlb as tlb,
    registers::RegisterIo,
    timeout::{self, Io},
};
use std::{
    cell::RefCell,
    rc::Rc,
    sync::atomic::{AtomicU64, Ordering},
};
static NOW: AtomicU64 = AtomicU64::new(100);
static STEP: AtomicU64 = AtomicU64::new(1);
static TICKS: AtomicU64 = AtomicU64::new(0);
type Audit = Rc<RefCell<Vec<String>>>;

#[unsafe(no_mangle)]
extern "C" fn nv_rs_clock_monotonic_ns() -> u64 {
    NOW.fetch_add(STEP.load(Ordering::Relaxed), Ordering::Relaxed)
}
#[unsafe(no_mangle)]
extern "C" fn nv_rs_clock_tick_resolution_ns() -> u64 {
    10_000_000
}
#[unsafe(no_mangle)]
extern "C" fn nv_rs_os_context() -> u32 {
    0
}
#[unsafe(no_mangle)]
extern "C" fn nv_rs_os_busy_us(us: u32) {
    NOW.fetch_add(u64::from(us) * 1000, Ordering::Relaxed);
}
#[unsafe(no_mangle)]
extern "C" fn nv_rs_os_busy_ms(ms: u32) {
    NOW.fetch_add(u64::from(ms) * 1_000_000, Ordering::Relaxed);
}
#[unsafe(no_mangle)]
extern "C" fn nv_rs_os_schedule_tick() {
    TICKS.fetch_add(1, Ordering::Relaxed);
}
#[unsafe(no_mangle)]
extern "C" fn nv_rs_os_illegal_yield() {
    panic!("unexpected atomic-context yield")
}

struct Diagnostics(Audit);
impl scheduling::Diagnostics for Diagnostics {
    fn print_node(&mut self, _: &Node) -> Result<(), NvStatus> {
        self.0.borrow_mut().push("node".into());
        Ok(())
    }
    fn configured_timeout(&mut self, ms: u64) -> Result<(), NvStatus> {
        self.0.borrow_mut().push(format!("timeout {ms}"));
        Ok(())
    }
    fn assert_timeout(&mut self) -> Result<(), NvStatus> {
        panic!("assert disabled by actual default")
    }
    fn log_yield(&mut self) -> Result<(), NvStatus> {
        self.0.borrow_mut().push("yield".into());
        Ok(())
    }
}
struct Hooks {
    audit: Audit,
    fail_journal: bool,
    fail_flush: bool,
}
impl gp106_wait::Hooks for Hooks {
    fn journal_timeout(&mut self, gpu: Option<GpuId>, line: u32) -> Result<(), NvStatus> {
        assert_eq!(gpu, Some(GpuId(17)));
        self.audit.borrow_mut().push(format!("journal {line:x}"));
        if self.fail_journal {
            Err(NvStatus(0x44))
        } else {
            Ok(())
        }
    }
    fn flush_timeout_diagnostic<R: RegisterIo>(
        &mut self,
        registers: &mut R,
        gpu: GpuId,
    ) -> Result<(), NvStatus> {
        // The wait adapter must hand the same register view to the hook; the
        // real 0x15f8 sequence is exercised by the GP106 runtime chain.
        let _ = registers;
        assert_eq!(gpu, GpuId(17));
        self.audit.borrow_mut().push("flush recovery".into());
        if self.fail_flush {
            Err(NvStatus(0x44))
        } else {
            Ok(())
        }
    }
}
#[derive(Default)]
struct Bus {
    halt_reads: u32,
    halt_after: u32,
    stuck_flush: bool,
    flush_recovery: u32,
    writes: Vec<(u32, u32)>,
    fail_read: bool,
}
impl RegisterIo for Bus {
    fn read32(&mut self, address: u32) -> Result<u32, NvStatus> {
        if self.fail_read {
            return Err(NvStatus(0x43));
        }
        Ok(match address {
            0x87100 => {
                self.halt_reads += 1;
                if self.halt_reads > self.halt_after {
                    0x10
                } else {
                    0
                }
            }
            0x100c80 => 0xff8000,
            0x70000 => {
                if self.stuck_flush {
                    3
                } else {
                    0
                }
            }
            0x15f8 => self.flush_recovery,
            _ => panic!("unexpected register {address:x}"),
        })
    }
    fn write32(&mut self, address: u32, value: u32) -> Result<(), NvStatus> {
        if address == 0x15f8 {
            self.flush_recovery = value;
        }
        self.writes.push((address, value));
        Ok(())
    }
}
type Services = scheduling::ThreadServices<Diagnostics>;
fn configured(
    test: impl FnOnce(
        &pf_software::PfSoftware,
        &mut timeout_runtime::Record,
        &Binding,
        &thread_state::Registry,
        &mut thread_state::Entry<'_>,
        &mut Services,
        Audit,
    ),
) {
    NOW.store(100, Ordering::Relaxed);
    STEP.store(1, Ordering::Relaxed);
    TICKS.store(0, Ordering::Relaxed);
    with_parent_profile(0x13, 6, 0x136a1000, |parent| {
        parent.bind_legacy_boot(0x136000a1, 0x136a1000, 0).unwrap();
        let registry =
            thread_state::Registry::new(database(), NonZeroU32::new(1).unwrap()).unwrap();
        let audit = Rc::new(RefCell::new(Vec::new()));
        let mut services = scheduling::ThreadServices::new(Diagnostics(audit.clone()));
        let mut entry = unsafe { registry.enter(0, 123, &mut services) }
            .unwrap()
            .unwrap();
        let identity = Binding {
            logical: parent.logical_base().unwrap(),
        };
        let mut record = timeout_runtime::Record::new();
        unsafe {
            record.bind(&identity).initialize(
                parent,
                &mut entry,
                &mut Os { calls: 0, fail: 0 },
                &mut services,
            )
        }
        .unwrap();
        test(
            parent,
            &mut record,
            &identity,
            &registry,
            &mut entry,
            &mut services,
            audit,
        );
    });
}
fn capture(
    record: &mut timeout_runtime::Record,
    identity: &Binding,
    parent: &pf_software::PfSoftware,
) -> gp106_wait::Inputs {
    gp106_wait::Inputs::capture(&record.bind(identity), parent).unwrap()
}

#[test]
fn gp106_wait_uses_real_default_thread_policy_and_propagates_journal_failure() {
    let _lock = LOCK.lock().unwrap();
    configured(
        |parent, record, identity, registry, entry, services, audit| {
            let mut hooks = Hooks {
                audit: audit.clone(),
                fail_journal: false,
                fail_flush: false,
            };
            let mut bus = Bus::default();
            let mut wait = unsafe {
                gp106_wait::Wait::new(
                    &mut bus,
                    capture(record, identity, parent),
                    registry,
                    entry,
                    services,
                    &mut hooks,
                )
            }
            .unwrap();
            let mut token = control::Io::timeout_start(&mut wait).unwrap();
            assert_eq!(token.flags(), timeout::OS_TIMER | timeout::USE_THREAD_STATE);
            // The actual node deadline expires before this later local deadline.
            NOW.store(token.remaining_or_deadline() - 1, Ordering::Relaxed);
            assert_eq!(
                control::Io::timeout_check(&mut wait, &mut token, 0x76),
                Ok(timeout::EXPIRED)
            );
            assert_ne!(token.flags() & timeout::THREAD_EXPIRED, 0);
            assert_eq!(token.flags() & timeout::LOCAL_EXPIRED, 0);
            assert!(audit.borrow().iter().any(|e| e == "timeout 4000"));
            assert!(audit.borrow().iter().any(|e| e == "journal 76"));
            assert!(TICKS.load(Ordering::Relaxed) > 0);
        },
    );
    configured(
        |parent, record, identity, registry, entry, services, audit| {
            let mut hooks = Hooks {
                audit: audit.clone(),
                fail_journal: true,
                fail_flush: false,
            };
            let mut bus = Bus {
                halt_after: 100,
                ..Default::default()
            };
            STEP.store(1_000_000_000, Ordering::Relaxed);
            let mut wait = unsafe {
                gp106_wait::Wait::new(
                    &mut bus,
                    capture(record, identity, parent),
                    registry,
                    entry,
                    services,
                    &mut hooks,
                )
            }
            .unwrap();
            assert_eq!(control::wait_halt(&mut wait), Err(NvStatus(0x44)));
            assert_eq!(
                audit.borrow().last().map(String::as_str),
                Some("journal 76")
            );
        },
    );
}

#[test]
fn gp106_wait_tlb_uses_local_bypass_timer_and_real_thread_reset() {
    let _lock = LOCK.lock().unwrap();
    configured(
        |parent, record, identity, registry, entry, services, audit| {
            let mut hooks = Hooks {
                audit: audit.clone(),
                fail_journal: false,
                fail_flush: false,
            };
            let mut bus = Bus::default();
            let before = entry.timeout_snapshot().non_compute;
            let mut wait = unsafe {
                gp106_wait::Wait::new(
                    &mut bus,
                    capture(record, identity, parent),
                    registry,
                    entry,
                    services,
                    &mut hooks,
                )
            }
            .unwrap();
            NOW.store(before + 10, Ordering::Relaxed);
            let mut token = tlb::Io::timeout_start(&mut wait, 0x105).unwrap();
            assert_eq!(token.flags(), 0x10d);
            assert_eq!(
                tlb::Io::timeout_check(&mut wait, &mut token, 0xb2),
                Ok(NvStatus::OK)
            );
            assert!(audit.borrow().is_empty());
            assert_eq!(tlb::Io::reset_thread_timeout(&mut wait), Ok(NvStatus::OK));
            assert_eq!(
                timeout::Io::thread_timeout(&mut wait, Some(GpuId(17))),
                Ok(NvStatus::OK)
            );
            let mapping = nv_rs_core::mmu::gp106_sec2::Mapping::new(
                [0x1000, 0x2000, 0x3000, 0x4000, 0x5000, 0x6000],
                0x800000,
                4096,
            )
            .unwrap();
            assert_eq!(
                tlb::publish(&mut wait, &mapping),
                Ok(tlb::Publication {
                    pre_flush: NvStatus::OK
                })
            );
            drop(wait);
            assert!(entry.timeout_snapshot().non_compute > before);
            assert_eq!(
                bus.writes,
                [
                    (0x70000, 1),
                    (0x100cb8, 0x20),
                    (0x100cec, 0),
                    (0x100cbc, 0x80000081),
                    (0x70000, 1)
                ]
            );
        },
    );
}

#[test]
fn gp106_wait_keeps_flush_recovery_error_distinct_from_executed_timeout() {
    let _lock = LOCK.lock().unwrap();
    for fail in [false, true] {
        configured(
            |parent, record, identity, registry, entry, services, audit| {
                let mut hooks = Hooks {
                    audit: audit.clone(),
                    fail_journal: false,
                    fail_flush: fail,
                };
                let mut bus = Bus {
                    stuck_flush: true,
                    ..Default::default()
                };
                STEP.store(1_000_000_000, Ordering::Relaxed);
                let mut wait = unsafe {
                    gp106_wait::Wait::new(
                        &mut bus,
                        capture(record, identity, parent),
                        registry,
                        entry,
                        services,
                        &mut hooks,
                    )
                }
                .unwrap();
                let mapping = nv_rs_core::mmu::gp106_sec2::Mapping::new(
                    [0x1000, 0x2000, 0x3000, 0x4000, 0x5000, 0x6000],
                    0x800000,
                    4096,
                )
                .unwrap();
                let result = tlb::invalidate(&mut wait, &mapping);
                if fail {
                    assert_eq!(result, Err(tlb::Error::Service(NvStatus(0x44))));
                } else {
                    assert_eq!(
                        result,
                        Err(tlb::Error::Executed {
                            phase: tlb::Phase::Flush,
                            status: timeout::EXPIRED
                        })
                    );
                }
                assert_eq!(
                    audit.borrow().last().map(String::as_str),
                    Some("flush recovery")
                );
            },
        );
    }
}

#[test]
fn gp106_wait_rejects_foreign_entry_and_unconfigured_owner_without_mmio() {
    let _lock = LOCK.lock().unwrap();
    configured(
        |parent, record, identity, registry, entry, services, audit| {
            let other = thread_state::Registry::new(
                registry.timeout_database(),
                NonZeroU32::new(1).unwrap(),
            )
            .unwrap();
            let mut hooks = Hooks {
                audit,
                fail_journal: false,
                fail_flush: false,
            };
            let mut bus = Bus::default();
            assert!(matches!(
                unsafe {
                    gp106_wait::Wait::new(
                        &mut bus,
                        capture(record, identity, parent),
                        &other,
                        entry,
                        services,
                        &mut hooks,
                    )
                },
                Err(timeout::INVALID_STATE)
            ));
            let mut fresh = timeout_runtime::Record::new();
            assert!(matches!(
                gp106_wait::Inputs::capture(&fresh.bind(identity), parent),
                Err(timeout_runtime::Error::Quarantined)
            ));
            let mut wait = unsafe {
                gp106_wait::Wait::new(
                    &mut bus,
                    capture(record, identity, parent),
                    registry,
                    entry,
                    services,
                    &mut hooks,
                )
            }
            .unwrap();
            assert!(matches!(
                wait.gpu_state(GpuId(18)),
                Err(timeout::INVALID_STATE)
            ));
            assert_eq!(
                wait.thread_timeout(Some(GpuId(18))),
                Err(timeout::INVALID_STATE)
            );
            drop(wait);
            assert!(bus.writes.is_empty());
            assert_eq!(bus.halt_reads, 0);
        },
    );
}

#[test]
fn gp106_wait_with_early_hooks_runs_0x15f8_diagnostic_idempotently() {
    let _lock = LOCK.lock().unwrap();
    configured(
        |parent, record, identity, registry, entry, services, _audit| {
            STEP.store(1_000_000_000, Ordering::Relaxed);
            let mut hooks = nv_rs_core::gpu::gp106_early::EarlyHooks::default();
            let mut bus = Bus {
                stuck_flush: true,
                ..Bus::default()
            };
            let mut wait = unsafe {
                gp106_wait::Wait::new(
                    &mut bus,
                    capture(record, identity, parent),
                    registry,
                    entry,
                    services,
                    &mut hooks,
                )
            }
            .unwrap();
            let mapping = nv_rs_core::mmu::gp106_sec2::Mapping::new(
                [0x1000, 0x2000, 0x3000, 0x4000, 0x5000, 0x6000],
                0x10_0000,
                0x1000,
            )
            .unwrap();
            // `publish` runs pre-flush (first timeout -> 0x15f8 0->1,
            // recovery_requested=1) then invalidate's post-flush (second
            // timeout -> 0x15f8 already 1, recovery_already_set=1) and returns
            // Executed { Flush, 0x65 }.
            assert_eq!(
                tlb::publish(&mut wait, &mapping),
                Err(tlb::Error::Executed {
                    phase: tlb::Phase::Flush,
                    status: control::TIMEOUT,
                })
            );
            drop(wait);
            assert_eq!(hooks.audit.recovery_requested, 1);
            assert_eq!(hooks.audit.recovery_already_set, 1);
            assert!(hooks.audit.journal_absent >= 2);
            assert_eq!(
                bus.writes
                    .iter()
                    .filter(|&&(reg, val)| reg == 0x15f8 && val == 1)
                    .count(),
                2
            );
        },
    );
}
