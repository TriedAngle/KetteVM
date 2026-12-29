extern crate self as vm;

pub use gc_derive::vm_gc_object as gc_object;
pub use js_runtime;
pub use vm_core::*;
pub use vm_ffi;
pub use vm_std;

/// The interpreter the `kettevm` binary runs on: tail-call in fast builds,
/// loop-call in debug builds, and loop-match in stable release builds.
pub use ::interpreter::DefaultInterpreter;
pub use vm_core::Interpreter;

pub use js_runtime::JSRuntime;
pub use kette_runtime::KetteRuntime;

pub trait VmEval {
    fn eval<R: Runtime>(&self, source: &str) -> Result<(), ScriptError>;
}

impl VmEval for VM {
    fn eval<R: Runtime>(&self, source: &str) -> Result<(), ScriptError> {
        let mut thread = self.attach();
        thread.eval::<R>(source)
    }
}
