//! GP106 SEC2 waits over the configured CPU owner and actual current RM Entry.
//! The caller holds one operation guard for the complete borrow. Journal and
//! flush-recovery effects are supplied explicitly by the same startup owner.
use crate::{pf_software::PfSoftware, thread_state, timeout_runtime};
use nv_rs_abi::NvStatus;
use nv_rs_core::gpu::{
    gp106_sec2_control, gp106_sec2_tlb,
    registers::RegisterIo,
    thread_timeout::{self, Services},
    timeout::{self, Data, GpuId, GpuState, Token},
};

pub(crate) struct Inputs {
    data: Data,
    state: GpuState,
    instance: u32,
}
impl Inputs {
    pub(crate) fn timing(&self) -> Result<(GpuId, u32), NvStatus> {
        Ok((
            self.data.gpu.ok_or(timeout::INVALID_STATE)?,
            self.data.default_us,
        ))
    }

    /// Reads only the actual configured record and its retained identity.
    /// Parent reset/connection fields remain stable under the operation guard.
    pub(crate) fn capture<I: timeout_runtime::Identity>(
        operation: &timeout_runtime::Operation<'_, I>,
        parent: &PfSoftware,
    ) -> Result<Self, timeout_runtime::Error> {
        let profile = parent.profile().map_err(timeout_runtime::Error::Parent)?;
        if (profile.architecture, profile.implementation) != (0x13, 6) {
            return Err(timeout_runtime::Error::Service(NvStatus::NOT_SUPPORTED));
        }
        let fields = parent
            .timeout_fields()
            .map_err(timeout_runtime::Error::Parent)?;
        let state = parent
            .timeout_gpu_state()
            .map_err(timeout_runtime::Error::Parent)?;
        operation.with_data(parent, |data| Self {
            data: Data {
                default_us: data.default_us,
                default_flags: data.default_flags,
                gpu: data.gpu,
            },
            state,
            instance: fields.instance,
        })
    }
}

pub(crate) trait Hooks {
    /// _nv059488rm's actual selected journal path, including a proven absent
    /// OBJJSNV branch when that is the system owner's real configuration.
    fn journal_timeout(&mut self, gpu: Option<GpuId>, line: u32) -> Result<(), NvStatus>;
    /// GPU+1a0 diagnostic/recovery reached only by an FB-flush timeout:
    /// _nv030987rm -> _nv013562rm(gpu, 1), which reads and writes BAR0 0x15f8.
    /// The register view is a generic parameter so the kernel module keeps a
    /// direct call instead of a dynamic dispatch.
    fn flush_timeout_diagnostic<R: RegisterIo>(
        &mut self,
        registers: &mut R,
        gpu: GpuId,
    ) -> Result<(), NvStatus>;
}

pub(crate) struct Wait<'a, 'entry, R, S, H> {
    registers: &'a mut R,
    current: &'a mut thread_state::Entry<'entry>,
    services: &'a mut S,
    hooks: &'a mut H,
    inputs: Inputs,
}
impl<'a, 'entry, R: RegisterIo, S: Services, H: Hooks> Wait<'a, 'entry, R, S, H> {
    /// # Safety
    /// `registers` is the held operation guard for the Inputs' retained GP106
    /// PF. Keep that owner pinned and its CPU/reset fields stable until this
    /// wait ends. `registry` is the initialized runtime registry used to
    /// configure the record; all callbacks reuse this operation, never relock.
    pub(crate) unsafe fn new(
        registers: &'a mut R,
        inputs: Inputs,
        registry: &thread_state::Registry,
        current: &'a mut thread_state::Entry<'entry>,
        services: &'a mut S,
        hooks: &'a mut H,
    ) -> Result<Self, NvStatus> {
        if !core::ptr::eq(registry, current.registry()) || inputs.data.gpu.is_none() {
            return Err(timeout::INVALID_STATE);
        }
        // GPU timer modes require a retained timer child/parent route. The
        // selected Linux OS modes are executed directly; no fallback deadline.
        if inputs.data.default_flags & (timeout::OS_TIMER | timeout::OS_DELAY) == 0 {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        current.snapshot()?;
        Ok(Self {
            registers,
            inputs,
            current,
            services,
            hooks,
        })
    }
    fn admit_gpu(&self, gpu: Option<GpuId>) -> Result<(), NvStatus> {
        if gpu.is_some() && gpu != self.inputs.data.gpu {
            return Err(timeout::INVALID_STATE);
        }
        Ok(())
    }
    fn data(&self) -> Data {
        Data {
            default_us: self.inputs.data.default_us,
            default_flags: self.inputs.data.default_flags,
            gpu: self.inputs.data.gpu,
        }
    }
    fn begin(&mut self, flags: u32) -> Result<Token, NvStatus> {
        let data = self.data();
        Token::start(self, &data, 0, flags)
    }
    fn check(&mut self, timer: &mut Token, line: u32) -> Result<NvStatus, NvStatus> {
        let data = self.data();
        timer.check(self, &data, line)
    }
}

impl<R, S> Wait<'_, '_, R, S, nv_rs_core::gpu::gp106_early::EarlyHooks> {
    pub(crate) fn early_audit(&self) -> nv_rs_core::gpu::gp106_early::Audit {
        self.hooks.audit
    }
}

impl<R: RegisterIo, S: Services, H: Hooks> RegisterIo for Wait<'_, '_, R, S, H> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.registers.read32(offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.registers.write32(offset, value)
    }
}
impl<R: RegisterIo, S: Services, H: Hooks> timeout::Io for Wait<'_, '_, R, S, H> {
    fn monotonic_ns(&mut self) -> Result<u64, NvStatus> {
        self.services.monotonic_ns()
    }
    fn tick_resolution_ns(&mut self) -> Result<u64, NvStatus> {
        Ok(crate::clock::LinuxClock.tick_resolution_ns())
    }
    fn gpu_state(&mut self, gpu: GpuId) -> Result<GpuState, NvStatus> {
        self.admit_gpu(Some(gpu))?;
        Ok(self.inputs.state)
    }
    fn timer_candidates(&mut self, _: GpuId) -> Result<timeout::TimerCandidates, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn gpu_time_ns(&mut self, _: GpuId) -> Result<u64, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn gpu_delay_ns(&mut self, _: GpuId, _: u64) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn os_delay_us(&mut self, us: u32) -> Result<(), NvStatus> {
        self.services.delay_us(us)
    }
    fn yield_cpu(&mut self, gpu: Option<GpuId>, quiet: bool) -> Result<(), NvStatus> {
        self.admit_gpu(gpu)?;
        self.current.yield_cpu(self.services, quiet)
    }
    fn thread_timeout(&mut self, gpu: Option<GpuId>) -> Result<NvStatus, NvStatus> {
        self.admit_gpu(gpu)?;
        let gpu = gpu.map(|id| thread_timeout::Gpu {
            id,
            instance: self.inputs.instance,
            attached_915: self.inputs.state.attached_915,
            reset_918: self.inputs.state.reset_918 as u8,
        });
        self.current.check_timeout(self.services, gpu, None)
    }
    fn journal_timeout(&mut self, gpu: Option<GpuId>, line: u32) -> Result<(), NvStatus> {
        self.admit_gpu(gpu)?;
        self.hooks.journal_timeout(gpu, line)
    }
    fn log_gpu_deadline(&mut self, _: u64, _: u64) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
}
impl<R: RegisterIo, S: Services, H: Hooks> gp106_sec2_control::Io for Wait<'_, '_, R, S, H> {
    type Timer = Token;
    fn timeout_start(&mut self) -> Result<Token, NvStatus> {
        self.begin(0)
    }
    fn timeout_check(&mut self, timer: &mut Token, line: u32) -> Result<NvStatus, NvStatus> {
        self.check(timer, line)
    }
    fn delay_us(&mut self, us: u32) -> Result<(), NvStatus> {
        self.services.delay_us(us)
    }
}
impl<R: RegisterIo, S: Services, H: Hooks> gp106_sec2_tlb::Io for Wait<'_, '_, R, S, H> {
    type Timer = Token;
    fn timeout_start(&mut self, flags: u32) -> Result<Token, NvStatus> {
        self.begin(flags)
    }
    fn timeout_check(&mut self, timer: &mut Token, line: u32) -> Result<NvStatus, NvStatus> {
        self.check(timer, line)
    }
    fn reset_thread_timeout(&mut self) -> Result<NvStatus, NvStatus> {
        self.current.reset_timeout(self.services)
    }
    fn flush_timeout_diagnostic(&mut self) -> Result<(), NvStatus> {
        let gpu = self.inputs.data.gpu.ok_or(timeout::INVALID_STATE)?;
        let registers = &mut *self.registers;
        self.hooks.flush_timeout_diagnostic(registers, gpu)
    }
}
