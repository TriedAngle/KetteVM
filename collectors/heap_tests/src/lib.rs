use vm::{
    DefaultInterpreter, GlobalHeap, HeapBackend, HeapStats, JSRuntime, Runtime, RuntimeId,
    StringData, VM, VmCore,
};

pub fn vm<B: HeapBackend>(config: B::Config) -> VM {
    VM::new::<B, DefaultInterpreter>(config)
        .expect("failed to create heap")
        .add::<VmCore>()
        .expect("vm core")
}

/// The VM plus the JS runtime's runtime-function table (interpreting JS
/// bytecode needs it), without GC stress.
pub fn vm_with_js<B: HeapBackend>(config: B::Config) -> VM {
    VM::new::<B, DefaultInterpreter>(config)
        .expect("failed to create heap")
        .add::<VmCore>()
        .expect("vm core")
        .add::<JSRuntime>()
        .expect("failed to create heap")
}

pub fn vm_with_builtins<B: HeapBackend>(config: B::Config) -> VM {
    let vm = VM::new::<B, DefaultInterpreter>(config)
        .expect("failed to create heap")
        .add::<VmCore>()
        .expect("vm core")
        .add::<JSRuntime>()
        .expect("failed to create heap");
    vm.arm_gc_stress();
    vm
}

pub fn collect(heap: &GlobalHeap) {
    heap.shared().force_collect();
}

pub fn contains(heap: &GlobalHeap, addr: u64) -> bool {
    heap.shared().contains(addr)
}

pub fn stats(heap: &GlobalHeap) -> HeapStats {
    heap.shared().stats()
}

pub fn runtime_id<R: Runtime>(vm: &VM) -> RuntimeId {
    debug_assert!(vm.has_runtime::<R>(), "runtime not added to this VM");
    R::ID
}

pub fn matches_ascii(data: StringData<'_>, bytes: &[u8]) -> bool {
    if data.len() != bytes.len() {
        return false;
    }
    match data {
        StringData::Latin1(b) => b == bytes,
        StringData::Utf16(u) => u.iter().zip(bytes).all(|(c, b)| *c == *b as u16),
    }
}

/// Instantiates each generic test function once per backend.
#[macro_export]
macro_rules! for_each_backend {
    ($($name:ident),* $(,)?) => {
        mod backend_dummy_heap {
            use super::*;
            $(
                #[test]
                fn $name() {
                    super::$name::<::dummy_heap::DummyHeap>();
                }
            )*
        }
        mod backend_mark_sweep {
            use super::*;
            $(
                #[test]
                fn $name() {
                    super::$name::<::mark_sweep::MarkSweep>();
                }
            )*
        }
    };
}
