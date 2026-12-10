// Issue #94: AtomicHandle — a unique, scope-free, permanently-rooted
// atomic slot.  Send + Sync: the handle itself crosses threads, the
// slot's word is atomic on both the mutator and the collector side
// (Visitor::visit_atomic), and dropping the handle releases the root.
use mark_sweep::{MarkSweep, MarkSweepConfig};
use std::sync::Arc;
use std::sync::mpsc;
use vm::{AtomicHandle, DefaultInterpreter, Tagged, Thread, VM, VmCore};

fn new_vm() -> Arc<VM> {
    Arc::new(
        VM::new::<MarkSweep, DefaultInterpreter>(MarkSweepConfig::default())
            .unwrap()
            .add::<VmCore>()
            .unwrap(),
    )
}

/// THE shape of #94: T1 roots a value, ships the HANDLE (not the word)
/// to T2, and may then go away entirely — no scope, no ThreadState, no
/// thread keeps the object alive except the handle.  GCs run during the
/// flight (the registry follows the evacuations); T2 reads the value
/// through the handle and verifies the content.
#[test]
fn atomic_handle_crosses_threads_and_survives_gcs() {
    let vm = new_vm();
    let (tx, rx) = mpsc::channel::<AtomicHandle<vm::Value>>();

    let sender_vm = vm.clone();
    std::thread::scope(|s| {
        s.spawn(move || {
            let mut t: Thread = sender_vm.attach();
            // an AtomicHandle escapes the handle_scope closure — a plain
            // Handle<'s, _> could not: the scope's lifetime dies with the
            // closure, the handle does not.
            let h: AtomicHandle<vm::Value> = t.handle_scope(|t, scope| {
                let s = t.intern(&scope, "atomic-payload");
                AtomicHandle::new(&sender_vm, s.as_tagged(&*t.heap())).erase()
            });
            // the scope is closed; the handle is the only root now.
            tx.send(h).unwrap();
        });
        // T1's thread and scope are gone; the object lives on the
        // registry root alone.  GCs run while the handle is in flight:
        let mut churner: Thread = vm.attach();
        for _ in 0..4 {
            churner.heap().collect();
        }
        churner.handle_scope(|t, scope| {
            for _ in 0..64 {
                t.heap()
                    .allocate_handle::<vm::FixedByteArray>(b"churn", &scope);
            }
        });
        drop(churner);

        let receiver_vm = vm.clone();
        s.spawn(move || {
            let mut t: Thread = receiver_vm.attach();
            let h: AtomicHandle<vm::Value> = t.heap().enter_syscall(|| rx.recv().unwrap());
            let got = t.handle_scope(|t, _scope| {
                let heap = &*t.heap();
                let view = vm::StringRef::try_from(heap, h.as_tagged(heap).erase())
                    .expect("the handed-off value is a string");
                view.to_rust_string(heap)
            });
            assert_eq!(got, "atomic-payload");
            // more GCs after the receive: the handle still follows
            t.heap().collect();
            let got2 = t.handle_scope(|t, _scope| {
                let heap = &*t.heap();
                vm::StringRef::try_from(heap, h.as_tagged(heap).erase())
                    .expect("still a string")
                    .to_rust_string(heap)
            });
            assert_eq!(got2, "atomic-payload");
        });
    });
}

/// Drop releases the root: track the same object weakly, drop the
/// AtomicHandle, collect — the weak slot must clear.
#[test]
fn atomic_handle_drop_releases_the_root() {
    let vm = VM::new::<MarkSweep, DefaultInterpreter>(MarkSweepConfig::default())
        .unwrap()
        .add::<VmCore>()
        .unwrap();
    let mut t = vm.attach();

    let idx = t.handle_scope(|t, scope| {
        // NOT interned: the interner is a permanent root and would keep
        // the object alive whatever we do here.
        let obj = t
            .heap()
            .allocate_handle::<vm::FixedByteArray>(b"doomed", &scope);
        let idx = vm.track_weak(obj.as_tagged(&*t.heap()));
        let h = AtomicHandle::new(&vm, obj.as_tagged(&*t.heap()));
        // the scope's root goes away with the scope; only the handle
        // keeps the object alive now.
        drop(h);
        idx
    });
    for _ in 0..2 {
        t.heap().collect();
    }
    let word = vm.weak_value(idx);
    let weak: Tagged<vm::MaybeWeak<vm::Value>> =
        unsafe { vm::Tagged::from_maybe_weak_unchecked(word) };
    assert!(
        weak.is_cleared(),
        "the object must be collected once the AtomicHandle dropped"
    );
}

/// Sync: two attached threads read the same handle concurrently and
/// see the same live object.
#[test]
fn atomic_handle_is_sync() {
    let vm = new_vm();
    let h = vm.attach().handle_scope(|t, scope| {
        let s = t.intern(&scope, "synced");
        AtomicHandle::new(&vm, s.as_tagged(&*t.heap())).erase()
    });
    let vm2 = vm.clone();
    std::thread::scope(|s| {
        for _ in 0..2 {
            let h = &h;
            let vm = &vm2;
            s.spawn(move || {
                let mut t = vm.attach();
                t.handle_scope(|t, _scope| {
                    let heap = &*t.heap();
                    let word = h.raw(heap);
                    assert!(!word.is_smi());
                    assert_eq!(word.to_bits(), h.raw(heap).to_bits());
                    let view = vm::StringRef::try_from(heap, h.as_tagged(heap).erase())
                        .expect("still a string");
                    assert_eq!(view.to_rust_string(heap), "synced");
                });
            });
        }
    });
}
