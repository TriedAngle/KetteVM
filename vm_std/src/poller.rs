use std::io;
pub use syscalls::poller::{PollEvents, PollOp};
use syscalls::poller;
use vm_core::{
    Args, Array, CallInfo, Errors, Heap, HostCtx, KetteTools, MapInit, MapKind, Object, ObjectInit,
    Result as VmResult, SetupError, SlotFlags, Smi, VM, Value, VmError, bail,
};

pub fn install(vm: &mut VM) -> Result<(), SetupError> {
    let methods = vm.register_methods([
        ("create", poller_create, 0),
        ("ctl", poller_ctl, 5),
        ("wait", poller_wait, 3),
        ("wake", poller_wake, 2),
        ("close", poller_close, 2),
        ("setNonBlocking", poller_set_nonblocking, 1),
    ]);

    let mut thread = vm.attach();
    thread.handle_scope(|vm, heap, _, scope| {
        let primitives = KetteTools::primitives(heap, vm.interner(), &scope)
            .expect("KetteTools primitives are installed before the poller");
        let prototype = heap
            .known()
            .object_prototype
            .get_handle(heap, &scope)
            .erase();
        let map = heap.alloc_handle(
            &scope,
            MapInit::object(MapKind::OBJECT.union(MapKind::EXTENDABLE), &[], prototype),
        );
        let namespace = heap.alloc_handle(&scope, ObjectInit::new(map));
        Object::install_methods(vm, heap, &scope, namespace, &methods);

        let constants = [
            ("add", PollOp::Add as i64),
            ("del", PollOp::Del as i64),
            ("mod", PollOp::Mod as i64),
            ("readable", PollEvents::READABLE.bits()),
            ("writable", PollEvents::WRITABLE.bits()),
            ("error", PollEvents::ERROR.bits()),
            ("hup", PollEvents::HUP.bits()),
        ];
        for (name, value) in constants {
            let value = scope.handle(Smi::new(value).into_value());
            Object::install_data(vm, heap, &scope, namespace, name, value, SlotFlags::DATA);
        }

        Object::install_data(
            vm,
            heap,
            &scope,
            primitives,
            "poller",
            namespace.erase(),
            SlotFlags::DATA,
        );
    });
    Ok(())
}

fn os_error<'h>(ctx: HostCtx<'h>, error: io::Error) -> VmResult<Value<'h>> {
    let HostCtx { heap, state, .. } = ctx;
    Err(Errors::throw_with(
        heap,
        state,
        VmError::OsError,
        &error.to_string(),
    ))
}

fn number(heap: &Heap, args: Args, index: usize) -> Option<i64> {
    args.get(heap, index).to_i64()
}

/// `poller.create()` -> `[fd, wake]`
fn poller_create<'h>(ctx: HostCtx<'h>, _call: CallInfo<'_>, _args: Args) -> VmResult<Value<'h>> {
    match poller::create() {
        Ok((fd, wake)) => {
            let HostCtx { heap, state, .. } = ctx;
            Ok(state.handle_scope(|scope| {
                let values = scope.stage(&[
                    Smi::new(fd as i64).into_value(),
                    Smi::new(wake as i64).into_value(),
                ]);
                Array::from_values(heap, &scope, values).erase()
            }))
        }
        Err(error) => os_error(ctx, error),
    }
}

/// `poller.ctl(fd, op, target, events, id)` -> status
fn poller_ctl<'h>(ctx: HostCtx<'h>, _call: CallInfo<'_>, args: Args) -> VmResult<Value<'h>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(fd) = number(heap, args, 0) else {
        bail!(
            heap,
            state,
            VmError::InvalidOperandType,
            "poller.ctl expects an fd"
        );
    };
    let Some(op) = number(heap, args, 1) else {
        bail!(
            heap,
            state,
            VmError::InvalidOperandType,
            "poller.ctl expects an op"
        );
    };
    let Some(target) = number(heap, args, 2) else {
        bail!(
            heap,
            state,
            VmError::InvalidOperandType,
            "poller.ctl expects a target fd"
        );
    };
    let events = PollEvents::from_bits_truncate(number(heap, args, 3).unwrap_or(0));
    let id = number(heap, args, 4).unwrap_or(0);
    let status = match PollOp::from_i64(op) {
        Some(op) => poller::ctl(fd as i32, op, target as i32, events, id as u64)
            .unwrap_or_else(|error| error.raw_os_error().unwrap_or(-1)),
        None => 0,
    };
    Ok(Smi::new(status as i64).into_value())
}

/// `poller.wait(fd, wake, timeoutMs)` -> `[id, mask, ...]`
fn poller_wait<'h>(ctx: HostCtx<'h>, _call: CallInfo<'_>, args: Args) -> VmResult<Value<'h>> {
    let fd = number(ctx.heap, args, 0);
    let wake = number(ctx.heap, args, 1).unwrap_or(-1);
    let timeout = number(ctx.heap, args, 2).unwrap_or(-1);
    let Some(fd) = fd else {
        bail!(
            ctx.heap,
            ctx.state,
            VmError::InvalidOperandType,
            "poller.wait expects an fd"
        );
    };
    let events = ctx
        .heap
        .enter_syscall(|| poller::wait(fd as i32, wake as i32, timeout));
    match events {
        Ok(events) => {
            let HostCtx { heap, state, .. } = ctx;
            Ok(state.handle_scope(|scope| {
                let mut values = Vec::with_capacity(events.len() * 2);
                for (id, mask) in events {
                    values.push(Smi::new(id as i64).into_value());
                    values.push(Smi::new(mask.bits()).into_value());
                }
                let values = scope.stage(&values);
                Array::from_values(heap, &scope, values).erase()
            }))
        }
        Err(error) => os_error(ctx, error),
    }
}

/// `poller.wake(fd, wake)` -> nil
fn poller_wake<'h>(ctx: HostCtx<'h>, _call: CallInfo<'_>, args: Args) -> VmResult<Value<'h>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(fd) = number(heap, args, 0) else {
        bail!(
            heap,
            state,
            VmError::InvalidOperandType,
            "poller.wake expects an fd"
        );
    };
    let wake = number(heap, args, 1).unwrap_or(-1);
    let _ = poller::wake(fd as i32, wake as i32);
    Ok(heap.known().undefined.get(heap).erase())
}

/// `poller.close(fd, wake)` -> nil
fn poller_close<'h>(ctx: HostCtx<'h>, _call: CallInfo<'_>, args: Args) -> VmResult<Value<'h>> {
    let HostCtx { heap, .. } = ctx;
    let fd = number(heap, args, 0).unwrap_or(-1) as i32;
    let wake = number(heap, args, 1).unwrap_or(-1) as i32;
    poller::close(fd, wake);
    Ok(heap.known().undefined.get(heap).erase())
}

/// `poller.setNonBlocking(fd)` -> nil
fn poller_set_nonblocking<'h>(
    ctx: HostCtx<'h>,
    _call: CallInfo<'_>,
    args: Args,
) -> VmResult<Value<'h>> {
    let Some(fd) = number(ctx.heap, args, 0) else {
        bail!(
            ctx.heap,
            ctx.state,
            VmError::InvalidOperandType,
            "setNonBlocking expects an fd"
        );
    };
    match poller::set_nonblocking(fd as i32) {
        Ok(()) => Ok(ctx.heap.known().undefined.get(ctx.heap).erase()),
        Err(error) => os_error(ctx, error),
    }
}
