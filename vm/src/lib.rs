pub use core_std;
pub use vm_core::*;

/// The interpreter the `kettevm` binary runs on: tail-call in fast builds,
/// loop-call in debug builds, and loop-match in stable release builds.
pub use ::interpreter::DefaultInterpreter;
pub use vm_core::Interpreter;

pub use js_runtime::JSRuntime;
pub use kette_runtime::KetteRuntime;

pub trait VmEval {
    fn eval<R: Runtime>(&self, source: &str) -> Result<RawValue, ScriptError>;
}

impl VmEval for VM {
    fn eval<R: Runtime>(&self, source: &str) -> Result<RawValue, ScriptError> {
        let mut thread = self.attach();
        thread.eval::<R>(source)
    }
}
