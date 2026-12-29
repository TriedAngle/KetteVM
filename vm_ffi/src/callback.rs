use crate::{
    CValue, CValueFlags, CValueInit, CallPlan, ClosureEntry, EntryPtr, FfiError, FfiResult,
    FfiState, TypeInfo, TypeKind,
};
use core::cell::Cell;
use libffi::middle::Closure;
use std::ffi::c_void;
use vm_core::{
    CallTarget, Dynamic, ErasedRuntimeState, GcSlot, Handle, HandleScope, Heap, Object, RuntimeId,
    ThreadState, VM,
};

pub struct CallbackCtx {
    previous: *const CallbackCtx,
    vm: *const VM,
    runtime: &'static dyn ErasedRuntimeState,
    heap: *mut Heap,
    state: *const ThreadState,
    ffi: *const FfiState,
    in_syscall: bool,
}

thread_local! {
    static INNERMOST_CALL: Cell<*const CallbackCtx> = const { Cell::new(std::ptr::null()) };
}

impl CallbackCtx {
    pub fn new(
        vm: &VM,
        runtime: &dyn ErasedRuntimeState,
        heap: &mut Heap,
        state: &ThreadState,
        ffi: &FfiState,
        in_syscall: bool,
    ) -> Self {
        CallbackCtx {
            previous: std::ptr::null(),
            vm,
            // Safety: the VM owns its runtimes and outlives every call.
            runtime: unsafe {
                core::mem::transmute::<&dyn ErasedRuntimeState, &'static dyn ErasedRuntimeState>(
                    runtime,
                )
            },
            heap,
            state,
            ffi,
            in_syscall,
        }
    }

    pub fn enter(&mut self) {
        self.previous = INNERMOST_CALL.with(|slot| slot.replace(self));
    }

    /// # Safety
    /// Only valid while this context is active on the current thread.
    #[allow(clippy::mut_from_ref)]
    pub unsafe fn parts(&self) -> (&FfiState, &VM, &ThreadState, &mut Heap) {
        // Safety: pointers stay live for the duration of the C call.
        unsafe { (&*self.ffi, &*self.vm, &*self.state, &mut *self.heap) }
    }

    pub fn runtime(&self) -> &'static dyn ErasedRuntimeState {
        self.runtime
    }

    pub fn try_current() -> Option<&'static CallbackCtx> {
        let innermost = INNERMOST_CALL.with(|slot| slot.get());
        if innermost.is_null() {
            return None;
        }
        // Safety: a published context lives until its call returns.
        Some(unsafe { &*innermost })
    }
}

impl Drop for CallbackCtx {
    fn drop(&mut self) {
        INNERMOST_CALL.with(|slot| slot.set(self.previous));
    }
}

impl FfiState {
    pub fn callback<'s>(
        &self,
        vm: &VM,
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        signature: &Handle<TypeInfo>,
        guest: &Handle<Dynamic>,
    ) -> FfiResult<Handle<'s, CValue>> {
        let info = signature.get(heap);
        if info.kind() != TypeKind::Function {
            return Err(FfiError::NotAFunction(info.id()));
        }
        if info.is_variadic() {
            return Err(FfiError::VariadicCallback);
        }
        let cif = CallPlan::cif_for_signature(heap, info)?;
        let params = info.params(heap).ok_or(FfiError::NotAFunction(info.id()))?;
        let result = info.result(heap).ok_or(FfiError::NotAFunction(info.id()))?;
        let callback = guest
            .get(heap)
            .cast::<Object>(heap)
            .ok_or(FfiError::NotCallable)?;
        if callback.map(heap).kind().is_bound() {
            return Err(FfiError::InvalidArgument(
                "a bound function cannot be used as a callback",
            ));
        }
        // parameters the signature never supplies would always be `undefined`
        if let Some(CallTarget::Bytecode { info, .. }) = guest.get(heap).call_target(heap) {
            let declared = info.formal_parameter_count();
            if declared > params.len() {
                return Err(FfiError::ArgCount {
                    expected: params.len(),
                    found: declared,
                });
            }
        }
        let entry: &'static ClosureEntry = Box::leak(Box::new(ClosureEntry {
            params: unsafe { GcSlot::new(params) },
            result: unsafe { GcSlot::new(result) },
            result_size: if result.kind() == TypeKind::Void {
                0
            } else {
                result.size()
            },
            callback: unsafe { GcSlot::new(callback) },
        }));
        let userdata: &'static EntryPtr = Box::leak(Box::new(EntryPtr {
            entry,
            vm: vm.downgrade(),
        }));
        let closure: Closure<'static> = Closure::new(cif, closure_trampoline, userdata);
        let address = *closure.code_ptr() as *const () as *mut u8;
        self.register_closure(entry, Box::new(closure));
        let map = scope.handle(self.c_value_map(heap));
        Ok(heap.alloc_handle(
            scope,
            CValueInit {
                ty: signature.clone(),
                map,
                address,
                flags: CValueFlags::NONE,
                storage: None,
                library: None,
                callable: None,
            },
        ))
    }
}

/// Zero libffi's uninitialized result buffer before running the callback.
fn zero_result(entry: &ClosureEntry, result: &mut u8) {
    if entry.result_size > 0 {
        // Safety: libffi guarantees a result buffer of `result_size` bytes.
        unsafe { core::ptr::write_bytes(result as *mut u8, 0, entry.result_size) };
    }
}

fn invoke(
    entry: &'static ClosureEntry,
    ffi: &FfiState,
    vm: &VM,
    runtime: &dyn ErasedRuntimeState,
    state: &ThreadState,
    heap: &mut Heap,
    args: *const *const c_void,
    result: &mut u8,
) {
    if state.callback_threw() {
        return;
    }
    state.handle_scope(|scope| {
        let params = scope.handle(entry.params.get(heap));
        let callback = scope.handle(entry.callback.get(heap));
        let count = params.get(heap).len() + 1;
        let staged = scope.stage_values(heap, count, |index, heap| {
            if index == 0 {
                return heap.known().undefined.get(heap).erase();
            }
            let ty = params.get(heap).at(heap, index - 1);
            let pointer = unsafe { *args.add(index - 1) as *const u8 };
            // Safety: libffi passes a pointer to a `size`-byte argument.
            let bytes = unsafe { core::slice::from_raw_parts(pointer, ty.size()) };
            let ty = scope.handle(ty);
            ffi.read_value(heap, &scope, &ty, bytes, None)
        });
        let value = vm.execute(runtime, &mut *heap, state, callback, staged, None);
        let Ok(value) = value else {
            state.set_callback_threw();
            return;
        };
        let value = scope.handle(value);
        let result_ty = entry.result.get(heap);
        if result_ty.kind() == TypeKind::Void {
            return;
        }
        let out = unsafe { core::slice::from_raw_parts_mut(result as *mut u8, result_ty.size()) };
        if CallPlan::encode_value(heap, result_ty, value.get(heap), out).is_err() {
            state.set_callback_threw();
        }
    });
}

unsafe extern "C" fn closure_trampoline(
    _cif: &libffi::low::ffi_cif,
    result: &mut u8,
    args: *const *const c_void,
    userdata: &EntryPtr,
) {
    let entry = userdata.entry;
    zero_result(entry, result);
    // Never unwind across a C frame.
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if let Some(ctx) = CallbackCtx::try_current() {
            let (ffi, vm, state, heap) = unsafe { ctx.parts() };
            if ctx.in_syscall {
                heap.exit_syscall(|heap| {
                    invoke(entry, ffi, vm, ctx.runtime(), state, heap, args, result);
                });
            } else {
                invoke(entry, ffi, vm, ctx.runtime(), state, heap, args, result);
            }
            return;
        }
        // Foreign C thread: attach temporarily for this callback.
        let Some(vm) = VM::from_shared_weak(&userdata.vm) else {
            eprintln!("kettevm: callback invoked after its VM was dropped");
            return;
        };
        let mut thread = vm.attach();
        let (vm, heap, state) = thread.split();
        let ffi = FfiState::of(&vm);
        let runtime = vm.runtime_by_id(RuntimeId(0));
        let mut ctx = CallbackCtx::new(vm, runtime, heap, state, ffi, false);
        ctx.enter();
        invoke(entry, ffi, vm, runtime, state, heap, args, result);
        if state.callback_threw() {
            eprintln!("kettevm: uncaught exception in a C-thread callback");
        }
        state.clear_pending_exception();
        drop(ctx);
    }));
    if outcome.is_err() {
        eprintln!("kettevm: panic in a C callback");
    }
}
