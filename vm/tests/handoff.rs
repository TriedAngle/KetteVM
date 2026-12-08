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
use vm::{DefaultInterpreter, Runtime, Thread, VM, VmCore};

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

/// Jonas's exact shape, end to end with the language front end:
///
///   T1 { exec(some ts code returning a reference); pass to T2 }
///   T2 { myobj.x = received }
///
/// T1 and T2 are Rust threads, `exec` is `Thread::eval::<JavascriptCompiler>`
/// (the same construction `kettevm`'s main uses).  The handoff is the
/// no-GC-window protocol: after T1's eval returns, T1 performs no
/// GC-triggering work until T2 has re-rooted; every blocking wait of an
/// attached thread runs inside `Heap::enter_syscall`.
#[test]
fn ts_object_crosses_threads_into_a_property_store() {
    use vm::{JSRuntime, JavascriptCompiler};

    let vm = Arc::new(
        VM::new::<MarkSweep, DefaultInterpreter>(MarkSweepConfig::default())
            .unwrap()
            .add::<VmCore>()
            .unwrap()
            .add::<JSRuntime>()
            .unwrap(),
    );

    let (word_tx, word_rx) = mpsc::channel::<vm::Value>();
    let (release_tx, release_rx) = mpsc::channel::<()>();

    // ── T1: exec ts code returning a reference; pass it on ──
    let t1_vm = vm.clone();
    let t1 = std::thread::spawn(move || {
        let mut t1 = t1_vm.attach();
        let value: vm::Value = t1
            .eval::<JavascriptCompiler>("(function () { return { y: 41 }; })()")
            .expect("ts code ran");
        assert!(!value.is_smi(), "the ts code returned a reference");
        // FLIGHT: no allocation, no collection on this thread from here
        // until T2 signals; the raw word rides the channel.
        t1.heap().enter_syscall(|| {
            word_tx.send(value).unwrap();
            release_rx.recv().unwrap(); // host wait: blocked-marked
        });
    });

    // ── T2: myobj.x = received ──
    let t2_vm = vm.clone();
    let t2 = std::thread::spawn(move || {
        let mut t2 = t2_vm.attach();
        let word: vm::Value = t2.heap().enter_syscall(|| word_rx.recv().unwrap());

        let got = t2.handle_scope(|t2, scope| {
            // re-root the received word FIRST (T2 is executing; no GC
            // can run between the recv and this root)
            let received: vm::Handle<vm::Value> =
                scope.handle(unsafe { vm::Tagged::from_value_unchecked(word) });

            // myobj — T2's own object
            let myobj: vm::Value = t2
                .eval::<JavascriptCompiler>("(function () { return { x: 0 }; })()")
                .expect("myobj built");
            let myobj: vm::Handle<vm::Value> =
                scope.handle(unsafe { vm::Tagged::from_value_unchecked(myobj) });

            // the store: a ts function applied to both — the language
            // path for `myobj.x = received`, returning o.x.y for the check
            let store: vm::Value = t2
                .eval::<JavascriptCompiler>(
                    "(function () { return function (o, v) { o.x = v; return o.x.y; }; })()",
                )
                .expect("store compiled");
            assert!(!store.is_smi(), "the store must be the function object");
            let store: vm::Handle<vm::Object> = scope.handle(
                unsafe { vm::Tagged::<vm::Object>::from_value_unchecked(store) },
            );

            // the args window is [this, params...] — the JS call
            // convention; a sloppy-mode bare call passes undefined,
            // which the callee coerces to globalThis.
            let this_ = {
                let heap = &mut *t2.heap();
                heap.known().undefined.get(heap).raw()
            };
            let args = [
                this_,
                myobj.as_tagged(&*t2.heap()).raw(),
                received.as_tagged(&*t2.heap()).raw(),
            ];
            let result = t2
                .execute(store, &args, JSRuntime::ID)
                .expect("myobj.x = received ran");
            vm::Smi::decode(result).map(|s| s.value())
        });
        assert_eq!(got, Some(41), "myobj.x.y must read through to T1's object");
        release_tx.send(()).unwrap();
    });

    t1.join().unwrap();
    t2.join().unwrap();
}
