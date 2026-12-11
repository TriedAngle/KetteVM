use mark_sweep::{MarkSweep, MarkSweepConfig};
use vm::{FixedArray, VM};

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
    let handle = thread.handle_scope(|t, scope| {
        let smis = vec![vm::Smi::new(0).into_tagged(); 4096];
        let target = t
            .heap()
            .allocate_handle::<FixedArray>(scope.stage(&smis), &scope);
        let handle = vm.create_weak_handle(target.as_tagged(t.heap()));
        assert!(vm.weak_handle_value(handle, t.heap()).is_some());
        handle
    });
    // scope dropped: the target is garbage
    let used_with_target = heap_tests::stats(vm.heap()).used;

    thread.heap().collect();

    assert!(vm.weak_handle_value(handle, thread.heap()).is_none());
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
            .allocate_handle::<FixedArray>(scope.stage(&[vm::Smi::new(1).into_tagged()]), &scope);
        let handle = vm.create_weak_handle(target.as_tagged(t.heap()));

        t.heap().collect();

        assert!(vm.weak_handle_value(handle, t.heap()).is_some());
        assert_eq!(
            vm.weak_handle_value(handle, t.heap())
                .unwrap()
                .raw()
                .to_bits()
                & !vm::TAG_MASK,
            target.as_tagged(t.heap()).raw().to_bits() & !vm::TAG_MASK
        );
    });
}
