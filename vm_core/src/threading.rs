use crate::{
    Args, AtomicI64Object, AtomicI64ObjectInit, AtomicRefObject, AtomicRefObjectInit, CallInfo,
    CloneError, Cloner, Convert, Edit, Errors, ExecState, FloatInit, Handle, HandleScope,
    HandleSlice, Heap, HostCtx, KetteTools, Mailbox, Map, MapInit, MapKind, MonitorEntry,
    MountOutcome, Name, NativeIndex, Object, ObjectInit, ParkRequest, PropertyDescriptor, Ref,
    RefInit, RegisterOutcome, Result as VmResult, RuntimeId, SetupError, SlotFlags, Smi, StringRef,
    SyncState, Termination, Thread, ThreadKind, ThreadLifecycle, ThreadObject, ThreadObjectInit,
    ThreadState, Thrown, Transition, VM, Value, VmError, WaitKind, WaitResult, WaitSource,
    WakePortObject, WakePortObjectInit, WakePortState, bail, extend_lifetime, sync,
};
use std::{
    sync::{Arc, OnceLock, atomic::Ordering},
    time::{Duration, Instant},
};

static NANO_TIME_ORIGIN: OnceLock<Instant> = OnceLock::new();
const MAX_DURATION: Duration = Duration::from_secs(100 * 365 * 86_400);

impl ThreadObject {
    /// Install the `thread`, `wakePort`, and `atomic` primitives.
    pub fn install(vm: &mut VM) -> Result<(), SetupError> {
        let new_platform = vm.register_leaf_native(thread_new::<false>);
        let thread_methods = vm.register_methods([
            ("mount", thread_mount, 0),
            ("join", thread_join, 0),
            ("monitor", thread_monitor::<false>, 0),
            ("monitorAlias", thread_monitor::<true>, 0),
            ("sleep", thread_sleep, 1),
            ("wait", thread_wait, 3),
        ]);
        let thread_leaf_methods = vm.register_leaf_methods([
            ("start", thread_start, 0),
            ("newVirtual", thread_new::<true>, 3),
            ("setWakePort", thread_set_wake_port, 1),
            ("demonitor", thread_demonitor, 1),
            ("exitReason", thread_exit_reason, 0),
            ("result", thread_result, 0),
            ("isAlive", thread_is_alive, 0),
            ("isReady", thread_is_ready, 0),
            ("name", thread_name, 0),
            ("threadId", thread_id, 0),
            ("current", thread_current, 0),
            ("nanoTime", thread_nano_time, 0),
            ("cancel", thread_cancel, 0),
            ("isCancelled", thread_is_cancelled, 0),
            ("yield", thread_yield, 0),
            ("availableProcessors", thread_available_processors, 0),
            ("wakeOne", thread_wake::<1>, 1),
            ("wakeAll", thread_wake::<{ usize::MAX }>, 1),
            ("send", thread_send::<false>, 1),
            ("sendAlias", thread_send::<true>, 2),
            ("mailboxLen", thread_mailbox_len, 0),
            ("makeRef", thread_make_ref, 0),
        ]);

        let wake_port_new_index = vm.register_leaf_native(wake_port_new);
        let wake_port_methods =
            vm.register_methods([("take", wake_port_take, 1), ("close", wake_port_close, 0)]);
        let wake_port_leaf_methods = vm.register_leaf_methods([
            ("push", wake_port_push, 1),
            ("tryTake", wake_port_try_take, 0),
            ("isClosed", wake_port_is_closed, 0),
        ]);

        let atomic_i64_new_index = vm.register_leaf_native(atomic_i64_new);
        let atomic_i64_methods = vm.register_leaf_methods([
            ("load", atomic_i64_load, 0),
            ("store", atomic_i64_store, 1),
            ("swap", atomic_i64_swap, 1),
            ("compareExchange", atomic_i64_compare_exchange, 2),
            ("add", atomic_i64_add, 1),
        ]);
        let atomic_ref_new_index = vm.register_leaf_native(atomic_ref_new);
        let atomic_ref_methods = vm.register_leaf_methods([
            ("load", atomic_ref_load, 0),
            ("store", atomic_ref_store, 1),
            ("swap", atomic_ref_swap, 1),
            ("compareExchange", atomic_ref_compare_exchange, 2),
        ]);

        let mut thread = vm.attach();
        thread.handle_scope(|thread_vm, heap, state, scope| {
            let object_prototype = heap
                .known()
                .object_prototype
                .get_handle(heap, &scope)
                .erase();
            let make_prototype = |heap: &mut Heap| {
                let map = heap.alloc_handle(
                    &scope,
                    MapInit::object(
                        MapKind::OBJECT.union(MapKind::EXTENDABLE),
                        &[],
                        object_prototype,
                    ),
                );
                heap.alloc_handle(&scope, ObjectInit::new(map))
            };
            let bind_proto =
                |heap: &mut Heap, map: Handle<'_, Map>, methods: &[&[(&str, NativeIndex, u32)]]| {
                    let proto = make_prototype(heap);
                    for group in methods {
                        Object::install_methods(thread_vm, heap, &scope, proto, group);
                    }
                    let m = map.get(heap);
                    m.set_prototype(heap, proto.get(heap).erase());
                    proto
                };
            let make_ctor = |heap: &mut Heap,
                             proto: Handle<'_, Object>,
                             new_index: NativeIndex,
                             arity: u32,
                             name: &str| {
                let fn_map = heap.known().function_map.get_handle(heap, &scope);
                let ctor = Object::native_function(
                    thread_vm,
                    heap,
                    &scope,
                    new_index,
                    arity,
                    Some(name),
                    fn_map,
                );
                Object::install_method(thread_vm, heap, &scope, ctor, "new", new_index, arity);
                Object::install_data(
                    thread_vm,
                    heap,
                    &scope,
                    ctor,
                    "parent",
                    proto.erase(),
                    SlotFlags::VALUE,
                );
                let old_map = scope.handle(ctor.get(heap).map(heap));
                let target =
                    Transition::install(heap, &scope, old_map, Edit::Freeze { by_ref: true })
                        .target;
                let raw = ctor.get(heap);
                raw.header.set_map(heap, raw, target.get(heap));
                ctor
            };

            let thread_map = heap.known().thread_object_map.get_handle(heap, &scope);
            let thread_prototype = bind_proto(
                heap,
                thread_map,
                &[
                    &thread_leaf_methods,
                    &thread_methods,
                    &[("newPlatform", new_platform, 2)],
                ],
            );

            let wake_port_map = heap.known().wake_port_map.get_handle(heap, &scope);
            let wake_port_proto = bind_proto(
                heap,
                wake_port_map,
                &[&wake_port_leaf_methods, &wake_port_methods],
            );
            let wake_port = make_ctor(heap, wake_port_proto, wake_port_new_index, 0, "WakePort");

            let atomic_i64_map = heap.known().atomic_i64_map.get_handle(heap, &scope);
            let atomic_i64_proto = bind_proto(heap, atomic_i64_map, &[&atomic_i64_methods]);
            let atomic_i64 =
                make_ctor(heap, atomic_i64_proto, atomic_i64_new_index, 1, "AtomicI64");

            let atomic_ref_map = heap.known().atomic_ref_map.get_handle(heap, &scope);
            let atomic_ref_proto = bind_proto(heap, atomic_ref_map, &[&atomic_ref_methods]);
            let atomic_ref =
                make_ctor(heap, atomic_ref_proto, atomic_ref_new_index, 1, "AtomicRef");

            let main_name = thread_vm.interner().intern_str(heap, &scope, "main");
            let hole = heap.known().the_hole.get_handle(heap, &scope).erase();
            let main = heap.alloc_handle(
                &scope,
                ThreadObjectInit {
                    kind: ThreadKind::Platform,
                    target: hole,
                    name: main_name.erase(),
                    lifecycle: ThreadLifecycle::Started,
                    tid: state.id(),
                },
            );
            init_thread_fields(heap, thread_vm, &scope, main);
            let main_object = scope
                .cast::<Object>(heap, main.get(heap).erase())
                .expect("main thread object");
            Object::install_data(
                thread_vm,
                heap,
                &scope,
                main_object,
                "parent",
                thread_prototype.erase(),
                SlotFlags::DATA,
            );
            state.set_thread_object(main.get(heap));

            let atomic_namespace = make_prototype(heap);
            for (name, value) in [
                ("AtomicI64", atomic_i64.erase()),
                ("AtomicRef", atomic_ref.erase()),
            ] {
                Object::install_data(
                    thread_vm,
                    heap,
                    &scope,
                    atomic_namespace,
                    name,
                    value,
                    SlotFlags::DATA,
                );
            }
            let primitives = KetteTools::primitives(heap, thread_vm.interner(), &scope)
                .expect("KetteTools primitives are installed before threading");
            for (name, value) in [
                ("thread", main_object.erase()),
                ("wakePort", wake_port.erase()),
                ("atomic", atomic_namespace.erase()),
            ] {
                Object::install_data(
                    thread_vm,
                    heap,
                    &scope,
                    primitives,
                    name,
                    value,
                    SlotFlags::DATA,
                );
            }
            Ok(())
        })
    }

    /// Create the guest `Thread` object for a native thread context.
    pub fn create_current(vm: &VM, heap: &mut Heap, state: &ThreadState) {
        state.handle_scope(|scope| {
            let id = state.id();
            let name = vm
                .interner()
                .intern_str(heap, &scope, &format!("thread-{}", id.as_u64()))
                .erase();
            let hole = heap.known().the_hole.get_handle(heap, &scope).erase();
            let object = heap.alloc_handle(
                &scope,
                ThreadObjectInit {
                    kind: ThreadKind::Platform,
                    target: hole,
                    name,
                    lifecycle: ThreadLifecycle::Started,
                    tid: id,
                },
            );
            init_thread_fields(heap, vm, &scope, object);
            state.set_thread_object(object.get(heap));
        });
    }
}

fn init_thread_fields(
    heap: &mut Heap,
    vm: &VM,
    scope: &HandleScope<'_>,
    thread: Handle<'_, ThreadObject>,
) {
    let thread = scope
        .cast::<Object>(heap, thread.get(heap).erase())
        .expect("thread object");
    let null = heap.known().null.get_handle(heap, scope).erase();
    let name = vm.interner().intern_str(heap, scope, "scheduler");
    Object::define_own_property_ordinary(
        heap,
        scope,
        thread,
        scope.handle(Name::from(name.get(heap))),
        PropertyDescriptor::data(null),
    );
}

fn current_runtime(heap: &Heap, state: &ThreadState) -> RuntimeId {
    if state.is_frame_active() {
        state
            .stack()
            .frame_header(state.frame_base())
            .code(heap)
            .runtime()
    } else {
        RuntimeId(0)
    }
}

fn start_virtual_task(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    object: Handle<'_, ThreadObject>,
) -> bool {
    if object
        .get(heap)
        .lifecycle
        .compare_exchange_smi(
            Smi::new(ThreadLifecycle::New as i64),
            Smi::new(ThreadLifecycle::Starting as i64),
        )
        .is_err()
    {
        return false;
    }
    let runtime = current_runtime(heap, state);
    object.get(heap).set_runtime(runtime);
    let port_obj = object.get(heap).wake_port(heap);
    let (port_state, missing_closed) = match port_obj {
        Some(p) => match p.state_arc(heap) {
            Some(arc) => (Some(arc), false),
            None => (None, true),
        },
        None => (None, false),
    };
    let (sync, attached) =
        vm.create_registered_task(heap, object.get(heap), ExecState::Runnable, port_state);
    object.get(heap).set_lifecycle(ThreadLifecycle::Started);
    if missing_closed || !attached || object.get(heap).is_cancelled() {
        sync.cancel(false);
        if let Some(mounted) = sync.try_mount_for_close() {
            vm.finish_mounted(heap, mounted, ThreadLifecycle::Cancelled);
        }
    }
    true
}

fn thread_new<'h, const VIRTUAL: bool>(
    ctx: HostCtx<'h>,
    _call: CallInfo<'_>,
    args: Args,
) -> VmResult<Value<'h>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.handle_scope(|scope| {
        let name = args.get_handle(heap, 0);
        let target = args.get_handle(heap, 1);
        if !target.get(heap).is_callable(heap) {
            bail!(heap, state, VmError::NotCallable);
        }
        let port = if VIRTUAL && args.len() > 2 && !args.get(heap, 2).is_nullish(heap) {
            let Some(port) = scope.cast::<WakePortObject>(heap, args.get(heap, 2)) else {
                bail!(heap, state, VmError::InvalidOperandType);
            };
            Some(port)
        } else {
            None
        };
        let id = vm.next_thread_id();
        let name = if StringRef::try_from(heap, name.get(heap)).is_some() {
            name
        } else {
            vm.interner()
                .intern_str(heap, &scope, &format!("thread-{}", id.as_u64()))
                .erase()
        };
        let object = heap.alloc_handle(
            &scope,
            ThreadObjectInit {
                kind: if VIRTUAL {
                    ThreadKind::Virtual
                } else {
                    ThreadKind::Platform
                },
                target,
                name,
                lifecycle: ThreadLifecycle::New,
                tid: id,
            },
        );
        if let Some(port) = port {
            object.get(heap).set_wake_port(heap, Some(port.get(heap)));
        }
        init_thread_fields(heap, vm, &scope, object);
        Ok(object.get(heap).erase())
    })
}

fn thread_set_wake_port<'h>(
    ctx: HostCtx<'h>,
    call: CallInfo<'_>,
    args: Args,
) -> VmResult<Value<'h>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(object) = call.receiver.get(heap).cast::<ThreadObject>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType);
    };
    if !object.is_virtual() {
        bail!(heap, state, VmError::InvalidOperandType);
    }
    let arg = args.get(heap, 0);
    let port_obj = if arg.is_nullish(heap) {
        None
    } else {
        let Some(port) = arg.cast::<WakePortObject>(heap) else {
            bail!(heap, state, VmError::InvalidOperandType);
        };
        Some(port)
    };
    let port_state = match port_obj {
        Some(port_obj) => {
            let Some(port) = port_obj.state_arc(heap).filter(|port| !port.is_closed()) else {
                return Ok(Convert::boolean(heap, false));
            };
            Some(port)
        }
        None => None,
    };
    if let Some(sync) = object.sync_arc(heap)
        && !sync.set_wake_port(port_state)
    {
        return Ok(Convert::boolean(heap, false));
    }
    object.set_wake_port(heap, port_obj);
    Ok(Convert::boolean(heap, true))
}

fn thread_start<'h>(ctx: HostCtx<'h>, call: CallInfo<'_>, _args: Args) -> VmResult<Value<'h>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.handle_scope(|scope| {
        let Some(object) = scope.cast::<ThreadObject>(heap, call.receiver.get(heap)) else {
            bail!(heap, state, VmError::InvalidOperandType);
        };
        if object.get(heap).is_virtual() {
            if !start_virtual_task(vm, heap, state, object) {
                bail!(heap, state, VmError::ThreadAlreadyStarted);
            }
            return Ok(vm.known().undefined.get(heap).erase());
        }
        if object
            .get(heap)
            .lifecycle
            .compare_exchange_smi(
                Smi::new(ThreadLifecycle::New as i64),
                Smi::new(ThreadLifecycle::Starting as i64),
            )
            .is_err()
        {
            bail!(heap, state, VmError::ThreadAlreadyStarted);
        }
        let id = object.get(heap).tid();
        let (sync, _) =
            vm.create_registered_task(heap, object.get(heap), ExecState::Runnable, None);
        object.get(heap).set_lifecycle(ThreadLifecycle::Started);
        let runtime = current_runtime(heap, state);
        let os_name = StringRef::try_from(heap, object.get(heap).name(heap))
            .map(|name| name.to_rust_string(heap))
            .unwrap_or_else(|| format!("kette-{}", id.as_u64()));
        let vm_for_thread = vm.clone();
        let sync_for_thread = Arc::clone(&sync);
        let spawned = std::thread::Builder::new().name(os_name).spawn(move || {
            run_thread(vm_for_thread, sync_for_thread, runtime);
        });
        match spawned {
            Ok(handle) => {
                drop(handle);
            }
            Err(_) => {
                sync.finish(heap);
                object.get(heap).clear_sync_ptr();
                object.get(heap).set_lifecycle(ThreadLifecycle::New);
                vm.remove_unmounted(id);
                bail!(heap, state, VmError::InvalidOperandType);
            }
        }
        Ok(vm.known().undefined.get(heap).erase())
    })
}

struct FinishGuard {
    thread: Option<Thread>,
    lifecycle: ThreadLifecycle,
}

impl Drop for FinishGuard {
    fn drop(&mut self) {
        if let Some(thread) = self.thread.take() {
            thread.finish_and_detach(self.lifecycle);
        }
    }
}

fn run_thread(vm: VM, sync: Arc<SyncState>, runtime: RuntimeId) {
    let thread = vm.attach_with_sync(sync);
    let mut guard = FinishGuard {
        thread: Some(thread),
        lifecycle: ThreadLifecycle::Cancelled,
    };
    let thread = guard.thread.as_mut().expect("attached thread");
    if thread.execute_target(runtime).is_err() {
        let (_, heap, state) = thread.split();
        if let Some(exception) = state.take_pending_exception_value(heap)
            && let Some(object) = state.thread_object(heap)
        {
            object.as_ref().set_outcome(heap, exception);
            guard.lifecycle = ThreadLifecycle::Exception;
        } else {
            guard.lifecycle = ThreadLifecycle::Cancelled;
        }
    } else if thread.split().2.sync_arc().is_cancelled() {
        guard.lifecycle = ThreadLifecycle::Cancelled;
    } else {
        guard.lifecycle = ThreadLifecycle::Normal;
    }
}

struct JoinWait(Arc<SyncState>);

impl WaitSource for JoinWait {
    fn cleanup(
        &mut self,
        _vm: &VM,
        _heap: &Heap,
        _state: &ThreadState,
        sync: &Arc<SyncState>,
    ) -> bool {
        self.0.remove_joiner(sync);
        self.0.is_finished()
    }

    fn try_register(
        &mut self,
        _vm: &VM,
        _heap: &Heap,
        _state: &ThreadState,
        sync: &Arc<SyncState>,
    ) -> RegisterOutcome {
        if self.0.try_add_joiner(Arc::clone(sync)) {
            RegisterOutcome::Registered
        } else {
            RegisterOutcome::Ready
        }
    }

    fn wait_kind(&self) -> WaitKind {
        WaitKind::Join(Arc::clone(&self.0))
    }
}

fn thread_join<'h>(ctx: HostCtx<'h>, call: CallInfo<'_>, _args: Args) -> VmResult<Value<'h>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.handle_scope(|scope| {
        let Some(object) = scope.cast::<ThreadObject>(heap, call.receiver.get(heap)) else {
            bail!(heap, state, VmError::InvalidOperandType);
        };
        let lifecycle = object.get(heap).lifecycle();
        if lifecycle.is_unstarted() {
            state.cancel_active_wait(vm, heap);
            return Ok(vm.known().undefined.get(heap).erase());
        }
        if let Some(target_sync) = object.get(heap).sync_arc(heap)
            && !target_sync.is_finished()
        {
            if Arc::ptr_eq(&target_sync, &state.sync_arc()) {
                state.cancel_active_wait(vm, heap);
                return Err(Errors::throw_with(
                    heap,
                    state,
                    VmError::InvalidOperandType,
                    "cannot join current thread",
                ));
            }
            let mut wait = JoinWait(target_sync);
            match sync::wait_on(vm, heap, state, None, &mut wait) {
                WaitResult::Ready => {}
                WaitResult::Parked => {
                    return Ok(vm.known().undefined.get(heap).erase());
                }
                WaitResult::Cancelled | WaitResult::TimedOut | WaitResult::Closed => {
                    return Ok(heap.known().atom_cancelled.get(heap).erase());
                }
                WaitResult::Shutdown => return Err(shutdown_now(vm, heap, state)),
            }
        } else {
            state.cancel_active_wait(vm, heap);
        }
        if vm.is_shutdown() {
            return Err(shutdown_now(vm, heap, state));
        }
        match object.get(heap).lifecycle() {
            ThreadLifecycle::Normal => {
                let Some(result) = object.get(heap).result(heap).map(|v| scope.handle(v)) else {
                    return Ok(vm.known().undefined.get(heap).erase());
                };
                match Cloner::deep(heap, &scope, result) {
                    Ok(cloned) => Ok(cloned.get(heap)),
                    Err(CloneError) => bail!(heap, state, VmError::NotTransferable),
                }
            }
            ThreadLifecycle::Exception => {
                if let Some(exception) = object.get(heap).exception(heap).map(|v| scope.handle(v)) {
                    let cloned = match Cloner::deep(heap, &scope, exception) {
                        Ok(cloned) => cloned.get(heap),
                        Err(CloneError) => heap.known().atom_exception.get(heap).erase(),
                    };
                    state.set_pending_exception(cloned);
                    return Err(Thrown);
                }
                Ok(vm.known().undefined.get(heap).erase())
            }
            _ => Ok(vm.known().undefined.get(heap).erase()),
        }
    })
}

fn thread_monitor<'h, const ALIAS: bool>(
    ctx: HostCtx<'h>,
    call: CallInfo<'_>,
    _args: Args,
) -> VmResult<Value<'h>> {
    let HostCtx { heap, state, .. } = ctx;
    state.handle_scope(|scope| {
        let Some(target) = scope.cast::<ThreadObject>(heap, call.receiver.get(heap)) else {
            bail!(heap, state, VmError::InvalidOperandType);
        };
        if target.get(heap).lifecycle().is_unstarted() {
            bail!(heap, state, VmError::InvalidOperandType);
        }
        let reference = heap.alloc_handle(&scope, RefInit);
        let ref_val = reference.erase();
        state.mailbox_record_mark(ref_val.get(heap));

        let watcher_sync = state.sync_arc();
        if ALIAS {
            watcher_sync
                .mailbox_or_init()
                .add_alias(reference.get(heap));
        }
        let entry = MonitorEntry::new(&watcher_sync, ref_val.get(heap));
        let registered = target
            .get(heap)
            .sync(heap)
            .is_some_and(|target_sync| target_sync.try_add_monitor(entry));
        if !registered {
            if ALIAS {
                watcher_sync
                    .mailbox_or_init()
                    .remove_alias(heap, ref_val.get(heap));
            }
            let lifecycle = target.get(heap).lifecycle();
            let exception = target.get(heap).exception(heap).map(|ex| scope.handle(ex));
            let reason = VM::exit_reason_value(heap, &scope, lifecycle, exception);
            VM::deliver_down(heap, &scope, &watcher_sync, ref_val, target, reason);
        }
        Ok(ref_val.get(heap))
    })
}

fn thread_demonitor<'h>(ctx: HostCtx<'h>, call: CallInfo<'_>, args: Args) -> VmResult<Value<'h>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(target) = call.receiver.get(heap).cast::<ThreadObject>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType);
    };
    let reference = args.get(heap, 0);
    let watcher = state.sync_arc();
    if let Some(mailbox) = watcher.mailbox() {
        mailbox.remove_alias(heap, reference);
    }
    let removed = target
        .sync(heap)
        .is_some_and(|sync| sync.remove_monitor(heap, &watcher, reference));
    if !removed {
        state.mailbox_flush_down(heap, target.erase(), reference);
    }
    Ok(Convert::boolean(heap, removed))
}

fn thread_exit_reason<'h>(
    ctx: HostCtx<'h>,
    call: CallInfo<'_>,
    _args: Args,
) -> VmResult<Value<'h>> {
    let HostCtx { heap, state, .. } = ctx;
    state.handle_scope(|scope| {
        let Some(target) = scope.cast::<ThreadObject>(heap, call.receiver.get(heap)) else {
            bail!(heap, state, VmError::InvalidOperandType);
        };
        let lifecycle = target.get(heap).lifecycle();
        if !lifecycle.is_terminated() {
            return Ok(heap.known().null.get(heap).erase());
        }
        let exception = match target.get(heap).exception(heap).map(|ex| scope.handle(ex)) {
            Some(ex) => match Cloner::deep(heap, &scope, ex) {
                Ok(cloned) => Some(cloned),
                Err(CloneError) => return Ok(heap.known().atom_exception.get(heap).erase()),
            },
            None => None,
        };
        Ok(VM::exit_reason_value(heap, &scope, lifecycle, exception).get(heap))
    })
}

fn thread_result<'h>(ctx: HostCtx<'h>, call: CallInfo<'_>, _args: Args) -> VmResult<Value<'h>> {
    let HostCtx { heap, state, .. } = ctx;
    state.handle_scope(|scope| {
        let Some(target) = scope.cast::<ThreadObject>(heap, call.receiver.get(heap)) else {
            bail!(heap, state, VmError::InvalidOperandType);
        };
        let Some(result) = target.get(heap).result(heap).map(|v| scope.handle(v)) else {
            return Ok(heap.known().null.get(heap).erase());
        };
        match Cloner::deep(heap, &scope, result) {
            Ok(cloned) => Ok(cloned.get(heap)),
            Err(CloneError) => bail!(heap, state, VmError::NotTransferable),
        }
    })
}

fn thread_is_alive<'h>(ctx: HostCtx<'h>, call: CallInfo<'_>, _args: Args) -> VmResult<Value<'h>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(object) = call.receiver.get(heap).cast::<ThreadObject>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType);
    };
    let alive = object.sync(heap).is_some_and(|sync| !sync.is_finished());
    Ok(Convert::boolean(heap, alive))
}

fn thread_is_ready<'h>(ctx: HostCtx<'h>, call: CallInfo<'_>, _args: Args) -> VmResult<Value<'h>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(object) = call.receiver.get(heap).cast::<ThreadObject>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType);
    };
    let ready = object.sync(heap).map_or_else(
        || object.as_ref().lifecycle() == ThreadLifecycle::New,
        SyncState::is_runnable,
    );
    Ok(Convert::boolean(heap, ready))
}

fn thread_name<'h>(ctx: HostCtx<'h>, call: CallInfo<'_>, _args: Args) -> VmResult<Value<'h>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(object) = call.receiver.get(heap).cast::<ThreadObject>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType);
    };
    Ok(object.as_ref().name(heap))
}

fn thread_id<'h>(ctx: HostCtx<'h>, call: CallInfo<'_>, _args: Args) -> VmResult<Value<'h>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(object) = call.receiver.get(heap).cast::<ThreadObject>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType);
    };
    Ok(Smi::new(object.as_ref().tid().as_u64() as i64).into_value())
}

fn thread_nano_time<'h>(
    _ctx: HostCtx<'h>,
    _call: CallInfo<'_>,
    _args: Args,
) -> VmResult<Value<'h>> {
    let origin = NANO_TIME_ORIGIN.get_or_init(Instant::now);
    Ok(Smi::new(origin.elapsed().as_nanos().max(1) as i64).into_value())
}

fn thread_available_processors<'h>(
    _ctx: HostCtx<'h>,
    _call: CallInfo<'_>,
    _args: Args,
) -> VmResult<Value<'h>> {
    let count = std::thread::available_parallelism().map_or(1, |count| count.get());
    Ok(Smi::new(count as i64).into_value())
}

fn mount_outcome_atom<'h>(heap: &'h Heap, outcome: MountOutcome) -> Value<'h> {
    let known = heap.known();
    match outcome {
        MountOutcome::Yielded => known.atom_yielded.get(heap).erase(),
        MountOutcome::Parked => known.atom_parked.get(heap).erase(),
        MountOutcome::Terminated => known.atom_terminated.get(heap).erase(),
        MountOutcome::Busy => known.atom_busy.get(heap).erase(),
    }
}

fn thread_mount<'h>(ctx: HostCtx<'h>, call: CallInfo<'_>, _args: Args) -> VmResult<Value<'h>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.handle_scope(|scope| {
        let Some(target) = scope.cast::<ThreadObject>(heap, call.receiver.get(heap)) else {
            bail!(heap, state, VmError::InvalidOperandType);
        };
        if !target.get(heap).is_virtual() {
            bail!(heap, state, VmError::InvalidOperandType);
        }
        if state.thread_object(heap).is_none() {
            bail!(heap, state, VmError::InvalidOperandType);
        }
        if target.get(heap).lifecycle() == ThreadLifecycle::New {
            let _ = start_virtual_task(vm, heap, state, target);
        }
        let target_state = match target
            .get(heap)
            .sync_arc(heap)
            .ok_or(MountOutcome::Busy)
            .and_then(|sync| sync.try_mount_for_run())
        {
            Ok(mounted) => mounted,
            Err(outcome) => {
                let outcome = if outcome == MountOutcome::Busy
                    && target.get(heap).lifecycle().is_terminated()
                {
                    MountOutcome::Terminated
                } else {
                    outcome
                };
                return Ok(mount_outcome_atom(heap, outcome));
            }
        };

        let result = if target_state.is_frame_active() {
            vm.resume(heap, &target_state).map(|v| scope.handle(v))
        } else {
            let runtime_id = target.get(heap).runtime().unwrap_or(RuntimeId(0));
            let runtime = vm.runtime_by_id(runtime_id);
            target_state.handle_scope(|inner_scope| {
                let value = target.get(heap).target(heap);
                let Some(callable) = inner_scope.cast::<Object>(heap, value) else {
                    return Err(Thrown);
                };
                vm.execute(
                    runtime,
                    heap,
                    &target_state,
                    callable,
                    HandleSlice::EMPTY,
                    None,
                )
                .map(|v| scope.handle(v))
            })
        };

        match target_state.take_park_pending() {
            Some(kind @ (ParkRequest::Yield | ParkRequest::Retry)) => {
                target_state.stack().shrink(heap);
                match target_state.unmount(kind, vm.is_shutdown()) {
                    Ok(outcome) => Ok(mount_outcome_atom(heap, outcome)),
                    Err(closing) => {
                        vm.finish_mounted(heap, closing, ThreadLifecycle::Cancelled);
                        Ok(mount_outcome_atom(heap, MountOutcome::Terminated))
                    }
                }
            }
            None => {
                if target_state.termination().is_some() {
                    target_state.clear_pending_exception();
                    vm.finish_mounted(heap, target_state, ThreadLifecycle::Cancelled);
                    if vm.is_shutdown() {
                        return Err(shutdown_now(vm, heap, state));
                    }
                    return Ok(mount_outcome_atom(heap, MountOutcome::Terminated));
                }
                let lifecycle = match result {
                    Err(_) => {
                        if let Some(exception) = target_state.take_pending_exception_value(heap) {
                            target.get(heap).set_outcome(heap, exception);
                            ThreadLifecycle::Exception
                        } else {
                            ThreadLifecycle::Cancelled
                        }
                    }
                    Ok(_) if target_state.sync().is_cancelled() => ThreadLifecycle::Cancelled,
                    Ok(value) => {
                        target.get(heap).set_outcome(heap, value.get(heap));
                        ThreadLifecycle::Normal
                    }
                };
                vm.finish_mounted(heap, target_state, lifecycle);
                Ok(mount_outcome_atom(heap, MountOutcome::Terminated))
            }
        }
    })
}

fn thread_cancel<'h>(ctx: HostCtx<'h>, call: CallInfo<'_>, _args: Args) -> VmResult<Value<'h>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(object) = call.receiver.get(heap).cast::<ThreadObject>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType);
    };
    object.set_cancelled();
    let woke = object.sync_arc(heap).is_some_and(|sync| sync.cancel(true));
    Ok(Convert::boolean(heap, woke))
}

fn thread_is_cancelled<'h>(
    ctx: HostCtx<'h>,
    call: CallInfo<'_>,
    _args: Args,
) -> VmResult<Value<'h>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(object) = call.receiver.get(heap).cast::<ThreadObject>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType);
    };
    let cancelled = object.is_cancelled() || object.sync(heap).is_some_and(SyncState::is_cancelled);
    Ok(Convert::boolean(heap, cancelled))
}

fn thread_current<'h>(ctx: HostCtx<'h>, _call: CallInfo<'_>, _args: Args) -> VmResult<Value<'h>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    if let Some(object) = state.thread_object(heap) {
        return Ok(extend_lifetime!(heap, object.erase()));
    }
    ThreadObject::create_current(vm, heap, state);
    let object = state
        .thread_object(heap)
        .expect("thread object must be installed");
    Ok(extend_lifetime!(heap, object.erase()))
}

struct SleepWait;

impl WaitSource for SleepWait {
    fn cleanup(
        &mut self,
        _vm: &VM,
        _heap: &Heap,
        _state: &ThreadState,
        _sync: &Arc<SyncState>,
    ) -> bool {
        false
    }

    fn try_register(
        &mut self,
        _vm: &VM,
        _heap: &Heap,
        _state: &ThreadState,
        _sync: &Arc<SyncState>,
    ) -> RegisterOutcome {
        RegisterOutcome::Registered
    }

    fn wait_kind(&self) -> WaitKind {
        WaitKind::Sleep
    }
}

fn thread_sleep<'h>(ctx: HostCtx<'h>, _call: CallInfo<'_>, args: Args) -> VmResult<Value<'h>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let timeout = if state.has_active_wait() {
        None
    } else {
        let duration = parse_duration(vm, heap, state, args, 0)?;
        if duration.is_zero() {
            return Ok(vm.known().undefined.get(heap).erase());
        }
        Some(duration)
    };

    match sync::wait_on(vm, heap, state, timeout, &mut SleepWait) {
        WaitResult::Shutdown => Err(shutdown_now(vm, heap, state)),
        _ => Ok(vm.known().undefined.get(heap).erase()),
    }
}

fn thread_yield<'h>(ctx: HostCtx<'h>, _call: CallInfo<'_>, _args: Args) -> VmResult<Value<'h>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    if state.can_unmount(heap) {
        state.request_yield();
        return Ok(vm.known().undefined.get(heap).erase());
    }
    if heap.safepoint_poll() {
        return Err(shutdown_now(vm, heap, state));
    }
    std::thread::yield_now();
    Ok(vm.known().undefined.get(heap).erase())
}

struct FutexWait<'s> {
    atomic: Handle<'s, AtomicI64Object>,
    bucket: usize,
    expected: i64,
    not_equal: bool,
}

impl WaitSource for FutexWait<'_> {
    fn cleanup(
        &mut self,
        vm: &VM,
        heap: &Heap,
        _state: &ThreadState,
        sync: &Arc<SyncState>,
    ) -> bool {
        let was_queued = vm.futex().remove_waiter(heap, self.bucket, sync);
        !was_queued && !sync.is_cancelled()
    }

    fn try_register(
        &mut self,
        vm: &VM,
        heap: &Heap,
        _state: &ThreadState,
        sync: &Arc<SyncState>,
    ) -> RegisterOutcome {
        if vm
            .futex()
            .register_if_equal(self.atomic.get(heap), self.expected, Arc::clone(sync))
        {
            RegisterOutcome::Registered
        } else {
            self.not_equal = true;
            RegisterOutcome::Ready
        }
    }

    fn wait_kind(&self) -> WaitKind {
        WaitKind::Futex(self.bucket)
    }
}

fn thread_wait<'h>(ctx: HostCtx<'h>, _call: CallInfo<'_>, args: Args) -> VmResult<Value<'h>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.handle_scope(|scope| {
        let Some(atomic) = scope.cast::<AtomicI64Object>(heap, args.get(heap, 0)) else {
            bail!(heap, state, VmError::InvalidOperandType);
        };
        let Some(expected) = number_to_i64(args.get(heap, 1), heap) else {
            bail!(heap, state, VmError::AtomicNonInteger);
        };
        let timeout = if state.has_active_wait() {
            None
        } else {
            let timeout = parse_optional_duration(vm, heap, state, args, 2)?;
            if atomic.get(heap).value.load(Ordering::SeqCst) != expected {
                return Ok(heap.known().atom_not_equal.get(heap).erase());
            }
            if timeout == Some(Duration::ZERO) {
                return Ok(heap.known().atom_timed_out.get(heap).erase());
            }
            timeout
        };

        let bucket = sync::FutexTable::bucket_index(atomic.get(heap));
        let mut source = FutexWait {
            atomic,
            bucket,
            expected,
            not_equal: false,
        };
        let outcome = sync::wait_on(vm, heap, state, timeout, &mut source);
        let known = heap.known();
        match outcome {
            WaitResult::Ready => Ok(if source.not_equal {
                known.atom_not_equal.get(heap).erase()
            } else {
                known.atom_ok.get(heap).erase()
            }),
            WaitResult::Parked => Ok(known.undefined.get(heap).erase()),
            WaitResult::TimedOut => Ok(known.atom_timed_out.get(heap).erase()),
            WaitResult::Cancelled | WaitResult::Closed => {
                Ok(known.atom_cancelled.get(heap).erase())
            }
            WaitResult::Shutdown => Err(shutdown_now(vm, heap, state)),
        }
    })
}

fn parse_duration(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    args: Args,
    index: usize,
) -> VmResult<Duration> {
    let value = args.get(heap, index);
    if let Some(smi) = value.as_smi() {
        let nanos = smi.value();
        if nanos < 0 {
            bail!(heap, state, VmError::InvalidTimeValue);
        }
        return Ok(Duration::from_nanos(nanos as u64).min(MAX_DURATION));
    }
    let nanos = match value.to_number(heap) {
        Some(nanos) => Some(nanos),
        None if value.cast::<Object>(heap).is_some() => state.handle_scope(|scope| {
            let receiver = args.get_handle(heap, index);
            let key = vm.interner().intern_str(heap, &scope, "nanos").erase();
            Object::get_data_property(heap, receiver.get(heap), key.get(heap)).to_number(heap)
        }),
        None => None,
    };
    let Some(nanos) = nanos else {
        bail!(heap, state, VmError::CannotConvertToNumber);
    };
    if nanos < 0.0 || !nanos.is_finite() {
        bail!(heap, state, VmError::InvalidTimeValue);
    }
    Ok(Duration::from_nanos(nanos as u64).min(MAX_DURATION))
}

fn parse_optional_duration(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    args: Args,
    index: usize,
) -> VmResult<Option<Duration>> {
    if args.len() <= index || args.get(heap, index).is_nullish(heap) {
        return Ok(None);
    }
    Ok(Some(parse_duration(vm, heap, state, args, index)?))
}

fn thread_wake<'h, const MAX: usize>(
    ctx: HostCtx<'h>,
    _call: CallInfo<'_>,
    args: Args,
) -> VmResult<Value<'h>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let Some(atomic) = args.get(heap, 0).cast::<AtomicI64Object>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType);
    };
    let woken = vm.futex().wake(heap, atomic, MAX);
    Ok(Smi::new(woken as i64).into_value())
}

fn close_wake_port_state(vm: &VM, heap: &mut Heap, port: &WakePortState) {
    for sync in port.close_and_take_attached() {
        sync.cancel(false);
        if let Some(mounted) = sync.try_mount_for_close() {
            vm.finish_mounted(heap, mounted, ThreadLifecycle::Cancelled);
        }
    }
}

fn wake_port_new<'h>(ctx: HostCtx<'h>, _call: CallInfo<'_>, _args: Args) -> VmResult<Value<'h>> {
    let HostCtx { vm, heap, .. } = ctx;
    for dead in vm.wake_ports().take_reaped() {
        close_wake_port_state(vm, heap, &dead);
    }
    let state = WakePortState::new();
    let port = heap.alloc(WakePortObjectInit {
        state: Arc::as_ptr(&state),
    });
    vm.wake_ports().register(state, port);
    Ok(port.erase())
}

fn wake_port_push<'h>(ctx: HostCtx<'h>, call: CallInfo<'_>, args: Args) -> VmResult<Value<'h>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(port_obj) = call.receiver.get(heap).cast::<WakePortObject>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType);
    };
    let Some(target) = args.get(heap, 0).cast::<ThreadObject>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType);
    };
    if !target.is_virtual() {
        bail!(heap, state, VmError::InvalidOperandType);
    }
    let pushed = port_obj
        .state(heap)
        .zip(target.sync_arc(heap))
        .is_some_and(|(port, sync)| port.push_sync(sync));
    Ok(Convert::boolean(heap, pushed))
}

fn wake_port_try_take<'h>(
    ctx: HostCtx<'h>,
    call: CallInfo<'_>,
    _args: Args,
) -> VmResult<Value<'h>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(port_obj) = call.receiver.get(heap).cast::<WakePortObject>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType);
    };
    if let Some(port) = port_obj.state(heap) {
        while let Some(sync) = port.try_take() {
            if let Some(thread) = sync.thread_object(heap) {
                return Ok(thread.erase());
            }
        }
    }
    Ok(heap.known().null.get(heap).erase())
}

fn wake_port_take<'h>(ctx: HostCtx<'h>, call: CallInfo<'_>, args: Args) -> VmResult<Value<'h>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let timeout = parse_optional_duration(vm, heap, state, args, 0)?;
    let Some(port_obj) = call.receiver.get(heap).cast::<WakePortObject>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType);
    };
    let Some(port) = port_obj.state_arc(heap) else {
        return Ok(heap.known().null.get(heap).erase());
    };
    let deadline = timeout.and_then(|d| Instant::now().checked_add(d));
    let found = loop {
        let remaining = deadline.map(|d| d.saturating_duration_since(Instant::now()));
        let Some(sync) = port.take(heap, remaining) else {
            break None;
        };
        if !sync.is_finished() && sync.thread_object(heap).is_some() {
            break Some(sync);
        }
    };
    if let Some(sync) = found
        && !sync.is_finished()
        && let Some(thread) = sync.thread_object(heap)
    {
        return Ok(thread.erase());
    }
    if vm.is_shutdown() {
        return Err(shutdown_now(vm, heap, state));
    }
    Ok(heap.known().null.get(heap).erase())
}

fn wake_port_is_closed<'h>(
    ctx: HostCtx<'h>,
    call: CallInfo<'_>,
    _args: Args,
) -> VmResult<Value<'h>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(port_obj) = call.receiver.get(heap).cast::<WakePortObject>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType);
    };
    let closed = port_obj.state(heap).is_none_or(WakePortState::is_closed);
    Ok(Convert::boolean(heap, closed))
}

fn wake_port_close<'h>(ctx: HostCtx<'h>, call: CallInfo<'_>, _args: Args) -> VmResult<Value<'h>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let Some(port_obj) = call.receiver.get(heap).cast::<WakePortObject>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType);
    };
    if let Some(ptr) = port_obj.take_state_ptr()
        && let Some(port) = vm.wake_ports().remove_and_retire(ptr)
    {
        close_wake_port_state(vm, heap, &port);
    }
    Ok(vm.known().undefined.get(heap).erase())
}

fn thread_send<'h, const ALIAS: bool>(
    ctx: HostCtx<'h>,
    call: CallInfo<'_>,
    args: Args,
) -> VmResult<Value<'h>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(target) = call.receiver.get(heap).cast::<ThreadObject>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType);
    };
    let val_idx = usize::from(ALIAS);
    if ALIAS && args.get(heap, 0).cast::<Ref>(heap).is_none() {
        bail!(heap, state, VmError::InvalidOperandType);
    }
    let value = args.get(heap, val_idx);
    if value.raw().is_weak_ptr() {
        bail!(heap, state, VmError::InvalidOperandType);
    }
    if Cloner::is_by_ref(heap, value) {
        // Safety: `Smi` and `MapKind::BY_REF` values are safe to share by reference.
        let delivered = if ALIAS {
            let reference = args.get(heap, 0);
            target.sync(heap).is_some_and(|sync| {
                sync.mailbox().is_some_and(|outer| unsafe {
                    outer.push(sync, value, Some((heap, reference)))
                })
            })
        } else {
            target
                .sync(heap)
                .is_some_and(|sync| unsafe { Mailbox::send_moved_to_sync(sync, value) })
        };
        return Ok(Convert::boolean(heap, delivered));
    }
    let Some(sync) = target.sync_arc(heap) else {
        return Ok(Convert::boolean(heap, false));
    };
    let value = args.get_handle(heap, val_idx);
    match state.handle_scope(|scope| {
        let alias = ALIAS.then(|| {
            scope
                .cast::<Ref>(heap, args.get(heap, 0))
                .expect("verified Ref above")
        });
        Mailbox::send_to_sync(heap, scope, &sync, value, alias)
    }) {
        Ok(delivered) => Ok(Convert::boolean(heap, delivered)),
        Err(CloneError) => bail!(heap, state, VmError::NotTransferable),
    }
}

pub fn thread_mailbox_peek<'h>(
    ctx: HostCtx<'h>,
    _call: CallInfo<'_>,
    _args: Args,
) -> VmResult<Value<'h>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    Ok(state
        .mailbox_peek(heap)
        .unwrap_or_else(|| vm.known().undefined.get(heap).erase()))
}

pub fn thread_mailbox_take<'h>(
    ctx: HostCtx<'h>,
    _call: CallInfo<'_>,
    _args: Args,
) -> VmResult<Value<'h>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    Ok(state
        .mailbox_take(heap)
        .unwrap_or_else(|| vm.known().undefined.get(heap).erase()))
}

pub fn thread_mailbox_skip<'h>(
    ctx: HostCtx<'h>,
    _call: CallInfo<'_>,
    _args: Args,
) -> VmResult<Value<'h>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.mailbox_skip();
    Ok(vm.known().undefined.get(heap).erase())
}

pub fn thread_mailbox_reset<'h>(
    ctx: HostCtx<'h>,
    _call: CallInfo<'_>,
    _args: Args,
) -> VmResult<Value<'h>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.mailbox_reset();
    Ok(vm.known().undefined.get(heap).erase())
}

pub fn thread_mailbox_seek_ref<'h>(
    ctx: HostCtx<'h>,
    _call: CallInfo<'_>,
    args: Args,
) -> VmResult<Value<'h>> {
    let HostCtx { heap, state, .. } = ctx;
    let reference = args.get(heap, 0);
    let found = state.mailbox_seek_ref(heap, reference);
    Ok(Convert::boolean(heap, found))
}

pub fn thread_mailbox_deadline<'h>(
    ctx: HostCtx<'h>,
    _call: CallInfo<'_>,
    args: Args,
) -> VmResult<Value<'h>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let Some(duration) = parse_optional_duration(vm, heap, state, args, 0)? else {
        return Ok(heap.known().null.get(heap).erase());
    };
    let now = NANO_TIME_ORIGIN
        .get_or_init(Instant::now)
        .elapsed()
        .as_nanos() as i64;
    let delta = duration.as_nanos().min(i64::MAX as u128) as i64;
    Ok(i64_to_value(heap, now.saturating_add(delta)))
}

pub fn thread_mailbox_wait_deadline<'h>(
    ctx: HostCtx<'h>,
    _call: CallInfo<'_>,
    args: Args,
) -> VmResult<Value<'h>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let timeout = if args.is_empty() || args.get(heap, 0).is_nullish(heap) {
        None
    } else {
        let Some(deadline) = number_to_i64(args.get(heap, 0), heap) else {
            bail!(heap, state, VmError::InvalidTimeValue);
        };
        let now = NANO_TIME_ORIGIN
            .get_or_init(Instant::now)
            .elapsed()
            .as_nanos() as i64;
        let remaining = (deadline.saturating_sub(now)).max(0) as u64;
        Some(Duration::from_nanos(remaining))
    };
    match Mailbox::wait(heap, vm, state, timeout) {
        WaitResult::Ready => Ok(Convert::boolean(heap, true)),
        WaitResult::Parked => Ok(vm.known().undefined.get(heap).erase()),
        WaitResult::Shutdown => Err(shutdown_now(vm, heap, state)),
        WaitResult::TimedOut | WaitResult::Cancelled | WaitResult::Closed => {
            Ok(Convert::boolean(heap, false))
        }
    }
}

fn thread_make_ref<'h>(ctx: HostCtx<'h>, _call: CallInfo<'_>, _args: Args) -> VmResult<Value<'h>> {
    let HostCtx { heap, state, .. } = ctx;
    let value = heap.alloc(RefInit).erase();
    state.mailbox_record_mark(value);
    Ok(value)
}

fn thread_mailbox_len<'h>(
    ctx: HostCtx<'h>,
    _call: CallInfo<'_>,
    _args: Args,
) -> VmResult<Value<'h>> {
    let HostCtx { heap, state, .. } = ctx;
    Ok(i64_to_value(heap, state.mailbox_len() as i64))
}

fn shutdown_now(vm: &VM, heap: &Heap, state: &ThreadState) -> Thrown {
    state.set_termination(Termination::Shutdown);
    state.set_pending_exception(vm.known().undefined.get(heap));
    Thrown
}

fn number_to_i64(value: Value<'_>, heap: &Heap) -> Option<i64> {
    if let Some(smi) = value.as_smi() {
        return Some(smi.value());
    }
    let number = value.to_number(heap)?;
    if !number.is_finite() || number.fract() != 0.0 {
        return None;
    }
    if number < i64::MIN as f64 || number >= 9_223_372_036_854_775_808.0 {
        return None;
    }
    Some(number as i64)
}

fn i64_to_value<'h>(heap: &'h mut Heap, value: i64) -> Value<'h> {
    if Smi::in_range(value) {
        return Smi::new(value).into_value();
    }
    heap.alloc(FloatInit(value as f64)).erase()
}

fn atomic_i64_new<'h>(ctx: HostCtx<'h>, _call: CallInfo<'_>, args: Args) -> VmResult<Value<'h>> {
    let HostCtx { heap, state, .. } = ctx;
    let value = if args.is_empty() || args.get(heap, 0).is_nullish(heap) {
        0
    } else {
        let Some(value) = number_to_i64(args.get(heap, 0), heap) else {
            bail!(heap, state, VmError::AtomicNonInteger);
        };
        value
    };
    Ok(heap.alloc(AtomicI64ObjectInit { value }).erase())
}

fn atomic_i64_load<'h>(ctx: HostCtx<'h>, call: CallInfo<'_>, _args: Args) -> VmResult<Value<'h>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(cell) = call.receiver.get(heap).cast::<AtomicI64Object>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType);
    };
    let value = cell.as_ref().value();
    Ok(i64_to_value(heap, value))
}

fn atomic_i64_store<'h>(ctx: HostCtx<'h>, call: CallInfo<'_>, args: Args) -> VmResult<Value<'h>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(cell) = call.receiver.get(heap).cast::<AtomicI64Object>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType);
    };
    let Some(value) = number_to_i64(args.get(heap, 0), heap) else {
        bail!(heap, state, VmError::AtomicNonInteger);
    };
    cell.as_ref().value.store(value, Ordering::SeqCst);
    Ok(i64_to_value(heap, value))
}

fn atomic_i64_swap<'h>(ctx: HostCtx<'h>, call: CallInfo<'_>, args: Args) -> VmResult<Value<'h>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(cell) = call.receiver.get(heap).cast::<AtomicI64Object>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType);
    };
    let Some(value) = number_to_i64(args.get(heap, 0), heap) else {
        bail!(heap, state, VmError::AtomicNonInteger);
    };
    let old = cell.as_ref().value.swap(value, Ordering::SeqCst);
    Ok(i64_to_value(heap, old))
}

fn atomic_i64_compare_exchange<'h>(
    ctx: HostCtx<'h>,
    call: CallInfo<'_>,
    args: Args,
) -> VmResult<Value<'h>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(cell) = call.receiver.get(heap).cast::<AtomicI64Object>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType);
    };
    let Some(expected) = number_to_i64(args.get(heap, 0), heap) else {
        bail!(heap, state, VmError::AtomicNonInteger);
    };
    let Some(new) = number_to_i64(args.get(heap, 1), heap) else {
        bail!(heap, state, VmError::AtomicNonInteger);
    };
    let observed = match cell.as_ref().value.compare_exchange(
        expected,
        new,
        Ordering::SeqCst,
        Ordering::SeqCst,
    ) {
        Ok(old) | Err(old) => old,
    };
    Ok(i64_to_value(heap, observed))
}

fn atomic_i64_add<'h>(ctx: HostCtx<'h>, call: CallInfo<'_>, args: Args) -> VmResult<Value<'h>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(cell) = call.receiver.get(heap).cast::<AtomicI64Object>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType);
    };
    let Some(delta) = number_to_i64(args.get(heap, 0), heap) else {
        bail!(heap, state, VmError::AtomicNonInteger);
    };
    let new = cell
        .as_ref()
        .value
        .fetch_add(delta, Ordering::SeqCst)
        .wrapping_add(delta);
    Ok(i64_to_value(heap, new))
}

fn atomic_ref_new<'h>(ctx: HostCtx<'h>, _call: CallInfo<'_>, args: Args) -> VmResult<Value<'h>> {
    let HostCtx { heap, state, .. } = ctx;
    let has_value = !args.is_empty();
    state.handle_scope(|scope| {
        let value = if has_value {
            scope.handle(args.get_handle(heap, 0).get(heap))
        } else {
            heap.known().null.get_handle(heap, &scope).erase()
        };
        if value.get(heap).raw().is_weak_ptr() {
            bail!(heap, state, VmError::InvalidOperandType);
        }
        let object = heap.alloc_handle(&scope, AtomicRefObjectInit { value });
        Ok(object.get(heap).erase())
    })
}

fn atomic_ref_load<'h>(ctx: HostCtx<'h>, call: CallInfo<'_>, _args: Args) -> VmResult<Value<'h>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(object) = call.receiver.get(heap).cast::<AtomicRefObject>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType);
    };
    Ok(object.as_ref().load(heap))
}

fn atomic_ref_store<'h>(ctx: HostCtx<'h>, call: CallInfo<'_>, args: Args) -> VmResult<Value<'h>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let Some(object) = call.receiver.get(heap).cast::<AtomicRefObject>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType);
    };
    let value = args.get_handle(heap, 0).get(heap);
    if value.raw().is_weak_ptr() {
        bail!(heap, state, VmError::InvalidOperandType);
    }
    object.store(heap, object, value);
    Ok(vm.known().undefined.get(heap).erase())
}

fn atomic_ref_swap<'h>(ctx: HostCtx<'h>, call: CallInfo<'_>, args: Args) -> VmResult<Value<'h>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(object) = call.receiver.get(heap).cast::<AtomicRefObject>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType);
    };
    let value = args.get_handle(heap, 0).get(heap);
    if value.raw().is_weak_ptr() {
        bail!(heap, state, VmError::InvalidOperandType);
    }
    Ok(object.swap(heap, object, value))
}

fn atomic_ref_compare_exchange<'h>(
    ctx: HostCtx<'h>,
    call: CallInfo<'_>,
    args: Args,
) -> VmResult<Value<'h>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(object) = call.receiver.get(heap).cast::<AtomicRefObject>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType);
    };
    let expected = args.get_handle(heap, 0).get(heap);
    let value = args.get_handle(heap, 1).get(heap);
    if expected.raw().is_weak_ptr() || value.raw().is_weak_ptr() {
        bail!(heap, state, VmError::InvalidOperandType);
    }
    Ok(object.compare_exchange(heap, object, expected, value))
}
