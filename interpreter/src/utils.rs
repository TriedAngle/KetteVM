use crate::{Ctx, Regs, RootsArg};
use bytecode::Opcode;
#[cfg(feature = "jit")]
use core::ptr::NonNull;
#[cfg(feature = "jit")]
use vm_core::JitCode;
use vm_core::{
    Acc, Args, CallHit, CallInfo, CallProbe, CallRecord, CallTarget, Callee, ErasedRuntimeState,
    Errors, FeedbackVector, FunctionKind, GetRequest, Handle, HandleScope, HandleSlice, Heap,
    HostCtx, InlineCache, LoadFeedback, LoadProbe, LoadRecord, MissMode, NativeIndex, Object,
    Proxy, ProxyObject, Result as VmResult, Site, Tagged, ThreadState, Thrown, VM, Value, VmError,
    WellKnown, bail,
};

/// Invoke a native function object from `execute`: `args` is the call
/// window (receiver at element 0), `callable` is the function object.
pub fn call_native_target<'a>(
    vm: &'a VM,
    runtime: &dyn ErasedRuntimeState,
    heap: &'a mut Heap,
    state: &'a ThreadState,
    rt: NativeIndex,
    callable: Handle<'_, Value>,
    args: HandleSlice<'_>,
    new_target: Option<Handle<'a, Value>>,
) -> VmResult<Tagged<'a, Value>> {
    let f = vm.native(rt);
    // Safety: the runtime state is owned by the VM, which outlives this call.
    let runtime: &'a dyn ErasedRuntimeState = unsafe { core::mem::transmute(runtime) };
    let receiver = args
        .get(0)
        .unwrap_or_else(|| heap.known().undefined.root_handle().erase());
    let nctx = HostCtx::new(vm, runtime, heap, state);
    f(
        nctx,
        CallInfo::new(Some(callable), receiver, new_target),
        args.slice_from(1).as_args(),
    )
}

/// The outcome of a call-site start helper.
pub enum StagedCall {
    /// a frame was pushed and made current: enter it at pc 0
    Frame,
    /// a frame was pushed and the callee has a compiled native entry
    #[cfg(feature = "jit")]
    Jit { code: NonNull<JitCode> },
    /// a rooted argument window for a runtime callee; `callee_reg` is the
    /// callee's register in the current frame
    Native {
        rt: NativeIndex,
        callee_reg: i32,
        staged: Args,
    },
    /// a proxy apply over a staged window
    Proxy { callee_reg: i32, staged: Args },
    /// a bound function over a staged window
    Bound { callee_reg: i32, staged: Args },
}

/// Enter a compiled native body on the live interpreter frame.
///
/// The JIT entry ABI is not wired up yet; this is the single transition
/// point that will tail-call the machine-code entry.
#[cfg(feature = "jit")]
#[cold]
#[inline(never)]
pub fn enter_compiled(_ctx: &mut Ctx<'_>, _code: NonNull<JitCode>) -> ! {
    unimplemented!("compiled JIT entry is not implemented yet")
}

/// Why a call/construct fast path could not produce a staged call.
#[derive(Copy, Clone, Debug)]
pub enum CallFault {
    /// A guest exception is already pending.
    Threw,
    /// Materialize this engine error at the call boundary.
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

/// Push a callee frame (facts from a `CallTarget::Bytecode` destructure
/// or a call-IC hit; the caller is the current frame) and switch to it.
/// Entry is at pc 0 with the accumulator seeded undefined.
#[inline(always)]
pub fn push_callee_frame<'a>(
    x: &'a Ctx<'_>,
    roots: RootsArg<'_>,
    pc: usize,
    size: usize,
    callee: Callee<'_>,
    args: Args,
) -> Result<StagedCall, CallFault> {
    let meta = x.caller_meta(pc + size, pc);
    let heap = x.heap();
    let undefined = roots.undefined.get(heap).erase();
    #[cfg(feature = "jit")]
    let jit_entry = callee.info.jit_entry();
    // Safety: JIT entries are VM-owned and outlive every callable reference.
    #[cfg(feature = "jit")]
    let jit = jit_entry.and_then(|entry| unsafe { entry.as_ref() }.code());
    #[cfg(feature = "jit")]
    if let Some(entry) = jit_entry {
        x.vm().jit().note_call(heap, entry);
    }
    // the pushed frame's code, straight from the callee's info:
    // `push_frame` does not allocate, so it cannot go stale
    let bytecode = callee.info.as_ref().code(heap).expect("bytecode callee");
    let Some(frame) = x.stack().push_frame(heap, meta, callee, undefined, args) else {
        return Err(CallFault::Raise(VmError::StackOverflow));
    };
    x.switch_frame_code(frame.base, bytecode.as_ptr(), bytecode.as_ref().runtime());
    #[cfg(feature = "jit")]
    x.set_jit_entry(jit_entry);
    #[cfg(feature = "jit")]
    if let Some(code) = jit {
        return Ok(StagedCall::Jit { code });
    }
    Ok(StagedCall::Frame)
}

/// Push with parameters as values: stored straight into the callee's
/// parameter slots, no intermediate staging window.
#[inline(always)]
pub fn push_callee_frame_values<'a>(
    x: &'a Ctx<'_>,
    roots: RootsArg<'_>,
    pc: usize,
    size: usize,
    callee: Callee<'_>,
    values: &[Tagged<'_, Value>],
) -> Result<StagedCall, CallFault> {
    let meta = x.caller_meta(pc + size, pc);
    let heap = x.heap();
    let undefined = roots.undefined.get(heap).erase();
    #[cfg(feature = "jit")]
    let jit_entry = callee.info.jit_entry();
    // Safety: JIT entries are VM-owned and outlive every callable reference.
    #[cfg(feature = "jit")]
    let jit = jit_entry.and_then(|entry| unsafe { entry.as_ref() }.code());
    #[cfg(feature = "jit")]
    if let Some(entry) = jit_entry {
        x.vm().jit().note_call(heap, entry);
    }
    let bytecode = callee.info.as_ref().code(heap).expect("bytecode callee");
    let Some(frame) = x
        .stack()
        .push_frame_values(heap, meta, callee, undefined, values)
    else {
        return Err(CallFault::Raise(VmError::StackOverflow));
    };
    x.switch_frame_code(frame.base, bytecode.as_ptr(), bytecode.as_ref().runtime());
    #[cfg(feature = "jit")]
    x.set_jit_entry(jit_entry);
    #[cfg(feature = "jit")]
    if let Some(code) = jit {
        return Ok(StagedCall::Jit { code });
    }
    Ok(StagedCall::Frame)
}

/// The IC-miss resolution (cold): walk the callee's target and record
/// the hit; the result feeds `resolve_target` like a probe hit.
#[cold]
#[inline(never)]
pub fn call_target_miss<'a>(
    heap: &'a Heap,
    feedback: Option<Tagged<'a, FeedbackVector>>,
    fb: Option<usize>,
    callee: Tagged<'a, Value>,
) -> Option<CallTarget<'a>> {
    let target = callee.call_target(heap);
    match &target {
        Some(CallTarget::Native(rt)) => {
            if let (Some(vector), Some(fb)) = (feedback, fb) {
                vector.record_call(heap, fb, callee, CallRecord::Native(*rt));
            }
        }
        Some(CallTarget::Bytecode { target, info, .. }) => {
            if let (Some(vector), Some(fb)) = (feedback, fb)
                && target.erase().ptr_eq(callee)
            {
                vector.record_call(heap, fb, callee, CallRecord::Bytecode(*info));
            }
        }
        None | Some(CallTarget::Proxy(_)) | Some(CallTarget::Bound { .. }) => {}
    }
    target
}

/// Resolve a walked target over an already-staged argument window —
/// the cold path (IC miss, `CallNoFeedback`): class constructors and
/// non-callables raise (as `Err`), bytecode pushes through the shared
/// helper, natives and proxies carry their staged window into the
/// exclusive phase. The hot probe arms bypass this and act on the
/// `CallHit` fields directly.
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
            kind,
            ..
        }) => {
            if kind.is_class_constructor() {
                return Err(CallFault::Raise(VmError::ClassConstructorCalled));
            }
            push_callee_frame(
                x,
                roots,
                pc,
                size,
                Callee {
                    callable: target.erase(),
                    info,
                    context: context.erase(),
                },
                staged,
            )
        }
    }
}

/// The scattered call start (`CallMethodN` / `CallFunctionN`):
/// eagerly-read operand values, shared context. `METHOD` selects the
/// method form (and its extra operand); everything up to the rooted
/// or consumed words is allocation-free.
#[allow(clippy::too_many_arguments)]
#[inline(always)]
pub fn call_scatter_start<'a, const STRIDE: usize, const METHOD: bool>(
    x: &'a Ctx<'_>,
    roots: RootsArg<'_>,
    pc: usize,
    fb: usize,
    callee_reg: i32,
    callee: Tagged<'a, Value>,
    recv: Tagged<'a, Value>,
    args: &[Tagged<'a, Value>],
) -> Result<StagedCall, CallFault> {
    let size = (if STRIDE == 2 { 2 } else { 1 }) + STRIDE * (2 + METHOD as usize + args.len());
    call_scatter_start_sized::<STRIDE, METHOD, true>(
        x, roots, pc, size, fb, callee_reg, callee, recv, args,
    )
}

/// [`call_scatter_start`] with the caller instruction's byte size and an
/// optional call-target feedback site, for fused opcodes whose operand
/// count differs from the call opcodes.
#[allow(clippy::too_many_arguments)]
#[inline(always)]
pub fn call_scatter_start_sized<'a, const STRIDE: usize, const METHOD: bool, const CACHE: bool>(
    x: &'a Ctx<'_>,
    roots: RootsArg<'_>,
    pc: usize,
    size: usize,
    fb: usize,
    callee_reg: i32,
    callee: Tagged<'a, Value>,
    recv: Tagged<'a, Value>,
    args: &[Tagged<'a, Value>],
) -> Result<StagedCall, CallFault> {
    // parameter payload: [receiver, args..]
    let mut window = [recv; 3];
    window[1..1 + args.len()].copy_from_slice(args);
    let values = &window[..1 + args.len()];
    let probe = if CACHE {
        match x.feedback_ref(x.heap()) {
            Some(v) => v.probe_call(x.heap(), fb, callee),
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
            kind,
        }) => {
            if kind.is_class_constructor() {
                return Err(CallFault::Raise(VmError::ClassConstructorCalled));
            }
            push_callee_frame_values(
                x,
                roots,
                pc,
                size,
                Callee {
                    callable: target.erase(),
                    info,
                    context: context.erase(),
                },
                values,
            )
        }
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
        CallProbe::Miss => {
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
                    if CACHE { Some(fb) } else { None },
                    callee,
                ),
                staged,
            )
        }
    }
}

/// Resolve the receiver's operator method into `callee_reg`.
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
    let feedback = ctx.feedback_ref(heap);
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
    let base = ctx.frame_base();
    let name = ctx
        .stack()
        .callable(heap, base)
        .constant_slot_name(heap, name_idx);
    if let LoadProbe::Value(callee) = InlineCache::probe_stub_load(heap, recv, name, realm) {
        regs.set(callee_reg, callee);
        return Ok(());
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
            InlineCache::origin(heap, recv.as_tagged(heap), realm).map(|(id, _)| scope.handle(id));
        // Primitive operators resolve in the executing realm; nullish
        // receivers use the realm's object prototype; objects are ordinary.
        let (holder, receiver) = if let Some(kind) = realm.and_then(|realm| {
            recv.as_tagged(heap)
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
        } else if recv.as_tagged(heap).is_nullish(heap) {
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
        // Objects from the shared realm (function objects, wrappers, and
        // primitive prototypes) do not carry Kette operator methods. Fall
        // back to the Kette object prototype when the receiver chain misses.
        if let Some(realm) = realm
            && !recv.as_tagged(heap).is_nullish(heap)
            && value.as_tagged(heap) == heap.known().undefined.get(heap).erase()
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
                        Some(scope.handle(holder.as_tagged(heap).map(heap)))
                    }
                    _ => Some(scope.handle(realm.object_prototype.get(heap).map(heap))),
                };
                feedback = fb_info;
            }
        }
        let regs = Regs::on_stack(state.stack(), base);
        regs.set(callee_reg, value.as_tagged(heap));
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

/// The contiguous-window call start (`Call`): the window lives in the
/// caller's frame (already rooted), so no staging is needed.
#[allow(clippy::too_many_arguments)]
#[inline(always)]
pub fn call_window_start<'a, const STRIDE: usize>(
    x: &'a Ctx<'_>,
    roots: RootsArg<'_>,
    pc: usize,
    fb: usize,
    callee_reg: i32,
    callee: Tagged<'a, Value>,
    base: i32,
    count: usize,
) -> Result<StagedCall, CallFault> {
    let size = (if STRIDE == 2 { 2 } else { 1 }) + STRIDE * const { Opcode::Call.operands().len() };
    let staged = x.stack().window(x.frame_base(), base, count);
    let probe = match x.feedback_ref(x.heap()) {
        Some(v) => v.probe_call(x.heap(), fb, callee),
        None => CallProbe::Miss,
    };
    match probe {
        CallProbe::Bytecode(CallHit {
            target,
            info,
            context,
            kind,
        }) => {
            if kind.is_class_constructor() {
                return Err(CallFault::Raise(VmError::ClassConstructorCalled));
            }
            push_callee_frame(
                x,
                roots,
                pc,
                size,
                Callee {
                    callable: target.erase(),
                    info,
                    context: context.erase(),
                },
                staged,
            )
        }
        CallProbe::Native(rt) => Ok(StagedCall::Native {
            rt,
            callee_reg,
            staged,
        }),
        CallProbe::Miss => resolve_target(
            x,
            roots,
            pc,
            size,
            callee_reg,
            call_target_miss(x.heap(), x.feedback_ref(x.heap()), Some(fb), callee),
            staged,
        ),
    }
}

/// Apply a callable proxy over a staged window. The window is copied to
/// the handle block first: the proxy trap may re-enter and grow the stack.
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
        let forwarded: Vec<Handle<'_, Value>> = (1..staged.len())
            .map(|index| staged.get_handle(heap, index))
            .collect();
        Acc::from_result(HostCtx::enter_bound(
            vm, runtime, heap, state, callee, &forwarded, None,
        ))
    })
}

/// Cache the synthesized-receiver map for a closure (identity-keyed),
/// so subsequent `new` calls can allocate directly.
fn construct_cache_record(
    heap: &mut Heap,
    roots: &WellKnown,
    state: &ThreadState,
    scope: &HandleScope<'_>,
    callee: Handle<'_, Object>,
    obj: Handle<'_, Object>,
) {
    // The first-use cache-table allocation may collect; take it before
    // capturing any words that must survive the allocations below.
    state.construct_cache_ensure_table(heap);

    let map = obj.as_tagged(heap).map(heap);
    // find the closure's `.prototype` data-property slot
    let proto_name = roots.strings.prototype.get(heap);
    let closure_map = callee.as_tagged(heap).map(heap);
    let mut found = None;
    for d in closure_map.as_ref().descriptors() {
        if d.name(heap).raw() == proto_name.raw() && !d.flags().is_accessor() {
            found = Some(d.offset());
            break;
        }
    }
    let Some(offset) = found else { return };
    let proto_word = callee.as_tagged(heap).slot(heap, offset).get(heap);
    if !proto_word.is_strong_ptr() {
        return; // non-object prototype: ES falls back, stays uncached
    }
    let proto = scope.handle(proto_word);

    // Allocation-free from here: insert the cache entry through the
    // already-anchored words.
    state.construct_cache_insert(
        heap,
        callee.as_tagged(heap),
        proto.as_tagged(heap),
        offset,
        map,
    );
}

// --- construct ---

/// Outcome of a `Construct` fast-path attempt.
pub enum ConstructStart {
    /// a constructor frame was pushed (the receiver cache already points
    /// at it); `op_return` applies the receiver fixup on the way out
    Frame,
    /// a native constructor: call it directly with `new_target` set
    Native(NativeIndex),
    /// not an ordinary function constructor: take the general path
    Slow,
}

/// Synthesize the `this` (or stage the hole for a derived constructor)
/// and stage the `[receiver, args...]` parameter window at the stack top.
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
        // Read the callee after the reservation: a grow may have moved the
        // stack, so the caller's `regs` view is no longer valid.
        let callee = state.stack().reg_handle(base, callee_reg);
        if let Some(receiver) = heap.try_new_construct_receiver(state, callee) {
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
        let receiver: Handle<'_, Value> = if derived {
            roots.the_hole.get_handle(heap, &scope).erase()
        } else {
            let callee_word = state.stack().reg(heap, base, callee_reg);
            let Some(callee) = scope.cast::<Object>(heap, callee_word) else {
                return Err(CallFault::Raise(VmError::NotCallable));
            };
            if let Some(map) = state.construct_initial_map(heap, callee.as_tagged(heap)) {
                // identity-keyed initial-map cache hit: allocate directly,
                // with the parser's slot estimate as headroom
                let map = scope.handle(map);
                let expected = callee
                    .as_tagged(heap)
                    .as_ref()
                    .callable_info(heap)
                    .map_or(0, |info| info.as_ref().expected_slots());
                let capacity = expected;
                scope.handle(heap.new_object_prealloc(&scope, map, capacity).erase())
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
                    .cast::<Object>(heap, obj.as_tagged(heap))
                    .expect("receiver is an object");
                construct_cache_record(heap, roots, state, &scope, callee, obj);
                scope.handle(obj.as_tagged(heap).erase())
            }
        };
        let Some(staged) = state.stack().stage_construct(
            heap,
            base,
            receiver.as_tagged(heap).erase(),
            args_base,
            count,
        ) else {
            return Err(CallFault::Raise(VmError::StackOverflow));
        };
        Ok(staged)
    })
}

/// The `Construct` fast path: constructible bytecode callees push their
/// frame directly (receiver synthesis cached per closure); native
/// constructors are called with `new_target`; everything else falls back
/// to `cold::construct` in `slow_construct`.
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
    // The receiver synthesis may have collected or moved the stack: re-read
    // the callee from the current register window and walk its target again.
    let callee_word = x.stack().reg(x.heap(), base, callee_reg);
    let Some(CallTarget::Bytecode {
        target,
        info,
        context,
        kind,
        ..
    }) = callee_word.call_target(x.heap())
    else {
        return Ok(ConstructStart::Slow);
    };
    let derived = kind.is_derived_class_constructor();
    if !derived && kind != FunctionKind::Normal && kind != FunctionKind::BaseClassConstructor {
        return Ok(ConstructStart::Slow);
    }
    let bytecode = info.as_ref().code(x.heap()).expect("bytecode callee");
    #[cfg(feature = "jit")]
    let jit_entry = info.jit_entry();
    #[cfg(feature = "jit")]
    if let Some(entry) = jit_entry {
        x.vm().jit().note_call(x.heap(), entry);
    }
    let Some(frame) = x.stack().push_frame(
        x.heap(),
        x.caller_meta(pc + size, pc),
        Callee {
            callable: target.erase(),
            info,
            context: context.erase(),
        },
        callee_word,
        staged,
    ) else {
        return Err(CallFault::Raise(VmError::StackOverflow));
    };
    x.switch_frame_code(frame.base, bytecode.as_ptr(), bytecode.as_ref().runtime());
    #[cfg(feature = "jit")]
    x.set_jit_entry(jit_entry);
    Ok(ConstructStart::Frame)
}

/// Invoke a native constructor: `undefined` receiver at the window's
/// element 0, `new_target` rooted over the callee register.
pub fn construct_native<'a>(
    x: &'a mut Ctx<'_>,
    rt: NativeIndex,
    callee_reg: i32,
    args_base: i32,
    count: usize,
) -> VmResult<Tagged<'a, Value>> {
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
        // The constructor may re-enter and move the stack: keep its handles
        // in the handle block.
        state.handle_scope(|scope| {
            let heap = x.heap_mut();
            let staged = scope.stage_args(args);
            let callee = scope.handle(stack.reg_handle(base, callee_reg).as_tagged(heap));
            let receiver = staged.get_handle(heap, 0);
            let info = CallInfo::new(Some(callee), receiver, Some(callee));
            let nctx = HostCtx::new(vm, runtime, heap, state);
            f(nctx, info, staged.slice_from(1))
        })
    }
}
