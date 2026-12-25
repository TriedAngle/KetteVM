pub mod bit_program;
pub mod emit;
pub mod plan;

use bytecode::{FrontendDiagnostic, FrontendError, Program, SourceInfo, SourceMode};
use kette_parser::parse;
use kette_syntax::resolve::{Resolved, resolve};
use kette_syntax::validate::validate;
use kette_syntax::{TextRange, Tree};
use vm_core::NativeIndex;

/// Handler unwind tags shared between `kette_compiler` and `kette_runtime`.
/// Non-negative tags (`0..N`) select selective `catch` arms.
pub const HANDLER_TAG_ABORT: i32 = -1;
pub const HANDLER_TAG_RETURN: i32 = -2;

#[derive(Copy, Clone, Debug, Default)]
pub struct KetteBuiltins {
    pub declare_globals: NativeIndex,
    pub install_accessor: NativeIndex,
    pub call_spread: NativeIndex,
    pub unwind_handler: NativeIndex,
    pub mailbox_wait: NativeIndex,
    pub mailbox_peek: NativeIndex,
    pub mailbox_take: NativeIndex,
    pub mailbox_skip: NativeIndex,
    pub mailbox_reset: NativeIndex,
    pub mailbox_seek_ref: NativeIndex,
    pub mailbox_deadline: NativeIndex,
    pub make_tuple: NativeIndex,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompileError {
    pub range: TextRange,
    pub message: String,
}

impl core::fmt::Display for CompileError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "unsupported: {} at {}..{}",
            self.message, self.range.start, self.range.end
        )
    }
}

impl std::error::Error for CompileError {}

pub fn compile(
    tree: &Tree,
    resolved: &Resolved,
    mode: SourceMode,
    source_info: SourceInfo,
    builtins: KetteBuiltins,
) -> Result<Program, CompileError> {
    let _pipeline = trace::info_span!("kette::compile_new");
    emit::generate(tree, resolved, mode, source_info, builtins)
}

pub fn compile_kette(
    source: &str,
    mode: SourceMode,
    source_info: SourceInfo,
    builtins: KetteBuiltins,
) -> Result<Program, FrontendError> {
    let parsed = parse(source);
    if !parsed.errors.is_empty() {
        let diagnostics = parsed
            .errors
            .into_iter()
            .map(|error| FrontendDiagnostic {
                span: Some((error.range.start, error.range.end)),
                line: None,
                column: None,
                message: error.message,
            })
            .collect();
        return Err(FrontendError::syntax_many(diagnostics));
    }
    let diagnostics = validate(&parsed.tree);
    if !diagnostics.is_empty() {
        let diagnostics = diagnostics
            .into_iter()
            .map(|diagnostic| FrontendDiagnostic {
                span: Some((diagnostic.range.start, diagnostic.range.end)),
                line: None,
                column: None,
                message: diagnostic.message,
            })
            .collect();
        return Err(FrontendError::compile_many(diagnostics));
    }
    let resolved = resolve(&parsed.tree);
    compile(&parsed.tree, &resolved, mode, source_info, builtins)
        .map_err(|error| FrontendError::compile(error.to_string()))
}
