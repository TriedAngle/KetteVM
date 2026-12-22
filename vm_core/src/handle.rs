use crate::{
    Atom, DenseString, Dynamic, EdgeVisitable, FIRST_HANDLE_BLOCK_SIZE, GcObject, GcSlot,
    HANDLE_BLOCK_SIZE, Heap, HeapRef, IntoRoot, MaybeWeakVal, RawCell, RawValue, Register,
    Rootable, SlotName, Symbol, VM, Value, Visitor, WEAK_PTR, Word, stack::Args, stack::Stack,
    stack::StackStamp,
};
use core::{cell::UnsafeCell, marker::PhantomData, ptr::NonNull, sync::atomic::Ordering};
use std::sync::{Arc, Mutex};

/// Rooted reference to a `T` that survives GC relocation.
pub struct Handle<'scope, T: Rootable = Dynamic> {
    location: NonNull<Register>,
    #[cfg(debug_assertions)]
    stamp: Option<StackStamp>,
    _phantom: PhantomData<(&'scope (), T)>,
}

impl<'s, T: Rootable> Clone for Handle<'s, T> {
    #[inline(always)]
    fn clone(&self) -> Self {
        *self
    }
}
impl<'s, T: Rootable> Copy for Handle<'s, T> {}

impl<'s, T: Rootable> core::fmt::Debug for Handle<'s, T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Handle")
            .field("value", &self.raw())
            .finish()
    }
}

impl<'s, T: Rootable> Handle<'s, T> {
    /// # Safety
    /// `location` must point to a rooted strong `T` slot (matching `stamp` if `Some`).
    #[inline(always)]
    pub unsafe fn from_location_stamped(
        location: NonNull<Register>,
        stamp: Option<StackStamp>,
    ) -> Self {
        let _ = stamp;
        Handle {
            location,
            #[cfg(debug_assertions)]
            stamp,
            _phantom: PhantomData,
        }
    }

    #[cfg(debug_assertions)]
    #[inline(always)]
    fn check(&self) {
        if let Some(stamp) = self.stamp {
            stamp.check();
        }
    }

    #[cfg(not(debug_assertions))]
    #[inline(always)]
    fn check(&self) {}

    #[inline(always)]
    pub fn get<'h>(self, heap: &'h Heap) -> T::Anchored<'h> {
        // Safety: handle slots hold rooted strong words valid for `'h`.
        unsafe { T::decode(self.raw(), heap) }
    }

    #[inline(always)]
    pub fn raw(self) -> RawValue {
        self.check();
        // Safety: `location` is valid for `'s`.
        unsafe { self.location.as_ref() }.raw()
    }

    #[inline(always)]
    fn copy_to(self, dst: &Register) {
        self.check();
        // Safety: `location` is valid for `'s`.
        dst.copy_from(unsafe { self.location.as_ref() });
    }

    #[inline(always)]
    pub fn erase(self) -> Handle<'s, Dynamic> {
        Handle {
            location: self.location,
            #[cfg(debug_assertions)]
            stamp: self.stamp,
            _phantom: PhantomData,
        }
    }
}

macro_rules! impl_handle_as_name {
    ($($ty:ty),* $(,)?) => {
        $(
            impl<'s> Handle<'s, $ty> {
                #[inline(always)]
                pub fn as_name(self) -> Handle<'s, SlotName> {
                    Handle {
                        location: self.location,
                        #[cfg(debug_assertions)]
                        stamp: self.stamp,
                        _phantom: PhantomData,
                    }
                }
            }
        )*
    };
}

impl_handle_as_name!(DenseString, Symbol, Atom);

pub struct HandleData {
    inner: UnsafeCell<HandleDataImpl>,
}

struct HandleBlock {
    slots: Box<[Register]>,
    used: usize,
}

struct HandleDataImpl {
    // Active block lives inline so handle alloc/drop never bounds-check `full`.
    active: HandleBlock,
    // Boxed slices keep slot addresses stable across Vec growth.
    full: Vec<HandleBlock>,
    fill: Register,
    depth: usize,
}

#[cold]
#[inline(never)]
fn outer_scope_allocation_panic() -> ! {
    panic!("cannot allocate in an outer HandleScope while an inner HandleScope is active");
}

impl HandleDataImpl {
    fn new_block(fill: RawValue, size: usize) -> HandleBlock {
        // Safety: `HandleBlock` is GC-visited by `HandleData::visit_edges`.
        let slots = (0..size)
            .map(|_| unsafe { Register::from_raw(fill) })
            .collect::<Box<[Register]>>();
        HandleBlock { slots, used: 0 }
    }

    #[inline(always)]
    fn allocate_slot(&mut self, scope_depth: usize) -> NonNull<Register> {
        if self.depth != scope_depth {
            outer_scope_allocation_panic();
        }
        let idx = self.active.used;
        if let Some(slot) = self.active.slots.get(idx) {
            self.active.used = idx + 1;
            return NonNull::from(slot);
        }
        self.extend_and_allocate_slot()
    }

    #[cold]
    #[inline(never)]
    fn extend_and_allocate_slot(&mut self) -> NonNull<Register> {
        self.extend_sized(HANDLE_BLOCK_SIZE);
        self.active.used = 1;
        NonNull::from(&self.active.slots[0])
    }

    #[cold]
    #[inline(never)]
    fn extend_sized(&mut self, size: usize) {
        let next = Self::new_block(self.fill.raw(), size);
        let prev = core::mem::replace(&mut self.active, next);
        self.full.push(prev);
    }

    #[inline]
    fn allocate_block(&mut self, scope_depth: usize, n: usize) -> NonNull<[Register]> {
        if self.depth != scope_depth {
            outer_scope_allocation_panic();
        }
        let start = self.active.used;
        if let Some(slice) = self.active.slots.get(start..start + n) {
            self.active.used = start + n;
            return NonNull::from(slice);
        }
        self.extend_sized(n.max(HANDLE_BLOCK_SIZE));
        self.active.used = n;
        NonNull::from(&self.active.slots[..n])
    }

    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        visitor.visit_root(self.fill.as_cell());
        for block in &self.full {
            for slot in &block.slots[..block.used] {
                visitor.visit_root(slot.as_cell());
            }
        }
        for slot in &self.active.slots[..self.active.used] {
            visitor.visit_root(slot.as_cell());
        }
    }
}

impl HandleData {
    /// # Safety
    /// Caller must ensure `visit_edges` runs on every GC while any handle from
    /// this `HandleData` is live.
    pub unsafe fn new(fill: Value<'_>) -> Self {
        let raw = fill.raw();
        let inner = HandleDataImpl {
            active: HandleDataImpl::new_block(raw, FIRST_HANDLE_BLOCK_SIZE),
            full: Vec::new(),
            // Safety: caller guarantees `visit_edges` runs on every GC.
            fill: unsafe { Register::from_value(fill) },
            depth: 0,
        };
        Self {
            inner: UnsafeCell::new(inner),
        }
    }

    #[allow(clippy::mut_from_ref)]
    fn inner(&self) -> &mut HandleDataImpl {
        // Safety: `HandleData` is single-threaded; GC only reads during STW.
        unsafe { &mut *self.inner.get() }
    }

    /// Run `f` inside a LIFO handle scope; all handles allocated in `scope` are
    /// released when `f` returns.
    #[inline(always)]
    pub fn scope<'a, R>(&'a self, f: impl for<'s> FnOnce(&'s HandleScope<'a>) -> R) -> R {
        let inner = self.inner();
        let depth = inner.depth + 1;
        inner.depth = depth;
        let scope = HandleScope {
            data: self,
            prev_used: inner.active.used,
            prev_full_len: inner.full.len(),
            depth,
            _phantom: PhantomData,
        };
        f(&scope)
    }
}

impl EdgeVisitable for HandleData {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        // Safety: called during STW GC.
        unsafe { &*self.inner.get() }.visit_edges(visitor);
    }
}

pub struct HandleScope<'d> {
    data: &'d HandleData,
    prev_used: usize,
    prev_full_len: usize,
    depth: usize,
    _phantom: PhantomData<fn(&'d ()) -> &'d ()>,
}

impl<'d> HandleScope<'d> {
    /// Root a strong value in this scope.
    #[inline(always)]
    pub fn handle<V: IntoRoot>(&self, value: V) -> Handle<'_, V::Marker> {
        self.allocate_strong::<V::Marker>(value.into_raw_root())
    }

    /// Root the current value of `slot`.
    #[inline(always)]
    pub fn handle_slot<T: Rootable>(&self, slot: &GcSlot<T>) -> Handle<'_, T> {
        let raw = RawValue::from_bits(slot.as_raw().load_atomic(Ordering::Relaxed));
        self.allocate_strong::<T>(raw)
    }

    #[inline(always)]
    fn allocate_strong<T: Rootable>(&self, raw: RawValue) -> Handle<'_, T> {
        let location = self.data.inner().allocate_slot(self.depth);
        // Safety: `location` is a freshly allocated rooted slot valid for this scope,
        // and callers only supply live strong `T` words.
        unsafe {
            location.as_ref().store_raw(raw);
            Handle::from_location_stamped(location, None)
        }
    }

    #[inline(always)]
    fn alloc_slice(&self, len: usize) -> &[Register] {
        let ptr = self.data.inner().allocate_block(self.depth, len);
        // Safety: `HandleBlock` slices live until this `HandleScope` drops.
        unsafe { ptr.as_ref() }
    }

    /// Root `values` in contiguous slots.
    #[inline(always)]
    pub fn stage(&self, values: &[Value<'_>]) -> HandleSlice<'_> {
        let slots = self.alloc_slice(values.len());
        for (slot, &value) in slots.iter().zip(values) {
            slot.store(value);
        }
        HandleSlice {
            raw: slots,
            #[cfg(debug_assertions)]
            stamp: None,
        }
    }

    /// Copy `args` into contiguous scope slots so they survive stack growth.
    #[inline(always)]
    pub fn stage_args(&self, args: Args) -> Args {
        if args.is_empty() {
            return Args::EMPTY;
        }
        args.check();
        let slots = self.alloc_slice(args.len());
        args.copy_to(slots);
        // Safety: `slots` is non-empty and rooted for this scope.
        unsafe { Args::from_raw(NonNull::from(&slots[0]), slots.len()) }
    }

    /// Root `handles` in contiguous slots.
    #[inline(always)]
    pub fn stage_handles<T: Rootable>(&self, handles: &[Handle<'_, T>]) -> HandleSlice<'_> {
        let slots = self.alloc_slice(handles.len());
        for (slot, &handle) in slots.iter().zip(handles) {
            handle.copy_to(slot);
        }
        HandleSlice {
            raw: slots,
            #[cfg(debug_assertions)]
            stamp: None,
        }
    }

    /// Root `len` values produced by `word` in contiguous slots.
    #[inline]
    pub fn stage_values<F>(&self, heap: &mut Heap, len: usize, mut word: F) -> HandleSlice<'_>
    where
        F: FnMut(usize, &mut Heap) -> Value<'_>,
    {
        let slots = self.alloc_slice(len);
        {
            let fill = &self.data.inner().fill;
            for slot in slots {
                slot.copy_from(fill);
            }
        }
        for (i, slot) in slots.iter().enumerate() {
            slot.store(word(i, heap));
        }
        HandleSlice {
            raw: slots,
            #[cfg(debug_assertions)]
            stamp: None,
        }
    }

    #[inline(always)]
    pub fn cast<T: GcObject>(&self, heap: &Heap, value: Value<'_>) -> Option<Handle<'_, T>> {
        Some(self.handle(value.cast::<T>(heap)?))
    }
}

#[cold]
#[inline(never)]
fn rewind_blocks(inner: &mut HandleDataImpl, prev_full_len: usize) {
    inner.full.truncate(prev_full_len + 1);
    inner.active = inner.full.pop().expect("saved handle block");
}

impl Drop for HandleScope<'_> {
    #[inline]
    fn drop(&mut self) {
        let inner = self.data.inner();
        debug_assert_eq!(
            inner.depth, self.depth,
            "HandleScope dropped out of LIFO order"
        );
        inner.depth -= 1;
        if inner.full.len() != self.prev_full_len {
            rewind_blocks(inner, self.prev_full_len);
        }
        inner.active.used = self.prev_used;
    }
}

/// Borrowed view of rooted slots.
#[derive(Copy, Clone)]
pub struct HandleSlice<'a> {
    raw: &'a [Register],
    #[cfg(debug_assertions)]
    stamp: Option<StackStamp>,
}

impl<'a> HandleSlice<'a> {
    pub const EMPTY: HandleSlice<'static> = HandleSlice {
        raw: &[],
        #[cfg(debug_assertions)]
        stamp: None,
    };

    #[cfg(debug_assertions)]
    #[inline(always)]
    fn check(&self) {
        if let Some(stamp) = self.stamp {
            stamp.check();
        }
    }

    #[cfg(not(debug_assertions))]
    #[inline(always)]
    fn check(&self) {}

    #[inline(always)]
    fn handle_stamp(&self) -> Option<StackStamp> {
        #[cfg(debug_assertions)]
        {
            self.stamp
        }
        #[cfg(not(debug_assertions))]
        {
            None
        }
    }

    pub fn as_values<'h>(&'h self, _heap: &'h Heap) -> &'h [Value<'h>] {
        self.check();
        // Safety: `Register` and `Value` are transparent over `Word`; `&'h Heap` prevents GC for `'h`.
        unsafe { core::slice::from_raw_parts(self.raw.as_ptr().cast(), self.raw.len()) }
    }

    #[inline]
    pub fn as_args(&self) -> Args {
        self.check();
        if self.raw.is_empty() {
            return Args::EMPTY;
        }
        unsafe { Args::from_raw(NonNull::from(&self.raw[0]), self.raw.len()) }
    }

    pub fn slice_from(&self, n: usize) -> Self {
        self.check();
        Self {
            raw: &self.raw[n.min(self.raw.len())..],
            #[cfg(debug_assertions)]
            stamp: self.stamp,
        }
    }

    /// # Safety
    /// `raw` must point to rooted strong values on `stack`.
    #[inline(always)]
    pub unsafe fn from_stack(raw: &'a [Register], stack: &Stack) -> Self {
        let _ = stack;
        Self {
            raw,
            #[cfg(debug_assertions)]
            stamp: Some(stack.stamp()),
        }
    }

    pub fn get(&self, index: usize) -> Option<Handle<'a, Dynamic>> {
        self.check();
        let slot = self.raw.get(index)?;
        Some(unsafe { Handle::from_location_stamped(NonNull::from(slot), self.handle_stamp()) })
    }

    pub fn iter(&self) -> impl Iterator<Item = Handle<'a, Dynamic>> + 'a {
        self.check();
        let raw: &'a [Register] = self.raw;
        let stamp = self.handle_stamp();
        raw.iter()
            .map(move |slot| unsafe { Handle::from_location_stamped(NonNull::from(slot), stamp) })
    }

    pub fn len(&self) -> usize {
        self.raw.len()
    }

    pub fn is_empty(&self) -> bool {
        self.raw.is_empty()
    }
}

struct RootCell(RawCell);

// Safety: accessed only atomically; typed handles require `T: Sync`.
unsafe impl Send for RootCell {}
unsafe impl Sync for RootCell {}

/// Persistent VM roots.
#[derive(Default)]
pub struct RootRegistry {
    cells: Mutex<Vec<Arc<RootCell>>>,
}

impl RootRegistry {
    fn insert(&self, word: Word) -> Arc<RootCell> {
        let cell = RootCell(unsafe { RawCell::from_word(0) });
        cell.0.store_atomic(word, Ordering::Release);
        let cell = Arc::new(cell);
        self.cells.lock().unwrap().push(Arc::clone(&cell));
        cell
    }

    pub fn visit_roots(&self, visitor: &mut dyn Visitor) {
        let mut cells = self.cells.lock().unwrap();
        cells.retain(|cell| Arc::strong_count(cell) > 1);
        for cell in cells.iter() {
            visitor.visit(&cell.0);
        }
    }
}

/// Persistent weak handle.
pub struct WeakHandle<T: GcObject + Sync> {
    cell: Arc<RootCell>,
    _phantom: PhantomData<T>,
}

impl<T: GcObject + Sync> Clone for WeakHandle<T> {
    fn clone(&self) -> Self {
        Self {
            cell: Arc::clone(&self.cell),
            _phantom: PhantomData,
        }
    }
}

impl<T: GcObject + Sync> WeakHandle<T> {
    pub fn new(vm: &VM, value: HeapRef<'_, T>) -> Self {
        let word = value.raw().to_bits() | WEAK_PTR;
        Self {
            cell: vm.shared.roots.insert(word),
            _phantom: PhantomData,
        }
    }

    pub fn get<'h>(&self, _heap: &'h Heap) -> Option<HeapRef<'h, T>> {
        let word = RawValue::from_bits(self.cell.0.load_atomic(Ordering::Acquire));
        let weak = unsafe { MaybeWeakVal::<T>::from_raw_unchecked(word) };
        weak.as_strong()
    }
}

/// Persistent strong handle.
pub struct GlobalHandle<T: Rootable + Sync> {
    cell: Arc<RootCell>,
    _phantom: PhantomData<T>,
}

impl<T: Rootable + Sync> Clone for GlobalHandle<T> {
    fn clone(&self) -> Self {
        Self {
            cell: Arc::clone(&self.cell),
            _phantom: PhantomData,
        }
    }
}

impl<T: Rootable + Sync> GlobalHandle<T> {
    /// Roots `value` until all clones drop.
    pub fn new<V: IntoRoot<Marker = T>>(vm: &VM, value: V) -> Self {
        let raw = value.into_raw_root();
        debug_assert!(!raw.is_weak_ptr(), "weak value stored in a global handle");
        Self {
            cell: vm.shared.roots.insert(raw.to_bits()),
            _phantom: PhantomData,
        }
    }

    pub fn raw(&self, _heap: &Heap) -> RawValue {
        RawValue::from_bits(self.cell.0.load_atomic(Ordering::Acquire))
    }

    pub fn get<'h>(&self, heap: &'h Heap) -> T::Anchored<'h> {
        // Safety: only strong `T` values are stored.
        unsafe { T::decode(self.raw(heap), heap) }
    }

    /// Updates all clones.
    pub fn set<V: IntoRoot<Marker = T>>(&self, value: V) {
        let raw = value.into_raw_root();
        debug_assert!(!raw.is_weak_ptr(), "weak value stored in a global handle");
        self.cell.0.store_atomic(raw.to_bits(), Ordering::Release);
    }
}
