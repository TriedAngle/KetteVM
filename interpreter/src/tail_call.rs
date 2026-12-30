//! Tail-call (nightly, `fast`) backend.

use crate::{FloatReg, Frame, RootsArg, execute_with, handler, resume_with};
use bytecode::Opcode;
use handler_derive::{handler, handler_tail_call, tail_call_table};
use vm_core::{
    Acc, Conditions, Ctx, Dynamic, EntryFn, ErasedRuntimeState, Handle, HandleSlice, Heap,
    Interpreter, Object, Ops, Regs, Result, SignalAction, ThreadState, Unwind, VM, Value, VmError,
};

#[macro_export]
macro_rules! ip {
    ($ip:expr) => {
        $ip
    };
}

#[macro_export]
macro_rules! pc {
    ($ip:expr, $x:expr) => {{ $ip as usize - $x.code_ptr() as usize }};
}

#[macro_export]
macro_rules! regs {
    ($r:expr) => {
        $r
    };
}

#[macro_export]
macro_rules! acc {
    ($acc:expr, $x:expr) => {{ $acc.get($x.heap()) }};
}

#[macro_export]
macro_rules! float {
    ($f:expr) => {{ $f.get() }};
}

#[macro_export]
macro_rules! set_acc {
    ($acc:ident, $v:expr) => {
        $acc = Acc::set($v)
    };
}

#[macro_export]
macro_rules! set_acc_smi {
    ($acc:ident, $v:expr) => {
        $acc = Acc::from_smi_bits($v)
    };
}

#[macro_export]
macro_rules! set_acc_result {
    ($acc:ident, $v:expr) => {
        $acc = Acc::from_result($v)
    };
}

#[macro_export]
macro_rules! set_float {
    ($f:ident, $v:expr) => {
        $f = FloatReg::new($v)
    };
}

#[macro_export]
macro_rules! dispatch {
    ($p:expr, $a:expr, $r:expr, $x:expr, $t:ident, $k:ident, $f:ident) => {{
        let h = $t.get(unsafe { *$p });
        become h($p, $r, $a, $x, $t, $k, $f)
    }};
}

#[macro_export]
macro_rules! next {
    ($op:ident, $ip:expr, $r:expr, $x:expr, $t:ident, $k:ident, $f:ident, $a:expr) => {{
        let p = $ip.wrapping_add(
            (if STRIDE == 2 { 2 } else { 1 }) + STRIDE * const { Opcode::$op.operands().len() },
        );
        #[cfg(feature = "star_fusion")]
        {
            if star_lookahead(Opcode::$op) && unsafe { *p } == Opcode::Store as u8 {
                let dst = unsafe { *p.add(1) } as i8 as i32;
                $r.set(dst, $a.get($x.heap()));
                dispatch!(unsafe { p.add(2) }, $a, $r, $x, $t, $k, $f)
            } else {
                dispatch!(p, $a, $r, $x, $t, $k, $f)
            }
        }
        #[cfg(not(feature = "star_fusion"))]
        {
            dispatch!(p, $a, $r, $x, $t, $k, $f)
        }
    }};
}

#[macro_export]
macro_rules! reenter {
    ($op:ident, $pc:expr, $regs:expr, $acc:expr, $ctx:expr, $table:expr, $roots:expr, $float:expr) => {{
        let pc = $pc;
        $ctx.reload_code();
        let fault_ip = unsafe { $ctx.code_ptr().add(pc) };
        if $acc.is_exception() {
            become throw_dispatch::<STRIDE>(fault_ip, $regs, $acc, $ctx, $table, $roots, $float)
        }
        let size =
            (if STRIDE == 2 { 2 } else { 1 }) + STRIDE * const { Opcode::$op.operands().len() };
        if $ctx.state().park_requested() {
            $ctx.state()
                .suspend_for_park(pc, pc + size, $acc.get($ctx.heap()));
            return $acc;
        }
        let p = fault_ip.wrapping_add(size);
        let regs = $ctx.regs();
        let h = $table.get(unsafe { *p });
        become h(p, regs, $acc, $ctx, $table, $roots, $float)
    }};
    (result: $op:ident, $pc:expr, $res:expr, $regs:expr, $ctx:expr, $table:expr, $roots:expr, $float:expr) => {{
        let pc = $pc;
        match $res {
            Ok(__v) => {
                let acc = Acc::set(__v);
                $ctx.reload_code();
                let fault_ip = unsafe { $ctx.code_ptr().add(pc) };
                let size = (if STRIDE == 2 { 2 } else { 1 })
                    + STRIDE * const { Opcode::$op.operands().len() };
                if $ctx.state().park_requested() {
                    $ctx.state()
                        .suspend_for_park(pc, pc + size, acc.get($ctx.heap()));
                    return acc;
                }
                let p = fault_ip.wrapping_add(size);
                let regs = $ctx.regs();
                let h = $table.get(unsafe { *p });
                become h(p, regs, acc, $ctx, $table, $roots, $float)
            }
            Err(_) => {
                $ctx.reload_code();
                let fault_ip = unsafe { $ctx.code_ptr().add(pc) };
                become throw_dispatch::<STRIDE>(
                    fault_ip,
                    $regs,
                    Acc::EXCEPTION,
                    $ctx,
                    $table,
                    $roots,
                    $float,
                )
            }
        }
    }};
}

#[macro_export]
macro_rules! tail {
    ($ip:expr, $regs:expr, $acc:expr, $ctx:expr, $table:expr, $roots:expr, $float:expr, $func:path) => {
        become $func($ip, $regs, $acc, $ctx, $table, $roots, $float)
    };
}

#[macro_export]
macro_rules! dispatch_frame {
    ($pc:expr, $a:expr, $x:expr, $t:ident, $k:ident, $f:ident) => {{
        let regs = $x.regs();
        let p = unsafe { $x.code_ptr().add($pc) };
        let h = $t.get(unsafe { *p });
        become h(p, regs, $a, $x, $t, $k, $f)
    }};
}

#[macro_export]
macro_rules! enter_frame {
    ($code_ptr:expr, $regs:expr, $ctx:expr, $table:ident, $roots:ident, $float:ident) => {{
        let code_ptr = $code_ptr;
        let acc = Acc::set($roots.undefined.get_value($ctx.heap()));
        let h = $table.get(unsafe { *code_ptr });
        become h(code_ptr, $regs, acc, $ctx, $table, $roots, $float)
    }};
}

#[macro_export]
macro_rules! throw_at {
    ($pc:expr, $regs:expr, $acc:expr, $ctx:expr, $table:ident, $roots:ident, $float:ident) => {{
        let fault_ip = unsafe { $ctx.code_ptr().add($pc) };
        become throw_dispatch::<STRIDE>(fault_ip, $regs, $acc, $ctx, $table, $roots, $float)
    }};
}

#[macro_export]
macro_rules! call_enter {
    ($op:ident, $result:expr, $pc:expr, $regs:expr, $acc:expr, $ctx:expr, $table:expr, $roots:expr, $float:expr) => {{
        match $result {
            Ok(StagedCall::Frame { code_ptr, regs }) => {
                let acc = Acc::set($roots.undefined.get_value($ctx.heap()));
                let h = $table.get(unsafe { *code_ptr });
                become h(code_ptr, regs, acc, $ctx, $table, $roots, $float)
            }
            other => {
                $ctx.state().set_host_pc($pc);
                match utils::finish_non_frame_call($ctx, other) {
                    utils::NonFrameOutcome::Enter { code_ptr, regs } => {
                        let acc = Acc::set($roots.undefined.get_value($ctx.heap()));
                        let h = $table.get(unsafe { *code_ptr });
                        become h(code_ptr, regs, acc, $ctx, $table, $roots, $float)
                    }
                    utils::NonFrameOutcome::Return(acc) => {
                        $ctx.reload_code();
                        let fault_ip = unsafe { $ctx.code_ptr().add($pc) };
                        if acc.is_exception() {
                            become throw_dispatch::<STRIDE>(
                                fault_ip, $regs, acc, $ctx, $table, $roots, $float,
                            )
                        }
                        let size = (if STRIDE == 2 { 2 } else { 1 })
                            + STRIDE * const { Opcode::$op.operands().len() };
                        if $ctx.state().park_requested() {
                            $ctx.state()
                                .suspend_for_park($pc, $pc + size, acc.get($ctx.heap()));
                            return acc;
                        }
                        let p = unsafe { fault_ip.add(size) };
                        let regs = $ctx.regs();
                        let h = $table.get(unsafe { *p });
                        become h(p, regs, acc, $ctx, $table, $roots, $float)
                    }
                }
            }
        }
    }};
}

#[repr(C)]
pub struct DispatchTable {
    pub narrow: [Handler; 256],
    pub wide: [Handler; 256],
}

pub struct TableArg<'h>(
    pub &'static DispatchTable,
    core::marker::PhantomData<&'h ()>,
);

impl<'h> TableArg<'h> {
    #[inline(always)]
    pub fn new(table: &'static DispatchTable) -> TableArg<'h> {
        TableArg(table, core::marker::PhantomData)
    }

    #[inline(always)]
    pub fn get(&self, op: u8) -> Handler {
        self.0.narrow[op as usize]
    }

    #[inline(always)]
    pub fn wide(&self, op: u8) -> Handler {
        self.0.wide[op as usize]
    }
}

pub type Handler = for<'h> extern "rust-preserve-none" fn(
    *const u8,
    Regs,
    Acc,
    &mut Ctx<'_>,
    TableArg<'h>,
    RootsArg<'h>,
    FloatReg,
) -> Acc;

opcode_table!(tail_call_table, wide => op_wide, ret => op_return);

pub static TABLE: DispatchTable = DispatchTable {
    narrow: __tail_call_narrow(),
    wide: __tail_call_wide(),
};

#[inline(always)]
fn run_at(ctx: &mut Ctx<'_>, ip: *const u8, acc: Acc) -> Result<Acc> {
    let regs = ctx.regs();
    let table = TableArg::new(&TABLE);
    let roots = RootsArg::new(ctx.vm().known());
    Ok(table.get(unsafe { *ip })(
        ip,
        regs,
        acc,
        ctx,
        table,
        roots,
        FloatReg::new(f64::NAN),
    ))
}

pub fn execute<'h, 't>(
    vm: &VM,
    runtime: &'t dyn ErasedRuntimeState,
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
            run_at(ctx, ctx.code_ptr(), acc)
        },
    )
}

pub fn resume<'h>(vm: &'h VM, heap: &'h mut Heap, state: &'h ThreadState) -> Result<Value<'h>> {
    resume_with(vm, heap, state, run_at)
}

pub struct TailCallInterpreter;

impl Interpreter for TailCallInterpreter {
    const EXECUTE: EntryFn = execute;
    const RESUME: vm_core::ResumeFn = resume;
}

#[handler]
fn op_wide(frame: Frame) {
    let h = table.wide(unsafe { *ip.add(1) });
    become h(ip, regs, acc, ctx, table, roots, float)
}

#[handler]
fn op_trap(frame: Frame) {
    let byte = unsafe { *frame.ip() };
    unreachable!("unimplemented opcode {:?}", Opcode::from_byte(byte))
}

#[rustc_align(32)]
pub extern "rust-preserve-none" fn throw_dispatch<'h, const STRIDE: usize>(
    ip: *const u8,
    _regs: Regs,
    _acc: Acc,
    ctx: &mut Ctx<'_>,
    table: TableArg<'h>,
    roots: RootsArg<'h>,
    float: FloatReg,
) -> Acc {
    // The throw may have collected and moved the code object; derive the
    // offset from the code pointer the faulting ip came from first.
    let pc = ip as usize - ctx.code_ptr() as usize;
    ctx.reload_code();
    match Unwind::from_fault(ctx, pc) {
        Unwind::Caught { pc: handler_pc, ex } => {
            let acc = Acc::set(ex);
            dispatch_frame!(handler_pc, acc, ctx, table, roots, float)
        }
        Unwind::Escaped => Acc::EXCEPTION,
    }
}

#[handler_tail_call(Return)]
#[cold]
fn op_return_construct(frame: Frame) {
    let val = frame.acc();
    let heap = frame.ctx().heap();
    let mut uninit = false;
    if val.is_primitive(heap) {
        let this_val = frame.regs().get(0, heap);
        if this_val == roots.the_hole.get_value(heap) {
            uninit = true;
        } else {
            frame.set_acc(this_val);
        }
    }
    let (caller, crossed) = frame.ctx().stack().pop_frame(frame.ctx().frame_base());
    let (code_ptr, regs) = frame.ctx().switch_frame_return(caller.base, crossed);
    let p = unsafe { code_ptr.add(caller.pc) };
    if uninit {
        let _ = frame.ctx().throw(VmError::UninitializedVariable);
        become throw_dispatch::<STRIDE>(p, regs, acc, frame.ctx(), table, roots, float)
    }
    let h = table.get(unsafe { *p });
    become h(p, regs, acc, frame.ctx(), table, roots, float)
}

#[handler_tail_call(Return)]
#[cold]
fn op_return_cross_runtime(frame: Frame) {
    let runtime = frame
        .regs()
        .frame_header()
        .code(frame.ctx().heap())
        .as_ref()
        .runtime();
    frame.ctx().swap_runtime(runtime);
    let h = table.get(unsafe { *ip });
    become h(ip, regs, acc, frame.ctx(), table, roots, float)
}

#[handler_tail_call(Return)]
#[cold]
fn op_return_signal(frame: Frame) {
    let heap = frame.ctx().heap();
    if acc.get(heap) != roots.the_hole.get_value(heap) {
        let (caller, code_ptr, regs) = Conditions::finish_signal_resume(frame.ctx());
        let p = unsafe { code_ptr.add(caller.pc) };
        let h = table.get(unsafe { *p });
        become h(p, regs, acc, frame.ctx(), table, roots, float)
    }
    let (caller, action) = Conditions::decline_signal(frame.ctx());
    match action {
        SignalAction::EnterFrame { code_ptr, regs } => {
            enter_frame!(code_ptr, regs)
        }
        SignalAction::Resumed(res) => {
            if frame.ctx().state().park_requested() {
                frame.ctx().state().suspend_for_park(
                    caller.handler_pc(),
                    caller.pc,
                    res.get(frame.ctx().heap()),
                );
                return res;
            }
            let p = unsafe { frame.ctx().code_ptr().add(caller.pc) };
            let regs = frame.ctx().regs();
            let h = table.get(unsafe { *p });
            become h(p, regs, res, frame.ctx(), table, roots, float)
        }
        SignalAction::Throw => {
            let p = unsafe { frame.ctx().code_ptr().add(caller.handler_pc()) };
            let regs = frame.ctx().regs();
            become throw_dispatch::<STRIDE>(p, regs, acc, frame.ctx(), table, roots, float)
        }
    }
}

#[handler_tail_call(Return)]
fn op_return(frame: Frame) {
    frame.opcode_check();
    let base = frame.ctx().frame_base();
    if base == frame.ctx().base_anchor() {
        return acc;
    }
    let (regcount, caller_base, raw_pc, is_special) = frame.regs().frame_header().return_info();
    if is_special {
        if frame.regs().frame_header().is_signal() {
            become op_return_signal::<STRIDE>(ip, regs, acc, frame.ctx(), table, roots, float)
        }
        become op_return_construct::<STRIDE>(ip, regs, acc, frame.ctx(), table, roots, float)
    }
    frame.ctx().stack().pop_top(base, regcount);
    let (code_ptr, regs, code) = frame.ctx().switch_frame_return_raw(caller_base);
    if raw_pc < 0 {
        let p = unsafe { code_ptr.add((!raw_pc) as usize) };
        become op_return_cross_runtime::<STRIDE>(p, regs, acc, frame.ctx(), table, roots, float)
    }
    debug_assert_eq!(code.as_ref().runtime(), frame.ctx().runtime_id());
    let p = unsafe { code_ptr.add(raw_pc as usize) };
    let h = table.get(unsafe { *p });
    become h(p, regs, acc, frame.ctx(), table, roots, float)
}
