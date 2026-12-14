use crate::{
    BaseObject, CallableInfoObject, Code, ContextObject, Dynamic, EdgeVisitable, FeedbackVector,
    FixedArray, Handle, HandleSlice, Heap, HeapRef, RawValue, Register, Smi, Value, Visitor,
};
use core::cell::{Cell, UnsafeCell};

/// Slots a fresh task's interpreter stack starts with; it grows on demand.
pub const INITIAL_STACK_SLOTS: usize = 64;

/// Upper bound for one task's interpreter stack.
pub const MAX_STACK_SLOTS: usize = 16 * 1024;

/// Rust stack reserved above the bottom-most `execute`: a native that calls
/// back into the interpreter recurses on the native stack, where exhausting
/// it aborts the process instead of throwing. Sized for the 2 MiB std thread
/// stack minimum.
pub const RUST_STACK_BUDGET: usize = 1 << 20;

/// Fixed header slots between the register file and the parameter region
pub const HEADER_SLOTS: usize = 7;

const _: () = assert!(
    -bytecode::REGISTER_FILE_START as usize == HEADER_SLOTS + 1,
    "the bytecode register file start must sit directly below the header"
);

/// The pushed frame's function facts (from a `CallTarget::Bytecode`
/// destructure or a call-IC hit); the frame facts (`register_count`,
/// `formal_min`) decode from the info object's packed descriptor.
#[derive(Clone, Copy)]
pub struct Callee<'h> {
    pub callable: HeapRef<'h, BaseObject>,
    pub info: HeapRef<'h, CallableInfoObject>,
    pub context: HeapRef<'h, ContextObject>,
    pub code: HeapRef<'h, Code>,
}

/// A stamped view into a moving stack buffer. Debug builds bump the
/// stack's generation on every grow; a window used afterwards trips an
/// assertion instead of silently reading the retired buffer.
#[cfg(debug_assertions)]
#[derive(Clone, Copy)]
pub struct StackStamp {
    generation: *const Cell<u64>,
    value: u64,
}

#[cfg(debug_assertions)]
impl StackStamp {
    #[inline(always)]
    pub fn check(self) {
        debug_assert_eq!(
            unsafe { &*self.generation }.get(),
            self.value,
            "stale stack window used after the stack moved"
        );
    }
}

/// Release builds carry no stamp.
#[cfg(not(debug_assertions))]
#[derive(Clone, Copy)]
pub struct StackStamp;

#[cfg(not(debug_assertions))]
impl StackStamp {
    #[allow(dead_code)]
    #[inline(always)]
    pub fn check(self) {}
}

/// A missing argument reads as `undefined` (ES clause 18); the actual
/// count rides [`Args::len`] for algorithms that must distinguish
/// "not present".
#[derive(Copy, Clone)]
pub struct Args {
    ptr: core::ptr::NonNull<RawValue>,
    count: usize,
    #[cfg(debug_assertions)]
    stamp: Option<StackStamp>,
}

impl Args {
    pub const EMPTY: Args = Args {
        ptr: core::ptr::NonNull::dangling(),
        count: 0,
        #[cfg(debug_assertions)]
        stamp: None,
    };

    #[inline(always)]
    pub unsafe fn from_raw(ptr: core::ptr::NonNull<RawValue>, count: usize) -> Self {
        debug_assert!(ptr.as_ptr().align_offset(core::mem::align_of::<RawValue>()) == 0);
        Self {
            ptr,
            count,
            #[cfg(debug_assertions)]
            stamp: None,
        }
    }

    #[cfg(debug_assertions)]
    #[inline(always)]
    pub fn check(&self) {
        if let Some(stamp) = self.stamp {
            stamp.check();
        }
    }

    #[cfg(not(debug_assertions))]
    #[inline(always)]
    pub fn check(&self) {}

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

    #[inline(always)]
    pub fn len(&self) -> usize {
        self.count
    }

    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    #[inline(always)]
    pub unsafe fn copy_to(&self, dst: *mut RawValue) {
        if self.count > 0 {
            unsafe { core::ptr::copy_nonoverlapping(self.ptr.as_ptr(), dst, self.count) };
        }
    }

    #[inline(always)]
    pub fn get<'h>(&self, heap: &'h Heap, i: usize) -> Value<'h> {
        self.check();
        if i >= self.count {
            return heap.known().undefined.get(heap).erase();
        }
        unsafe { Value::from_raw_unchecked(*self.ptr.as_ptr().add(i)) }
    }

    #[inline(always)]
    pub fn get_handle<'s>(&'s self, heap: &Heap, i: usize) -> Handle<'s, Dynamic> {
        self.check();
        if i >= self.count {
            return heap.known().undefined.root_handle().erase();
        }
        unsafe {
            let location = core::ptr::NonNull::new_unchecked(self.ptr.as_ptr().add(i));
            Handle::from_location_stamped(location, self.handle_stamp())
        }
    }

    #[inline]
    pub fn set_staged(&self, i: usize, value: Value<'_>) {
        self.check();
        debug_assert!(i < self.count, "staged window slot");
        unsafe { *self.ptr.as_ptr().add(i) = value.raw() };
    }

    #[inline]
    pub fn slice_from(&self, n: usize) -> Args {
        self.check();
        if n >= self.count {
            return Args::EMPTY;
        }
        Args {
            ptr: unsafe { core::ptr::NonNull::new_unchecked(self.ptr.as_ptr().add(n)) },
            count: self.count - n,
            #[cfg(debug_assertions)]
            stamp: self.stamp,
        }
    }

    #[inline]
    pub fn iter<'h>(self, heap: &'h Heap) -> impl Iterator<Item = Value<'h>> + 'h {
        (0..self.count).map(move |i| self.get(heap, i))
    }
}

/// Packed frame metadata stored as a positive Smi in `FrameHeader::meta`:
/// `regcount (16) | saved_base (16) | argc (16) | instr_size (6) | is_construct (1)`.
const META_MASK_16: u64 = 0xffff;
const META_SAVED_BASE_SHIFT: u32 = 16;
const META_ARGC_SHIFT: u32 = 32;
const META_INSTR_SIZE_SHIFT: u32 = 48;
const META_INSTR_SIZE_MASK: u64 = 0x3f;
const META_IS_CONSTRUCT_BIT: u64 = 1 << 54;

/// The fixed frame header: `HEADER_SLOTS` contiguous slots directly below
/// the anchor. Fields are declared in ascending address order, so the
/// struct starts at `anchor - HEADER_SLOTS` and `callable` lands at
/// `anchor - 1`.
#[repr(C)]
pub struct FrameHeader {
    meta: Register,
    saved_pc: Register,
    feedback: Register,
    code: Register,
    new_target: Register,
    context: Register,
    callable: Register,
}

const _: () = assert!(
    core::mem::size_of::<FrameHeader>() == HEADER_SLOTS * core::mem::size_of::<Register>(),
    "the frame header must cover exactly the reserved header slots"
);

impl FrameHeader {
    #[inline(always)]
    fn pack_meta(
        regcount: usize,
        saved_base: usize,
        argc: usize,
        instr_size: usize,
        is_construct: bool,
    ) -> Smi {
        debug_assert!(regcount <= u16::MAX as usize);
        debug_assert!(saved_base <= u16::MAX as usize);
        debug_assert!(argc <= u16::MAX as usize);
        debug_assert!(instr_size <= META_INSTR_SIZE_MASK as usize);
        let bits = (regcount as u64 & META_MASK_16)
            | ((saved_base as u64 & META_MASK_16) << META_SAVED_BASE_SHIFT)
            | ((argc as u64 & META_MASK_16) << META_ARGC_SHIFT)
            | ((instr_size as u64 & META_INSTR_SIZE_MASK) << META_INSTR_SIZE_SHIFT)
            | if is_construct {
                META_IS_CONSTRUCT_BIT
            } else {
                0
            };
        Smi::new(bits as i64)
    }

    #[inline(always)]
    fn meta_bits(&self) -> u64 {
        self.meta.read_smi().value() as u64
    }

    /// Whether this frame was entered via `Construct` (`new.target !== undefined`).
    #[inline(always)]
    pub fn is_construct(&self) -> bool {
        self.meta_bits() & META_IS_CONSTRUCT_BIT != 0
    }

    /// The callable slot, for in-place reads/writes by callers that
    /// cannot route through [`Self::callable`].
    #[inline(always)]
    pub fn callable_slot(&self) -> &Register {
        &self.callable
    }

    /// The `new.target` slot, for in-place reads/writes by callers that
    /// cannot route through [`Self::new_target`].
    #[inline(always)]
    pub fn new_target_slot(&self) -> &Register {
        &self.new_target
    }

    #[inline(always)]
    pub fn callable<'h>(&self, heap: &'h Heap) -> HeapRef<'h, BaseObject> {
        unsafe {
            self.callable
                .get(heap)
                .as_object()
                .unwrap_unchecked()
                .cast_unchecked::<BaseObject>()
        }
    }

    #[inline(always)]
    pub fn context<'h>(&self, heap: &'h Heap) -> HeapRef<'h, ContextObject> {
        let raw = self.context.raw();
        debug_assert!(raw.is_strong_ptr());
        let ctx = unsafe {
            HeapRef::from_non_null(core::ptr::NonNull::new_unchecked(
                raw.raw_addr() as *mut ContextObject
            ))
        };
        debug_assert!(ctx.upcast().is::<ContextObject>(heap));
        ctx
    }

    #[inline(always)]
    pub fn set_context(&self, context: HeapRef<'_, ContextObject>) {
        self.context.store(context.erase());
    }

    #[inline(always)]
    pub fn argc(&self) -> usize {
        ((self.meta_bits() >> META_ARGC_SHIFT) & META_MASK_16) as usize
    }

    #[inline(always)]
    pub fn regcount(&self) -> usize {
        (self.meta_bits() & META_MASK_16) as usize
    }

    #[inline(always)]
    pub fn code<'h>(&self, _heap: &'h Heap) -> HeapRef<'h, Code> {
        let raw = self.code.raw();
        debug_assert!(raw.is_strong_ptr());
        unsafe {
            HeapRef::from_non_null(core::ptr::NonNull::new_unchecked(
                raw.raw_addr() as *mut Code
            ))
        }
    }

    #[inline(always)]
    pub fn constants<'h>(&self, heap: &'h Heap) -> HeapRef<'h, FixedArray> {
        let info_obj = unsafe {
            self.callable(heap)
                .slots(heap)
                .at(heap, 0)
                .as_object()
                .unwrap_unchecked()
        };
        debug_assert!(info_obj.is::<CallableInfoObject>(heap));
        let info = unsafe { info_obj.cast_unchecked::<CallableInfoObject>() };
        info.constants.get(heap)
    }

    #[inline(always)]
    pub fn feedback<'h>(&self, _heap: &'h Heap) -> Option<HeapRef<'h, FeedbackVector>> {
        let raw = self.feedback.raw();
        let ptr = core::ptr::NonNull::new(raw.raw_addr() as *mut FeedbackVector)?;
        debug_assert!(raw.is_strong_ptr());
        Some(unsafe { HeapRef::from_non_null(ptr) })
    }

    /// The suspended caller's anchor, encoded resume pc (negative iff the call
    /// crossed runtimes), and call instruction size.
    #[inline(always)]
    pub fn saved(&self) -> (usize, i64, u8) {
        let meta = self.meta_bits();
        let raw_pc = self.saved_pc.read_smi().value();
        let saved_base = ((meta >> META_SAVED_BASE_SHIFT) & META_MASK_16) as usize;
        let instr_size = ((meta >> META_INSTR_SIZE_SHIFT) & META_INSTR_SIZE_MASK) as u8;
        (saved_base, raw_pc, instr_size)
    }

    /// Fast return read: single pair load of `(meta, saved_pc)` returning
    /// `(regcount, saved_base, raw_pc, is_construct)`.
    #[inline(always)]
    pub fn return_info(&self) -> (usize, usize, i64, bool) {
        let meta = self.meta_bits();
        let raw_pc = self.saved_pc.read_smi().value();
        let regcount = (meta & META_MASK_16) as usize;
        let saved_base = ((meta >> META_SAVED_BASE_SHIFT) & META_MASK_16) as usize;
        let is_construct = meta & META_IS_CONSTRUCT_BIT != 0;
        (regcount, saved_base, raw_pc, is_construct)
    }
}

enum Params<'h, 'b> {
    Window(Args),
    Values(&'b [Value<'h>]),
}

impl Params<'_, '_> {
    #[inline(always)]
    fn len(&self) -> usize {
        match self {
            Params::Window(args) => args.count,
            Params::Values(values) => values.len(),
        }
    }

    fn to_values(&self, heap: &Heap) -> Vec<RawValue> {
        match self {
            Params::Window(args) => (0..args.count).map(|i| args.get(heap, i).raw()).collect(),
            Params::Values(values) => values.iter().map(|value| value.raw()).collect(),
        }
    }

    #[inline(always)]
    unsafe fn write_to(&self, slots: *mut Register, anchor: usize) {
        match self {
            Params::Window(args) => {
                args.check();
                unsafe {
                    core::ptr::copy(
                        args.ptr.as_ptr().cast::<Register>(),
                        slots.add(anchor),
                        args.count,
                    );
                }
            }
            Params::Values(values) => {
                if !values.is_empty() {
                    unsafe {
                        core::ptr::copy_nonoverlapping(
                            values.as_ptr().cast::<Register>(),
                            slots.add(anchor),
                            values.len(),
                        );
                    }
                }
            }
        }
    }
}

/// Frame layout
/// index                     content
/// base-HEADER-rc .. base-8  register file (r0 at base-8 = directly below
///                           the header, r_i at base-8-i, descending)
/// base-11 .. base-1         header: new.target, context, argc, callable,
///                           code, constants, feedback, and the suspended
///                           caller's base/pc/handler pc
/// base   + 0                parameter 0 (the receiver)
/// base   + 1 .. +padded-1   parameters (formal j at base+j), padded to
///                           formal_min with undefined
///
/// A register operand IS the anchor-relative slot offset: local `i`
/// encodes as `-(HEADER_SLOTS+1) - i` (descending below the header),
/// parameter `j` as `+j` (ascending above the anchor, receiver = 0).
/// Every register access is one addition — no branch, no runtime frame
/// size. Call argument windows store element 0 (receiver) at the lowest
/// address of the window, so `args` slices are element-ordered and frame
/// pushes are forward memcpys.
pub struct Stack {
    slots: UnsafeCell<Vec<Register>>,
    top: Cell<usize>,
    /// Bumped whenever the buffer moves (debug window stamps).
    #[cfg(debug_assertions)]
    generation: Cell<u64>,
    /// Register files of fresh frames are initialized to undefined.
    /// Lexical bindings that need TDZ protection get the hole explicitly
    /// from the compiler.
    undefined: Register,
}

impl Stack {
    pub fn new(undefined: Value<'_>) -> Self {
        Self {
            slots: UnsafeCell::new(
                (0..INITIAL_STACK_SLOTS)
                    .map(|_| unsafe { Register::from_value(undefined) })
                    .collect(),
            ),
            top: Cell::new(0),
            #[cfg(debug_assertions)]
            generation: Cell::new(0),
            undefined: unsafe { Register::from_value(undefined) },
        }
    }

    #[cfg(debug_assertions)]
    #[inline(always)]
    pub fn stamp(&self) -> StackStamp {
        StackStamp {
            generation: &self.generation,
            value: self.generation.get(),
        }
    }

    #[cfg(not(debug_assertions))]
    #[inline(always)]
    pub fn stamp(&self) -> StackStamp {
        StackStamp
    }

    pub fn top(&self) -> usize {
        self.top.get()
    }

    pub fn undefined_word<'h>(&self, heap: &'h Heap) -> Value<'h> {
        self.undefined.get(heap)
    }

    pub fn set_top(&self, top: usize) {
        self.top.set(top);
    }

    fn capacity(&self) -> usize {
        // Safety: the store is only mutated by `grow`, which never runs
        // while a slot reference is live.
        unsafe { (*self.slots.get()).len() }
    }

    /// Ensure room for `needed` slots, growing geometrically up to the cap.
    #[cold]
    #[inline(never)]
    fn grow(&self, heap: &Heap, needed: usize) -> bool {
        // Safety: no slot reference may live across a frame push that grows.
        let slots = unsafe { &mut *self.slots.get() };
        if needed <= slots.len() {
            return true;
        }
        let mut next = slots.len().max(INITIAL_STACK_SLOTS);
        while next < needed {
            next = next.saturating_mul(2);
        }
        if next > MAX_STACK_SLOTS {
            next = MAX_STACK_SLOTS;
        }
        if needed > next {
            return false;
        }
        let undefined = self.undefined.get(heap);
        slots.resize_with(next, || unsafe { Register::from_value(undefined) });
        #[cfg(debug_assertions)]
        self.generation.set(self.generation.get() + 1);
        true
    }

    /// Release spare capacity after a full park: a task that recursed once
    /// should not keep the high-water mark while it sleeps.
    pub fn shrink(&self, heap: &Heap) {
        let top = self.top();
        let capacity = self.capacity();
        if capacity <= INITIAL_STACK_SLOTS || top * 2 > capacity {
            return;
        }
        let mut next = capacity / 2;
        while next / 2 >= top && next / 2 >= INITIAL_STACK_SLOTS {
            next /= 2;
        }
        let next = next.max(INITIAL_STACK_SLOTS);
        if next >= capacity {
            return;
        }
        let undefined = self.undefined.get(heap);
        let old = unsafe { &*self.slots.get() };
        let mut slots: Vec<Register> = Vec::with_capacity(next);
        // Safety: `[..top]` is initialized; the tail is filled with a
        // rooted word so every slot of the new Vec is valid.
        unsafe {
            core::ptr::copy_nonoverlapping(old.as_ptr(), slots.as_mut_ptr(), top);
            for i in top..next {
                slots
                    .as_mut_ptr()
                    .add(i)
                    .write(Register::from_value(undefined));
            }
            slots.set_len(next);
            *self.slots.get() = slots;
        }
        #[cfg(debug_assertions)]
        self.generation.set(self.generation.get() + 1);
    }

    pub fn slot_unchecked(&self, index: usize) -> &Register {
        debug_assert!(index < self.capacity());
        unsafe { &*self.slots_ptr().add(index) }
    }

    /// The register backing store (frame bases index into it; the pointer
    /// is invalidated by frame pushes that grow the store).
    pub fn slots_ptr(&self) -> *mut Register {
        // Safety: `as_ptr` does not move or alias the store; writers only
        // run while no reference into it is live.
        unsafe { (*self.slots.get()).as_ptr() as *mut Register }
    }

    /// The frame header of the live frame anchored at `base`.
    #[inline(always)]
    pub fn frame_header(&self, base: usize) -> &FrameHeader {
        // Safety: `base` anchors a live frame, whose header occupies the
        // reserved slots directly below it.
        unsafe { &*self.frame_header_ptr(base) }
    }

    /// A rooted handle to the frame's feedback vector slot. The slot is
    /// GC-visited for the frame's lifetime; no handle scope is needed.
    pub fn feedback_handle<'s>(
        &'s self,
        _heap: &Heap,
        base: usize,
    ) -> Option<Handle<'s, FeedbackVector>> {
        let header = self.frame_header(base);
        if !header.feedback.raw().is_strong_ptr() {
            return None;
        }
        let location = core::ptr::NonNull::from(&header.feedback).cast::<RawValue>();
        Some(unsafe { Handle::from_location_stamped(location, Some(self.stamp())) })
    }

    #[inline(always)]
    unsafe fn frame_header_ptr(&self, base: usize) -> *mut FrameHeader {
        debug_assert!(base >= HEADER_SLOTS);
        unsafe {
            self.slots_ptr()
                .add(base - HEADER_SLOTS)
                .cast::<FrameHeader>()
        }
    }

    pub fn callable<'h>(&self, heap: &'h Heap, base: usize) -> HeapRef<'h, BaseObject> {
        self.frame_header(base).callable(heap)
    }

    pub fn super_constructor<'h>(&self, heap: &'h Heap, base: usize) -> Option<Value<'h>> {
        let callable = self.frame_header(base).callable_slot().get(heap);
        let obj = callable.as_object()?;
        let proto = obj.map(heap).prototype.get(heap);
        let proto_obj = proto.as_object()?;
        proto_obj.map(heap).kind().is_constructor().then_some(proto)
    }

    pub fn context<'h>(&self, heap: &'h Heap, base: usize) -> HeapRef<'h, ContextObject> {
        self.frame_header(base).context(heap)
    }

    pub fn argc(&self, base: usize) -> usize {
        self.frame_header(base).argc()
    }

    #[inline(always)]
    pub fn regcount(&self, base: usize) -> usize {
        self.frame_header(base).regcount()
    }

    fn slot_of(base: usize, operand: i32) -> usize {
        (base as isize + operand as isize) as usize
    }

    pub fn reg<'h>(&self, heap: &'h Heap, base: usize, i: i32) -> Value<'h> {
        self.slot_unchecked(Self::slot_of(base, i)).get(heap)
    }

    #[inline(always)]
    pub fn set_reg(&self, base: usize, i: i32, value: Value<'_>) {
        self.slot_unchecked(Self::slot_of(base, i)).store(value);
    }

    #[inline]
    pub fn args(&self, base: usize, reg_base: i32, count: usize) -> Args {
        if count == 0 {
            return Args::EMPTY;
        }
        self.args_at(Self::slot_of(base, reg_base - count as i32 + 1), count)
    }

    #[inline(always)]
    pub fn push_frame(
        &self,
        heap: &Heap,
        caller: FrameMeta,
        callee: Callee<'_>,
        new_target: Value<'_>,
        args: Args,
        cross_runtime: bool,
    ) -> Option<FrameMeta> {
        self.push_frame_with(
            heap,
            caller,
            callee,
            new_target,
            Params::Window(args),
            cross_runtime,
        )
    }

    #[inline(always)]
    pub fn try_push_frame_values_fast(
        &self,
        heap: &Heap,
        caller: FrameMeta,
        callee: Callee<'_>,
        undefined: Value<'_>,
        values: &[Value<'_>],
    ) -> Option<(FrameMeta, *mut Register)> {
        let (register_count, formal_min) = callee.info.frame_facts();
        let count = values.len();
        if formal_min > count {
            return None;
        }
        let low = self.top();
        let needed = low + register_count + HEADER_SLOTS + count;
        if needed > self.capacity() {
            return None;
        }
        let anchor = low + register_count + HEADER_SLOTS;
        let slots = self.slots_ptr();
        unsafe {
            Params::Values(values).write_to(slots, anchor);
            for i in 0..register_count {
                (*slots.add(low + i)).store(undefined);
            }
        }
        self.set_top(anchor + count);
        let frame = self.write_frame_header(
            heap,
            slots,
            caller,
            callee,
            undefined,
            false,
            count,
            register_count,
            anchor,
            false,
        );
        Some((frame, unsafe { slots.add(anchor) }))
    }

    #[inline(always)]
    pub fn push_frame_values(
        &self,
        heap: &Heap,
        caller: FrameMeta,
        callee: Callee<'_>,
        new_target: Value<'_>,
        values: &[Value<'_>],
        cross_runtime: bool,
    ) -> Option<FrameMeta> {
        self.push_frame_with(
            heap,
            caller,
            callee,
            new_target,
            Params::Values(values),
            cross_runtime,
        )
    }

    #[inline(always)]
    fn push_frame_with(
        &self,
        heap: &Heap,
        caller: FrameMeta,
        callee: Callee<'_>,
        new_target: Value<'_>,
        params: Params<'_, '_>,
        cross_runtime: bool,
    ) -> Option<FrameMeta> {
        let (register_count, formal_min) = callee.info.frame_facts();
        let count = params.len();
        let padded = count.max(formal_min);
        let low = self.top();
        let needed = low + register_count + HEADER_SLOTS + padded;
        if needed > self.capacity() {
            return self.push_frame_grow(heap, caller, callee, new_target, params, cross_runtime);
        }
        let anchor = low + register_count + HEADER_SLOTS;
        let slots = self.slots_ptr();
        unsafe { params.write_to(slots, anchor) };
        let is_construct = new_target != self.undefined.get(heap);
        Some(self.finish_frame_push(
            heap,
            slots,
            caller,
            callee,
            new_target,
            is_construct,
            count,
            register_count,
            padded,
            low,
            anchor,
            cross_runtime,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    #[inline(always)]
    fn finish_frame_push(
        &self,
        heap: &Heap,
        slots: *mut Register,
        caller: FrameMeta,
        callee: Callee<'_>,
        new_target: Value<'_>,
        is_construct: bool,
        count: usize,
        register_count: usize,
        padded: usize,
        low: usize,
        anchor: usize,
        cross_runtime: bool,
    ) -> FrameMeta {
        let undefined = self.undefined.get(heap);
        // Safety: caller verified `anchor + padded <= self.capacity()` and `low + register_count <= anchor`.
        unsafe {
            for i in count..padded {
                (*slots.add(anchor + i)).store(undefined);
            }
            for i in 0..register_count {
                (*slots.add(low + i)).store(undefined);
            }
        }
        self.set_top(anchor + padded);
        self.write_frame_header(
            heap,
            slots,
            caller,
            callee,
            new_target,
            is_construct,
            count,
            register_count,
            anchor,
            cross_runtime,
        )
    }

    #[allow(clippy::too_many_arguments)]
    #[inline(always)]
    fn write_frame_header(
        &self,
        heap: &Heap,
        slots: *mut Register,
        caller: FrameMeta,
        callee: Callee<'_>,
        new_target: Value<'_>,
        is_construct: bool,
        count: usize,
        register_count: usize,
        anchor: usize,
        cross_runtime: bool,
    ) -> FrameMeta {
        debug_assert!(
            callee
                .info
                .code(heap)
                .is_some_and(|c| c.ptr_eq(callee.code))
        );
        let _ = heap;
        let saved_pc = if cross_runtime {
            Smi::new(!(caller.pc as i64)).into_value()
        } else {
            Smi::new(caller.pc as i64).into_value()
        };
        let meta = FrameHeader::pack_meta(
            register_count,
            caller.base,
            count,
            caller.instr_size as usize,
            is_construct,
        )
        .into_value();
        let header = unsafe {
            FrameHeader {
                meta: Register::from_value(meta),
                saved_pc: Register::from_value(saved_pc),
                feedback: Register::from_value(match callee.info.feedback(heap) {
                    Some(fb) => fb.erase(),
                    None => Smi::new(0).into_value(),
                }),
                code: Register::from_value(callee.code.erase()),
                new_target: Register::from_value(new_target),
                context: Register::from_value(callee.context.erase()),
                callable: Register::from_value(callee.callable.erase()),
            }
        };
        unsafe {
            slots
                .add(anchor - HEADER_SLOTS)
                .cast::<FrameHeader>()
                .write(header)
        };
        FrameMeta {
            base: anchor,
            pc: 0,
            instr_size: 0,
        }
    }

    #[cold]
    #[inline(never)]
    fn push_frame_grow(
        &self,
        heap: &Heap,
        caller: FrameMeta,
        callee: Callee<'_>,
        new_target: Value<'_>,
        params: Params<'_, '_>,
        cross_runtime: bool,
    ) -> Option<FrameMeta> {
        let (register_count, formal_min) = callee.info.frame_facts();
        let count = params.len();
        let padded = count.max(formal_min);
        let low = self.top();
        let needed = low + register_count + HEADER_SLOTS + padded;
        let staged = params.to_values(heap);
        if !self.grow(heap, needed) {
            return None;
        }
        let anchor = low + register_count + HEADER_SLOTS;
        self.write_raw(anchor, &staged);
        let is_construct = new_target != self.undefined.get(heap);
        Some(self.finish_frame_push(
            heap,
            self.slots_ptr(),
            caller,
            callee,
            new_target,
            is_construct,
            count,
            register_count,
            padded,
            low,
            anchor,
            cross_runtime,
        ))
    }

    #[inline(always)]
    fn write_params(&self, dst: usize, values: &[Value<'_>]) {
        if values.is_empty() {
            return;
        }
        unsafe {
            core::ptr::copy_nonoverlapping(
                values.as_ptr().cast::<Register>(),
                self.slots_ptr().add(dst),
                values.len(),
            );
        }
    }

    #[inline(always)]
    fn write_raw(&self, dst: usize, values: &[RawValue]) {
        for (index, value) in values.iter().enumerate() {
            unsafe {
                self.slot_unchecked(dst + index)
                    .store(Value::from_raw_unchecked(*value));
            }
        }
    }

    #[inline(always)]
    fn args_at(&self, src: usize, count: usize) -> Args {
        unsafe {
            Args {
                ptr: core::ptr::NonNull::new(
                    (self.slots_ptr() as *const RawValue).add(src) as *mut RawValue
                )
                .unwrap_unchecked(),
                count,
                #[cfg(debug_assertions)]
                stamp: Some(self.stamp()),
            }
        }
    }

    #[inline]
    pub fn stage_construct(
        &self,
        heap: &Heap,
        caller_base: usize,
        receiver: Value<'_>,
        base: i32,
        count: usize,
    ) -> Option<Args> {
        let staged = self.stage_construct_args(heap, caller_base, base, count)?;
        staged.set_staged(0, receiver);
        Some(staged)
    }

    #[inline]
    pub fn stage_construct_args(
        &self,
        heap: &Heap,
        caller_base: usize,
        base: i32,
        count: usize,
    ) -> Option<Args> {
        let staged = self.reserve_construct(heap, count)?;
        self.copy_construct_args(staged, caller_base, base, count);
        Some(staged)
    }

    #[inline]
    pub fn reserve_construct(&self, heap: &Heap, count: usize) -> Option<Args> {
        let dst = self.top();
        if dst + 1 + count > self.capacity() && !self.grow(heap, dst + 1 + count) {
            return None;
        }
        Some(self.args_at(dst, 1 + count))
    }

    #[inline]
    pub fn copy_construct_args(&self, staged: Args, caller_base: usize, base: i32, count: usize) {
        if count > 0 {
            let src = Self::slot_of(caller_base, base - count as i32 + 1);
            let args = self.args_at(src, count);
            args.check();
            unsafe {
                core::ptr::copy_nonoverlapping(args.ptr.as_ptr(), staged.ptr.as_ptr().add(1), count)
            };
        }
    }

    #[inline]
    pub fn stage_slice(&self, heap: &Heap, values: &[Value<'_>]) -> Option<Args> {
        let dst = self.top();
        if dst + values.len() > self.capacity() {
            let staged = Params::Values(values).to_values(heap);
            if !self.grow(heap, dst + values.len()) {
                return None;
            }
            self.write_raw(dst, &staged);
            return Some(self.args_at(dst, staged.len()));
        }
        self.write_params(dst, values);
        Some(self.args_at(dst, values.len()))
    }

    #[inline]
    pub fn reg_handle<'s>(&'s self, base: usize, i: i32) -> Handle<'s, Dynamic> {
        let slot = self.slot_unchecked(Self::slot_of(base, i));
        unsafe {
            let word: &RawValue = &*(slot as *const Register).cast::<RawValue>();
            Handle::from_location_stamped(core::ptr::NonNull::from(word), Some(self.stamp()))
        }
    }

    #[inline]
    pub fn window(&self, caller_base: usize, base: i32, count: usize) -> Args {
        self.args_at(Self::slot_of(caller_base, base - count as i32 + 1), count)
    }

    #[inline]
    pub fn slice(&self, args: Args) -> HandleSlice<'_> {
        if args.count == 0 {
            return HandleSlice::EMPTY;
        }
        args.check();
        unsafe {
            HandleSlice::from_stack(
                core::slice::from_raw_parts(args.ptr.as_ptr(), args.count),
                self,
            )
        }
    }

    #[inline]
    pub fn rooting_top(&self, args: Args) -> Option<usize> {
        if args.count == 0 {
            return None;
        }
        args.check();
        let base = self.slots_ptr() as usize;
        let end = args.ptr.as_ptr() as usize + args.count * core::mem::size_of::<RawValue>();
        let needed = (end - base) / core::mem::size_of::<Register>();
        (needed > self.top()).then_some(needed)
    }

    #[inline(always)]
    pub fn pop_top(&self, base: usize, regcount: usize) {
        self.set_top(base - HEADER_SLOTS - regcount);
    }

    /// Pop the current frame and return `(caller_base, raw_pc, instr_size)`
    /// where `raw_pc < 0` marks a cross-runtime return (`!raw_pc` is the pc).
    #[inline(always)]
    pub fn pop_frame_raw(&self, base: usize) -> (usize, i64, u8) {
        let header = self.frame_header(base);
        self.set_top(base - HEADER_SLOTS - header.regcount());
        header.saved()
    }

    #[inline(always)]
    pub fn pop_frame(&self, base: usize) -> (FrameMeta, bool) {
        let (caller, raw_pc, instr_size) = self.pop_frame_raw(base);
        let crossed = raw_pc < 0;
        let pc = if crossed {
            (!raw_pc) as usize
        } else {
            raw_pc as usize
        };
        (
            FrameMeta {
                base: caller,
                pc,
                instr_size,
            },
            crossed,
        )
    }
}

impl EdgeVisitable for Stack {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        visitor.visit_root(self.undefined.as_cell());
        // Safety: slots below `top` are initialized (frame pushes fill
        // the reserved region before advancing `top`).
        let slots = unsafe { &*self.slots.get() };
        for slot in &slots[..self.top()] {
            visitor.visit_root(slot.as_cell());
        }
    }
}

#[derive(Copy, Clone)]
pub struct FrameMeta {
    /// The addressing anchor (the frame-pointer analogue): params ascend
    /// above it, the header and register file sit below it.
    pub base: usize,
    /// Resume pc for normal returns.
    pub pc: usize,
    /// Byte length of the call instruction (`handler_pc = pc - instr_size`).
    pub instr_size: u8,
}

impl FrameMeta {
    /// The bootstrap caller of an execution's initial frame: no state is
    /// ever resumed from it (returning past the anchor escapes).
    pub const ROOT: FrameMeta = FrameMeta {
        base: 0,
        pc: 0,
        instr_size: 0,
    };

    /// Pc used for exception handler lookup when unwinding.
    #[inline(always)]
    pub fn handler_pc(self) -> usize {
        self.pc.saturating_sub(self.instr_size as usize)
    }
}
