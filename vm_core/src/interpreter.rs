#[cfg(feature = "jit")]
use crate::JitEntry;
#[cfg(debug_assertions)]
use crate::stack::StackStamp;
use crate::{
    Args, CallInfo, Code, Conditions, Dynamic, Errors, FeedbackVector, FixedArray, Handle,
    HandlerTable, HeapRef, HostCtx, LanguageMode, NativeIndex, RawValue, Realm, Result, RuntimeId,
    STRONG_PTR, Smi, ThreadState, Thrown, VM, Value, VmError, Word, api::ErasedRuntimeState,
    conditions::SavedUnwind, conditions::UnwindMode, heap::Heap, heap::Register,
    stack::FrameHeader, stack::FrameMeta, stack::HEADER_SLOTS, stack::Stack,
};
use bytecode::{HandlerKind, Opcode};
use core::cell::Cell;
#[cfg(feature = "jit")]
use core::ptr::NonNull;

/// Loop back-edge ticks between safepoint polls.
pub const SAFEPOINT_INTERVAL: u32 = 1 << 12;

/// Frame register window (signed anchor-relative offsets: locals < 0, params >= 0).
#[derive(Clone, Copy)]
pub struct Regs {
    ptr: *mut Register,
    #[cfg(debug_assertions)]
    stamp: Option<StackStamp>,
}

impl Regs {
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

/// Operand cursor with byte stride `STRIDE` (1 narrow, 2 wide).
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
        let off = Self::base() + I * STRIDE;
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
        let off = Self::base() + I * STRIDE;
        unsafe {
            if STRIDE == 1 {
                *self.ip.add(off) as usize
            } else {
                u16::from_le_bytes([*self.ip.add(off), *self.ip.add(off + 1)]) as usize
            }
        }
    }

    #[inline(always)]
    pub const fn base() -> usize {
        if STRIDE == 2 { 2 } else { 1 }
    }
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
    state.stack().frame_header(base).info(heap).jit_entry()
}

pub struct Ctx<'s> {
    vm: &'s VM,
    state: &'s ThreadState,
    heap: &'s mut Heap,
    base_anchor: usize,
    code: Cell<*const u8>,
    safepoints: Cell<u32>,
    throw_pc: Cell<usize>,
    /// Resume pc after a stack-moving handler, or `usize::MAX`.
    reload_pc: Cell<usize>,
    runtime: Cell<(RuntimeId, &'s dyn ErasedRuntimeState)>,
    realm: Cell<Option<&'s Realm>>,
}

impl<'s> Ctx<'s> {
    #[inline(always)]
    pub fn new(vm: &'s VM, state: &'s ThreadState, heap: &'s mut Heap, base_anchor: usize) -> Self {
        let code = state.stack().frame_header(base_anchor).code(heap).as_ptr();
        let runtime_id = frame_runtime_id(state, heap, base_anchor);
        let runtime = vm.runtime_by_id(runtime_id);
        let realm = runtime.realm();
        state.set_realm_error_maps(heap, realm.map(|r| r.error_maps.get(heap)));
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

    #[inline(always)]
    pub fn runtime(&self) -> &'s dyn ErasedRuntimeState {
        self.runtime.get().1
    }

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

    #[cold]
    #[inline(never)]
    pub fn swap_runtime(&self, id: RuntimeId) {
        let runtime = self.vm.runtime_by_id(id);
        let realm = runtime.realm();
        self.runtime.set((id, runtime));
        self.realm.set(realm);
        self.state
            .set_realm_error_maps(self.heap, realm.map(|r| r.error_maps.get(self.heap)));
    }

    #[inline(always)]
    fn set_frame_runtime(&self, id: RuntimeId) {
        if self.runtime.get().0 != id {
            self.swap_runtime(id);
        }
    }

    #[inline(always)]
    pub fn set_frame_base(&self, base: usize) {
        self.state.set_frame_base(base);
        self.set_frame_runtime(frame_runtime_id(self.state, self.heap(), base));
    }

    #[inline(always)]
    pub fn code_ptr(&self) -> *const u8 {
        self.code.get()
    }

    /// Reload cached bytecode pointer after a possible GC.
    #[inline(always)]
    pub fn reload_code(&self) {
        let state = self.state;
        let code = state
            .stack()
            .frame_header(state.frame_base())
            .code(self.heap());
        self.code.set(code.as_ptr());
    }

    #[inline(always)]
    pub fn switch_frame(&self, base: usize) {
        let (_, _, code) = self.switch_frame_return_raw(base);
        self.set_frame_runtime(code.as_ref().runtime());
    }

    /// Switch to caller frame without checking cross-runtime state.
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

    #[inline(always)]
    pub fn switch_frame_same_runtime(&self, base: usize, code: *const u8) -> Regs {
        let state = self.state;
        let regs = Regs::on_stack(state.stack(), base);
        state.set_frame_base(base);
        self.code.set(code);
        regs
    }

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

    #[inline(always)]
    pub fn language_mode(&self) -> LanguageMode {
        debug_assert!(
            self.state.is_frame_active(),
            "language mode read without an active frame"
        );
        let header = self.state.stack().frame_header(self.state.frame_base());
        header.info(self.heap()).mode()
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

    #[inline(always)]
    pub fn set_throw_pc(&self, pc: usize) {
        self.throw_pc.set(pc);
    }

    #[inline(always)]
    pub fn throw_pc(&self) -> usize {
        self.throw_pc.get()
    }

    /// Signal the dispatch loop to rebase its register window at `pc`.
    #[inline(always)]
    pub fn request_reload(&self, pc: usize) {
        self.reload_pc.set(pc);
    }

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
        let (vm, state) = (self.vm, self.state);
        let (f, leaf) = vm.native_entry(rt);
        let leaf = leaf && !force_staged;
        let acc = if leaf {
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
            Acc::from_result(v)
        } else {
            state.handle_scope(|scope| {
                let heap = self.heap_mut();
                let receiver = scope.handle(receiver.get(heap));
                let callee = callee.map(|callee| scope.handle(callee.get(heap)));
                let args = scope.stage_args(args);
                let nctx = HostCtx::new(vm, state.runtime(vm, heap), heap, state);
                Acc::from_result(f(nctx, CallInfo::new(callee, receiver, None), args))
            })
        };
        if acc.is_exception() {
            Err(Thrown)
        } else {
            Ok(acc.get(self.heap))
        }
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

impl<'h> Unwind<'h> {
    fn frame_handlers<'a>(ctx: &'a Ctx<'_>, base: usize) -> Option<HeapRef<'a, HandlerTable>> {
        let heap = ctx.heap();
        ctx.stack().frame_header(base).info(heap).handlers.get(heap)
    }

    #[cold]
    #[inline(never)]
    pub fn from_fault(ctx: &'h mut Ctx<'_>, fault_pc: usize) -> Self {
        let should_signal = ctx.state().termination().is_none() && {
            let cond = ctx.state().conditions();
            cond.unwind_mode == UnwindMode::Exception
                && !cond.exception_signaled
                && Conditions::has_signal_handler(
                    ctx.heap(),
                    ctx.state(),
                    ctx.frame_base(),
                    fault_pc,
                )
        };
        if should_signal {
            let vm = ctx.vm();
            let state = ctx.state();
            let start_base = ctx.frame_base();
            state.set_host_pc(fault_pc);
            state.handle_scope(|scope| {
                let heap = ctx.heap_mut();
                if let Some(ex) = state.take_pending_exception_value(heap) {
                    let ex = scope.handle(ex);
                    if Conditions::dispatch_handlers(vm, heap, state, ex, start_base, fault_pc)
                        .is_ok()
                    {
                        state.set_unwind_target(UnwindMode::Exception, ex.get(heap));
                    }
                }
            });
            ctx.reload_code();
        }

        let mut pc = fault_pc;
        loop {
            let base = ctx.frame_base();
            let (mode, signaled) = ctx.state().with_conditions(|c| {
                c.truncate_saved_unwinds(base, false);
                (c.unwind_mode, c.exception_signaled)
            });

            if ctx.state().termination().is_none() {
                match mode {
                    UnwindMode::Exception => {
                        if let Some((handler_pc, kind)) =
                            Self::frame_handlers(ctx, base).and_then(|h| h.lookup(pc))
                        {
                            let ex = ctx
                                .state()
                                .take_pending_exception_value(ctx.heap())
                                .expect("pending exception must be set while unwinding");
                            ctx.state().with_conditions(|c| {
                                if kind == HandlerKind::Finally {
                                    c.push_saved_unwind(SavedUnwind {
                                        frame_base: base,
                                        handler_pc,
                                        mode: UnwindMode::Exception,
                                        signaled,
                                    });
                                } else {
                                    c.clear_unwind_mode();
                                }
                            });
                            return Unwind::Caught { pc: handler_pc, ex };
                        }
                    }
                    UnwindMode::Targeted { .. } | UnwindMode::Resume { .. } => {
                        let exclude = match mode {
                            UnwindMode::Targeted {
                                target_base,
                                target_pc,
                                ..
                            } if base == target_base => Some(target_pc),
                            _ => None,
                        };
                        if let Some(finally_pc) = Self::frame_handlers(ctx, base)
                            .and_then(|h| h.lookup_finally(pc, exclude))
                        {
                            let payload = ctx
                                .state()
                                .take_pending_exception_value(ctx.heap())
                                .expect("unwind payload must be set");
                            ctx.state().with_conditions(|c| {
                                c.push_saved_unwind(SavedUnwind {
                                    frame_base: base,
                                    handler_pc: finally_pc,
                                    mode,
                                    signaled: true,
                                });
                            });
                            return Unwind::Caught {
                                pc: finally_pc,
                                ex: payload,
                            };
                        }
                        if let UnwindMode::Targeted {
                            target_base,
                            target_pc,
                            tag_reg,
                            tag,
                        } = mode
                            && base == target_base
                        {
                            let payload = ctx
                                .state()
                                .take_pending_exception_value(ctx.heap())
                                .expect("targeted unwind payload must be set");
                            ctx.state().with_conditions(|c| c.clear_unwind_mode());
                            if let Some(reg) = tag_reg {
                                ctx.stack()
                                    .set_reg(base, reg, Smi::new(tag as i64).into_value());
                            }
                            return Unwind::Caught {
                                pc: target_pc,
                                ex: payload,
                            };
                        }
                    }
                }
            }

            if base == ctx.base_anchor() {
                ctx.state()
                    .with_conditions(|c| c.truncate_saved_unwinds(base, true));
                return Unwind::Escaped;
            }
            if ctx.stack().frame_header(base).is_signal() {
                let sig = ctx.state().with_conditions(|c| c.active_signals.pop());
                if let UnwindMode::Resume { depth } = mode
                    && sig.is_some_and(|s| s.depth == depth)
                {
                    let val = ctx
                        .state()
                        .take_pending_exception_value(ctx.heap())
                        .unwrap_or_else(|| ctx.heap().known().null.get(ctx.heap()).erase());
                    ctx.state().with_conditions(|c| c.clear_unwind_mode());
                    let (caller, crossed) = ctx.stack().pop_frame(base);
                    ctx.switch_frame_return(caller.base, crossed);
                    return Unwind::Caught {
                        pc: caller.pc,
                        ex: val,
                    };
                }
            }
            let (caller, _crossed) = ctx.stack().pop_frame(base);
            ctx.switch_frame(caller.base);
            pc = caller.handler_pc();
        }
    }
}
