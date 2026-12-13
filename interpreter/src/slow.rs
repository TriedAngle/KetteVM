use crate::{FloatReg, Ops, Regs, RootsArg};
use bytecode::{Opcode, PropertyFlags};
#[cfg(not(feature = "fast"))]
use handler_derive::handler_loop_match as handler;
#[cfg(feature = "fast")]
use handler_derive::handler_tail_call as handler;
use vm_core::{
    AccessorInfo, AccessorPair, Args, CallInfo, Compare, ContextInit, ContextObject, Convert,
    DefineRequest, DenseString, Errors, FixedArray, GetRequest, Handle, HandleScope, Heap, Hint,
    Hit, HostCtx, InlineCache, Key, LanguageMode, LoadRecord, Lookup, LookupMode, MissMode, Object,
    ParentMode, PartialDescriptor, PropertyDescriptor, Prototype, Proxy, ProxyObject, Range, Realm,
    SetApplied, SetRequest, Site, SlotName, Smi, StoreKind, StoreOp, StoreProbe, StoreSemantics,
    StringRef, Tagged, ThreadState, Thrown, VM, Value, VmError, bail, extend_lifetime,
    global_lexical_get, global_lexical_get_in, global_lexical_set, global_lexical_set_in,
    record_global_lexical,
};

#[cfg(not(feature = "fast"))]
use crate::{Acc, Ctx};
#[cfg(feature = "fast")]
use crate::{Acc, Ctx, TableArg, throw_dispatch};
#[cfg(feature = "fast")]
use crate::{
    acc, call_enter, dispatch, dispatch_frame, float, ip, next, pc, reenter, regs, set_acc,
    set_acc_result, set_acc_smi, set_float, tail,
};

#[inline(always)]
pub fn add_body<'a>(
    vm: &'a VM,
    heap: &'a mut Heap,
    state: &'a ThreadState,
    scope: &HandleScope<'_>,
    roots: RootsArg<'_>,
    lhs: Handle<'_, Value>,
    rhs: Handle<'_, Value>,
) -> vm_core::Result<Tagged<'a, Value>> {
    let lhs = scope.handle(Object::to_primitive(vm, heap, state, lhs, Hint::Default)?);
    let rhs = scope.handle(Object::to_primitive(vm, heap, state, rhs, Hint::Default)?);
    if StringRef::try_from(heap, lhs.as_tagged(heap)).is_some()
        || StringRef::try_from(heap, rhs.as_tagged(heap)).is_some()
    {
        let a = scope.handle(Convert::to_string(vm, heap, state, scope, lhs)?);
        let b = scope.handle(Convert::to_string(vm, heap, state, scope, rhs)?);
        Ok(DenseString::concat(heap, scope, a, b)
            .as_tagged(heap)
            .erase())
    } else {
        let Some(a) = lhs.as_tagged(heap).to_number(heap) else {
            bail!(heap, state, VmError::CannotConvertToNumber);
        };
        let Some(b) = rhs.as_tagged(heap).to_number(heap) else {
            bail!(heap, state, VmError::CannotConvertToNumber);
        };
        // IEEE `-0 + -0` yields +0; the spec demands -0
        let r = a + b;
        let r = if r == 0.0 && a.is_sign_negative() && b.is_sign_negative() {
            -0.0
        } else {
            r
        };
        Ok(heap.new_number(r))
    }
}

pub fn bitwise_body<'a>(
    vm: &'a VM,
    heap: &'a mut Heap,
    state: &'a ThreadState,
    roots: RootsArg<'_>,
    kind: u8,
    lhs: Handle<'_, Value>,
    rhs: Handle<'_, Value>,
) -> vm_core::Result<Tagged<'a, Value>> {
    let a = Object::to_numeric(vm, heap, state, lhs)?;
    let b = Object::to_numeric(vm, heap, state, rhs)?;
    let (ai, bi) = (Convert::number_to_int32(a), Convert::number_to_uint32(b));
    // kind: 0 = `|`, 1 = `^`, 2 = `&`, 3 = `<<`, 4 = `>>`, 5 = `>>>`
    let r: i64 = match kind {
        0 => (ai | (bi as i32)) as i64,
        1 => (ai ^ (bi as i32)) as i64,
        2 => (ai & (bi as i32)) as i64,
        3 => ai.wrapping_shl(bi & 31) as i64,
        4 => ai.wrapping_shr(bi & 31) as i64,
        // >>>: the uint32 result is always non-negative
        _ => Convert::number_to_uint32(a).wrapping_shr(bi & 31) as i64,
    };
    Ok(Smi::new(r).into_tagged())
}

/// compare cold tail: `cmp` selects the relation (0 = loose `==`,
/// 1 = strict `===`, 2 = `<`, 3 = `<=`, 4 = `>`, 5 = `>=`). Returns the
/// boolean result value or the sentinel (a coercion threw).
pub fn compare_body<'a>(
    vm: &'a VM,
    heap: &'a mut Heap,
    state: &'a ThreadState,
    scope: &HandleScope<'_>,
    roots: RootsArg<'_>,
    cmp: u8,
    lhs: Handle<'_, Value>,
    rhs: Handle<'_, Value>,
) -> vm_core::Result<Tagged<'a, Value>> {
    let x = lhs;
    let y = rhs;
    if cmp == 1 {
        let b = Compare::strict_equal(heap, x.as_tagged(heap), y.as_tagged(heap));
        return Ok(Convert::boolean(heap, b));
    }
    let loose = cmp == 0;
    let x_obj = Compare::is_object_operand(heap, x.as_tagged(heap));
    let y_obj = Compare::is_object_operand(heap, y.as_tagged(heap));
    if loose && x_obj && y_obj {
        let b = Compare::strict_equal(heap, x.as_tagged(heap), y.as_tagged(heap));
        return Ok(Convert::boolean(heap, b));
    }
    let hint = if loose { Hint::Default } else { Hint::Number };
    let x = if x_obj {
        scope.handle(Object::to_primitive(vm, heap, state, x, hint)?)
    } else {
        x
    };
    let y = if y_obj {
        scope.handle(Object::to_primitive(vm, heap, state, y, hint)?)
    } else {
        y
    };
    let b = match cmp {
        0 => Some(Compare::equal(
            heap,
            &roots,
            x.as_tagged(heap),
            y.as_tagged(heap),
        )),
        1 => Some(Compare::strict_equal(
            heap,
            x.as_tagged(heap),
            y.as_tagged(heap),
        )),
        2 => Compare::less_than(heap, x.as_tagged(heap), y.as_tagged(heap)),
        3 => Compare::less_than_or_equal(heap, x.as_tagged(heap), y.as_tagged(heap)),
        4 => Compare::greater_than(heap, x.as_tagged(heap), y.as_tagged(heap)),
        _ => Compare::greater_than_or_equal(heap, x.as_tagged(heap), y.as_tagged(heap)),
    };
    match b {
        Some(v) => Ok(Convert::boolean(heap, v)),
        None => Err(Errors::throw(
            heap,
            state,
            VmError::CannotConvertToPrimitive,
        )),
    }
}

/// The `IncLoc`/`DecLoc` cold tail shared by both handlers: writes the
/// incremented register and returns the numeric *old* value (postfix
/// semantics). The smi tail covers tagged-range overflow.
#[allow(clippy::too_many_arguments)]
pub fn incdec_body<'a>(
    vm: &'a VM,
    heap: &'a mut Heap,
    state: &'a ThreadState,
    scope: &HandleScope<'_>,
    roots: RootsArg<'_>,
    base: usize,
    r: i32,
    old: Handle<'_, Value>,
    delta: f64,
) -> vm_core::Result<Tagged<'a, Value>> {
    // the old value is rooted by the caller; a Smi never moves anyway
    if let Some(bits) = old.as_tagged(heap).smi_bits() {
        let new = heap.new_number((bits >> 1) as f64 + delta);
        Regs::on_stack(state.stack(), base).set(r, new);
        return Ok(old.as_tagged(heap));
    }
    let n = Object::to_numeric(vm, heap, state, old)?;
    let old_num: Handle<'_, Value> =
        if n.fract() == 0.0 && Smi::in_range(n as i64) && !(n == 0.0 && n.is_sign_negative()) {
            scope.handle(Smi::new(n as i64).into_tagged())
        } else {
            scope.handle(heap.new_number(n))
        };
    let new = heap.new_number(n + delta);
    // `to_numeric` may have re-entered guest code and moved the stack.
    Regs::on_stack(state.stack(), base).set(r, new);
    Ok(old_num.as_tagged(heap).erase())
}

/// The named-store tail: generic `[[Set]]` (setters, traps, defines),
/// then the IC fill (a transition is cached against the map the store
/// produced; a setter ran before the fill).
#[allow(clippy::too_many_arguments)]
pub fn store_named_tail_body<'a>(
    vm: &'a VM,
    heap: &'a mut Heap,
    state: &'a ThreadState,
    scope: &HandleScope<'_>,
    roots: RootsArg<'_>,
    base: usize,
    recv: Handle<'_, Value>,
    name: Handle<'_, SlotName>,
    value: Handle<'_, Value>,
    fb_slot: Option<usize>,
    semantics: StoreSemantics,
    mode: LanguageMode,
) -> vm_core::Result<Tagged<'a, Value>> {
    store_named_tail(
        vm, heap, state, scope, roots, base, recv, name, value, fb_slot, semantics, false, mode,
    )
}

/// [`store_named_tail_body`] with the contextual-store flag (strict
/// undeclared globals raise `ReferenceError` inside).
#[allow(clippy::too_many_arguments)]
pub fn store_named_tail<'a>(
    vm: &'a VM,
    heap: &'a mut Heap,
    state: &'a ThreadState,
    scope: &HandleScope<'_>,
    _roots: RootsArg<'_>,
    base: usize,
    recv: Handle<'_, Value>,
    name: Handle<'_, SlotName>,
    value: Handle<'_, Value>,
    fb_slot: Option<usize>,
    semantics: StoreSemantics,
    contextual: bool,
    mode: LanguageMode,
) -> vm_core::Result<Tagged<'a, Value>> {
    let prev = recv
        .as_tagged(heap)
        .as_heap_object()
        .map(|o| scope.handle(o.map(heap)));
    let key = scope.handle(name.as_tagged(heap).erase());
    let outcome = Object::set_property_with_feedback(
        vm,
        heap,
        state,
        scope,
        SetRequest {
            start: recv,
            receiver: recv,
            key,
            value,
            semantics,
            contextual,
            mode,
        },
    )?;
    if let (Some(fb), Some(prev), Some(vector)) = (
        fb_slot,
        prev,
        state
            .stack()
            .frame_header(base)
            .feedback(heap)
            .map(|v| scope.handle(v)),
    ) {
        InlineCache::record_store(
            heap,
            scope,
            Site { vector, slot: fb },
            prev,
            outcome.feedback,
        );
    }
    Ok(value.as_tagged(heap).erase())
}

// --- arithmetic ---

/// Box an already-computed `f64` when the inline `try_new_float` failed.
/// One instantiation per opcode: `reenter!` advances by the opcode's
/// size, so `Add`/`Sub`/`Mul`/`Div`/`Negate` each need their own.
macro_rules! box_number_slow {
    ($op:ident, $name:ident) => {
        #[handler($op)]
        #[cold]
        pub fn $name(frame: Frame) {
            let pc = frame.pc();
            frame.set_acc(frame.ctx().heap_mut().new_number(frame.float()));
            reenter!(pc)
        }
    };
}

#[handler(Add)]
#[cold]
pub fn slow_box_number(frame: Frame) {
    let pc = frame.pc();
    frame.set_acc(frame.ctx().heap_mut().new_number(frame.float()));
    reenter!(pc)
}
box_number_slow!(Sub, slow_box_number_sub);
box_number_slow!(Mul, slow_box_number_mul);
box_number_slow!(Div, slow_box_number_div);
box_number_slow!(Negate, slow_box_number_negate);

/// The full numeric cold tails, one handler per opcode.
macro_rules! numeric_slow {
    ($op:ident, $name:ident, |$a:ident, $b:ident| $body:expr) => {
        #[handler($op)]
        #[cold]
        pub fn $name(frame: Frame) {
            let pc = frame.pc();
            let vm = frame.ctx().vm();
            let state = frame.ctx().state();
            let val = state.handle_scope(|scope| {
                let lhs = scope.handle(frame.regs().get(frame.signed::<0>(), frame.ctx().heap()));
                let rhs = scope.handle(frame.acc());
                let heap = frame.ctx().heap_mut();
                Object::numeric_op(vm, heap, state, lhs, rhs, |$a, $b| $body)
            });
            reenter!(pc, val)
        }
    };
    ($op:ident, $name:ident, immediate, |$a:ident, $b:ident| $body:expr) => {
        #[handler($op)]
        #[cold]
        pub fn $name(frame: Frame) {
            let pc = frame.pc();
            let vm = frame.ctx().vm();
            let state = frame.ctx().state();
            let val = state.handle_scope(|scope| {
                let lhs = scope.handle(frame.regs().get(frame.signed::<0>(), frame.ctx().heap()));
                let rhs = scope.handle(Smi::new(frame.signed::<1>() as i64).into_tagged());
                let heap = frame.ctx().heap_mut();
                Object::numeric_op(vm, heap, state, lhs, rhs, |$a, $b| $body)
            });
            reenter!(pc, val)
        }
    };
}

numeric_slow!(Sub, slow_numeric, |a, b| a - b);
numeric_slow!(Mul, slow_mul, |a, b| a * b);
numeric_slow!(Div, slow_div, |a, b| a / b);
numeric_slow!(Mod, slow_mod, |a, b| a % b);
numeric_slow!(Exp, slow_exp, |a, b| a.powf(b));
numeric_slow!(SubImmediate, slow_numeric_immediate, immediate, |a, b| a
    - b);
numeric_slow!(MulImmediate, slow_mul_immediate, immediate, |a, b| a * b);
numeric_slow!(DivImmediate, slow_div_immediate, immediate, |a, b| a / b);
numeric_slow!(ModImmediate, slow_mod_immediate, immediate, |a, b| a % b);
numeric_slow!(ExpImmediate, slow_exp_immediate, immediate, |a, b| a
    .powf(b));

#[handler(Negate)]
#[cold]
pub fn slow_negate(frame: Frame) {
    let pc = frame.pc();
    let vm = frame.ctx().vm();
    let state = frame.ctx().state();
    let val = state.handle_scope(|scope| -> vm_core::Result<Tagged<'_, Value>> {
        let arg = scope.handle(frame.acc());
        let heap = frame.ctx().heap_mut();
        let n = Object::to_numeric(vm, heap, state, arg)?;
        Ok(heap.new_number(-n))
    });
    reenter!(pc, val)
}

#[handler(Add)]
#[cold]
pub fn slow_add(frame: Frame) {
    let pc = frame.pc();
    let vm = frame.ctx().vm();
    let state = frame.ctx().state();
    let v = state.handle_scope(|scope| {
        let lhs = scope.handle(frame.regs().get(frame.signed::<0>(), frame.ctx().heap()));
        let rhs = scope.handle(frame.acc());
        add_body(vm, frame.ctx().heap_mut(), state, &scope, roots, lhs, rhs)
    });
    reenter!(pc, v)
}

#[handler(AddImmediate)]
#[cold]
pub fn slow_add_immediate(frame: Frame) {
    let pc = frame.pc();
    let vm = frame.ctx().vm();
    let state = frame.ctx().state();
    let v = state.handle_scope(|scope| {
        let lhs = scope.handle(frame.regs().get(frame.signed::<0>(), frame.ctx().heap()));
        let rhs = scope.handle(Smi::new(frame.signed::<1>() as i64).into_tagged());
        add_body(vm, frame.ctx().heap_mut(), state, &scope, roots, lhs, rhs)
    });
    reenter!(pc, v)
}

// --- local arithmetic ---

/// Box the `f64` the hot `AddLoc`/`SubLoc` already stored in the float
/// register, writing it back into the destination register.
macro_rules! box_loc_slow {
    ($op:ident, $name:ident) => {
        #[handler($op)]
        #[cold]
        pub fn $name(frame: Frame) {
            let pc = frame.pc();
            let dst = frame.signed::<0>();
            let val = frame.ctx().heap_mut().new_number(frame.float());
            frame.regs().set(dst, val);
            frame.set_acc(val);
            reenter!(pc)
        }
    };
}

box_loc_slow!(AddLoc, slow_box_add_loc);
box_loc_slow!(SubLoc, slow_box_sub_loc);

/// The `AddLoc`/`SubLoc` cold tails: numeric add/sub, then write the
/// result back into the destination register unless it threw. The
/// sentinel is compared as a raw word through the `'static` known table,
/// so the check needs no second heap borrow while the result is live.
macro_rules! loc_slow {
    ($op:ident, $name:ident, $sub:expr) => {
        #[handler($op)]
        #[cold]
        pub fn $name(frame: Frame) {
            let pc = frame.pc();
            let dst = frame.signed::<0>();
            let vm = frame.ctx().vm();
            let state = frame.ctx().state();
            let window = frame.regs();
            let val = state.handle_scope(|scope| {
                let lhs = scope.handle(frame.regs().get(dst, frame.ctx().heap()));
                let rhs = scope.handle(frame.regs().get(frame.signed::<1>(), frame.ctx().heap()));
                let heap = frame.ctx().heap_mut();
                let val = if $sub {
                    Object::numeric_op(vm, heap, state, lhs, rhs, |a, b| a - b)
                } else {
                    add_body(vm, heap, state, &scope, roots, lhs, rhs)
                };
                if let Ok(v) = val {
                    window.set(dst, v);
                }
                val
            });
            reenter!(pc, val)
        }
    };
}

loc_slow!(AddLoc, slow_add_loc, false);
loc_slow!(SubLoc, slow_sub_loc, true);

// --- bitwise / shifts ---

macro_rules! bitwise_slow {
    ($op:ident, $name:ident, $kind:expr) => {
        #[handler($op)]
        #[cold]
        pub fn $name(frame: Frame) {
            let pc = frame.pc();
            let vm = frame.ctx().vm();
            let state = frame.ctx().state();
            let val = state.handle_scope(|scope| {
                let lhs = scope.handle(frame.regs().get(frame.signed::<0>(), frame.ctx().heap()));
                let rhs = scope.handle(frame.acc());
                bitwise_body(vm, frame.ctx().heap_mut(), state, roots, $kind, lhs, rhs)
            });
            reenter!(pc, val)
        }
    };
    ($op:ident, $name:ident, $kind:expr, immediate) => {
        #[handler($op)]
        #[cold]
        pub fn $name(frame: Frame) {
            let pc = frame.pc();
            let vm = frame.ctx().vm();
            let state = frame.ctx().state();
            let val = state.handle_scope(|scope| {
                let lhs = scope.handle(frame.regs().get(frame.signed::<0>(), frame.ctx().heap()));
                let rhs = scope.handle(Smi::new(frame.signed::<1>() as i64).into_tagged());
                bitwise_body(vm, frame.ctx().heap_mut(), state, roots, $kind, lhs, rhs)
            });
            reenter!(pc, val)
        }
    };
}

bitwise_slow!(BitwiseOr, slow_bitwise_or, 0);
bitwise_slow!(BitwiseXor, slow_bitwise_xor, 1);
bitwise_slow!(BitwiseAnd, slow_bitwise_and, 2);
bitwise_slow!(ShiftLeft, slow_shift_left, 3);
bitwise_slow!(ShiftRight, slow_shift_right, 4);
bitwise_slow!(ShiftRightLogical, slow_shift_right_logical, 5);
bitwise_slow!(BitwiseOrImmediate, slow_bitwise_or_immediate, 0, immediate);
bitwise_slow!(
    BitwiseXorImmediate,
    slow_bitwise_xor_immediate,
    1,
    immediate
);
bitwise_slow!(
    BitwiseAndImmediate,
    slow_bitwise_and_immediate,
    2,
    immediate
);
bitwise_slow!(ShiftLeftImmediate, slow_shift_left_immediate, 3, immediate);
bitwise_slow!(
    ShiftRightImmediate,
    slow_shift_right_immediate,
    4,
    immediate
);
bitwise_slow!(
    ShiftRightLogicalImmediate,
    slow_shift_right_logical_immediate,
    5,
    immediate
);

// --- comparisons ---

#[handler(Equal)]
#[cold]
pub fn slow_equal(frame: Frame) {
    let pc = frame.pc();
    let vm = frame.ctx().vm();
    let state = frame.ctx().state();
    let v = state.handle_scope(|scope| {
        let lhs = scope.handle(frame.acc());
        let rhs = scope.handle(frame.regs().get(frame.signed::<0>(), frame.ctx().heap()));
        compare_body(
            vm,
            frame.ctx().heap_mut(),
            state,
            &scope,
            roots,
            0,
            lhs,
            rhs,
        )
    });
    reenter!(pc, v)
}

macro_rules! compare_slow {
    ($op:ident, $name:ident, $cmp:expr) => {
        #[handler($op)]
        #[cold]
        pub fn $name(frame: Frame) {
            let pc = frame.pc();
            let vm = frame.ctx().vm();
            let state = frame.ctx().state();
            let val = state.handle_scope(|scope| {
                let lhs = scope.handle(frame.acc());
                let rhs = scope.handle(frame.regs().get(frame.signed::<0>(), frame.ctx().heap()));
                compare_body(
                    vm,
                    frame.ctx().heap_mut(),
                    state,
                    &scope,
                    roots,
                    $cmp,
                    lhs,
                    rhs,
                )
            });
            reenter!(pc, val)
        }
    };
}

compare_slow!(LessThan, slow_less_than, 2);
compare_slow!(GreaterThan, slow_greater_than, 4);
compare_slow!(LessThanOrEqual, slow_less_than_or_equal, 3);
compare_slow!(GreaterThanOrEqual, slow_greater_than_or_equal, 5);

#[handler(InstanceOf)]
#[cold]
pub fn slow_instance_of(frame: Frame) {
    let pc = frame.pc();
    let vm = frame.ctx().vm();
    let state = frame.ctx().state();
    let val = state.handle_scope(|scope| -> vm_core::Result<Tagged<'_, Value>> {
        let object = scope.handle(frame.acc());
        let callable = scope.handle(frame.regs().get(frame.signed::<0>(), frame.ctx().heap()));
        let heap = frame.ctx().heap_mut();
        let result = Object::instance_of(vm, heap, state, object, callable)?;
        Ok(Convert::boolean(heap, result))
    });
    reenter!(pc, val)
}

#[handler(CompareJump)]
#[cold]
pub fn slow_compare_jump(frame: Frame) {
    let pc = frame.pc();
    let next_pc = pc
        + (if STRIDE == 2 { 2 } else { 1 })
        + STRIDE * const { Opcode::CompareJump.operands().len() };
    let r = frame.signed::<0>();
    let kind = frame.unsigned::<1>();
    let off = frame.signed::<2>();
    let jump_pc = (pc as isize + off as isize) as usize;
    let cmp = (kind / 2) as u8;
    let b = {
        let heap = frame.ctx().heap();
        let lhs = frame.acc();
        let other = frame.regs().get(r, heap);
        // These two comparisons are common enough to keep out of the
        // generic coercion path, but they belong here (cold) rather than
        // in the interpreted Smi fast path.
        let special = if cmp == 1 {
            Some(Compare::strict_equal(heap, lhs, other))
        } else if cmp == 0 {
            let null = heap.known().null.get(heap).erase();
            let undefined = heap.known().undefined.get(heap).erase();
            let lhs_null = lhs.ptr_eq(null) || lhs.ptr_eq(undefined);
            let other_null = other.ptr_eq(null) || other.ptr_eq(undefined);
            (lhs_null || other_null).then_some(lhs_null && other_null)
        } else {
            None
        };
        if let Some(b) = special {
            b
        } else {
            match (lhs.as_number(heap), other.as_number(heap)) {
                (Some(a), Some(b)) => match cmp {
                    0 | 1 => a == b,
                    2 => a < b,
                    3 => a <= b,
                    4 => a > b,
                    _ => a >= b,
                },
                _ => {
                    let vm = frame.ctx().vm();
                    let state = frame.ctx().state();
                    let truthy = state.handle_scope(|scope| -> vm_core::Result<bool> {
                        let lhs = scope.handle(frame.acc());
                        let rhs = scope.handle(frame.regs().get(r, frame.ctx().heap()));
                        let heap = frame.ctx().heap_mut();
                        let v = scope
                            .handle(compare_body(vm, heap, state, &scope, roots, cmp, lhs, rhs)?);
                        Ok(v.as_tagged(heap).is_truthy(heap))
                    });
                    match truthy {
                        Ok(b) => b,
                        Err(Thrown) => {
                            reenter!(pc, Err(Thrown))
                        }
                    }
                }
            }
        }
    };
    let boolean = Convert::boolean(frame.ctx().heap(), b);
    frame.set_acc(boolean);
    frame.ctx().reload_code();
    let code = frame.ctx().code_ptr();
    let dest = unsafe {
        if b != (kind % 2 == 1) {
            code.add(jump_pc)
        } else {
            code.add(next_pc)
        }
    };
    let regs = frame.ctx().regs();
    dispatch!(dest)
}

// --- literals ---

#[handler(CreateBlockContext)]
#[cold]
pub fn slow_create_block_context(frame: Frame) {
    let pc = frame.pc();
    let count = frame.unsigned::<0>();
    let base = frame.ctx().frame_base();
    let state = frame.ctx().state();
    let val = state.handle_scope(|scope| {
        let heap = frame.ctx().heap_mut();
        let outer = scope
            .cast::<ContextObject>(
                heap,
                state.stack().frame_header(base).context_slot().get(heap),
            )
            .expect("frame context slot holds a ContextObject");
        let slots = if count == 0 {
            roots.empty_fixed_array.get_handle(heap, &scope)
        } else {
            let values = scope.stage(&vec![roots.the_hole.get(heap).erase(); count]);
            heap.allocate_handle::<FixedArray>(values, &scope)
        };
        heap.allocate::<ContextObject>(ContextInit {
            outer: Some(outer),
            slots,
            scope_info: roots.empty_scope_info.get_handle(heap, &scope),
        })
        .erase()
    });
    frame.set_acc(val);
    reenter!(pc)
}

// --- locals ---

#[handler(IncLoc)]
#[cold]
pub fn slow_inc_loc(frame: Frame) {
    let pc = frame.pc();
    let r = frame.signed::<0>();
    let vm = frame.ctx().vm();
    let state = frame.ctx().state();
    let base = frame.ctx().frame_base();
    let v = state.handle_scope(|scope| {
        let old = scope.handle(frame.regs().get(r, frame.ctx().heap()));
        incdec_body(
            vm,
            frame.ctx().heap_mut(),
            state,
            &scope,
            roots,
            base,
            r,
            old,
            1.0,
        )
    });
    reenter!(pc, v)
}

#[handler(DecLoc)]
#[cold]
pub fn slow_dec_loc(frame: Frame) {
    let pc = frame.pc();
    let r = frame.signed::<0>();
    let vm = frame.ctx().vm();
    let state = frame.ctx().state();
    let base = frame.ctx().frame_base();
    let v = state.handle_scope(|scope| {
        let old = scope.handle(frame.regs().get(r, frame.ctx().heap()));
        incdec_body(
            vm,
            frame.ctx().heap_mut(),
            state,
            &scope,
            roots,
            base,
            r,
            old,
            -1.0,
        )
    });
    reenter!(pc, v)
}

// --- loads ---

#[allow(clippy::too_many_arguments)]
fn load_keyed_body<'a>(
    vm: &'a VM,
    heap: &'a mut Heap,
    state: &'a ThreadState,
    roots: RootsArg<'_>,
    realm: Option<&'a Realm>,
    scope: &HandleScope<'_>,
    base: usize,
    fb: usize,
    recv: Handle<'_, Value>,
    key: Handle<'_, Value>,
    fallback: bool,
    or_hole: bool,
) -> vm_core::Result<Tagged<'a, Value>> {
    debug_assert!(
        !(fallback && or_hole),
        "the index fallback cannot report holes"
    );
    {
        let recv = scope.handle(recv.as_tagged(heap).erase());
        let key = scope.handle(key.as_tagged(heap).erase());
        if let Some(Key::Element(i)) = key.as_tagged(heap).erase().classify_key(heap) {
            if let Some(vector) = state
                .stack()
                .frame_header(base)
                .feedback(heap)
                .map(|v| scope.handle(v))
            {
                let site = Site { vector, slot: fb };
                if fallback {
                    InlineCache::record_indexed_load(heap, scope, site, recv, i);
                } else {
                    InlineCache::record_element_load(heap, scope, site, recv, i);
                }
            }
            let name = scope.handle(key.as_tagged(heap).erase().as_name());
            if realm.is_some()
                && let Some(s) = StringRef::from_receiver(heap, recv.as_tagged(heap))
                && let Some(bytes) = s.utf8_bytes(heap)
                && i < bytes.len()
            {
                return Ok(Smi::new(bytes[i] as i64).into_tagged());
            }
            if let Some(unit) = StringRef::index_element(heap, scope, recv, name) {
                return Ok(scope.handle(unit).as_tagged(heap).erase());
            }
        }
        if fallback {
            if recv
                .as_tagged(heap)
                .as_heap_object()
                .is_some_and(|object| object.map(heap).is_indexable())
            {
                let name = heap
                    .known()
                    .strings
                    .index_get
                    .get_handle(heap, scope)
                    .erase();
                let method = match Object::get_property(
                    vm,
                    heap,
                    state,
                    GetRequest {
                        realm,
                        ..GetRequest::new(recv, name)
                    },
                ) {
                    Ok(value) => scope.handle(value),
                    Err(error) => return Err(Thrown),
                };
                let undefined = heap.known().undefined.get_handle(heap, scope).erase();
                if method.as_tagged(heap) == undefined.as_tagged(heap) {
                    return Err(Errors::throw_with(
                        heap,
                        state,
                        VmError::InvalidOperandType,
                        "indexable object has no [] method",
                    ));
                }
                return call_index_get(vm, heap, state, scope, recv, key, method);
            }
            let hit = Lookup::find_value(
                heap,
                recv.as_tagged(heap),
                key.as_tagged(heap),
                LookupMode::Chain { realm },
            );
            if matches!(hit, Hit::Miss) {
                if recv
                    .as_tagged(heap)
                    .as_heap_object()
                    .is_some_and(|obj| obj.is_array_exotic(heap))
                {
                    return Ok(heap.known().undefined.get(heap).erase());
                }
                let name = heap
                    .known()
                    .strings
                    .index_get
                    .get_handle(heap, scope)
                    .erase();
                let method = match Object::get_property(
                    vm,
                    heap,
                    state,
                    GetRequest {
                        realm,
                        ..GetRequest::new(recv, name)
                    },
                ) {
                    Ok(v) => scope.handle(v),
                    Err(e) => return Err(Thrown),
                };
                let undefined = heap.known().undefined.get_handle(heap, scope).erase();
                if method.as_tagged(heap) != undefined.as_tagged(heap) {
                    let args =
                        scope.stage(&[recv.as_tagged(heap).erase(), key.as_tagged(heap).erase()]);
                    return match HostCtx::enter(
                        vm,
                        state.runtime(vm, heap),
                        heap,
                        state,
                        method,
                        args,
                        None,
                    ) {
                        Ok(v) => Ok(scope.handle(v).as_tagged(heap).erase()),
                        Err(Thrown) => Err(Thrown),
                    };
                }
                return Ok(heap.known().undefined.get(heap).erase());
            }
        }
        let out = Object::get_property(
            vm,
            heap,
            state,
            GetRequest {
                holder: recv,
                receiver: recv,
                key,
                realm: if or_hole { None } else { realm },
                identity: None,
                on_miss: if or_hole {
                    MissMode::Hole
                } else {
                    MissMode::Undefined
                },
            },
        );
        let out = match out {
            Ok(v) => scope.handle(v),
            Err(e) => return Err(Thrown),
        };
        Ok(out.as_tagged(heap).erase())
    }
}

#[handler(BindThis)]
#[cold]
pub fn slow_bind_this(frame: Frame) {
    let pc = frame.pc();
    let vm = frame.ctx().vm();
    let state = frame.ctx().state();
    let converted = state.handle_scope(|scope| {
        let recv = scope.handle(frame.regs().get(0, frame.ctx().heap()));
        Convert::this_value(vm, frame.ctx().heap_mut(), state, recv)
    });
    match converted {
        Ok(value) => {
            frame.regs().set(0, value);
            reenter!(pc)
        }
        Err(Thrown) => {
            reenter!(pc, Err(Thrown))
        }
    }
}

#[handler(LoadKeyedProperty)]
#[cold]
pub fn slow_keyed_load(frame: Frame) {
    let pc = frame.pc();
    let base = frame.ctx().frame_base();
    let fb = frame.unsigned::<1>();
    let vm = frame.ctx().vm();
    let state = frame.ctx().state();
    let realm = frame.ctx().realm();
    let v = state.handle_scope(|scope| {
        let recv = scope.handle(frame.regs().get(frame.signed::<0>(), frame.ctx().heap()));
        let raw_key = scope.handle(frame.acc());
        let heap = frame.ctx().heap_mut();
        // GetValue's ToObject(base) runs before ToPropertyKey(key)
        if recv.as_tagged(heap).is_nullish(heap) {
            bail!(heap, state, VmError::CannotGetPropertyOfNullish);
        }
        let key = scope.handle(Object::to_property_key(vm, heap, state, raw_key)?);
        load_keyed_body(
            vm,
            heap,
            state,
            roots,
            realm,
            &scope,
            base,
            fb,
            recv,
            key.erase(),
            false,
            false,
        )
    });
    reenter!(pc, v)
}

fn array_slice<'a>(
    heap: &'a mut Heap,
    scope: &HandleScope<'_>,
    recv: Handle<'_, Value>,
    start: i64,
    end: i64,
    inclusive: bool,
) -> Option<Result<Tagged<'a, Value>, VmError>> {
    let object = recv.as_tagged(heap).as_heap_object()?;
    let object = scope.handle(object);
    if !object.as_tagged(heap).is_array_exotic(heap) {
        return None;
    }
    let length = object.as_tagged(heap).length() as i64;
    let step = if start <= end { 1 } else { -1 };
    let mut current = start;
    let mut values = Vec::new();
    let hole = heap.known().the_hole.get(heap).erase();
    while if step > 0 {
        if inclusive {
            current <= end
        } else {
            current < end
        }
    } else if inclusive {
        current >= end
    } else {
        current > end
    } {
        if current < 0 || current >= length {
            return Some(Err(VmError::IndexOutOfBounds));
        }
        let value = object
            .as_tagged(heap)
            .element_value(heap, current as usize)
            .unwrap_or(hole);
        values.push(scope.handle(value));
        current = current.saturating_add(step);
    }
    // TODO: return a view instead of copying the elements.
    let staged = scope.stage_handles(&values);
    Some(Ok(heap.new_array(scope, staged).erase()))
}

#[handler(LoadIndexed)]
#[cold]
pub fn slow_indexed_load(frame: Frame) {
    let pc = frame.pc();
    let base = frame.ctx().frame_base();
    let fb = frame.unsigned::<1>();
    let vm = frame.ctx().vm();
    let state = frame.ctx().state();
    let realm = frame.ctx().realm();
    let v = state.handle_scope(|scope| {
        let recv = scope.handle(frame.regs().get(frame.signed::<0>(), frame.ctx().heap()));
        let raw_key = scope.handle(frame.acc());
        let heap = frame.ctx().heap_mut();
        let bounds = raw_key.as_tagged(heap).get_as::<Range>(heap).map(|range| {
            let range = range.as_ref();
            (range.start(), range.end(), range.inclusive())
        });
        if let Some((start, end, inclusive)) = bounds
            && let Some(result) = array_slice(&mut *heap, &scope, recv, start, end, inclusive)
        {
            return Ok(match result {
                Ok(value) => extend_lifetime!(heap, value),
                Err(error) => bail!(heap, state, error),
            });
        }
        if recv.as_tagged(heap).is_nullish(heap) {
            bail!(heap, state, VmError::CannotGetPropertyOfNullish);
        }
        let key = scope.handle(Object::to_property_key(vm, heap, state, raw_key)?);
        load_keyed_body(
            vm,
            heap,
            state,
            roots,
            realm,
            &scope,
            base,
            fb,
            recv,
            key.erase(),
            true,
            false,
        )
    });
    reenter!(pc, v)
}

#[handler(LoadKeyedPropertyReg)]
#[cold]
pub fn slow_keyed_load_reg(frame: Frame) {
    let pc = frame.pc();
    let base = frame.ctx().frame_base();
    let fb = frame.unsigned::<2>();
    let vm = frame.ctx().vm();
    let state = frame.ctx().state();
    let realm = frame.ctx().realm();
    let v = state.handle_scope(|scope| {
        let recv = scope.handle(frame.regs().get(frame.signed::<0>(), frame.ctx().heap()));
        let raw_key = scope.handle(frame.regs().get(frame.signed::<1>(), frame.ctx().heap()));
        let heap = frame.ctx().heap_mut();
        let bounds = raw_key.as_tagged(heap).get_as::<Range>(heap).map(|range| {
            let range = range.as_ref();
            (range.start(), range.end(), range.inclusive())
        });
        if let Some((start, end, inclusive)) = bounds
            && let Some(result) = array_slice(&mut *heap, &scope, recv, start, end, inclusive)
        {
            return Ok(match result {
                Ok(value) => extend_lifetime!(heap, value),
                Err(error) => bail!(heap, state, error),
            });
        }
        // GetValue's ToObject(base) runs before ToPropertyKey(key)
        if recv.as_tagged(heap).is_nullish(heap) {
            bail!(heap, state, VmError::CannotGetPropertyOfNullish);
        }
        let key = scope.handle(Object::to_property_key(vm, heap, state, raw_key)?);
        load_keyed_body(
            vm,
            heap,
            state,
            roots,
            realm,
            &scope,
            base,
            fb,
            recv,
            key.erase(),
            false,
            false,
        )
    });
    reenter!(pc, v)
}

#[handler(LoadElementImm)]
pub fn slow_keyed_load_imm(frame: Frame) {
    let pc = frame.pc();
    let base = frame.ctx().frame_base();
    let idx = frame.unsigned::<1>();
    let fb = frame.unsigned::<2>();
    let vm = frame.ctx().vm();
    let state = frame.ctx().state();
    let realm = frame.ctx().realm();
    let v = state.handle_scope(|scope| {
        let recv = scope.handle(frame.regs().get(frame.signed::<0>(), frame.ctx().heap()));
        let heap = frame.ctx().heap_mut();
        let smi = Smi::new(idx as i64).into_tagged();
        let key = scope.handle(smi.as_name());
        load_keyed_body(
            vm,
            heap,
            state,
            roots,
            realm,
            &scope,
            base,
            fb,
            recv,
            key.erase(),
            false,
            false,
        )
    });
    reenter!(pc, v)
}

#[handler(LoadNamedProperty)]
#[cold]
pub fn slow_named_getter(frame: Frame) {
    let pc = frame.pc();
    let vm = frame.ctx().vm();
    let state = frame.ctx().state();
    let v = state.handle_scope(|scope| {
        let recv = scope.handle(frame.regs().get(frame.signed::<0>(), frame.ctx().heap()));
        let getter = scope.handle(frame.acc());
        let heap = frame.ctx().heap_mut();
        call_getter(vm, heap, state, &scope, recv, getter)
    });
    reenter!(pc, v)
}

#[handler(LoadNamedProperty)]
#[cold]
pub fn slow_named_native_getter(frame: Frame) {
    let pc = frame.pc();
    let vm = frame.ctx().vm();
    let state = frame.ctx().state();
    let v = state.handle_scope(|scope| {
        let recv = scope.handle(frame.regs().get(frame.signed::<0>(), frame.ctx().heap()));
        let accessor = scope.handle(frame.acc());
        let heap = frame.ctx().heap_mut();
        let Some(info) = accessor.as_tagged(heap).get_as::<AccessorInfo>(heap) else {
            return Ok(heap.known().undefined.get(heap).erase());
        };
        let Some(index) = info.getter() else {
            return Ok(heap.known().undefined.get(heap).erase());
        };
        vm.native(index)(
            HostCtx::new(vm, state.runtime(vm, heap), heap, state),
            CallInfo {
                callee: Some(accessor),
                receiver: recv,
                new_target: None,
            },
            Args::EMPTY,
        )
    });
    reenter!(pc, v)
}
#[handler(LoadGlobal)]
#[cold]
pub fn slow_global_getter(frame: Frame) {
    let pc = frame.pc();
    let vm = frame.ctx().vm();
    let state = frame.ctx().state();
    let v = state.handle_scope(|scope| {
        let recv = scope.handle(roots.global_object.get(frame.ctx().heap()).erase());
        let getter = scope.handle(frame.acc());
        let heap = frame.ctx().heap_mut();
        call_getter(vm, heap, state, &scope, recv, getter)
    });
    reenter!(pc, v)
}

macro_rules! named_load_slow {
    ($op:ident, $name:ident) => {
        #[handler($op)]
        pub fn $name(frame: Frame) {
            let pc = frame.pc();
            let base = frame.ctx().frame_base();
            let name_idx = frame.unsigned::<1>();
            let fb_slot = frame.unsigned::<2>();
            let vm = frame.ctx().vm();
            let state = frame.ctx().state();
            let realm = frame.ctx().realm();
            let v = state.handle_scope(|scope| -> vm_core::Result<Tagged<'_, Value>> {
                let recv = scope.handle(frame.regs().get(frame.signed::<0>(), frame.ctx().heap()));
                let heap = frame.ctx().heap_mut();
                let name = scope.handle(
                    state
                        .stack()
                        .callable(heap, base)
                        .constant_slot_name(heap, name_idx),
                );
                let identity = InlineCache::origin(heap, recv.as_tagged(heap), realm)
                    .map(|(id, _)| scope.handle(id));
                let holder = match realm {
                    Some(realm) => match recv
                        .as_tagged(heap)
                        .primitive_kind(heap)
                        .and_then(|kind| realm.primitive_prototype(heap, kind))
                    {
                        Some(proto) => scope.handle(proto),
                        None => recv,
                    },
                    None => recv,
                };
                let (out, feedback) = Object::get_property_with_feedback(
                    vm,
                    heap,
                    state,
                    &scope,
                    GetRequest {
                        holder,
                        receiver: recv,
                        key: name.erase(),
                        realm,
                        identity,
                        on_miss: MissMode::Undefined,
                    },
                )?;
                if let (Some(vector), Some(identity)) = (
                    state
                        .stack()
                        .frame_header(base)
                        .feedback(heap)
                        .map(|v| scope.handle(v)),
                    identity,
                ) {
                    InlineCache::record_load(
                        heap,
                        &scope,
                        Site {
                            vector,
                            slot: fb_slot,
                        },
                        LoadRecord {
                            identity,
                            name: scope.handle(name.as_tagged(heap).erase().as_name()),
                            feedback,
                            cache_non_existent: true,
                            guard_map: None,
                        },
                    );
                }
                Ok(out.as_tagged(heap).erase())
            });
            reenter!(pc, v)
        }
    };
}

named_load_slow!(LoadNamedProperty, slow_named_load);

#[allow(clippy::too_many_arguments)]
pub fn global_load_body<'a>(
    vm: &'a VM,
    heap: &'a mut Heap,
    state: &'a ThreadState,
    roots: RootsArg<'_>,
    realm: Option<&'a Realm>,
    base: usize,
    name_idx: usize,
    fb_slot: usize,
    throws: bool,
) -> vm_core::Result<Tagged<'a, Value>> {
    state.handle_scope(|scope| {
        let global = realm
            .map(|realm| realm.global_object.get(heap))
            .unwrap_or_else(|| roots.global_object.get(heap));
        let name = scope.handle(
            state
                .stack()
                .frame_header(base)
                .constants(heap)
                .at(heap, name_idx)
                .erase()
                .as_name(),
        );
        let global_handle = scope.handle(global);
        let global_value = scope.handle(global_handle.as_tagged(heap).erase());
        let name_value = name.as_tagged(heap).erase();
        let realm_table = realm.map(|realm| realm.script_context_table.get(heap));
        let lexical = match global_lexical_get_in(realm_table, heap, name_value) {
            Ok(Some((value, binding))) => Some((scope.handle(value), binding)),
            Ok(None) => None,
            Err(err) => bail!(heap, state, err),
        };
        if let Some((value, binding)) = lexical {
            if let Some(vector) = state.stack().frame_header(base).feedback(heap) {
                record_global_lexical(
                    heap,
                    vector,
                    fb_slot,
                    binding.context,
                    binding.slot_index,
                    binding.info,
                );
            }
            return Ok(value.as_tagged(heap).erase());
        }
        let identity = scope.handle(global_handle.as_tagged(heap).map(heap));
        let (out, feedback) = match Object::get_property_with_feedback(
            vm,
            heap,
            state,
            &scope,
            GetRequest {
                holder: global_value,
                receiver: global_value,
                key: name.erase(),
                realm: None,
                identity: Some(identity),
                on_miss: if throws {
                    MissMode::Throw
                } else {
                    MissMode::Undefined
                },
            },
        ) {
            Ok(pair) => pair,
            Err(e) => return Err(Thrown),
        };
        if let Some(vector) = state
            .stack()
            .frame_header(base)
            .feedback(heap)
            .map(|v| scope.handle(v))
        {
            InlineCache::record_load(
                heap,
                &scope,
                Site {
                    vector,
                    slot: fb_slot,
                },
                LoadRecord {
                    identity,
                    name,
                    feedback,
                    cache_non_existent: false,
                    guard_map: None,
                },
            );
        }
        Ok(out.as_tagged(heap).erase())
    })
}

#[handler(LoadGlobal)]
#[cold]
pub fn slow_global_load(frame: Frame) {
    let pc = frame.pc();
    let base = frame.ctx().frame_base();
    let name_idx = frame.unsigned::<0>();
    let fb_slot = frame.unsigned::<1>();
    let vm = frame.ctx().vm();
    let state = frame.ctx().state();
    let realm = frame.ctx().realm();
    let val = global_load_body(
        vm,
        frame.ctx().heap_mut(),
        state,
        roots,
        realm,
        base,
        name_idx,
        fb_slot,
        true,
    );
    reenter!(pc, val)
}

#[handler(LoadGlobalNoThrow)]
#[cold]
pub fn slow_global_load_no_throw(frame: Frame) {
    let pc = frame.pc();
    let base = frame.ctx().frame_base();
    let name_idx = frame.unsigned::<0>();
    let fb_slot = frame.unsigned::<1>();
    let vm = frame.ctx().vm();
    let state = frame.ctx().state();
    let realm = frame.ctx().realm();
    let val = global_load_body(
        vm,
        frame.ctx().heap_mut(),
        state,
        roots,
        realm,
        base,
        name_idx,
        fb_slot,
        false,
    );
    reenter!(pc, val)
}

// --- stores ---

#[allow(clippy::too_many_arguments)]
pub fn keyed_store_body<'a>(
    vm: &'a VM,
    heap: &'a mut Heap,
    state: &'a ThreadState,
    scope: &HandleScope<'_>,
    roots: RootsArg<'_>,
    base: usize,
    fb: usize,
    recv: Handle<'_, Value>,
    raw_key: Handle<'_, Value>,
    value: Handle<'_, Value>,
    semantics: StoreSemantics,
    mode: LanguageMode,
    fallback: bool,
) -> vm_core::Result<Tagged<'a, Value>> {
    // PutValue's ToObject(base) runs before ToPropertyKey(key)
    if recv.as_tagged(heap).is_nullish(heap) {
        bail!(heap, state, VmError::CannotSetPropertyOfNullish);
    }
    let key = scope.handle(Object::to_property_key(vm, heap, state, raw_key)?);
    if fallback
        && !recv
            .as_tagged(heap)
            .as_heap_object()
            .is_some_and(|obj| obj.is_array_exotic(heap))
    {
        if recv
            .as_tagged(heap)
            .as_heap_object()
            .is_some_and(|object| object.map(heap).is_indexable())
        {
            let name = heap
                .known()
                .strings
                .index_set
                .get_handle(heap, scope)
                .erase();
            let method = match Object::get_property(vm, heap, state, GetRequest::new(recv, name)) {
                Ok(value) => scope.handle(value),
                Err(error) => return Err(Thrown),
            };
            let undefined = heap.known().undefined.get_handle(heap, scope).erase();
            if method.as_tagged(heap) == undefined.as_tagged(heap) {
                return Err(Errors::throw_with(
                    heap,
                    state,
                    VmError::InvalidOperandType,
                    "indexable object has no []= method",
                ));
            }
            let key = scope.handle(key.as_tagged(heap).erase());
            return call_index_set(vm, heap, state, scope, recv, key, value, method);
        }
        let hit = Lookup::find_value(
            heap,
            recv.as_tagged(heap),
            key.as_tagged(heap).erase(),
            LookupMode::Chain { realm: None },
        );
        if matches!(hit, Hit::Miss) {
            let name = heap
                .known()
                .strings
                .index_set
                .get_handle(heap, scope)
                .erase();
            let method = match Object::get_property(vm, heap, state, GetRequest::new(recv, name)) {
                Ok(v) => scope.handle(v),
                Err(e) => return Err(Thrown),
            };
            let undefined = heap.known().undefined.get_handle(heap, scope).erase();
            if method.as_tagged(heap) != undefined.as_tagged(heap) {
                let args = scope.stage(&[
                    recv.as_tagged(heap).erase(),
                    key.as_tagged(heap).erase(),
                    value.as_tagged(heap).erase(),
                ]);
                match HostCtx::enter(vm, state.runtime(vm, heap), heap, state, method, args, None) {
                    Ok(_) => {
                        if key.as_tagged(heap).as_index().is_some()
                            && let Some(vector) = state
                                .stack()
                                .frame_header(base)
                                .feedback(heap)
                                .map(|v| scope.handle(v))
                        {
                            InlineCache::record_indexed_store(
                                heap,
                                scope,
                                Site { vector, slot: fb },
                                recv,
                            );
                        }
                        return Ok(value.as_tagged(heap).erase());
                    }
                    Err(e) => return Err(Thrown),
                }
            }
        }
    }
    // Fresh array/list construction is the hot no-shadow case: a dense
    // array element can be stored directly without walking the chain.
    if semantics == StoreSemantics::WriteThrough
        && let Some(i) = key.as_tagged(heap).as_index()
        && let Some(obj) = recv.as_tagged(heap).as_heap_object()
        && obj.is_array_exotic(heap)
        && obj.map(heap).kind().is_dense_elements()
    {
        let grew = i >= obj.length();
        let obj = scope.handle(obj);
        Object::store_array_element(heap, scope, &obj, i, &value);
        if let Some(vector) = state
            .stack()
            .frame_header(base)
            .feedback(heap)
            .map(|v| scope.handle(v))
        {
            InlineCache::record_element_store(heap, scope, Site { vector, slot: fb }, recv, grew);
        }
        return Ok(value.as_tagged(heap).erase());
    }
    let element = key.as_tagged(heap).as_index();
    let grew = element.is_some_and(|i| {
        recv.as_tagged(heap)
            .as_heap_object()
            .is_some_and(|obj| obj.is_array_exotic(heap) && i >= obj.length())
    });
    let applied = match Object::set_property(
        vm,
        heap,
        state,
        SetRequest {
            start: recv,
            receiver: recv,
            key: key.erase(),
            value,
            semantics,
            contextual: false,
            mode,
        },
    ) {
        Ok(applied) => applied,
        Err(e) => return Err(Thrown),
    };
    if !matches!(applied, SetApplied::CallSetter)
        && element.is_some()
        && recv
            .as_tagged(heap)
            .as_heap_object()
            .is_some_and(|obj| obj.is_array_exotic(heap))
        && let Some(vector) = state
            .stack()
            .frame_header(base)
            .feedback(heap)
            .map(|v| scope.handle(v))
    {
        InlineCache::record_element_store(heap, scope, Site { vector, slot: fb }, recv, grew);
    }
    Ok(value.as_tagged(heap).erase())
}

#[handler(StoreKeyedProperty)]
pub fn slow_keyed_store(frame: Frame) {
    let mode = frame.ctx().language_mode();
    let pc = frame.pc();
    let base = frame.ctx().frame_base();
    let fb = frame.unsigned::<2>();
    let vm = frame.ctx().vm();
    let state = frame.ctx().state();
    let val = state.handle_scope(|scope| {
        let recv = scope.handle(frame.regs().get(frame.signed::<0>(), frame.ctx().heap()));
        let raw_key = scope.handle(frame.regs().get(frame.signed::<1>(), frame.ctx().heap()));
        let value = scope.handle(frame.acc());
        keyed_store_body(
            vm,
            frame.ctx().heap_mut(),
            state,
            &scope,
            roots,
            base,
            fb,
            recv,
            raw_key,
            value,
            StoreSemantics::Shadow,
            mode,
            false,
        )
    });
    reenter!(pc, val)
}

#[handler(StoreIndexed)]
pub fn slow_indexed_store(frame: Frame) {
    let mode = frame.ctx().language_mode();
    let pc = frame.pc();
    let base = frame.ctx().frame_base();
    let fb = frame.unsigned::<2>();
    let vm = frame.ctx().vm();
    let state = frame.ctx().state();
    let val = state.handle_scope(|scope| {
        let recv = scope.handle(frame.regs().get(frame.signed::<0>(), frame.ctx().heap()));
        let raw_key = scope.handle(frame.regs().get(frame.signed::<1>(), frame.ctx().heap()));
        let value = scope.handle(frame.acc());
        keyed_store_body(
            vm,
            frame.ctx().heap_mut(),
            state,
            &scope,
            roots,
            base,
            fb,
            recv,
            raw_key,
            value,
            StoreSemantics::WriteThrough,
            mode,
            true,
        )
    });
    reenter!(pc, val)
}

#[handler(StoreKeyedPropertyNoShadow)]
pub fn slow_keyed_store_no_shadow(frame: Frame) {
    let mode = frame.ctx().language_mode();
    let pc = frame.pc();
    let base = frame.ctx().frame_base();
    let fb = frame.unsigned::<2>();
    let vm = frame.ctx().vm();
    let state = frame.ctx().state();
    let val = state.handle_scope(|scope| {
        let recv = scope.handle(frame.regs().get(frame.signed::<0>(), frame.ctx().heap()));
        let raw_key = scope.handle(frame.regs().get(frame.signed::<1>(), frame.ctx().heap()));
        let value = scope.handle(frame.acc());
        keyed_store_body(
            vm,
            frame.ctx().heap_mut(),
            state,
            &scope,
            roots,
            base,
            fb,
            recv,
            raw_key,
            value,
            StoreSemantics::WriteThrough,
            mode,
            false,
        )
    });
    reenter!(pc, val)
}

pub fn call_getter<'a>(
    vm: &'a VM,
    heap: &'a mut Heap,
    state: &'a ThreadState,
    scope: &HandleScope<'_>,
    receiver: Handle<'_, Value>,
    getter: Handle<'_, Value>,
) -> vm_core::Result<Tagged<'a, Value>> {
    let args = scope.stage(&[receiver.as_tagged(heap).erase()]);
    match HostCtx::enter(vm, state.runtime(vm, heap), heap, state, getter, args, None) {
        Ok(v) => Ok(scope.handle(v).as_tagged(heap).erase()),
        Err(e) => Err(Thrown),
    }
}

pub fn call_index_get<'a>(
    vm: &'a VM,
    heap: &'a mut Heap,
    state: &'a ThreadState,
    scope: &HandleScope<'_>,
    receiver: Handle<'_, Value>,
    key: Handle<'_, Value>,
    method: Handle<'_, Value>,
) -> vm_core::Result<Tagged<'a, Value>> {
    let args = scope.stage(&[
        receiver.as_tagged(heap).erase(),
        key.as_tagged(heap).erase(),
    ]);
    match HostCtx::enter(vm, state.runtime(vm, heap), heap, state, method, args, None) {
        Ok(v) => Ok(scope.handle(v).as_tagged(heap).erase()),
        Err(e) => Err(Thrown),
    }
}

pub fn call_index_set<'a>(
    vm: &'a VM,
    heap: &'a mut Heap,
    state: &'a ThreadState,
    scope: &HandleScope<'_>,
    receiver: Handle<'_, Value>,
    key: Handle<'_, Value>,
    value: Handle<'_, Value>,
    method: Handle<'_, Value>,
) -> vm_core::Result<Tagged<'a, Value>> {
    let args = scope.stage(&[
        receiver.as_tagged(heap).erase(),
        key.as_tagged(heap).erase(),
        value.as_tagged(heap).erase(),
    ]);
    match HostCtx::enter(vm, state.runtime(vm, heap), heap, state, method, args, None) {
        Ok(_) => Ok(value.as_tagged(heap).erase()),
        Err(e) => Err(Thrown),
    }
}

macro_rules! apply_store_hit {
    ($vm:expr, $heap:expr, $state:expr, $roots:expr, $scope:expr, $recv:expr, $value:expr, $hit:expr, $mode:expr) => {
        match $hit {
            StoreProbe::Done => Ok($value.as_tagged($heap).erase()),
            StoreProbe::GrowTransition { target, offset } => {
                let target = $scope.handle(target);
                InlineCache::apply_grow_transition($heap, $scope, $recv, target, offset, $value);
                Ok($value.as_tagged($heap).erase())
            }
            StoreProbe::Setter(setter) => {
                let setter = $scope.handle(setter);
                let args = $scope.stage(&[
                    $recv.as_tagged($heap).erase(),
                    $value.as_tagged($heap).erase(),
                ]);
                let v = HostCtx::enter(
                    $vm,
                    $state.runtime($vm, $heap),
                    $heap,
                    $state,
                    setter,
                    args,
                    None,
                )?;
                Ok($scope.handle(v).as_tagged($heap).erase())
            }
            StoreProbe::NativeSetter { index, info } => {
                let accessor = $scope.handle(info);
                let args = $scope.stage(&[$value.as_tagged($heap).erase()]).as_args();
                let info = CallInfo {
                    callee: Some(accessor),
                    receiver: $recv,
                    new_target: None,
                };
                let result = $scope.handle($vm.native(index)(
                    HostCtx::new($vm, $state.runtime($vm, $heap), $heap, $state),
                    info,
                    args,
                )?);
                if result.as_tagged($heap) == $roots.false_object.get($heap).erase()
                    && $mode.is_strict()
                {
                    Err(Errors::throw($heap, $state, VmError::CannotSetProperty))
                } else {
                    Ok($value.as_tagged($heap).erase())
                }
            }
            StoreProbe::Miss => unreachable!(),
        }
    };
}

macro_rules! cached_store {
    ($vm:expr, $heap:expr, $state:expr, $roots:expr, $scope:expr, $base:expr, $fb:expr, $recv:expr, $_name:expr, $value:expr, $mode:expr) => {{
        if let Some(vector) = $state.stack().frame_header($base).feedback($heap) {
            let hit = InlineCache::probe_store(
                $heap,
                Site { vector, slot: $fb },
                $recv.as_tagged($heap),
                $value.as_tagged($heap),
                $mode,
                StoreOp::Named(StoreKind::Set),
            );
            if !matches!(hit, StoreProbe::Miss) {
                return apply_store_hit!(
                    $vm, $heap, $state, $roots, $scope, $recv, $value, hit, $mode
                );
            }
        }
    }};
}

#[handler(StoreNamedProperty)]
pub fn slow_store_named(frame: Frame) {
    let mode = frame.ctx().language_mode();
    let pc = frame.pc();
    let base = frame.ctx().frame_base();
    let name_idx = frame.unsigned::<1>();
    let fb_slot = frame.unsigned::<2>();
    let vm = frame.ctx().vm();
    let state = frame.ctx().state();
    let v = state.handle_scope(|scope| {
        let recv = scope.handle(frame.regs().get(frame.signed::<0>(), frame.ctx().heap()));
        let value = scope.handle(frame.acc());
        let heap = frame.ctx().heap_mut();
        let name = scope.handle(
            state
                .stack()
                .frame_header(base)
                .constants(heap)
                .at(heap, name_idx)
                .erase()
                .as_name(),
        );

        cached_store!(
            vm, heap, state, roots, &scope, base, fb_slot, recv, name, value, mode
        );
        store_named_tail_body(
            vm,
            heap,
            state,
            &scope,
            roots,
            base,
            recv,
            name,
            value,
            Some(fb_slot),
            StoreSemantics::Shadow,
            mode,
        )
    });
    reenter!(pc, v)
}

fn define_descriptor<'s>(
    heap: &Heap,
    scope: &'s HandleScope<'_>,
    value: Handle<'_, Value>,
    flags: u32,
) -> PartialDescriptor<'s> {
    let enumerable = flags & PropertyFlags::DontEnum.bits() == 0;
    let configurable = flags & PropertyFlags::DontDelete.bits() == 0;
    if flags & PropertyFlags::Accessor.bits() != 0 {
        let pair = value
            .as_tagged(heap)
            .get_as::<AccessorPair>(heap)
            .expect("accessor descriptor holds a pair");
        PartialDescriptor {
            value: None,
            get: Some(scope.handle(pair.get.get(heap))),
            set: Some(scope.handle(pair.set.get(heap))),
            writable: None,
            enumerable: Some(enumerable),
            configurable: Some(configurable),
        }
    } else {
        PartialDescriptor {
            value: Some(scope.handle(value.as_tagged(heap))),
            get: None,
            set: None,
            writable: Some(flags & PropertyFlags::ReadOnly.bits() == 0),
            enumerable: Some(enumerable),
            configurable: Some(configurable),
        }
    }
}

#[handler(DefineNamedOwnProperty)]
#[cold]
pub fn slow_define_named_own_property(frame: Frame) {
    let pc = frame.pc();
    let base = frame.ctx().frame_base();
    let name_idx = frame.unsigned::<1>();
    let flags = frame.unsigned::<2>() as u32;
    let fb = frame.unsigned::<3>();
    let vm = frame.ctx().vm();
    let state = frame.ctx().state();
    let val = state.handle_scope(|scope| {
        let recv = scope.handle(frame.regs().get(frame.signed::<0>(), frame.ctx().heap()));
        let value = scope.handle(frame.acc());
        let heap = frame.ctx().heap_mut();
        let name = scope.handle(
            state
                .stack()
                .frame_header(base)
                .constants(heap)
                .at(heap, name_idx)
                .erase()
                .as_name(),
        );
        let feedback = state
            .stack()
            .frame_header(base)
            .feedback(heap)
            .map(|v| scope.handle(v));
        let prev_map = recv
            .as_tagged(heap)
            .as_heap_object()
            .map(|o| scope.handle(o.map(heap)));
        let name_value = scope.handle(name.as_tagged(heap).erase());
        let partial = define_descriptor(heap, &scope, value, flags);
        if let Err(e) = Object::define_property_or_throw(
            vm,
            heap,
            state,
            &scope,
            DefineRequest {
                target: recv,
                key: name_value,
                descriptor: partial,
            },
        ) {
            return Err(Thrown);
        }
        if let (Some(vector), Some(prev_map)) = (feedback, prev_map) {
            InlineCache::record_define_own(
                heap,
                &scope,
                Site { vector, slot: fb },
                recv,
                name,
                prev_map,
            );
        }
        Ok(value.as_tagged(heap).erase())
    });
    reenter!(pc, val)
}

#[handler(DefineKeyedOwnProperty)]
#[cold]
pub fn slow_define_keyed_own_property(frame: Frame) {
    let pc = frame.pc();
    let base = frame.ctx().frame_base();
    let flags = frame.unsigned::<2>() as u32;
    let fb = frame.unsigned::<3>();
    let vm = frame.ctx().vm();
    let state = frame.ctx().state();
    let val = state.handle_scope(|scope| -> vm_core::Result<Tagged<'_, Value>> {
        let recv = scope.handle(frame.regs().get(frame.signed::<0>(), frame.ctx().heap()));
        let raw_key = scope.handle(frame.regs().get(frame.signed::<1>(), frame.ctx().heap()));
        let value = scope.handle(frame.acc());
        let heap = frame.ctx().heap_mut();
        let key = scope.handle(Object::to_property_key(vm, heap, state, raw_key)?);
        let feedback = state
            .stack()
            .frame_header(base)
            .feedback(heap)
            .map(|v| scope.handle(v));
        let (element_index, is_name) = match key.as_tagged(heap).erase().classify_key(heap) {
            Some(Key::Element(index)) => (Some(index), false),
            Some(Key::Name(_)) => (None, true),
            None => (None, false),
        };
        let array_element = element_index.filter(|_| {
            recv.as_tagged(heap)
                .as_heap_object()
                .is_some_and(|o| o.is_array_exotic(heap))
        });
        if is_name && let Some(vector) = feedback {
            match InlineCache::probe_store(
                heap,
                Site {
                    vector: vector.as_tagged(heap),
                    slot: fb,
                },
                recv.as_tagged(heap),
                value.as_tagged(heap),
                LanguageMode::Sloppy,
                StoreOp::Keyed {
                    kind: StoreKind::DefineOwn,
                    name: key.as_tagged(heap),
                },
            ) {
                StoreProbe::Done => return Ok(value.as_tagged(heap).erase()),
                StoreProbe::GrowTransition { target, offset } => {
                    let target = scope.handle(target);
                    InlineCache::apply_grow_transition(heap, &scope, recv, target, offset, value);
                    return Ok(value.as_tagged(heap).erase());
                }
                _ => {}
            }
        }
        let prev_map = recv
            .as_tagged(heap)
            .as_heap_object()
            .map(|o| scope.handle(o.map(heap)));
        let grew = array_element.is_some_and(|index| {
            recv.as_tagged(heap)
                .as_heap_object()
                .is_some_and(|o| index >= o.length())
        });
        let key_value = scope.handle(key.as_tagged(heap).erase());
        let partial = define_descriptor(heap, &scope, value, flags);
        Object::define_property_or_throw(
            vm,
            heap,
            state,
            &scope,
            DefineRequest {
                target: recv,
                key: key_value,
                descriptor: partial,
            },
        )?;
        if let Some(vector) = feedback {
            let site = Site { vector, slot: fb };
            if array_element.is_some() {
                InlineCache::record_element_store(heap, &scope, site, recv, grew);
            } else if is_name && let Some(prev_map) = prev_map {
                InlineCache::record_define_own(heap, &scope, site, recv, key, prev_map);
            }
        }
        Ok(value.as_tagged(heap).erase())
    });
    reenter!(pc, val)
}

#[handler(StoreInArrayLiteral)]
#[cold]
pub fn slow_store_in_array_literal(frame: Frame) {
    let pc = frame.pc();
    let base = frame.ctx().frame_base();
    let index = frame.unsigned::<1>();
    let fb = frame.unsigned::<2>();
    let vm = frame.ctx().vm();
    let state = frame.ctx().state();
    let val = state.handle_scope(|scope| -> vm_core::Result<Tagged<'_, Value>> {
        let recv = scope.handle(frame.regs().get(frame.signed::<0>(), frame.ctx().heap()));
        let value = scope.handle(frame.acc());
        let heap = frame.ctx().heap_mut();
        let feedback = state
            .stack()
            .frame_header(base)
            .feedback(heap)
            .map(|v| scope.handle(v));
        let grew = recv
            .as_tagged(heap)
            .as_heap_object()
            .is_some_and(|o| o.is_array_exotic(heap) && index >= o.length());
        let key = scope.handle(Smi::new(index as i64).into_tagged());
        Object::define_property_or_throw(
            vm,
            heap,
            state,
            &scope,
            DefineRequest {
                target: recv,
                key,
                descriptor: PartialDescriptor::data(value),
            },
        )?;
        if let Some(vector) = feedback {
            InlineCache::record_element_store(heap, &scope, Site { vector, slot: fb }, recv, grew);
        }
        Ok(value.as_tagged(heap).erase())
    });
    reenter!(pc, val)
}

#[handler(StoreGlobal)]
pub fn slow_store_global(frame: Frame) {
    let mode = frame.ctx().language_mode();
    let pc = frame.pc();
    let base = frame.ctx().frame_base();
    let name_idx = frame.unsigned::<0>();
    let fb_slot = frame.unsigned::<1>();
    let vm = frame.ctx().vm();
    let state = frame.ctx().state();
    let realm = frame.ctx().realm();
    let val = state.handle_scope(|scope| {
        let value = scope.handle(frame.acc());
        let heap = frame.ctx().heap_mut();
        let name = scope.handle(
            state
                .stack()
                .frame_header(base)
                .constants(heap)
                .at(heap, name_idx)
                .erase()
                .as_name(),
        );
        let global = realm
            .map(|realm| realm.global_object.get_handle(heap, &scope))
            .unwrap_or_else(|| roots.global_object.get_handle(heap, &scope))
            .erase();
        let name_value = name.as_tagged(heap).erase();
        let realm_table = realm.map(|realm| realm.script_context_table.get(heap));
        match global_lexical_set_in(realm_table, heap, name_value, value.as_tagged(heap)) {
            Ok(Some(binding)) => {
                if let Some(vector) = state.stack().frame_header(base).feedback(heap) {
                    record_global_lexical(
                        heap,
                        vector,
                        fb_slot,
                        binding.context,
                        binding.slot_index,
                        binding.info,
                    );
                }
                return Ok(value.as_tagged(heap).erase());
            }
            Ok(None) => {}
            Err(err) => bail!(heap, state, err),
        }
        cached_store!(
            vm, heap, state, roots, &scope, base, fb_slot, global, name, value, mode
        );
        // contextual store: a strict undeclared global raises
        // ReferenceError inside `Object::set_property`
        store_named_tail(
            vm,
            heap,
            state,
            &scope,
            roots,
            base,
            global,
            name,
            value,
            Some(fb_slot),
            StoreSemantics::WriteThrough,
            true,
            mode,
        )
    });
    reenter!(pc, val)
}

#[handler(StoreNamedPropertyNoShadow)]
pub fn slow_store_named_no_shadow(frame: Frame) {
    let mode = frame.ctx().language_mode();
    let pc = frame.pc();
    let base = frame.ctx().frame_base();
    let name_idx = frame.unsigned::<1>();
    let fb_slot = frame.unsigned::<2>();
    let vm = frame.ctx().vm();
    let state = frame.ctx().state();
    let val = state.handle_scope(|scope| {
        let recv = scope.handle(frame.regs().get(frame.signed::<0>(), frame.ctx().heap()));
        let value = scope.handle(frame.acc());
        let heap = frame.ctx().heap_mut();
        let name = scope.handle(
            state
                .stack()
                .frame_header(base)
                .constants(heap)
                .at(heap, name_idx)
                .erase()
                .as_name(),
        );
        cached_store!(
            vm, heap, state, roots, &scope, base, fb_slot, recv, name, value, mode
        );
        store_named_tail_body(
            vm,
            heap,
            state,
            &scope,
            roots,
            base,
            recv,
            name,
            value,
            Some(fb_slot),
            StoreSemantics::WriteThrough,
            mode,
        )
    });
    reenter!(pc, val)
}

#[handler(AddParent)]
#[cold]
pub fn slow_add_parent(frame: Frame) {
    let pc = frame.pc();
    let recv_reg = frame.signed::<0>();
    let name_idx = frame.unsigned::<1>();
    let base = frame.ctx().frame_base();
    let vm = frame.ctx().vm();
    let state = frame.ctx().state();
    let val = state.handle_scope(|scope| {
        let receiver = scope.handle(frame.regs().get(recv_reg, frame.ctx().heap()));
        let value = scope.handle(frame.acc());
        let heap = frame.ctx().heap_mut();
        let name = scope.handle(
            state
                .stack()
                .frame_header(base)
                .constants(heap)
                .at(heap, name_idx)
                .erase()
                .as_name(),
        );
        let Some(receiver) = scope.cast::<Object>(heap, receiver.as_tagged(heap)) else {
            bail!(heap, state, VmError::InvalidOperandType);
        };
        Object::add_parent(vm, heap, state, receiver, name, value, ParentMode::Default)?;
        Ok(value.as_tagged(heap).erase())
    });
    reenter!(pc, val)
}

// --- construct ---

#[handler(Construct)]
pub fn slow_construct(frame: Frame) {
    let pc = frame.pc();
    let callee_reg = frame.signed::<0>();
    let args_base = frame.signed::<1>();
    let count = frame.unsigned::<2>();
    let base = frame.ctx().frame_base();
    let vm = frame.ctx().vm();
    let state = frame.ctx().state();
    let val = state.handle_scope(|scope| -> vm_core::Result<Tagged<'_, Value>> {
        let callee = scope.handle(frame.regs().get(callee_reg, frame.ctx().heap()));
        let heap = frame.ctx().heap_mut();
        let Some(obj) = callee.as_tagged(heap).as_heap_object() else {
            bail!(heap, state, VmError::InvalidOperandType);
        };
        if !obj.map(heap).kind().is_constructor() {
            bail!(heap, state, VmError::InvalidOperandType);
        }
        let args = state.stack().args(base, args_base, count);
        if let Some(proxy) = scope.cast::<ProxyObject>(heap, callee.as_tagged(heap)) {
            return Proxy::construct(vm, heap, state, proxy, args, callee);
        }
        if obj.map(heap).kind().is_bound() {
            let forwarded: Vec<Handle<'_, Value>> = (0..args.len())
                .map(|index| args.get_handle(heap, index))
                .collect();
            return HostCtx::enter_bound(
                vm,
                state.runtime(vm, heap),
                heap,
                state,
                callee,
                &forwarded,
                Some(callee),
            );
        }
        // a derived constructor's `this` is the hole until `super()` binds
        // it; ordinary and base-class constructors synthesize the receiver
        let derived = obj.map(heap).kind().is_class_constructor()
            && obj
                .callable_info(heap)
                .is_some_and(|info| info.function_kind().is_derived_class_constructor());
        let callee_obj = scope
            .cast::<Object>(heap, callee.as_tagged(heap))
            .expect("constructible callee is an object");
        let receiver = if derived {
            roots.the_hole.get_handle(heap, &scope).erase()
        } else {
            let r = Object::create_construct_receiver_value(vm, heap, state, callee_obj.erase())?;
            scope.handle(r)
        };
        let mut staged: Vec<Tagged<'_, Value>> = Vec::with_capacity(count + 1);
        staged.push(receiver.as_tagged(heap).erase());
        staged.extend(args.iter(heap));
        let staged = scope.stage(&staged);
        let result = scope.handle(HostCtx::enter(
            vm,
            state.runtime(vm, heap),
            heap,
            state,
            callee_obj.erase(),
            staged,
            Some(callee_obj.erase()),
        )?);
        if result.as_tagged(heap).is_primitive(heap) {
            if derived {
                bail!(heap, state, VmError::InvalidOperandType);
            }
            Ok(receiver.as_tagged(heap).erase())
        } else {
            Ok(result.as_tagged(heap).erase())
        }
    });
    reenter!(pc, val)
}
