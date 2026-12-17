use heap_tests::for_each_backend;
use vm::HeapBackend;

fn attach_reuses_native_state<B: HeapBackend>()
where
    B::Config: Default,
{
    let vm = heap_tests::vm::<B>(B::Config::default());
    let first_ptr = {
        let mut first = vm.attach();
        let (_, heap, state) = first.split();
        // The install-time main thread object is reused by later attaches.
        assert!(state.thread_object(heap).is_some());
        state as *const _ as usize
    };
    {
        let mut second = vm.attach();
        let (_, heap, state) = second.split();
        assert_eq!(state as *const _ as usize, first_ptr);
        assert!(state.thread_object(heap).is_some());
    }

    let vm2 = vm.clone();
    let has_object = std::thread::spawn(move || {
        let mut thread = vm2.attach();
        let (_, heap, state) = thread.split();
        state.thread_object(heap).is_some()
    })
    .join()
    .unwrap();
    assert!(!has_object);
}

fn simultaneous_double_attach_panics<B: HeapBackend>()
where
    B::Config: Default,
{
    let vm = heap_tests::vm::<B>(B::Config::default());
    let _first = vm.attach();
    let second = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| vm.attach()));
    assert!(
        second.is_err(),
        "second simultaneous attach on the same OS thread must panic"
    );
}

for_each_backend!(
    attach_reuses_native_state,
    simultaneous_double_attach_panics,
);
