#![cfg_attr(
    feature = "fast",
    feature(explicit_tail_calls, rust_preserve_none_cc, fn_align)
)]
#![allow(incomplete_features)]
#![allow(unused_imports, unused_macros, unused_unsafe, unused_variables)]

use bytecode::{Opcode, TestTypeKind};
use core::hint::black_box;
use std::marker::PhantomData;
use vm_core::{
    Acc, CallTarget, CallableInfoObject, Callee, Compare, Conditions, ContextInit, ContextObject,
    Convert, Ctx, Dynamic, ErasedRuntimeState, Errors, FeedbackVector, FixedArray, FrameMeta,
    GetRequest, GlobalLexicalProbe, Handle, HandleSlice, Heap, HeapRef, InlineCache, LanguageMode,
    LoadProbe, NativeIndex, Object, Ops, Regs, Result, ScopeInfo, ScriptContextTable, SignalAction,
    Site, Smi, StoreKind, StoreOp, StoreProbe, StringRef, Termination, ThreadState, Thrown, VM,
    Value, VmError, bail, bootstrap::WellKnown,
};

/// Single authoritative opcode-to-handler list shared by all three backends.
macro_rules! opcode_table {
    ($macro:ident, $($prefix:tt)*) => {
        $macro!(
            $($prefix)*;
            Load => op_load,
            Move => op_move,
            Store => op_store,
            Add => op_add,
            regs CallNative => op_call_native,
            Jump => op_jump,
            JumpIfTruthy => op_jump_if_truthy,
            JumpIfFalsy => op_jump_if_falsy,
            JumpIfNotUndefined => op_jump_if_not_undefined,
            JumpIfNullish => op_jump_if_nullish,
            JumpIfNotNullish => op_jump_if_not_nullish,
            JumpLoop => op_jump_loop,
            regs CallNoFeedback => op_call_no_feedback,
            regs Call => op_call,
            regs CallMethod0 => op_call_method0,
            regs CallMethod1 => op_call_method1,
            regs CallMethod2 => op_call_method2,
            regs BinaryOp => op_binary_op,
            regs UnaryOp => op_unary_op,
            regs CallFunction0 => op_call_function0,
            regs CallFunction1 => op_call_function1,
            regs CallFunction2 => op_call_function2,
            regs Construct => op_construct,
            LoadSmi => op_load_smi,
            LoadZero => op_load_zero,
            LoadConstant => op_load_constant,
            LoadUndefined => op_load_undefined,
            LoadNull => op_load_null,
            LoadTrue => op_load_true,
            LoadFalse => op_load_false,
            TailGuard => op_tail_guard,
            TestType => op_test_type,
            LoadLength => op_load_length,
            LoadGlobal => op_load_global,
            Sub => op_sub,
            Mul => op_mul,
            Div => op_div,
            Mod => op_mod,
            Exp => op_exp,
            Negate => op_negate,
            AddImmediate => op_add_immediate,
            SubImmediate => op_sub_immediate,
            MulImmediate => op_mul_immediate,
            DivImmediate => op_div_immediate,
            ModImmediate => op_mod_immediate,
            ExpImmediate => op_exp_immediate,
            AddLoc => op_add_loc,
            SubLoc => op_sub_loc,
            BitwiseOr => op_bitwise_or,
            BitwiseXor => op_bitwise_xor,
            BitwiseAnd => op_bitwise_and,
            ShiftLeft => op_shift_left,
            ShiftRight => op_shift_right,
            ShiftRightLogical => op_shift_right_logical,
            BitwiseOrImmediate => op_bitwise_or_immediate,
            BitwiseXorImmediate => op_bitwise_xor_immediate,
            BitwiseAndImmediate => op_bitwise_and_immediate,
            ShiftLeftImmediate => op_shift_left_immediate,
            ShiftRightImmediate => op_shift_right_immediate,
            ShiftRightLogicalImmediate => op_shift_right_logical_immediate,
            Equal => op_equal,
            LessThan => op_less_than,
            GreaterThan => op_greater_than,
            LessThanOrEqual => op_less_than_or_equal,
            GreaterThanOrEqual => op_greater_than_or_equal,
            EqualStrict => op_equal_strict,
            TestReferenceEqual => op_test_reference_equal,
            TestTypeof => op_test_typeof,
            InstanceOf => op_instance_of,
            CompareJump => op_compare_jump,
            SwitchInt => op_switch_int,
            SwitchAtom => op_switch_atom,
            ArraySlice => op_array_slice,
            IncLoc => op_inc_loc,
            DecLoc => op_dec_loc,
            LoadKeyedProperty => op_load_keyed_property,
            LoadIndexed => op_load_indexed,
            LoadIndexedOrHole => op_load_indexed_or_hole,
            LoadKeyedPropertyReg => op_load_keyed_property_reg,
            LoadElementImm => op_load_element_imm,
            LoadNamedProperty => op_load_named_property,
            LoadOwnSlotOrHole => op_load_own_slot_or_hole,
            OwnSlotCount => op_own_slot_count,
            StoreNamedProperty => op_store_named_property,
            StoreKeyedProperty => op_store_keyed_property,
            StoreIndexed => op_store_indexed,
            StoreNamedPropertyNoShadow => op_store_named_property_no_shadow,
            StoreKeyedPropertyNoShadow => op_store_keyed_property_no_shadow,
            StoreGlobal => op_store_global,
            CreateClosure => op_create_closure,
            Throw => op_throw,
            regs Signal => op_signal,
            ResumeUnwind => op_resume_unwind,
            AddParent => op_add_parent,
            DefineNamedOwnProperty => op_define_named_own_property,
            DefineKeyedOwnProperty => op_define_keyed_own_property,
            StoreInArrayLiteral => op_store_in_array_literal,
            LoadContextSlot => op_load_context_slot,
            StoreContextSlot => op_store_context_slot,
            PushContext => op_push_context,
            PopContext => op_pop_context,
            CreateFunctionContext => op_create_function_context,
            CreateEmptyArrayLiteral => op_create_empty_array_literal,
            CreateSizedArrayLiteral => op_create_sized_array_literal,
            CreateRestParameter => op_create_rest_parameter,
            CreateEmptyObjectLiteral => op_create_empty_object_literal,
            CreateObjectLiteral => op_create_object_literal,
            FinalizeObjectLiteral => op_finalize_object_literal,
            CreateBlockContext => op_create_block_context,
            LoadHole => op_load_hole,
            LoadNewTarget => op_load_new_target,
            LoadContext => op_load_context,
            LoadCurrentClosure => op_load_current_closure,
            ThrowReferenceErrorIfHole => op_throw_reference_error_if_hole,
            LoadGlobalNoThrow => op_load_global_no_throw,
        );
    };
}

pub mod handler;
#[cfg(all(not(feature = "fast"), debug_assertions))]
pub mod loop_call;
#[cfg(not(feature = "fast"))]
pub mod loop_match;
#[cfg(feature = "fast")]
pub mod register_probe;
#[cfg(feature = "fast")]
pub mod tail_call;

#[cfg(all(not(feature = "fast"), debug_assertions))]
pub use loop_call::LoopCallInterpreter;
#[cfg(all(not(feature = "fast"), not(debug_assertions)))]
pub use loop_match::LoopMatchInterpreter;
#[cfg(feature = "fast")]
pub use tail_call::{DispatchTable, Handler, TailCallInterpreter};
#[cfg(feature = "fast")]
use tail_call::{TableArg, throw_dispatch};
pub use vm_core::{EntryFn, Interpreter};

#[cfg(feature = "fast")]
pub type DefaultInterpreter = tail_call::TailCallInterpreter;
#[cfg(all(not(feature = "fast"), debug_assertions))]
pub type DefaultInterpreter = loop_call::LoopCallInterpreter;
#[cfg(all(not(feature = "fast"), not(debug_assertions)))]
pub type DefaultInterpreter = loop_match::LoopMatchInterpreter;
mod slow;
mod utils;

/// Pinned FP register payload forwarded through tail calls to numeric slow paths.
#[derive(Clone, Copy)]
pub struct FloatReg(f64);

impl FloatReg {
    #[inline(always)]
    pub fn new(v: f64) -> FloatReg {
        FloatReg(v)
    }

    #[inline(always)]
    pub fn get(self) -> f64 {
        black_box(self.0)
    }
}

#[derive(Clone, Copy)]
pub struct RootsArg<'s>(&'s WellKnown);

impl<'s> RootsArg<'s> {
    #[inline(always)]
    pub fn new(known: &'s WellKnown) -> RootsArg<'s> {
        RootsArg(known)
    }

    #[inline(always)]
    pub fn known(&self, _heap: &Heap) -> &'s WellKnown {
        self.0
    }
}

impl core::ops::Deref for RootsArg<'_> {
    type Target = WellKnown;

    #[inline(always)]
    fn deref(&self) -> &WellKnown {
        self.0
    }
}

#[cfg(all(feature = "star_fusion", feature = "fast"))]
const fn star_lookahead(op: Opcode) -> bool {
    matches!(
        op,
        Opcode::Load
            | Opcode::LoadSmi
            | Opcode::LoadConstant
            | Opcode::LoadZero
            | Opcode::LoadUndefined
            | Opcode::LoadNull
            | Opcode::LoadTrue
            | Opcode::LoadFalse
            | Opcode::LoadHole
            | Opcode::LoadGlobal
            | Opcode::LoadNamedProperty
            | Opcode::LoadKeyedProperty
            | Opcode::LoadElementImm
            | Opcode::LoadNewTarget
            | Opcode::LoadContextSlot
            | Opcode::Add
            | Opcode::Sub
            | Opcode::Mul
            | Opcode::Div
            | Opcode::Mod
            | Opcode::Exp
            | Opcode::BitwiseOr
            | Opcode::BitwiseXor
            | Opcode::BitwiseAnd
            | Opcode::ShiftLeft
            | Opcode::ShiftRight
            | Opcode::ShiftRightLogical
            | Opcode::AddImmediate
            | Opcode::SubImmediate
            | Opcode::MulImmediate
            | Opcode::DivImmediate
            | Opcode::ModImmediate
            | Opcode::ExpImmediate
            | Opcode::BitwiseOrImmediate
            | Opcode::BitwiseXorImmediate
            | Opcode::BitwiseAndImmediate
            | Opcode::ShiftLeftImmediate
            | Opcode::ShiftRightImmediate
            | Opcode::ShiftRightLogicalImmediate
            | Opcode::AddLoc
            | Opcode::SubLoc
    )
}

/// Placeholder receiver rewritten by `#[handler]`.
#[doc(hidden)]
pub struct Frame;

#[inline(always)]
pub fn execute_with<'h, F>(
    vm: &VM,
    runtime: &dyn ErasedRuntimeState,
    heap: &'h mut Heap,
    state: &ThreadState,
    callable: Handle<'_, Object>,
    args: HandleSlice<'_>,
    new_target: Option<Handle<'_, Dynamic>>,
    dispatch: F,
) -> Result<Value<'h>>
where
    F: for<'a> FnOnce(&mut Ctx<'a>) -> Result<Acc>,
{
    if state.rust_stack_exhausted() {
        bail!(heap, state, VmError::StackOverflow);
    }
    let stack = state.stack();
    let saved_top = stack.top();
    let saved_host_pc = state.host_pc();
    let was_active = state.is_frame_active();
    let outer = was_active.then(|| state.frame_base());

    state.enter_execute();
    let result = state.handle_scope(|scope| {
        let saved_error_maps = state.realm_error_maps(heap).map(|m| scope.handle(m));
        let frame_result = start_frame(
            vm, runtime, heap, state, callable, args, new_target, dispatch,
        );
        state.set_realm_error_maps(heap, saved_error_maps.map(|m| m.get(heap)));
        let acc = frame_result?;
        if state.park_pending() {
            let rooted = scope.handle(acc.get(heap));
            return Ok(rooted.get(heap));
        }
        let threw = acc.is_exception();
        stack.set_top(saved_top);
        state.set_host_pc(saved_host_pc);
        if let Some(outer) = outer {
            state.set_frame_base(outer);
        } else {
            state.set_frame_active(false);
        }
        if threw {
            Err(Thrown)
        } else {
            Ok(acc.get(heap))
        }
    });
    state.leave_execute();
    result
}

#[inline(always)]
fn start_frame<'h, F>(
    vm: &'h VM,
    runtime: &'h dyn ErasedRuntimeState,
    heap: &'h mut Heap,
    state: &'h ThreadState,
    callable: Handle<'_, Object>,
    args: HandleSlice<'_>,
    new_target: Option<Handle<'h, Dynamic>>,
    dispatch: F,
) -> Result<Acc>
where
    F: for<'a> FnOnce(&mut Ctx<'a>) -> Result<Acc>,
{
    match callable.get(heap).erase().call_target(heap) {
        None | Some(CallTarget::Proxy(_)) | Some(CallTarget::Bound { .. }) => {
            bail!(heap, state, VmError::NotCallable)
        }
        Some(CallTarget::Native(rt)) => Ok(Acc::from_result(utils::call_native_target(
            vm,
            runtime,
            heap,
            state,
            rt,
            callable.erase(),
            args,
            new_target,
        ))),
        Some(CallTarget::Bytecode {
            target,
            info,
            context,
            code,
            kind,
        }) => {
            if new_target.is_none() && kind.is_class_constructor() {
                bail!(heap, state, VmError::ClassConstructorCalled);
            }
            let stack = state.stack();
            let new_target_value = match &new_target {
                Some(nt) => nt.get(heap),
                None => vm.known().undefined.get(heap).erase(),
            };
            #[cfg(feature = "jit")]
            let jit = info.jit_entry().and_then(|entry| {
                let code = vm.jit().compiled_code(entry);
                if code.is_none() {
                    vm.jit().note_call(heap, entry);
                }
                code
            });
            let needs_bind_this = new_target.is_none() && info.needs_bind_this();
            let caller_meta = if state.is_frame_active() {
                FrameMeta {
                    base: state.frame_base(),
                    pc: state.host_pc(),
                    instr_size: 0,
                }
            } else {
                FrameMeta::ROOT
            };
            let Some(frame) = stack.push_frame_values(
                heap,
                caller_meta,
                Callee {
                    callable: target.erase(),
                    info,
                    context,
                    code,
                },
                new_target_value,
                args.as_values(heap),
                false,
            ) else {
                bail!(heap, state, VmError::StackOverflow);
            };
            if !state.is_frame_active() {
                state.set_task_base(frame.base);
            }
            state.set_frame_base(frame.base);
            state.set_frame_active(true);
            if needs_bind_this {
                utils::bind_this_on_enter(vm, heap, state, frame.base)?;
            }

            let mut ctx = Ctx::new(vm, state, heap, frame.base);
            #[cfg(feature = "jit")]
            if let Some(code) = jit {
                utils::enter_compiled(&mut ctx, code);
            }
            dispatch(&mut ctx)
        }
    }
}

#[inline(always)]
pub fn resume_with<'h, F>(
    vm: &'h VM,
    heap: &'h mut Heap,
    state: &'h ThreadState,
    dispatch: F,
) -> Result<Value<'h>>
where
    F: for<'a> FnOnce(&mut Ctx<'a>, *const u8, Acc) -> Result<Acc>,
{
    let stack = state.stack();
    state.enter_execute();
    let result = state.handle_scope(|scope| {
        let mut ctx = Ctx::new(vm, state, heap, state.task_base());
        if state.frame_base() != state.task_base() {
            ctx.switch_frame(state.frame_base());
        }
        ctx.reload_code();
        let ip = unsafe { ctx.code_ptr().add(state.resume_pc()) };
        let acc = Acc::set(state.acc_slot().get(ctx.heap()));
        let result = dispatch(&mut ctx, ip, acc)?;
        drop(ctx);
        if state.park_pending() {
            let rooted = scope.handle(result.get(heap));
            return Ok(rooted.get(heap));
        }
        let threw = result.is_exception();
        stack.set_top(0);
        state.set_frame_active(false);
        if threw {
            Err(Thrown)
        } else {
            Ok(result.get(heap))
        }
    });
    state.leave_execute();
    result
}
