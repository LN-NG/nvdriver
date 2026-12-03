//! Kernel glue for the GP106 early-boot hooks.
//!
//! The behaviour lives in `nv_rs_core::gpu::gp106_early`, so the same code runs
//! in the kernel module and in the offline harnesses. This file only adapts it
//! to `gp106_wait::Hooks`, which the SEC2 waits call while they hold the
//! operation's register lease.
use nv_rs_abi::NvStatus;
use nv_rs_core::gpu::{gp106_early::EarlyHooks, registers::RegisterIo, timeout::GpuId};

impl crate::gp106_wait::Hooks for EarlyHooks {
    fn journal_timeout(&mut self, gpu: Option<GpuId>, line: u32) -> Result<(), NvStatus> {
        EarlyHooks::journal_timeout(self, gpu, line)
    }
    fn flush_timeout_diagnostic<R: RegisterIo>(
        &mut self,
        registers: &mut R,
        gpu: GpuId,
    ) -> Result<(), NvStatus> {
        EarlyHooks::flush_timeout_diagnostic(self, registers, gpu)
    }
}
