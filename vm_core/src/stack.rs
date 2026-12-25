use crate::{
    CallableInfoObject, Code, ContextObject, Dynamic, EdgeVisitable, FeedbackVector, FixedArray,
    Handle, HandleSlice, Heap, HeapRef, Register, Smi, Value, Visitor,
};
use core::cell::{Cell, UnsafeCell};
use core::ptr::NonNull;

/// Starting slot capacity of a task's interpreter stack.
pub const INITIAL_STACK_SLOTS: usize = 64;

/// Maximum slot capacity of a task's interpreter stack.
pub const MAX_STACK_SLOTS: usize = 16 * 1024;

/// Native stack budget above the outermost `execute` (for a 2 MiB thread stack).
pub const RUST_STACK_BUDGET: usize = 1 << 20;

/// Header slots between the register file and parameters.
pub const HEADER_SLOTS: usize = 8;

const _: () = assert!(
    -bytecode::REGISTER_FILE_START as usize == HEADER_SLOTS + 1,
    "the bytecode register file start must sit directly below the header"
);

#[derive(Clone, Copy)]
pub struct Callee<'h> {
    pub callable: Value<'h>,
    pub info: HeapRef<'h, CallableInfoObject>,
    pub context: HeapRef<'h, ContextObject>,
    pub code: HeapRef<'h, Code>,
}

/// Debug generation stamp guarding views into a moving stack buffer.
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

#[cfg(not(debug_assertions))]
#[derive(Clone, Copy)]
pub struct StackStamp;

#[cfg(not(debug_assertions))]
impl StackStamp {
    #[allow(dead_code)]
    #[inline(always)]
    pub fn check(self) {}
}

/// Call argument window; missing args read as `undefined`, actual count is `len()`.
#[derive(Copy, Clone)]
pub struct Args {
    ptr: NonNull<Register>,
    count: usize,
    #[cfg(debug_assertions)]
    stamp: Option<StackStamp>,
}

impl Args {
    pub const EMPTY: Args = Args {
        ptr: NonNull::dangling(),
        count: 0,
        #[cfg(debug_assertions)]
        stamp: None,
    };

    /// # Safety
    /// `ptr` must point to `count` rooted `Register` slots.
    #[inline(always)]
    pub unsafe fn from_raw(ptr: NonNull<Register>, count: usize) -> Self {
        debug_assert!(ptr.as_ptr().align_offset(core::mem::align_of::<Register>()) == 0);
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
    fn as_slice(&self) -> &[Register] {
        self.check();
        // Safety: `ptr` points to `count` valid rooted `Register` slots.
        unsafe { core::slice::from_raw_parts(self.ptr.as_ptr(), self.count) }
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
    pub fn copy_to(&self, dst: &[Register]) {
        debug_assert_eq!(dst.len(), self.count);
        for (d, s) in dst.iter().zip(self.as_slice()) {
            d.copy_from(s);
        }
    }

    #[inline(always)]
    pub fn get<'h>(&self, heap: &'h Heap, i: usize) -> Value<'h> {
        match self.as_slice().get(i) {
            Some(slot) => slot.get(heap),
            None => heap.known().undefined.get(heap).erase(),
        }
    }

    #[inline(always)]
    pub fn get_handle<'s>(&'s self, heap: &Heap, i: usize) -> Handle<'s, Dynamic> {
        match self.as_slice().get(i) {
            Some(slot) => {
                // Safety: `slot` is rooted for `'s` (guarded by `stamp`).
                unsafe { Handle::from_location_stamped(NonNull::from(slot), self.handle_stamp()) }
            }
            None => unsafe { heap.known().undefined.root_handle().erase() },
        }
    }

    #[inline]
    pub fn set_staged(&self, i: usize, value: Value<'_>) {
        self.as_slice()[i].store(value);
    }

    #[inline]
    pub fn slice_from(&self, n: usize) -> Args {
        let Some(rest) = self.as_slice().get(n..) else {
            return Args::EMPTY;
        };
        if rest.is_empty() {
            return Args::EMPTY;
        }
        Args {
            ptr: NonNull::from(&rest[0]),
            count: rest.len(),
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
/// `regcount (16) | saved_base (16) | argc (16) | instr_size (6) | special_return (1) | is_signal (1)`.
const META_MASK_16: u64 = 0xffff;
const META_SAVED_BASE_SHIFT: u32 = 16;
const META_ARGC_SHIFT: u32 = 32;
const META_INSTR_SIZE_SHIFT: u32 = 48;
const META_INSTR_SIZE_MASK: u64 = 0x3f;
const META_SPECIAL_RETURN_BIT: u64 = 1 << 54;
const META_IS_SIGNAL_BIT: u64 = 1 << 55;

/// Fixed frame header at `[anchor - HEADER_SLOTS..anchor]` (`callable` at `anchor - 1`).
#[repr(C)]
pub struct FrameHeader {
    meta: Register<Smi>,
    saved_pc: Register<Smi>,
    feedback: Register<Option<FeedbackVector>>,
    code: Register<Code>,
    info: Register<CallableInfoObject>,
    new_target: Register<Dynamic>,
    context: Register<ContextObject>,
    callable: Register<Dynamic>,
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
                META_SPECIAL_RETURN_BIT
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
        self.meta_bits() & (META_SPECIAL_RETURN_BIT | META_IS_SIGNAL_BIT) == META_SPECIAL_RETURN_BIT
    }

    #[inline(always)]
    pub fn is_signal(&self) -> bool {
        self.meta_bits() & META_IS_SIGNAL_BIT != 0
    }

    #[inline(always)]
    pub fn mark_signal_frame(&self) {
        let smi =
            Smi::new((self.meta_bits() | META_SPECIAL_RETURN_BIT | META_IS_SIGNAL_BIT) as i64);
        self.meta.as_cell().set(smi.into_value().raw().to_bits());
    }

    #[inline(always)]
    pub fn new_target<'h>(&self, heap: &'h Heap) -> Value<'h> {
        self.new_target.get(heap)
    }

    #[inline(always)]
    pub fn info<'h>(&self, heap: &'h Heap) -> HeapRef<'h, CallableInfoObject> {
        self.info.get(heap)
    }

    #[inline(always)]
    pub fn callable<'h>(&self, heap: &'h Heap) -> Value<'h> {
        self.callable.get(heap)
    }

    #[inline(always)]
    pub fn context<'h>(&self, heap: &'h Heap) -> HeapRef<'h, ContextObject> {
        self.context.get(heap)
    }

    #[inline(always)]
    pub fn set_context(&self, context: HeapRef<'_, ContextObject>) {
        self.context.set_object(context);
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
    pub fn code<'h>(&self, heap: &'h Heap) -> HeapRef<'h, Code> {
        self.code.get(heap)
    }

    #[inline(always)]
    pub fn constants<'h>(&self, heap: &'h Heap) -> HeapRef<'h, FixedArray> {
        self.info.get(heap).constants.get(heap)
    }

    #[inline(always)]
    pub fn feedback<'h>(&self, heap: &'h Heap) -> Option<HeapRef<'h, FeedbackVector>> {
        self.feedback.get(heap)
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
    /// `(regcount, saved_base, raw_pc, is_special)` where `is_special` is true
    /// for construct frames and live signal-handler frames.
    #[inline(always)]
    pub fn return_info(&self) -> (usize, usize, i64, bool) {
        let meta = self.meta_bits();
        let raw_pc = self.saved_pc.read_smi().value();
        let regcount = (meta & META_MASK_16) as usize;
        let saved_base = ((meta >> META_SAVED_BASE_SHIFT) & META_MASK_16) as usize;
        let is_special = meta & META_SPECIAL_RETURN_BIT != 0;
        (regcount, saved_base, raw_pc, is_special)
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

    #[inline(always)]
    fn write_to(&self, slots: &[Register], anchor: usize) {
        match self {
            Params::Window(args) => {
                args.check();
                if args.count > 0 {
                    debug_assert!(anchor + args.count <= slots.len());
                    // Safety: `core::ptr::copy` handles overlapping staged windows; bounds checked above.
                    unsafe {
                        core::ptr::copy(
                            args.ptr.as_ptr(),
                            slots.as_ptr().add(anchor) as *mut Register,
                            args.count,
                        );
                    }
                }
            }
            Params::Values(values) => {
                debug_assert!(anchor + values.len() <= slots.len());
                // Safety: caller verified `anchor + values.len() <= slots.len()`.
                let dst = unsafe { slots.get_unchecked(anchor..anchor + values.len()) };
                for (slot, &value) in dst.iter().zip(*values) {
                    slot.store(value);
                }
            }
        }
    }
}

/// Frame layout around `base`:
/// - `base - HEADER_SLOTS - rc .. base - HEADER_SLOTS`: locals (`r_i` at `-(HEADER_SLOTS + 1) - i`)
/// - `base - HEADER_SLOTS .. base`: `FrameHeader`
/// - `base + 0 .. base + padded`: receiver (`+0`) and parameters (`+j`), padded with `undefined`
pub struct Stack {
    slots: UnsafeCell<Vec<Register>>,
    top: Cell<usize>,
    #[cfg(debug_assertions)]
    generation: Cell<u64>,
    undefined: Register,
}

impl Stack {
    /// # Safety
    /// Caller must ensure `visit_edges` runs on every GC while this `Stack` is live.
    pub unsafe fn new(undefined: Value<'_>) -> Self {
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

    #[inline(always)]
    fn slots(&self) -> &[Register] {
        // Safety: `grow`/`shrink` never run while a `&[Register]` slice is live.
        unsafe { &*self.slots.get() }
    }

    fn capacity(&self) -> usize {
        self.slots().len()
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

    /// Release spare capacity when a task parks.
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
        // Safety: called only when parked with no live slot references.
        let slots = unsafe { &mut *self.slots.get() };
        slots.truncate(top);
        slots.resize_with(next, || unsafe { Register::from_value(undefined) });
        slots.shrink_to_fit();
        #[cfg(debug_assertions)]
        self.generation.set(self.generation.get() + 1);
    }

    #[inline(always)]
    pub fn slot_unchecked(&self, index: usize) -> &Register {
        let slots = self.slots();
        debug_assert!(index < slots.len());
        // Safety: caller guarantees `index < capacity`.
        unsafe { slots.get_unchecked(index) }
    }

    #[inline(always)]
    pub fn slots_ptr(&self) -> *mut Register {
        self.slots().as_ptr() as *mut Register
    }

    #[inline(always)]
    pub fn frame_header(&self, base: usize) -> &FrameHeader {
        debug_assert!(base >= HEADER_SLOTS);
        // Safety: `base` anchors a live frame whose header occupies `[base - HEADER_SLOTS..base]`.
        unsafe {
            &*self
                .slots()
                .as_ptr()
                .add(base - HEADER_SLOTS)
                .cast::<FrameHeader>()
        }
    }

    /// Rooted handle to the frame's feedback vector slot.
    pub fn feedback_handle<'s>(
        &'s self,
        _heap: &Heap,
        base: usize,
    ) -> Option<Handle<'s, FeedbackVector>> {
        let header = self.frame_header(base);
        if !header.feedback.raw().is_strong_ptr() {
            return None;
        }
        let location = NonNull::from(&header.feedback).cast::<Register>();
        Some(unsafe { Handle::from_location_stamped(location, Some(self.stamp())) })
    }

    pub fn callable<'h>(&self, heap: &'h Heap, base: usize) -> Value<'h> {
        self.frame_header(base).callable(heap)
    }

    pub fn super_constructor<'h>(&self, heap: &'h Heap, base: usize) -> Option<Value<'h>> {
        let proto = self
            .frame_header(base)
            .callable(heap)
            .as_object(heap)?
            .map(heap)
            .prototype
            .get(heap);
        let proto_obj = proto.as_heap_object()?;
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
        let anchor = low + register_count + HEADER_SLOTS;
        let needed = anchor + count;
        let slots = self.slots();
        if needed > slots.len() {
            return None;
        }
        Params::Values(values).write_to(slots, anchor);
        // Safety: `low + register_count < anchor <= needed <= slots.len()`.
        for slot in unsafe { slots.get_unchecked(low..low + register_count) } {
            slot.store(undefined);
        }
        self.set_top(needed);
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
        // Safety: `anchor <= needed <= slots.len()`.
        Some((frame, unsafe {
            slots.as_ptr().add(anchor) as *mut Register
        }))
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
        let anchor = low + register_count + HEADER_SLOTS;
        let needed = anchor + padded;
        let slots = self.slots();
        if needed > slots.len() {
            return self.push_frame_grow(heap, caller, callee, new_target, params, cross_runtime);
        }
        params.write_to(slots, anchor);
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
        slots: &[Register],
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
        debug_assert!(anchor + padded <= slots.len() && low + register_count <= anchor);
        // Safety: caller verified `anchor + padded <= slots.len()` and `low + register_count <= anchor`.
        unsafe {
            for slot in slots.get_unchecked(anchor + count..anchor + padded) {
                slot.store(undefined);
            }
            for slot in slots.get_unchecked(low..low + register_count) {
                slot.store(undefined);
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
        slots: &[Register],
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
            Smi::new(!(caller.pc as i64))
        } else {
            Smi::new(caller.pc as i64)
        };
        let meta = FrameHeader::pack_meta(
            register_count,
            caller.base,
            count,
            caller.instr_size as usize,
            is_construct,
        );
        let header = unsafe {
            FrameHeader {
                meta: Register::new_smi(meta),
                saved_pc: Register::new_smi(saved_pc),
                feedback: Register::new(heap, callee.info.feedback(heap)),
                code: Register::new_object(callee.code),
                info: Register::new_object(callee.info),
                new_target: Register::from_value(new_target),
                context: Register::new_object(callee.context),
                callable: Register::from_value(callee.callable),
            }
        };
        debug_assert!(anchor >= HEADER_SLOTS && anchor <= slots.len());
        // Safety: `[anchor - HEADER_SLOTS..anchor]` is in bounds of `slots`.
        unsafe {
            (slots.as_ptr().add(anchor - HEADER_SLOTS) as *mut FrameHeader).write(header);
        }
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
        let anchor = low + register_count + HEADER_SLOTS;
        let needed = anchor + padded;
        // Record stack-relative index before `grow` reallocates `self.slots`.
        let in_stack = match params {
            Params::Window(args) if args.count > 0 => {
                args.check();
                let slots = self.slots();
                let base = slots.as_ptr().addr();
                let end = base + slots.len() * core::mem::size_of::<Register>();
                let ptr = args.ptr.as_ptr().addr();
                (base..end)
                    .contains(&ptr)
                    .then(|| (ptr - base) / core::mem::size_of::<Register>())
            }
            _ => None,
        };
        if !self.grow(heap, needed) {
            return None;
        }
        let params = match in_stack {
            Some(src_idx) => Params::Window(self.args_at(src_idx, count)),
            None => params,
        };
        let slots = self.slots();
        params.write_to(slots, anchor);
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

    #[inline(always)]
    fn write_params(&self, dst: usize, values: &[Value<'_>]) {
        let slots = self.slots();
        debug_assert!(dst + values.len() <= slots.len());
        // Safety: caller verified `dst + values.len() <= slots.len()`.
        let target = unsafe { slots.get_unchecked(dst..dst + values.len()) };
        for (slot, &value) in target.iter().zip(values) {
            slot.store(value);
        }
    }

    #[inline(always)]
    fn args_at(&self, src: usize, count: usize) -> Args {
        if count == 0 {
            return Args::EMPTY;
        }
        let slots = self.slots();
        debug_assert!(src + count <= slots.len());
        // Safety: caller verified `src + count <= slots.len()`.
        let slot = unsafe { slots.get_unchecked(src) };
        Args {
            ptr: NonNull::from(slot),
            count,
            #[cfg(debug_assertions)]
            stamp: Some(self.stamp()),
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
            let src_idx = Self::slot_of(caller_base, base - count as i32 + 1);
            let src = &self.slots()[src_idx..src_idx + count];
            let dst = &staged.as_slice()[1..1 + count];
            for (d, s) in dst.iter().zip(src) {
                d.copy_from(s);
            }
        }
    }

    #[inline]
    pub fn stage_slice(&self, heap: &Heap, values: &[Value<'_>]) -> Option<Args> {
        let dst = self.top();
        if dst + values.len() > self.capacity() && !self.grow(heap, dst + values.len()) {
            return None;
        }
        self.write_params(dst, values);
        Some(self.args_at(dst, values.len()))
    }

    #[inline]
    pub fn reg_handle<'s>(&'s self, base: usize, i: i32) -> Handle<'s, Dynamic> {
        let slot = self.slot_unchecked(Self::slot_of(base, i));
        // Safety: `slot` is rooted on `self` (guarded by `stamp`).
        unsafe { Handle::from_location_stamped(NonNull::from(slot), Some(self.stamp())) }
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
        // Safety: `args` points to `args.count` rooted stack slots valid for `self`'s borrow.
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
        let end = args.ptr.as_ptr() as usize + args.count * core::mem::size_of::<Register>();
        let needed = (end - base) / core::mem::size_of::<Register>();
        (needed > self.top()).then_some(needed)
    }

    #[inline(always)]
    pub fn pop_top(&self, base: usize, regcount: usize) {
        self.set_top(base - HEADER_SLOTS - regcount);
    }

    /// Pop the frame; `raw_pc < 0` marks a cross-runtime return (`!raw_pc` is the pc).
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
    pub base: usize,
    pub pc: usize,
    pub instr_size: u8,
}

impl FrameMeta {
    /// Sentinel caller for the entry frame.
    pub const ROOT: FrameMeta = FrameMeta {
        base: 0,
        pc: 0,
        instr_size: 0,
    };

    #[inline(always)]
    pub fn handler_pc(self) -> usize {
        self.pc.saturating_sub(self.instr_size as usize)
    }
}
