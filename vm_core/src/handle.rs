use crate::{
    EdgeVisitable, FIRST_HANDLE_BLOCK_SIZE, GcSlot, HANDLE_BLOCK_SIZE, Heap, HeapObject, MaybeWeak,
    RawCell, Register, Tagged, Value, Visitor, stack::Args, stack::Stack, stack::StackStamp,
};
use core::{cell::UnsafeCell, marker::PhantomData, ptr::NonNull, sync::atomic::Ordering};
use std::sync::Mutex;

/// A rooted reference to a `T` that survives relocation by the GC.
/// Weak references cannot be rooted: they live in `MaybeWeakGcSlot`s as
/// `Tagged<MaybeWeak<T>>` words.
pub struct Handle<'scope, T> {
    location: NonNull<Value>,
    #[cfg(debug_assertions)]
    stamp: Option<StackStamp>,
    _phantom: PhantomData<(&'scope (), T)>,
}

impl<'s, T> Clone for Handle<'s, T> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<'s, T> Copy for Handle<'s, T> {}

impl<'s, T> core::fmt::Debug for Handle<'s, T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        // Safety: raw word read for diagnostics only.
        let value = unsafe { *self.location.as_ptr() };
        f.debug_struct("Handle").field("value", &value).finish()
    }
}

impl<'s, T> Handle<'s, T> {
    /// # Safety
    /// `location` must point at a live GC-visited slot that holds a strong value
    pub unsafe fn from_location(location: NonNull<Value>) -> Self {
        Handle {
            location,
            #[cfg(debug_assertions)]
            stamp: None,
            _phantom: PhantomData,
        }
    }

    /// A handle whose slot lives on `stack`; debug builds reject use after
    /// the stack moved.
    #[inline(always)]
    pub unsafe fn from_location_stamped(
        location: NonNull<Value>,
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

    pub fn as_tagged<'a>(self, _heap: &'a Heap) -> Tagged<'a, T> {
        self.check();
        // Safety: handle slots only ever hold strong values, and the
        // anchor borrow proves no GC ran since the load.
        unsafe { Tagged::from_value_unchecked(*self.location.as_ptr()) }
    }

    pub fn raw(self) -> Value {
        self.check();
        unsafe { *self.location.as_ptr() }
    }

    pub fn erase(self) -> Handle<'s, Value> {
        Handle {
            location: self.location,
            #[cfg(debug_assertions)]
            stamp: self.stamp,
            _phantom: PhantomData,
        }
    }
}

pub struct HandleData {
    inner: UnsafeCell<HandleDataImpl>,
}

/// Slots handed out while this block was the active one; root scanning
/// never visits past this watermark.
struct HandleBlock {
    slots: Box<[GcSlot]>,
    used: usize,
}

struct HandleDataImpl {
    // Note: the memory MUST stay stable, this is why its necessary to use additional blocks
    // instead of a single Vec<T>, because we can add/remove blocks without moving any blocks.
    blocks: Vec<HandleBlock>,
    next: *mut Value,
    limit: *mut Value,
    fill: Register,
}

impl HandleDataImpl {
    #[inline]
    fn allocate_slot(&mut self) -> *mut Value {
        if self.next == self.limit {
            self.extend();
        }
        let slot = self.next;
        self.next = unsafe { slot.add(1) };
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
        let block = (0..size)
            .map(|_| {
                // Safety: the fill word is a strong, GC-valid root value.
                unsafe { GcSlot::from_value(self.fill.raw()) }
            })
            .collect::<Box<[GcSlot]>>();
        self.next = block.as_ptr() as *mut Value;
        self.limit = unsafe { self.next.add(block.len()) };
        self.blocks.push(HandleBlock {
            slots: block,
            used: 0,
        });
    }

    fn live_in_active(&self) -> usize {
        let Some(block) = self.blocks.last() else {
            return 0;
        };
        let start = block.slots.as_ptr() as *mut Value;
        debug_assert!(start <= self.next && self.next <= self.limit);
        (self.next as usize - start as usize) / core::mem::size_of::<Value>()
    }

    /// Reserve `n` contiguous slots in the current block, extending first
    /// when the remainder is too small. Oversized requests get a dedicated
    /// block (block memory is boxed and never moves, so any size works).
    #[inline]
    fn allocate_block(&mut self, n: usize) -> *mut Value {
        if n > HANDLE_BLOCK_SIZE {
            self.extend_sized(n);
        } else if self.next.addr() + n * core::mem::size_of::<Value>() > self.limit.addr() {
            self.extend();
        }
        let start = self.next;
        self.next = unsafe { start.add(n) };
        start
    }

    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        visitor.visit(self.fill.as_raw());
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
    pub fn new(fill: Tagged<'_, Value>) -> Self {
        let mut inner = HandleDataImpl {
            blocks: Vec::new(),
            next: std::ptr::null_mut(),
            limit: std::ptr::null_mut(),
            fill: unsafe { Register::from_value(fill) },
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
        self.inner().visit_edges(visitor)
    }
}

pub struct HandleScope<'d> {
    data: NonNull<HandleData>,
    prev_next: *mut Value,
    prev_limit: *mut Value,
    prev_block_count: usize,
    _phantom: PhantomData<fn(&'d ()) -> &'d ()>,
}

impl<'d> HandleScope<'d> {
    #[inline(always)]
    pub unsafe fn from_raw(data: NonNull<HandleData>) -> Self {
        let inner = unsafe { &*data.as_ptr() }.inner();
        Self {
            data,
            prev_next: inner.next,
            prev_limit: inner.limit,
            prev_block_count: inner.blocks.len(),
            _phantom: PhantomData,
        }
    }

    #[inline(always)]
    pub fn handle<'x, T: 'x>(&self, value: impl Into<Tagged<'x, T>>) -> Handle<'_, T> {
        let value = value.into();
        debug_assert!(
            !value.raw().is_weak_ptr(),
            "weak value cannot be rooted in a handle"
        );
        let slot = unsafe { &*self.data.as_ptr() }.inner().allocate_slot();
        unsafe { *slot = value.raw() };
        unsafe { Handle::from_location(NonNull::new_unchecked(slot)) }
    }

    /// Root a copy of `values` in contiguous scope slots. The values may be
    /// anchored anywhere: rooting only writes words.
    #[inline(always)]
    pub fn stage<'x, T>(&self, values: &[Tagged<'x, T>]) -> HandleSlice<'_> {
        // SAFETY: a `Tagged` word is a strong, GC-valid reference.
        unsafe { self.stage_words(values.len(), |i| values[i].raw()) }
    }

    /// Copy an argument window into contiguous scope slots: native frames
    /// then hold handles that survive a moving stack.
    #[inline(always)]
    pub fn stage_args(&self, args: Args) -> Args {
        if args.is_empty() {
            return Args::EMPTY;
        }
        args.check();
        let inner = unsafe { &*self.data.as_ptr() }.inner();
        let start = inner.allocate_block(args.len());
        // SAFETY: the window covers rooted words; the destination is a
        // freshly reserved block of the same length.
        unsafe {
            args.copy_to(start);
            Args::from_raw(NonNull::new_unchecked(start), args.len())
        }
    }

    /// Root copies of `handles` in contiguous scope slots: their own slots
    /// may be scattered or belong to an enclosing scope.
    #[inline(always)]
    pub fn stage_handles<T>(&self, handles: &[Handle<'_, T>]) -> HandleSlice<'_> {
        // SAFETY: handle slots only ever hold strong values.
        unsafe { self.stage_words(handles.len(), |i| handles[i].raw()) }
    }

    /// # Safety
    /// Every word `word` yields must be strong (non-weak) and GC-valid: the
    /// slots become roots the collector traces.
    #[inline(always)]
    unsafe fn stage_words(&self, len: usize, word: impl Fn(usize) -> Value) -> HandleSlice<'_> {
        let inner = unsafe { &*self.data.as_ptr() }.inner();
        let start = inner.allocate_block(len);
        for i in 0..len {
            let word = word(i);
            debug_assert!(!word.is_weak_ptr(), "weak value staged for a call");
            unsafe { *start.add(i) = word };
        }
        unsafe { HandleSlice::from_slice(core::slice::from_raw_parts(start, len)) }
    }

    /// Root `len` values built by `word` in contiguous slots.
    ///
    /// `word` may allocate: the reservation is filled with the scope's fill
    /// root first, so a collection in the middle of `word` only sees live
    /// words.
    #[inline]
    pub fn stage_values<F>(&self, heap: &mut Heap, len: usize, mut word: F) -> HandleSlice<'_>
    where
        F: FnMut(usize, &mut Heap) -> Tagged<'_, Value>,
    {
        let data = unsafe { &*self.data.as_ptr() };
        let start = data.inner().allocate_block(len);
        let fill = data.inner().fill.raw();
        for i in 0..len {
            unsafe { *start.add(i) = fill };
        }
        for i in 0..len {
            let word = word(i, heap).raw();
            debug_assert!(!word.is_weak_ptr(), "weak value staged for a call");
            unsafe { *start.add(i) = word };
        }
        unsafe { HandleSlice::from_slice(core::slice::from_raw_parts(start, len)) }
    }

    #[inline(always)]
    pub fn cast<T: HeapObject>(
        &self,
        heap: &Heap,
        value: Tagged<'_, Value>,
    ) -> Option<Handle<'_, T>> {
        Some(self.handle(value.get_as::<T>(heap)?))
    }
}

impl Drop for HandleScope<'_> {
    fn drop(&mut self) {
        let inner = unsafe { &*self.data.as_ptr() }.inner();
        inner.next = self.prev_next;
        inner.limit = self.prev_limit;
        inner.blocks.truncate(self.prev_block_count);
    }
}

/// A borrowed view of rooted argument memory: a slice of GC-visited
/// slots (handle scope blocks or the register file). The words are
/// updated in place by the GC, so a [`Handle`] can be taken to any
/// element for free — the slot is already a root, no scope allocation is
/// needed. Anchored reads go through [`Handle::as_tagged`].
#[derive(Copy, Clone)]
pub struct HandleSlice<'a> {
    raw: &'a [Value],
    #[cfg(debug_assertions)]
    stamp: Option<StackStamp>,
}

impl<'a> HandleSlice<'a> {
    /// The empty argument list.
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

    pub fn as_tagged(&self) -> &[Tagged<'_, Value>] {
        self.check();
        // Safety: Tagged<Value> is layout-identical to Value.
        unsafe { core::slice::from_raw_parts(self.raw.as_ptr().cast(), self.raw.len()) }
    }

    #[inline]
    pub fn as_args(&self) -> Args {
        self.check();
        if self.raw.is_empty() {
            return Args::EMPTY;
        }
        // Safety: the slice covers rooted handle-scope slots.
        unsafe { Args::from_raw(core::ptr::NonNull::from(&self.raw[0]), self.raw.len()) }
    }

    /// The same rooted slots minus the first `n` elements.
    pub fn slice_from(&self, n: usize) -> Self {
        self.check();
        Self {
            raw: &self.raw[n.min(self.raw.len())..],
            #[cfg(debug_assertions)]
            stamp: self.stamp,
        }
    }

    /// # Safety
    /// The slice must point at memory the GC visits for as long as it is
    /// alive ([`HandleScope::stage`] slots or the register file), and the
    /// words must be strong (non-weak) values.
    pub unsafe fn from_slice(raw: &'a [Value]) -> Self {
        Self {
            raw,
            #[cfg(debug_assertions)]
            stamp: None,
        }
    }

    /// A slice over rooted slots on `stack`; debug builds reject use after
    /// the stack moved.
    #[inline(always)]
    pub unsafe fn from_stack(raw: &'a [Value], stack: &Stack) -> Self {
        let _ = stack;
        Self {
            raw,
            #[cfg(debug_assertions)]
            stamp: Some(stack.stamp()),
        }
    }

    pub fn get(&self, index: usize) -> Option<Handle<'a, Value>> {
        self.check();
        let raw: &'a [Value] = self.raw;
        let word = raw.get(index)?;
        // Safety: `from_slice` guarantees a GC-visited, strong slot.
        Some(unsafe { Handle::from_location_stamped(NonNull::from(word), self.handle_stamp()) })
    }

    /// Free handles over every element (see [`Self::get`]).
    pub fn iter(&self) -> impl Iterator<Item = Handle<'a, Value>> + 'a {
        self.check();
        let raw: &'a [Value] = self.raw;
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

/// A VM-owned weak handle
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WeakHandle {
    slot: u32,
    generation: u32,
}

struct WeakSlot {
    cell: RawCell,
    generation: u32,
}

#[derive(Default)]
struct WeakTable {
    slots: Vec<WeakSlot>,
    free: Vec<u32>,
}

/// The weak roots owned by one VM.
#[derive(Default)]
pub struct WeakHandles {
    table: Mutex<WeakTable>,
}

impl WeakHandles {
    pub fn create<T: HeapObject>(&self, value: Tagged<'_, T>) -> WeakHandle {
        let weak = value.erase().as_weak().raw().to_bits();
        let mut table = self.table.lock().unwrap();
        if let Some(slot) = table.free.pop() {
            let entry = &mut table.slots[slot as usize];
            entry.cell.store_atomic(weak, Ordering::Release);
            WeakHandle {
                slot,
                generation: entry.generation,
            }
        } else {
            let slot = table.slots.len() as u32;
            table.slots.push(WeakSlot {
                generation: 1,
                // Safety: weak slots are only read as tagged words by the GC.
                cell: unsafe { RawCell::from_word(weak) },
            });
            WeakHandle {
                slot,
                generation: 1,
            }
        }
    }

    /// Read the target with acquire ordering.
    pub fn get<'a>(&self, handle: WeakHandle, heap: &'a Heap) -> Option<Tagged<'a, Value>> {
        self.load(handle, heap, Ordering::Acquire)
    }

    fn load<'a>(
        &self,
        handle: WeakHandle,
        _heap: &'a Heap,
        order: Ordering,
    ) -> Option<Tagged<'a, Value>> {
        let table = self.table.lock().unwrap();
        let slot = table.slots.get(handle.slot as usize)?;
        if slot.generation != handle.generation {
            return None;
        }
        // Safety: gc managed.
        let weak = unsafe {
            Tagged::<MaybeWeak<Value>>::from_maybe_weak_unchecked(Value::from_bits(
                slot.cell.load_atomic(order),
            ))
        };
        weak.as_strong()
    }

    pub fn remove(&self, handle: WeakHandle) {
        let mut table = self.table.lock().unwrap();
        let Some(slot) = table.slots.get_mut(handle.slot as usize) else {
            return;
        };
        if slot.generation != handle.generation {
            return;
        }
        slot.cell
            .store_atomic(Value::CLEARED.to_bits(), Ordering::Release);
        slot.generation = slot.generation.wrapping_add(1).max(1);
        table.free.push(handle.slot);
    }

    pub fn visit_weak_roots(&self, visitor: &mut dyn Visitor) {
        let table = self.table.lock().unwrap();
        for slot in &table.slots {
            visitor.visit_atomic(&slot.cell);
        }
    }
}
