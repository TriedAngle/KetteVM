//! Generational-GC behaviour observed through the VM: minor cycles move
//! survivors, the write barrier retains old-to-young edges, weak cells
//! settle, and traced chains stay consistent.

use heap_tests::vm;
use mark_sweep::{MarkSweep, MarkSweepConfig};
use std::{
    sync::Arc, sync::atomic::AtomicBool, sync::atomic::AtomicUsize, sync::atomic::Ordering,
    time::Duration,
};
use vm::{AtomicHandle, DenseString, FixedArray, Handle, HandleScope, Heap, Smi, VM, WeakHandle};

fn test_vm() -> VM {
    vm::<MarkSweep>(MarkSweepConfig::default())
}

fn string<'s>(heap: &mut Heap, scope: &'s HandleScope<'_>, text: &str) -> Handle<'s, DenseString> {
    DenseString::from_utf8(heap, scope, text)
}

#[test]
fn minor_moves_rooted_survivors_and_follows_weak_refs() {
    let vm = test_vm();
    let mut thread = vm.attach();

    thread.handle_scope(|vm, heap, _, scope| {
        let value = string(heap, &scope, "survivor");
        let before = value.as_tagged(heap).raw();
        assert!(vm.heap().is_young(before), "the survivor starts young");
        let weak = WeakHandle::new(vm, value.as_tagged(heap));

        heap.collect_minor();

        let after = value.as_tagged(heap).raw();
        assert_ne!(after, before, "a minor cycle evacuates young survivors");
        assert!(after.is_strong_ptr());
        assert!(heap_tests::contains(vm.heap(), after.raw_addr()));
        assert_eq!(
            weak.as_tagged(heap).unwrap().raw_addr(),
            after.raw_addr(),
            "the weak cell follows the evacuated object"
        );
        assert!(heap_tests::matches_ascii(
            value.as_tagged(heap).data(heap),
            b"survivor"
        ));
    });
}

#[test]
fn write_barrier_keeps_old_to_young_target_alive() {
    let vm = test_vm();
    let mut thread = vm.attach();

    thread.handle_scope(|vm, heap, state, scope| {
        let holder: Handle<FixedArray> =
            heap.allocate_handle::<FixedArray>(scope.stage(&[Smi::new(0).into_tagged()]), &scope);

        // promote the holder into the old generation
        heap.collect_minor();
        assert!(!vm.heap().is_young(holder.as_tagged(heap).raw()));

        // the young target is reachable only through the old holder's slot
        let weak = state.handle_scope(|inner| {
            let young = string(heap, &inner, "young-target");
            let weak = WeakHandle::new(vm, young.as_tagged(heap));
            holder
                .as_tagged(heap)
                .set(heap, 0, young.as_tagged(heap).erase());
            weak
        });

        heap.collect_minor();

        assert!(
            weak.as_tagged(heap).is_some(),
            "the write barrier must retain the young target"
        );
        let value = holder.as_tagged(heap).at(heap, 0);
        assert!(value.raw().is_strong_ptr());
        let young = value
            .get_as::<DenseString>(heap)
            .expect("the slot holds the young string");
        assert!(heap_tests::matches_ascii(young.data(heap), b"young-target"));
    });
}

#[test]
fn weak_young_refs_settle_after_minor() {
    let vm = test_vm();
    let mut thread = vm.attach();

    thread.handle_scope(|vm, heap, state, scope| {
        let live = string(heap, &scope, "live");
        let weak_live = WeakHandle::new(vm, live.as_tagged(heap));
        let weak_dead = state.handle_scope(|inner| {
            let dead = string(heap, &inner, "dead");
            WeakHandle::new(vm, dead.as_tagged(heap))
        });

        heap.collect_minor();

        assert!(weak_live.as_tagged(heap).is_some());
        assert!(weak_dead.as_tagged(heap).is_none());
    });
}

#[test]
fn atomic_handle_follows_minor_relocation() {
    let vm = test_vm();
    let mut thread = vm.attach();
    let handle = thread.handle_scope(|vm, heap, _, scope| {
        let value = string(heap, &scope, "atomic-survivor");
        assert!(vm.heap().is_young(value.as_tagged(heap).raw()));
        AtomicHandle::new(vm, value.as_tagged(heap))
    });

    thread.heap().collect_minor();

    let heap = thread.heap();
    let value = handle.as_tagged(heap);
    assert!(value.raw().is_strong_ptr());
    assert!(heap_tests::contains(vm.heap(), value.raw_addr()));
    assert!(heap_tests::matches_ascii(
        value.data(heap),
        b"atomic-survivor"
    ));
}

#[test]
fn allocation_continues_across_external_cycles() {
    let vm = test_vm();
    let running = Arc::new(AtomicBool::new(true));
    let allocations = Arc::new(AtomicUsize::new(0));

    let mut threads = Vec::new();
    for _ in 0..2 {
        let vm = vm.clone();
        let running = Arc::clone(&running);
        let allocations = Arc::clone(&allocations);
        threads.push(std::thread::spawn(move || {
            let mut thread = vm.attach();
            while running.load(Ordering::Relaxed) {
                thread.handle_scope(|_, heap, _, scope| {
                    for _ in 0..16 {
                        let _ =
                            heap.allocate::<FixedArray>(scope.stage(&[Smi::new(0).into_tagged()]));
                    }
                });
                allocations.fetch_add(1, Ordering::Relaxed);
            }
        }));
    }

    for _ in 0..25 {
        heap_tests::collect(vm.heap());
        std::thread::sleep(Duration::from_millis(1));
    }
    running.store(false, Ordering::Relaxed);
    for thread in threads {
        thread.join().unwrap();
    }

    assert!(allocations.load(Ordering::Relaxed) > 0);
}
