//! The per-execution interpreter context shared by the interpreter
//! implementations. Hot accessors are `#[inline(always)]` so they
//! keep inlining into interpreter crates across the crate boundary;
//! raise paths stay cold and out of line.

#[cfg(feature = "jit")]
use crate::JitEntry;
#[cfg(debug_assertions)]
use crate::stack::StackStamp;
use crate::{
    Args, CallInfo, Code, Dynamic, Errors, FeedbackVector, FixedArray, Handle, HeapRef, HostCtx,
    LanguageMode, NativeIndex, RawValue, Realm, Result, RuntimeId, STRONG_PTR, ThreadState, Thrown,
    VM, Value, VmError, Word, api::ErasedRuntimeState, heap::Heap, heap::Register,
    stack::FrameHeader, stack::FrameMeta, stack::HEADER_SLOTS, stack::Stack,
};
use bytecode::Opcode;
use core::cell::Cell;
#[cfg(feature = "jit")]
use core::ptr::NonNull;

/// Loop back-edge ticks between safepoint polls.
pub const SAFEPOINT_INTERVAL: u32 = 1 << 12;

/// The frame's register window: signed indices are anchor-relative
/// slot offsets (negative = locals below the frame header, positive =
/// parameters above it, receiver = 0).
#[derive(Clone, Copy)]
pub struct Regs {
    ptr: *mut Register,
    #[cfg(debug_assertions)]
    stamp: Option<StackStamp>,
}

impl Regs {
    /// A stamped window over `base` on `stack` (debug builds reject use
    /// after the buffer moved).
    #[inline(always)]
    pub fn on_stack(stack: &Stack, base: usize) -> Regs {
        #[cfg(debug_assertions)]
        {
            Regs {
                // Safety: `base` is a live frame anchor.
                ptr: unsafe { stack.slots_ptr().add(base) },
                stamp: Some(stack.stamp()),
            }
        }
        #[cfg(not(debug_assertions))]
        {
            Regs {
                // Safety: `base` is a live frame anchor.
                ptr: unsafe { stack.slots_ptr().add(base) },
            }
        }
    }

    #[inline(always)]
    pub unsafe fn from_ptr(stack: &Stack, ptr: *mut Register) -> Regs {
        #[cfg(debug_assertions)]
        {
            Regs {
                ptr,
                stamp: Some(stack.stamp()),
            }
        }
        #[cfg(not(debug_assertions))]
        {
            let _ = stack;
            Regs { ptr }
        }
    }

    /// Whether this window points into a retired stack buffer.
    #[inline(always)]
    pub fn is_stale(self, ctx: &Ctx<'_>) -> bool {
        self.ptr != ctx.regs().ptr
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
    pub fn get<'h>(&self, i: i32, heap: &'h Heap) -> Value<'h> {
        self.check();
        let _ = heap;
        unsafe { Value::from_raw_unchecked((*self.ptr.offset(i as isize)).raw()) }
    }

    #[inline(always)]
    pub fn set(&self, i: i32, v: Value<'_>) {
        self.check();
        unsafe {
            (*self.ptr.offset(i as isize)).store(v);
        }
    }

    #[inline(always)]
    pub fn frame_header(&self) -> &FrameHeader {
        self.check();
        // Safety: `self.ptr` anchors a live frame whose header sits directly below it.
        unsafe { &*(self.ptr.sub(HEADER_SLOTS) as *const FrameHeader) }
    }
}

/// A const-stride operand cursor over one instruction's operand stream.
/// `STRIDE` is 1 for narrow instructions and 2 for `Wide`-prefixed ones;
/// for wide instructions `ip` points at the `Wide` prefix.
pub struct Ops<const STRIDE: usize> {
    ip: *const u8,
    #[cfg(debug_assertions)]
    op: Opcode,
}

impl<const STRIDE: usize> Ops<STRIDE> {
    /// # Safety
    /// `ip` points at an instruction of the executing frame's bytecode, and
    /// stays valid for the lifetime of the returned `Ops`.
    #[inline(always)]
    pub unsafe fn new(ip: *const u8, op: Opcode) -> Ops<STRIDE> {
        debug_assert_eq!(
            if STRIDE == 2 {
                unsafe { *ip.add(1) }
            } else {
                unsafe { *ip }
            },
            op as u8,
            "handler dispatched for the wrong opcode",
        );
        Ops {
            ip,
            #[cfg(debug_assertions)]
            op,
        }
    }

    #[inline(always)]
    pub fn signed<const I: usize>(&self) -> i32 {
        #[cfg(debug_assertions)]
        debug_assert!(
            I < self.op.operands().len() && self.op.operands()[I].is_signed(),
            "operand {I} of {:?} is not a signed operand",
            self.op
        );
        let off = base::<STRIDE>() + I * STRIDE;
        unsafe {
            if STRIDE == 1 {
                *self.ip.add(off) as i8 as i32
            } else {
                i16::from_le_bytes([*self.ip.add(off), *self.ip.add(off + 1)]) as i32
            }
        }
    }

    #[inline(always)]
    pub fn unsigned<const I: usize>(&self) -> usize {
        #[cfg(debug_assertions)]
        debug_assert!(
            I < self.op.operands().len() && !self.op.operands()[I].is_signed(),
            "operand {I} of {:?} is not an unsigned operand",
            self.op
        );
        let off = base::<STRIDE>() + I * STRIDE;
        unsafe {
            if STRIDE == 1 {
                *self.ip.add(off) as usize
            } else {
                u16::from_le_bytes([*self.ip.add(off), *self.ip.add(off + 1)]) as usize
            }
        }
    }
}

#[inline(always)]
pub const fn base<const STRIDE: usize>() -> usize {
    if STRIDE == 2 { 2 } else { 1 }
}

/// The interpreter accumulator carried through dispatch.
#[derive(Clone, Copy)]
pub struct Acc(RawValue);

impl Acc {
    pub const EXCEPTION: Self = Acc(RawValue::from_bits(STRONG_PTR));

    #[inline(always)]
    pub const fn is_exception(self) -> bool {
        self.0.to_bits() == STRONG_PTR
    }

    #[inline(always)]
    pub fn set(v: Value<'_>) -> Self {
        Acc(v.raw())
    }

    #[inline(always)]
    pub fn from_result(res: Result<Value<'_>>) -> Self {
        match res {
            Ok(v) => Acc::set(v),
            Err(Thrown) => Self::EXCEPTION,
        }
    }

    #[inline(always)]
    pub fn from_smi_bits(bits: i64) -> Self {
        Acc(RawValue::from_bits(bits as Word))
    }

    #[inline(always)]
    pub fn get<'h>(self, _heap: &'h Heap) -> Value<'h> {
        debug_assert!(!self.is_exception(), "Acc::EXCEPTION is not a heap value");
        unsafe { Value::from_raw_unchecked(self.0) }
    }
}

#[inline(always)]
fn frame_runtime_id(state: &ThreadState, heap: &Heap, base: usize) -> RuntimeId {
    state.stack().frame_header(base).code(heap).runtime()
}

#[cfg(feature = "jit")]
#[inline(always)]
fn frame_jit_entry(state: &ThreadState, heap: &Heap, base: usize) -> Option<NonNull<JitEntry>> {
    let header = state.stack().frame_header(base);
    header.callable(heap).callable_info(heap)?.jit_entry()
}

pub struct Ctx<'s> {
    vm: &'s VM,
    state: &'s ThreadState,
    heap: &'s mut Heap,
    /// Anchor of the frame `execute` entered
    base_anchor: usize,
    /// Data pointer of the current frame's bytecode (`ip - code`)
    code: Cell<*const u8>,
    safepoints: Cell<u32>,
    /// Faulting pc of the last match-loop throw. The match loop signals
    /// throws with a sentinel successor pointer; the pc rides here so
    /// the per-instruction dispatch path stays two pointer compares.
    throw_pc: Cell<usize>,
    /// Resume pc of a cold handler that moved the stack, or `usize::MAX`.
    reload_pc: Cell<usize>,
    /// The executing frame's runtime and its resolved state: re-resolved on
    /// a frame switch only when the runtime changes, so the native path is
    /// one load with no branch.
    runtime: Cell<(RuntimeId, &'s dyn ErasedRuntimeState)>,
    /// Cached realm of `runtime`; updated only on an explicit runtime swap.
    realm: Cell<Option<&'s Realm>>,
}

impl<'s> Ctx<'s> {
    #[inline(always)]
    pub fn new(vm: &'s VM, state: &'s ThreadState, heap: &'s mut Heap, base_anchor: usize) -> Self {
        let code = state.stack().frame_header(base_anchor).code(heap).as_ptr();
        let runtime_id = frame_runtime_id(state, heap, base_anchor);
        let runtime = vm.runtime_by_id(runtime_id);
        let realm = runtime.realm();
        Ctx {
            vm,
            state,
            heap,
            base_anchor,
            code: Cell::new(code),
            safepoints: Cell::new(SAFEPOINT_INTERVAL),
            throw_pc: Cell::new(0),
            reload_pc: Cell::new(usize::MAX),
            runtime: Cell::new((runtime_id, runtime)),
            realm: Cell::new(realm),
        }
    }

    #[inline(always)]
    pub fn runtime_id(&self) -> RuntimeId {
        self.runtime.get().0
    }

    /// The runtime whose bytecode is executing.
    #[inline(always)]
    pub fn runtime(&self) -> &'s dyn ErasedRuntimeState {
        self.runtime.get().1
    }

    /// The executing realm, when the current runtime owns one.
    #[inline(always)]
    pub fn realm(&self) -> Option<&'s Realm> {
        self.realm.get()
    }

    #[inline(always)]
    pub fn heap(&self) -> &Heap {
        self.heap
    }

    #[inline(always)]
    pub fn heap_mut(&mut self) -> &mut Heap {
        self.heap
    }

    #[inline(always)]
    pub fn vm(&self) -> &'s VM {
        self.vm
    }

    #[inline(always)]
    pub fn state(&self) -> &'s ThreadState {
        self.state
    }

    #[inline(always)]
    pub fn stack(&self) -> &'s Stack {
        self.state.stack()
    }

    #[inline(always)]
    pub fn frame_base(&self) -> usize {
        self.state.frame_base()
    }

    #[cfg(feature = "jit")]
    #[inline]
    pub fn jit_entry(&self) -> Option<NonNull<JitEntry>> {
        frame_jit_entry(self.state, self.heap, self.state.frame_base())
    }

    #[inline(always)]
    pub fn base_anchor(&self) -> usize {
        self.base_anchor
    }

    /// Explicit cross-language runtime swap (cold path only).
    #[cold]
    #[inline(never)]
    pub fn swap_runtime(&self, id: RuntimeId) {
        let runtime = self.vm.runtime_by_id(id);
        self.runtime.set((id, runtime));
        self.realm.set(runtime.realm());
    }

    #[inline(always)]
    fn set_frame_runtime(&self, id: RuntimeId) {
        if self.runtime.get().0 != id {
            self.swap_runtime(id);
        }
    }

    /// Switch the current frame (after a push, pop, or unwind).
    #[inline(always)]
    pub fn set_frame_base(&self, base: usize) {
        self.state.set_frame_base(base);
        self.set_frame_runtime(frame_runtime_id(self.state, self.heap(), base));
    }

    /// The current frame's pc origin (one load; the header chain runs
    /// only at the refresh edges).
    #[inline(always)]
    pub fn code_ptr(&self) -> *const u8 {
        self.code.get()
    }

    /// Reload the pc origin from the current frame's header — after a
    /// point that may have collected and moved the bytecode.
    #[inline(always)]
    pub fn reload_code(&self) {
        let state = self.state;
        let code = state
            .stack()
            .frame_header(state.frame_base())
            .code(self.heap());
        self.code.set(code.as_ptr());
    }

    /// Switch to the frame at `base` (resume/unwind).
    #[inline(always)]
    pub fn switch_frame(&self, base: usize) {
        let (_, _, code) = self.switch_frame_return_raw(base);
        self.set_frame_runtime(code.as_ref().runtime());
    }

    /// Switch to the caller frame at `base` without checking cross-runtime
    /// state; returns `(code_ptr, regs, code)` so leaf return handlers can
    /// tail-call cross-runtime swap only when `raw_pc < 0`.
    #[inline(always)]
    pub fn switch_frame_return_raw(&self, base: usize) -> (*const u8, Regs, HeapRef<'_, Code>) {
        let state = self.state;
        let regs = Regs::on_stack(state.stack(), base);
        let code = regs.frame_header().code(self.heap());
        let code_ptr = code.as_ptr();
        state.set_frame_base(base);
        self.code.set(code_ptr);
        (code_ptr, regs, code)
    }

    /// Return to the caller frame at `base`, swapping runtime only when the
    /// popped frame recorded a cross-language boundary.
    #[inline(always)]
    pub fn switch_frame_return(&self, base: usize, crossed: bool) -> (*const u8, Regs) {
        let (code_ptr, regs, code) = self.switch_frame_return_raw(base);
        if crossed {
            self.swap_runtime(code.as_ref().runtime());
        } else {
            debug_assert_eq!(code.as_ref().runtime(), self.runtime.get().0);
        }
        (code_ptr, regs)
    }

    /// Switch to a freshly pushed same-language frame using its already-computed
    /// anchor pointer (avoids reloading `state` and `slots_ptr`).
    #[inline(always)]
    pub fn switch_frame_same_runtime_ptr(
        &self,
        base: usize,
        anchor_ptr: *mut Register,
        code: *const u8,
    ) -> Regs {
        let state = self.state;
        state.set_frame_base(base);
        self.code.set(code);
        unsafe { Regs::from_ptr(state.stack(), anchor_ptr) }
    }

    /// Switch to a freshly pushed same-language frame and return its `Regs`.
    #[inline(always)]
    pub fn switch_frame_same_runtime(&self, base: usize, code: *const u8) -> Regs {
        let state = self.state;
        let regs = Regs::on_stack(state.stack(), base);
        state.set_frame_base(base);
        self.code.set(code);
        regs
    }

    /// Switch to a freshly pushed frame, swapping runtime only when `cross_runtime` is set.
    #[inline(always)]
    pub fn switch_frame_code(
        &self,
        base: usize,
        code: *const u8,
        runtime: RuntimeId,
        cross_runtime: bool,
    ) -> Regs {
        let regs = self.switch_frame_same_runtime(base, code);
        if cross_runtime {
            self.swap_runtime(runtime);
        } else {
            debug_assert_eq!(runtime, self.runtime.get().0);
        }
        regs
    }

    /// The current frame's language mode, read from its callable info.
    /// Only mode-sensitive handlers (delete, store slow paths) call this;
    /// the hot store fast paths never consult it.
    #[inline(always)]
    pub fn language_mode(&self) -> LanguageMode {
        debug_assert!(
            self.state.is_frame_active(),
            "language mode read without an active frame"
        );
        let header = self.state.stack().frame_header(self.state.frame_base());
        let callable = header.callable(self.heap());
        let info = callable
            .callable_info(self.heap())
            .expect("a bytecode frame's callable must have callable info");
        info.mode()
    }

    #[inline(always)]
    pub fn feedback_ref<'h>(&self, heap: &'h Heap) -> Option<HeapRef<'h, FeedbackVector>> {
        self.stack().frame_header(self.frame_base()).feedback(heap)
    }

    pub fn feedback_handle(&self, heap: &Heap) -> Option<Handle<'_, FeedbackVector>> {
        self.stack().feedback_handle(heap, self.frame_base())
    }

    #[inline(always)]
    pub fn constants_ref<'h>(&self, heap: &'h Heap) -> HeapRef<'h, FixedArray> {
        self.stack().frame_header(self.frame_base()).constants(heap)
    }

    /// The current frame's register window, stamped against a move.
    #[inline(always)]
    pub fn regs(&self) -> Regs {
        Regs::on_stack(self.stack(), self.frame_base())
    }

    #[inline(always)]
    pub fn safepoint_tick(&self) -> bool {
        let n = self.safepoints.get();
        if n == 0 {
            self.safepoints.set(SAFEPOINT_INTERVAL);
            true
        } else {
            self.safepoints.set(n - 1);
            false
        }
    }

    /// Record the faulting pc for the match loop's throw sentinel.
    #[inline(always)]
    pub fn set_throw_pc(&self, pc: usize) {
        self.throw_pc.set(pc);
    }

    /// Read the faulting pc recorded by the last throw sentinel.
    #[inline(always)]
    pub fn throw_pc(&self) -> usize {
        self.throw_pc.get()
    }

    /// Ask the dispatch loop to rebase its register window before `pc`.
    /// The request rides the throw sentinel.
    #[inline(always)]
    pub fn request_reload(&self, pc: usize) {
        self.reload_pc.set(pc);
    }

    /// Consume a pending rebase request.
    #[inline(always)]
    pub fn take_reload(&self) -> Option<usize> {
        let pc = self.reload_pc.replace(usize::MAX);
        (pc != usize::MAX).then_some(pc)
    }

    #[inline(always)]
    pub fn caller_meta(&self, pc: usize, instr_size: usize) -> FrameMeta {
        debug_assert!(instr_size <= u8::MAX as usize);
        FrameMeta {
            base: self.frame_base(),
            pc,
            instr_size: instr_size as u8,
        }
    }

    #[inline(always)]
    pub fn call_native(
        &mut self,
        rt: NativeIndex,
        callee_reg: i32,
        window: Args,
    ) -> Result<Value<'_>> {
        let callee = self.stack().reg_handle(self.frame_base(), callee_reg);
        let receiver = window.get_handle(self.heap(), 0);
        self.call_native_inner(
            rt,
            Some(callee),
            receiver,
            window.slice_from(1),
            false,
            window,
        )
    }

    #[inline(always)]
    pub fn call_native_direct(&mut self, rt: NativeIndex, args: Args) -> Result<Value<'_>> {
        let receiver = unsafe { self.heap().known().undefined.root_handle().erase() };
        self.call_native_inner(rt, None, receiver, args, true, args)
    }

    #[inline(always)]
    fn call_native_inner(
        &mut self,
        rt: NativeIndex,
        callee: Option<Handle<'_, Dynamic>>,
        receiver: Handle<'_, Dynamic>,
        args: Args,
        force_staged: bool,
        root: Args,
    ) -> Result<Value<'_>> {
        if self.state.execute_depth() > 1 {
            return self.call_native_nested(rt, callee, receiver, args, force_staged, root);
        }
        let (vm, state) = (self.vm, self.state);
        let (f, leaf) = vm.native_entry(rt);
        let leaf = leaf && !force_staged;
        if leaf {
            let stack = state.stack();
            let saved = stack.top();
            let bump = stack.rooting_top(root);
            if let Some(top) = bump {
                stack.set_top(top);
            }
            let runtime = state.runtime(vm, self.heap);
            let nctx = HostCtx::new(vm, runtime, self.heap, state);
            let v = f(nctx, CallInfo::new(callee, receiver, None), args);
            if bump.is_some() {
                stack.set_top(saved);
            }
            v
        } else {
            let scope = state.scope();
            let heap = self.heap_mut();
            let receiver = scope.handle(receiver.get(heap));
            let callee = callee.map(|callee| scope.handle(callee.get(heap)));
            let args = scope.stage_args(args);
            let nctx = HostCtx::new(vm, state.runtime(vm, heap), heap, state);
            f(nctx, CallInfo::new(callee, receiver, None), args)
        }
    }

    #[cold]
    #[inline(never)]
    fn call_native_nested(
        &mut self,
        rt: NativeIndex,
        callee: Option<Handle<'_, Dynamic>>,
        receiver: Handle<'_, Dynamic>,
        args: Args,
        force_staged: bool,
        root: Args,
    ) -> Result<Value<'_>> {
        let (vm, state) = (self.vm, self.state);
        let (f, leaf) = vm.native_entry(rt);
        let leaf = leaf && !force_staged;
        let scope = state.scope();
        let heap = &mut *self.heap;
        let v = if leaf {
            let stack = state.stack();
            let saved = stack.top();
            let bump = stack.rooting_top(root);
            if let Some(top) = bump {
                stack.set_top(top);
            }
            let runtime = state.runtime(vm, heap);
            let nctx = HostCtx::new(vm, runtime, heap, state);
            let v =
                f(nctx, CallInfo::new(callee, receiver, None), args).map(|val| scope.handle(val));
            if bump.is_some() {
                stack.set_top(saved);
            }
            v
        } else {
            let receiver = scope.handle(receiver.get(heap));
            let callee = callee.map(|callee| scope.handle(callee.get(heap)));
            let args = scope.stage_args(args);
            let nctx = HostCtx::new(vm, state.runtime(vm, heap), heap, state);
            f(nctx, CallInfo::new(callee, receiver, None), args).map(|val| scope.handle(val))
        };
        if let Some(request) = state.take_park_request() {
            state.pin_park(heap, request);
        }
        v.map(|rooted| rooted.get(heap))
    }

    #[inline(always)]
    pub fn throw(&mut self, err: VmError) -> Thrown {
        let state = self.state;
        Errors::throw(self.heap_mut(), state, err)
    }
}

pub enum Unwind<'h> {
    Caught { pc: usize, ex: Value<'h> },
    Escaped,
}

#[cold]
#[inline(never)]
pub fn unwind<'h>(ctx: &'h Ctx<'_>, fault_pc: usize) -> Unwind<'h> {
    let heap = ctx.heap();
    let mut pc = fault_pc;
    loop {
        let base = ctx.frame_base();
        let handled = if ctx.state().termination().is_some() {
            None
        } else {
            ctx.stack()
                .frame_header(base)
                .callable(heap)
                .callable_info(heap)
                .and_then(|info| info.handlers.get(heap))
                .and_then(|handlers| handlers.lookup(pc))
        };
        if let Some(handler_pc) = handled {
            let ex = ctx
                .state()
                .take_pending_exception_value(heap)
                .expect("pending exception must be set while unwinding");
            return Unwind::Caught { pc: handler_pc, ex };
        }
        if base == ctx.base_anchor() {
            return Unwind::Escaped;
        }
        let (caller, _crossed) = ctx.stack().pop_frame(base);
        ctx.set_frame_base(caller.base);
        pc = caller.handler_pc();
    }
}
