//! Shared immutable CPU GpuArch owner and actual keyed Rust architecture cache.
//! Exclusive registry borrowing replaces the original GPUMGR child-list mutex;
//! the parent must retain/serialize that registry through all GPU attachments.
use core::{
    ffi::c_void,
    mem::{self, ManuallyDrop},
    num::NonZeroU64,
    ptr::NonNull,
    sync::atomic::{fence, AtomicU32, Ordering},
};
use nv_rs_core::gpu::{
    gpu_arch::{Architecture, Key},
    legacy_hal::LegacyHal,
};
unsafe extern "C" {
    fn nv_rs_clock_store_process_context() -> bool;
    fn nv_rs_clock_store_alloc(bytes: usize) -> *mut c_void;
    fn nv_rs_clock_store_free(pointer: *mut c_void) -> i32;
}
struct Inner {
    references: AtomicU32,
    base: NonZeroU64,
    key: Key,
    image: [u8; 0x98],
    hal: LegacyHal,
}
pub struct GpuArchOwner {
    inner: Option<NonNull<Inner>>,
}
// Only immutable canonical bytes and an atomic reference count are shared.
// No callback, parent GPU borrow, native function pointer or module pin exists.
unsafe impl Send for GpuArchOwner {}
unsafe impl Sync for GpuArchOwner {}
impl GpuArchOwner {
    fn create(base: NonZeroU64, key: Key) -> Result<Self, i32> {
        if !unsafe { nv_rs_clock_store_process_context() } {
            return Err(-11);
        }
        let image = Architecture::prepare_image(base, key).map_err(|_| -95)?;
        let hal = LegacyHal::selected(
            NonZeroU64::new(base.get().checked_add(0x100).ok_or(-75)?).ok_or(-75)?,
            image.hal_index(),
        )
        .map_err(|_| -95)?;
        let pointer = NonNull::new(
            unsafe { nv_rs_clock_store_alloc(mem::size_of::<Inner>()) }.cast::<Inner>(),
        )
        .ok_or(-12)?;
        unsafe {
            // Initialize each final field directly. No reference to uninitialized
            // Inner/image is formed, no padding is read, and no large aggregate
            // temporary is copied into the allocation.
            let raw = pointer.as_ptr();
            core::ptr::addr_of_mut!((*raw).references).write(AtomicU32::new(1));
            core::ptr::addr_of_mut!((*raw).base).write(base);
            core::ptr::addr_of_mut!((*raw).key).write(key);
            core::ptr::addr_of_mut!((*raw).hal).write(hal);
            let bytes = core::ptr::addr_of_mut!((*raw).image).cast::<u8>();
            image.write(|offset, word| {
                bytes
                    .add(offset)
                    .cast::<u64>()
                    .write_unaligned(u64::from_ne_bytes(word));
            });
        }
        Ok(Self {
            inner: Some(pointer),
        })
    }
    fn inner(&self) -> Result<&Inner, i32> {
        Ok(unsafe { self.inner.ok_or(-19)?.as_ref() })
    }
    pub fn try_clone(&self) -> Result<Self, i32> {
        let inner = self.inner()?;
        inner
            .references
            .try_update(Ordering::Acquire, Ordering::Relaxed, |n| {
                if n > 0 {
                    n.checked_add(1)
                } else {
                    None
                }
            })
            .map_err(|_| -75)?;
        Ok(Self { inner: self.inner })
    }
    pub fn logical_base(&self) -> Result<NonZeroU64, i32> {
        Ok(self.inner()?.base)
    }
    pub fn key(&self) -> Result<Key, i32> {
        Ok(self.inner()?.key)
    }
    pub fn with_legacy_hal<R>(&self, read: impl FnOnce(&LegacyHal) -> R) -> Result<R, i32> {
        Ok(read(&self.inner()?.hal))
    }
    pub fn method_value(&self, offset: u16) -> Result<u64, nv_rs_abi::NvStatus> {
        self.inner().map_err(|_| nv_rs_abi::NvStatus(0x40))?;
        Architecture::selected_method_value(offset)
    }
    pub fn with_image<R>(&self, read: impl FnOnce(&[u8; 0x98]) -> R) -> Result<R, i32> {
        Ok(read(&self.inner()?.image))
    }
    pub fn close(&mut self) -> Result<(), i32> {
        let Some(pointer) = self.inner else {
            return Ok(());
        };
        if !unsafe { nv_rs_clock_store_process_context() } {
            return Err(-11);
        }
        let inner = unsafe { pointer.as_ref() };
        let previous = inner.references.fetch_sub(1, Ordering::Release);
        if previous == 1 {
            fence(Ordering::Acquire);
            let error = unsafe { nv_rs_clock_store_free(pointer.as_ptr().cast()) };
            if error != 0 {
                inner.references.store(1, Ordering::Release);
                return Err(error);
            }
        }
        self.inner = None;
        Ok(())
    }
}
impl Drop for GpuArchOwner {
    fn drop(&mut self) {
        let _ = self.close();
    }
}
pub struct ArchitectureRegistry<const N: usize> {
    namespace: NonZeroU64,
    slots: [Option<GpuArchOwner>; N],
    closed: bool,
}
impl<const N: usize> ArchitectureRegistry<N> {
    /// The module manager must not drop its cache base while a per-device
    /// constructor or graph still retains an architecture child.
    pub fn has_external_references(&self) -> Result<bool, i32> {
        for owner in self.slots.iter().flatten() {
            if owner.inner()?.references.load(Ordering::Acquire) != 1 {
                return Ok(true);
            }
        }
        Ok(false)
    }
    pub const fn new(namespace: NonZeroU64) -> Self {
        Self {
            namespace,
            slots: [const { None }; N],
            closed: false,
        }
    }
    /// Exact031399 keyed lookup/create. Caller supplies the independently
    /// decoded normal-PCI factors and holds the actual parent registry lock.
    pub fn get_or_create(&mut self, key: Key) -> Result<GpuArchOwner, i32> {
        if self.closed {
            return Err(-19);
        }
        for owner in self.slots.iter().flatten() {
            if owner.key()? == key {
                return owner.try_clone();
            }
        }
        let index = self.slots.iter().position(Option::is_none).ok_or(-28)?;
        let base = self
            .namespace
            .get()
            .checked_add((index as u64).checked_mul(0x1000).ok_or(-75)?)
            .and_then(NonZeroU64::new)
            .ok_or(-75)?;
        let mut owner = ManuallyDrop::new(GpuArchOwner::create(base, key)?);
        let result = owner.try_clone();
        match result {
            Ok(reference) => {
                self.slots[index] = Some(unsafe { ManuallyDrop::take(&mut owner) });
                Ok(reference)
            }
            Err(error) => {
                unsafe { ManuallyDrop::drop(&mut owner) };
                Err(error)
            }
        }
    }
    pub fn close(&mut self) -> Result<(), i32> {
        self.closed = true;
        for slot in &mut self.slots {
            if let Some(owner) = slot {
                owner.close()?;
                *slot = None;
            }
        }
        Ok(())
    }
}
