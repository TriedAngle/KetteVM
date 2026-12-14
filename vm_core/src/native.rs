use crate::{
    Args, BaseObject, Dynamic, ErasedRuntimeState, Errors, Handle, HandleScope, HandleSlice, Heap,
    Realm, Result, ThreadState, Thrown, VM, Value, VmError, api::Runtime,
};

/// Return `Err(Thrown)` after materializing `err`.
#[macro_export]
macro_rules! bail {
    ($ctx:expr, $err:expr) => {
        return Err($ctx.throw($err))
    };
    ($heap:expr, $state:expr, $err:expr) => {
        return Err($crate::Errors::throw($heap, $state, $err))
    };
    ($heap:expr, $state:expr, $err:expr, $arg:expr) => {
        return Err($crate::Errors::throw_with($heap, $state, $err, $arg))
    };
}

// -- native calling convention --

pub struct HostCtx<'a> {
    pub vm: &'a VM,
    /// The runtime whose code is executing: the frame's runtime, or
    /// `VmCore` when the call did not come from a front end's frame.
    pub runtime: &'a dyn ErasedRuntimeState,
    pub heap: &'a mut Heap,
    pub state: &'a ThreadState,
}

impl<'a> HostCtx<'a> {
    pub fn new(
        vm: &'a VM,
        runtime: &'a dyn ErasedRuntimeState,
        heap: &'a mut Heap,
        state: &'a ThreadState,
    ) -> Self {
        Self {
            vm,
            runtime,
            heap,
            state,
        }
    }

    /// The state runtime `R` stored during `VM::add`.
    ///
    /// A VM stores exactly one state per runtime, so the installed state is
    /// authoritative regardless of which frame happened to call the native
    /// (shared built-ins are reached from more than one language).
    #[inline(always)]
    pub fn runtime<R: Runtime>(&self) -> &'a R {
        self.vm.runtime::<R>()
    }

    /// The executing realm, when the current runtime owns one.
    #[inline(always)]
    pub fn realm(&self) -> Option<&'a Realm> {
        self.runtime.realm()
    }

    /// Materialize `err` as the pending exception on this thread.
    #[cold]
    #[inline(never)]
    pub fn throw(&mut self, err: VmError) -> Thrown {
        Errors::throw(self.heap, self.state, err)
    }

    /// Materialize `err` with one `%` argument as the pending exception.
    #[cold]
    #[inline(never)]
    pub fn throw_with(&mut self, err: VmError, arg: &str) -> Thrown {
        Errors::throw_with(self.heap, self.state, err, arg)
    }

    /// Root a handle scope and hand the closure the context parts at their
    /// real (heap) lifetime, so values produced inside are `Tagged<'a>`.
    #[inline(always)]
    pub fn handle_scope<R>(
        self,
        f: impl FnOnce(&'a VM, &'a mut Heap, &'a ThreadState, HandleScope<'_>) -> R,
    ) -> R {
        let scope = self.state.scope();
        let HostCtx {
            vm, heap, state, ..
        } = self;
        f(vm, heap, state, scope)
    }

    /// Invoke `callable` ([[Call]]) when `new_target` is `None`, or
    /// [[Construct]] with `new.target` = that handle when `Some`
    /// (ES 9.2.2). The callable is a rooted handle; the result is anchored to
    /// the `heap` borrow and `heap` stays usable. `args` is a call window:
    /// element 0 is the receiver, the rest are the arguments.
    pub fn enter<'h, 'r>(
        vm: &'h VM,
        runtime: &'h dyn ErasedRuntimeState,
        heap: &'h mut Heap,
        state: &'h ThreadState,
        callable: Handle<'_, Dynamic>,
        args: HandleSlice<'r>,
        new_target: Option<Handle<'_, Dynamic>>,
    ) -> Result<Value<'h>> {
        let scope = state.scope();
        let Some(callable) = scope.cast::<BaseObject>(heap, callable.get(heap)) else {
            bail!(heap, state, VmError::NotCallable);
        };
        let new_target = match new_target {
            None => None,
            Some(nt) => {
                let nt = nt.get(heap);
                if !nt.is_strong_ptr() {
                    bail!(heap, state, VmError::NewTargetNotObject);
                }
                Some(scope.handle(nt))
            }
        };
        let is_bound = callable.get(heap).map(heap).kind().is_bound();
        if is_bound {
            let forwarded: Vec<Handle<'_, Dynamic>> = (1..args.len())
                .filter_map(|index| args.get(index))
                .collect();
            return Self::enter_bound(
                vm,
                runtime,
                heap,
                state,
                callable.erase(),
                &forwarded,
                new_target,
            );
        }
        vm.execute(runtime, heap, state, callable, args, new_target)
    }

    pub fn enter_bound<'h>(
        vm: &'h VM,
        runtime: &'h dyn ErasedRuntimeState,
        heap: &'h mut Heap,
        state: &'h ThreadState,
        bound: Handle<'_, Dynamic>,
        args: &[Handle<'_, Dynamic>],
        new_target: Option<Handle<'_, Dynamic>>,
    ) -> Result<Value<'h>> {
        state.handle_scope(|scope| {
            let Some(function) = bound.get(heap).get_as::<BaseObject>(heap) else {
                bail!(heap, state, VmError::NotCallable);
            };
            let slots = function.slots(heap);
            let target = scope.handle(slots.at(heap, 0));
            let bound_this = scope.handle(slots.at(heap, 1));
            let bound_args = scope.handle(slots.at(heap, 2));
            let mut combined: Vec<Handle<'_, Dynamic>> = Vec::new();
            if let Some(arguments) = bound_args.get(heap).get_as::<BaseObject>(heap) {
                for index in 0..arguments.length() {
                    if let Some(argument) = arguments.element_value(heap, index) {
                        combined.push(scope.handle(argument));
                    }
                }
            }
            for arg in args {
                combined.push(scope.handle(arg.get(heap)));
            }
            match new_target {
                None => {
                    combined.insert(0, bound_this);
                    let staged =
                        scope.stage(&combined.iter().map(|arg| arg.get(heap)).collect::<Vec<_>>());
                    Self::enter(vm, runtime, heap, state, target, staged, None)
                }
                Some(new_target) => {
                    let new_target = scope.handle(if new_target.get(heap) == bound.get(heap) {
                        target.get(heap)
                    } else {
                        new_target.get(heap)
                    });
                    BaseObject::construct_forward(vm, heap, state, target, &combined, new_target)
                }
            }
        })
    }
}

/// Values a call supplies beyond its argument list.
#[derive(Copy, Clone)]
pub struct CallInfo<'a> {
    pub callee: Option<Handle<'a, Dynamic>>,
    pub receiver: Handle<'a, Dynamic>,
    pub new_target: Option<Handle<'a, Dynamic>>,
}

impl<'a> CallInfo<'a> {
    #[inline(always)]
    pub fn new(
        callee: Option<Handle<'a, Dynamic>>,
        receiver: Handle<'a, Dynamic>,
        new_target: Option<Handle<'a, Dynamic>>,
    ) -> Self {
        Self {
            callee,
            receiver,
            new_target,
        }
    }
}

pub type NativeFn = for<'h, 'i> fn(HostCtx<'h>, CallInfo<'i>, Args) -> Result<Value<'h>>;

#[derive(Debug, Default, Copy, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct NativeIndex(pub usize);

impl From<NativeIndex> for u32 {
    fn from(index: NativeIndex) -> Self {
        index.0 as u32
    }
}

/// A native function pointer with bit 0 tagging the leaf flag. The table
/// stays dense (one word per entry); the pointer is still resolved through
/// a validated index, never stored in bytecode or a callable object.
#[derive(Clone, Copy)]
#[repr(transparent)]
struct NativeEntry(usize);

impl NativeEntry {
    const LEAF: usize = 1;

    #[inline]
    fn new(f: NativeFn, leaf: bool) -> Self {
        let ptr = f as usize;
        assert_eq!(
            ptr & Self::LEAF,
            0,
            "native function pointer must be 2-byte aligned"
        );
        Self(ptr | usize::from(leaf))
    }

    #[inline]
    fn decode(self) -> (NativeFn, bool) {
        // Safety: only `insert_with` writes this word, always from a
        // `NativeFn`; the low bit is the leaf tag, not part of the address.
        let f = unsafe { core::mem::transmute(self.0 & !Self::LEAF) };
        (f, self.0 & Self::LEAF != 0)
    }
}

const _: () = assert!(core::mem::size_of::<NativeEntry>() == core::mem::size_of::<usize>());

pub struct NativeRegistry {
    entries: Vec<NativeEntry>,
}

impl NativeRegistry {
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    pub fn insert(&mut self, f: NativeFn) -> NativeIndex {
        self.insert_with(f, false)
    }

    pub fn insert_leaf(&mut self, f: NativeFn) -> NativeIndex {
        self.insert_with(f, true)
    }

    fn insert_with(&mut self, f: NativeFn, leaf: bool) -> NativeIndex {
        let index = NativeIndex(self.entries.len());
        self.entries.push(NativeEntry::new(f, leaf));
        index
    }

    pub fn get(&self, index: NativeIndex) -> Option<NativeFn> {
        self.entries.get(index.0).map(|entry| entry.decode().0)
    }

    pub fn entry(&self, index: NativeIndex) -> Option<(NativeFn, bool)> {
        self.entries.get(index.0).map(|entry| entry.decode())
    }
}

impl Default for NativeRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// The current (calling) frame's context: `CallNative` runs in place, so
/// the interpreter's cache still holds the frame executing the call.
pub fn frame_context_value<'h>(state: &ThreadState, heap: &'h Heap) -> Option<Value<'h>> {
    state
        .is_frame_active()
        .then(|| state.stack.context(heap, state.frame_base()).erase())
}
