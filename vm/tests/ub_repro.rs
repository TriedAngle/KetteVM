// E2E reproductions of the PR #92 review-thread UBs, WITHOUT Miri: the stale
// accesses are expected to return WRONG data (use-after-free at the object
// level); the assertions demand the correct values, so each test FAILS on
// current master = the bug reproduced.
//
// Both tests drive fully SAFE public API surfaces end to end; the UB
// is the engine's, not the test's (the only unsafe in these files is
// inside the library).  Outside Miri the UB may be silent, so the
// whole file is cfg(miri).
//
// STATUS (see the PR comment for the full diagnostics): the engine's
// own handle-slot lifecycle is not currently Miri-clean — `VM::new`
// aborts under Stacked Borrows (write at handle.rs:252 against the
// retag at handle.rs:149/152) and scope teardown aborts under Tree
// Borrows (Box<[GcSlot]> deallocation after the same foreign write),
// nondeterministically per run.  These tests are staged to fire the
// moment that is fixed; the stale accesses they perform are
// analytically established in the review thread.
//
// Tree-Borrows detail: a COLD (never-read-through) stale pointer
// stays in Reserved state, which tolerates the from-space reuse; the
// first test pre-touches the object while it is still sound so the
// reuse's foreign writes then disable the tag.


use bytecode::{FnBuilder, Program};
use mark_sweep::{MarkSweep, MarkSweepConfig};
use vm::{DefaultInterpreter, FixedByteArray, Handle, HandleScope, Runtime, Smi, Thread, ThreadState, VM, Value, VmCore};

fn test_vm() -> Thread {
    VM::new::<MarkSweep, DefaultInterpreter>(MarkSweepConfig::default())
        .unwrap()
        .attach()
}

/// UB A — a `'static` handle survives deregistration.
///
/// `Handle<'scope>` binds to a borrow of `ThreadState` (aliveness),
/// but GC-rooting binds to registration in `ThreadRegistry::states`.
/// `Arc::leak` is safe and hands out `&'static ThreadState`; a handle
/// rooted through the leaked state's scope is `Handle<'static, _>`;
/// `remove_thread_state` unregisters it (plain map removal, waits for
/// nothing), and every collection afterwards skips its slot.  The
/// word goes stale; `as_tagged` + `as_ref` (both safe) then read
/// through the evacuated-from address.
#[test]
fn ub_static_handle_survives_deregistration() {
    let vm = VM::new::<MarkSweep, DefaultInterpreter>(MarkSweepConfig::default()).unwrap();
    let mut thread = vm.attach();
    let id = thread.state().id();
    let arc = vm.thread_state(id).unwrap();
    let leaked: &'static ThreadState = &*Box::leak(Box::new(arc));

    // Root a heap object in the LEAKED state's scope: `scope()` on a
    // &'static ThreadState hands out a 'static scope, and the handle
    // legally escapes with it.
    let scope: &'static HandleScope<'static> = Box::leak(Box::new(leaked.scope()));
    let handle: Handle<'static, FixedByteArray> =
        thread.heap().allocate_handle::<FixedByteArray>(b"stale-payload", scope);

    // Activate the handle's tag (a first read) while everything is
    // still sound; a cold Reserved tag would tolerate the later reuse.
    thread.handle_scope(|t, _scope| {
        let heap: &vm::Heap = t.heap();
        let n = handle.as_tagged(heap).as_ref().len();
        eprintln!("pre-touch len (sound): {}", n);
    });

    // Deregister the state — public, safe, unforced.
    vm.remove_thread_state(id);

    // Collect: the object is unreachable from real roots, the leaked
    // slot is never visited or updated, and from-space is recycled —
    // the allocation storm's foreign writes land on the old address.
    // Everything up to and including the read happens in ONE scope:
    // the engine's handle-block teardown is a pre-existing
    // Tree-Borrows finding that would otherwise mask this access.
    thread.handle_scope(|t, scope| {
        for _ in 0..4 {
            t.heap().collect();
        }
        for _ in 0..64 {
            t.heap().allocate_handle::<FixedByteArray>(b"garbage-garbage-garbage", &scope);
        }
        let heap: &vm::Heap = t.heap();
        let tagged = handle.as_tagged(heap); // safe API
        assert_eq!(tagged.as_ref().len(), b"stale-payload".len()); // WRONG data = UAF
    });
}

/// UB B — a bare `Value` crosses a GC through the `execute` boundary.
///
/// `run_program`/`execute` hand out raw `Value`s (`.raw()` on return)
/// and launder-promote whatever raw `Value`s they are handed
/// (`Tagged::from_value_unchecked` on each arg, lib.rs:1077).  A
/// reference returned to the embedder is an unrooted Rust local: the
/// next GC evacuates its target, the word is never updated, and
/// feeding it back into the safe boundary dereferences the stale
/// address inside the engine.
#[test]
fn ub_raw_value_crosses_gc_through_execute() {
    let mut thread = test_vm();

    // OUT-half: a program returning a heap object as a raw `Value`.
    let mut f = FnBuilder::new(0);
    let c = f.constant(bytecode::Constant::Utf8String(Box::from(&b"payload"[..])));
    f.load_constant(c);
    f.ret();
    let f = f.finish(Default::default()).unwrap();
    let mut program = Program::new();
    program.add_function(f);
    let value: Value = thread.run_program(program, VmCore::ID).unwrap();
    assert!(!value.is_smi(), "the returned value must be a reference");

    // The GC: the embedder's `value` is an unrooted local.  Collect,
    // recycle the evacuated-from memory with an allocation storm, then
    // feed the stale raw `Value` back through the safe boundary — the
    // callee dereferences it resolving the property.  All inside ONE
    // scope (the engine's handle-block teardown is a pre-existing
    // Tree-Borrows finding that would otherwise mask this access).
    let mut g = FnBuilder::new(1);
    let name = g.constant(bytecode::Constant::String(Box::from(&b"length"[..])));
    let fb = g.new_feedback();
    let arg = g.param(0);
    g.load_named_property(arg, name, fb);
    g.ret();
    let g = g.finish(Default::default()).unwrap();
    let mut program2 = Program::new();
    program2.add_function(g);
    thread.handle_scope(|t, scope| {
        for _ in 0..4 {
            t.heap().collect();
        }
        for _ in 0..64 {
            t.heap().allocate_handle::<FixedByteArray>(b"garbage-garbage-garbage", &scope);
        }
        let closure = vm_core::materialize::Materialize::script(t, &scope, &program2, VmCore::ID);
        let result = t.execute(closure, &[value], VmCore::ID).unwrap(); // safe API
        // "payload".length must come back as 7; a stale read yields
        // something else (wrong object's memory or a corrupt header)
        let n = Smi::decode(result).map(|s| s.value()).unwrap_or(-1);
        assert_eq!(n, 7, "the stale Value read the wrong memory");
    });
}
