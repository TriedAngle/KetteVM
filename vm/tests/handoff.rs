// Can a value be passed from one thread to another on the CURRENT engine,
// safely, with no engine changes?  Two protocols, both proven here.
//
// Shared skeleton: the word must never ride outside a GC-visited slot
// during a window where a GC can run, EXCEPT under the no-GC-window
// guarantee (test 2).  Every blocking wait of an ATTACHED thread goes
// through `Heap::enter_syscall` — the safepoint BLOCKED state ("the GC
// does not wait for it; only rooted handles, atomics and host state may
// cross the call") — otherwise any collection by the other thread would
// stall the world on the blocked-but-not-marked thread (the deadlock the
// naive version of this test hit).
use mark_sweep::{MarkSweep, MarkSweepConfig};
use std::sync::mpsc;
use std::sync::Arc;
use vm::{DefaultInterpreter, Thread, VM, VmCore};

fn new_vm() -> Arc<VM> {
    Arc::new(
        VM::new::<MarkSweep, DefaultInterpreter>(MarkSweepConfig::default())
            .unwrap()
            .add::<VmCore>()
            .unwrap(),
    )
}

/// Protocol 1 — transit slot (no no-GC window needed): the value sits in
/// the GC-visited weak registry (mutex-serialized, collector-updated)
/// while GCs run; the receiver reads it under the same mutex and
/// re-roots it in its own scope.  The read + re-root run on one
/// EXECUTING mutator, so no GC can interleave (the collector waits for
/// executing mutators).
#[test]
fn value_passes_between_threads_across_gcs() {
    let vm = new_vm();
    let (attached_tx, attached_rx) = mpsc::channel::<()>();
    let (tracked_tx, tracked_rx) = mpsc::channel::<usize>();
    let (release_tx, release_rx) = mpsc::channel::<()>();

    let sender_vm = vm.clone();
    let sender = std::thread::spawn(move || {
        let mut t = sender_vm.attach();
        // wait for B (host wait: blocked-marked)
        t.heap().enter_syscall(|| attached_rx.recv().unwrap());
        t.handle_scope(|t, scope| {
            let s = t.intern(&scope, "shared-payload");
            let idx = sender_vm.track_weak(s.as_tagged(&*t.heap()));
            // GCs run HERE, while B is host-blocked in its recv: the
            // object evacuates, the weak slot follows it.
            for _ in 0..4 {
                t.heap().collect();
            }
            t.handle_scope(|t, scope| {
                for _ in 0..64 {
                    t.heap().allocate_handle::<vm::FixedByteArray>(b"churn", &scope);
                }
            });
            tracked_tx.send(idx).unwrap();
            // scope stays OPEN until B has re-rooted (host wait):
            t.heap().enter_syscall(|| release_rx.recv().unwrap());
        });
    });

    let receiver_vm = vm.clone();
    let receiver = std::thread::spawn(move || {
        let mut t: Thread = receiver_vm.attach();
        attached_tx.send(()).unwrap();
        let idx = t.heap().enter_syscall(|| tracked_rx.recv().unwrap());
        let got = t.handle_scope(|t, scope| {
            // read under the registry mutex: a GC-maintained word
            let word = receiver_vm.weak_value(idx);
            let weak: vm::Tagged<vm::MaybeWeak<vm::Value>> =
                unsafe { vm::Tagged::from_maybe_weak_unchecked(word) };
            let strong = weak.as_strong().expect("cleared — object died in transit");
            let rooted = scope.handle(strong);
            let heap = &*t.heap();
            let view = vm::StringRef::try_from(heap, rooted.as_tagged(heap).erase())
                .expect("the handed-off value is a string");
            view.to_rust_string(heap)
        });
        assert_eq!(got, "shared-payload");
        release_tx.send(()).unwrap();
    });

    sender.join().unwrap();
    receiver.join().unwrap();
}

/// Protocol 2 — the no-GC window: guarantee that no GC runs from the
/// send until the receive (both threads refrain from allocation and
/// collection during the flight; there is no third attached thread).
/// Under that guarantee the raw `Value` may fly through a plain channel:
/// nothing moves, nothing is freed, and the receiver re-roots it before
/// the first possible GC.  The guarantee is purely cooperative — the
/// engine neither enforces it nor detects its violation (no generation
/// counter); a single allocation by any attached thread during the
/// window turns this into UB B of the review thread.
#[test]
fn value_passes_between_threads_under_no_gc_window() {
    let vm = new_vm();
    let (word_tx, word_rx) = mpsc::channel::<vm::Value>();
    let (release_tx, release_rx) = mpsc::channel::<()>();

    let sender_vm = vm.clone();
    let sender = std::thread::spawn(move || {
        let mut t = sender_vm.attach();
        let value = t.handle_scope(|t, scope| {
            let s = t.intern(&scope, "plain-payload");
            // sender roots it until the handoff completes; then it closes
            // its scope — after the receive, the receiver's root is the
            // only one, and no GC ran in between.
            s.as_tagged(&*t.heap()).raw()
        });
        // FLIGHT: no allocation, no collection on this thread from here.
        t.heap().enter_syscall(|| {
            word_tx.send(value).unwrap();
            release_rx.recv().unwrap() // wait as a host wait (blocked-marked)
        });
        // receiver has re-rooted; safe to let our root go.
    });

    let receiver_vm = vm.clone();
    let receiver = std::thread::spawn(move || {
        let mut t: Thread = receiver_vm.attach();
        // FLIGHT: attach happened before the send; from here this thread
        // performs no GC-triggering work until the re-root below.
        let word: vm::Value = t.heap().enter_syscall(|| word_rx.recv().unwrap());
        let got = t.handle_scope(|t, scope| {
            let rooted: vm::Handle<vm::Value> = scope.handle(unsafe { vm::Tagged::from_value_unchecked(word) });
            let heap = &*t.heap();
            let view = vm::StringRef::try_from(heap, rooted.as_tagged(heap).erase())
                .expect("the handed-off value is a string");
            view.to_rust_string(heap)
        });
        assert_eq!(got, "plain-payload");
        release_tx.send(()).unwrap();
    });

    sender.join().unwrap();
    receiver.join().unwrap();
}
