//! The per-execution interpreter context shared by the interpreter
//! implementations. Hot accessors are `#[inline(always)]` so they
//! keep inlining into interpreter crates across the crate boundary;
//! raise paths stay cold and out of line.

#[cfg(feature = "jit")]
use crate::JitEntry;
#[cfg(debug_assertions)]
use crate::stack::StackStamp;
use crate::{
    Args, CallInfo, Errors, FeedbackVector, FixedArray, Handle, HostCtx, LanguageMode, NativeIndex,
    Realm, Result, RuntimeId, STRONG_PTR, ThreadState, Thrown, VM, VmError, Word,
    api::ErasedRuntimeState, heap::Heap, heap::Register, stack::FrameMeta, stack::Stack,
    value::Tagged, value::Value,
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

    /// Safe by the register-file invariant: slots hold strong, valid
    /// values from frame setup until the frame pops (the collector
    /// updates them in place). The `&Heap` argument anchors the returned
    /// value to the GC epoch, like `Register::get(heap)`.
    #[inline(always)]
    pub fn get<'h>(&self, i: i32, heap: &'h Heap) -> Tagged<'h, Value> {
        self.check();
        let _ = heap;
        // Safety: the invariant above.
        unsafe { Tagged::from_value_unchecked((*self.ptr.offset(i as isize)).raw()) }
    }

    #[inline(always)]
    pub fn set(&self, i: i32, v: Tagged<'_, Value>) {
        self.check();
        // Safety: the window invariant covers this slot.
        unsafe {
            (*self.ptr.offset(i as isize)).store(v);
        }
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
pub struct Acc(Value);

impl Acc {
    /// Sentinel value for an unwinding exception. Uses `STRONG_PTR` at null
    /// address (`0x1`), which is never a valid Smi or heap pointer, so
    /// checking `is_exception` is a constant compare with zero memory loads.
    pub const EXCEPTION: Self = Acc(Value::from_bits(STRONG_PTR));

    #[inline(always)]
    pub const fn is_exception(self) -> bool {
        self.0.to_bits() == STRONG_PTR
    }

    #[inline(always)]
    pub fn set(v: Tagged<'_, Value>) -> Self {
        Acc(v.raw())
    }

    #[inline(always)]
    pub fn from_result(res: Result<Tagged<'_, Value>>) -> Self {
        match res {
            Ok(v) => Acc::set(v),
            Err(Thrown) => Self::EXCEPTION,
        }
    }

    #[inline(always)]
    pub fn from_smi_bits(bits: i64) -> Self {
        Acc(Value::from_bits(bits as Word))
    }

    #[inline(always)]
    pub fn get<'h>(self, _heap: &'h Heap) -> Tagged<'h, Value> {
        debug_assert!(!self.is_exception(), "Acc::EXCEPTION is not a heap value");
        // Safety: the dispatch-chain freshness invariant.
        unsafe { Tagged::from_value_unchecked(self.0) }
    }
}

/// The runtime a frame's code belongs to (its callable's runtime id).
#[inline(always)]
fn frame_runtime_id(state: &ThreadState, heap: &Heap, base: usize) -> RuntimeId {
    state
        .stack()
        .frame_header(base)
        .code(heap)
        .as_ref()
        .runtime()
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
    /// The task's stable heap view; its allocator follows the carrier.
    heap: *mut Heap,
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
    /// Cached hotness entry of the current frame.
    #[cfg(feature = "jit")]
    jit: Cell<Option<NonNull<JitEntry>>>,
    /// Lazily resolved realm of `runtime`; invalidated on a runtime switch.
    realm: Cell<RealmCache<'s>>,
}

#[derive(Clone, Copy)]
enum RealmCache<'s> {
    Unknown,
    None,
    Some(&'s Realm),
}

impl<'s> Ctx<'s> {
    #[inline(always)]
    pub fn new(vm: &'s VM, state: &'s ThreadState, heap: &mut Heap, base_anchor: usize) -> Self {
        let code = state.stack().frame_header(base_anchor).code(heap).as_ptr();
        let runtime_id = frame_runtime_id(state, heap, base_anchor);
        let runtime = vm.runtime_by_id(runtime_id);
        Ctx {
            vm,
            state,
            heap: heap as *mut Heap,
            base_anchor,
            code: Cell::new(code),
            safepoints: Cell::new(SAFEPOINT_INTERVAL),
            throw_pc: Cell::new(0),
            reload_pc: Cell::new(usize::MAX),
            runtime: Cell::new((runtime_id, runtime)),
            #[cfg(feature = "jit")]
            jit: Cell::new(frame_jit_entry(state, heap, base_anchor)),
            realm: Cell::new(RealmCache::Unknown),
        }
    }

    /// The runtime whose bytecode is executing.
    #[inline(always)]
    pub fn runtime(&self) -> &'s dyn ErasedRuntimeState {
        self.runtime.get().1
    }

    /// The executing realm, when the current runtime owns one.
    #[inline(always)]
    pub fn realm(&self) -> Option<&'s Realm> {
        match self.realm.get() {
            RealmCache::Some(realm) => Some(realm),
            RealmCache::None => None,
            RealmCache::Unknown => {
                let realm = self.runtime.get().1.realm();
                self.realm.set(match realm {
                    Some(realm) => RealmCache::Some(realm),
                    None => RealmCache::None,
                });
                realm
            }
        }
    }

    #[inline(always)]
    pub fn heap(&self) -> &Heap {
        debug_assert!(!self.heap.is_null(), "task has no heap view");
        // Safety: the task heap view lives with the task and its allocator
        // is swapped by the carrier.
        unsafe { &*self.heap }
    }

    #[inline(always)]
    pub fn heap_mut(&mut self) -> &mut Heap {
        debug_assert!(!self.heap.is_null(), "task has no heap view");
        // Safety: the task heap view lives with the task and its allocator
        // is swapped by the carrier.
        unsafe { &mut *self.heap }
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
    #[inline(always)]
    pub fn jit_entry(&self) -> Option<NonNull<JitEntry>> {
        self.jit.get()
    }

    #[cfg(feature = "jit")]
    #[inline(always)]
    pub fn set_jit_entry(&self, entry: Option<NonNull<JitEntry>>) {
        self.jit.set(entry);
    }

    #[inline(always)]
    pub fn base_anchor(&self) -> usize {
        self.base_anchor
    }

    /// Re-resolve the cached runtime when a switch changes it (the common
    /// case, same-language calls, costs one compare).
    #[inline]
    fn set_frame_runtime(&self, id: RuntimeId) {
        if self.runtime.get().0 != id {
            self.runtime.set((id, self.vm.runtime_by_id(id)));
            self.realm.set(RealmCache::Unknown);
        }
    }

    /// Switch the current frame (after a push, pop, or unwind).
    #[inline(always)]
    pub fn set_frame_base(&self, base: usize) {
        self.state.set_frame_base(base);
        #[cfg(feature = "jit")]
        self.jit.set(frame_jit_entry(self.state, self.heap(), base));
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

    /// Switch to the frame at `base` (pop/unwind)
    #[inline(always)]
    pub fn switch_frame(&self, base: usize) {
        let state = self.state;
        let code = state.stack().frame_header(base).code(self.heap());
        self.state.set_frame_base(base);
        self.code.set(code.as_ptr());
        #[cfg(feature = "jit")]
        self.jit.set(frame_jit_entry(self.state, self.heap(), base));
        self.set_frame_runtime(code.as_ref().runtime());
    }

    /// Switch to a freshly pushed frame, whose pc origin the caller
    /// already read from the callee's info.
    #[inline(always)]
    pub fn switch_frame_code(&self, base: usize, code: *const u8, runtime: RuntimeId) {
        self.state.set_frame_base(base);
        self.code.set(code);
        self.set_frame_runtime(runtime);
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

    /// The current frame's feedback vector
    #[inline(always)]
    pub fn feedback_ref<'f>(&self, heap: &'f Heap) -> Option<Tagged<'f, FeedbackVector>> {
        self.stack().frame_header(self.frame_base()).feedback(heap)
    }

    /// Rooted view of the current frame's feedback vector, usable across a
    /// heap borrow.
    pub fn feedback_handle(&self, heap: &Heap) -> Option<Handle<'_, FeedbackVector>> {
        self.stack().feedback_handle(heap, self.frame_base())
    }

    /// The current frame's constant pool.
    #[inline(always)]
    pub fn constants_ref<'f>(&self, heap: &'f Heap) -> Tagged<'f, FixedArray> {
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
    pub fn caller_meta(&self, pc: usize, handler_pc: usize) -> FrameMeta {
        let base = self.frame_base();
        FrameMeta {
            base,
            pc,
            register_count: self.stack().regcount(base),
            handler_pc,
        }
    }

    /// Invoke a native function object in place: `window` carries the
    /// receiver at element 0, `callee_reg` is the callee's register in the
    /// current frame.
    #[inline(always)]
    pub fn call_native(
        &mut self,
        rt: NativeIndex,
        callee_reg: i32,
        window: Args,
    ) -> Result<Tagged<'_, Value>> {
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

    /// Invoke a registry native in place: `args` are the declared
    /// arguments, there is no callee and the receiver is undefined.
    #[inline(always)]
    pub fn call_native_direct(&mut self, rt: NativeIndex, args: Args) -> Result<Tagged<'_, Value>> {
        let receiver = self.heap().known().undefined.root_handle().erase();
        // `CallNative` stays on the safe (staged) path unconditionally.
        self.call_native_inner(rt, None, receiver, args, true, args)
    }

    #[inline(always)]
    fn call_native_inner(
        &mut self,
        rt: NativeIndex,
        callee: Option<Handle<'_, Value>>,
        receiver: Handle<'_, Value>,
        args: Args,
        force_staged: bool,
        root: Args,
    ) -> Result<Tagged<'_, Value>> {
        let (vm, state) = (self.vm, self.state);
        let (f, leaf) = vm.native_entry(rt);
        let leaf = leaf && !force_staged;
        let v = if leaf {
            // The native cannot re-enter: its raw window is only at risk
            // from GC, so root it above `top` for the call.
            let stack = state.stack();
            let saved = stack.top();
            let bump = stack.rooting_top(root);
            if let Some(top) = bump {
                stack.set_top(top);
            }
            let nctx = HostCtx::new(vm, state.runtime(vm, self.heap()), self.heap_mut(), state);
            let v = f(nctx, CallInfo::new(callee, receiver, None), args);
            if bump.is_some() {
                stack.set_top(saved);
            }
            v
        } else {
            // The native may re-enter and grow (move) the stack; stage every
            // handle it can see in the handle block, which never moves.
            let scope = state.scope();
            let heap = self.heap_mut();
            let receiver = scope.handle(receiver.as_tagged(heap));
            let callee = callee.map(|callee| scope.handle(callee.as_tagged(heap)));
            let args = scope.stage_args(args);
            let nctx = HostCtx::new(vm, state.runtime(vm, heap), heap, state);
            f(nctx, CallInfo::new(callee, receiver, None), args)
        };
        // A park below the task's top interpreter entry (a nested
        // interpreter call or native callback) has Rust frames below it
        // and must pin; a top-level park returns to the carrier.
        let nested = state.execute_depth() > 1;
        if nested && let Some(request) = state.take_park_request() {
            state.pin_park(request);
        }
        v
    }

    #[inline(always)]
    pub fn throw(&mut self, err: VmError) -> Thrown {
        let state = self.state;
        Errors::throw(self.heap_mut(), state, err)
    }
}

/// The exception-dispatch result: a handler was found (its entry pc
/// rides in `Caught` along with the exception, the current frame is the
/// handler's) or the exception escaped this execution.
pub enum Unwind<'h> {
    Caught { pc: usize, ex: Tagged<'h, Value> },
    Escaped,
}

/// Search the handler tables from the faulting frame outward, popping
/// frames until a catch handler covers `fault_pc` or the execution's
/// base anchor escapes. On `Caught` the pending exception is consumed
/// and the current frame is the handler's.
#[cold]
#[inline(never)]
pub fn unwind<'c>(ctx: &'c Ctx<'_>, fault_pc: usize) -> Unwind<'c> {
    let heap = ctx.heap();
    let mut pc = fault_pc;
    loop {
        let base = ctx.frame_base();
        let handled = if ctx.state().termination().is_some() {
            // A termination is not an exception: no handler (catch or
            // finally in any frame) may observe or intercept it.
            None
        } else {
            let callable = ctx.stack().frame_header(base).callable_slot().get(heap);
            callable
                .as_heap_object()
                .and_then(|obj| obj.callable_info(heap))
                .and_then(|info| info.handlers.get(heap))
                .and_then(|handlers| handlers.lookup(pc))
        };
        if let Some(handler_pc) = handled {
            let ex = ctx
                .state()
                .take_pending_exception_tagged(heap)
                .expect("pending exception must be set while unwinding");
            return Unwind::Caught { pc: handler_pc, ex };
        }
        if base == ctx.base_anchor() {
            return Unwind::Escaped;
        }
        let caller = ctx.stack().pop_frame(base);
        ctx.set_frame_base(caller.base);
        pc = caller.handler_pc;
    }
}
