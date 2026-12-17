use mark_sweep::{MarkSweep, MarkSweepConfig};
use vm::{AtomicHandle, DenseString, FixedArrayInit, Smi, VM, WeakHandle};

fn vm() -> VM {
    heap_tests::vm::<MarkSweep>(MarkSweepConfig::default())
}

#[test]
fn unrooted_allocations_are_freed() {
    let vm = vm();
    let mut thread = vm.attach();
    let live_before = thread.handle_scope(|vm, heap, state, _outer| {
        let used0 = heap_tests::stats(vm.heap()).used;
        state.handle_scope(|scope| {
            for _ in 0..4 {
                let smis = vec![vm::Smi::new(0).into_value(); 8192];
                let _ = heap.alloc_handle(&scope, FixedArrayInit::new(scope.stage(&smis)));
            }
        });
        let used1 = heap_tests::stats(vm.heap()).used;
        assert!(used1 > used0);
        heap.collect();
        let used2 = heap_tests::stats(vm.heap()).used;
        assert!(
            used2 < used1,
            "garbage not reclaimed: {used0} live, {used1} with garbage, {used2} after cycle"
        );
        used0
    });
    let _ = live_before;
}

#[test]
fn weak_to_dead_is_cleared_and_does_not_retain() {
    let vm = vm();
    let mut thread = vm.attach();
    let weak = thread.handle_scope(|vm, heap, _, scope| {
        let bytes = vec![b'a'; 32768];
        let target = DenseString::from_latin1(heap, &scope, &bytes);
        let weak = WeakHandle::new(vm, target.get(heap));
        assert!(weak.get(heap).is_some());
        weak
    });
    // scope dropped: the target is garbage
    let used_with_target = heap_tests::stats(vm.heap()).used;

    thread.heap().collect();

    assert!(weak.get(thread.heap()).is_none());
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
    thread.handle_scope(|vm, heap, _, scope| {
        let target = DenseString::from_utf8(heap, &scope, "live-weak-target");
        let weak = vm.create_weak_handle(target.get(heap));

        heap.collect();

        let value = weak.get(heap).expect("live target stays visible");
        assert_eq!(
            value.raw().to_bits() & !vm::TAG_MASK,
            target.get(heap).raw().to_bits() & !vm::TAG_MASK
        );
    });
}

#[test]
fn atomic_handle_keeps_target_alive() {
    let vm = vm();
    let mut thread = vm.attach();
    let (handle, weak) = thread.handle_scope(|vm, heap, _, scope| {
        let target = DenseString::from_utf8(heap, &scope, "atomic-live");
        let value = target.get(heap);
        (vm.create_atomic_handle(value), WeakHandle::new(vm, value))
    });

    thread.heap().collect();

    let heap = thread.heap();
    assert!(weak.get(heap).is_some());
    let value = handle.get(heap);
    assert!(heap_tests::matches_ascii(value.data(heap), b"atomic-live"));

    drop(handle);
    thread.heap().collect();

    assert!(
        weak.get(thread.heap()).is_none(),
        "the target must die once the atomic handle is dropped"
    );
}

#[test]
fn atomic_handle_clone_keeps_root_until_last_drop() {
    let vm = vm();
    let mut thread = vm.attach();
    let (handle, weak) = thread.handle_scope(|vm, heap, _, scope| {
        let target = DenseString::from_utf8(heap, &scope, "clone-live");
        let value = target.get(heap);
        (AtomicHandle::new(vm, value), WeakHandle::new(vm, value))
    });

    let clone = handle.clone();
    drop(handle);
    thread.heap().collect();
    assert!(
        weak.get(thread.heap()).is_some(),
        "a clone keeps the target alive"
    );

    drop(clone);
    thread.heap().collect();
    assert!(
        weak.get(thread.heap()).is_none(),
        "the target dies after the last clone is dropped"
    );
}

#[test]
fn atomic_handle_set_is_shared_between_clones() {
    let vm = vm();
    let mut thread = vm.attach();
    let handle = AtomicHandle::new(&vm, Smi::new(1));
    let clone = handle.clone();

    handle.set(Smi::new(2));

    let expected = Smi::new(2);
    assert_eq!(handle.get(thread.heap()), expected);
    assert_eq!(clone.get(thread.heap()), expected);
}

#[test]
fn many_atomic_handles_stay_valid() {
    let vm = vm();
    let mut thread = vm.attach();
    let handles = (0..300)
        .map(|i| AtomicHandle::new(&vm, Smi::new(i)))
        .collect::<Vec<_>>();

    for (i, handle) in handles.iter().enumerate() {
        assert_eq!(handle.get(thread.heap()), Smi::new(i as i64));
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
            let handle = thread.handle_scope(|_, heap, _, scope| {
                let value = DenseString::from_utf8(heap, &scope, "cross-thread");
                AtomicHandle::new(&sender_vm, value.get(heap))
            });
            tx.send(handle).unwrap();
        });

        let handle = rx.recv().unwrap();
        let mut thread = vm.attach();
        thread.heap().collect();
        let heap = thread.heap();
        let value = handle.get(heap);
        assert!(heap_tests::matches_ascii(value.data(heap), b"cross-thread"));
    });
}
