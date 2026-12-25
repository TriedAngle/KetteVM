use crate::RootsArg;
use crate::utils;
use crate::utils::{CallFault, StagedCall};
#[cfg(not(debug_assertions))]
use crate::{execute_with, handler, resume_with};

#[cfg(not(debug_assertions))]
use bytecode::Opcode;
#[cfg(not(debug_assertions))]
use handler_derive::match_step;
use vm_core::{Acc, Conditions, Ctx, Regs, Result, SignalAction, VmError};
#[cfg(not(debug_assertions))]
use vm_core::{
    Dynamic, EntryFn, ErasedRuntimeState, Handle, HandleSlice, Heap, Interpreter, Object,
    ThreadState, Unwind, VM, Value,
};

#[cfg(not(debug_assertions))]
pub struct LoopMatchInterpreter;

#[cfg(not(debug_assertions))]
impl Interpreter for LoopMatchInterpreter {
    const EXECUTE: EntryFn = execute;
    const RESUME: vm_core::ResumeFn = resume;
}

#[inline(always)]
pub fn offset(ctx: &Ctx<'_>, pc: usize) -> *const u8 {
    unsafe { ctx.code_ptr().add(pc) }
}

/// Successor sentinel meaning "this instruction threw".
#[inline(always)]
pub fn throw_ptr() -> *const u8 {
    usize::MAX as *const u8
}

/// Continue at `next_pc`, requesting a window rebase when the stack moved.
#[inline(always)]
pub fn reenter_offset(ctx: &Ctx<'_>, regs: Regs, next_pc: usize) -> *const u8 {
    if regs.is_stale(ctx) {
        ctx.request_reload(next_pc);
        throw_ptr()
    } else {
        offset(ctx, next_pc)
    }
}

#[inline(always)]
pub fn reenter_acc(
    ctx: &mut Ctx<'_>,
    regs: Regs,
    acc: &mut Acc,
    pc: usize,
    next_pc: usize,
) -> *const u8 {
    let threw = acc.is_exception();
    ctx.reload_code();
    if threw {
        ctx.set_throw_pc(pc);
        throw_ptr()
    } else if ctx.state().park_requested() {
        ctx.state()
            .suspend_for_park(pc, next_pc, acc.get(ctx.heap()));
        core::ptr::null()
    } else {
        reenter_offset(ctx, regs, next_pc)
    }
}

pub fn call_enter<'h>(
    staged: Result<StagedCall, CallFault>,
    pc: usize,
    next_pc: usize,
    acc: &mut Acc,
    ctx: &mut Ctx<'h>,
    roots: RootsArg<'h>,
) -> *const u8 {
    match staged {
        Ok(StagedCall::Frame { code_ptr, .. }) => {
            *acc = Acc::set(roots.undefined.get_value(ctx.heap()));
            code_ptr
        }
        other => {
            ctx.state().set_host_pc(pc);
            match utils::finish_non_frame_call(ctx, other) {
                utils::NonFrameOutcome::Enter { code_ptr, .. } => {
                    *acc = Acc::set(roots.undefined.get_value(ctx.heap()));
                    code_ptr
                }
                utils::NonFrameOutcome::Return(v) => {
                    *acc = v;
                    let regs = ctx.regs();
                    reenter_acc(ctx, regs, acc, pc, next_pc)
                }
            }
        }
    }
}

#[cold]
#[inline(never)]
fn op_return_special<'h>(
    regs: Regs,
    acc: &mut Acc,
    ctx: &mut Ctx<'h>,
    roots: RootsArg<'h>,
) -> *const u8 {
    if regs.frame_header().is_signal() {
        let heap = ctx.heap();
        if acc.get(heap) != roots.the_hole.get_value(heap) {
            let (caller, code_ptr, _regs) = Conditions::finish_signal_resume(ctx);
            return unsafe { code_ptr.add(caller.pc) };
        }
        let (caller, action) = Conditions::decline_signal(ctx);
        return match action {
            SignalAction::EnterFrame { code_ptr, .. } => {
                *acc = Acc::set(roots.undefined.get_value(ctx.heap()));
                code_ptr
            }
            SignalAction::Resumed(res) => {
                *acc = res;
                if ctx.state().park_requested() {
                    ctx.state().suspend_for_park(
                        caller.handler_pc(),
                        caller.pc,
                        acc.get(ctx.heap()),
                    );
                    return core::ptr::null();
                }
                unsafe { ctx.code_ptr().add(caller.pc) }
            }
            SignalAction::Throw => {
                ctx.set_throw_pc(caller.handler_pc());
                throw_ptr()
            }
        };
    }
    let heap = ctx.heap();
    let val = acc.get(heap);
    if val.is_primitive(heap) {
        let this_val = regs.get(0, heap);
        if this_val == roots.the_hole.get_value(heap) {
            let (caller, crossed) = ctx.stack().pop_frame(ctx.frame_base());
            ctx.switch_frame_return(caller.base, crossed);
            let _ = ctx.throw(VmError::UninitializedVariable);
            ctx.set_throw_pc(caller.pc);
            return throw_ptr();
        }
        *acc = Acc::set(this_val);
    } else {
        *acc = Acc::set(val);
    }
    let (caller, crossed) = ctx.stack().pop_frame(ctx.frame_base());
    let (code_ptr, _regs) = ctx.switch_frame_return(caller.base, crossed);
    unsafe { code_ptr.add(caller.pc) }
}

#[inline(always)]
pub fn op_return<'h, const STRIDE: usize>(
    _ip: *const u8,
    regs: Regs,
    acc: &mut Acc,
    ctx: &mut Ctx<'h>,
    roots: RootsArg<'h>,
) -> *const u8 {
    if ctx.frame_base() == ctx.base_anchor() {
        return core::ptr::null();
    }
    let (_, _, _, is_special) = regs.frame_header().return_info();
    if is_special {
        return op_return_special(regs, acc, ctx, roots);
    }
    let (caller, crossed) = ctx.stack().pop_frame(ctx.frame_base());
    let (code_ptr, _regs) = ctx.switch_frame_return(caller.base, crossed);
    unsafe { code_ptr.add(caller.pc) }
}

#[cfg(not(debug_assertions))]
pub fn execute<'h>(
    vm: &VM,
    runtime: &dyn ErasedRuntimeState,
    heap: &'h mut Heap,
    state: &ThreadState,
    callable: Handle<'_, Object>,
    args: HandleSlice<'_>,
    new_target: Option<Handle<'_, Dynamic>>,
) -> Result<Value<'h>> {
    execute_with(
        vm,
        runtime,
        heap,
        state,
        callable,
        args,
        new_target,
        |ctx| {
            let acc = Acc::set(ctx.vm().known().undefined.get_value(ctx.heap()));
            run_dispatch(ctx, ctx.code_ptr(), acc)
        },
    )
}

#[cfg(not(debug_assertions))]
pub fn resume<'h>(vm: &'h VM, heap: &'h mut Heap, state: &'h ThreadState) -> Result<Value<'h>> {
    resume_with(vm, heap, state, run_dispatch)
}

#[cfg(not(debug_assertions))]
#[cold]
#[inline(never)]
fn handle_special<'h>(
    ctx: &mut Ctx<'h>,
    ip: &mut *const u8,
    regs: &mut Regs,
    acc: &mut Acc,
    frame_base: &mut usize,
) -> bool {
    if ip.is_null() {
        return true;
    }
    if let Some(pc) = ctx.take_reload() {
        *regs = ctx.regs();
        *frame_base = ctx.frame_base();
        *ip = offset(ctx, pc);
        return false;
    }
    match Unwind::from_fault(ctx, ctx.throw_pc()) {
        Unwind::Caught { pc, ex } => {
            *acc = Acc::set(ex);
            *frame_base = ctx.frame_base();
            *regs = ctx.regs();
            ctx.reload_code();
            *ip = offset(ctx, pc);
            false
        }
        Unwind::Escaped => {
            *acc = Acc::EXCEPTION;
            true
        }
    }
}

#[cfg(not(debug_assertions))]
#[repr(C)]
struct DispatchState {
    ip: *const u8,
    _pad0: u64,
    acc: Acc,
    _pad1: u64,
    regs: Regs,
    _pad2: u64,
    frame_base: usize,
}

#[cfg(not(debug_assertions))]
fn run_dispatch<'h>(ctx: &mut Ctx<'h>, ip: *const u8, acc: Acc) -> Result<Acc> {
    // Keep hot dispatch locals 16-byte separated to avoid ARM64 stp/ldp stalls.
    let mut s = DispatchState {
        ip,
        _pad0: 0,
        acc,
        _pad1: 0,
        regs: ctx.regs(),
        _pad2: 0,
        frame_base: ctx.frame_base(),
    };
    let roots = RootsArg::new(ctx.vm().known());
    loop {
        if (s.ip as usize).wrapping_add(1) <= 1
            && handle_special(ctx, &mut s.ip, &mut s.regs, &mut s.acc, &mut s.frame_base)
        {
            return Ok(s.acc);
        }
        step::<1>(
            ctx,
            &mut s.ip,
            &mut s.regs,
            &mut s.acc,
            &mut s.frame_base,
            roots,
        );
    }
}

#[cfg(not(debug_assertions))]
opcode_table!(match_step, ret => op_return);
