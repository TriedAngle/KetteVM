//! The extension API: choosing an interpreter and plugging in a language
//! runtime.

use crate::{
    EdgeVisitable, Handle, HandleSlice, Heap, Object, Realm, Result, SetupError, Tagged,
    ThreadState, VM, Value,
};
use core::any::Any;

/// The interpreter entry: [[Call]]/[[Construct]] on a bytecode callable.
/// Stored as a plain fn pointer in `SharedVM` (set once from the
/// `I: Interpreter` type parameter) so core re-entry points —
/// `Thread::execute`, `HostCtx::enter` — pay one indirect call,
/// never per opcode.
pub type EntryFn = for<'a, 'v, 's, 'c, 'r, 'n, 't> fn(
    vm: &'v VM,
    runtime: &'t dyn ErasedRuntimeState,
    heap: &'a mut Heap,
    state: &'s ThreadState,
    callable: Handle<'c, Object>,
    args: HandleSlice<'r>,
    new_target: Option<Handle<'n, Value>>,
) -> Result<Tagged<'a, Value>>;

/// Re-enter the interpreter loop at `ThreadState::resume_pc` on the
/// already-live frame: used when a parked task is resumed.
pub type ResumeFn =
    for<'a> fn(vm: &'a VM, heap: &'a mut Heap, state: &'a ThreadState) -> Result<Tagged<'a, Value>>;

pub trait Interpreter {
    const EXECUTE: EntryFn;
    /// Re-enter a parked task on its live frame.
    const RESUME: ResumeFn;
}

/// Index of an installed runtime in the VM's runtime list. Every callable
/// records the runtime its bytecode belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct RuntimeId(pub u16);

/// A language runtime contributing native functions and globals to a VM
/// (installed once by `VM::add`, before any code runs). The runtime type is
/// its own per-VM state: it is rooted for the GC and fetched back by native
/// functions via `HostCtx::runtime`.
pub trait Runtime: EdgeVisitable + Default + Send + Sync + Any + 'static {
    /// This runtime's slot: runtimes are installed in id order, so the id is
    /// a direct index into the VM's runtime list.
    const ID: RuntimeId;

    fn setup(vm: &mut VM, state: &mut Self) -> Result<(), SetupError>;

    /// Per-language realm roots, when this runtime has its own realm.
    fn realm(&self) -> Option<&Realm> {
        None
    }
}

/// Number of runtime slots. Runtime ids are dense indices into this table;
/// a runtime that is not installed leaves its slot empty.
pub const RUNTIME_SLOTS: usize = 8;

pub trait ErasedRuntimeState: EdgeVisitable + Send + Sync {
    fn as_any(&self) -> &dyn Any;
    fn realm(&self) -> Option<&Realm>;
}

impl<T: Runtime> ErasedRuntimeState for T {
    fn as_any(&self) -> &dyn Any {
        self
    }

    #[inline(always)]
    fn realm(&self) -> Option<&Realm> {
        Runtime::realm(self)
    }
}
