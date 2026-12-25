use crate::{
    Acc, CallableInfoObject, Callee, Ctx, Dynamic, Errors, FrameMeta, GetRequest, Handle,
    HandleScope, Heap, HostCtx, Object, Regs, Result, ThreadState, Thrown, VM, VmError,
};
use bytecode::HandlerKind;

enum NextHandler {
    Catch,
    Signal(ActiveHandler, usize),
}

pub enum SignalAction {
    EnterFrame { code_ptr: *const u8, regs: Regs },
    Resumed(Acc),
    Throw,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnwindMode {
    Exception,
    Resume {
        depth: u64,
    },
    Targeted {
        target_base: usize,
        target_pc: usize,
        tag_reg: Option<i32>,
        tag: i32,
    },
}

#[derive(Clone, Copy, Debug)]
pub struct ActiveRestart {
    pub frame_base: usize,
    pub entry_idx: usize,
    pub target_pc: usize,
    pub meta_const: usize,
    pub cond_reg: Option<i32>,
}

impl ActiveRestart {
    /// Stack identity token for dynamic-extent `RestartObject` lookup.
    /// Escaping a restart past its `try ... restart` is UB; same-loop reuse at the same
    /// `frame_base` can ABA-collide on such misused objects.
    pub const fn token(self) -> u64 {
        ((self.target_pc as u64 & 0xFF_FFFF) << 32)
            | ((self.frame_base as u64 & 0xFFFF) << 16)
            | (self.entry_idx as u64 & 0xFFFF)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ActiveHandler {
    pub signal_base: usize,
    pub signal_pc: usize,
    pub frame_base: usize,
    pub frame_pc: usize,
    pub entry_idx: usize,
    pub handler_pc: usize,
    pub tag_reg: Option<i32>,
}

#[derive(Clone, Copy, Debug)]
pub struct ActiveSignal {
    pub depth: u64,
    pub resumable: bool,
    pub handler: Option<ActiveHandler>,
}

#[derive(Clone, Copy, Debug)]
pub struct SavedUnwind {
    pub frame_base: usize,
    pub handler_pc: usize,
    pub mode: UnwindMode,
    pub signaled: bool,
}

pub struct ConditionState {
    pub active_signals: Vec<ActiveSignal>,
    pub saved_unwinds: Vec<SavedUnwind>,
    pub unwind_mode: UnwindMode,
    pub exception_signaled: bool,
    next_signal_depth: u64,
}

impl Default for ConditionState {
    fn default() -> Self {
        Self::new()
    }
}

impl ConditionState {
    pub fn new() -> Self {
        Self {
            active_signals: Vec::new(),
            saved_unwinds: Vec::new(),
            unwind_mode: UnwindMode::Exception,
            exception_signaled: false,
            next_signal_depth: 1,
        }
    }

    pub fn push_signal(&mut self, resumable: bool) {
        let depth = self.next_signal_depth;
        self.next_signal_depth += 1;
        self.active_signals.push(ActiveSignal {
            depth,
            resumable,
            handler: None,
        });
    }

    pub fn clear_unwind_mode(&mut self) {
        self.unwind_mode = UnwindMode::Exception;
        self.exception_signaled = false;
    }

    pub fn push_saved_unwind(&mut self, saved: SavedUnwind) {
        while self.saved_unwinds.last().is_some_and(|top| {
            top.frame_base > saved.frame_base
                || (top.frame_base == saved.frame_base && top.handler_pc == saved.handler_pc)
        }) {
            self.saved_unwinds.pop();
        }
        self.saved_unwinds.push(saved);
    }

    pub fn pop_saved_unwind(&mut self, frame_base: usize) -> Option<SavedUnwind> {
        while let Some(top) = self.saved_unwinds.pop() {
            if top.frame_base == frame_base {
                return Some(top);
            }
            if top.frame_base < frame_base {
                self.saved_unwinds.push(top);
                return None;
            }
        }
        None
    }

    pub fn truncate_saved_unwinds(&mut self, base: usize, inclusive: bool) {
        let drop = |fb: usize| if inclusive { fb >= base } else { fb > base };
        while self
            .saved_unwinds
            .last()
            .is_some_and(|u| drop(u.frame_base))
        {
            self.saved_unwinds.pop();
        }
    }
}

pub struct Conditions;

impl Conditions {
    fn caller_frame(state: &ThreadState, base: usize) -> Option<(usize, usize)> {
        let (saved_base, raw_pc, instr_size) = state.stack().frame_header(base).saved();
        if saved_base == 0 {
            return None;
        }
        let caller = FrameMeta {
            base: saved_base,
            pc: if raw_pc < 0 {
                (!raw_pc) as usize
            } else {
                raw_pc as usize
            },
            instr_size,
        };
        Some((caller.base, caller.handler_pc()))
    }

    #[allow(clippy::too_many_arguments)]
    fn find_next_handler(
        heap: &Heap,
        state: &ThreadState,
        signal_base: usize,
        signal_pc: usize,
        mut base: usize,
        mut pc: usize,
        mut start_idx: usize,
    ) -> Option<NextHandler> {
        loop {
            if let Some(table) = state
                .stack()
                .frame_header(base)
                .info(heap)
                .handlers
                .get(heap)
            {
                for idx in start_idx..table.len() {
                    let entry = table.entry(idx);
                    if !(entry.try_start <= pc && pc < entry.try_end) {
                        continue;
                    }
                    match entry.kind {
                        HandlerKind::Catch => return Some(NextHandler::Catch),
                        HandlerKind::Signal => {
                            return Some(NextHandler::Signal(
                                ActiveHandler {
                                    signal_base,
                                    signal_pc,
                                    frame_base: base,
                                    frame_pc: pc,
                                    entry_idx: idx,
                                    handler_pc: entry.handler_pc,
                                    tag_reg: entry.reg,
                                },
                                entry.const_idx as usize,
                            ));
                        }
                        HandlerKind::Finally | HandlerKind::Restart => {}
                    }
                }
            }
            let (next_base, next_pc) = Self::caller_frame(state, base)?;
            let (tb, tp, ti) = Self::apply_active_skip(state, next_base, next_pc);
            base = tb;
            pc = tp;
            start_idx = ti;
        }
    }

    pub fn has_signal_handler(
        heap: &Heap,
        state: &ThreadState,
        start_base: usize,
        start_pc: usize,
    ) -> bool {
        matches!(
            Self::find_next_handler(heap, state, start_base, start_pc, start_base, start_pc, 0),
            Some(NextHandler::Signal(..))
        )
    }

    pub fn create_frame_closure<'s>(
        heap: &mut Heap,
        state: &ThreadState,
        scope: &'s HandleScope<'_>,
        base: usize,
        info: Handle<'_, CallableInfoObject>,
    ) -> Handle<'s, Dynamic> {
        let context = scope.handle(state.stack().frame_header(base).context(heap));
        let map = heap
            .known()
            .non_constructor_function_map
            .get_handle(heap, scope);
        scope.handle(Object::create_closure_with_map(heap, scope, info, context, map).erase())
    }

    pub fn collect_restarts(heap: &Heap, state: &ThreadState) -> Vec<ActiveRestart> {
        let mut out = Vec::new();
        if !state.is_frame_active() {
            return out;
        }
        let mut base = state.frame_base();
        let mut pc = state.host_pc();
        loop {
            if let Some(table) = state
                .stack()
                .frame_header(base)
                .info(heap)
                .handlers
                .get(heap)
            {
                for i in 0..table.len() {
                    let e = table.entry(i);
                    if e.kind == HandlerKind::Restart && e.try_start <= pc && pc < e.try_end {
                        out.push(ActiveRestart {
                            frame_base: base,
                            entry_idx: i,
                            target_pc: e.handler_pc,
                            meta_const: e.const_idx as usize,
                            cond_reg: e.reg,
                        });
                    }
                }
            }
            let Some((next_base, next_pc)) = Self::caller_frame(state, base) else {
                break;
            };
            base = next_base;
            pc = next_pc;
        }
        out
    }

    /// Skip active `Signal` handlers on `signal_base` to prevent re-signaling loops.
    fn apply_active_skip(
        state: &ThreadState,
        mut base: usize,
        mut pc: usize,
    ) -> (usize, usize, usize) {
        let cond = state.conditions();
        let mut start_idx = 0usize;
        for sig in cond.active_signals.iter().rev() {
            if let Some(h) = sig.handler
                && h.signal_base == base
                && h.signal_pc == pc
            {
                if h.frame_base == base && h.frame_pc == pc {
                    start_idx = start_idx.max(h.entry_idx + 1);
                } else {
                    base = h.frame_base;
                    pc = h.frame_pc;
                    start_idx = h.entry_idx + 1;
                }
            }
        }
        (base, pc, start_idx)
    }

    pub fn start_signal(ctx: &mut Ctx<'_>, signal_pc: usize, cond_acc: Acc) -> SignalAction {
        let signal_base = ctx.frame_base();
        ctx.state().with_conditions(|c| c.push_signal(true));
        Self::advance_signal(
            ctx,
            signal_base,
            signal_pc,
            signal_base,
            signal_pc,
            0,
            cond_acc,
        )
    }

    pub fn finish_signal_resume(ctx: &mut Ctx<'_>) -> (FrameMeta, *const u8, Regs) {
        let sig = ctx.state().with_conditions(|c| c.active_signals.pop());
        debug_assert!(sig.is_some_and(|s| s.resumable));
        let (caller, crossed) = ctx.stack().pop_frame(ctx.frame_base());
        let (code_ptr, regs) = ctx.switch_frame_return(caller.base, crossed);
        (caller, code_ptr, regs)
    }

    pub fn decline_signal(ctx: &mut Ctx<'_>) -> (FrameMeta, SignalAction) {
        let state = ctx.state();
        let h_base = ctx.frame_base();
        let cond_acc = Acc::set(state.stack().reg(ctx.heap(), h_base, 1));
        let (caller, crossed) = state.stack().pop_frame(h_base);
        ctx.switch_frame_return(caller.base, crossed);
        let prev = state
            .conditions()
            .active_signals
            .last()
            .and_then(|s| s.handler)
            .expect("declining signal frame must have an active handler");
        let action = Self::advance_signal(
            ctx,
            prev.signal_base,
            prev.signal_pc,
            prev.frame_base,
            prev.frame_pc,
            prev.entry_idx + 1,
            cond_acc,
        );
        (caller, action)
    }

    #[allow(clippy::too_many_arguments)]
    fn advance_signal(
        ctx: &mut Ctx<'_>,
        signal_base: usize,
        signal_pc: usize,
        base: usize,
        pc: usize,
        start_idx: usize,
        cond_acc: Acc,
    ) -> SignalAction {
        let vm = ctx.vm();
        let state = ctx.state();

        {
            let heap = ctx.heap();
            let cond = cond_acc.get(heap);
            match Self::find_next_handler(heap, state, signal_base, signal_pc, base, pc, start_idx)
            {
                Some(NextHandler::Catch) => {
                    state.with_conditions(|c| c.active_signals.pop());
                    state.set_unwind_target(UnwindMode::Exception, cond);
                    return SignalAction::Throw;
                }
                Some(NextHandler::Signal(active, const_idx)) => {
                    state.with_conditions(|c| {
                        if let Some(sig) = c.active_signals.last_mut() {
                            sig.handler = Some(active);
                        }
                    });
                    let header = state.stack().frame_header(active.frame_base);
                    let h_info = header
                        .constants(heap)
                        .at(heap, const_idx)
                        .cast::<CallableInfoObject>(heap)
                        .expect("signal handler must be a CallableInfo");
                    let h_ctx = header.context(heap);
                    let h_code = h_info.code(heap).expect("signal handler code");
                    let cross_runtime = h_code.as_ref().runtime() != ctx.runtime_id();
                    let undefined = heap.known().undefined.get(heap).erase();
                    let caller = FrameMeta {
                        base: signal_base,
                        pc: signal_pc + 1,
                        instr_size: 1,
                    };
                    let pushed = state.stack().push_frame_values(
                        heap,
                        caller,
                        Callee {
                            callable: undefined,
                            info: h_info,
                            context: h_ctx,
                            code: h_code,
                        },
                        undefined,
                        &[undefined, cond],
                        cross_runtime,
                    );
                    let Some(frame) = pushed else {
                        state.with_conditions(|c| c.active_signals.pop());
                        let _ = ctx.throw(VmError::StackOverflow);
                        return SignalAction::Throw;
                    };
                    state.stack().frame_header(frame.base).mark_signal_frame();
                    ctx.switch_frame(frame.base);
                    return SignalAction::EnterFrame {
                        code_ptr: ctx.code_ptr(),
                        regs: ctx.regs(),
                    };
                }
                None => {}
            }
        }

        // Unhandled: pop active signal and consult `defaultAction`, else unwind as fatal error.
        state.with_conditions(|c| c.active_signals.pop());
        if !cond_acc.get(ctx.heap()).is_primitive(ctx.heap()) {
            state.set_host_pc(signal_pc);
            return state.handle_scope(|scope| {
                let heap = ctx.heap_mut();
                let cond = scope.handle(cond_acc.get(heap));
                let key = vm
                    .interner()
                    .intern_str(heap, scope, "defaultAction")
                    .erase();
                let method = match Object::get_property(vm, heap, state, GetRequest::new(cond, key))
                {
                    Ok(v) => scope.handle(v),
                    Err(Thrown) => {
                        ctx.reload_code();
                        return SignalAction::Throw;
                    }
                };
                if method.get(heap).is_callable(heap) {
                    let args = scope.stage(&[cond.get(heap)]);
                    let res = HostCtx::enter(
                        vm,
                        state.runtime(vm, heap),
                        heap,
                        state,
                        method,
                        args,
                        None,
                    )
                    .map(Acc::set);
                    ctx.reload_code();
                    return match res {
                        Ok(acc) => SignalAction::Resumed(acc),
                        Err(Thrown) => SignalAction::Throw,
                    };
                }
                state.set_unwind_target(UnwindMode::Exception, cond.get(heap));
                ctx.reload_code();
                SignalAction::Throw
            });
        }
        state.set_unwind_target(UnwindMode::Exception, cond_acc.get(ctx.heap()));
        SignalAction::Throw
    }

    pub fn dispatch_handlers(
        vm: &VM,
        heap: &mut Heap,
        state: &ThreadState,
        condition: Handle<'_, Dynamic>,
        start_base: usize,
        start_pc: usize,
    ) -> Result<()> {
        state.with_conditions(|c| c.push_signal(false));

        let (mut base, mut pc, mut start_idx) = (start_base, start_pc, 0usize);
        while let Some(NextHandler::Signal(active, const_idx)) =
            Self::find_next_handler(heap, state, start_base, start_pc, base, pc, start_idx)
        {
            state.with_conditions(|c| {
                if let Some(sig) = c.active_signals.last_mut() {
                    sig.handler = Some(active);
                }
            });

            let resumed = state.handle_scope(|inner| {
                let info = inner.handle(
                    state
                        .stack()
                        .frame_header(active.frame_base)
                        .constants(heap)
                        .at(heap, const_idx)
                        .cast::<CallableInfoObject>(heap)
                        .expect("signal handler must be a CallableInfo"),
                );
                let handler =
                    Self::create_frame_closure(heap, state, inner, active.frame_base, info);
                let undefined = heap.known().undefined.get(heap).erase();
                let args = inner.stage(&[undefined, condition.get(heap)]);
                let res = inner.handle(HostCtx::enter(
                    vm,
                    state.runtime(vm, heap),
                    heap,
                    state,
                    handler,
                    args,
                    None,
                )?);
                Ok(res.get(heap) != heap.known().the_hole.get_value(heap))
            });

            match resumed {
                Ok(true) => {
                    state.with_conditions(|c| c.active_signals.pop());
                    return Err(Errors::throw(heap, state, VmError::CannotResume));
                }
                Ok(false) => {
                    base = active.frame_base;
                    pc = active.frame_pc;
                    start_idx = active.entry_idx + 1;
                }
                Err(Thrown) => {
                    state.with_conditions(|c| c.active_signals.pop());
                    return Err(Thrown);
                }
            }
        }

        state.with_conditions(|c| c.active_signals.pop());
        Ok(())
    }

    pub fn resume(heap: &mut Heap, state: &ThreadState, value: Handle<'_, Dynamic>) -> Thrown {
        let Some(sig) = state.conditions().active_signals.last().copied() else {
            return Errors::throw(heap, state, VmError::CannotResume);
        };
        if !sig.resumable {
            return Errors::throw(heap, state, VmError::CannotResume);
        }
        state.set_unwind_target(UnwindMode::Resume { depth: sig.depth }, value.get(heap));
        Thrown
    }

    /// Unwind to the active `Signal` handler's landing pad (`tag`: `-2` return, `-1` abort, `>= 0` catch).
    pub fn unwind_handler(
        heap: &mut Heap,
        state: &ThreadState,
        tag: i32,
        value: Handle<'_, Dynamic>,
    ) -> Thrown {
        let active = state
            .conditions()
            .active_signals
            .last()
            .and_then(|s| s.handler);
        let Some(h) = active else {
            return Errors::throw(heap, state, VmError::CannotAbort);
        };
        state.set_unwind_target(
            UnwindMode::Targeted {
                target_base: h.frame_base,
                target_pc: h.handler_pc,
                tag_reg: h.tag_reg,
                tag,
            },
            value.get(heap),
        );
        Thrown
    }

    pub fn unwind_to_restart(
        heap: &Heap,
        state: &ThreadState,
        restart: ActiveRestart,
        args: Handle<'_, Dynamic>,
    ) -> Thrown {
        state.set_unwind_target(
            UnwindMode::Targeted {
                target_base: restart.frame_base,
                target_pc: restart.target_pc,
                tag_reg: None,
                tag: 0,
            },
            args.get(heap),
        );
        Thrown
    }
}
