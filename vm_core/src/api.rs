//! The extension API: choosing an interpreter and plugging in a language
//! runtime.

use crate::{
    Dynamic, EdgeVisitable, Handle, HandleSlice, Heap, Object, Realm, Result, SetupError,
    ThreadState, VM, Value,
};
use bytecode::{FrontendError, Program, SourceInfo, SourceMode};
use core::any::Any;

pub type EntryFn = for<'h, 'v, 's, 'c, 'r, 'n, 't> fn(
    vm: &'v VM,
    runtime: &'t dyn ErasedRuntimeState,
    heap: &'h mut Heap,
    state: &'s ThreadState,
    callable: Handle<'c, Object>,
    args: HandleSlice<'r>,
    new_target: Option<Handle<'n, Dynamic>>,
) -> Result<Value<'h>>;

pub type ResumeFn =
    for<'h> fn(vm: &'h VM, heap: &'h mut Heap, state: &'h ThreadState) -> Result<Value<'h>>;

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

    /// Optional language name exposed to `KetteTools.eval` / `KetteTools.bytecode`
    /// (for example `"js"` or `"kette"`).
    const LANGUAGE: Option<&'static str> = None;

    fn setup(vm: &mut VM, state: &mut Self) -> Result<(), SetupError>;

    /// Per-language realm roots, when this runtime has its own realm.
    fn realm(&self) -> Option<&Realm> {
        None
    }

    /// Compile source code targeting this runtime, when it owns a front end.
    fn compile(
        &self,
        _source: &str,
        _mode: SourceMode,
        _source_info: SourceInfo,
    ) -> Option<core::result::Result<Program, FrontendError>> {
        None
    }

    /// Decode a runtime-specific slice range (e.g. Kette `Range`) into
    /// `(start, end, inclusive)` for keyed array slicing.
    fn range_bounds(&self, _heap: &Heap, _value: Value<'_>) -> Option<(i64, i64, bool)> {
        None
    }

    /// Well-known `@@toPrimitive` property key, when this runtime defines one.
    fn to_primitive_key<'h>(&self, _heap: &'h Heap) -> Option<Value<'h>> {
        None
    }

    /// Bind `this` for sloppy-mode non-object receivers on function entry.
    fn bind_this<'h>(
        &self,
        _vm: &'h VM,
        heap: &'h mut Heap,
        _state: &'h ThreadState,
        receiver: Handle<'_, Dynamic>,
    ) -> Result<Value<'h>> {
        Ok(receiver.get(heap))
    }
}

/// Number of runtime slots. Runtime ids are dense indices into this table;
/// a runtime that is not installed leaves its slot empty.
pub const RUNTIME_SLOTS: usize = 8;

pub trait ErasedRuntimeState: EdgeVisitable + Send + Sync {
    fn as_any(&self) -> &dyn Any;
    fn id(&self) -> RuntimeId;
    fn language(&self) -> Option<&'static str>;
    fn realm(&self) -> Option<&Realm>;
    fn compile(
        &self,
        source: &str,
        mode: SourceMode,
        source_info: SourceInfo,
    ) -> Option<core::result::Result<Program, FrontendError>>;
    fn range_bounds(&self, heap: &Heap, value: Value<'_>) -> Option<(i64, i64, bool)>;
    fn to_primitive_key<'h>(&self, heap: &'h Heap) -> Option<Value<'h>>;
    fn bind_this<'h>(
        &self,
        vm: &'h VM,
        heap: &'h mut Heap,
        state: &'h ThreadState,
        receiver: Handle<'_, Dynamic>,
    ) -> Result<Value<'h>>;
}

impl<T: Runtime> ErasedRuntimeState for T {
    fn as_any(&self) -> &dyn Any {
        self
    }

    #[inline(always)]
    fn id(&self) -> RuntimeId {
        T::ID
    }

    #[inline(always)]
    fn language(&self) -> Option<&'static str> {
        T::LANGUAGE
    }

    #[inline(always)]
    fn realm(&self) -> Option<&Realm> {
        Runtime::realm(self)
    }

    fn compile(
        &self,
        source: &str,
        mode: SourceMode,
        source_info: SourceInfo,
    ) -> Option<core::result::Result<Program, FrontendError>> {
        Runtime::compile(self, source, mode, source_info)
    }

    #[inline(always)]
    fn range_bounds(&self, heap: &Heap, value: Value<'_>) -> Option<(i64, i64, bool)> {
        Runtime::range_bounds(self, heap, value)
    }

    #[inline(always)]
    fn to_primitive_key<'h>(&self, heap: &'h Heap) -> Option<Value<'h>> {
        Runtime::to_primitive_key(self, heap)
    }

    fn bind_this<'h>(
        &self,
        vm: &'h VM,
        heap: &'h mut Heap,
        state: &'h ThreadState,
        receiver: Handle<'_, Dynamic>,
    ) -> Result<Value<'h>> {
        Runtime::bind_this(self, vm, heap, state, receiver)
    }
}
