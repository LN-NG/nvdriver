//! CPU-prepared ACR/WPR data and owned VRAM reservations for one GP106 owner.
//! VID images have no Falcon consumer yet. An optional system-memory flush
//! owner requires explicit quiescence and retirement before idle deactivation.
use crate::firmware_pack::Storage;
use nv_rs_core::{
    gpu::nvdec_hs_run::Layout,
    mmu::{
        gp106_bar2_tables::{Inputs, Reservation, State},
        gp106_bootstrap::{Allocation, Heap},
        gp106_sec2,
    },
};

pub(crate) struct CpuImage {
    pub(crate) image: Storage,
    pub(crate) loader: Storage,
    pub(crate) wpr: Storage,
    pub(crate) wpr_metadata: Storage,
    pub(crate) sec2: Storage,
    pub(crate) layout: Layout,
    pub(crate) image_bytes: u32,
    pub(crate) loader_entry: u32,
    pub(crate) loader_bytes: u32,
}

/// Kept in CPU storage so publication never copies a large aggregate on the
/// kernel stack. Allocations remain owned until the whole bootstrap owner retires.
pub(crate) struct WprMetadata {
    pub(crate) request: nv_rs_core::gpu::lsf_entry::AllocationRequest,
    pub(crate) inputs: nv_rs_core::gpu::gp106_wpr::Inputs,
    pub(crate) composed: nv_rs_core::gpu::wpr_blob::Composed,
    pub(crate) primary: Option<Allocation>,
    pub(crate) shadow: Option<Allocation>,
    pub(crate) sec2_pages: [Option<Allocation>; gp106_sec2::PAGES],
    pub(crate) sec2_mapping: Option<gp106_sec2::Mapping>,
    pub(crate) dma_descriptor: [u8; 0x54],
    pub(crate) upload_window: nv_rs_core::mmu::pramin::Window,
    pub(crate) uploaded: bool,
    pub(crate) sec2_engine: Option<nv_rs_core::gpu::gp106_sec2_inputs::Sec2>,
    // Zeroed storage is valid: no FlushPage exists until flush_present is set.
    // Keep the large DMA owner out of Prepared's by-value publication path.
    flush: core::mem::MaybeUninit<crate::gp106_flush::FlushPage>,
    pub(crate) flush_present: bool,
    // Zeroed storage is valid here too: absent means the slot is never read.
    pub(crate) bar2: core::mem::MaybeUninit<Reservation>,
    pub(crate) bar2_present: bool,
    // The retained SEC2 HS run state, its removal progress and the acceptance
    // diagnostics. Only read when `run_present` says it was written.
    pub(crate) run: core::mem::MaybeUninit<crate::gp106_sec2_exec::Run>,
    pub(crate) run_present: bool,
    pub(crate) acr_certified: bool,
    /// The first-open result persists while cleanup is pending or SEC2 has
    /// already been submitted.
    pub(crate) runtime_error: i32,
    pub(crate) runtime_cleanup: bool,
}
impl CpuImage {
    /// Borrow only tag 0x12's transfer length from the retained decoded code
    /// allocation; its trailing decoded padding is not part of the loader.
    pub(crate) fn sec2_loader(
        &self,
        max_words: u32,
    ) -> Result<nv_rs_core::gpu::gp106_sec2_boot::Loader<'_>, i32> {
        let code = unsafe {
            core::slice::from_raw_parts(
                self.loader.pointer.as_ptr().cast(),
                self.loader_bytes as usize,
            )
        };
        nv_rs_core::gpu::gp106_sec2_boot::Loader::new(code, self.loader_entry, max_words)
            .map_err(|_| -22)
    }

    pub(crate) fn wpr_meta(&self) -> &WprMetadata {
        unsafe { &*self.wpr_metadata.pointer.cast::<WprMetadata>().as_ptr() }
    }
}
pub(crate) struct Prepared {
    pub(crate) cpu: CpuImage,
    pub(crate) allocation: Allocation,
}
impl Prepared {
    #[inline(never)]
    pub(crate) fn reserve(
        cpu: CpuImage,
        heap: &mut Heap,
        pack: &nv_rs_core::gpu::firmware_pack::Pack<'_>,
        workspace: &mut nv_rs_core::gpu::firmware_unpack::Workspace,
        scratch: &mut [u8],
    ) -> Result<Self, i32> {
        let allocation = heap
            .allocate(u64::from(cpu.image_bytes), 0x100)
            .map_err(|_| -12)?;
        let metadata = unsafe { &mut *cpu.wpr_metadata.pointer.cast::<WprMetadata>().as_ptr() };
        let bytes = u64::from(metadata.request.allocation_bytes);
        let alignment = u64::from(metadata.request.alignment);
        let wpr_allocation = match heap.allocate(bytes, alignment) {
            Ok(value) => value,
            Err(_) => {
                let _ = heap.release(allocation);
                return Err(-12);
            }
        };
        let shadow_allocation = match heap.allocate(bytes, alignment) {
            Ok(value) => value,
            Err(_) => {
                let _ = heap.release(wpr_allocation);
                let _ = heap.release(allocation);
                return Err(-12);
            }
        };
        metadata.inputs.region_base = wpr_allocation.address();
        // Storage was allocated and aligned by the preparation stage. All
        // Composed fields admit zero initialization and are overwritten by
        // compose_into before inspection. No allocation or MMIO in this gate.
        let result = unsafe {
            nv_rs_core::gpu::gp106_wpr::compose_into(
                pack,
                &metadata.inputs,
                workspace,
                scratch,
                core::slice::from_raw_parts_mut(
                    cpu.wpr.pointer.as_ptr().cast(),
                    metadata.request.logical_bytes as usize,
                ),
                &mut metadata.composed,
            )
        };
        if result.is_err() {
            let _ = heap.release(shadow_allocation);
            let _ = heap.release(wpr_allocation);
            let _ = heap.release(allocation);
            return Err(-22);
        }
        let result = prepare_sec2(&cpu, metadata, heap, &allocation).and_then(|_| {
            prepare_wpr_parameters(&cpu, metadata, &wpr_allocation, &shadow_allocation)
        });
        if let Err(error) = result {
            release_sec2(metadata, heap);
            let _ = heap.release(shadow_allocation);
            let _ = heap.release(wpr_allocation);
            let _ = heap.release(allocation);
            return Err(error);
        }
        metadata.primary = Some(wpr_allocation);
        metadata.shadow = Some(shadow_allocation);
        Ok(Self { cpu, allocation })
    }

    /// A slot may only retire when nothing still owns device state: the flush
    /// owner must be explicitly retired, the BAR2 reservation must be torn
    /// down, and SEC2 must not still be running unhalted against VRAM.
    pub(crate) fn can_deactivate(&self) -> bool {
        let metadata = self.cpu.wpr_meta();
        !metadata.flush_present && !metadata.bar2_present && !self.sec2_needs_stop()
    }

    pub(crate) fn sec2_needs_stop(&self) -> bool {
        self.run_state().is_some_and(|run| run.needs_stop())
    }
    /// Reserve the BAR2 plan and its two framebuffer ranges from this GPU's
    /// bootstrap heap. The plan is only usable once `activate` bound the space.
    pub(crate) fn prepare_bar2(&mut self, heap: &mut Heap, inputs: Inputs) -> Result<(), i32> {
        let metadata = self.metadata_mut();
        if metadata.bar2_present {
            return Err(-16);
        }
        Reservation::allocate_into(heap, inputs, &mut metadata.bar2).map_err(|error| {
            if error == nv_rs_abi::NvStatus::INSUFFICIENT_RESOURCES {
                -12
            } else {
                -22
            }
        })?;
        metadata.bar2_present = true;
        Ok(())
    }
    pub(crate) fn bar2_mut(&mut self) -> Option<&mut Reservation> {
        let metadata = self.metadata_mut();
        metadata
            .bar2_present
            .then(|| unsafe { metadata.bar2.assume_init_mut() })
    }
    /// The retained run state, if this owner ever started one.
    pub(crate) fn run_state(&self) -> Option<&crate::gp106_sec2_exec::Run> {
        let metadata = self.cpu.wpr_meta();
        metadata
            .run_present
            .then(|| unsafe { metadata.run.assume_init_ref() })
    }
    /// The diagnostics of the last run.
    pub(crate) fn diagnostics(&self) -> Option<crate::gp106_sec2_exec::Diagnostics> {
        self.run_state().map(|run| run.diagnostics)
    }
    /// Only a full MAILBOX0 + WPR match sets this.
    pub(crate) fn acr_certified(&self) -> bool {
        self.cpu.wpr_meta().acr_certified
    }
    pub(crate) fn bar2_state(&self) -> Option<State> {
        let metadata = self.cpu.wpr_meta();
        metadata
            .bar2_present
            .then(|| unsafe { metadata.bar2.assume_init_ref().state() })
    }
    /// Give the two ranges back once the space is torn down. A retained
    /// reservation refuses, so the caller keeps the failure it must retry.
    pub(crate) fn retire_bar2(&mut self, heap: &mut Heap) -> Result<(), i32> {
        let metadata = self.metadata_mut();
        if !metadata.bar2_present {
            return Ok(());
        }
        let reservation = unsafe { metadata.bar2.assume_init_mut() };
        if reservation.state().retained() {
            return Err(-16);
        }
        reservation.release(heap).map_err(|_| -16)?;
        unsafe { metadata.bar2.assume_init_drop() };
        metadata.bar2_present = false;
        Ok(())
    }
    /// The BAR2 plan by value, so a caller can borrow other state while the
    /// tables hold it.
    pub(crate) fn bar2_plan(&self) -> Option<nv_rs_core::mmu::bar2_setup::Plan> {
        let metadata = self.cpu.wpr_meta();
        metadata
            .bar2_present
            .then(|| unsafe { *metadata.bar2.assume_init_ref().plan() })
    }
    pub(crate) fn metadata_mut(&mut self) -> &mut WprMetadata {
        unsafe { &mut *self.cpu.wpr_metadata.pointer.cast::<WprMetadata>().as_ptr() }
    }
    /// No hardware writes. Save the owner before allocating so a partial DMA
    /// failure remains available for retry or explicit retirement.
    /// # Safety
    /// Same admitted GP106 PF, operation and DMA-domain contract as FlushPage::new.
    pub(crate) unsafe fn prepare_flush(
        &mut self,
        lease: &crate::gpu::GpuLease,
        guard: &crate::gpu::LockedGpuRegisters,
    ) -> Result<(), crate::gp106_flush::Error> {
        let metadata = self.metadata_mut();
        if !metadata.flush_present {
            metadata
                .flush
                .write(unsafe { crate::gp106_flush::FlushPage::new(lease, guard)? });
            metadata.flush_present = true;
        }
        unsafe { metadata.flush.assume_init_mut() }.prepare_for(lease, guard)
    }
    pub(crate) fn program_flush(
        &mut self,
        guard: &mut crate::gpu::LockedGpuRegisters,
    ) -> Result<(), crate::gp106_flush::Error> {
        let metadata = self.metadata_mut();
        if !metadata.uploaded || !metadata.flush_present {
            return Err(crate::gp106_flush::Error::State);
        }
        unsafe { metadata.flush.assume_init_mut().program(guard) }
    }
    pub(crate) fn flush_programmed(&self) -> bool {
        let metadata = self.cpu.wpr_meta();
        metadata.flush_present && unsafe { metadata.flush.assume_init_ref() }.programmed()
    }

    pub(crate) fn wait_flush_idle(
        &mut self,
        guard: &mut crate::gpu::LockedGpuRegisters,
        default_us: u32,
    ) -> Result<(), crate::gp106_flush::Error> {
        let metadata = self.metadata_mut();
        if metadata.flush_present {
            unsafe { metadata.flush.assume_init_ref() }.wait_idle(guard, default_us)?;
        }
        Ok(())
    }

    /// # Safety
    /// All framebuffer flushes using this owner have completed. Caller holds
    /// the same GPU operation guard and excludes other producers until restored.
    /// Drop the returned GPU pin only after releasing that guard.
    pub(crate) unsafe fn retire_flush(
        &mut self,
        guard: &mut crate::gpu::LockedGpuRegisters,
    ) -> Result<Option<crate::gpu::GpuLease>, crate::gp106_flush::Error> {
        unsafe { self.close_flush(guard, true) }
    }

    /// # Safety
    /// The runtime transaction has stopped SEC2 and all flushes have completed.
    pub(crate) unsafe fn close_flush(
        &mut self,
        guard: &mut crate::gpu::LockedGpuRegisters,
        restore_saved: bool,
    ) -> Result<Option<crate::gpu::GpuLease>, crate::gp106_flush::Error> {
        let metadata = self.metadata_mut();
        if !metadata.flush_present {
            return Ok(None);
        }
        let pin = unsafe {
            metadata
                .flush
                .assume_init_mut()
                .close(guard, restore_saved)?
        };
        unsafe { metadata.flush.assume_init_drop() };
        metadata.flush_present = false;
        Ok(pin)
    }

    pub(crate) fn upload<R: nv_rs_core::gpu::registers::RegisterIo>(
        &mut self,
        io: &mut R,
    ) -> Result<(), i32> {
        let metadata =
            unsafe { &mut *self.cpu.wpr_metadata.pointer.cast::<WprMetadata>().as_ptr() };
        if metadata.uploaded {
            return Ok(());
        }
        if metadata.sec2_engine.is_none() {
            let inputs =
                nv_rs_core::gpu::gp106_sec2_inputs::read(io).map_err(|error| match error {
                    nv_rs_core::gpu::gp106_sec2_inputs::Error::Register(_) => -5,
                    _ => -22,
                })?;
            metadata.sec2_engine = Some(inputs);
        }
        let mapping = metadata.sec2_mapping.as_ref().ok_or(-22)?;
        let primary = metadata.primary.as_ref().ok_or(-22)?;
        let shadow = metadata.shadow.as_ref().ok_or(-22)?;
        let image = unsafe {
            core::slice::from_raw_parts(
                self.cpu.image.pointer.as_ptr().cast(),
                self.cpu.image_bytes as usize,
            )
        };
        let wpr = unsafe {
            core::slice::from_raw_parts_mut(
                self.cpu.wpr.pointer.as_ptr().cast(),
                metadata.request.allocation_bytes as usize,
            )
        };
        let pages = unsafe {
            core::slice::from_raw_parts(
                self.cpu.sec2.pointer.as_ptr().cast(),
                gp106_sec2::STORAGE_BYTES,
            )
        };
        let result = nv_rs_core::gpu::gp106_upload::upload(
            io,
            &mut metadata.upload_window,
            mapping,
            nv_rs_core::gpu::gp106_acr::WprRegion {
                primary: primary.address(),
                shadow: shadow.address(),
                bytes: metadata.request.allocation_bytes,
                attributes: metadata.request.attributes,
            },
            nv_rs_core::gpu::gp106_upload::Images {
                hs: image,
                wpr,
                pages,
                logical_bytes: metadata.request.logical_bytes,
            },
        );
        if result.is_err() {
            let _ = nv_rs_core::gpu::gp106_upload::recover(io, &mut metadata.upload_window);
            return Err(-5);
        }
        metadata.uploaded = true;
        Ok(())
    }
}

pub(crate) fn prepare_wpr_parameters(
    cpu: &CpuImage,
    metadata: &WprMetadata,
    primary: &Allocation,
    shadow: &Allocation,
) -> Result<(), i32> {
    let image = unsafe {
        core::slice::from_raw_parts_mut(cpu.image.pointer.as_ptr().cast(), cpu.image_bytes as usize)
    };
    nv_rs_core::gpu::gp106_acr::patch_wpr(
        image,
        cpu.layout,
        nv_rs_core::gpu::gp106_acr::WprRegion {
            primary: primary.address(),
            shadow: shadow.address(),
            bytes: metadata.request.allocation_bytes,
            attributes: metadata.request.attributes,
        },
    )
    .map_err(|_| -22)
}

pub(crate) fn release_sec2(metadata: &mut WprMetadata, heap: &mut Heap) {
    metadata.sec2_mapping = None;
    for slot in metadata.sec2_pages.iter_mut().rev() {
        if let Some(allocation) = slot.take() {
            let _ = heap.release(allocation);
        }
    }
}

/// Stage CPU-only pages after all backing addresses are final. A failure
/// releases this function's reservations; no hardware reference can exist.
#[inline(never)]
pub(crate) fn prepare_sec2(
    cpu: &CpuImage,
    metadata: &mut WprMetadata,
    heap: &mut Heap,
    image: &Allocation,
) -> Result<(), i32> {
    let result = (|| {
        let mut addresses = [0; gp106_sec2::PAGES];
        for (slot, address) in metadata.sec2_pages.iter_mut().zip(addresses.iter_mut()) {
            let allocation = heap.allocate(0x1000, 0x1000).map_err(|_| -12)?;
            *address = allocation.address();
            *slot = Some(allocation);
        }
        let mapping = gp106_sec2::Mapping::new(addresses, image.address(), cpu.image_bytes)
            .map_err(|_| -22)?;
        mapping
            .write_dma_descriptor(cpu.layout, &mut metadata.dma_descriptor)
            .map_err(|_| -22)?;
        let storage = unsafe {
            core::slice::from_raw_parts_mut(
                cpu.sec2.pointer.as_ptr().cast(),
                gp106_sec2::STORAGE_BYTES,
            )
        };
        mapping.prepare(storage).map_err(|_| -22)?;
        metadata.sec2_mapping = Some(mapping);
        Ok(())
    })();
    if result.is_err() {
        release_sec2(metadata, heap);
    }
    result
}
