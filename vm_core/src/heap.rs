use crate::stub_cache::StubCache;
use crate::{
    Alloc, AllocError, AllocSpace, Direct, Dynamic, FixedLayout, GcHost, GcInit, GcObject, GcType,
    Handle, HandleScope, HeapBackend, HeapRef, IntoRoot, LocalHeap, MaybeWeak, RawCell, RawValue,
    RefMode, Rootable, Rooted, SharedHeap, Smi, StrongPayload, Tlab, TlabKind, Value, Visitor,
    WEAK_PTR, Word, WriteBarrier, WriteHost, bootstrap::WellKnown,
};
use core::{
    alloc::Layout, cell::Cell, marker::PhantomData, ops::FnOnce, ptr::NonNull,
    sync::atomic::Ordering,
};
use std::sync::{Arc, Mutex};

/// GC-traced slot (default `Relaxed`; use `*_acquire`/`*_release` to sync).
#[repr(transparent)]
pub struct GcSlot<T: GcType = Dynamic> {
    cell: RawCell,
    _phantom: PhantomData<T>,
}

// Safety: all accesses are atomic; `T: Sync` guards cross-thread reads.
unsafe impl<T: GcType + Sync> Send for GcSlot<T> {}
unsafe impl<T: GcType + Sync> Sync for GcSlot<T> {}

impl<T: GcType> GcSlot<T> {
    /// # Safety
    /// `v` must be a valid word for `T`.
    pub unsafe fn from_raw(v: RawValue) -> Self {
        Self {
            cell: unsafe { RawCell::from_word(v.to_bits()) },
            _phantom: PhantomData,
        }
    }

    /// # Safety
    /// `Smi(0)` must be valid for `T`, and the slot must be GC-visited.
    pub unsafe fn uninit() -> Self {
        unsafe { Self::from_raw(Smi::new(0).encode()) }
    }

    #[inline(always)]
    pub fn try_smi(&self) -> Option<i64> {
        RawValue::from_bits(self.cell.load_atomic(Ordering::Relaxed)).to_i64()
    }

    #[inline(always)]
    pub fn get<'h>(&self, heap: &'h Heap) -> T::Anchored<'h> {
        self.load(heap, Ordering::Relaxed)
    }

    #[inline(always)]
    pub fn get_acquire<'h>(&self, heap: &'h Heap) -> T::Anchored<'h> {
        self.load(heap, Ordering::Acquire)
    }

    #[inline(always)]
    pub fn load<'h>(&self, heap: &'h Heap, order: Ordering) -> T::Anchored<'h> {
        unsafe { T::decode(RawValue::from_bits(self.cell.load_atomic(order)), heap) }
    }

    #[inline(always)]
    pub fn set(&self, heap: &Heap, host: impl WriteHost, value: T::Anchored<'_>) {
        self.store(heap, host, value, Ordering::Relaxed);
    }

    #[inline(always)]
    pub fn set_release(&self, heap: &Heap, host: impl WriteHost, value: T::Anchored<'_>) {
        self.store(heap, host, value, Ordering::Release);
    }

    #[inline(always)]
    pub fn store(
        &self,
        heap: &Heap,
        host: impl WriteHost,
        value: T::Anchored<'_>,
        order: Ordering,
    ) {
        let raw = T::encode(value, heap);
        if let Some(word) = T::barrier_word(raw) {
            heap.write_barrier_raw(host.host_word(), &self.cell, word);
        }
        self.cell.store_atomic(raw.to_bits(), order);
    }

    /// Initialize a fresh slot by copying the raw tagged word from another slot of the same type.
    #[inline(always)]
    pub fn init_from(&self, src: &Self) {
        self.cell
            .store_atomic(src.cell.load_atomic(Ordering::Relaxed), Ordering::Relaxed);
    }

    #[inline(always)]
    pub fn write_init<const YOUNG: bool>(
        &self,
        heap: &Heap,
        host: impl WriteHost,
        value: T::Anchored<'_>,
    ) {
        if YOUNG {
            let raw = T::encode(value, heap);
            self.cell.store_atomic(raw.to_bits(), Ordering::Relaxed);
        } else {
            self.set(heap, host, value);
        }
    }

    /// # Safety
    /// `raw` must be valid for `T` and need no write barrier.
    #[inline(always)]
    pub unsafe fn init_raw(&self, raw: RawValue) {
        self.cell.store_atomic(raw.to_bits(), Ordering::Relaxed);
    }

    pub fn swap<'h>(
        &self,
        heap: &'h Heap,
        host: impl WriteHost,
        value: T::Anchored<'_>,
    ) -> T::Anchored<'h> {
        let raw = T::encode(value, heap);
        if let Some(word) = T::barrier_word(raw) {
            heap.write_barrier_raw(host.host_word(), &self.cell, word);
        }
        let old = self.cell.swap_atomic(raw.to_bits(), Ordering::AcqRel);
        unsafe { T::decode(RawValue::from_bits(old), heap) }
    }

    pub fn compare_exchange<'h>(
        &self,
        heap: &'h Heap,
        host: impl WriteHost,
        expected: T::Anchored<'_>,
        value: T::Anchored<'_>,
    ) -> Result<T::Anchored<'h>, T::Anchored<'h>> {
        let expected_word = T::encode(expected, heap).to_bits();
        let raw = T::encode(value, heap);
        match self.cell.compare_exchange(
            expected_word,
            raw.to_bits(),
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(old) => {
                if let Some(word) = T::barrier_word(raw) {
                    heap.write_barrier_raw(host.host_word(), &self.cell, word);
                }
                Ok(unsafe { T::decode(RawValue::from_bits(old), heap) })
            }
            Err(old) => Err(unsafe { T::decode(RawValue::from_bits(old), heap) }),
        }
    }

    #[inline(always)]
    pub fn as_raw(&self) -> &RawCell {
        &self.cell
    }
}

impl<T: Rootable> GcSlot<T> {
    /// # Safety
    /// The slot must live in a GC-visited container.
    #[inline(always)]
    pub unsafe fn new(value: impl IntoRoot<Marker = T>) -> Self {
        let raw = value.into_raw_root();
        debug_assert!(!raw.is_weak_ptr(), "weak value stored into a strong slot");
        unsafe { Self::from_raw(raw) }
    }

    #[inline(always)]
    pub fn get_value<'h>(&self, _heap: &'h Heap) -> Value<'h> {
        unsafe {
            Value::from_raw_unchecked(RawValue::from_bits(
                self.cell.load_atomic(Ordering::Relaxed),
            ))
        }
    }

    #[inline]
    pub fn get_handle<'s>(&self, _heap: &Heap, scope: &'s HandleScope<'_>) -> Handle<'s, T> {
        scope.handle_slot(self)
    }

    /// # Safety
    /// `self` must be a `'static` GC-visited root slot.
    #[inline]
    pub unsafe fn root_handle(&'static self) -> Handle<'static, T> {
        unsafe { Handle::from_location_stamped(NonNull::from(self).cast(), None) }
    }

    #[inline(always)]
    pub fn init_value(&self, value: impl IntoRoot<Marker = T>) {
        let raw = value.into_raw_root();
        debug_assert!(!raw.is_weak_ptr(), "weak value stored into a strong slot");
        self.cell.store_atomic(raw.to_bits(), Ordering::Relaxed);
    }
}

impl<T: GcObject> GcSlot<Option<T>> {
    /// # Safety
    /// The slot must live in a GC-visited container.
    #[inline(always)]
    pub unsafe fn new_none() -> Self {
        unsafe { Self::from_raw(RawValue::from_bits(0)) }
    }

    #[inline(always)]
    pub fn is_some(&self) -> bool {
        RawValue::from_bits(self.cell.load_atomic(Ordering::Relaxed)).is_ptr()
    }

    #[inline(always)]
    pub fn init_some(&self, value: HeapRef<'_, T>) {
        self.cell
            .store_atomic(value.raw().to_bits(), Ordering::Relaxed);
    }
}

impl GcSlot<Smi> {
    #[inline(always)]
    pub fn new_smi(value: Smi) -> Self {
        Self {
            // Safety: `Smi` is pointer-free and never requires GC visiting.
            cell: unsafe { RawCell::from_word(value.encode().to_bits()) },
            _phantom: PhantomData,
        }
    }

    #[inline]
    pub fn to_smi(&self) -> Smi {
        Smi::decode(RawValue::from_bits(
            self.cell.load_atomic(Ordering::Relaxed),
        ))
        .expect("GcSlot<Smi> invariant violated")
    }

    #[inline(always)]
    pub fn to_smi_unchecked(&self) -> Smi {
        let raw = self.cell.load_atomic(Ordering::Relaxed);
        debug_assert!(
            RawValue::from_bits(raw).is_smi(),
            "GcSlot<Smi> invariant violated"
        );
        Smi::new((raw as i64) >> 1)
    }

    #[inline(always)]
    pub fn load_smi_acquire(&self) -> Smi {
        let raw = self.cell.load_atomic(Ordering::Acquire);
        debug_assert!(
            RawValue::from_bits(raw).is_smi(),
            "GcSlot<Smi> invariant violated"
        );
        Smi::new((raw as i64) >> 1)
    }

    #[inline(always)]
    pub fn set_smi(&self, value: Smi) {
        self.cell
            .store_atomic(value.encode().to_bits(), Ordering::Relaxed);
    }

    #[inline(always)]
    pub fn set_smi_release(&self, value: Smi) {
        self.cell
            .store_atomic(value.encode().to_bits(), Ordering::Release);
    }

    pub fn compare_exchange_smi(&self, current: Smi, new: Smi) -> Result<Smi, Smi> {
        let decode = |word: Word| {
            Smi::decode(RawValue::from_bits(word)).expect("GcSlot<Smi> invariant violated")
        };
        self.cell
            .compare_exchange(
                current.encode().to_bits(),
                new.encode().to_bits(),
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .map(decode)
            .map_err(decode)
    }
}

impl<T: StrongPayload> GcSlot<Option<T>> {
    /// # Safety
    /// The slot must live in a GC-visited container.
    #[inline(always)]
    pub unsafe fn new_some(value: HeapRef<'_, T>) -> Self
    where
        T: GcObject,
    {
        unsafe { Self::from_raw(value.raw()) }
    }

    #[inline(always)]
    pub fn clear(&self, heap: &Heap) {
        self.cell.store_atomic(
            <Option<T> as GcType>::encode(None, heap).to_bits(),
            Ordering::Relaxed,
        );
    }

    #[inline(always)]
    pub fn clear_release(&self, heap: &Heap) {
        self.cell.store_atomic(
            <Option<T> as GcType>::encode(None, heap).to_bits(),
            Ordering::Release,
        );
    }

    pub fn publish<'h>(
        &self,
        heap: &'h Heap,
        host: impl WriteHost,
        expected: Option<T::Anchored<'_>>,
        value: T::Anchored<'_>,
    ) -> Result<(), Option<T::Anchored<'h>>> {
        self.compare_exchange(heap, host, expected, Some(value))
            .map(|_| ())
    }
}

impl<T: StrongPayload> GcSlot<MaybeWeak<T>> {
    /// # Safety
    /// The slot must live in a GC-visited container.
    #[inline(always)]
    pub unsafe fn new_cleared() -> Self {
        unsafe { Self::from_raw(RawValue::CLEARED) }
    }

    #[inline(always)]
    pub fn is_cleared(&self) -> bool {
        RawValue::from_bits(self.cell.load_atomic(Ordering::Relaxed)).is_cleared()
    }

    #[inline(always)]
    pub fn clear_weak(&self) {
        self.cell
            .store_atomic(RawValue::CLEARED.to_bits(), Ordering::Relaxed);
    }
}

impl<T: GcObject> GcSlot<MaybeWeak<T>> {
    /// # Safety
    /// The slot must live in a GC-visited container.
    pub unsafe fn new_weak(value: HeapRef<'_, T>) -> Self {
        let weak = RawValue::from_bits(value.raw().to_bits() | WEAK_PTR);
        unsafe { Self::from_raw(weak) }
    }

    /// # Safety
    /// The slot must live in a GC-visited container.
    pub unsafe fn new_strong(value: HeapRef<'_, T>) -> Self {
        unsafe { Self::from_raw(value.raw()) }
    }

    #[inline(always)]
    pub fn get_strong<'h>(&self, heap: &'h Heap) -> Option<HeapRef<'h, T>> {
        self.get(heap).as_strong()
    }
}

impl GcSlot<MaybeWeak<Dynamic>> {
    #[inline(always)]
    pub fn get_strong<'h>(&self, heap: &'h Heap) -> Option<Value<'h>> {
        self.get(heap).as_strong()
    }
}

#[repr(transparent)]
pub struct Register<T: GcType = Dynamic> {
    cell: Cell<Word>,
    _phantom: PhantomData<T>,
}

impl<T: GcType> Register<T> {
    /// # Safety
    /// The register must live in a GC-visited root container.
    #[inline(always)]
    pub unsafe fn new(heap: &Heap, value: T::Anchored<'_>) -> Self {
        let raw = T::encode(value, heap);
        debug_assert!(!raw.is_weak_ptr(), "weak value stored into a register");
        Self {
            cell: Cell::new(raw.to_bits()),
            _phantom: PhantomData,
        }
    }

    #[inline(always)]
    pub fn get<'h>(&self, heap: &'h Heap) -> T::Anchored<'h> {
        unsafe { T::decode(self.raw(), heap) }
    }

    #[inline(always)]
    pub fn set(&self, heap: &Heap, value: T::Anchored<'_>) {
        let raw = T::encode(value, heap);
        debug_assert!(!raw.is_weak_ptr(), "weak value stored into a register");
        self.cell.set(raw.to_bits());
    }

    #[inline(always)]
    pub fn raw(&self) -> RawValue {
        RawValue::from_bits(self.cell.get())
    }

    #[inline(always)]
    pub fn as_cell(&self) -> &Cell<Word> {
        &self.cell
    }
}

impl Register<Smi> {
    #[inline(always)]
    pub fn new_smi(value: Smi) -> Self {
        Self {
            cell: Cell::new(value.encode().to_bits()),
            _phantom: PhantomData,
        }
    }

    #[inline(always)]
    pub fn read_smi(&self) -> Smi {
        let raw = RawValue::from_bits(self.cell.get());
        debug_assert!(raw.is_smi(), "register holds a Smi");
        Smi::new((raw.to_bits() as i64) >> 1)
    }
}

impl<T: GcObject> Register<T> {
    /// # Safety
    /// The register must live in a GC-visited root container.
    #[inline(always)]
    pub unsafe fn new_object(value: HeapRef<'_, T>) -> Self {
        Self {
            cell: Cell::new(value.raw().to_bits()),
            _phantom: PhantomData,
        }
    }

    #[inline(always)]
    pub fn set_object(&self, value: HeapRef<'_, T>) {
        self.cell.set(value.raw().to_bits());
    }
}

impl<T: GcObject> Register<Option<T>> {
    /// # Safety
    /// The register must live in a GC-visited root container.
    #[inline(always)]
    pub unsafe fn new_none() -> Self {
        Self {
            cell: Cell::new(0),
            _phantom: PhantomData,
        }
    }

    #[inline(always)]
    pub fn set_some(&self, value: HeapRef<'_, T>) {
        self.cell.set(value.raw().to_bits());
    }
}

impl Register<Dynamic> {
    /// # Safety
    /// The register must live in a GC-visited root container and `raw` must not be weak.
    #[inline(always)]
    pub unsafe fn from_raw(raw: RawValue) -> Self {
        debug_assert!(!raw.is_weak_ptr(), "weak value stored into a register");
        Self {
            cell: Cell::new(raw.to_bits()),
            _phantom: PhantomData,
        }
    }

    /// # Safety
    /// The register must live in a GC-visited root container.
    #[inline(always)]
    pub unsafe fn from_value(v: Value<'_>) -> Self {
        unsafe { Self::from_raw(v.raw()) }
    }

    #[inline(always)]
    pub fn as_ref<'h>(&self, _heap: &'h Heap) -> &'h RawValue {
        unsafe { &*self.cell.as_ptr().cast::<RawValue>() }
    }

    #[inline(always)]
    pub fn store<'h>(&self, v: impl Into<Value<'h>>) {
        let v = v.into();
        debug_assert!(!v.raw().is_weak_ptr(), "weak value stored into a register");
        self.cell.set(v.raw().to_bits());
    }

    /// # Safety
    /// `raw` must be a live strong value.
    #[inline(always)]
    pub unsafe fn store_raw(&self, raw: RawValue) {
        debug_assert!(!raw.is_weak_ptr(), "weak value stored into a register");
        self.cell.set(raw.to_bits());
    }

    #[inline(always)]
    pub fn copy_from(&self, other: &Register<Dynamic>) {
        self.cell.set(other.cell.get());
    }
}

pub trait EdgeVisitable {
    fn visit_edges(&self, visitor: &mut dyn Visitor);
}

impl EdgeVisitable for () {
    #[inline(always)]
    fn visit_edges(&self, _visitor: &mut dyn Visitor) {}
}

impl EdgeVisitable for u8 {
    #[inline(always)]
    fn visit_edges(&self, _visitor: &mut dyn Visitor) {}
}

impl EdgeVisitable for Cell<u8> {
    #[inline(always)]
    fn visit_edges(&self, _visitor: &mut dyn Visitor) {}
}

struct SyscallGuard<'a, const ENTER: bool>(&'a mut Heap);

impl<const ENTER: bool> Drop for SyscallGuard<'_, ENTER> {
    fn drop(&mut self) {
        if ENTER {
            self.0.end_syscall();
        } else {
            self.0.begin_syscall();
        }
    }
}

/// Type-erased per-thread heap.
pub struct Heap {
    local: Option<Box<dyn LocalHeap>>,
    tlab: Tlab,
    gc_epoch: u64,
    barrier: WriteBarrier,
    known: *const WellKnown,
    stub_cache: Arc<Mutex<StubCache>>,
    #[cfg(feature = "stress-minor-gc")]
    stress_armed: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

unsafe impl Send for Heap {}

impl Heap {
    #[inline(always)]
    fn local(&self) -> &dyn LocalHeap {
        self.local.as_deref().expect("heap used while detached")
    }

    #[inline(always)]
    pub fn gc_epoch(&self) -> u64 {
        self.gc_epoch
    }

    pub fn known(&self) -> &'static WellKnown {
        unsafe { &*self.known }
    }

    #[inline(always)]
    pub fn write_barrier(&self, host: impl WriteHost, slot: &RawCell, value: Value<'_>) {
        self.write_barrier_raw(host.host_word(), slot, value.raw().to_bits())
    }

    #[inline(always)]
    fn write_barrier_raw(&self, host: Word, slot: &RawCell, value: Word) {
        if !self.barrier.try_record(host, slot, value) {
            self.write_barrier_slow(host, slot, value);
        }
    }

    #[cold]
    #[inline(never)]
    fn write_barrier_slow(&self, host: Word, slot: &RawCell, value: Word) {
        self.local().write_barrier(host, slot, value);
    }

    pub fn is_young(&self, value: RawValue) -> bool {
        self.local().is_young(value.to_bits())
    }

    pub fn stub_cache(&self) -> &Mutex<StubCache> {
        &self.stub_cache
    }

    #[inline]
    pub fn collection_requested(&self) -> bool {
        self.local().collection_requested()
    }

    #[inline]
    pub fn take_cancel(&self) -> bool {
        self.local().take_cancel()
    }

    pub fn begin_syscall(&mut self) {
        let _cancelled = self.local().block();
    }

    pub fn end_syscall(&mut self) {
        if self.local().unblock() {
            self.tlab.invalidate();
            self.gc_epoch = self.gc_epoch.wrapping_add(1);
        }
    }

    pub fn enter_syscall<R>(&mut self, f: impl FnOnce() -> R) -> R {
        self.begin_syscall();
        let _guard = SyscallGuard::<true>(self);
        f()
    }

    pub fn exit_syscall<R>(&mut self, f: impl FnOnce(&mut Heap) -> R) -> R {
        self.end_syscall();
        let guard = SyscallGuard::<false>(self);
        f(guard.0)
    }

    pub fn cancel_executions(&mut self, protocol: &dyn Fn()) {
        self.tlab.invalidate();
        self.gc_epoch = self.gc_epoch.wrapping_add(1);
        self.local().cancel_executions(protocol)
    }

    #[inline]
    pub fn safepoint_poll(&mut self) -> bool {
        if self.collection_requested() {
            self.tlab.invalidate();
            self.gc_epoch = self.gc_epoch.wrapping_add(1);
            self.local().park_for_collection() && self.take_cancel()
        } else {
            false
        }
    }

    pub fn collect(&mut self) {
        self.tlab.invalidate();
        self.gc_epoch = self.gc_epoch.wrapping_add(1);
        self.local().force_collect();
    }

    pub fn collect_minor(&mut self) {
        self.tlab.invalidate();
        self.gc_epoch = self.gc_epoch.wrapping_add(1);
        self.local().collect_minor();
    }

    pub fn exclusive(&mut self, work: impl FnOnce(&Heap)) {
        self.tlab.invalidate();
        self.gc_epoch = self.gc_epoch.wrapping_add(1);
        let local = self.local();
        let heap: &Heap = self;
        let mut work = Some(work);
        local.exclusive(&mut || (work.take().expect("exclusive work runs once"))(heap));
    }

    #[inline(always)]
    fn init_at<'h, M: RefMode<'h>, I: GcInit<M>, const YOUNG: bool>(
        &'h self,
        ptr: NonNull<u8>,
        bytes: usize,
        init: I,
    ) -> HeapRef<'h, I::Target> {
        let mut typed = ptr.cast::<I::Target>();
        let mut alloc = unsafe { Alloc::new(typed.as_mut(), bytes) };
        init.init::<YOUNG>(&mut alloc, self);
        let object = unsafe { HeapRef::from_non_null(typed) };
        if !YOUNG {
            let header = object.header();
            let raw = RawValue::from_bits(header.map.as_raw().load_atomic(Ordering::Relaxed));
            if raw.is_strong_ptr() {
                self.write_barrier_raw(object.host_word(), header.map.as_raw(), raw.to_bits());
            }
        }
        object
    }

    #[inline]
    pub fn alloc<'h, 's, I: GcInit<Rooted<'s>>>(&'h mut self, init: I) -> HeapRef<'h, I::Target> {
        self.alloc_in(AllocSpace::Young, init)
    }

    #[inline]
    pub fn alloc_in<'h, 's, I: GcInit<Rooted<'s>>>(
        &'h mut self,
        space: AllocSpace,
        init: I,
    ) -> HeapRef<'h, I::Target> {
        let layout = init.layout();
        debug_assert!(
            layout.align() <= Tlab::ALIGN,
            "unsupported allocation alignment {}",
            layout.align()
        );
        let size = layout.size().next_multiple_of(Tlab::ALIGN);
        if space == AllocSpace::Young {
            #[cfg(feature = "stress-minor-gc")]
            if self.stress_armed.load(Ordering::Acquire) {
                self.collect_minor();
            }
            if let Some(ptr) = self.tlab.try_alloc(size) {
                return self.init_at::<Rooted<'s>, I, true>(ptr.as_non_null(), size, init);
            }
            return self.alloc_slow_young(size, init);
        }
        self.alloc_slow_old(size, init)
    }

    #[inline]
    pub fn alloc_handle<'s, 'a, I: GcInit<Rooted<'a>>>(
        &mut self,
        scope: &'s HandleScope<'_>,
        init: I,
    ) -> Handle<'s, I::Target> {
        self.alloc(init).as_handle(scope)
    }

    #[inline]
    pub fn alloc_handle_in<'s, 'a, I: GcInit<Rooted<'a>>>(
        &mut self,
        space: AllocSpace,
        scope: &'s HandleScope<'_>,
        init: I,
    ) -> Handle<'s, I::Target> {
        self.alloc_in(space, init).as_handle(scope)
    }

    #[cold]
    #[inline(never)]
    fn alloc_slow_young<'h, 's, I: GcInit<Rooted<'s>>>(
        &'h mut self,
        size: usize,
        init: I,
    ) -> HeapRef<'h, I::Target> {
        self.tlab.invalidate();
        self.gc_epoch = self.gc_epoch.wrapping_add(1);
        let tlab = self
            .local()
            .allocate_slow(size)
            .expect("heap allocation failed (out of memory)");
        let kind = tlab.kind();
        let ptr = tlab
            .try_alloc(size)
            .expect("collector must supply a TLAB of at least min_size")
            .as_non_null();
        if kind == TlabKind::Young {
            self.tlab = tlab;
            self.init_at::<Rooted<'s>, I, true>(ptr, size, init)
        } else {
            self.init_at::<Rooted<'s>, I, false>(ptr, size, init)
        }
    }

    #[cold]
    #[inline(never)]
    fn alloc_slow_old<'h, 's, I: GcInit<Rooted<'s>>>(
        &'h mut self,
        size: usize,
        init: I,
    ) -> HeapRef<'h, I::Target> {
        #[cfg(feature = "stress-minor-gc")]
        if self.stress_armed.load(Ordering::Acquire) {
            self.collect_minor();
        }
        self.tlab.invalidate();
        self.gc_epoch = self.gc_epoch.wrapping_add(1);
        let tlab = self
            .local()
            .allocate_old(size)
            .expect("heap allocation failed (out of memory)");
        let ptr = tlab
            .try_alloc(size)
            .expect("collector must supply an old block of at least min_size")
            .as_non_null();
        self.init_at::<Rooted<'s>, I, false>(ptr, size, init)
    }

    /// GC-free young TLAB allocation.
    #[inline(always)]
    pub fn try_alloc<'h, I: GcInit<Direct<'h>>>(
        &'h self,
        init: I,
    ) -> Option<HeapRef<'h, I::Target>> {
        #[cfg(feature = "stress-minor-gc")]
        if self.stress_armed.load(Ordering::Acquire) {
            return None;
        }
        let layout = init.layout();
        debug_assert!(
            layout.align() <= Tlab::ALIGN,
            "unsupported allocation alignment {}",
            layout.align()
        );
        let size = layout.size().next_multiple_of(Tlab::ALIGN);
        let ptr = self.tlab.try_alloc(size)?.as_non_null();
        Some(self.init_at::<Direct<'h>, I, true>(ptr, size, init))
    }

    #[inline(always)]
    fn reserve_pair<B: FixedLayout>(&self, a_layout: Layout) -> Option<(NonNull<u8>, usize)> {
        #[cfg(feature = "stress-minor-gc")]
        if self.stress_armed.load(Ordering::Acquire) {
            return None;
        }
        let b_layout = Layout::new::<B>();
        debug_assert!(
            a_layout.align() <= Tlab::ALIGN,
            "unsupported allocation alignment {}",
            a_layout.align()
        );
        debug_assert!(
            b_layout.align() <= Tlab::ALIGN,
            "unsupported allocation alignment {}",
            b_layout.align()
        );
        let a_size = a_layout.size().next_multiple_of(Tlab::ALIGN);
        let b_size = b_layout.size().next_multiple_of(Tlab::ALIGN);
        let total = a_size.checked_add(b_size)?;
        let ptr = self.tlab.try_alloc(total)?.as_non_null();
        Some((ptr, a_size))
    }

    /// GC-free young allocation of two dependent objects in one TLAB bump.
    #[inline(always)]
    pub fn try_alloc_then<'h, A, B>(
        &'h self,
        first: A,
        second: impl FnOnce(HeapRef<'h, A::Target>) -> B,
    ) -> Option<HeapRef<'h, B::Target>>
    where
        A: GcInit<Direct<'h>>,
        B: GcInit<Direct<'h>>,
        B::Target: FixedLayout,
    {
        let (ptr, a_size) = self.reserve_pair::<B::Target>(first.layout())?;
        let first_ref = self.init_at::<Direct<'h>, A, true>(ptr, a_size, first);
        let b_init = second(first_ref);
        let b_size = Layout::new::<B::Target>()
            .size()
            .next_multiple_of(Tlab::ALIGN);
        debug_assert_eq!(b_init.layout(), Layout::new::<B::Target>());
        let b_ptr = unsafe { NonNull::new_unchecked(ptr.as_ptr().add(a_size)) };
        Some(self.init_at::<Direct<'h>, B, true>(b_ptr, b_size, b_init))
    }

    /// Like `try_alloc_then`, calling `fallback` on TLAB miss.
    #[inline(always)]
    pub fn try_alloc_then_or<'h, A, B>(
        &'h mut self,
        first: A,
        second: impl FnOnce(&'h Heap, HeapRef<'h, A::Target>) -> B,
        fallback: impl FnOnce(&'h mut Heap) -> HeapRef<'h, B::Target>,
    ) -> HeapRef<'h, B::Target>
    where
        A: GcInit<Direct<'h>>,
        B: GcInit<Direct<'h>>,
        B::Target: FixedLayout,
    {
        let Some((ptr, a_size)) = self.reserve_pair::<B::Target>(first.layout()) else {
            return fallback(self);
        };
        let heap: &'h Heap = self;
        let first_ref = heap.init_at::<Direct<'h>, A, true>(ptr, a_size, first);
        let b_init = second(heap, first_ref);
        let b_size = Layout::new::<B::Target>()
            .size()
            .next_multiple_of(Tlab::ALIGN);
        debug_assert_eq!(b_init.layout(), Layout::new::<B::Target>());
        let b_ptr = unsafe { NonNull::new_unchecked(ptr.as_ptr().add(a_size)) };
        heap.init_at::<Direct<'h>, B, true>(b_ptr, b_size, b_init)
    }
}

impl core::fmt::Debug for Heap {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Heap").finish_non_exhaustive()
    }
}

pub struct GlobalHeap {
    shared: Arc<dyn SharedHeap>,
    stub_cache: Arc<Mutex<StubCache>>,
    #[cfg(feature = "stress-minor-gc")]
    stress_armed: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl GlobalHeap {
    pub fn new(shared: Arc<dyn SharedHeap>) -> Self {
        Self {
            shared,
            stub_cache: Arc::new(Mutex::new(StubCache::new())),
            #[cfg(feature = "stress-minor-gc")]
            stress_armed: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    pub fn from_backend<B: HeapBackend>(config: B::Config) -> Result<Self, AllocError> {
        Ok(Self::new(B::new(config)?.into_shared()))
    }

    pub fn arm_gc_stress(&self) {
        #[cfg(feature = "stress-minor-gc")]
        self.stress_armed
            .store(true, std::sync::atomic::Ordering::Release);
        #[cfg(not(feature = "stress-minor-gc"))]
        {}
    }

    pub fn new_local(&self, known: &WellKnown) -> Heap {
        let local = self.shared.new_local();
        let barrier = local.write_barrier_config();
        Heap {
            local: Some(local),
            tlab: Tlab::empty(),
            gc_epoch: 0,
            barrier,
            known: known as *const WellKnown,
            stub_cache: Arc::clone(&self.stub_cache),
            #[cfg(feature = "stress-minor-gc")]
            stress_armed: std::sync::Arc::clone(&self.stress_armed),
        }
    }

    pub fn iterate_roots(&self, roots: &mut dyn Visitor) {
        self.shared.iterate_roots(roots)
    }

    pub fn set_host(&self, host: GcHost) {
        self.shared.set_host(host)
    }

    pub fn shared(&self) -> &dyn SharedHeap {
        &*self.shared
    }

    pub fn is_young(&self, value: RawValue) -> bool {
        self.shared.is_young(value.to_bits())
    }

    pub fn clear_stub_cache(&self) {
        self.stub_cache.lock().unwrap().clear();
    }
}

impl core::fmt::Debug for GlobalHeap {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("GlobalHeap").finish_non_exhaustive()
    }
}
