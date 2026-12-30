use heap_tests::for_each_backend;
use vm::{DenseString, FixedArrayInit, HeapBackend, JSRuntime, Smi};

fn well_known_survive_cycles<B: HeapBackend>()
where
    B::Config: Default,
{
    let vm = heap_tests::vm_with_builtins::<B>(B::Config::default());
    let mut thread = vm.attach();
    for _ in 0..3 {
        thread.heap().collect();
    }

    let heap = thread.heap();
    let known = vm.known();
    let js_realm = &vm.runtime::<JSRuntime>().realm;
    let values = [
        known.map_map.get(heap).raw(),
        known.the_hole.get(heap).raw(),
        known.undefined.get(heap).raw(),
        known.null.get(heap).raw(),
        known.smi_map.get(heap).raw(),
        known.float_map.get(heap).raw(),
        known.array_map.get(heap).raw(),
        known.byte_array_map.get(heap).raw(),
        known.code_map.get(heap).raw(),
        known.dense_latin1_string_map.get(heap).raw(),
        known.dense_utf16_string_map.get(heap).raw(),
        js_realm.object_prototype.get(heap).raw(),
        js_realm.object_initial_map.get(heap).raw(),
        known.empty_fixed_array.get(heap).raw(),
        known.empty_context.get(heap).raw(),
        known.strings.length.get(heap).raw(),
        known.strings.prototype.get(heap).raw(),
    ];
    for value in values {
        assert!(value.is_strong_ptr());
        assert!(heap_tests::contains(
            vm.heap(),
            value.to_bits() & !vm::TAG_MASK
        ));
    }

    // the interner's strong entries keep well-known strings unique
    thread.handle_scope(|thread_vm, heap, _, scope| {
        let again = thread_vm.interner().intern_str(heap, &scope, "length");
        assert_eq!(
            // Interned names compare by word identity.
            again.get(heap).raw().to_bits(),
            known.strings.length.get(heap).raw().to_bits()
        );
    });
}

fn handles_survive_across_cycles<B: HeapBackend>()
where
    B::Config: Default,
{
    let vm = heap_tests::vm::<B>(B::Config::default());
    let mut thread = vm.attach();

    thread.handle_scope(|vm, heap, _, scope| {
        let string = DenseString::from_latin1(heap, &scope, b"survivor");
        let staged = scope.stage(&[Smi::new(42).into_value(), string.get(heap).erase()]);
        let array = heap.alloc_handle(&scope, FixedArrayInit::new(staged));

        heap.collect();
        heap.collect();

        // a full collection promotes (moves) young objects, so compare
        // survival, not addresses: the rooted handles must still resolve
        // to live strong pointers in the heap
        let string_raw = string.get(heap).raw();
        let array_raw = array.get(heap).raw();
        assert!(
            string_raw.is_strong_ptr() && heap_tests::contains(vm.heap(), string_raw.raw_addr())
        );
        assert!(array_raw.is_strong_ptr() && heap_tests::contains(vm.heap(), array_raw.raw_addr()));

        let array = array.get(heap);
        assert_eq!(Smi::decode(array.at(heap, 0).raw()).unwrap().value(), 42);
        assert_eq!(array.at(heap, 1).raw(), string_raw);
        let string = string.get(heap);
        assert!(heap_tests::matches_ascii(string.data(heap), b"survivor"));
    });
}

/// `Code` is a GC-managed object with its own map/kind: the collector must
/// resolve its variable-length layout and keep the inline instruction bytes
/// alive through a cycle.
fn code_objects_survive_cycles<B: HeapBackend>()
where
    B::Config: Default,
{
    let vm = heap_tests::vm::<B>(B::Config::default());
    let mut thread = vm.attach();

    thread.handle_scope(|vm, heap, _, scope| {
        let bytes = [1u8, 2, 3, 4, 5];
        let code = heap.alloc_handle(
            &scope,
            vm::CodeInit {
                runtime: heap_tests::runtime_id::<vm::VmCore>(vm),
                bytes: &bytes,
            },
        );

        heap.collect();

        let code = code.get(heap);
        assert_eq!(code.header.map(heap).kind(), vm::MapKind::NONE);
        assert!(code.header.map(heap).is_type::<vm::Code>());
        assert_eq!(code.len(), bytes.len());
        assert_eq!(code.as_slice(), &bytes);
    });
}

fn cycle_does_not_grow_heap<B: HeapBackend>()
where
    B::Config: Default,
{
    let vm = heap_tests::vm::<B>(B::Config::default());
    {
        let mut thread = vm.attach();
        thread.handle_scope(|_, heap, _, scope| {
            for _ in 0..8 {
                let _ = heap.alloc(FixedArrayInit::new(
                    scope.stage(&[Smi::new(0).into_value()]),
                ));
            }
        });
    }

    // no local attached: the global entry may run cycles from this thread
    let before = heap_tests::stats(vm.heap()).used;
    for _ in 0..5 {
        heap_tests::collect(vm.heap());
    }
    let after = heap_tests::stats(vm.heap()).used;
    assert!(
        after <= before,
        "used grew during no-op cycles: {before} -> {after}"
    );
}

fn gc_during_interpretation<B: HeapBackend>()
where
    B::Config: Default,
{
    // interpreting JavaScript needs the JS runtime's native functions;
    // this is not a gc-stress run
    let vm = heap_tests::vm_with_js::<B>(B::Config::default());
    let script = "\
        (function () { \
        var a = []; var s = 0; \
        for (var i = 0; i < 20000; i++) { a[i % 64] = { x: i, y: i + 1 }; s += i; } \
        return s; \
        })()";

    let mut workers = Vec::new();
    for _ in 0..2 {
        let vm2 = vm.clone();
        workers.push(std::thread::spawn(move || {
            let mut thread = vm2.attach();
            thread.eval_with::<vm::JSRuntime, _>(script, |_, heap, _, _, v| {
                v.get(heap).as_smi().expect("smi result").value()
            })
        }));
    }

    for _ in 0..25 {
        heap_tests::collect(vm.heap());
        std::thread::sleep(std::time::Duration::from_millis(2));
    }

    for worker in workers {
        assert_eq!(worker.join().unwrap().unwrap(), 199990000);
    }
}

for_each_backend!(
    well_known_survive_cycles,
    handles_survive_across_cycles,
    code_objects_survive_cycles,
    cycle_does_not_grow_heap,
    gc_during_interpretation,
);
