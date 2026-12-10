use crate::{ObjectAddr, Tlab, Word};
use core::{alloc::Layout, cell::UnsafeCell, sync::atomic::AtomicU64, sync::atomic::Ordering};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AllocError {
    OutOfMemory(Layout),
}

impl core::fmt::Display for AllocError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::OutOfMemory(layout) => write!(
                f,
                "out of memory: failed to allocate {} bytes (align {})",
                layout.size(),
                layout.align()
            ),
        }
    }
}

impl std::error::Error for AllocError {}

/// A single GC-traced slot: one tagged word. The VM layers typed cells
/// (`GcSlot<T>` etc.) on top; collectors only see raw words.
#[repr(transparent)]
pub struct RawCell {
    raw: UnsafeCell<Word>,
}

impl RawCell {
    pub unsafe fn from_word(w: Word) -> Self {
        Self {
            raw: UnsafeCell::new(w),
        }
    }

    #[inline(always)]
    pub fn load(&self) -> Word {
        unsafe { *self.raw.get() }
    }

    #[inline(always)]
    pub fn store_raw(&self, w: Word) {
        unsafe { *self.raw.get() = w };
    }

    #[inline(always)]
    pub fn load_atomic(&self, order: Ordering) -> Word {
        unsafe { (*self.raw.get().cast::<AtomicU64>()).load(order) }
    }

    #[inline(always)]
    pub fn store_atomic(&self, w: Word, order: Ordering) {
        unsafe { (*self.raw.get().cast::<AtomicU64>()).store(w, order) }
    }

    #[inline]
    pub fn compare_exchange(
        &self,
        current: Word,
        new: Word,
        success: Ordering,
        failure: Ordering,
    ) -> Result<Word, Word> {
        unsafe {
            (*self.raw.get().cast::<AtomicU64>()).compare_exchange(current, new, success, failure)
        }
    }

    #[inline]
    pub fn swap_atomic(&self, new: Word, order: Ordering) -> Word {
        unsafe { (*self.raw.get().cast::<AtomicU64>()).swap(new, order) }
    }

    pub fn as_ptr(&self) -> *mut Word {
        self.raw.get()
    }
}

pub trait Visitor {
    fn visit(&mut self, cell: &RawCell);

    /// A slot that mutators may read ATOMICALLY while not parked (an
    /// `AtomicHandle` root): implementations that rewrite the cell must
    /// do so with atomic stores, and loads should pair accordingly, so
    /// that atomic-on-both-sides never data-races.  The default is the
    /// plain (non-atomic) path, which is exact for every slot whose
    /// readers are quiesced during the stop-the-world.
    fn visit_atomic(&mut self, cell: &RawCell) {
        self.visit(cell)
    }
}

impl<V: Visitor + ?Sized> Visitor for &mut V {
    fn visit(&mut self, cell: &RawCell) {
        (**self).visit(cell)
    }

    fn visit_atomic(&mut self, cell: &RawCell) {
        (**self).visit_atomic(cell)
    }
}

/// Statistics reported by a global heap for introspection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeapStats {
    pub used: usize,
    pub capacity: usize,
    pub free: usize,
}

/// VM services a collector needs, registered once via [`SharedHeap::set_host`].
#[derive(Clone, Copy)]
pub struct GcHost {
    pub ctx: *const (),
    /// Enumerate every root
    pub visit_roots: fn(ctx: *const (), visitor: &mut dyn Visitor),
    /// Size and alignment of the object starting at `addr`
    pub layout_of: fn(addr: ObjectAddr) -> Layout,
    /// Trace the object at `addr`
    pub visit_object: fn(addr: ObjectAddr, visitor: &mut dyn Visitor),
}

unsafe impl Send for GcHost {}
unsafe impl Sync for GcHost {}

pub trait LocalHeap: Send {
    /// Slow allocation path. May park the thread and collect; returns a
    /// fresh [`Tlab`] with at least `min_size` bytes available
    /// (`min_size` is a multiple of [`Tlab::ALIGN`], so the caller can
    /// bump it immediately). Large or contended allocations hand back a
    /// one-object window instead of a reusable buffer.
    fn allocate_slow(&self, min_size: usize) -> Result<Tlab, AllocError>;
    fn write_barrier(&self, host: Word, slot: &RawCell, value: Word);
    fn collection_requested(&self) -> bool;
    fn park_for_collection(&self) -> bool;
    fn take_cancel(&self) -> bool;
    /// Publish a host-blocked state: safepoint-safe, no heap access until
    /// [`Self::unblock`]. Returns whether a cancellation was pending.
    fn block(&self) -> bool;
    fn unblock(&self);
    fn cancel_executions(&self, protocol: &dyn Fn());
    fn force_collect(&self);
    fn collect_minor(&self);
    /// Stop other mutators and run `work` exclusively. `work` must not
    /// allocate or enter the VM.
    fn exclusive(&self, work: &mut dyn FnMut());
    fn gc_in_progress(&self) -> bool;
}

pub trait SharedHeap: Send + Sync {
    fn new_local(&self) -> Box<dyn LocalHeap>;
    fn set_host(&self, host: GcHost);
    fn iterate_roots(&self, roots: &mut dyn Visitor);
    fn should_collect(&self) -> bool;
    fn gc_in_progress(&self) -> bool;
    fn force_collect(&self);
    fn contains(&self, addr: Word) -> bool;
    fn is_young(&self, value: Word) -> bool;
    fn stats(&self) -> HeapStats;
}

pub trait HeapBackend: Sized + Send + Sync {
    type Config;

    fn new(config: Self::Config) -> Result<Self, AllocError>;

    fn into_shared(self) -> std::sync::Arc<dyn SharedHeap>;
}
