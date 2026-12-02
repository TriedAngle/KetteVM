use crate::{
    CallableInfoObject, Code, EdgeVisitable, FeedbackVector, FixedArray, Handle, HandleSlice, Heap,
    Object, Register, Smi, Tagged, Value, Visitor,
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
pub const HEADER_SLOTS: usize = 11;

const _: () = assert!(
    -bytecode::REGISTER_FILE_START as usize == HEADER_SLOTS + 1,
    "the bytecode register file start must sit directly below the header"
);

/// The pushed frame's function facts (from a `CallTarget::Bytecode`
/// destructure or a call-IC hit); the frame facts (`register_count`,
/// `formal_min`) decode from the info object's packed descriptor.
pub struct Callee<'a> {
    pub callable: Tagged<'a, Value>,
    pub info: Tagged<'a, CallableInfoObject>,
    pub context: Tagged<'a, Value>,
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
    ptr: core::ptr::NonNull<Value>,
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

    /// # Safety
    /// `ptr..ptr+count` must point into GC-visited slots (the stack
    /// arena or a handle scope) that stay rooted for as long as `self`
    /// is used. The safe constructors on `Stack` and `HandleSlice`
    /// uphold this by deriving the pointer from rooted memory.
    #[inline(always)]
    pub unsafe fn from_raw(ptr: core::ptr::NonNull<Value>, count: usize) -> Self {
        debug_assert!(ptr.as_ptr().align_offset(core::mem::align_of::<Value>()) == 0);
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

    /// Copy the window into `dst` (a reserved block of at least `len`
    /// rooted words); one memcpy over the whole window.
    ///
    /// # Safety
    /// `dst` must have room for `len` words and be rooted for the copy.
    #[inline(always)]
    pub unsafe fn copy_to(&self, dst: *mut Value) {
        if self.count > 0 {
            unsafe { core::ptr::copy_nonoverlapping(self.ptr.as_ptr(), dst, self.count) };
        }
    }

    /// Element `i`; a missing argument reads as undefined. While the
    /// returned `Tagged` is alive the shared heap borrow holds, so no
    /// `&mut` — no safepoint — can intervene (the GcSlot rule).
    #[inline(always)]
    pub fn get<'h>(&self, heap: &'h Heap, i: usize) -> Tagged<'h, Value> {
        self.check();
        if i >= self.count {
            return heap.known().undefined.get(heap).erase();
        }
        // Safety: the slot is a rooted, GC-visited word.
        unsafe { Tagged::from_value_unchecked(*self.ptr.as_ptr().add(i)) }
    }

    /// A rooting read: a handle to the argument's own slot in the
    /// window — no scope-slot allocation, valid across safepoints (the
    /// GC updates the window slot in place). Unlike [`Args::get`], the
    /// handle borrows the window, not the heap: it may outlive further
    /// `&mut Heap` calls. A missing argument resolves to the undefined
    /// root handle.
    #[inline(always)]
    pub fn get_handle<'s>(&'s self, heap: &Heap, i: usize) -> Handle<'s, Value> {
        self.check();
        if i >= self.count {
            return heap.known().undefined.root_handle().erase();
        }
        // Safety: the window slots are GC-visited for the call duration.
        unsafe {
            let location = core::ptr::NonNull::new_unchecked(self.ptr.as_ptr().add(i));
            Handle::from_location_stamped(location, self.handle_stamp())
        }
    }

    /// Store a strong value into a staged window slot. Only valid for a
    /// window reserved above `top` and not yet published as a frame.
    #[inline]
    pub fn set_staged(&self, i: usize, value: Tagged<'_, Value>) {
        self.check();
        debug_assert!(i < self.count, "staged window slot");
        // Safety: the destination is a reserved stack slot; writing a strong
        // word keeps it GC-valid.
        unsafe { *self.ptr.as_ptr().add(i) = value.raw() };
    }

    /// The same window minus its first `n` elements.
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
    pub fn iter<'h>(self, heap: &'h Heap) -> impl Iterator<Item = Tagged<'h, Value>> + 'h {
        (0..self.count).map(move |i| self.get(heap, i))
    }
}

/// The fixed frame header: `HEADER_SLOTS` contiguous slots directly below
/// the anchor. Fields are declared in ascending address order, so the
/// struct starts at `anchor - HEADER_SLOTS` and `callable` lands at
/// `anchor - 1`.
#[repr(C)]
pub struct FrameHeader {
    regcount: Register,
    saved_handler_pc: Register,
    saved_pc: Register,
    saved_base: Register,
    feedback: Register,
    constants: Register,
    code: Register,
    new_target: Register,
    context: Register,
    argc: Register,
    callable: Register,
}

const _: () = assert!(
    core::mem::size_of::<FrameHeader>() == HEADER_SLOTS * core::mem::size_of::<Register>(),
    "the frame header must cover exactly the reserved header slots"
);

impl FrameHeader {
    /// The callable slot, for in-place reads/writes by callers that
    /// cannot route through [`Self::callable`].
    #[inline(always)]
    pub fn callable_slot(&self) -> &Register {
        &self.callable
    }

    /// The context slot, for in-place reads/writes by callers that
    /// cannot route through [`Self::context`].
    #[inline(always)]
    pub fn context_slot(&self) -> &Register {
        &self.context
    }

    /// The `new.target` slot, for in-place reads/writes by callers that
    /// cannot route through [`Self::new_target`].
    #[inline(always)]
    pub fn new_target_slot(&self) -> &Register {
        &self.new_target
    }

    /// The frame's callable.
    #[inline(always)]
    pub fn callable<'h>(&self, heap: &'h Heap) -> Tagged<'h, Object> {
        // Safety: the header slot always holds the frame's callable.
        unsafe { self.callable.get(heap).cast::<Object>() }
    }

    /// The frame's current context.
    #[inline(always)]
    pub fn context<'h>(&self, heap: &'h Heap) -> Tagged<'h, Value> {
        self.context.get(heap)
    }

    /// The active `[[Construct]]` new.target.
    #[inline(always)]
    pub fn new_target<'h>(&self, heap: &'h Heap) -> Tagged<'h, Value> {
        self.new_target.get(heap)
    }

    /// The actual argument count, receiver included.
    #[inline(always)]
    pub fn argc(&self) -> usize {
        self.argc.read_smi().value() as usize
    }

    /// Register-file size.
    #[inline(always)]
    pub fn regcount(&self) -> usize {
        self.regcount.read_smi().value() as usize
    }

    /// The frame's code object (instruction bytes).
    #[inline(always)]
    pub fn code<'h>(&self, heap: &'h Heap) -> Tagged<'h, Code> {
        // Safety: only `init_frame_header` writes this slot, always the
        // frame's code object.
        unsafe { self.code.get(heap).cast() }
    }

    /// The frame's own constant pool.
    #[inline(always)]
    pub fn constants<'h>(&self, heap: &'h Heap) -> Tagged<'h, FixedArray> {
        // Safety: only `init_frame_header` writes this slot, always the
        // constant pool.
        unsafe { self.constants.get(heap).cast() }
    }

    /// The frame's feedback vector, or `None` when absent (the hole).
    #[inline(always)]
    pub fn feedback<'h>(&self, heap: &'h Heap) -> Option<Tagged<'h, FeedbackVector>> {
        // Safety: only `init_frame_header` writes this slot: it is always
        // a `FeedbackVector` or the hole.
        let word = self.feedback.get(heap);
        (word.raw() != heap.known().the_hole.raw()).then(|| unsafe { word.cast() })
    }

    /// The suspended caller's anchor, resume pc and handler pc.
    #[inline(always)]
    pub fn saved(&self) -> (usize, usize, usize) {
        (
            self.saved_base.read_smi().value() as usize,
            self.saved_pc.read_smi().value() as usize,
            self.saved_handler_pc.read_smi().value() as usize,
        )
    }
}

/// Where a frame push reads its parameters from.
enum Params<'a, 'b> {
    /// A rooted window on the stack or a handle scope.
    Window(Args),
    /// An external slice of rooted values.
    Values(&'b [Tagged<'a, Value>]),
}

impl Params<'_, '_> {
    fn to_values(&self, heap: &Heap) -> Vec<Value> {
        match self {
            Params::Window(args) => (0..args.count).map(|i| args.get(heap, i).raw()).collect(),
            Params::Values(values) => values.iter().map(|value| value.raw()).collect(),
        }
    }

    fn write_to(&self, stack: &Stack, anchor: usize) {
        match self {
            Params::Window(args) => {
                args.check();
                stack.copy_params(anchor, args.ptr, args.count)
            }
            Params::Values(values) => stack.write_params(anchor, values),
        }
    }
}

/// Frame layout
/// index                     content
/// base-HEADER-rc .. base-12 register file (r0 at base-12 = directly below
///                           the header, r_i at base-12-i, descending)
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
    pub fn new(undefined: Tagged<'_, Value>) -> Self {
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

    /// The undefined word from the stack's own rooted cell — a single
    /// Register read (GC-updated in place), for interpreter entry paths.
    pub fn undefined_word<'a>(&self, heap: &'a Heap) -> Tagged<'a, Value> {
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
        heap: &Heap,
        base: usize,
    ) -> Option<Handle<'s, FeedbackVector>> {
        let header = self.frame_header(base);
        let word = header.feedback.get(heap);
        if word.raw() == heap.known().the_hole.raw() {
            return None;
        }
        // Safety: the header slot is a live root while the frame is mounted.
        let location = core::ptr::NonNull::from(&header.feedback).cast::<Value>();
        Some(unsafe { Handle::from_location_stamped(location, Some(self.stamp())) })
    }

    /// # Safety
    /// `base` must anchor a live frame (`base >= HEADER_SLOTS`).
    #[inline(always)]
    unsafe fn frame_header_ptr(&self, base: usize) -> *mut FrameHeader {
        debug_assert!(base >= HEADER_SLOTS);
        unsafe {
            self.slots_ptr()
                .add(base - HEADER_SLOTS)
                .cast::<FrameHeader>()
        }
    }

    /// The frame's callable, re-read under a heap borrow.
    pub fn callable<'a>(&self, heap: &'a Heap, base: usize) -> Tagged<'a, Object> {
        self.frame_header(base).callable(heap)
    }

    /// The super constructor of the frame's running function: its own
    /// [[Prototype]] (ES 10.2.2.2 GetSuperConstructor). `None` when the
    /// prototype is absent or not a constructor. (Multiple prototypes are
    /// not supported here: construction is not a property lookup.)
    pub fn super_constructor<'a>(&self, heap: &'a Heap, base: usize) -> Option<Tagged<'a, Value>> {
        let callable = self.frame_header(base).callable_slot().get(heap);
        let obj = callable.as_heap_object()?;
        let proto = obj.prototype(heap);
        let proto_obj = proto.as_heap_object()?;
        proto_obj.map(heap).kind().is_constructor().then_some(proto)
    }

    /// The frame's current context, re-read under a heap borrow.
    pub fn context<'a>(&self, heap: &'a Heap, base: usize) -> Tagged<'a, Value> {
        self.frame_header(base).context(heap)
    }

    /// The frame's `new.target`, re-read under a heap borrow.
    pub fn new_target<'a>(&self, heap: &'a Heap, base: usize) -> Tagged<'a, Value> {
        self.frame_header(base).new_target(heap)
    }

    /// The frame's actual argument count, receiver included.
    pub fn argc(&self, base: usize) -> usize {
        self.frame_header(base).argc()
    }

    /// The frame's register-file size.
    #[inline(always)]
    pub fn regcount(&self, base: usize) -> usize {
        self.frame_header(base).regcount()
    }

    /// The operand is the anchor-relative slot offset
    fn slot_of(base: usize, operand: i32) -> usize {
        (base as isize + operand as isize) as usize
    }

    /// Read a register under a heap borrow: rooted memory is updated in
    /// place by the GC, so the word is current and valid for `'a`.
    pub fn reg<'a>(&self, _heap: &'a Heap, base: usize, i: i32) -> Tagged<'a, Value> {
        self.slot_unchecked(Self::slot_of(base, i)).get(_heap)
    }

    /// A contiguous operand window in ascending slot order: element 0 is
    /// the lowest-addressed register. Construct windows hold the arguments
    /// (no receiver); call windows go through [`Stack::window`].
    #[inline]
    pub fn args(&self, base: usize, reg_base: i32, count: usize) -> Args {
        if count == 0 {
            return Args::EMPTY;
        }
        self.args_at(Self::slot_of(base, reg_base - count as i32 + 1), count)
    }

    /// Push a frame: reserve its register file and parameter region
    /// (padded to `formal_min` with undefined), write the parameters, and
    /// initialize the header — including the caller's suspended state.
    /// Entry is at pc 0; the accumulator slot is seeded undefined.
    #[inline(always)]
    pub fn push_frame(
        &self,
        heap: &Heap,
        caller: FrameMeta,
        callee: Callee<'_>,
        new_target: Tagged<'_, Value>,
        args: Args,
    ) -> Option<FrameMeta> {
        self.push_frame_with(
            heap,
            caller,
            callee,
            new_target,
            args.count,
            Params::Window(args),
        )
    }

    /// Push a frame whose parameters come as a value slice, stored
    /// directly into the parameter slots.
    #[inline(always)]
    pub fn push_frame_values(
        &self,
        heap: &Heap,
        caller: FrameMeta,
        callee: Callee<'_>,
        new_target: Tagged<'_, Value>,
        values: &[Tagged<'_, Value>],
    ) -> Option<FrameMeta> {
        self.push_frame_with(
            heap,
            caller,
            callee,
            new_target,
            values.len(),
            Params::Values(values),
        )
    }

    /// The frame-push core: `params` fills `[anchor, anchor+count)` from
    /// the call site's shape; the pad, register fill and header init are
    /// shared by every entry point.
    #[inline(always)]
    fn push_frame_with(
        &self,
        heap: &Heap,
        caller: FrameMeta,
        callee: Callee<'_>,
        new_target: Tagged<'_, Value>,
        count: usize,
        params: Params<'_, '_>,
    ) -> Option<FrameMeta> {
        let (register_count, formal_min) = callee.info.frame_facts();
        let padded = count.max(formal_min);
        let low = self.top();
        let needed = low + register_count + HEADER_SLOTS + padded;
        // A moving grow invalidates the source window, so copy it off
        // the store first. Growth is rare; the copy only runs then.
        let staged = if needed > self.capacity() {
            let staged = params.to_values(heap);
            if !self.grow(heap, needed) {
                return None;
            }
            Some(staged)
        } else {
            None
        };
        let anchor = low + register_count + HEADER_SLOTS;
        match &staged {
            Some(values) => self.write_raw(anchor, values),
            None => params.write_to(self, anchor),
        }
        let undefined = self.undefined.get(heap);
        for i in count..padded {
            self.slot_unchecked(anchor + i).store(undefined);
        }
        for i in 0..register_count {
            self.slot_unchecked(low + i).store(undefined);
        }
        self.set_top(anchor + padded);
        Some(self.init_frame_header(
            heap,
            anchor,
            &callee,
            new_target,
            count,
            caller,
            register_count,
        ))
    }

    #[inline(always)]
    fn write_params(&self, dst: usize, values: &[Tagged<'_, Value>]) {
        if values.is_empty() {
            return;
        }
        // Safety: Tagged<Value> and Register are whole-word layout twins.
        unsafe {
            core::ptr::copy_nonoverlapping(
                values.as_ptr().cast::<Register>(),
                self.slots_ptr().add(dst),
                values.len(),
            );
        }
    }

    #[inline(always)]
    fn write_raw(&self, dst: usize, values: &[Value]) {
        for (index, value) in values.iter().enumerate() {
            // Safety: Tagged<Value> and Register are whole-word layout
            // twins; the destination is reserved frame space.
            unsafe {
                self.slot_unchecked(dst + index)
                    .store(Tagged::<Value>::from_value_unchecked(*value));
            }
        }
    }

    #[inline(always)]
    fn copy_params(&self, dst: usize, src: core::ptr::NonNull<Value>, count: usize) {
        unsafe {
            core::ptr::copy(
                src.as_ptr().cast::<Register>(),
                self.slots_ptr().add(dst),
                count,
            );
        }
    }

    #[inline(always)]
    fn args_at(&self, src: usize, count: usize) -> Args {
        // Safety: derived from this stack's own rooted arena.
        unsafe {
            Args {
                ptr: core::ptr::NonNull::new(
                    (self.slots_ptr() as *const Value).add(src) as *mut Value
                )
                .unwrap_unchecked(),
                count,
                #[cfg(debug_assertions)]
                stamp: Some(self.stamp()),
            }
        }
    }

    /// Stage `[receiver, window...]` at the incoming top (construct
    /// pushes and runtime constructors).
    #[inline]
    pub fn stage_construct(
        &self,
        heap: &Heap,
        caller_base: usize,
        receiver: Tagged<'_, Value>,
        base: i32,
        count: usize,
    ) -> Option<Args> {
        let staged = self.stage_construct_args(heap, caller_base, base, count)?;
        staged.set_staged(0, receiver);
        Some(staged)
    }

    /// Reserve the construct window and copy the arguments, leaving the
    /// receiver slot for the caller. The window sits above `top`, so the
    /// caller must fill it and push the frame (or reset `top`) before the
    /// next collection.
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

    /// Reserve `[receiver, window...]` above `top` without reading the
    /// caller's argument window, so a stack grow cannot invalidate a raw
    /// register view the caller still holds.
    #[inline]
    pub fn reserve_construct(&self, heap: &Heap, count: usize) -> Option<Args> {
        let dst = self.top();
        if dst + 1 + count > self.capacity() && !self.grow(heap, dst + 1 + count) {
            return None;
        }
        Some(self.args_at(dst, 1 + count))
    }

    /// Copy the caller's argument window into the receiver slot's tail.
    #[inline]
    pub fn copy_construct_args(&self, staged: Args, caller_base: usize, base: i32, count: usize) {
        if count > 0 {
            let src = Self::slot_of(caller_base, base - count as i32 + 1);
            let args = self.args_at(src, count);
            args.check();
            // Safety: both windows cover reserved stack slots; the
            // destination tail has room for `count` words.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    args.ptr.as_ptr(),
                    staged.ptr.as_ptr().add(1),
                    count,
                )
            };
        }
    }

    /// Stage an external slice at the incoming top (execution entry).
    #[inline]
    pub fn stage_slice(&self, heap: &Heap, values: &[Tagged<'_, Value>]) -> Option<Args> {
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

    /// A handle over a caller register slot: rooted by the live frame
    /// for the borrow.
    #[inline]
    pub fn reg_handle<'s>(&'s self, base: usize, i: i32) -> Handle<'s, Value> {
        let slot = self.slot_unchecked(Self::slot_of(base, i));
        // Safety: Register and Value are whole-word layout twins; the
        // slot is a rooted, GC-visited word for `'s`.
        unsafe {
            let word: &Value = &*(slot as *const Register).cast::<Value>();
            Handle::from_location_stamped(core::ptr::NonNull::from(word), Some(self.stamp()))
        }
    }

    /// The caller's call window `[base-count+1 .. base]` as an [`Args`].
    #[inline]
    pub fn window(&self, caller_base: usize, base: i32, count: usize) -> Args {
        self.args_at(Self::slot_of(caller_base, base - count as i32 + 1), count)
    }

    /// A rooted slice view over an argument window (the proxy/embedder
    /// boundary).
    #[inline]
    pub fn slice(&self, args: Args) -> HandleSlice<'_> {
        if args.count == 0 {
            return HandleSlice::EMPTY;
        }
        args.check();
        // Safety: `args` covers rooted arena slots for the borrow.
        unsafe {
            HandleSlice::from_stack(
                core::slice::from_raw_parts(args.ptr.as_ptr(), args.count),
                self,
            )
        }
    }

    /// The `top` the stack needs for `args` to sit inside the rooted
    /// region; `None` when it already does (a window inside a frame).
    #[inline]
    pub fn rooting_top(&self, args: Args) -> Option<usize> {
        if args.count == 0 {
            return None;
        }
        args.check();
        let base = self.slots_ptr() as usize;
        let end = args.ptr.as_ptr() as usize + args.count * core::mem::size_of::<Value>();
        let needed = (end - base) / core::mem::size_of::<Register>();
        (needed > self.top()).then_some(needed)
    }

    #[inline(always)]
    pub fn pop_frame(&self, base: usize) -> FrameMeta {
        let header = self.frame_header(base);
        self.set_top(base - HEADER_SLOTS - header.regcount());
        let (caller, pc, handler_pc) = header.saved();
        // the caller's own header carries its register count: no saved
        // copy rides in this frame
        FrameMeta {
            base: caller,
            pc,
            register_count: self.regcount(caller),
            handler_pc,
        }
    }

    #[allow(clippy::too_many_arguments)]
    #[inline(always)]
    fn init_frame_header(
        &self,
        heap: &Heap,
        anchor: usize,
        callee: &Callee<'_>,
        new_target: Tagged<'_, Value>,
        argc: usize,
        caller: FrameMeta,
        register_count: usize,
    ) -> FrameMeta {
        let info = callee.info;
        let code = info.code(heap).expect("bytecode frame requires Code");
        let constants = info.constants.get(heap);
        let feedback = info
            .feedback
            .get(heap)
            .map_or_else(|| heap.known().the_hole.get(heap).erase(), |v| v.erase());
        let smi = |v: usize| Smi::new(v as i64).into_tagged();
        // Safety: every header word is a Smi or a strong value; the header
        // region is initialized arena space reserved by `push_frame_with`.
        let header = unsafe {
            FrameHeader {
                regcount: Register::from_value(smi(register_count)),
                saved_handler_pc: Register::from_value(smi(caller.handler_pc)),
                saved_pc: Register::from_value(smi(caller.pc)),
                saved_base: Register::from_value(smi(caller.base)),
                feedback: Register::from_value(feedback),
                constants: Register::from_value(constants.erase()),
                code: Register::from_value(code.erase()),
                new_target: Register::from_value(new_target),
                context: Register::from_value(callee.context),
                argc: Register::from_value(smi(argc)),
                callable: Register::from_value(callee.callable),
            }
        };
        // Safety: one contiguous write over the reserved header slots.
        unsafe { self.frame_header_ptr(anchor).write(header) };
        FrameMeta {
            base: anchor,
            pc: 0,
            register_count,
            handler_pc: 0,
        }
    }
}

impl EdgeVisitable for Stack {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        visitor.visit(self.undefined.as_raw());
        // Safety: slots below `top` are initialized (frame pushes fill
        // the reserved region before advancing `top`).
        let slots = unsafe { &*self.slots.get() };
        for slot in &slots[..self.top()] {
            visitor.visit(slot.as_raw());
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
    pub register_count: usize,
    /// Pc used for exception handler lookup when unwinding
    pub handler_pc: usize,
}

impl FrameMeta {
    /// The bootstrap caller of an execution's initial frame: no state is
    /// ever resumed from it (returning past the anchor escapes).
    pub const ROOT: FrameMeta = FrameMeta {
        base: 0,
        pc: 0,
        register_count: 0,
        handler_pc: 0,
    };
}
