use crate::{
    Args, Array, AtomicI64Object, AtomicI64ObjectInit, AtomicRefObject, AtomicRefObjectInit,
    CallInfo, CloneError, Cloner, Convert, DenseString, Dynamic, FloatInit, Handle, HandleScope,
    HandleSlice, Heap, HostCtx, KetteTools, Mailbox, MapInit, MapKind, Name, Object, ObjectInit,
    PropertyDescriptor, Result as VmResult, Rooted, RuntimeId, SetupError, SlotFlags, Smi,
    SymbolInit, TaskSlot, Termination, ThreadKind, ThreadObject, ThreadObjectInit, ThreadState,
    ThreadStatus, Thrown, VM, Value, VmError, WaitOutcome, bail, extend_lifetime,
};
use std::{
    sync::{Arc, OnceLock, atomic::Ordering},
    time::{Duration, Instant},
};

static NANO_TIME_ORIGIN: OnceLock<Instant> = OnceLock::new();

impl ThreadObject {
    /// Install the `thread` and `atomic` primitives.
    pub fn install(vm: &mut VM) -> Result<(), SetupError> {
        let new_platform = vm.register_leaf_native(thread_new_platform);
        let park = vm.register_leaf_native(thread_park);
        let mount = vm.register_native(thread_mount);
        let thread_leaf_methods = vm.register_leaf_methods([
            ("start", thread_start, 0),
            ("join", thread_join, 0),
            ("isAlive", thread_is_alive, 0),
            ("name", thread_name, 0),
            ("threadId", thread_id, 0),
            ("newVirtual", thread_new_virtual, 2),
            ("current", thread_current, 0),
            ("unpark", thread_unpark, 0),
            ("nanoTime", thread_nano_time, 0),
            ("isReady", thread_is_ready, 0),
            ("interruptNow", thread_interrupt, 0),
            ("isInterrupted", thread_is_interrupted, 0),
            ("sleep", thread_sleep, 1),
            ("yield", thread_yield, 0),
            ("availableProcessors", thread_available_processors, 0),
            ("drainWake", thread_drain_wake, 0),
            ("send", thread_send, 1),
            ("receive", thread_receive, 0),
            ("mailboxLen", thread_mailbox_len, 0),
            ("makeRef", thread_make_ref, 0),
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

            let thread_prototype = make_prototype(heap);
            Object::install_methods(
                thread_vm,
                heap,
                &scope,
                thread_prototype,
                &thread_leaf_methods,
            );
            Object::install_methods(
                thread_vm,
                heap,
                &scope,
                thread_prototype,
                &[
                    ("new", new_platform, 2),
                    ("newPlatform", new_platform, 2),
                    ("mount", mount, 0),
                    ("park", park, 0),
                    ("parkNanos", park, 1),
                ],
            );

            let map = heap.known().thread_object_map.get_handle(heap, &scope);
            let m = map.get(heap);
            m.prototype
                .set_release(heap, m, thread_prototype.get(heap).erase());

            let atomic_prototype = make_prototype(heap);
            Object::install_methods(
                thread_vm,
                heap,
                &scope,
                atomic_prototype,
                &atomic_i64_methods,
            );

            let map = heap.known().atomic_i64_map.get_handle(heap, &scope);
            let m = map.get(heap);
            m.prototype
                .set_release(heap, m, atomic_prototype.get(heap).erase());

            let atomic_ref_prototype = make_prototype(heap);
            Object::install_methods(
                thread_vm,
                heap,
                &scope,
                atomic_ref_prototype,
                &atomic_ref_methods,
            );
            let map = heap.known().atomic_ref_map.get_handle(heap, &scope);
            let m = map.get(heap);
            m.prototype
                .set(heap, m, atomic_ref_prototype.get(heap).erase());

            let main_name = thread_vm.interner().intern_str(heap, &scope, "main");
            let main_tid = state.id();
            let hole = heap.known().the_hole.get_handle(heap, &scope).erase();
            let main = heap.alloc_handle(
                &scope,
                ThreadObjectInit {
                    kind: ThreadKind::Platform,
                    target: hole,
                    name: main_name.erase(),
                    state: ThreadStatus::Running,
                    tid: main_tid,
                },
            );
            init_thread_fields(heap, thread_vm, &scope, main);
            let main_object = scope
                .cast::<Object>(heap, main.get(heap).erase())
                .expect("main thread object");
            for name in ["prototype", "parent"] {
                Object::install_data(
                    thread_vm,
                    heap,
                    &scope,
                    main_object,
                    name,
                    thread_prototype.erase(),
                    SlotFlags::DATA,
                );
            }
            state.set_thread_object(main.get(heap));

            let atomic_i64 = make_prototype(heap);
            Object::install_method(
                thread_vm,
                heap,
                &scope,
                atomic_i64,
                "new",
                atomic_i64_new_index,
                1,
            );
            Object::install_data(
                thread_vm,
                heap,
                &scope,
                atomic_i64,
                "prototype",
                atomic_prototype.erase(),
                SlotFlags::DATA,
            );
            let atomic_ref = make_prototype(heap);
            Object::install_method(
                thread_vm,
                heap,
                &scope,
                atomic_ref,
                "new",
                atomic_ref_new_index,
                1,
            );
            Object::install_data(
                thread_vm,
                heap,
                &scope,
                atomic_ref,
                "prototype",
                atomic_ref_prototype.erase(),
                SlotFlags::DATA,
            );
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
    for name in ["scheduler", "queued", "waiter"] {
        let name = vm.interner().intern_str(heap, scope, name);
        Object::define_own_property_ordinary(
            heap,
            scope,
            thread,
            scope.handle(Name::from(name.get(heap))),
            PropertyDescriptor::data(null),
        );
    }
}

fn thread_new_platform<'h>(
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
        let id = vm.next_thread_id();
        let name = if name.get(heap).cast::<DenseString>(heap).is_some() {
            name
        } else {
            vm.interner()
                .intern_str(heap, &scope, &format!("thread-{}", id.as_u64()))
                .erase()
        };
        let object = heap.alloc_handle(
            &scope,
            ThreadObjectInit {
                kind: ThreadKind::Platform,
                target,
                name,
                state: ThreadStatus::New,
                tid: id,
            },
        );
        init_thread_fields(heap, vm, &scope, object);
        Ok(object.get(heap).erase())
    })
}

// Creates a not-yet-started virtual thread for `target`.
fn thread_new_virtual<'h>(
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
        let id = vm.next_thread_id();
        let name = if name.get(heap).cast::<DenseString>(heap).is_some() {
            name
        } else {
            vm.interner()
                .intern_str(heap, &scope, &format!("thread-{}", id.as_u64()))
                .erase()
        };
        let slot = vm.create_registered_task(heap, id);
        let object = heap.alloc_handle(
            &scope,
            ThreadObjectInit {
                kind: ThreadKind::Virtual,
                target,
                name,
                state: ThreadStatus::New,
                tid: id,
            },
        );
        init_thread_fields(heap, vm, &scope, object);
        {
            let mounted = slot.try_mount().expect("fresh virtual task slot");
            mounted.set_thread_object(object.get(heap));
        }
        Ok(object.get(heap).erase())
    })
}

// Starts the target once; a second call throws.
fn thread_start<'h>(ctx: HostCtx<'h>, call: CallInfo<'_>, _args: Args) -> VmResult<Value<'h>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.handle_scope(|scope| {
        let Some(object) = scope.cast::<ThreadObject>(heap, call.receiver.get(heap)) else {
            bail!(heap, state, VmError::InvalidOperandType);
        };
        let started = if object.get(heap).is_virtual(heap) {
            ThreadStatus::Ready
        } else {
            ThreadStatus::Running
        };
        if object
            .get(heap)
            .state
            .compare_exchange_smi(Smi::new(ThreadStatus::New as i64), Smi::new(started as i64))
            .is_err()
        {
            bail!(heap, state, VmError::ThreadAlreadyStarted);
        }
        if object.get(heap).is_virtual(heap) {
            let runtime = if state.is_frame_active() {
                state
                    .stack()
                    .frame_header(state.frame_base())
                    .code(heap)
                    .runtime()
            } else {
                RuntimeId(0)
            };
            object.get(heap).set_runtime(runtime);
            return Ok(vm.known().undefined.get(heap).erase());
        }
        let id = object.get(heap).tid();
        let slot = vm.create_registered_task(heap, id);
        {
            let mounted = slot.try_mount().expect("fresh platform task slot");
            mounted.set_thread_object(object.get(heap));
        }
        let runtime = if state.is_frame_active() {
            state
                .stack()
                .frame_header(state.frame_base())
                .code(heap)
                .runtime()
        } else {
            RuntimeId(0)
        };
        let os_name = object
            .get(heap)
            .name(heap)
            .cast::<DenseString>(heap)
            .map(|name| name.as_ref().to_rust_string(heap))
            .unwrap_or_else(|| format!("kette-{}", id.as_u64()));
        let vm_for_thread = vm.clone();
        let slot_for_thread = Arc::clone(&slot);
        let spawned = std::thread::Builder::new().name(os_name).spawn(move || {
            run_thread(vm_for_thread, slot_for_thread, runtime);
        });
        match spawned {
            Ok(handle) => {
                // Platform threads are detached; the state monitor is the join path.
                drop(handle);
            }
            Err(_) => {
                object.get(heap).set_state(ThreadStatus::New);
                vm.remove_unmounted(id);
                bail!(heap, state, VmError::InvalidOperandType);
            }
        }
        Ok(vm.known().undefined.get(heap).erase())
    })
}

fn run_thread(vm: VM, slot: Arc<TaskSlot>, runtime: RuntimeId) {
    let mut thread = vm.attach_with_slot(slot);
    if thread.execute_target(runtime).is_err() {
        let (_, heap, state) = thread.split();
        if let Some(exception) = state.take_pending_exception_value(heap)
            && let Some(object) = state.thread_object(heap)
        {
            object.as_ref().set_exception(heap, exception);
        }
    }
    thread.finish_and_detach();
}

fn thread_join<'h>(ctx: HostCtx<'h>, call: CallInfo<'_>, _args: Args) -> VmResult<Value<'h>> {
    let HostCtx {
        vm,
        mut heap,
        state,
        ..
    } = ctx;
    state.handle_scope(move |scope| {
        let Some(object) = scope.cast::<ThreadObject>(heap, call.receiver.get(heap)) else {
            bail!(heap, state, VmError::InvalidOperandType);
        };
        if object.get(heap).state(heap) == ThreadStatus::New {
            return Ok(vm.known().undefined.get(heap).erase());
        }
        let current = state.thread_object(heap);
        let current_virtual = current.is_some_and(|thread| thread.is_virtual(heap));
        let current = current.map(|thread| scope.handle(thread));
        if current_virtual && state.execute_depth() <= 1 {
            while object.get(heap).state(heap) != ThreadStatus::Terminated {
                if current.is_some_and(|thread| thread.get(heap).is_interrupted(heap)) {
                    break;
                }
                if heap.safepoint_poll() {
                    return Err(shutdown_now(vm, heap, state));
                }
                let Some(wait_sync) = vm.sync_for(object.get(heap).tid()) else {
                    break;
                };
                let Some(current) = current else {
                    bail!(heap, state, VmError::InvalidOperandType);
                };
                if !wait_sync.try_add_waiter(heap, current.get(heap)) {
                    break;
                }
                if state.park_for_retry(&mut heap) {
                    return Ok(vm.known().undefined.get(heap).erase());
                }
            }
        } else if object.get(heap).state(heap) != ThreadStatus::Terminated
            && let Some(wait_sync) = vm.sync_for(object.get(heap).tid())
        {
            wait_sync.wait_finished(&mut heap);
        }
        if vm.is_shutdown() {
            return Err(shutdown_now(vm, heap, state));
        }
        let target = object.get(heap);
        if let Some(exception) = target.exception(heap) {
            let exception = scope.handle(exception);
            if !target.is_virtual(heap) {
                target.clear_exception(heap);
            }
            state.set_pending_exception(exception.get(heap));
            return Err(Thrown);
        }
        Ok(vm.known().undefined.get(heap).erase())
    })
}

fn thread_is_alive<'h>(ctx: HostCtx<'h>, call: CallInfo<'_>, _args: Args) -> VmResult<Value<'h>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(object) = call.receiver.get(heap).cast::<ThreadObject>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType);
    };
    Ok(Convert::boolean(heap, object.as_ref().is_alive(heap)))
}

fn thread_name<'h>(ctx: HostCtx<'h>, call: CallInfo<'_>, _args: Args) -> VmResult<Value<'h>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(object) = call.receiver.get(heap).cast::<ThreadObject>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType);
    };
    Ok(object.as_ref().name(heap))
}

impl ThreadObject {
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
                    state: ThreadStatus::Running,
                    tid: id,
                },
            );
            init_thread_fields(heap, vm, &scope, object);
            state.set_thread_object(object.get(heap));
        });
    }
}

fn thread_id<'h>(ctx: HostCtx<'h>, call: CallInfo<'_>, _args: Args) -> VmResult<Value<'h>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(object) = call.receiver.get(heap).cast::<ThreadObject>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType);
    };
    Ok(Smi::new(object.as_ref().tid().as_u64() as i64).into_value())
}

fn thread_park<'h>(ctx: HostCtx<'h>, _call: CallInfo<'_>, args: Args) -> VmResult<Value<'h>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let has_task = state
        .thread_object(heap)
        .is_some_and(|object| vm.sync_for(object.tid()).is_some());
    if !has_task {
        bail!(heap, state, VmError::InvalidOperandType);
    }
    if args.is_empty() {
        state.park(heap);
        return Ok(vm.known().undefined.get(heap).erase());
    }
    let Some(nanos) = args.get(heap, 0).to_number(heap) else {
        bail!(heap, state, VmError::CannotConvertToNumber);
    };
    if nanos < 0.0 || !nanos.is_finite() {
        bail!(heap, state, VmError::InvalidTimeValue);
    }
    let timed_out = state.park_timed(heap, Duration::from_nanos(nanos as u64));
    Ok(Convert::boolean(heap, timed_out))
}

fn thread_nano_time<'h>(
    _ctx: HostCtx<'h>,
    _call: CallInfo<'_>,
    _args: Args,
) -> VmResult<Value<'h>> {
    let origin = NANO_TIME_ORIGIN.get_or_init(Instant::now);
    Ok(Smi::new(origin.elapsed().as_nanos().max(1) as i64).into_value())
}

fn thread_drain_wake<'h>(
    ctx: HostCtx<'h>,
    _call: CallInfo<'_>,
    _args: Args,
) -> VmResult<Value<'h>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let waiters = loop {
        heap.enter_syscall(|| vm.wait_wake());
        let batch = vm.try_take_wake();
        if !batch.is_empty() {
            break batch;
        }
    };
    Ok(state.handle_scope(|scope| {
        let mut values: Vec<Value<'_>> = Vec::with_capacity(waiters.len());
        for slot in &waiters {
            if let Some(thread) = slot.load(heap) {
                values.push(thread.erase());
            }
        }
        let staged = scope.stage(&values);
        Array::from_values(heap, &scope, staged).erase()
    }))
}

fn thread_available_processors<'h>(
    _ctx: HostCtx<'h>,
    _call: CallInfo<'_>,
    _args: Args,
) -> VmResult<Value<'h>> {
    let count = std::thread::available_parallelism().map_or(1, |count| count.get());
    Ok(Smi::new(count as i64).into_value())
}

fn thread_unpark<'h>(ctx: HostCtx<'h>, call: CallInfo<'_>, _args: Args) -> VmResult<Value<'h>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let Some(target) = call.receiver.get(heap).cast::<ThreadObject>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType);
    };
    let Some(task) = vm.sync_for(target.tid()) else {
        return Ok(Convert::boolean(heap, false));
    };
    let woke = task.unpark();
    if woke {
        let _ = target.as_ref().state.compare_exchange_smi(
            Smi::new(ThreadStatus::Blocked as i64),
            Smi::new(ThreadStatus::Ready as i64),
        );
    }
    Ok(Convert::boolean(heap, woke))
}

fn thread_is_ready<'h>(ctx: HostCtx<'h>, call: CallInfo<'_>, _args: Args) -> VmResult<Value<'h>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(object) = call.receiver.get(heap).cast::<ThreadObject>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType);
    };
    Ok(Convert::boolean(
        heap,
        matches!(
            object.as_ref().state(heap),
            ThreadStatus::New | ThreadStatus::Ready
        ),
    ))
}

fn thread_mount<'h>(ctx: HostCtx<'h>, call: CallInfo<'_>, _args: Args) -> VmResult<Value<'h>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.handle_scope(|scope| {
        let Some(target) = scope.cast::<ThreadObject>(heap, call.receiver.get(heap)) else {
            bail!(heap, state, VmError::InvalidOperandType);
        };
        if !target.get(heap).is_virtual(heap) {
            bail!(heap, state, VmError::InvalidOperandType);
        }
        let tid = target.get(heap).tid();
        if vm.sync_for(tid).is_none() {
            bail!(heap, state, VmError::InvalidOperandType);
        }
        let status = target.get(heap).state(heap);
        // The caller is the executing carrier: it has a thread object
        // exactly when it is a registered task. Avoid a second registry
        // lookup here.
        let current_task = state.thread_object(heap).is_some();
        if !current_task {
            bail!(heap, state, VmError::InvalidOperandType);
        }
        match status {
            ThreadStatus::New | ThreadStatus::Ready => {
                let claimed = target
                    .get(heap)
                    .state
                    .compare_exchange_smi(
                        Smi::new(status as i64),
                        Smi::new(ThreadStatus::Running as i64),
                    )
                    .is_ok();
                if !claimed {
                    // Another carrier claimed this submission. Duplicate
                    // submissions are expected with an idempotent scheduler.
                    return Ok(Convert::boolean(heap, false));
                }
            }
            // A duplicate submission while the task is already running is
            // ignored; its owner will resubmit it if needed.
            ThreadStatus::Running => return Ok(Convert::boolean(heap, false)),
            _ => bail!(heap, state, VmError::InvalidOperandType),
        }

        let target_state = vm
            .try_mount_task(tid)
            .expect("concurrent mount of a virtual thread");

        let result = if target_state.is_frame_active() {
            vm.resume(heap, &target_state)
        } else {
            let runtime_id = target.get(heap).runtime().unwrap_or(RuntimeId(0));
            let runtime = vm.runtime_by_id(runtime_id);
            target_state.handle_scope(|scope| {
                let value = target.get(heap).target(heap);
                let Some(callable) = scope.cast::<Object>(heap, value) else {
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
            })
        };
        let mut resubmit = false;
        if target_state.take_park_pending() {
            // Unmount before publishing park so another carrier cannot race on mount.
            target_state.stack().shrink(heap);
            let target_sync = target_state.sync_arc();
            drop(target_state);
            resubmit = target_sync.after_mount();
            if resubmit {
                target.get(heap).set_state(ThreadStatus::Ready);
            }
        } else {
            if result.is_err()
                && let Some(exception) = target_state.take_pending_exception_value(heap)
            {
                target.get(heap).set_exception(heap, exception);
            }
            target.get(heap).set_state(ThreadStatus::Terminated);
            let waiters = target_state.finish();
            vm.remove_mounted(target_state);
            vm.wake_waiters(heap, waiters);
        }
        Ok(Convert::boolean(heap, resubmit))
    })
}

fn thread_interrupt<'h>(ctx: HostCtx<'h>, call: CallInfo<'_>, _args: Args) -> VmResult<Value<'h>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let Some(object) = call.receiver.get(heap).cast::<ThreadObject>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType);
    };
    object.as_ref().set_interrupted(true);
    let woke = vm.sync_for(object.tid()).is_some_and(|task| {
        task.set_interrupted(true);
        task.unpark()
    });
    if woke {
        object.as_ref().set_state(ThreadStatus::Ready);
    }
    Ok(Convert::boolean(heap, woke))
}

fn thread_send<'h>(ctx: HostCtx<'h>, call: CallInfo<'_>, args: Args) -> VmResult<Value<'h>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let Some(target) = call.receiver.get(heap).cast::<ThreadObject>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType);
    };
    let value = args.get(heap, 0);
    if value.raw().is_weak_ptr() {
        bail!(heap, state, VmError::InvalidOperandType);
    }
    let tid = target.tid();
    if Cloner::is_by_ref(heap, value) {
        // Safety: `Smi` and `MapKind::BY_REF` values are safe to share by reference.
        let delivered = unsafe { vm.send_moved(heap, tid, value) };
        return Ok(Convert::boolean(heap, delivered));
    }
    let value = args.get_handle(heap, 0);
    match state.handle_scope(|scope| vm.send(heap, scope, tid, value)) {
        Ok(delivered) => Ok(Convert::boolean(heap, delivered)),
        Err(CloneError) => bail!(heap, state, VmError::NotTransferable),
    }
}

fn thread_receive<'h>(ctx: HostCtx<'h>, _call: CallInfo<'_>, _args: Args) -> VmResult<Value<'h>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.mailbox_reset();
    match Mailbox::wait(heap, vm, state, None) {
        WaitOutcome::Ready => Ok(state
            .mailbox_take(heap)
            .unwrap_or_else(|| vm.known().undefined.get(heap).erase())),
        WaitOutcome::Parked | WaitOutcome::TimedOut | WaitOutcome::Interrupted => {
            Ok(vm.known().undefined.get(heap).erase())
        }
        WaitOutcome::Closed => {
            if vm.is_shutdown() {
                return Err(shutdown_now(vm, heap, state));
            }
            Ok(vm.known().undefined.get(heap).erase())
        }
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
    let HostCtx { heap, state, .. } = ctx;
    let Some(millis) = args.get(heap, 0).to_number(heap) else {
        bail!(heap, state, VmError::CannotConvertToNumber);
    };
    if millis < 0.0 || !millis.is_finite() {
        bail!(heap, state, VmError::InvalidTimeValue);
    }
    let now = NANO_TIME_ORIGIN
        .get_or_init(Instant::now)
        .elapsed()
        .as_nanos() as i64;
    let delta = (millis * 1_000_000.0).min(i64::MAX as f64) as i64;
    let deadline = now.saturating_add(delta);
    Ok(state.handle_scope(|scope| i64_to_value(heap, &scope, deadline).get(heap)))
}

pub fn thread_mailbox_wait_deadline<'h>(
    ctx: HostCtx<'h>,
    _call: CallInfo<'_>,
    args: Args,
) -> VmResult<Value<'h>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let timeout = if args.is_empty() {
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
        WaitOutcome::Ready => Ok(Convert::boolean(heap, true)),
        WaitOutcome::Parked => Ok(vm.known().undefined.get(heap).erase()),
        WaitOutcome::TimedOut | WaitOutcome::Interrupted => Ok(Convert::boolean(heap, false)),
        WaitOutcome::Closed => {
            if vm.is_shutdown() {
                return Err(shutdown_now(vm, heap, state));
            }
            Ok(Convert::boolean(heap, false))
        }
    }
}

fn thread_make_ref<'h>(ctx: HostCtx<'h>, _call: CallInfo<'_>, _args: Args) -> VmResult<Value<'h>> {
    let HostCtx { heap, state, .. } = ctx;
    let sym = heap.alloc(SymbolInit::<Rooted<'_>> { description: None });
    let value = sym.erase();
    state.mailbox_record_mark(value);
    Ok(value)
}

fn thread_mailbox_len<'h>(
    ctx: HostCtx<'h>,
    _call: CallInfo<'_>,
    _args: Args,
) -> VmResult<Value<'h>> {
    let HostCtx { heap, state, .. } = ctx;
    let len = state.mailbox_len() as i64;
    Ok(state.handle_scope(|scope| i64_to_value(heap, &scope, len).get(heap)))
}

fn thread_is_interrupted<'h>(
    ctx: HostCtx<'h>,
    call: CallInfo<'_>,
    _args: Args,
) -> VmResult<Value<'h>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(object) = call.receiver.get(heap).cast::<ThreadObject>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType);
    };
    Ok(Convert::boolean(heap, object.as_ref().is_interrupted(heap)))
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

fn thread_sleep<'h>(ctx: HostCtx<'h>, _call: CallInfo<'_>, args: Args) -> VmResult<Value<'h>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let Some(millis) = args.get(heap, 0).to_number(heap) else {
        bail!(heap, state, VmError::CannotConvertToNumber);
    };
    if millis < 0.0 || !millis.is_finite() {
        bail!(heap, state, VmError::InvalidTimeValue);
    }
    let total = Duration::from_millis(millis as u64);
    let current = state.thread_object(heap);
    if let Some(current) = current
        && current.as_ref().is_interrupted(heap)
    {
        return Ok(vm.known().undefined.get(heap).erase());
    }
    let start = Instant::now();
    loop {
        if vm.is_shutdown() {
            return Err(shutdown_now(vm, heap, state));
        }
        let interrupted = {
            let heap = &*heap;
            state
                .thread_object(heap)
                .is_some_and(|current| current.as_ref().is_interrupted(heap))
        };
        if interrupted {
            break;
        }
        let elapsed = start.elapsed();
        if elapsed >= total {
            break;
        }
        let wait = (total - elapsed).min(Duration::from_millis(50));
        heap.enter_syscall(|| vm.wait_thread_event(wait));
    }
    Ok(vm.known().undefined.get(heap).erase())
}

fn thread_yield<'h>(ctx: HostCtx<'h>, _call: CallInfo<'_>, _args: Args) -> VmResult<Value<'h>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let suspended = {
        let current = state.thread_object(heap);
        if let Some(current) = current
            && current.as_ref().is_virtual(heap)
            && state.is_frame_active()
        {
            current.as_ref().set_state(ThreadStatus::Ready);
            true
        } else {
            false
        }
    };
    if suspended {
        state.request_yield();
        return Ok(vm.known().undefined.get(heap).erase());
    }
    if heap.safepoint_poll() {
        return Err(shutdown_now(vm, heap, state));
    }
    std::thread::yield_now();
    Ok(vm.known().undefined.get(heap).erase())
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

fn i64_to_value<'s>(
    heap: &mut Heap,
    scope: &'s HandleScope<'_>,
    value: i64,
) -> Handle<'s, Dynamic> {
    if Smi::in_range(value) {
        return scope.handle(Smi::new(value).into_value());
    }
    heap.alloc_handle(scope, FloatInit(value as f64)).erase()
}

fn atomic_i64_new<'h>(ctx: HostCtx<'h>, _call: CallInfo<'_>, args: Args) -> VmResult<Value<'h>> {
    let HostCtx { heap, state, .. } = ctx;
    state.handle_scope(|scope| {
        let Some(value) = number_to_i64(args.get(heap, 0), heap) else {
            bail!(heap, state, VmError::AtomicNonInteger);
        };
        let cell = heap.alloc_handle(&scope, AtomicI64ObjectInit { value });
        Ok(cell.get(heap).erase())
    })
}

fn atomic_i64_load<'h>(ctx: HostCtx<'h>, call: CallInfo<'_>, _args: Args) -> VmResult<Value<'h>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(cell) = call.receiver.get(heap).cast::<AtomicI64Object>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType);
    };
    let value = cell.as_ref().value();
    Ok(state.handle_scope(|scope| i64_to_value(heap, &scope, value).get(heap)))
}

fn atomic_i64_store<'h>(ctx: HostCtx<'h>, call: CallInfo<'_>, args: Args) -> VmResult<Value<'h>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(cell) = call.receiver.get(heap).cast::<AtomicI64Object>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType);
    };
    let value = args.get_handle(heap, 0);
    let Some(value) = number_to_i64(value.get(heap), heap) else {
        bail!(heap, state, VmError::AtomicNonInteger);
    };
    cell.as_ref().value.store(value, Ordering::SeqCst);
    Ok(state.handle_scope(|scope| i64_to_value(heap, &scope, value).get(heap)))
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
    Ok(state.handle_scope(|scope| i64_to_value(heap, &scope, old).get(heap)))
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
    Ok(state.handle_scope(|scope| i64_to_value(heap, &scope, observed).get(heap)))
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

fn atomic_i64_add<'h>(ctx: HostCtx<'h>, call: CallInfo<'_>, args: Args) -> VmResult<Value<'h>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(cell) = call.receiver.get(heap).cast::<AtomicI64Object>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType);
    };
    let Some(delta) = number_to_i64(args.get(heap, 0), heap) else {
        bail!(heap, state, VmError::AtomicNonInteger);
    };
    let old = cell.as_ref().value.fetch_add(delta, Ordering::SeqCst);
    let new = old.wrapping_add(delta);
    Ok(state.handle_scope(|scope| i64_to_value(heap, &scope, new).get(heap)))
}
