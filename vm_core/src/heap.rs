use crate::stub_cache::StubCache;
use crate::{
    AllocError, FeedbackVector, FixedArray, Float, GcHost, Handle, HandleScope, HandleSlice,
    HeapBackend, HeapObject, HeapObjectRaw, HeapStats, HoleArrayInit, LocalHeap, Map, MaybeWeak,
    MaybeWeakStore, Object, ObjectInit, ObjectRawInit, ObjectSlotsInit, PrototypeRegistry, RawCell,
    Realm, STRONG_PTR, SharedHeap, Smi, Tagged, ThreadState, Tlab, TlabKind, Value, Visitor,
    WEAK_PTR, WeakFixedArray, Word, bootstrap::WellKnown,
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
    /// `total` must match the summed layouts of every
    /// [`AllocToken::allocate`] call made on the returned token.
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

    /// Total layout for parts carved in order; matches the 16-byte minimum
    /// alignment of [`AllocToken::allocate`].
    #[inline(always)]
    pub fn total_for(parts: &[Layout]) -> Layout {
        let mut end = 0usize;
        for part in parts {
            end = end.next_multiple_of(part.align().max(16)) + part.size();
        }
        Layout::from_size_align(end, 16).expect("token layout")
    }

    pub fn allocate<T: HeapObject>(&self, config: T::Init<'_>) -> Tagged<'heap, T> {
        self.allocate_typed(T::layout_for(&config), |object: &mut T, heap: &Heap| {
            object.init(heap, &config)
        })
    }

    /// [`AllocToken::allocate`] with the value rooted in `scope`.
    #[inline]
    pub fn allocate_handle<'s, T: HeapObject>(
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

    /// [`AllocToken::allocate`] for a config whose slots are already
    /// anchored `Tagged` words; no handle scope is involved.
    #[inline(always)]
    pub fn allocate_raw<T: HeapObjectRaw>(&self, config: T::RawInit<'_>) -> Tagged<'heap, T> {
        self.allocate_typed(T::layout_for_raw(&config), |object: &mut T, heap: &Heap| {
            object.init_raw_fields(heap, &config)
        })
    }

    #[inline(always)]
    fn allocate_typed<T: HeapObject>(
        &self,
        layout: Layout,
        init: impl FnOnce(&mut T, &Heap),
    ) -> Tagged<'heap, T> {
        let mut ptr = self.bump(layout).cast::<T>();
        // Safety: the token's reservation proves no GC can run here.
        init(unsafe { ptr.as_mut() }, self.heap());
        // Safety: fresh strong pointer, anchored at this borrow.
        let object = unsafe { Tagged::from_raw_ptr(ptr) };
        self.heap.init_object_metadata(object, self.kind);
        object
    }

    /// Abandon the rest of the reservation: the drop check then sees zero
    /// remaining. For optimistic paths that reserve up front and bail
    /// before carving everything — e.g. a publication that lost a race.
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

pub trait WordType: 'static {
    const IS_HEAP: bool;
}

impl WordType for Value {
    const IS_HEAP: bool = true;
}

impl WordType for Smi {
    const IS_HEAP: bool = false;
}

#[repr(transparent)]
pub struct GcSlot<T = Value> {
    cell: RawCell,
    _phantom: PhantomData<T>,
}
impl<T> GcSlot<T> {
    pub unsafe fn from_value(v: Value) -> Self {
        Self {
            cell: unsafe { RawCell::from_word(v.to_bits()) },
            _phantom: PhantomData,
        }
    }

    /// Re-read the slot under a heap borrow: the word is current (the GC
    /// updates slots in place) and valid for `'a` because no collection
    /// can run while the borrow lives.
    #[inline(always)]
    pub fn get<'a>(&self, _heap: &'a Heap) -> Tagged<'a, T> {
        // Safety: see method docs.
        unsafe { Tagged::from_value_unchecked(Value::from_bits(self.cell.load())) }
    }

    /// The current word without an anchor. It may be moved by a later
    /// collection; only safe to use as an opaque `Value`.
    #[inline(always)]
    pub fn raw(&self) -> Value {
        Value::from_bits(self.cell.load())
    }

    /// The Smi payload if the slot holds one; `None` for pointers. The
    /// heap-free read for slots whose value may be a Smi.
    pub fn try_smi(&self) -> Option<i64> {
        self.raw().to_i64()
    }

    /// The anchored referent, valid for the heap borrow.
    pub fn as_ref<'a>(&self, heap: &'a Heap) -> &'a T
    where
        T: HeapObject,
    {
        self.get(heap).as_ref()
    }

    pub fn set<'h, 'x>(&self, heap: &Heap, host: Tagged<'h, Value>, value: impl Into<Tagged<'x, T>>)
    where
        T: 'x,
    {
        let value = value.into();
        let v = value.raw();
        debug_assert!(!v.is_weak_ptr(), "weak value stored into a strong slot");
        if v.is_ptr() {
            heap.write_barrier(host, self.as_raw(), value.erase());
        }
        self.cell.store_raw(v.to_bits());
    }

    pub fn as_raw(&self) -> &RawCell {
        &self.cell
    }

    /// The slot's current value, rooted in `scope`.
    #[inline]
    pub fn get_handle<'s>(&self, heap: &Heap, scope: &'s HandleScope<'_>) -> Handle<'s, T>
    where
        T: 's,
    {
        scope.handle(self.get(heap))
    }

    /// The slot itself used as a handle, with no scope-slot allocation. Only
    /// possible for slots in storage that is stable forever (a root table);
    /// object-embedded slots are not `'static` and cannot use this.
    #[inline]
    pub fn root_handle(&'static self) -> Handle<'static, T> {
        // Safety: `'static` storage is stable across collections and the
        // slot is GC-visited by construction.
        unsafe { Handle::from_location(NonNull::from(self).cast()) }
    }

    /// Initialize a slot without the generational barrier. The caller
    /// guarantees no old→young edge can form: either the host is a fresh
    /// (young) allocation, or `value` is a known old object (e.g. a
    /// bootstrap map). Hot object constructors use this for the header map.
    #[inline]
    pub fn init<'x, U: 'x>(&self, value: impl Into<Tagged<'x, U>>) {
        let v = value.into().raw();
        debug_assert!(!v.is_weak_ptr(), "weak value stored into a strong slot");
        self.cell.store_raw(v.to_bits());
    }

    /// Initialize a slot from a value already typed for exactly this slot.
    /// Avoids the `Into` inference ambiguity for slot types such as
    /// `SlotName` that have several `From` conversions.
    #[inline]
    pub fn init_tagged<'x>(&self, value: Tagged<'x, T>)
    where
        T: 'x,
    {
        let v = value.raw();
        debug_assert!(!v.is_weak_ptr(), "weak value stored into a strong slot");
        self.cell.store_raw(v.to_bits());
    }

    pub const fn raw_get(this: *const Self) -> *mut T {
        this as *const T as *mut T
    }
}

impl GcSlot<Smi> {
    #[inline]
    pub fn to_smi(&self) -> Smi {
        Smi::decode(self.raw()).expect("GcSlot invariant violated")
    }

    /// The slot's value without the tag check: a `GcSlot<Smi>` is only ever
    /// written an encoded Smi (debug-asserted), so hot readers can skip
    /// `to_smi`'s branch and panic path.
    #[inline(always)]
    pub fn to_smi_unchecked(&self) -> Smi {
        let raw = self.raw();
        debug_assert!(raw.is_smi(), "GcSlot<Smi> invariant violated");
        Smi::new((raw.to_bits() as i64) >> 1)
    }
}

#[repr(transparent)]
pub struct MaybeWeakGcSlot<T = Value> {
    cell: RawCell,
    _phantom: PhantomData<MaybeWeak<T>>,
}

unsafe impl<T> Send for MaybeWeakGcSlot<T> {}
unsafe impl<T> Sync for MaybeWeakGcSlot<T> {}

impl<T: HeapObject> MaybeWeakGcSlot<T> {
    /// A standalone weak cell. Root cells are scanned on every collection, so
    /// no write barrier is taken.
    pub fn new_weak(value: Tagged<'_, T>) -> Self {
        let weak = Value::from_bits(value.raw().to_bits() | WEAK_PTR);
        Self {
            // Safety: constructing the storage word of a fresh cell.
            cell: unsafe { RawCell::from_word(weak.to_bits()) },
            _phantom: PhantomData,
        }
    }

    /// A standalone cell holding a strong reference: the GC treats it as
    /// reachable until the entry is weakened.
    pub fn new_strong(value: Tagged<'_, T>) -> Self {
        debug_assert!(
            !value.raw().is_weak_ptr(),
            "weak value stored into a strong cell"
        );
        Self {
            // Safety: constructing the storage word of a fresh cell.
            cell: unsafe { RawCell::from_word(value.raw().to_bits()) },
            _phantom: PhantomData,
        }
    }
}

impl<T> MaybeWeakGcSlot<T> {
    pub unsafe fn from_value(v: Value) -> Self {
        Self {
            cell: unsafe { RawCell::from_word(v.to_bits()) },
            _phantom: PhantomData,
        }
    }

    #[inline(always)]
    pub fn get<'a>(&self, _heap: &'a Heap) -> Tagged<'a, MaybeWeak<T>> {
        unsafe { Tagged::from_maybe_weak_unchecked(Value::from_bits(self.cell.load())) }
    }

    /// The current word without an anchor. It may be moved by a later
    /// collection; only safe to use as an opaque `Value`.
    #[inline(always)]
    pub fn raw(&self) -> Value {
        Value::from_bits(self.cell.load())
    }

    #[inline(always)]
    pub fn is_cleared(&self) -> bool {
        self.raw().is_cleared()
    }

    /// The anchored referent if the slot holds a live reference (strong or
    /// weak); `None` once it is cleared.
    pub fn as_ref<'a>(&self, heap: &'a Heap) -> Option<&'a T>
    where
        T: HeapObject,
    {
        self.get(heap).as_strong().map(|t| t.as_ref())
    }

    #[inline(always)]
    pub fn as_raw(&self) -> &RawCell {
        &self.cell
    }
}

impl<T> MaybeWeakGcSlot<T> {
    /// Stores a strong or maybe-weak word, taking the barrier for live
    /// references.
    pub fn set<'h, 'x, V>(&self, heap: &Heap, host: Tagged<'h, Value>, value: V)
    where
        V: MaybeWeakStore<'x, T>,
        T: 'x,
    {
        let value = value.into_stored();
        if let Some(live) = value.as_strong() {
            heap.write_barrier(host, self.as_raw(), live.erase());
        }
        self.cell.store_raw(value.raw().to_bits());
    }

    /// Resolve a live reference (strong or weak) to its strong view;
    /// `None` once cleared.
    #[inline(always)]
    pub fn get_strong<'a>(&self, _heap: &'a Heap) -> Option<Tagged<'a, T>> {
        let word = self.raw();
        if !word.is_ptr() || word.is_cleared() {
            return None;
        }
        let strong = Value::from_bits(word.raw_addr() | STRONG_PTR);
        Some(unsafe { Tagged::from_value_unchecked(strong) })
    }
}

/// A [`MaybeWeakGcSlot`] whose word is read and written atomically.
///
/// Shared mutable weak storage (feedback pairs and weak arrays) uses this;
/// the non-atomic slot remains for GC-owned or single-threaded cells.
#[repr(transparent)]
pub struct AtomicMaybeWeakGcSlot<T = Value> {
    slot: MaybeWeakGcSlot<T>,
}

unsafe impl<T> Send for AtomicMaybeWeakGcSlot<T> {}
unsafe impl<T> Sync for AtomicMaybeWeakGcSlot<T> {}

impl<T> AtomicMaybeWeakGcSlot<T> {
    /// An empty weak slot. `get_strong` reports `None` until a weak value is
    /// stored.
    ///
    /// # Safety
    /// The caller must publish no value before the slot is first visited or
    /// explicitly initialized.
    pub unsafe fn uninit() -> Self {
        // Safety: a Smi placeholder is a valid visited word; `get_strong`
        // rejects it before it can be interpreted as a pointer.
        Self {
            slot: unsafe { MaybeWeakGcSlot::from_value(Value::from_bits(0)) },
        }
    }

    #[inline(always)]
    pub fn load_word(&self, order: Ordering) -> Word {
        self.slot.as_raw().load_atomic(order)
    }

    #[inline(always)]
    pub fn store_word(&self, word: Word, order: Ordering) {
        self.slot.as_raw().store_atomic(word, order);
    }

    /// The current word without an anchor.
    #[inline(always)]
    pub fn raw(&self) -> Value {
        Value::from_bits(self.load_word(Ordering::Relaxed))
    }

    #[inline(always)]
    pub fn is_cleared(&self) -> bool {
        self.raw().is_cleared()
    }

    #[inline(always)]
    pub fn get<'a>(&self, _heap: &'a Heap) -> Tagged<'a, MaybeWeak<T>> {
        unsafe {
            Tagged::from_maybe_weak_unchecked(Value::from_bits(self.load_word(Ordering::Relaxed)))
        }
    }

    #[inline(always)]
    pub fn get_acquire<'a>(&self, _heap: &'a Heap) -> Tagged<'a, MaybeWeak<T>> {
        unsafe {
            Tagged::from_maybe_weak_unchecked(Value::from_bits(self.load_word(Ordering::Acquire)))
        }
    }

    #[inline(always)]
    pub fn as_raw(&self) -> &RawCell {
        self.slot.as_raw()
    }

    /// Resolve a live reference (strong or weak) to its strong view;
    /// `None` once cleared.
    #[inline(always)]
    pub fn get_strong<'a>(&self, _heap: &'a Heap) -> Option<Tagged<'a, T>> {
        let word = self.raw();
        if !word.is_ptr() || word.is_cleared() {
            return None;
        }
        let strong = Value::from_bits(word.raw_addr() | STRONG_PTR);
        Some(unsafe { Tagged::from_value_unchecked(strong) })
    }

    fn store_maybe<'h, 'x>(
        &self,
        heap: &Heap,
        host: Tagged<'h, Value>,
        value: Tagged<'x, MaybeWeak<T>>,
        order: Ordering,
    ) {
        if let Some(live) = value.as_strong() {
            heap.write_barrier(host, self.as_raw(), live.erase());
        }
        self.store_word(value.raw().to_bits(), order);
    }
}

impl<T> AtomicMaybeWeakGcSlot<T> {
    pub fn set<'h, 'x, V>(&self, heap: &Heap, host: Tagged<'h, Value>, value: V)
    where
        V: MaybeWeakStore<'x, T>,
        T: 'x,
    {
        self.store_maybe(heap, host, value.into_stored(), Ordering::Relaxed);
    }

    pub fn set_release<'h, 'x, V>(&self, heap: &Heap, host: Tagged<'h, Value>, value: V)
    where
        V: MaybeWeakStore<'x, T>,
        T: 'x,
    {
        self.store_maybe(heap, host, value.into_stored(), Ordering::Release);
    }
}

/// A slot that is either empty (the hole) or holds a strong reference to `T`.
///
/// Empty is encoded as the well-known hole object, so the slot is always a
/// valid strong value that the GC can trace.
#[repr(transparent)]
pub struct OptionGcSlot<T = Value> {
    slot: GcSlot<T>,
}

impl<T> OptionGcSlot<T> {
    pub unsafe fn from_value(v: Value) -> Self {
        Self {
            slot: unsafe { GcSlot::from_value(v) },
        }
    }

    pub fn raw(&self) -> Value {
        self.slot.raw()
    }

    pub fn get<'a>(&self, heap: &'a Heap) -> Option<Tagged<'a, T>> {
        // Safety: fresh root-slot read for a word comparison.
        if self.raw() == heap.known().the_hole.raw() {
            return None;
        }
        Some(self.slot.get(heap))
    }

    /// The anchored referent if the slot is not the hole.
    pub fn as_ref<'a>(&self, heap: &'a Heap) -> Option<&'a T>
    where
        T: HeapObject,
    {
        self.get(heap).map(|t| t.as_ref())
    }

    pub fn as_raw(&self) -> &RawCell {
        self.slot.as_raw()
    }

    pub fn set<'h, 'x>(&self, heap: &Heap, host: Tagged<'h, Value>, value: impl Into<Tagged<'x, T>>)
    where
        T: 'x,
    {
        self.slot.set(heap, host, value);
    }

    pub fn clear(&self, heap: &Heap) {
        // Safety: fresh root-slot read for a word store.
        self.slot
            .cell
            .store_raw(heap.known().the_hole.raw().to_bits());
    }
}

/// A strongly-held GC slot whose word is read and written atomically:
/// shared mutable map state (slack tracking) that several mutators may
/// touch. Smi payloads need no barrier; pointer stores go through the
/// generational barrier.
#[repr(transparent)]
pub struct AtomicGcSlot<T = Value> {
    slot: GcSlot<T>,
}

unsafe impl<T> Send for AtomicGcSlot<T> {}
unsafe impl<T> Sync for AtomicGcSlot<T> {}

impl<T> AtomicGcSlot<T> {
    /// Initialize a slot without the generational barrier. The caller
    /// guarantees the host object is not published yet.
    #[inline(always)]
    pub fn init<'x, U: 'x>(&self, value: impl Into<Tagged<'x, U>>) {
        let v = value.into().raw();
        debug_assert!(!v.is_weak_ptr(), "weak value stored into a strong slot");
        self.slot
            .as_raw()
            .store_atomic(v.to_bits(), Ordering::Relaxed);
    }

    #[inline(always)]
    pub fn init_tagged<'x>(&self, value: Tagged<'x, T>)
    where
        T: 'x,
    {
        debug_assert!(!value.is_weak_ptr(), "weak value stored into a strong slot");
        self.slot
            .as_raw()
            .store_atomic(value.raw().to_bits(), Ordering::Relaxed);
    }

    #[inline(always)]
    pub fn get<'a>(&self, heap: &'a Heap) -> Tagged<'a, T> {
        self.load(heap)
    }

    #[inline(always)]
    pub fn raw(&self) -> Value {
        Value::from_bits(self.slot.as_raw().load_atomic(Ordering::Acquire))
    }

    #[inline(always)]
    pub fn load_word(&self, _heap: &Heap) -> Word {
        self.slot
            .as_raw()
            .load_atomic(core::sync::atomic::Ordering::Acquire)
    }

    #[inline(always)]
    pub fn store_word(&self, word: Word) {
        self.slot.as_raw().store_atomic(word, Ordering::Release);
    }

    #[inline]
    pub fn compare_exchange_word(&self, current: Word, new: Word) -> Result<Word, Word> {
        self.slot.as_raw().compare_exchange(
            current,
            new,
            core::sync::atomic::Ordering::AcqRel,
            core::sync::atomic::Ordering::Acquire,
        )
    }

    /// Atomic value swap. The new reference is published before the barrier
    /// runs; Kette collections stop the world, so no mutator can scan the
    /// host between the swap and the remembered-set update.
    pub fn swap_value<'h, 'x>(
        &self,
        heap: &Heap,
        host: Tagged<'h, Value>,
        value: Tagged<'x, Value>,
    ) -> Word {
        let value = value.erase();
        debug_assert!(
            !value.raw().is_weak_ptr(),
            "weak value stored into a strong slot"
        );
        let old = self
            .slot
            .as_raw()
            .swap_atomic(value.raw().to_bits(), Ordering::AcqRel);
        if value.raw().is_ptr() {
            heap.write_barrier(host, self.slot.as_raw(), value);
        }
        old
    }

    /// Atomic compare-and-exchange. The barrier is only needed for a
    /// successful publication of the new pointer.
    pub fn compare_exchange_value<'h, 'x>(
        &self,
        heap: &Heap,
        host: Tagged<'h, Value>,
        expected: Word,
        value: Tagged<'x, Value>,
    ) -> Result<Word, Word> {
        let value = value.erase();
        debug_assert!(
            !value.raw().is_weak_ptr(),
            "weak value stored into a strong slot"
        );
        match self.slot.as_raw().compare_exchange(
            expected,
            value.raw().to_bits(),
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(old) => {
                if value.raw().is_ptr() {
                    heap.write_barrier(host, self.slot.as_raw(), value);
                }
                Ok(old)
            }
            Err(old) => Err(old),
        }
    }

    #[inline(always)]
    pub fn as_raw(&self) -> &RawCell {
        self.slot.as_raw()
    }

    #[inline(always)]
    pub fn load<'a>(&self, heap: &'a Heap) -> Tagged<'a, T> {
        // Safety: the GC keeps slots current; anchored by the borrow.
        unsafe { Tagged::from_value_unchecked(Value::from_bits(self.load_word(heap))) }
    }

    #[inline(always)]
    pub fn set<'h, 'x>(&self, heap: &Heap, host: Tagged<'h, Value>, value: impl Into<Tagged<'x, T>>)
    where
        T: 'x,
    {
        let value = value.into();
        let v = value.raw();
        debug_assert!(!v.is_weak_ptr(), "weak value stored into a strong slot");
        if v.is_ptr() {
            heap.write_barrier(host, self.slot.as_raw(), value.erase());
        }
        self.store_word(v.to_bits());
    }
}

impl AtomicGcSlot<Smi> {
    /// The packed Smi payload without a heap borrow.
    #[inline(always)]
    pub fn load_smi_relaxed(&self) -> Smi {
        let raw = self.slot.as_raw().load_atomic(Ordering::Relaxed);
        debug_assert!(
            Value::from_bits(raw).is_smi(),
            "AtomicGcSlot<Smi> invariant violated"
        );
        Smi::new((raw as i64) >> 1)
    }

    /// The packed Smi payload without a heap borrow, with acquire ordering.
    #[inline(always)]
    pub fn load_smi_acquire(&self) -> Smi {
        let raw = self.slot.as_raw().load_atomic(Ordering::Acquire);
        debug_assert!(
            Value::from_bits(raw).is_smi(),
            "AtomicGcSlot<Smi> invariant violated"
        );
        Smi::new((raw as i64) >> 1)
    }

    /// The packed Smi payload (used for bit-field counters).
    pub fn load_smi(&self, heap: &Heap) -> Smi {
        Smi::decode(Value::from_bits(self.load_word(heap)))
            .expect("AtomicGcSlot<Smi> invariant violated")
    }

    pub fn store_smi(&self, value: Smi) {
        self.store_word(value.into_tagged().raw().to_bits());
    }

    pub fn compare_exchange_smi(&self, current: Smi, new: Smi) -> Result<Smi, Smi> {
        let decode = |word: Word| {
            Smi::decode(Value::from_bits(word)).expect("AtomicGcSlot<Smi> invariant violated")
        };
        self.compare_exchange_word(
            current.into_tagged().raw().to_bits(),
            new.into_tagged().raw().to_bits(),
        )
        .map(decode)
        .map_err(decode)
    }
}

#[repr(transparent)]
pub struct AtomicOptionGcSlot<T = Value> {
    slot: OptionGcSlot<T>,
}

unsafe impl<T> Send for AtomicOptionGcSlot<T> {}
unsafe impl<T> Sync for AtomicOptionGcSlot<T> {}

impl<T> AtomicOptionGcSlot<T> {
    /// An empty root slot. `load` reports `None` until the first `store`.
    pub fn uninit() -> Self {
        // Safety: a Smi placeholder is a valid visited word; `load` rejects
        // it before it can be interpreted as a typed pointer.
        unsafe { Self::from_value(Smi::new(0).encode()) }
    }

    /// Build a root cell initialised to `hole` or a strong word.
    ///
    /// # Safety
    /// `v` must be the hole, the cleared sentinel, or a strong heap pointer
    /// whose referent stays alive while this slot is a GC root.
    pub unsafe fn from_value(v: Value) -> Self {
        Self {
            slot: unsafe { OptionGcSlot::from_value(v) },
        }
    }

    pub fn clear(&self, heap: &Heap) {
        self.slot.clear(heap);
    }

    /// Store into an off-heap root slot: scanned directly, no barrier.
    pub fn store<'x, U>(&self, value: Tagged<'x, U>) {
        self.store_word(value.raw().to_bits());
    }

    /// Store into an in-object slot: applies the generational barrier.
    pub fn set<'h, 'x, U>(&self, heap: &Heap, host: Tagged<'h, Value>, value: Tagged<'x, U>)
    where
        U: 'x,
    {
        let value = value.erase();
        debug_assert!(
            !value.raw().is_weak_ptr(),
            "weak value stored into a strong slot"
        );
        if value.raw().is_ptr() {
            heap.write_barrier(host, self.slot.as_raw(), value);
        }
        self.store_word(value.raw().to_bits());
    }

    /// Atomic word store without a write barrier. Root slots are always
    /// scanned, so roots do not need the generational barrier.
    pub fn store_word(&self, word: Word) {
        self.slot.as_raw().store_atomic(word, Ordering::Release);
    }

    pub fn load_word(&self, _heap: &Heap) -> Word {
        self.slot
            .slot
            .as_raw()
            .load_atomic(core::sync::atomic::Ordering::Acquire)
    }

    pub fn load<'a>(&self, heap: &'a Heap) -> Option<Tagged<'a, T>> {
        self.decode(heap, self.load_word(heap))
    }

    pub fn decode<'a>(&self, heap: &'a Heap, word: Word) -> Option<Tagged<'a, T>> {
        let value = Value::from_bits(word);
        if value == heap.known().the_hole.raw() || !value.is_strong_ptr() {
            return None;
        }
        // Safety: typed option slots hold either the hole or a strong `T`.
        Some(unsafe { Tagged::from_value_unchecked(value) })
    }

    pub fn publish<'h, 'x>(
        &self,
        heap: &Heap,
        host: Tagged<'h, Value>,
        expected: Word,
        value: Tagged<'x, T>,
    ) -> Result<(), Word>
    where
        T: 'x,
    {
        let v = value.raw();
        debug_assert!(!v.is_weak_ptr(), "weak value stored into a strong slot");
        match self.slot.slot.as_raw().compare_exchange(
            expected,
            v.to_bits(),
            core::sync::atomic::Ordering::AcqRel,
            core::sync::atomic::Ordering::Acquire,
        ) {
            Ok(_) => {
                if v.is_ptr() {
                    heap.write_barrier(host, self.slot.as_raw(), value.erase());
                }
                Ok(())
            }
            Err(current) => Err(current),
        }
    }

    pub fn as_raw(&self) -> &RawCell {
        self.slot.as_raw()
    }
}

#[repr(transparent)]
pub struct Register(RawCell);

impl Register {
    #[inline(always)]
    pub unsafe fn from_value(v: Tagged<'_, Value>) -> Self {
        Self(unsafe { RawCell::from_word(v.raw().to_bits()) })
    }

    #[inline(always)]
    pub fn get<'a>(&self, _heap: &'a Heap) -> Tagged<'a, Value> {
        unsafe { Tagged::from_value_unchecked(Value::from_bits(self.0.load())) }
    }

    #[inline(always)]
    pub fn read_smi(&self) -> Smi {
        Smi::decode(Value::from_bits(self.0.load())).expect("register holds a Smi")
    }

    #[inline(always)]
    pub fn raw(&self) -> Value {
        Value::from_bits(self.0.load())
    }

    #[inline(always)]
    pub fn as_ref<'a>(&self, _heap: &'a Heap) -> &'a Value {
        unsafe { &*self.0.as_ptr().cast::<Value>() }
    }

    #[inline(always)]
    pub fn store<'x, T: 'x>(&self, v: Tagged<'x, T>) {
        debug_assert!(!v.is_weak_ptr(), "weak value stored into a strong slot");
        self.0.store_raw(v.raw().to_bits());
    }

    #[inline(always)]
    pub fn as_raw(&self) -> &RawCell {
        &self.0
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
    /// The carrier's allocator.
    local: Option<Box<dyn LocalHeap>>,
    tlab: Tlab,
    known: *const WellKnown,
    prototype_registry: *const PrototypeRegistry,
    stub_cache: Arc<Mutex<StubCache>>,
    transition_lock: Arc<Mutex<()>>,
    #[cfg(feature = "stress-minor-gc")]
    stress_armed: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

unsafe impl Send for Heap {}

impl Heap {
    /// Whether a bump allocation of an array with `capacity` elements plus
    /// its object header fits in the current young window. A `true` makes
    /// the matching `try_new_array_*` call infallible.
    pub fn can_bump_array(&self, capacity: usize) -> bool {
        #[cfg(feature = "stress-minor-gc")]
        if self.stress_armed.load(std::sync::atomic::Ordering::Acquire) {
            return false;
        }
        let elements = FixedArray::<Value>::layout_for(capacity)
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
        // The collector may park or collect below, reclaiming the current
        // window: drop it before crossing the boundary.
        self.tlab.invalidate();
        let mut tlab = self.local().allocate_slow(size)?;
        let ptr = tlab
            .try_alloc(size)
            .expect("collector must supply a TLAB of at least min_size");
        self.tlab = tlab;
        Ok(ptr.as_non_null())
    }

    /// Root table access for allocator/init paths and heap-internal code
    /// (`GcSlot`, `OptionGcSlot`, stack/root machinery, bootstrap).
    /// Normal VM/context-aware code should use `VM::known()` instead.
    pub fn known(&self) -> &'static WellKnown {
        unsafe { &*self.known }
    }

    pub fn prototype_registry(&self) -> &'static PrototypeRegistry {
        unsafe { &*self.prototype_registry }
    }

    pub fn write_barrier(&self, host: Tagged<'_, Value>, slot: &RawCell, value: Tagged<'_, Value>) {
        self.local()
            .write_barrier(host.raw().to_bits(), slot, value.raw().to_bits())
    }

    pub fn is_young(&self, value: Value) -> bool {
        self.local().is_young(value.to_bits())
    }

    pub fn stub_cache(&self) -> &Mutex<StubCache> {
        &self.stub_cache
    }

    pub fn transition_lock(&self) -> &Mutex<()> {
        &self.transition_lock
    }

    #[inline]
    pub fn collection_requested(&self) -> bool {
        self.local().collection_requested()
    }

    #[inline]
    pub fn park_for_collection(&self) -> bool {
        self.local().park_for_collection()
    }

    #[inline]
    pub fn take_cancel(&self) -> bool {
        self.local().take_cancel()
    }

    /// Mark the current mutator as being in a host syscall for the duration
    /// of `f`: the GC does not wait for it at a safepoint. The closure must
    /// not touch the heap; only rooted handles, atomics and host state may
    /// cross the call.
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

    pub fn gc_in_progress(&self) -> bool {
        self.local().gc_in_progress()
    }

    #[inline]
    pub fn safepoint_poll(&mut self) -> bool {
        if self.collection_requested() {
            self.tlab.invalidate();
            self.park_for_collection() && self.take_cancel()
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

    /// Run `work` with every other mutator parked. `work` receives an
    /// immutable heap borrow and must not allocate or enter the VM: only raw
    /// heap updates and cache invalidation belong inside.
    pub fn exclusive(&mut self, work: impl FnOnce(&Heap)) {
        self.tlab.invalidate();
        let local = self.local();
        let heap: &Heap = self;
        let mut work = Some(work);
        local.exclusive(&mut || (work.take().expect("exclusive work runs once"))(heap));
    }

    /// Old and large objects record the header-map slot; young objects are
    /// scanned directly by minor GC.
    #[inline(always)]
    fn init_object_metadata<T: HeapObject>(&self, object: Tagged<'_, T>, kind: TlabKind) {
        if kind == TlabKind::Young {
            return;
        }
        let header = object.header();
        let map = header.map(self);
        self.write_barrier(object.erase(), header.map.as_raw(), map.erase());
    }

    /// Allocate a fresh `T`. The returned `Tagged` is anchored at this
    /// borrow: any further allocation (or anything else requiring
    /// `&mut Heap`) requires rooting it first.
    /// Whether the current allocation window is young space.
    #[inline(always)]
    pub fn allocation_is_young(&self) -> bool {
        self.tlab.kind() == TlabKind::Young
    }

    #[inline]
    pub fn allocate<'a, T: HeapObject>(&'a mut self, config: T::Init<'_>) -> Tagged<'a, T> {
        #[cfg(feature = "stress-minor-gc")]
        if self.stress_armed.load(std::sync::atomic::Ordering::Acquire) {
            self.collect_minor();
        }
        let raw = self
            .allocate_raw(T::layout_for(&config))
            .expect("heap allocation failed (out of memory)");
        let mut ptr = raw.cast::<T>();
        // Safety: raw memory just reserved; no GC can run inside init
        // (the &mut borrow is still outstanding).
        unsafe { ptr.as_mut() }.init(self, &config);
        // Safety: fresh strong pointer, anchored at this borrow.
        let object = unsafe { Tagged::from_raw_ptr(ptr) };
        self.init_object_metadata(object, self.tlab.kind());
        object
    }

    #[inline]
    pub fn allocate_handle<'s, T: HeapObject>(
        &mut self,
        config: T::Init<'_>,
        handles: &'s HandleScope<'_>,
    ) -> Handle<'s, T> {
        self.allocate::<T>(config).as_handle(handles)
    }

    /// Allocate a fresh `FixedArray` of `len` slots, each initialized to
    /// the hole. A specialized single-allocation constructor for array
    /// growth: the caller overwrites the prefix with the old elements, so
    /// no staging slice is ever materialized.
    pub fn allocate_hole_array(&mut self, len: usize) -> Tagged<'_, FixedArray> {
        #[cfg(feature = "stress-minor-gc")]
        if self.stress_armed.load(std::sync::atomic::Ordering::Acquire) {
            self.collect_minor();
        }
        let raw = self
            .allocate_raw(FixedArray::<Value>::layout_for(len))
            .expect("heap allocation failed (out of memory)");
        self.init_hole_array_raw(raw, len)
    }

    /// Initialize freshly reserved `FixedArray` storage as `len` holes.
    fn init_hole_array_raw<'a>(&'a self, raw: NonNull<u8>, len: usize) -> Tagged<'a, FixedArray> {
        // Resolve the fill after the reservation: a TLAB refill above can
        // run a minor collection (the hole is not immortal), and no GC can
        // run between this read and the slot writes below.
        let fill = self.known().the_hole.get(self).raw();
        let mut ptr = raw.cast::<FixedArray>();
        // Safety: raw memory just reserved; no GC can run inside init.
        let obj = unsafe { ptr.as_mut() };
        let host = obj.tagged(self);
        obj.header.map.init(self.known().array_map.get(self));
        obj.size.set(self, host, Smi::new(len as i64));
        for i in 0..len {
            // the host is fresh, so no old→young barrier is needed
            obj.element_slot(i).as_raw().store_raw(fill.to_bits());
        }
        // Safety: fresh strong pointer, anchored at this borrow.
        let object = unsafe { Tagged::from_raw_ptr(ptr) };
        self.init_object_metadata(object, self.tlab.kind());
        object
    }

    /// [`Heap::allocate_hole_array`] for a weak array: every entry is a
    /// weak reference to the hole (the "empty" sentinel). The fill word is
    /// resolved after the reservation so a TLAB-refill collection cannot
    /// leave stale holes behind.
    pub fn allocate_hole_weak_array(&mut self, len: usize) -> Tagged<'_, WeakFixedArray> {
        #[cfg(feature = "stress-minor-gc")]
        if self.stress_armed.load(std::sync::atomic::Ordering::Acquire) {
            self.collect_minor();
        }
        let raw = self
            .allocate_raw(WeakFixedArray::<Value>::layout_for(len))
            .expect("heap allocation failed (out of memory)");
        let fill = self
            .known()
            .the_hole
            .get(self)
            .as_maybe_weak()
            .raw()
            .to_bits();
        let mut ptr = raw.cast::<WeakFixedArray>();
        // Safety: raw memory just reserved; no GC can run inside init
        // (the &mut borrow is still outstanding).
        let obj = unsafe { ptr.as_mut() };
        let host = obj.tagged(self);
        obj.header.map.init(self.known().array_map.get(self));
        obj.size.set(self, host, Smi::new(len as i64));
        for i in 0..len {
            obj.element_slot(i).store_word(fill, Ordering::Relaxed);
        }
        // Safety: fresh strong pointer, anchored at this borrow.
        let object = unsafe { Tagged::from_raw_ptr(ptr) };
        self.init_object_metadata(object, self.tlab.kind());
        object
    }

    // TODO: potentially remove this in favor of a better allocate function
    #[inline]
    pub fn allocate_object<'a>(
        &mut self,
        handles: &'a HandleScope<'_>,
        config: ObjectSlotsInit<'a, '_>,
    ) -> Tagged<'_, Object> {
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
    ) -> Tagged<'_, Object> {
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

    /// Like [`Heap::new_object`] with an empty slot list, but reserving
    /// `capacity` hole-filled slots so constructor property stores append
    /// in place instead of reallocating the backing array per property.
    #[inline]
    pub fn new_object_prealloc<'a>(
        &mut self,
        handles: &'a HandleScope<'_>,
        map: Handle<'a, Map>,
        capacity: usize,
    ) -> Tagged<'_, Object> {
        let capacity = capacity.max(map.as_tagged(self).value_slot_count());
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

    /// Bump-only construct receiver: reserves the slot store and object,
    /// then attaches the cached initial map. A cache miss wastes the
    /// reservation; it never parks or collects.
    #[inline(always)]
    pub fn try_new_construct_receiver<'a>(
        &'a mut self,
        state: &ThreadState,
        callee: Handle<'_, Value>,
    ) -> Option<Tagged<'a, Object>> {
        if self.tlab.kind() != TlabKind::Young {
            return None;
        }
        #[cfg(feature = "stress-minor-gc")]
        if self.stress_armed.load(std::sync::atomic::Ordering::Acquire) {
            return None;
        }
        let expected = {
            let word = callee.as_tagged(self);
            let callee = word.get_as::<Object>(self)?;
            callee
                .callable_info(self)
                .map_or(0, |info| info.expected_slots())
        };
        let capacity = expected;
        let total = if capacity == 0 {
            AllocToken::total_for(&[Object::layout_for()])
        } else {
            AllocToken::total_for(&[
                FixedArray::<Value>::layout_for(capacity),
                Object::layout_for(),
            ])
        };
        let token = self.try_allocate_token(total)?;
        let slots = if capacity == 0 {
            token.heap().known().empty_fixed_array.get(token.heap())
        } else {
            token.allocate_raw::<FixedArray>(HoleArrayInit { len: capacity })
        };
        let map = {
            let word = callee.as_tagged(token.heap());
            let Some(callee) = word.get_as::<Object>(token.heap()) else {
                token.discard_remaining();
                return None;
            };
            let Some(map) = state.construct_initial_map(token.heap(), callee) else {
                token.discard_remaining();
                return None;
            };
            map
        };
        if map.value_slot_count() > capacity {
            token.discard_remaining();
            return None;
        }
        Some(token.allocate_raw::<Object>(ObjectRawInit {
            map,
            slots,
            elements: token.heap().known().empty_fixed_array.get(token.heap()),
            length: 0,
        }))
    }

    /// Bump-only float boxing: reserves and initializes a fresh `Float`
    /// from the current TLAB. Never parks, collects or refills — `None`
    /// when the window is exhausted, leaving the caller free to take a
    /// slow path that snapshots any raw code pointer first (no GC can run
    /// on the `Some` path, so an `ip`/`code_ptr` pair captured before the
    /// call stays valid).
    #[inline]
    pub fn try_new_float<'a>(&'a mut self, f: f64) -> Option<Tagged<'a, Value>> {
        self.try_allocate_raw::<Float>(f).map(|value| value.erase())
    }

    /// Bump-only `[]` literal: reserves and initializes a fresh array
    /// object (`js_array_map`, empty slots and elements, `length` 0 —
    /// all well-known words) from the current TLAB. Never parks,
    /// collects or refills — `None` when the window is exhausted,
    /// leaving the caller free to take the general allocation path
    /// (which may collect) after snapshotting its code-relative pc.
    #[inline(always)]
    pub fn try_new_array_literal<'a>(&'a mut self) -> Option<Tagged<'a, Object>> {
        if self.tlab.kind() != TlabKind::Young {
            return None;
        }
        #[cfg(feature = "stress-minor-gc")]
        if self.stress_armed.load(std::sync::atomic::Ordering::Acquire) {
            return None;
        }
        let size = Object::layout_for().size().next_multiple_of(Tlab::ALIGN);
        let raw = self.tlab.try_alloc(size)?.as_non_null();
        let map = self.known().js_array_map.get(self);
        let empty = self.known().empty_fixed_array.get(self);
        let mut ptr = raw.cast::<Object>();
        unsafe { ptr.as_mut() }.init_raw_young(map, empty, empty, 0);
        Some(unsafe { Tagged::from_raw_ptr(ptr) })
    }

    /// [`Heap::try_new_array_literal`] with an explicit instance map.
    #[inline(always)]
    pub fn try_new_array_literal_with_map<'a>(
        &'a mut self,
        map: Tagged<'_, Map>,
    ) -> Option<Tagged<'a, Object>> {
        if self.tlab.kind() != TlabKind::Young {
            return None;
        }
        // With GC stress every allocation must collect first: decline the
        // fast path so the caller falls back to the general path.
        #[cfg(feature = "stress-minor-gc")]
        if self.stress_armed.load(std::sync::atomic::Ordering::Acquire) {
            return None;
        }
        let size = Object::layout_for().size().next_multiple_of(Tlab::ALIGN);
        let raw = self.tlab.try_alloc(size)?.as_non_null();
        let empty = self.known().empty_fixed_array.get(self);
        let mut ptr = raw.cast::<Object>();
        // Safety: raw memory just reserved; no GC can run here.
        unsafe { ptr.as_mut() }.init_raw_young(map, empty, empty, 0);
        // Safety: fresh strong pointer, anchored at this borrow.
        Some(unsafe { Tagged::from_raw_ptr(ptr) })
    }

    /// [`Heap::try_new_array_literal`] using the executing realm's array map.
    #[inline(always)]
    pub fn try_new_array_literal_with_realm<'a>(
        &'a mut self,
        realm: Option<&Realm>,
    ) -> Option<Tagged<'a, Object>> {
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
        unsafe { ptr.as_mut() }.init_raw_young(map, empty, empty, 0);
        Some(unsafe { Tagged::from_raw_ptr(ptr) })
    }

    /// Bump-only `{}` literal: `object_initial_map`, empty slots and
    /// elements, `length` 0. Never parks, collects or refills — `None`
    /// when the window is exhausted, leaving the caller free to take the
    /// general allocation path after snapshotting its pc.
    #[inline(always)]
    pub fn try_new_empty_object<'a>(&'a mut self) -> Option<Tagged<'a, Object>> {
        if self.tlab.kind() != TlabKind::Young {
            return None;
        }
        #[cfg(feature = "stress-minor-gc")]
        if self.stress_armed.load(std::sync::atomic::Ordering::Acquire) {
            return None;
        }
        let size = Object::layout_for().size().next_multiple_of(Tlab::ALIGN);
        let raw = self.tlab.try_alloc(size)?.as_non_null();
        let map = self.known().object_initial_map.get(self);
        let empty = self.known().empty_fixed_array.get(self);
        let mut ptr = raw.cast::<Object>();
        unsafe { ptr.as_mut() }.init_raw_young(map, empty, empty, 0);
        Some(unsafe { Tagged::from_raw_ptr(ptr) })
    }

    /// [`Heap::try_new_empty_object`] with an explicit instance map.
    #[inline(always)]
    pub fn try_new_empty_object_with_map<'a>(
        &'a mut self,
        map: Tagged<'_, Map>,
    ) -> Option<Tagged<'a, Object>> {
        if self.tlab.kind() != TlabKind::Young {
            return None;
        }
        #[cfg(feature = "stress-minor-gc")]
        if self.stress_armed.load(std::sync::atomic::Ordering::Acquire) {
            return None;
        }
        let size = Object::layout_for().size().next_multiple_of(Tlab::ALIGN);
        let raw = self.tlab.try_alloc(size)?.as_non_null();
        let empty = self.known().empty_fixed_array.get(self);
        let mut ptr = raw.cast::<Object>();
        // Safety: raw memory just reserved; no GC can run here.
        unsafe { ptr.as_mut() }.init_raw_young(map, empty, empty, 0);
        // Safety: fresh strong pointer, anchored at this borrow.
        Some(unsafe { Tagged::from_raw_ptr(ptr) })
    }

    /// Bump-only object-literal clone: uses the shape cached in `vector`'s
    /// literal site and reserves the final slot store. `None` until the
    /// site has run once.
    #[inline(always)]
    pub fn try_new_object_from_literal<'a>(
        &'a mut self,
        vector: Handle<'_, FeedbackVector>,
        slot: usize,
    ) -> Option<Tagged<'a, Object>> {
        if self.tlab.kind() != TlabKind::Young {
            return None;
        }
        #[cfg(feature = "stress-minor-gc")]
        if self.stress_armed.load(std::sync::atomic::Ordering::Acquire) {
            return None;
        }
        let capacity = {
            let map = vector.as_tagged(self).read_map(self, slot)?;
            map.value_slot_count()
        };
        let total = if capacity == 0 {
            AllocToken::total_for(&[Object::layout_for()])
        } else {
            AllocToken::total_for(&[
                FixedArray::<Value>::layout_for(capacity),
                Object::layout_for(),
            ])
        };
        let token = self.try_allocate_token(total)?;
        let slots = if capacity == 0 {
            token.heap().known().empty_fixed_array.get(token.heap())
        } else {
            token.allocate_raw::<FixedArray>(HoleArrayInit { len: capacity })
        };
        let Some(map) = vector.as_tagged(token.heap()).read_map(token.heap(), slot) else {
            token.discard_remaining();
            return None;
        };
        Some(token.allocate_raw::<Object>(ObjectRawInit {
            map,
            slots,
            elements: token.heap().known().empty_fixed_array.get(token.heap()),
            length: 0,
        }))
    }

    /// [`Heap::try_new_empty_object`] using the executing realm's map.
    #[inline(always)]
    pub fn try_new_empty_object_with_realm<'a>(
        &'a mut self,
        realm: Option<&Realm>,
    ) -> Option<Tagged<'a, Object>> {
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
        unsafe { ptr.as_mut() }.init_raw_young(map, empty, empty, 0);
        Some(unsafe { Tagged::from_raw_ptr(ptr) })
    }

    /// Bump-only sized array literal: a hole-filled elements store of
    /// `capacity` plus the array object, both from the current TLAB.
    /// Never parks, collects or refills.
    #[inline(always)]
    pub fn try_new_array_with_capacity<'a>(
        &'a mut self,
        capacity: usize,
    ) -> Option<Tagged<'a, Object>> {
        if self.tlab.kind() != TlabKind::Young {
            return None;
        }
        #[cfg(feature = "stress-minor-gc")]
        if self.stress_armed.load(std::sync::atomic::Ordering::Acquire) {
            return None;
        }
        let elems_size = FixedArray::<Value>::layout_for(capacity)
            .size()
            .next_multiple_of(Tlab::ALIGN);
        let obj_size = Object::layout_for().size().next_multiple_of(Tlab::ALIGN);
        let elems_raw = self.tlab.try_alloc(elems_size)?.as_non_null();
        let Some(obj_raw) = self.tlab.try_alloc(obj_size).map(|p| p.as_non_null()) else {
            return None;
        };
        let elements = self.init_hole_array_raw(elems_raw, capacity);
        let mut ptr = obj_raw.cast::<Object>();
        unsafe { ptr.as_mut() }.init_raw_young(
            self.known().js_array_map.get(self),
            self.known().empty_fixed_array.get(self),
            elements,
            0,
        );
        Some(unsafe { Tagged::from_raw_ptr(ptr) })
    }

    /// [`Heap::try_new_array_with_capacity`] with an explicit instance map.
    #[inline(always)]
    pub fn try_new_array_with_capacity_and_map<'a>(
        &'a mut self,
        capacity: usize,
        map: Tagged<'_, Map>,
    ) -> Option<Tagged<'a, Object>> {
        if self.tlab.kind() != TlabKind::Young {
            return None;
        }
        #[cfg(feature = "stress-minor-gc")]
        if self.stress_armed.load(std::sync::atomic::Ordering::Acquire) {
            return None;
        }
        let elems_size = FixedArray::<Value>::layout_for(capacity)
            .size()
            .next_multiple_of(Tlab::ALIGN);
        let obj_size = Object::layout_for().size().next_multiple_of(Tlab::ALIGN);
        let elems_raw = self.tlab.try_alloc(elems_size)?.as_non_null();
        let Some(obj_raw) = self.tlab.try_alloc(obj_size).map(|p| p.as_non_null()) else {
            // The elements reservation is orphaned until the next minor
            // GC; the caller takes the general path.
            return None;
        };
        let elements = self.init_hole_array_raw(elems_raw, capacity);
        let mut ptr = obj_raw.cast::<Object>();
        // Safety: raw memory just reserved; no GC can run here.
        unsafe { ptr.as_mut() }.init_raw_young(
            map,
            self.known().empty_fixed_array.get(self),
            elements,
            0,
        );
        Some(unsafe { Tagged::from_raw_ptr(ptr) })
    }

    /// A number value: a Smi when the double is an in-range integer, a
    /// freshly boxed Float otherwise. `-0.0` always boxes (it must not
    /// collapse into `+0`). Takes the collector slow path (park/collect/
    /// refill) when the TLAB is exhausted.
    #[inline]
    pub fn new_number<'a>(&'a mut self, f: f64) -> Tagged<'a, Value> {
        if let Some(s) = Smi::from_f64(f) {
            return s.into_tagged();
        }
        self.allocate::<Float>(f).erase()
    }

    /// CreateArrayFromList (ES 7.3.17): a fresh dense array holding
    /// `values` (a GC-visited slice: stage raw values first).
    pub fn new_array(
        &mut self,
        scope: &HandleScope<'_>,
        values: HandleSlice<'_>,
    ) -> Tagged<'_, Object> {
        let map = scope.handle(self.known().js_array_map.get(self));
        self.new_array_with_map(scope, values, map)
    }

    /// [`Heap::new_array`] with an explicit instance map.
    pub fn new_array_with_map(
        &mut self,
        scope: &HandleScope<'_>,
        values: HandleSlice<'_>,
        map: Handle<'_, Map>,
    ) -> Tagged<'_, Object> {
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

    /// A fresh packed array whose elements backing store is pre-sized to
    /// `capacity` (hole filler) with `length` 0: literal element stores
    /// append within headroom instead of reallocating.
    pub fn new_array_with_capacity(
        &mut self,
        scope: &HandleScope<'_>,
        capacity: usize,
    ) -> Tagged<'_, Object> {
        let map = scope.handle(self.known().js_array_map.get(self));
        self.new_array_with_capacity_and_map(scope, capacity, map)
    }

    /// [`Heap::new_array_with_capacity`] with an explicit instance map.
    pub fn new_array_with_capacity_and_map(
        &mut self,
        scope: &HandleScope<'_>,
        capacity: usize,
        map: Handle<'_, Map>,
    ) -> Tagged<'_, Object> {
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

    /// [`Heap::try_new_array_with_capacity`] using the executing realm's map.
    #[inline(always)]
    pub fn try_new_array_with_capacity_with_realm<'a>(
        &'a mut self,
        capacity: usize,
        realm: Option<&Realm>,
    ) -> Option<Tagged<'a, Object>> {
        self.try_new_array_with_capacity_and_length_with_realm(capacity, 0, realm)
    }

    /// [`Heap::try_new_array_with_capacity_with_realm`] with an explicit
    /// initial `length`: `new Array(n)` fills `capacity` holes but exposes
    /// `length` elements, so the map no longer promises packed storage.
    #[inline(always)]
    pub fn try_new_array_with_capacity_and_length_with_realm<'a>(
        &'a mut self,
        capacity: usize,
        length: usize,
        realm: Option<&Realm>,
    ) -> Option<Tagged<'a, Object>> {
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
                FixedArray::<Value>::layout_for(capacity),
                Object::layout_for(),
            ])
        };
        let token = self.try_allocate_token(total)?;
        let elements = if capacity == 0 {
            token.heap().known().empty_fixed_array.get(token.heap())
        } else {
            token.allocate_raw::<FixedArray>(HoleArrayInit { len: capacity })
        };
        let (packed_map, holey_map) = match realm {
            Some(realm) => (
                realm.array_map.get(token.heap()),
                realm.holey_array_map.get(token.heap()),
            ),
            None => (
                token.heap().known().js_array_map.get(token.heap()),
                token.heap().known().holey_array_map.get(token.heap()),
            ),
        };
        let map = if length == 0 { packed_map } else { holey_map };
        Some(token.allocate_raw::<Object>(ObjectRawInit {
            map,
            slots: token.heap().known().empty_fixed_array.get(token.heap()),
            elements,
            length,
        }))
    }

    /// [`Heap::new_array`] using the executing realm's array map.
    pub fn new_array_with_realm(
        &mut self,
        scope: &HandleScope<'_>,
        values: HandleSlice<'_>,
        realm: Option<&Realm>,
    ) -> Tagged<'_, Object> {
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

    /// [`Heap::new_array_with_capacity`] using the executing realm's map.
    pub fn new_array_with_capacity_with_realm(
        &mut self,
        scope: &HandleScope<'_>,
        capacity: usize,
        realm: Option<&Realm>,
    ) -> Tagged<'_, Object> {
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

    /// Young-window reservation for several objects; `None` when the
    /// window is not young, GC stress is armed, or the bytes do not fit.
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
        // Safety: `raw` is the freshly reserved region of exactly `size`.
        Some(unsafe { AllocToken::new(self, raw, total, TlabKind::Young) })
    }

    /// Single-object young bump with a raw config; no GC and no handles.
    pub fn try_allocate_raw<'a, T: HeapObjectRaw>(
        &'a mut self,
        config: T::RawInit<'_>,
    ) -> Option<Tagged<'a, T>> {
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
        // Safety: raw memory just reserved; no GC can run here.
        unsafe { ptr.as_mut() }.init_raw_fields(self, &config);
        // Safety: fresh strong pointer, anchored at this borrow.
        let object = unsafe { Tagged::from_raw_ptr(ptr) };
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
        // Safety: `raw` is the freshly reserved region of exactly `layout`.
        unsafe { AllocToken::new(self, raw, total, kind) }
    }

    pub fn allocate_token_enter_heap<R>(
        &mut self,
        total: Layout,
        f: impl for<'a> FnOnce(&AllocToken<'_>, &'a Heap) -> R,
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
    transition_lock: Arc<Mutex<()>>,
    #[cfg(feature = "stress-minor-gc")]
    stress_armed: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl GlobalHeap {
    pub fn new(shared: Arc<dyn SharedHeap>) -> Self {
        Self {
            shared,
            stub_cache: Arc::new(Mutex::new(StubCache::new())),
            transition_lock: Arc::new(Mutex::new(())),
            #[cfg(feature = "stress-minor-gc")]
            stress_armed: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    /// Build the shared heap from any backend configuration.
    pub fn from_backend<B: HeapBackend>(config: B::Config) -> Result<Self, AllocError> {
        Ok(Self::new(B::new(config)?.into_shared()))
    }

    /// Arm the `stress-minor-gc` knob: bootstrap runs un-stressed; from
    /// here on every allocation triggers a minor collection first. No-op
    /// unless compiled with the `stress-minor-gc` feature.
    pub fn arm_gc_stress(&self) {
        #[cfg(feature = "stress-minor-gc")]
        self.stress_armed
            .store(true, std::sync::atomic::Ordering::Release);
        #[cfg(not(feature = "stress-minor-gc"))]
        {}
    }

    pub fn new_local(&self, known: &WellKnown, prototype_registry: &PrototypeRegistry) -> Heap {
        Heap {
            local: Some(self.shared.new_local()),
            tlab: Tlab::empty(),
            known: known as *const WellKnown,
            prototype_registry: prototype_registry as *const PrototypeRegistry,
            stub_cache: Arc::clone(&self.stub_cache),
            transition_lock: Arc::clone(&self.transition_lock),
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

    pub fn should_collect(&self) -> bool {
        self.shared.should_collect()
    }

    pub fn gc_in_progress(&self) -> bool {
        self.shared.gc_in_progress()
    }

    /// Run one full collection cycle synchronously. Must not be called from
    /// a thread that owns a local heap.
    pub fn collect(&self) {
        self.shared.force_collect()
    }

    pub fn contains(&self, addr: Word) -> bool {
        self.shared.contains(addr)
    }

    pub fn is_young(&self, value: Value) -> bool {
        self.shared.is_young(value.to_bits())
    }

    pub fn clear_stub_cache(&self) {
        self.stub_cache.lock().unwrap().clear();
    }

    pub fn stats(&self) -> HeapStats {
        self.shared.stats()
    }
}

impl core::fmt::Debug for GlobalHeap {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("GlobalHeap").finish_non_exhaustive()
    }
}
