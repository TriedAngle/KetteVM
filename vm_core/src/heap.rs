use crate::stub_cache::StubCache;
use crate::{
    AllocError, Dynamic, FeedbackVector, FixedArray, Float, GcAlloc, GcAllocRaw, GcHost, GcObject,
    GcType, Handle, HandleScope, HandleSlice, HeapBackend, HeapRef, HoleArrayInit, IntoRoot,
    LocalHeap, Map, MaybeWeak, Object, ObjectInit, ObjectRawInit, ObjectSlotsInit, RawCell,
    RawValue, Realm, Rootable, SharedHeap, Smi, StrongPayload, ThreadState, Tlab, TlabKind, Value,
    Visitor, WEAK_PTR, WeakFixedArray, Word, WriteBarrier, WriteHost, bootstrap::WellKnown,
};
use core::{
    alloc::Layout, cell::Cell, marker::PhantomData, ops::FnOnce, ptr::NonNull,
    sync::atomic::Ordering,
};
use std::sync::{Arc, Mutex};

pub struct AllocToken<'heap> {
    heap: &'heap mut Heap,
    next: Cell<*mut u8>,
    end: *mut u8,
    kind: TlabKind,
}

impl<'heap> AllocToken<'heap> {
    /// # Safety
    /// `raw` must point to at least `total.size()` bytes reserved from
    /// `heap` for the token's whole lifetime, aligned to `total.align()`.
    pub unsafe fn new(
        heap: &'heap mut Heap,
        raw: NonNull<u8>,
        total: Layout,
        kind: TlabKind,
    ) -> Self {
        debug_assert_ne!(
            kind,
            TlabKind::Large,
            "allocation token must not be backed by a large page"
        );
        Self {
            heap,
            next: Cell::new(raw.as_ptr()),
            end: unsafe { raw.as_ptr().add(total.size()) },
            kind,
        }
    }

    #[inline(always)]
    pub fn total_for(parts: &[Layout]) -> Layout {
        let mut end = 0usize;
        for part in parts {
            end = end.next_multiple_of(part.align().max(16)) + part.size();
        }
        Layout::from_size_align(end, 16).expect("token layout")
    }

    pub fn allocate<T: GcAlloc>(&self, config: T::Init<'_>) -> HeapRef<'heap, T> {
        self.allocate_typed(T::layout_for(&config), |object: &mut T, heap: &Heap| {
            object.init(heap, &config)
        })
    }

    #[inline]
    pub fn allocate_handle<'s, T: GcAlloc>(
        &self,
        config: T::Init<'_>,
        handles: &'s HandleScope<'_>,
    ) -> Handle<'s, T> {
        self.allocate::<T>(config).as_handle(handles)
    }

    #[inline(always)]
    pub fn remaining(&self) -> usize {
        self.end as usize - self.next.get() as usize
    }

    #[inline(always)]
    pub fn allocate_raw<T: GcAllocRaw>(&self, config: T::RawInit<'_>) -> HeapRef<'heap, T> {
        self.allocate_typed(T::layout_for_raw(&config), |object: &mut T, heap: &Heap| {
            object.init_raw_fields(heap, &config)
        })
    }

    #[inline(always)]
    fn allocate_typed<T: GcAlloc>(
        &self,
        layout: Layout,
        init: impl FnOnce(&mut T, &Heap),
    ) -> HeapRef<'heap, T> {
        let mut ptr = self.bump(layout).cast::<T>();
        init(unsafe { ptr.as_mut() }, self.heap());
        let object = unsafe { HeapRef::from_non_null(ptr) };
        self.heap.init_object_metadata(object, self.kind);
        object
    }

    pub fn discard_remaining(&self) {
        self.next.set(self.end);
    }

    pub fn heap(&self) -> &Heap {
        self.heap
    }

    #[inline(always)]
    fn bump(&self, layout: Layout) -> NonNull<u8> {
        let aligned = (self.next.get() as usize).next_multiple_of(layout.align().max(16));
        let end = aligned + layout.size();
        assert!(end <= self.end as usize, "allocation token exhausted");
        self.next.set(end as *mut u8);
        unsafe { NonNull::new_unchecked(aligned as *mut u8) }
    }
}

#[cfg(debug_assertions)]
impl Drop for AllocToken<'_> {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            let remaining = self.remaining();
            assert_eq!(
                remaining, 0,
                "allocation token dropped with {remaining} bytes unused"
            );
        }
    }
}

/// Non-atomic GC-traced slot. Covers strong values (`GcSlot`), typed objects
/// (`GcSlot<Map>`), Smis (`GcSlot<Smi>`), optional hole-encoded slots
/// (`GcSlot<Option<T>>`), and maybe-weak slots (`GcSlot<MaybeWeak<T>>`).
///
/// Always `!Send + !Sync`.
#[repr(transparent)]
pub struct GcSlot<T: GcType = Dynamic> {
    cell: RawCell,
    _phantom: PhantomData<(*mut (), T)>,
}

impl<T: GcType> GcSlot<T> {
    /// # Safety
    /// `v` must be a valid word for slot type `T`.
    pub unsafe fn from_raw(v: RawValue) -> Self {
        Self {
            cell: unsafe { RawCell::from_word(v.to_bits()) },
            _phantom: PhantomData,
        }
    }

    #[inline(always)]
    pub fn get<'h>(&self, heap: &'h Heap) -> T::Anchored<'h> {
        unsafe { T::decode(self.raw(), heap) }
    }

    #[inline(always)]
    pub fn raw(&self) -> RawValue {
        RawValue::from_bits(self.cell.load())
    }

    #[inline(always)]
    pub fn try_smi(&self) -> Option<i64> {
        self.raw().to_i64()
    }

    #[inline(always)]
    pub fn set(&self, heap: &Heap, host: impl WriteHost, value: T::Anchored<'_>) {
        let raw = T::encode(value, heap);
        if let Some(word) = T::barrier_word(raw) {
            heap.write_barrier_raw(host.host_word(), &self.cell, word);
        }
        self.cell.store_raw(raw.to_bits());
    }

    /// Initialize without a generational barrier (fresh young host or old value).
    #[inline(always)]
    pub fn init(&self, heap: &Heap, value: T::Anchored<'_>) {
        self.cell.store_raw(T::encode(value, heap).to_bits());
    }

    /// # Safety
    /// `raw` must be a valid word for `T`, and this slot must not need a write barrier.
    #[inline(always)]
    pub unsafe fn init_raw(&self, raw: RawValue) {
        self.cell.store_raw(raw.to_bits());
    }

    #[inline(always)]
    pub fn as_raw(&self) -> &RawCell {
        &self.cell
    }
}

impl<T: Rootable> GcSlot<T> {
    /// # Safety
    /// The returned slot must live inside a GC-visited container (no write barrier).
    #[inline(always)]
    pub unsafe fn new(value: impl IntoRoot<Marker = T>) -> Self {
        let raw = value.into_raw_root();
        debug_assert!(!raw.is_weak_ptr(), "weak value stored into a strong slot");
        unsafe { Self::from_raw(raw) }
    }

    /// Read the slot directly as an erased `Value<'h>` without untagging/re-tagging.
    #[inline(always)]
    pub fn get_value<'h>(&self, _heap: &'h Heap) -> Value<'h> {
        unsafe { Value::from_raw_unchecked(self.raw()) }
    }

    #[inline]
    pub fn get_handle<'s>(&self, _heap: &Heap, scope: &'s HandleScope<'_>) -> Handle<'s, T> {
        scope.handle_slot(self)
    }

    /// # Safety
    /// `self` must be a VM-owned root slot visited by GC for `'static`.
    #[inline]
    pub unsafe fn root_handle(&'static self) -> Handle<'static, T> {
        unsafe { Handle::from_location_stamped(NonNull::from(self).cast(), None) }
    }

    /// Heap-free initialization without a write barrier.
    #[inline(always)]
    pub fn init_value(&self, value: impl IntoRoot<Marker = T>) {
        let raw = value.into_raw_root();
        debug_assert!(!raw.is_weak_ptr(), "weak value stored into a strong slot");
        self.cell.store_raw(raw.to_bits());
    }
}

impl<T: GcObject> GcSlot<Option<T>> {
    /// # Safety
    /// The returned slot must live inside a GC-visited container.
    #[inline(always)]
    pub unsafe fn new_none() -> Self {
        unsafe { Self::from_raw(RawValue::from_bits(0)) }
    }

    #[inline(always)]
    pub fn init_some(&self, value: HeapRef<'_, T>) {
        self.cell.store_raw(value.raw().to_bits());
    }
}

impl GcSlot<Smi> {
    #[inline]
    pub fn to_smi(&self) -> Smi {
        Smi::decode(self.raw()).expect("GcSlot<Smi> invariant violated")
    }

    #[inline(always)]
    pub fn to_smi_unchecked(&self) -> Smi {
        let raw = self.raw();
        debug_assert!(raw.is_smi(), "GcSlot<Smi> invariant violated");
        Smi::new((raw.to_bits() as i64) >> 1)
    }

    #[inline(always)]
    pub fn set_smi(&self, value: Smi) {
        self.cell.store_raw(value.encode().to_bits());
    }
}

impl<T: StrongPayload> GcSlot<Option<T>> {
    #[inline(always)]
    pub fn clear(&self, heap: &Heap) {
        self.cell
            .store_raw(<Option<T> as GcType>::encode(None, heap).to_bits());
    }
}

impl<T: GcObject> GcSlot<MaybeWeak<T>> {
    /// # Safety
    /// The returned slot must live inside a GC-visited container.
    pub unsafe fn new_weak(value: HeapRef<'_, T>) -> Self {
        let weak = RawValue::from_bits(value.raw().to_bits() | WEAK_PTR);
        unsafe { Self::from_raw(weak) }
    }

    /// # Safety
    /// The returned slot must live inside a GC-visited container.
    pub unsafe fn new_strong(value: HeapRef<'_, T>) -> Self {
        unsafe { Self::from_raw(value.raw()) }
    }

    #[inline(always)]
    pub fn get_strong<'h>(&self, heap: &'h Heap) -> Option<HeapRef<'h, T>> {
        self.get(heap).as_strong()
    }

    #[inline(always)]
    pub fn is_cleared(&self) -> bool {
        self.raw().is_cleared()
    }
}

impl GcSlot<MaybeWeak<Dynamic>> {
    #[inline(always)]
    pub fn get_strong<'h>(&self, heap: &'h Heap) -> Option<Value<'h>> {
        self.get(heap).as_strong()
    }

    #[inline(always)]
    pub fn is_cleared(&self) -> bool {
        self.raw().is_cleared()
    }
}

/// Atomic GC-traced slot. Covers strong, optional (`Option<T>`), and maybe-weak
/// (`MaybeWeak<T>`) atomic storage in a single type.
///
/// `Send + Sync` strictly requires `T: Sync`.
#[repr(transparent)]
pub struct AtomicGcSlot<T: GcType = Dynamic> {
    cell: RawCell,
    _phantom: PhantomData<T>,
}

// Safety: all accesses are atomic, and `T: Sync` ensures shared `&T` references
// read across threads cannot cause data races.
unsafe impl<T: GcType + Sync> Send for AtomicGcSlot<T> {}
unsafe impl<T: GcType + Sync> Sync for AtomicGcSlot<T> {}

impl<T: GcType> AtomicGcSlot<T> {
    /// # Safety
    /// `v` must be a valid word for slot type `T`.
    pub unsafe fn from_raw(v: RawValue) -> Self {
        Self {
            cell: unsafe { RawCell::from_word(v.to_bits()) },
            _phantom: PhantomData,
        }
    }

    /// # Safety
    /// `Smi(0)` must be a valid word for `T` (e.g. `Option<T: GcObject>` or `MaybeWeak<T>`),
    /// and the slot must live inside a GC-visited container.
    pub unsafe fn uninit() -> Self {
        unsafe { Self::from_raw(Smi::new(0).encode()) }
    }

    #[inline(always)]
    pub fn load_word(&self, order: Ordering) -> Word {
        self.cell.load_atomic(order)
    }

    /// # Safety
    /// `word` must be a valid encoded value for `T`, and any needed write barrier must run.
    #[inline(always)]
    pub unsafe fn store_word(&self, word: Word, order: Ordering) {
        self.cell.store_atomic(word, order);
    }

    #[inline(always)]
    pub fn raw(&self) -> RawValue {
        RawValue::from_bits(self.load_word(Ordering::Acquire))
    }

    #[inline(always)]
    pub fn raw_relaxed(&self) -> RawValue {
        RawValue::from_bits(self.load_word(Ordering::Relaxed))
    }

    #[inline(always)]
    pub fn get<'h>(&self, heap: &'h Heap) -> T::Anchored<'h> {
        self.load(heap, Ordering::Acquire)
    }

    #[inline(always)]
    pub fn get_relaxed<'h>(&self, heap: &'h Heap) -> T::Anchored<'h> {
        self.load(heap, Ordering::Relaxed)
    }

    #[inline(always)]
    pub fn load<'h>(&self, heap: &'h Heap, order: Ordering) -> T::Anchored<'h> {
        unsafe { T::decode(RawValue::from_bits(self.load_word(order)), heap) }
    }

    #[inline(always)]
    pub fn set(&self, heap: &Heap, host: impl WriteHost, value: T::Anchored<'_>) {
        self.store(heap, host, value, Ordering::Release);
    }

    #[inline(always)]
    pub fn set_relaxed(&self, heap: &Heap, host: impl WriteHost, value: T::Anchored<'_>) {
        self.store(heap, host, value, Ordering::Relaxed);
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
        unsafe { self.store_word(raw.to_bits(), order) };
    }

    /// # Safety
    /// `raw` must be a valid word for `T`, and this slot must not need a write barrier.
    #[inline(always)]
    pub unsafe fn init_raw(&self, raw: RawValue) {
        unsafe { self.store_word(raw.to_bits(), Ordering::Relaxed) };
    }

    /// # Safety
    /// `new` must be a valid encoded value for `T`, and any needed write barrier must run.
    #[inline]
    pub unsafe fn compare_exchange_word(&self, current: Word, new: Word) -> Result<Word, Word> {
        self.cell
            .compare_exchange(current, new, Ordering::AcqRel, Ordering::Acquire)
    }

    pub fn swap(&self, heap: &Heap, host: impl WriteHost, value: T::Anchored<'_>) -> Word {
        let raw = T::encode(value, heap);
        if let Some(word) = T::barrier_word(raw) {
            heap.write_barrier_raw(host.host_word(), &self.cell, word);
        }
        self.cell.swap_atomic(raw.to_bits(), Ordering::AcqRel)
    }

    pub fn compare_exchange(
        &self,
        heap: &Heap,
        host: impl WriteHost,
        expected: Word,
        value: T::Anchored<'_>,
    ) -> Result<Word, Word> {
        let raw = T::encode(value, heap);
        match self.cell.compare_exchange(
            expected,
            raw.to_bits(),
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(old) => {
                if let Some(word) = T::barrier_word(raw) {
                    heap.write_barrier_raw(host.host_word(), &self.cell, word);
                }
                Ok(old)
            }
            Err(old) => Err(old),
        }
    }

    #[inline(always)]
    pub fn as_raw(&self) -> &RawCell {
        &self.cell
    }
}

impl<T: Rootable> AtomicGcSlot<T> {
    #[inline(always)]
    pub fn init_value(&self, value: impl IntoRoot<Marker = T>) {
        let raw = value.into_raw_root();
        debug_assert!(!raw.is_weak_ptr(), "weak value stored into a strong slot");
        unsafe { self.store_word(raw.to_bits(), Ordering::Relaxed) };
    }
}

impl AtomicGcSlot<Smi> {
    #[inline(always)]
    pub fn load_smi_relaxed(&self) -> Smi {
        let raw = self.load_word(Ordering::Relaxed);
        debug_assert!(
            RawValue::from_bits(raw).is_smi(),
            "AtomicGcSlot<Smi> invariant violated"
        );
        Smi::new((raw as i64) >> 1)
    }

    #[inline(always)]
    pub fn load_smi_acquire(&self) -> Smi {
        let raw = self.load_word(Ordering::Acquire);
        debug_assert!(
            RawValue::from_bits(raw).is_smi(),
            "AtomicGcSlot<Smi> invariant violated"
        );
        Smi::new((raw as i64) >> 1)
    }

    #[inline(always)]
    pub fn store_smi(&self, value: Smi) {
        unsafe { self.store_word(value.encode().to_bits(), Ordering::Release) };
    }

    pub fn compare_exchange_smi(&self, current: Smi, new: Smi) -> Result<Smi, Smi> {
        let decode = |word: Word| {
            Smi::decode(RawValue::from_bits(word)).expect("AtomicGcSlot<Smi> invariant violated")
        };
        unsafe { self.compare_exchange_word(current.encode().to_bits(), new.encode().to_bits()) }
            .map(decode)
            .map_err(decode)
    }
}

impl<T: StrongPayload> AtomicGcSlot<Option<T>> {
    #[inline(always)]
    pub fn clear(&self, heap: &Heap) {
        unsafe {
            self.store_word(
                <Option<T> as GcType>::encode(None, heap).to_bits(),
                Ordering::Release,
            );
        }
    }

    pub fn publish(
        &self,
        heap: &Heap,
        host: impl WriteHost,
        expected: Option<T::Anchored<'_>>,
        value: T::Anchored<'_>,
    ) -> Result<(), Word> {
        let expected_word = <Option<T> as GcType>::encode(expected, heap).to_bits();
        self.compare_exchange(heap, host, expected_word, Some(value))
            .map(|_| ())
    }
}

impl<T: GcObject> AtomicGcSlot<MaybeWeak<T>> {
    /// # Safety
    /// The returned slot must live inside a GC-visited container.
    pub unsafe fn new_weak(value: HeapRef<'_, T>) -> Self {
        let weak = RawValue::from_bits(value.raw().to_bits() | WEAK_PTR);
        unsafe { Self::from_raw(weak) }
    }

    /// # Safety
    /// The returned slot must live inside a GC-visited container.
    pub unsafe fn new_strong(value: HeapRef<'_, T>) -> Self {
        unsafe { Self::from_raw(value.raw()) }
    }

    #[inline(always)]
    pub fn get_strong<'h>(&self, heap: &'h Heap) -> Option<HeapRef<'h, T>> {
        self.get_relaxed(heap).as_strong()
    }

    #[inline(always)]
    pub fn is_cleared(&self) -> bool {
        self.raw_relaxed().is_cleared()
    }
}

impl AtomicGcSlot<MaybeWeak<Dynamic>> {
    #[inline(always)]
    pub fn get_strong<'h>(&self, heap: &'h Heap) -> Option<Value<'h>> {
        self.get_relaxed(heap).as_strong()
    }

    #[inline(always)]
    pub fn is_cleared(&self) -> bool {
        self.raw_relaxed().is_cleared()
    }
}

impl AtomicGcSlot<MaybeWeak<Smi>> {
    #[inline(always)]
    pub fn is_cleared(&self) -> bool {
        self.raw_relaxed().is_cleared()
    }
}

#[repr(transparent)]
pub struct Register<T: GcType = Dynamic> {
    cell: Cell<Word>,
    _phantom: PhantomData<T>,
}

impl<T: GcType> Register<T> {
    /// # Safety
    /// The returned register must live inside a GC-visited root container
    /// (such as `Stack`, `FrameHeader`, `ThreadState`, or `HandleData`).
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
    /// # Safety
    /// The returned register must live inside a GC-visited root container.
    #[inline(always)]
    pub unsafe fn new_smi(value: Smi) -> Self {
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
    /// The returned register must live inside a GC-visited root container.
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
    /// The returned register must live inside a GC-visited root container.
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
    /// The returned register must live inside a GC-visited root container.
    #[inline(always)]
    pub unsafe fn from_value(v: Value<'_>) -> Self {
        debug_assert!(!v.raw().is_weak_ptr(), "weak value stored into a register");
        Self {
            cell: Cell::new(v.raw().to_bits()),
            _phantom: PhantomData,
        }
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
}

pub trait EdgeVisitable {
    fn visit_edges(&self, visitor: &mut dyn Visitor);
}

impl EdgeVisitable for () {
    fn visit_edges(&self, _visitor: &mut dyn Visitor) {}
}

/// Type-erased per-thread heap.
pub struct Heap {
    local: Option<Box<dyn LocalHeap>>,
    tlab: Tlab,
    barrier: WriteBarrier,
    known: *const WellKnown,
    stub_cache: Arc<Mutex<StubCache>>,
    #[cfg(feature = "stress-minor-gc")]
    stress_armed: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

unsafe impl Send for Heap {}

impl Heap {
    pub fn can_bump_array(&self, capacity: usize) -> bool {
        #[cfg(feature = "stress-minor-gc")]
        if self.stress_armed.load(std::sync::atomic::Ordering::Acquire) {
            return false;
        }
        let elements = FixedArray::<Dynamic>::layout_for(capacity)
            .size()
            .next_multiple_of(Tlab::ALIGN);
        let object = Object::layout_for().size().next_multiple_of(Tlab::ALIGN);
        self.tlab.kind() == TlabKind::Young && self.tlab.remaining() >= elements + object
    }

    #[inline(always)]
    fn local(&self) -> &dyn LocalHeap {
        self.local.as_deref().expect("heap used while detached")
    }

    #[inline]
    pub fn allocate_raw(&mut self, layout: Layout) -> Result<NonNull<u8>, AllocError> {
        debug_assert!(
            layout.align() <= Tlab::ALIGN,
            "unsupported allocation alignment {}",
            layout.align()
        );
        let size = layout.size().next_multiple_of(Tlab::ALIGN);
        if let Some(ptr) = self.tlab.try_alloc(size) {
            return Ok(ptr.as_non_null());
        }
        self.allocate_slow(size)
    }

    #[cold]
    #[inline(never)]
    fn allocate_slow(&mut self, size: usize) -> Result<NonNull<u8>, AllocError> {
        self.tlab.invalidate();
        let mut tlab = self.local().allocate_slow(size)?;
        let ptr = tlab
            .try_alloc(size)
            .expect("collector must supply a TLAB of at least min_size");
        self.tlab = tlab;
        Ok(ptr.as_non_null())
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

    pub fn enter_syscall<R>(&mut self, f: impl FnOnce() -> R) -> R {
        struct Unblock<'a>(&'a dyn LocalHeap);

        impl Drop for Unblock<'_> {
            fn drop(&mut self) {
                self.0.unblock();
            }
        }

        self.tlab.invalidate();
        let local = self.local();
        let _cancelled = local.block();
        let guard = Unblock(local);
        let result = f();
        drop(guard);
        result
    }

    pub fn cancel_executions(&mut self, protocol: &dyn Fn()) {
        self.tlab.invalidate();
        self.local().cancel_executions(protocol)
    }

    #[inline]
    pub fn safepoint_poll(&mut self) -> bool {
        if self.collection_requested() {
            self.tlab.invalidate();
            self.local().park_for_collection() && self.take_cancel()
        } else {
            false
        }
    }

    pub fn collect(&mut self) {
        self.tlab.invalidate();
        self.local().force_collect();
    }

    pub fn collect_minor(&mut self) {
        self.tlab.invalidate();
        self.local().collect_minor();
    }

    pub fn exclusive(&mut self, work: impl FnOnce(&Heap)) {
        self.tlab.invalidate();
        let local = self.local();
        let heap: &Heap = self;
        let mut work = Some(work);
        local.exclusive(&mut || (work.take().expect("exclusive work runs once"))(heap));
    }

    #[inline(always)]
    fn init_object_metadata<T: GcAlloc>(&self, object: HeapRef<'_, T>, kind: TlabKind) {
        if kind == TlabKind::Young {
            return;
        }
        let header = object.header();
        let map = header.map(self);
        self.write_barrier(object, header.map.as_raw(), map.erase());
    }

    #[inline(always)]
    pub fn allocation_is_young(&self) -> bool {
        self.tlab.kind() == TlabKind::Young
    }

    #[inline]
    pub fn allocate<'h, T: GcAlloc>(&'h mut self, config: T::Init<'_>) -> HeapRef<'h, T> {
        #[cfg(feature = "stress-minor-gc")]
        if self.stress_armed.load(std::sync::atomic::Ordering::Acquire) {
            self.collect_minor();
        }
        let raw = self
            .allocate_raw(T::layout_for(&config))
            .expect("heap allocation failed (out of memory)");
        let mut ptr = raw.cast::<T>();
        unsafe { ptr.as_mut() }.init(self, &config);
        let object = unsafe { HeapRef::from_non_null(ptr) };
        self.init_object_metadata(object, self.tlab.kind());
        object
    }

    #[inline]
    pub fn allocate_handle<'s, T: GcAlloc>(
        &mut self,
        config: T::Init<'_>,
        handles: &'s HandleScope<'_>,
    ) -> Handle<'s, T> {
        self.allocate::<T>(config).as_handle(handles)
    }

    pub fn allocate_hole_array(&mut self, len: usize) -> HeapRef<'_, FixedArray> {
        #[cfg(feature = "stress-minor-gc")]
        if self.stress_armed.load(std::sync::atomic::Ordering::Acquire) {
            self.collect_minor();
        }
        let raw = self
            .allocate_raw(FixedArray::<Dynamic>::layout_for(len))
            .expect("heap allocation failed (out of memory)");
        self.init_hole_array_raw(raw, len)
    }

    fn init_hole_array_raw<'h>(&'h self, raw: NonNull<u8>, len: usize) -> HeapRef<'h, FixedArray> {
        let fill = self.known().the_hole.get(self).erase();
        let mut ptr = raw.cast::<FixedArray>();
        let obj = unsafe { ptr.as_mut() };
        obj.header.map.init_value(self.known().array_map.get(self));
        obj.size = Smi::new(len as i64);
        for i in 0..len {
            obj.element_slot(i).init_value(fill);
        }
        let object = unsafe { HeapRef::from_non_null(ptr) };
        self.init_object_metadata(object, self.tlab.kind());
        object
    }

    pub fn allocate_hole_weak_array(&mut self, len: usize) -> HeapRef<'_, WeakFixedArray> {
        #[cfg(feature = "stress-minor-gc")]
        if self.stress_armed.load(std::sync::atomic::Ordering::Acquire) {
            self.collect_minor();
        }
        let raw = self
            .allocate_raw(WeakFixedArray::<Dynamic>::layout_for(len))
            .expect("heap allocation failed (out of memory)");
        let fill = self.known().the_hole.get(self).erase().as_maybe_weak();
        let mut ptr = raw.cast::<WeakFixedArray>();
        let obj = unsafe { ptr.as_mut() };
        obj.header
            .map
            .init_value(self.known().weak_array_map.get(self));
        obj.size = Smi::new(len as i64);
        for i in 0..len {
            obj.element_slot(i).set_relaxed(self, &*obj, fill);
        }
        let object = unsafe { HeapRef::from_non_null(ptr) };
        self.init_object_metadata(object, self.tlab.kind());
        object
    }

    #[inline]
    pub fn allocate_object<'a>(
        &mut self,
        handles: &'a HandleScope<'_>,
        config: ObjectSlotsInit<'a, '_>,
    ) -> HeapRef<'_, Object> {
        let slots: Handle<'a, FixedArray> = if config.values.is_empty() {
            handles.handle(self.known().empty_fixed_array.get(self))
        } else {
            self.allocate_handle::<FixedArray>(config.values, handles)
        };
        self.allocate::<Object>(ObjectInit {
            map: config.map,
            slots,
            elements: config.elements,
            length: config.length,
        })
    }

    #[inline]
    pub fn new_object<'a>(
        &mut self,
        handles: &'a HandleScope<'_>,
        map: Handle<'a, Map>,
        values: HandleSlice<'a>,
    ) -> HeapRef<'_, Object> {
        let elements = handles.handle(self.known().empty_fixed_array.get(self));
        self.allocate_object(
            handles,
            ObjectSlotsInit {
                map,
                values,
                elements,
                length: 0,
            },
        )
    }

    #[inline]
    pub fn new_object_prealloc<'a>(
        &mut self,
        handles: &'a HandleScope<'_>,
        map: Handle<'a, Map>,
        capacity: usize,
    ) -> HeapRef<'_, Object> {
        let capacity = capacity.max(map.get(self).value_slot_count());
        let slots: Handle<'a, FixedArray> = if capacity == 0 {
            handles.handle(self.known().empty_fixed_array.get(self))
        } else {
            self.allocate_hole_array(capacity).as_handle(handles)
        };
        let elements = handles.handle(self.known().empty_fixed_array.get(self));
        self.allocate::<Object>(ObjectInit {
            map,
            slots,
            elements,
            length: 0,
        })
    }

    #[inline(always)]
    pub fn try_new_construct_receiver<'h>(
        &'h mut self,
        state: &ThreadState,
        callee: Handle<'_, Dynamic>,
    ) -> Option<HeapRef<'h, Object>> {
        if self.tlab.kind() != TlabKind::Young {
            return None;
        }
        #[cfg(feature = "stress-minor-gc")]
        if self.stress_armed.load(std::sync::atomic::Ordering::Acquire) {
            return None;
        }
        let callee_obj = callee.get(self).get_as::<Object>(self)?;
        let capacity = callee_obj
            .callable_info(self)
            .map_or(0, |info| info.expected_slots());
        if state
            .construct_initial_map(self, callee_obj)?
            .value_slot_count()
            > capacity
        {
            return None;
        }
        let total = if capacity == 0 {
            AllocToken::total_for(&[Object::layout_for()])
        } else {
            AllocToken::total_for(&[
                FixedArray::<Dynamic>::layout_for(capacity),
                Object::layout_for(),
            ])
        };
        let token = self.try_allocate_token(total)?;
        let heap = token.heap();
        let callee_obj = callee.get(heap).get_as::<Object>(heap)?;
        let map = state.construct_initial_map(heap, callee_obj)?;
        let empty = heap.known().empty_fixed_array.get(heap);
        let slots = if capacity == 0 {
            empty
        } else {
            token.allocate_raw::<FixedArray>(HoleArrayInit { len: capacity })
        };
        Some(token.allocate_raw::<Object>(ObjectRawInit {
            map,
            slots,
            elements: empty,
            length: 0,
        }))
    }

    #[inline(always)]
    pub fn try_new_float_in<'h>(&'h mut self, roots: &WellKnown, f: f64) -> Option<Value<'h>> {
        self.try_allocate_raw::<Float>((Some(roots), f))
            .map(|value| value.erase())
    }

    #[inline(always)]
    pub fn try_new_float<'h>(&'h mut self, f: f64) -> Option<Value<'h>> {
        self.try_allocate_raw::<Float>((None, f))
            .map(|value| value.erase())
    }

    #[inline(always)]
    pub fn try_new_array_literal_with_realm<'h>(
        &'h mut self,
        realm: Option<&Realm>,
    ) -> Option<HeapRef<'h, Object>> {
        if self.tlab.kind() != TlabKind::Young {
            return None;
        }
        #[cfg(feature = "stress-minor-gc")]
        if self.stress_armed.load(std::sync::atomic::Ordering::Acquire) {
            return None;
        }
        let size = Object::layout_for().size().next_multiple_of(Tlab::ALIGN);
        let raw = self.tlab.try_alloc(size)?.as_non_null();
        let map = match realm {
            Some(realm) => realm.array_map.get(self),
            None => self.known().js_array_map.get(self),
        };
        let empty = self.known().empty_fixed_array.get(self);
        let mut ptr = raw.cast::<Object>();
        unsafe { ptr.as_mut() }.init_fields(self, map, empty, empty, 0);
        let object = unsafe { HeapRef::from_non_null(ptr) };
        self.init_object_metadata(object, TlabKind::Young);
        Some(object)
    }

    #[inline(always)]
    pub fn try_new_object_from_literal<'h>(
        &'h mut self,
        vector: Handle<'_, FeedbackVector>,
        slot: usize,
    ) -> Option<HeapRef<'h, Object>> {
        if self.tlab.kind() != TlabKind::Young {
            return None;
        }
        #[cfg(feature = "stress-minor-gc")]
        if self.stress_armed.load(std::sync::atomic::Ordering::Acquire) {
            return None;
        }
        let capacity = vector.get(self).read_map(self, slot)?.value_slot_count();
        let total = if capacity == 0 {
            AllocToken::total_for(&[Object::layout_for()])
        } else {
            AllocToken::total_for(&[
                FixedArray::<Dynamic>::layout_for(capacity),
                Object::layout_for(),
            ])
        };
        let token = self.try_allocate_token(total)?;
        let heap = token.heap();
        let map = vector.get(heap).read_map(heap, slot)?;
        let empty = heap.known().empty_fixed_array.get(heap);
        let slots = if capacity == 0 {
            empty
        } else {
            token.allocate_raw::<FixedArray>(HoleArrayInit { len: capacity })
        };
        Some(token.allocate_raw::<Object>(ObjectRawInit {
            map,
            slots,
            elements: empty,
            length: 0,
        }))
    }

    #[inline(always)]
    pub fn try_new_empty_object_with_realm<'h>(
        &'h mut self,
        realm: Option<&Realm>,
    ) -> Option<HeapRef<'h, Object>> {
        if self.tlab.kind() != TlabKind::Young {
            return None;
        }
        #[cfg(feature = "stress-minor-gc")]
        if self.stress_armed.load(std::sync::atomic::Ordering::Acquire) {
            return None;
        }
        let size = Object::layout_for().size().next_multiple_of(Tlab::ALIGN);
        let raw = self.tlab.try_alloc(size)?.as_non_null();
        let map = match realm {
            Some(realm) => realm.object_initial_map.get(self),
            None => self.known().object_initial_map.get(self),
        };
        let empty = self.known().empty_fixed_array.get(self);
        let mut ptr = raw.cast::<Object>();
        unsafe { ptr.as_mut() }.init_fields(self, map, empty, empty, 0);
        let object = unsafe { HeapRef::from_non_null(ptr) };
        self.init_object_metadata(object, TlabKind::Young);
        Some(object)
    }

    #[inline]
    pub fn new_number<'h>(&'h mut self, f: f64) -> Value<'h> {
        if let Some(s) = Smi::from_f64(f) {
            return s.into_value();
        }
        self.allocate::<Float>(f).erase()
    }

    pub fn new_array(
        &mut self,
        scope: &HandleScope<'_>,
        values: HandleSlice<'_>,
    ) -> HeapRef<'_, Object> {
        let map = scope.handle(self.known().js_array_map.get(self));
        self.new_array_with_map(scope, values, map)
    }

    pub fn new_array_with_map(
        &mut self,
        scope: &HandleScope<'_>,
        values: HandleSlice<'_>,
        map: Handle<'_, Map>,
    ) -> HeapRef<'_, Object> {
        let elements = if values.is_empty() {
            self.known().empty_fixed_array.get_handle(self, scope)
        } else {
            self.allocate_handle::<FixedArray>(values, scope)
        };
        self.allocate_object(
            scope,
            ObjectSlotsInit {
                map,
                values: HandleSlice::EMPTY,
                elements,
                length: values.len(),
            },
        )
    }

    pub fn new_array_with_capacity(
        &mut self,
        scope: &HandleScope<'_>,
        capacity: usize,
    ) -> HeapRef<'_, Object> {
        let map = scope.handle(self.known().js_array_map.get(self));
        self.new_array_with_capacity_and_map(scope, capacity, map)
    }

    pub fn new_array_with_capacity_and_map(
        &mut self,
        scope: &HandleScope<'_>,
        capacity: usize,
        map: Handle<'_, Map>,
    ) -> HeapRef<'_, Object> {
        let elements = self.allocate_hole_array(capacity).as_handle(scope);
        self.allocate_object(
            scope,
            ObjectSlotsInit {
                map,
                values: HandleSlice::EMPTY,
                elements,
                length: 0,
            },
        )
    }

    #[inline(always)]
    pub fn try_new_array_with_capacity_with_realm<'h>(
        &'h mut self,
        capacity: usize,
        realm: Option<&Realm>,
    ) -> Option<HeapRef<'h, Object>> {
        self.try_new_array_with_capacity_and_length_with_realm(capacity, 0, realm)
    }

    #[inline(always)]
    pub fn try_new_array_with_capacity_and_length_with_realm<'h>(
        &'h mut self,
        capacity: usize,
        length: usize,
        realm: Option<&Realm>,
    ) -> Option<HeapRef<'h, Object>> {
        if self.tlab.kind() != TlabKind::Young {
            return None;
        }
        #[cfg(feature = "stress-minor-gc")]
        if self.stress_armed.load(std::sync::atomic::Ordering::Acquire) {
            return None;
        }
        let total = if capacity == 0 {
            AllocToken::total_for(&[Object::layout_for()])
        } else {
            AllocToken::total_for(&[
                FixedArray::<Dynamic>::layout_for(capacity),
                Object::layout_for(),
            ])
        };
        let token = self.try_allocate_token(total)?;
        let heap = token.heap();
        let empty = heap.known().empty_fixed_array.get(heap);
        let map = match realm {
            Some(realm) if length == 0 => realm.array_map.get(heap),
            Some(realm) => realm.holey_array_map.get(heap),
            None if length == 0 => heap.known().js_array_map.get(heap),
            None => heap.known().holey_array_map.get(heap),
        };
        let elements = if capacity == 0 {
            empty
        } else {
            token.allocate_raw::<FixedArray>(HoleArrayInit { len: capacity })
        };
        Some(token.allocate_raw::<Object>(ObjectRawInit {
            map,
            slots: empty,
            elements,
            length,
        }))
    }

    pub fn new_array_with_realm(
        &mut self,
        scope: &HandleScope<'_>,
        values: HandleSlice<'_>,
        realm: Option<&Realm>,
    ) -> HeapRef<'_, Object> {
        let elements = if values.is_empty() {
            self.known().empty_fixed_array.get_handle(self, scope)
        } else {
            self.allocate_handle::<FixedArray>(values, scope)
        };
        let map = match realm {
            Some(realm) => realm.array_map.get_handle(self, scope),
            None => self.known().js_array_map.get_handle(self, scope),
        };
        self.allocate_object(
            scope,
            ObjectSlotsInit {
                map,
                values: HandleSlice::EMPTY,
                elements,
                length: values.len(),
            },
        )
    }

    pub fn new_array_with_capacity_with_realm(
        &mut self,
        scope: &HandleScope<'_>,
        capacity: usize,
        realm: Option<&Realm>,
    ) -> HeapRef<'_, Object> {
        let elements = self.allocate_hole_array(capacity).as_handle(scope);
        let map = match realm {
            Some(realm) => realm.array_map.get_handle(self, scope),
            None => self.known().js_array_map.get_handle(self, scope),
        };
        self.allocate_object(
            scope,
            ObjectSlotsInit {
                map,
                values: HandleSlice::EMPTY,
                elements,
                length: 0,
            },
        )
    }

    #[inline(always)]
    pub fn try_allocate_token(&mut self, total: Layout) -> Option<AllocToken<'_>> {
        if self.tlab.kind() != TlabKind::Young {
            return None;
        }
        #[cfg(feature = "stress-minor-gc")]
        if self.stress_armed.load(std::sync::atomic::Ordering::Acquire) {
            return None;
        }
        let size = total.size().next_multiple_of(Tlab::ALIGN);
        let raw = self.tlab.try_alloc(size)?.as_non_null();
        Some(unsafe { AllocToken::new(self, raw, total, TlabKind::Young) })
    }

    pub fn try_allocate_raw<'h, T: GcAllocRaw>(
        &'h mut self,
        config: T::RawInit<'_>,
    ) -> Option<HeapRef<'h, T>> {
        if self.tlab.kind() != TlabKind::Young {
            return None;
        }
        #[cfg(feature = "stress-minor-gc")]
        if self.stress_armed.load(std::sync::atomic::Ordering::Acquire) {
            return None;
        }
        let size = T::layout_for_raw(&config)
            .size()
            .next_multiple_of(Tlab::ALIGN);
        let raw = self.tlab.try_alloc(size)?.as_non_null();
        let mut ptr = raw.cast::<T>();
        unsafe { ptr.as_mut() }.init_raw_fields(self, &config);
        let object = unsafe { HeapRef::from_non_null(ptr) };
        self.init_object_metadata(object, self.tlab.kind());
        Some(object)
    }

    pub fn allocate_token(&mut self, total: Layout) -> AllocToken<'_> {
        let layout =
            Layout::from_size_align(total.size(), total.align().max(16)).expect("token layout");
        let raw = self
            .allocate_raw(layout)
            .expect("heap allocation failed (out of memory)");
        let kind = self.tlab.kind();
        unsafe { AllocToken::new(self, raw, total, kind) }
    }

    pub fn allocate_token_enter_heap<R>(
        &mut self,
        total: Layout,
        f: impl for<'h> FnOnce(&AllocToken<'_>, &'h Heap) -> R,
    ) -> R {
        let token = self.allocate_token(total);
        f(&token, token.heap())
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
