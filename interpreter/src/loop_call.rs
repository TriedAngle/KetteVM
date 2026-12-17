use crate::loop_match::{offset, op_return, throw_ptr};
use crate::{RootsArg, execute_with, handler, resume_with};
use bytecode::Opcode;
use handler_derive::loop_call_table;
use vm_core::{
    Acc, Ctx, Dynamic, EntryFn, ErasedRuntimeState, Handle, HandleSlice, Heap, Interpreter, Object,
    Regs, Result, ThreadState, Unwind, VM, Value,
};

type DebugHandler = for<'h> fn(*const u8, Regs, &mut Acc, &mut Ctx<'h>, RootsArg<'h>) -> *const u8;

#[inline(always)]
fn debug_trap<'h, const STRIDE: usize>(
    _ip: *const u8,
    _regs: Regs,
    _acc: &mut Acc,
    _ctx: &mut Ctx<'_>,
    _roots: RootsArg<'_>,
) -> *const u8 {
    unreachable!("invalid opcode")
}

#[inline(always)]
fn step_wide<'h, const STRIDE: usize>(
    ip: *const u8,
    regs: Regs,
    acc: &mut Acc,
    ctx: &mut Ctx<'h>,
    roots: RootsArg<'h>,
) -> *const u8 {
    let op = unsafe { *ip.add(1) };
    WIDE[op as usize](ip, regs, acc, ctx, roots)
}

opcode_table!(loop_call_table, wide => step_wide, ret => op_return);

pub struct LoopCallInterpreter;

impl Interpreter for LoopCallInterpreter {
    const EXECUTE: EntryFn = execute;
    const RESUME: vm_core::ResumeFn = resume;
}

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
            dispatch_at(ctx, ctx.code_ptr(), acc)
        },
    )
}

pub fn resume<'h>(vm: &'h VM, heap: &'h mut Heap, state: &'h ThreadState) -> Result<Value<'h>> {
    resume_with(vm, heap, state, dispatch_at)
}

pub fn dispatch_at<'h>(ctx: &mut Ctx<'h>, mut ip: *const u8, mut acc: Acc) -> Result<Acc> {
    let mut regs = ctx.regs();
    let roots = RootsArg::new(ctx.vm().known());

    loop {
        let op = unsafe { *ip };
        ip = NARROW[op as usize](ip, regs, &mut acc, ctx, roots);
        regs = ctx.regs();

        if ip.is_null() {
            return Ok(acc);
        }
        if ip == throw_ptr() {
            if let Some(pc) = ctx.take_reload() {
                ip = offset(ctx, pc);
                continue;
            }
            match Unwind::from_fault(ctx, ctx.throw_pc()) {
                Unwind::Caught { pc, ex } => {
                    acc = Acc::set(ex);
                    regs = ctx.regs();
                    ctx.reload_code();
                    ip = offset(ctx, pc);
                }
                Unwind::Escaped => {
                    return Ok(Acc::EXCEPTION);
                }
            }
        }
    }
}
