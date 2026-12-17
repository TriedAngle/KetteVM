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
    location: NonNull<RawValue>,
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
        location: NonNull<RawValue>,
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
        self.check();
        // Safety: handle slots hold rooted strong words valid for `'h`.
        unsafe { T::decode(*self.location.as_ptr(), heap) }
    }

    #[inline(always)]
    pub fn raw(self) -> RawValue {
        self.check();
        unsafe { *self.location.as_ptr() }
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
    slots: Box<[GcSlot]>,
    used: usize,
}

struct HandleDataImpl {
    // Boxed so block addresses stay stable across Vec growth.
    blocks: Vec<HandleBlock>,
    next: *mut RawValue,
    limit: *mut RawValue,
    fill: Register,
    depth: usize,
}

#[cold]
#[inline(never)]
fn outer_scope_allocation_panic() -> ! {
    panic!("cannot allocate in an outer HandleScope while an inner HandleScope is active");
}

impl HandleDataImpl {
    #[inline]
    fn allocate_slot(&mut self, scope_depth: usize) -> *mut RawValue {
        if self.depth != scope_depth {
            outer_scope_allocation_panic();
        }
        if self.next == self.limit {
            self.extend();
        }
        let slot = self.next;
        self.next = slot.wrapping_add(1);
        slot
    }

    fn extend(&mut self) {
        let size = if self.blocks.is_empty() {
            FIRST_HANDLE_BLOCK_SIZE
        } else {
            HANDLE_BLOCK_SIZE
        };
        self.extend_sized(size);
    }

    fn extend_sized(&mut self, size: usize) {
        let live = self.live_in_active();
        if let Some(block) = self.blocks.last_mut() {
            block.used = live;
        }
        let fill = self.fill.raw();
        let block = (0..size)
            .map(|_| unsafe { GcSlot::from_raw(fill) })
            .collect::<Box<[GcSlot]>>();
        self.next = block.as_ptr() as *mut RawValue;
        self.limit = self.next.wrapping_add(block.len());
        self.blocks.push(HandleBlock {
            slots: block,
            used: 0,
        });
    }

    fn live_in_active(&self) -> usize {
        let Some(block) = self.blocks.last() else {
            return 0;
        };
        let start = block.slots.as_ptr() as *mut RawValue;
        debug_assert!(start <= self.next && self.next <= self.limit);
        (self.next as usize - start as usize) / core::mem::size_of::<RawValue>()
    }

    #[inline]
    fn allocate_block(&mut self, scope_depth: usize, n: usize) -> *mut RawValue {
        if self.depth != scope_depth {
            outer_scope_allocation_panic();
        }
        let avail = (self.limit.addr() - self.next.addr()) / core::mem::size_of::<RawValue>();
        if n > HANDLE_BLOCK_SIZE {
            self.extend_sized(n);
        } else if n > avail {
            self.extend();
        }
        let start = self.next;
        self.next = start.wrapping_add(n);
        start
    }

    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        visitor.visit_root(self.fill.as_cell());
        let Some((active, full)) = self.blocks.split_last() else {
            return;
        };
        for block in full {
            for slot in &block.slots[..block.used] {
                visitor.visit(slot.as_raw());
            }
        }
        for slot in &active.slots[..self.live_in_active()] {
            visitor.visit(slot.as_raw());
        }
    }
}

impl HandleData {
    pub fn new(fill: Value<'_>) -> Self {
        let mut inner = HandleDataImpl {
            blocks: Vec::new(),
            next: std::ptr::null_mut(),
            limit: std::ptr::null_mut(),
            fill: unsafe { Register::from_value(fill) },
            depth: 0,
        };
        inner.extend();
        Self {
            inner: UnsafeCell::new(inner),
        }
    }

    #[allow(clippy::mut_from_ref)]
    fn inner(&self) -> &mut HandleDataImpl {
        unsafe { &mut *self.inner.get() }
    }
}

impl EdgeVisitable for HandleData {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        // Safety: called during STW GC.
        unsafe { &*self.inner.get() }.visit_edges(visitor);
    }
}

pub struct HandleScope<'d> {
    data: NonNull<HandleData>,
    prev_next: *mut RawValue,
    prev_limit: *mut RawValue,
    prev_block_count: usize,
    depth: usize,
    _phantom: PhantomData<fn(&'d ()) -> &'d ()>,
}

impl<'d> HandleScope<'d> {
    /// # Safety
    /// `data` must outlive `'d` and scopes must drop in LIFO order.
    #[inline(always)]
    pub unsafe fn from_raw(data: NonNull<HandleData>) -> Self {
        let inner = unsafe { &*data.as_ptr() }.inner();
        let depth = inner.depth + 1;
        inner.depth = depth;
        Self {
            data,
            prev_next: inner.next,
            prev_limit: inner.limit,
            prev_block_count: inner.blocks.len(),
            depth,
            _phantom: PhantomData,
        }
    }

    /// Root a strong value in this scope.
    #[inline(always)]
    pub fn handle<V: IntoRoot>(&self, value: V) -> Handle<'_, V::Marker> {
        unsafe { self.allocate_raw::<V::Marker>(value.into_raw_root()) }
    }

    /// Root the current value of `slot`.
    #[inline(always)]
    pub fn handle_slot<T: Rootable>(&self, slot: &GcSlot<T>) -> Handle<'_, T> {
        let raw = RawValue::from_bits(slot.as_raw().load_atomic(Ordering::Relaxed));
        unsafe { self.allocate_raw::<T>(raw) }
    }

    /// # Safety
    /// `raw` must be a live strong `T`.
    #[inline(always)]
    unsafe fn allocate_raw<T: Rootable>(&self, raw: RawValue) -> Handle<'_, T> {
        debug_assert!(!raw.is_weak_ptr(), "weak value cannot be rooted");
        let data = unsafe { &*self.data.as_ptr() };
        let slot = data.inner().allocate_slot(self.depth);
        unsafe { *slot = raw };
        let location = unsafe { NonNull::new_unchecked(slot) };
        unsafe { Handle::from_location_stamped(location, None) }
    }

    /// Root `values` in contiguous slots.
    #[inline(always)]
    pub fn stage(&self, values: &[Value<'_>]) -> HandleSlice<'_> {
        unsafe { self.stage_words(values.len(), |i| values[i].raw()) }
    }

    /// Copy `args` into contiguous scope slots so they survive stack growth.
    #[inline(always)]
    pub fn stage_args(&self, args: Args) -> Args {
        if args.is_empty() {
            return Args::EMPTY;
        }
        args.check();
        let data = unsafe { &*self.data.as_ptr() };
        let start = data.inner().allocate_block(self.depth, args.len());
        unsafe { args.copy_to(start) };
        let ptr = unsafe { NonNull::new_unchecked(start) };
        unsafe { Args::from_raw(ptr, args.len()) }
    }

    /// Root `handles` in contiguous slots.
    #[inline(always)]
    pub fn stage_handles<T: Rootable>(&self, handles: &[Handle<'_, T>]) -> HandleSlice<'_> {
        unsafe { self.stage_words(handles.len(), |i| handles[i].raw()) }
    }

    #[inline(always)]
    unsafe fn stage_words(&self, len: usize, word: impl Fn(usize) -> RawValue) -> HandleSlice<'_> {
        let data = unsafe { &*self.data.as_ptr() };
        let start = data.inner().allocate_block(self.depth, len);
        for i in 0..len {
            let w = word(i);
            debug_assert!(!w.is_weak_ptr(), "weak value staged for a call");
            unsafe { *start.add(i) = w };
        }
        HandleSlice {
            raw: unsafe { core::slice::from_raw_parts(start, len) },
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
        let data = unsafe { &*self.data.as_ptr() };
        let inner = data.inner();
        let start = inner.allocate_block(self.depth, len);
        let fill = inner.fill.raw();
        for i in 0..len {
            unsafe { *start.add(i) = fill };
        }
        for i in 0..len {
            let w = word(i, heap).raw();
            debug_assert!(!w.is_weak_ptr(), "weak value staged for a call");
            unsafe { *start.add(i) = w };
        }
        HandleSlice {
            raw: unsafe { core::slice::from_raw_parts(start, len) },
            #[cfg(debug_assertions)]
            stamp: None,
        }
    }

    #[inline(always)]
    pub fn cast<T: GcObject>(&self, heap: &Heap, value: Value<'_>) -> Option<Handle<'_, T>> {
        Some(self.handle(value.get_as::<T>(heap)?))
    }
}

#[cold]
#[inline(never)]
fn truncate_blocks(blocks: &mut Vec<HandleBlock>, prev_block_count: usize) {
    blocks.truncate(prev_block_count);
}

impl Drop for HandleScope<'_> {
    #[inline]
    fn drop(&mut self) {
        let inner = unsafe { &*self.data.as_ptr() }.inner();
        debug_assert_eq!(
            inner.depth, self.depth,
            "HandleScope dropped out of LIFO order"
        );
        inner.depth -= 1;
        inner.next = self.prev_next;
        inner.limit = self.prev_limit;
        if inner.blocks.len() != self.prev_block_count {
            truncate_blocks(&mut inner.blocks, self.prev_block_count);
        }
    }
}

/// Borrowed view of rooted slots.
#[derive(Copy, Clone)]
pub struct HandleSlice<'a> {
    raw: &'a [RawValue],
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
        // Safety: `Value` is transparent over `RawValue`; `&'h Heap` prevents GC for `'h`.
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
    pub unsafe fn from_stack(raw: &'a [RawValue], stack: &Stack) -> Self {
        let _ = stack;
        Self {
            raw,
            #[cfg(debug_assertions)]
            stamp: Some(stack.stamp()),
        }
    }

    pub fn get(&self, index: usize) -> Option<Handle<'a, Dynamic>> {
        self.check();
        let word = self.raw.get(index)?;
        Some(unsafe { Handle::from_location_stamped(NonNull::from(word), self.handle_stamp()) })
    }

    pub fn iter(&self) -> impl Iterator<Item = Handle<'a, Dynamic>> + 'a {
        self.check();
        let raw: &'a [RawValue] = self.raw;
        let stamp = self.handle_stamp();
        raw.iter()
            .map(move |word| unsafe { Handle::from_location_stamped(NonNull::from(word), stamp) })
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
pub struct AtomicHandle<T: Rootable + Sync> {
    cell: Arc<RootCell>,
    _phantom: PhantomData<T>,
}

impl<T: Rootable + Sync> Clone for AtomicHandle<T> {
    fn clone(&self) -> Self {
        Self {
            cell: Arc::clone(&self.cell),
            _phantom: PhantomData,
        }
    }
}

impl<T: Rootable + Sync> AtomicHandle<T> {
    /// Roots `value` until all clones drop.
    pub fn new<V: IntoRoot<Marker = T>>(vm: &VM, value: V) -> Self {
        let raw = value.into_raw_root();
        debug_assert!(!raw.is_weak_ptr(), "weak value stored in an atomic handle");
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
        debug_assert!(!raw.is_weak_ptr(), "weak value stored in an atomic handle");
        self.cell.0.store_atomic(raw.to_bits(), Ordering::Release);
    }
}
