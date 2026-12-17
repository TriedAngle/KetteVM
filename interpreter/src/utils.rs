use crate::{Ctx, Regs, RootsArg};
use bytecode::Opcode;
#[cfg(feature = "jit")]
use core::ptr::NonNull;
#[cfg(feature = "jit")]
use vm_core::JitCode;
use vm_core::{
    Acc, Args, CallHit, CallInfo, CallProbe, CallRecord, CallTarget, Callee, Convert, Dynamic,
    ErasedRuntimeState, Errors, FeedbackVector, FunctionKind, GetRequest, Handle, HandleScope,
    HandleSlice, Heap, HeapRef, HoleArrayInit, HostCtx, InlineCache, LoadFeedback, LoadProbe,
    LoadRecord, Map, MissMode, NativeIndex, Object, ObjectInit, Proxy, ProxyObject,
    Result as VmResult, RuntimeId, Site, ThreadState, Thrown, VM, Value, VmError, WellKnown, bail,
};

pub fn call_native_target<'a>(
    vm: &'a VM,
    runtime: &dyn ErasedRuntimeState,
    heap: &'a mut Heap,
    state: &'a ThreadState,
    rt: NativeIndex,
    callable: Handle<'_, Dynamic>,
    args: HandleSlice<'_>,
    new_target: Option<Handle<'a, Dynamic>>,
) -> VmResult<Value<'a>> {
    let f = vm.native(rt);
    // Safety: the runtime state is owned by the VM, which outlives this call.
    let runtime: &'a dyn ErasedRuntimeState = unsafe { core::mem::transmute(runtime) };
    let receiver = args
        .get(0)
        .unwrap_or_else(|| unsafe { heap.known().undefined.root_handle().erase() });
    let nctx = HostCtx::new(vm, runtime, heap, state);
    f(
        nctx,
        CallInfo::new(Some(callable), receiver, new_target),
        args.slice_from(1).as_args(),
    )
}

pub enum StagedCall {
    Frame {
        code_ptr: *const u8,
        regs: Regs,
    },
    /// Callee frame pushed, but sloppy primitive `this` needs `ToObject` before pc 0.
    BoxThis,
    #[cfg(feature = "jit")]
    Jit {
        code: NonNull<JitCode>,
    },
    Native {
        rt: NativeIndex,
        callee_reg: i32,
        staged: Args,
    },
    Proxy {
        callee_reg: i32,
        staged: Args,
    },
    Bound {
        callee_reg: i32,
        staged: Args,
    },
}

pub enum NonFrameOutcome {
    Enter {
        code_ptr: *const u8,
        #[cfg(feature = "fast")]
        regs: Regs,
    },
    Return(Acc),
}

#[inline(never)]
pub fn finish_non_frame_call(
    ctx: &mut Ctx<'_>,
    result: Result<StagedCall, CallFault>,
) -> NonFrameOutcome {
    match result {
        Ok(StagedCall::Frame { .. }) => unreachable!("handled inline"),
        Ok(StagedCall::BoxThis) => {
            let vm = ctx.vm();
            let state = ctx.state();
            let base = ctx.frame_base();
            let ok = bind_this_on_enter(vm, ctx.heap_mut(), state, base);
            ctx.reload_code();
            match ok {
                Ok(()) => {
                    #[cfg(feature = "jit")]
                    if let Some(entry) = ctx.jit_entry()
                        && let Some(code) = unsafe { entry.as_ref() }.code()
                    {
                        enter_compiled(ctx, code);
                    }
                    NonFrameOutcome::Enter {
                        code_ptr: ctx.code_ptr(),
                        #[cfg(feature = "fast")]
                        regs: ctx.regs(),
                    }
                }
                Err(Thrown) => NonFrameOutcome::Return(Acc::EXCEPTION),
            }
        }
        #[cfg(feature = "jit")]
        Ok(StagedCall::Jit { code }) => enter_compiled(ctx, code),
        Ok(StagedCall::Native {
            rt,
            callee_reg,
            staged,
        }) => NonFrameOutcome::Return(Acc::from_result(ctx.call_native(rt, callee_reg, staged))),
        Ok(StagedCall::Proxy { callee_reg, staged }) => {
            NonFrameOutcome::Return(proxy_apply_staged(ctx, callee_reg, staged))
        }
        Ok(StagedCall::Bound { callee_reg, staged }) => {
            NonFrameOutcome::Return(bound_apply_staged(ctx, callee_reg, staged))
        }
        Err(fault) => NonFrameOutcome::Return(throw_fault(ctx, fault)),
    }
}

#[cfg(feature = "jit")]
#[cold]
#[inline(never)]
pub fn enter_compiled(_ctx: &mut Ctx<'_>, _code: NonNull<JitCode>) -> ! {
    unimplemented!("compiled JIT entry is not implemented yet")
}

#[derive(Copy, Clone, Debug)]
pub enum CallFault {
    Threw,
    Raise(VmError),
}

#[inline(always)]
pub fn throw_fault(ctx: &mut Ctx<'_>, fault: CallFault) -> Acc {
    match fault {
        CallFault::Threw => Acc::EXCEPTION,
        CallFault::Raise(err) => {
            ctx.throw(err);
            Acc::EXCEPTION
        }
    }
}

pub fn bind_this_on_enter(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    base: usize,
) -> VmResult<()> {
    let stack = state.stack();
    let recv = stack.reg(heap, base, 0);
    if recv.is_object(heap) {
        return Ok(());
    }
    if recv.is_nullish(heap) {
        stack.set_reg(base, 0, vm.known().global_object.get(heap).erase());
        return Ok(());
    }
    state.handle_scope(|scope| {
        let r = scope.handle(stack.reg(heap, base, 0));
        let bound = Convert::this_value(vm, heap, state, r)?;
        stack.set_reg(base, 0, bound);
        Ok(())
    })
}

#[inline(always)]
fn finish_callee_frame<const SAME_RUNTIME: bool>(
    x: &Ctx<'_>,
    roots: RootsArg<'_>,
    callee: Callee<'_>,
    frame_base: usize,
    cross_runtime: bool,
) -> Result<StagedCall, CallFault> {
    let heap = x.heap();
    let bytecode = callee.code;
    let code_ptr = bytecode.as_ptr();
    #[cfg(feature = "jit")]
    let jit = if x.vm().jit().is_registered() {
        if let Some(entry) = callee.info.jit_entry() {
            // Safety: JIT entries are VM-owned and outlive every callable reference.
            let code = unsafe { entry.as_ref() }.code();
            if code.is_none() {
                x.vm().jit().note_call(heap, entry);
            }
            code
        } else {
            None
        }
    } else {
        None
    };
    let regs = if SAME_RUNTIME {
        debug_assert_eq!(bytecode.as_ref().runtime(), x.runtime_id());
        x.switch_frame_same_runtime(frame_base, code_ptr)
    } else {
        x.switch_frame_code(
            frame_base,
            code_ptr,
            bytecode.as_ref().runtime(),
            cross_runtime,
        )
    };
    if callee.info.needs_bind_this() {
        let recv = regs.get(0, heap);
        if !recv.is_object(heap) {
            if recv.is_nullish(heap) {
                regs.set(0, roots.global_object.get_value(heap));
            } else {
                return Ok(StagedCall::BoxThis);
            }
        }
    }
    #[cfg(feature = "jit")]
    if let Some(code) = jit {
        return Ok(StagedCall::Jit { code });
    }
    Ok(StagedCall::Frame { code_ptr, regs })
}

#[inline(always)]
pub fn push_callee_frame<'a, const SAME_RUNTIME: bool>(
    x: &'a Ctx<'_>,
    roots: RootsArg<'_>,
    pc: usize,
    size: usize,
    callee: Callee<'_>,
    args: Args,
) -> Result<StagedCall, CallFault> {
    let heap = x.heap();
    let cross_runtime = !SAME_RUNTIME && callee.code.as_ref().runtime() != x.runtime_id();
    let Some(frame) = x.stack().push_frame(
        heap,
        x.caller_meta(pc + size, size),
        callee,
        roots.undefined.get_value(heap),
        args,
        cross_runtime,
    ) else {
        return Err(CallFault::Raise(VmError::StackOverflow));
    };
    finish_callee_frame::<SAME_RUNTIME>(x, roots, callee, frame.base, cross_runtime)
}

/// Leaf-safe scattered-call fast path; returns `None` on any slow case.
#[allow(clippy::too_many_arguments)]
#[inline(always)]
pub fn try_call_scatter_fast(
    x: &Ctx<'_>,
    regs: Regs,
    undefined: Value<'_>,
    pc: usize,
    size: usize,
    fb: usize,
    callee: Value<'_>,
    values: &[Value<'_>],
) -> Option<(*const u8, Regs)> {
    let heap = x.heap();
    let vector = regs.frame_header().feedback(heap)?;
    let CallProbe::Bytecode(CallHit {
        target,
        info,
        context,
        code,
    }) = vector.probe_call(heap, fb, callee, x.runtime_id())
    else {
        return None;
    };
    #[cfg(feature = "jit")]
    if x.vm().jit().is_registered()
        && let Some(entry) = info.jit_entry()
        && !x.vm().jit().try_note_call_fast(entry)
    {
        return None;
    }
    if info.needs_bind_this() && !values[0].is_object(heap) {
        return None;
    }
    let (frame, anchor_ptr) = x.stack().try_push_frame_values_fast(
        heap,
        x.caller_meta(pc + size, size),
        Callee {
            callable: target,
            info,
            context,
            code,
        },
        undefined,
        values,
    )?;
    let code_ptr = code.as_ptr();
    debug_assert_eq!(code.as_ref().runtime(), x.runtime_id());
    let new_regs = x.switch_frame_same_runtime_ptr(frame.base, anchor_ptr, code_ptr);
    Some((code_ptr, new_regs))
}

#[inline(always)]
pub fn push_callee_frame_values<'a>(
    x: &'a Ctx<'_>,
    roots: RootsArg<'_>,
    pc: usize,
    size: usize,
    callee: Callee<'_>,
    values: &[Value<'_>],
) -> Result<StagedCall, CallFault> {
    let heap = x.heap();
    let Some(frame) = x.stack().push_frame_values(
        heap,
        x.caller_meta(pc + size, size),
        callee,
        roots.undefined.get_value(heap),
        values,
        false,
    ) else {
        return Err(CallFault::Raise(VmError::StackOverflow));
    };
    finish_callee_frame::<true>(x, roots, callee, frame.base, false)
}

#[cold]
#[inline(never)]
pub fn call_target_miss<'a>(
    heap: &'a Heap,
    feedback: Option<HeapRef<'a, FeedbackVector>>,
    fb: Option<usize>,
    callee: Value<'a>,
    caller_runtime: RuntimeId,
) -> Option<CallTarget<'a>> {
    let target = callee.call_target(heap);
    match &target {
        Some(CallTarget::Native(rt)) => {
            if let (Some(vector), Some(fb)) = (feedback, fb) {
                vector.record_call(heap, fb, callee, CallRecord::Native(*rt));
            }
        }
        Some(CallTarget::Bytecode {
            target,
            info,
            code,
            kind,
            ..
        }) => {
            if let (Some(vector), Some(fb)) = (feedback, fb)
                && target.erase().ptr_eq(callee)
                && !kind.is_class_constructor()
                && code.runtime() == caller_runtime
            {
                vector.record_call(heap, fb, callee, CallRecord::Bytecode(*info));
            }
        }
        None | Some(CallTarget::Proxy(_)) | Some(CallTarget::Bound { .. }) => {}
    }
    target
}

#[inline(always)]
pub fn resolve_target<'a>(
    x: &'a Ctx<'_>,
    roots: RootsArg<'_>,
    pc: usize,
    size: usize,
    callee_reg: i32,
    target: Option<CallTarget<'a>>,
    staged: Args,
) -> Result<StagedCall, CallFault> {
    match target {
        None => Err(CallFault::Raise(VmError::NotCallable)),
        Some(CallTarget::Proxy(_)) => Ok(StagedCall::Proxy { callee_reg, staged }),
        Some(CallTarget::Bound { .. }) => Ok(StagedCall::Bound { callee_reg, staged }),
        Some(CallTarget::Native(rt)) => Ok(StagedCall::Native {
            rt,
            callee_reg,
            staged,
        }),
        Some(CallTarget::Bytecode {
            target,
            info,
            context,
            code,
            kind,
        }) => {
            if kind.is_class_constructor() {
                return Err(CallFault::Raise(VmError::ClassConstructorCalled));
            }
            push_callee_frame::<false>(
                x,
                roots,
                pc,
                size,
                Callee {
                    callable: target,
                    info,
                    context,
                    code,
                },
                staged,
            )
        }
    }
}

#[allow(clippy::too_many_arguments)]
#[inline(always)]
pub fn call_scatter_start<'a, const STRIDE: usize, const METHOD: bool>(
    x: &'a Ctx<'_>,
    regs: Regs,
    roots: RootsArg<'_>,
    pc: usize,
    fb: usize,
    callee_reg: i32,
    callee: Value<'a>,
    values: &[Value<'a>],
) -> Result<StagedCall, CallFault> {
    let size = (if STRIDE == 2 { 2 } else { 1 }) + STRIDE * (1 + METHOD as usize + values.len());
    call_scatter_start_sized::<STRIDE, METHOD, true>(
        x, regs, roots, pc, size, fb, callee_reg, callee, values,
    )
}

#[allow(clippy::too_many_arguments)]
#[cold]
#[inline(never)]
fn call_scatter_miss<'a>(
    x: &'a Ctx<'_>,
    roots: RootsArg<'_>,
    pc: usize,
    size: usize,
    fb: Option<usize>,
    callee_reg: i32,
    callee: Value<'a>,
    values: &[Value<'a>],
) -> Result<StagedCall, CallFault> {
    let Some(staged) = x.stack().stage_slice(x.heap(), values) else {
        return Err(CallFault::Raise(VmError::StackOverflow));
    };
    resolve_target(
        x,
        roots,
        pc,
        size,
        callee_reg,
        call_target_miss(
            x.heap(),
            x.feedback_ref(x.heap()),
            fb,
            callee,
            x.runtime_id(),
        ),
        staged,
    )
}

#[allow(clippy::too_many_arguments)]
#[cold]
#[inline(never)]
fn call_window_miss<'a>(
    x: &'a Ctx<'_>,
    roots: RootsArg<'_>,
    pc: usize,
    size: usize,
    fb: usize,
    callee_reg: i32,
    callee: Value<'a>,
    staged: Args,
) -> Result<StagedCall, CallFault> {
    resolve_target(
        x,
        roots,
        pc,
        size,
        callee_reg,
        call_target_miss(
            x.heap(),
            x.feedback_ref(x.heap()),
            Some(fb),
            callee,
            x.runtime_id(),
        ),
        staged,
    )
}

#[allow(clippy::too_many_arguments)]
#[inline(always)]
pub fn call_scatter_start_sized<'a, const STRIDE: usize, const METHOD: bool, const CACHE: bool>(
    x: &'a Ctx<'_>,
    regs: Regs,
    roots: RootsArg<'_>,
    pc: usize,
    size: usize,
    fb: usize,
    callee_reg: i32,
    callee: Value<'a>,
    values: &[Value<'a>],
) -> Result<StagedCall, CallFault> {
    let probe = if CACHE {
        match regs.frame_header().feedback(x.heap()) {
            Some(v) => v.probe_call(x.heap(), fb, callee, x.runtime_id()),
            None => CallProbe::Miss,
        }
    } else {
        CallProbe::Miss
    };
    match probe {
        CallProbe::Bytecode(CallHit {
            target,
            info,
            context,
            code,
        }) => push_callee_frame_values(
            x,
            roots,
            pc,
            size,
            Callee {
                callable: target,
                info,
                context,
                code,
            },
            values,
        ),
        CallProbe::Native(rt) => {
            let Some(staged) = x.stack().stage_slice(x.heap(), values) else {
                return Err(CallFault::Raise(VmError::StackOverflow));
            };
            Ok(StagedCall::Native {
                rt,
                callee_reg,
                staged,
            })
        }
        CallProbe::Miss => call_scatter_miss(
            x,
            roots,
            pc,
            size,
            if CACHE { Some(fb) } else { None },
            callee_reg,
            callee,
            values,
        ),
    }
}

#[inline(always)]
pub fn load_operator(
    ctx: &mut Ctx<'_>,
    regs: Regs,
    recv_reg: i32,
    name_idx: usize,
    load_fb: usize,
    callee_reg: i32,
) -> Result<(), CallFault> {
    let heap = ctx.heap();
    let recv = regs.get(recv_reg, heap);
    let feedback = regs.frame_header().feedback(heap);
    if let Some(vector) = feedback
        && let LoadProbe::Value(callee) = InlineCache::probe_load(
            heap,
            Site {
                vector,
                slot: load_fb,
            },
            recv,
        )
    {
        regs.set(callee_reg, callee);
        return Ok(());
    }
    let realm = ctx.realm();
    if let Some(vector) = feedback
        && let LoadProbe::Value(callee) = InlineCache::probe_primitive(
            heap,
            Site {
                vector,
                slot: load_fb,
            },
            recv,
            realm,
        )
    {
        regs.set(callee_reg, callee);
        return Ok(());
    }
    if feedback.is_none_or(|vector| vector.is_megamorphic(heap, load_fb)) {
        let base = ctx.frame_base();
        let name = ctx
            .stack()
            .callable(heap, base)
            .constant_slot_name(heap, name_idx);
        if let LoadProbe::Value(callee) = InlineCache::probe_stub_load(heap, recv, name, realm) {
            regs.set(callee_reg, callee);
            return Ok(());
        }
    }
    resolve_operator(ctx, regs, recv_reg, name_idx, load_fb, callee_reg)
}

#[cold]
#[inline(never)]
fn resolve_operator(
    ctx: &mut Ctx<'_>,
    regs: Regs,
    recv_reg: i32,
    name_idx: usize,
    load_fb: usize,
    callee_reg: i32,
) -> Result<(), CallFault> {
    let vm = ctx.vm();
    let state = ctx.state();
    let base = ctx.frame_base();
    let realm = ctx.realm();
    state.handle_scope(|scope| {
        let heap = ctx.heap_mut();
        let recv = scope.handle(regs.get(recv_reg, heap));
        let name = scope.handle(
            state
                .stack()
                .callable(heap, base)
                .constant_slot_name(heap, name_idx),
        );
        let identity =
            InlineCache::origin(heap, recv.get(heap), realm).map(|(id, _)| scope.handle(id));
        // Primitive operators resolve in the executing realm; nullish
        // receivers use the realm's object prototype; objects are ordinary.
        let (holder, receiver) = if let Some(kind) = realm.and_then(|realm| {
            recv.get(heap)
                .primitive_kind(heap)
                .map(|kind| (realm, kind))
        }) {
            let (realm, kind) = kind;
            let prototype = scope.handle(
                realm
                    .primitive_prototype(heap, kind)
                    .expect("primitive traits"),
            );
            (prototype, recv)
        } else if recv.get(heap).is_nullish(heap) {
            let prototype = scope.handle(
                realm
                    .map(|realm| realm.object_prototype.get(heap))
                    .unwrap_or_else(|| heap.known().object_prototype.get(heap))
                    .erase(),
            );
            (prototype, recv)
        } else {
            (recv, recv)
        };
        let (mut value, mut feedback) = match Object::get_property_with_feedback(
            vm,
            heap,
            state,
            &scope,
            GetRequest {
                holder,
                receiver,
                key: name.erase(),
                realm,
                identity,
                on_miss: MissMode::Undefined,
            },
        ) {
            Ok(pair) => pair,
            Err(Thrown) => return Err(CallFault::Threw),
        };
        let mut guard_map = None;
        // Shared-realm objects lack Kette operators; fall back to the realm prototype.
        if let Some(realm) = realm
            && !recv.get(heap).is_nullish(heap)
            && value.get(heap) == heap.known().undefined.get(heap).erase()
        {
            let prototype = scope.handle(realm.object_prototype.get(heap).erase());
            let (fb_val, fb_info) = match Object::get_property_with_feedback(
                vm,
                heap,
                state,
                &scope,
                GetRequest {
                    holder: prototype,
                    receiver,
                    key: name.erase(),
                    realm: Some(realm),
                    identity,
                    on_miss: MissMode::Undefined,
                },
            ) {
                Ok(pair) => pair,
                Err(Thrown) => return Err(CallFault::Threw),
            };
            value = fb_val;
            if !matches!(fb_info, LoadFeedback::NonExistent { .. }) {
                guard_map = match &fb_info {
                    LoadFeedback::Field { holder, .. } | LoadFeedback::Parent { holder, .. } => {
                        Some(scope.handle(holder.get(heap).map(heap)))
                    }
                    _ => Some(scope.handle(realm.object_prototype.get(heap).map(heap))),
                };
                feedback = fb_info;
            }
        }
        let regs = Regs::on_stack(state.stack(), base);
        regs.set(callee_reg, value.get(heap));
        if let (Some(vector), Some(identity)) = (
            state
                .stack()
                .frame_header(base)
                .feedback(heap)
                .map(|vector| scope.handle(vector)),
            identity,
        ) {
            InlineCache::record_load(
                heap,
                &scope,
                Site {
                    vector,
                    slot: load_fb,
                },
                LoadRecord {
                    identity,
                    name,
                    feedback,
                    cache_non_existent: realm.is_none(),
                    guard_map,
                },
            );
        }
        Ok(())
    })
}

#[allow(clippy::too_many_arguments)]
#[inline(always)]
pub fn call_window_start<'a, const STRIDE: usize>(
    x: &'a Ctx<'_>,
    regs: Regs,
    roots: RootsArg<'_>,
    pc: usize,
    fb: usize,
    callee_reg: i32,
    callee: Value<'a>,
    base: i32,
    count: usize,
) -> Result<StagedCall, CallFault> {
    let size = (if STRIDE == 2 { 2 } else { 1 }) + STRIDE * const { Opcode::Call.operands().len() };
    let staged = x.stack().window(x.frame_base(), base, count);
    let probe = match regs.frame_header().feedback(x.heap()) {
        Some(v) => v.probe_call(x.heap(), fb, callee, x.runtime_id()),
        None => CallProbe::Miss,
    };
    match probe {
        CallProbe::Bytecode(CallHit {
            target,
            info,
            context,
            code,
        }) => push_callee_frame::<true>(
            x,
            roots,
            pc,
            size,
            Callee {
                callable: target,
                info,
                context,
                code,
            },
            staged,
        ),
        CallProbe::Native(rt) => Ok(StagedCall::Native {
            rt,
            callee_reg,
            staged,
        }),
        CallProbe::Miss => call_window_miss(x, roots, pc, size, fb, callee_reg, callee, staged),
    }
}

#[cold]
#[inline(never)]
pub fn proxy_apply_staged(x: &mut Ctx<'_>, callee_reg: i32, staged: Args) -> Acc {
    let vm = x.vm();
    let state = x.state();
    let stack = state.stack();
    let base = x.frame_base();
    let runtime = x.runtime();
    state.handle_scope(|scope| {
        let heap = x.heap_mut();
        let callee = scope
            .cast::<ProxyObject>(heap, stack.reg(heap, base, callee_reg))
            .expect("proxy callee");
        let args = scope.stage_args(staged);
        Acc::from_result(Proxy::apply(vm, heap, state, callee, args))
    })
}

pub fn bound_apply_staged(x: &mut Ctx<'_>, callee_reg: i32, staged: Args) -> Acc {
    let vm = x.vm();
    let state = x.state();
    let stack = state.stack();
    let base = x.frame_base();
    let runtime = x.runtime();
    state.handle_scope(|scope| {
        let heap = x.heap_mut();
        let callee = scope.handle(stack.reg(heap, base, callee_reg));
        let staged = scope.stage_args(staged);
        let forwarded: Vec<Handle<'_, Dynamic>> = (1..staged.len())
            .map(|index| staged.get_handle(heap, index))
            .collect();
        Acc::from_result(HostCtx::enter_bound(
            vm, runtime, heap, state, callee, &forwarded, None,
        ))
    })
}

fn construct_cache_record(
    heap: &mut Heap,
    roots: &WellKnown,
    state: &ThreadState,
    scope: &HandleScope<'_>,
    callee: Handle<'_, Object>,
    obj: Handle<'_, Object>,
) {
    // Allocate the table before capturing any unrooted references below.
    state.construct_cache_ensure_table(heap);

    let map = obj.get(heap).map(heap);
    let proto_name = roots.strings.prototype.get(heap);
    let closure_map = callee.get(heap).map(heap);
    let mut found = None;
    for d in closure_map.as_ref().descriptors() {
        if d.name(heap).raw() == proto_name.raw() && !d.flags().is_accessor() {
            found = Some(d.offset());
            break;
        }
    }
    let Some(offset) = found else { return };
    let proto_word = callee.get(heap).slot(heap, offset).get(heap);
    if !proto_word.is_strong_ptr() {
        return;
    }
    let proto = scope.handle(proto_word);

    state.construct_cache_insert(heap, callee.get(heap), proto.get(heap), offset, map);
}

// --- construct ---

pub enum ConstructStart {
    Frame,
    Native(NativeIndex),
    Slow,
}

#[inline(always)]
pub fn try_alloc_with_slots<'h>(
    heap: &'h Heap,
    map: HeapRef<'h, Map>,
    capacity: usize,
) -> Option<HeapRef<'h, Object>> {
    if capacity == 0 {
        return heap.try_alloc(ObjectInit::new(map));
    }
    heap.try_alloc_then(HoleArrayInit { len: capacity }, |slots| {
        ObjectInit::new(map).with_slots(slots)
    })
}

#[inline(always)]
fn try_new_construct_receiver<'h>(
    heap: &'h Heap,
    state: &ThreadState,
    callee: Value<'h>,
) -> Option<HeapRef<'h, Object>> {
    let callee_obj = callee.get_as::<Object>(heap)?;
    let capacity = callee_obj
        .callable_info(heap)
        .map_or(0, |info| info.expected_slots());
    let map = state.construct_initial_map(heap, callee_obj)?;
    if map.value_slot_count() > capacity {
        return None;
    }
    try_alloc_with_slots(heap, map, capacity)
}

fn construct_receiver_args(
    x: &mut Ctx<'_>,
    base: usize,
    args_base: i32,
    count: usize,
    derived: bool,
    callee_reg: i32,
) -> Result<Args, CallFault> {
    let state = x.state();
    let base = x.frame_base();
    if !derived {
        let top = state.stack().top();
        let heap = x.heap_mut();
        let Some(staged) = state.stack().reserve_construct(heap, count) else {
            return Err(CallFault::Raise(VmError::StackOverflow));
        };
        // Re-read after reservation in case stack growth moved the buffer.
        let callee = state.stack().reg(heap, base, callee_reg);
        if let Some(receiver) = try_new_construct_receiver(heap, state, callee) {
            state
                .stack()
                .copy_construct_args(staged, base, args_base, count);
            staged.set_staged(0, receiver.erase());
            return Ok(staged);
        }
        state.stack().set_top(top);
    }
    let vm = x.vm();
    let roots = vm.known();
    state.handle_scope(|scope| {
        let heap = x.heap_mut();
        let receiver: Handle<'_, Dynamic> = if derived {
            roots.the_hole.get_handle(heap, &scope).erase()
        } else {
            let callee_word = state.stack().reg(heap, base, callee_reg);
            let Some(callee) = scope.cast::<Object>(heap, callee_word) else {
                return Err(CallFault::Raise(VmError::NotCallable));
            };
            if let Some(map) = state.construct_initial_map(heap, callee.get(heap)) {
                let map = scope.handle(map);
                let expected = callee
                    .get(heap)
                    .as_ref()
                    .callable_info(heap)
                    .map_or(0, |info| info.as_ref().expected_slots());
                let capacity = expected.max(map.get(heap).value_slot_count());
                let mut init = ObjectInit::new(map);
                if capacity > 0 {
                    init =
                        init.with_slots(heap.alloc_handle(&scope, HoleArrayInit { len: capacity }));
                }
                heap.alloc_handle(&scope, init).erase()
            } else {
                let obj = match Object::create_construct_receiver_value(
                    vm,
                    heap,
                    state,
                    callee.erase(),
                ) {
                    Ok(obj) => obj,
                    Err(_) => return Err(CallFault::Threw),
                };
                let obj = scope.handle(obj);
                let obj: Handle<'_, Object> = scope
                    .cast::<Object>(heap, obj.get(heap))
                    .expect("receiver is an object");
                construct_cache_record(heap, roots, state, &scope, callee, obj);
                scope.handle(obj.get(heap).erase())
            }
        };
        let Some(staged) =
            state
                .stack()
                .stage_construct(heap, base, receiver.get(heap), args_base, count)
        else {
            return Err(CallFault::Raise(VmError::StackOverflow));
        };
        Ok(staged)
    })
}

pub fn construct_start(
    x: &mut Ctx<'_>,
    pc: usize,
    size: usize,
    regs: Regs,
    callee_reg: i32,
    args_base: i32,
    count: usize,
) -> Result<ConstructStart, CallFault> {
    let callee_word = regs.get(callee_reg, x.heap());
    let heap = x.heap();
    if !callee_word
        .as_heap_object()
        .is_some_and(|o| o.map(heap).kind().is_constructor())
    {
        return Ok(ConstructStart::Slow);
    }
    let kind = match callee_word.call_target(heap) {
        Some(CallTarget::Native(rt)) => return Ok(ConstructStart::Native(rt)),
        Some(CallTarget::Bytecode { kind, .. }) => kind,
        _ => return Ok(ConstructStart::Slow),
    };
    let derived = kind.is_derived_class_constructor();
    if !derived && kind != FunctionKind::Normal && kind != FunctionKind::BaseClassConstructor {
        return Ok(ConstructStart::Slow);
    }
    let base = x.frame_base();
    let staged = construct_receiver_args(x, base, args_base, count, derived, callee_reg)?;
    // Re-read callee after receiver allocation/stack growth.
    let callee_word = x.stack().reg(x.heap(), base, callee_reg);
    let Some(CallTarget::Bytecode {
        target,
        info,
        context,
        code,
        kind,
    }) = callee_word.call_target(x.heap())
    else {
        return Ok(ConstructStart::Slow);
    };
    let derived = kind.is_derived_class_constructor();
    if !derived && kind != FunctionKind::Normal && kind != FunctionKind::BaseClassConstructor {
        return Ok(ConstructStart::Slow);
    }
    let cross_runtime = code.as_ref().runtime() != x.runtime_id();
    #[cfg(feature = "jit")]
    if x.vm().jit().is_registered()
        && let Some(entry) = info.jit_entry()
    {
        x.vm().jit().note_call(x.heap(), entry);
    }
    let Some(frame) = x.stack().push_frame(
        x.heap(),
        x.caller_meta(pc + size, size),
        Callee {
            callable: target,
            info,
            context,
            code,
        },
        callee_word,
        staged,
        cross_runtime,
    ) else {
        return Err(CallFault::Raise(VmError::StackOverflow));
    };
    x.switch_frame_code(
        frame.base,
        code.as_ptr(),
        code.as_ref().runtime(),
        cross_runtime,
    );
    Ok(ConstructStart::Frame)
}

pub fn construct_native<'a>(
    x: &'a mut Ctx<'_>,
    rt: NativeIndex,
    callee_reg: i32,
    args_base: i32,
    count: usize,
) -> VmResult<Value<'a>> {
    let vm = x.vm();
    let (f, leaf) = vm.native_entry(rt);
    let state = x.state();
    let base = x.frame_base();
    let stack = state.stack();
    let staged = {
        let heap = x.heap();
        stack.stage_construct(heap, base, stack.undefined_word(heap), args_base, count)
    };
    let Some(args) = staged else {
        bail!(x.heap_mut(), state, VmError::StackOverflow);
    };
    let runtime = x.runtime();
    if leaf {
        let saved = stack.top();
        let bump = stack.rooting_top(args);
        if let Some(top) = bump {
            stack.set_top(top);
        }
        let v = {
            let heap = x.heap_mut();
            let callee = stack.reg_handle(base, callee_reg);
            let receiver = args.get_handle(heap, 0);
            let info = CallInfo::new(Some(callee), receiver, Some(callee));
            let nctx = HostCtx::new(vm, runtime, heap, state);
            f(nctx, info, args.slice_from(1))
        };
        if bump.is_some() {
            stack.set_top(saved);
        }
        v
    } else {
        // Stage in handle block since the constructor may re-enter and grow the stack.
        state.handle_scope(|scope| {
            let heap = x.heap_mut();
            let staged = scope.stage_args(args);
            let callee = scope.handle(stack.reg_handle(base, callee_reg).get(heap));
            let receiver = staged.get_handle(heap, 0);
            let info = CallInfo::new(Some(callee), receiver, Some(callee));
            let nctx = HostCtx::new(vm, runtime, heap, state);
            f(nctx, info, staged.slice_from(1))
        })
    }
}
