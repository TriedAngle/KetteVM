use mark_sweep::{MarkSweep, MarkSweepConfig};
use vm::{AtomicHandle, DenseString, FixedArray, Smi, VM, WeakHandle};

fn vm() -> VM {
    heap_tests::vm::<MarkSweep>(MarkSweepConfig::default())
}

#[test]
fn unrooted_allocations_are_freed() {
    let vm = vm();
    let mut thread = vm.attach();
    let live_before = thread.handle_scope(|t, _outer| {
        let used0 = heap_tests::stats(vm.heap()).used;
        thread_handle_scope(t, |t, scope| {
            for _ in 0..4 {
                let smis = vec![vm::Smi::new(0).into_tagged(); 8192];
                let _ = t
                    .heap()
                    .allocate_handle::<FixedArray>(scope.stage(&smis), &scope);
            }
        });
        let used1 = heap_tests::stats(vm.heap()).used;
        assert!(used1 > used0);
        t.heap().collect();
        let used2 = heap_tests::stats(vm.heap()).used;
        assert!(
            used2 < used1,
            "garbage not reclaimed: {used0} live, {used1} with garbage, {used2} after cycle"
        );
        used0
    });
    let _ = live_before;
}

fn thread_handle_scope<R>(
    t: &mut vm::Thread,
    f: impl for<'s> FnOnce(&mut vm::Thread, vm::HandleScope<'s>) -> R,
) -> R {
    t.handle_scope(f)
}

#[test]
fn weak_to_dead_is_cleared_and_does_not_retain() {
    let vm = vm();
    let mut thread = vm.attach();
    let weak = thread.handle_scope(|t, scope| {
        let smis = vec![Smi::new(0).into_tagged(); 4096];
        let target = t
            .heap()
            .allocate_handle::<FixedArray>(scope.stage(&smis), &scope);
        let weak = WeakHandle::new(&vm, target.as_tagged(t.heap()));
        assert!(weak.as_tagged(t.heap()).is_some());
        weak
    });
    // scope dropped: the target is garbage
    let used_with_target = heap_tests::stats(vm.heap()).used;

    thread.heap().collect();

    assert!(weak.as_tagged(thread.heap()).is_none());
    let used_after = heap_tests::stats(vm.heap()).used;
    assert!(
        used_after < used_with_target,
        "weak reference retained dead object: {used_with_target} -> {used_after}"
    );
}

#[test]
fn weak_to_live_stays_uncleared() {
    let vm = vm();
    let mut thread = vm.attach();
    thread.handle_scope(|t, scope| {
        let target = t
            .heap()
            .allocate_handle::<FixedArray>(scope.stage(&[Smi::new(1).into_tagged()]), &scope);
        let weak = vm.create_weak_handle(target.as_tagged(t.heap()));

        t.heap().collect();

        let heap = t.heap();
        let value = weak.as_tagged(heap).expect("live target stays visible");
        assert_eq!(
            value.raw().to_bits() & !vm::TAG_MASK,
            target.as_tagged(heap).raw().to_bits() & !vm::TAG_MASK
        );
    });
}

#[test]
fn atomic_handle_keeps_target_alive() {
    let vm = vm();
    let mut thread = vm.attach();
    let (handle, weak) = thread.handle_scope(|t, scope| {
        let target = t
            .heap()
            .allocate_handle::<FixedArray>(scope.stage(&[Smi::new(7).into_tagged()]), &scope);
        let value = target.as_tagged(t.heap());
        (vm.create_atomic_handle(value), WeakHandle::new(&vm, value))
    });

    thread.heap().collect();

    let heap = thread.heap();
    assert!(weak.as_tagged(heap).is_some());
    let value = handle.as_tagged(heap);
    assert_eq!(
        value.at(heap, 0).raw().to_bits(),
        Smi::new(7).into_tagged().raw().to_bits()
    );

    drop(handle);
    thread.heap().collect();

    assert!(
        weak.as_tagged(thread.heap()).is_none(),
        "the target must die once the atomic handle is dropped"
    );
}

#[test]
fn atomic_handle_clone_keeps_root_until_last_drop() {
    let vm = vm();
    let mut thread = vm.attach();
    let (handle, weak) = thread.handle_scope(|t, scope| {
        let target = t
            .heap()
            .allocate_handle::<FixedArray>(scope.stage(&[Smi::new(1).into_tagged()]), &scope);
        let value = target.as_tagged(t.heap());
        (AtomicHandle::new(&vm, value), WeakHandle::new(&vm, value))
    });

    let clone = handle.clone();
    drop(handle);
    thread.heap().collect();
    assert!(
        weak.as_tagged(thread.heap()).is_some(),
        "a clone keeps the target alive"
    );

    drop(clone);
    thread.heap().collect();
    assert!(
        weak.as_tagged(thread.heap()).is_none(),
        "the target dies after the last clone is dropped"
    );
}

#[test]
fn atomic_handle_set_is_shared_between_clones() {
    let vm = vm();
    let mut thread = vm.attach();
    let handle = AtomicHandle::new(&vm, Smi::new(1).into_tagged());
    let clone = handle.clone();

    handle.set(Smi::new(2).into_tagged());

    let expected = Smi::new(2).into_tagged().raw().to_bits();
    assert_eq!(handle.as_tagged(thread.heap()).raw().to_bits(), expected);
    assert_eq!(clone.as_tagged(thread.heap()).raw().to_bits(), expected);
}

#[test]
fn many_atomic_handles_stay_valid() {
    let vm = vm();
    let mut thread = vm.attach();
    let handles = (0..300)
        .map(|i| AtomicHandle::new(&vm, Smi::new(i).into_tagged()))
        .collect::<Vec<_>>();

    for (i, handle) in handles.iter().enumerate() {
        let value = handle.as_tagged(thread.heap());
        assert_eq!(
            value.raw().to_bits(),
            Smi::new(i as i64).into_tagged().raw().to_bits()
        );
    }
}

#[test]
fn atomic_handle_crosses_threads_and_survives_gc() {
    let vm = vm();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        let sender_vm = vm.clone();
        scope.spawn(move || {
            let mut thread = sender_vm.attach();
            let handle = thread.handle_scope(|thread, scope| {
                let value = DenseString::from_utf8(thread.heap(), &scope, "cross-thread");
                AtomicHandle::new(&sender_vm, value.as_tagged(thread.heap()))
            });
            tx.send(handle).unwrap();
        });

        let handle = rx.recv().unwrap();
        let mut thread = vm.attach();
        thread.heap().collect();
        let heap = thread.heap();
        let value = handle.as_tagged(heap);
        assert!(heap_tests::matches_ascii(value.data(heap), b"cross-thread"));
    });
}
