//! Owned GP106 PF flush backing for the selected successful _nv041625rm path.
//! Linux DMA supplies a coherent page within the probe's 32-bit DMA domain;
//! RM descriptor creation/retry and process-wide DMA-mask changes are not used.
//! Explicit retirement requires completed flushes and the same operation guard.
use crate::{
    dma::LinuxDma,
    gpu::{GpuLease, LockedGpuRegisters},
};
use core::mem::ManuallyDrop;
use nv_rs_abi::NvStatus;
use nv_rs_core::dma::{Backend, BackendError, Backing, DeviceMapping};
use nv_rs_core::gpu::registers::RegisterIo;

const REGISTER: u32 = 0x100c10;
const PAGE: u64 = 0x1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Error {
    Gpu(i32),
    Dma(BackendError),
    Register(NvStatus),
    Foreign,
    State,
    Address,
    Timeout,
}

impl Error {
    pub(crate) fn errno(self) -> i32 {
        match self {
            Self::Gpu(errno) | Self::Dma(BackendError(errno)) => errno,
            Self::Register(_) => -5,
            Self::Foreign => -19,
            Self::State => -16,
            Self::Address => -34,
            Self::Timeout => -110,
        }
    }
}

/// The GPU/module pin and DMA allocation survive accidental loss of this owner.
/// No freeing Drop can return a page while the register might still name it.
/// Return the final GPU pin from close and drop it after releasing the guard.
pub(crate) struct FlushPage {
    gpu: Option<ManuallyDrop<GpuLease>>,
    dma: LinuxDma,
    backing: Option<Backing>,
    mapping: Option<DeviceMapping>,
    saved: Option<u32>,
    exposed: bool,
    programmed: bool,
    retiring: bool,
}
impl FlushPage {
    /// # Safety
    /// The lease and guard belong to the admitted ordinary GP106 physical PF.
    /// Caller serializes DMA preparation against removal and configuration;
    /// the negotiated DMA domain is the probe's existing 32-bit domain.
    pub(crate) unsafe fn new(lease: &GpuLease, guard: &LockedGpuRegisters) -> Result<Self, Error> {
        if lease.pci_token() != guard.pci_token() {
            return Err(Error::Foreign);
        }
        let gpu = lease.try_clone().map_err(Error::Gpu)?;
        let dma = unsafe { LinuxDma::from_owned_pci(lease.pci_token(), 32) }.map_err(Error::Dma)?;
        Ok(Self {
            gpu: Some(ManuallyDrop::new(gpu)),
            dma,
            backing: None,
            mapping: None,
            saved: None,
            exposed: false,
            programmed: false,
            retiring: false,
        })
    }
    fn same_gpu(&self, guard: &LockedGpuRegisters) -> Result<(), Error> {
        if self
            .gpu
            .as_ref()
            .is_some_and(|gpu| gpu.pci_token() == guard.pci_token())
        {
            Ok(())
        } else {
            Err(Error::Foreign)
        }
    }
    pub(crate) fn prepare_for(
        &mut self,
        lease: &GpuLease,
        guard: &LockedGpuRegisters,
    ) -> Result<(), Error> {
        self.same_gpu(guard)?;
        if lease.pci_token() != guard.pci_token() {
            return Err(Error::Foreign);
        }
        self.prepare()
    }
    pub(crate) fn address(&self) -> Option<u64> {
        self.mapping.map(|mapping| mapping.address)
    }
    pub(crate) fn programmed(&self) -> bool {
        self.programmed
    }
    /// Allocation/map failures retain completed stages; retry never duplicates
    /// an existing allocation. No register or engine is touched by preparation.
    pub(crate) fn prepare(&mut self) -> Result<(), Error> {
        if self.retiring || self.gpu.is_none() {
            return Err(Error::State);
        }
        if self.backing.is_none() {
            self.backing = Some(self.dma.allocate(PAGE, PAGE).map_err(Error::Dma)?);
        }
        let backing = self.backing.as_ref().ok_or(Error::State)?;
        if self.mapping.is_none() {
            self.mapping = Some(self.dma.map(backing).map_err(Error::Dma)?);
        }
        let mapping = self.mapping.as_ref().ok_or(Error::State)?;
        // The original requests 0x100 alignment and checks the whole page fits
        // in 40 bits. Linux uses its stronger page alignment and 32-bit domain.
        if !backing.coherent
            || backing.bytes != PAGE
            || mapping.bytes != PAGE
            || mapping.address == 0
            || mapping.address & 0xff != 0
            || !mapping
                .address
                .checked_add(PAGE - 1)
                .is_some_and(|last| last < 1 << 40)
        {
            return Err(Error::Address);
        }
        Ok(())
    }
    /// _nv041625rm's existing-owned-page sequence: read, then write address>>8.
    /// The first value is saved before any attempted write. Failed writes may
    /// have reached hardware, so backing remains exposed until restoration.
    pub(crate) fn program(&mut self, guard: &mut LockedGpuRegisters) -> Result<(), Error> {
        self.same_gpu(guard)?;
        if self.retiring {
            return Err(Error::State);
        }
        self.prepare()?;
        let address = self.address().ok_or(Error::State)?;
        let found = guard.read32(REGISTER).map_err(Error::Register)?;
        if self.saved.is_none() {
            self.saved = Some(found);
        }
        self.exposed = true;
        self.programmed = false;
        guard
            .write32(REGISTER, (address >> 8) as u32)
            .map_err(Error::Register)?;
        self.programmed = true;
        Ok(())
    }

    /// Check completion without issuing another request. The low two bits are
    /// the framebuffer-flush busy field polled by _nv018613rm.
    pub(crate) fn wait_idle(
        &self,
        guard: &mut LockedGpuRegisters,
        default_us: u32,
    ) -> Result<(), Error> {
        self.same_gpu(guard)?;
        if !self.exposed {
            return Ok(());
        }
        let deadline = crate::clock::LinuxClock
            .monotonic_ns()
            .saturating_add(u64::from(default_us) * 1000);
        loop {
            let value = guard.read32(0x70000).map_err(Error::Register)?;
            if value == u32::MAX || value & 0xfff0_0000 == 0xbad0_0000 {
                return Err(Error::Register(NvStatus(0xffff)));
            }
            if value & 3 == 0 {
                return Ok(());
            }
            if crate::clock::LinuxClock.monotonic_ns() >= deadline {
                return Err(Error::Timeout);
            }
        }
    }
    /// # Safety
    /// Under this same GPU's operation guard, every request that could use this
    /// page has completed; no other flush producer/register writer may race.
    /// Halt of SEC2 alone does not establish completion of framebuffer flushes.
    /// The caller owns the old register target for as long as it is restored.
    /// After success drop the returned GPU pin outside the operation guard.
    pub(crate) unsafe fn close_after_quiescence(
        &mut self,
        guard: &mut LockedGpuRegisters,
    ) -> Result<Option<GpuLease>, Error> {
        unsafe { self.close(guard, true) }
    }

    /// # Safety
    /// Same quiescence and exclusion requirements as close_after_quiescence.
    /// First-open owns no previous DMA target and clears the register.
    pub(crate) unsafe fn close(
        &mut self,
        guard: &mut LockedGpuRegisters,
        restore_saved: bool,
    ) -> Result<Option<GpuLease>, Error> {
        if self.gpu.is_none() {
            return Ok(None);
        }
        self.same_gpu(guard)?;
        self.retiring = true;
        self.programmed = false;
        if self.exposed {
            let address = if restore_saved {
                self.saved.ok_or(Error::State)?
            } else {
                0
            };
            guard.write32(REGISTER, address).map_err(Error::Register)?;
            if !restore_saved && guard.read32(REGISTER).map_err(Error::Register)? != 0 {
                return Err(Error::Register(NvStatus(0xffff)));
            }
            self.exposed = false;
            self.saved = None;
        }
        if let Some(mapping) = self.mapping.as_ref() {
            self.dma
                .unmap(self.backing.as_ref().ok_or(Error::State)?, mapping)
                .map_err(Error::Dma)?;
            self.mapping = None;
        }
        if let Some(backing) = self.backing.as_ref() {
            self.dma.release(backing).map_err(Error::Dma)?;
            self.backing = None;
        }
        self.dma.close_in_place().map_err(Error::Dma)?;
        Ok(self.gpu.take().map(ManuallyDrop::into_inner))
    }
}
