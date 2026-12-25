#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FunctionId(pub u32);

impl FunctionId {
    /// The script body / entry function.
    pub const SCRIPT: FunctionId = FunctionId(0);

    pub const fn index(self) -> usize {
        self.0 as usize
    }
}

/// How a frontend was invoked; shapes top-level declaration handling.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceMode {
    Script,
    /// Isolated file unit: local declarations, global fallback.
    File,
    /// sloppy direct eval: unresolved names become dynamic lookups through
    /// the caller's context chain and top-level vars extend the caller.
    Eval,
    /// strict direct eval: dynamic lookups still target the caller's
    /// context chain, but top-level vars stay local to the eval.
    EvalStrict,
    /// indirect eval: global environment and global `this`
    EvalGlobal,
    /// top-level declarations become global object properties
    Repl,
}

/// Which stage rejected the source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrontendErrorKind {
    /// The source did not parse.
    Syntax,
    /// The source parsed but used an unsupported construct.
    Compile,
}

/// One structured frontend diagnostic.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrontendDiagnostic {
    pub span: Option<(u32, u32)>,
    /// 1-based line, when the frontend computed source coordinates.
    pub line: Option<u32>,
    /// 1-based Unicode scalar column.
    pub column: Option<u32>,
    pub message: String,
}

/// A frontend (parser/compiler) failure, in a form the VM can turn into a
/// thrown exception without knowing the language.
#[derive(Clone, Debug)]
pub struct FrontendError {
    pub kind: FrontendErrorKind,
    pub message: String,
    pub diagnostics: Vec<FrontendDiagnostic>,
}

impl FrontendError {
    pub fn syntax(message: impl Into<String>) -> Self {
        Self {
            kind: FrontendErrorKind::Syntax,
            message: message.into(),
            diagnostics: Vec::new(),
        }
    }

    pub fn compile(message: impl Into<String>) -> Self {
        Self {
            kind: FrontendErrorKind::Compile,
            message: message.into(),
            diagnostics: Vec::new(),
        }
    }

    pub fn syntax_many(diagnostics: Vec<FrontendDiagnostic>) -> Self {
        Self {
            kind: FrontendErrorKind::Syntax,
            message: join_diagnostics(&diagnostics),
            diagnostics,
        }
    }

    pub fn compile_many(diagnostics: Vec<FrontendDiagnostic>) -> Self {
        Self {
            kind: FrontendErrorKind::Compile,
            message: join_diagnostics(&diagnostics),
            diagnostics,
        }
    }
}

fn join_diagnostics(diagnostics: &[FrontendDiagnostic]) -> String {
    diagnostics
        .iter()
        .map(format_diagnostic)
        .collect::<Vec<_>>()
        .join("\n  ")
}

fn format_diagnostic(diagnostic: &FrontendDiagnostic) -> String {
    match (diagnostic.line, diagnostic.column, diagnostic.span) {
        (Some(line), Some(column), Some((start, end))) => format!(
            "{}:{} (bytes {}..{}): {}",
            line, column, start, end, diagnostic.message
        ),
        (Some(line), Some(column), None) => {
            format!("{}:{}: {}", line, column, diagnostic.message)
        }
        (None, None, Some((start, end))) => {
            format!("bytes {}..{}: {}", start, end, diagnostic.message)
        }
        _ => diagnostic.message.clone(),
    }
}

impl core::fmt::Display for FrontendError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for FrontendError {}

/// Callable execution metadata consumed by the interpreter.
///
/// The taxonomy is JS-centric; prototype-based frontends map their own
/// function/block forms onto the neutral subset (`Normal`, `Method`, ...).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CallableKind {
    #[default]
    Normal,
    Generator,
    Arrow,
    Method,
    Getter,
    Setter,
    BaseClassConstructor,
    DerivedClassConstructor,
    /// synthesized `constructor(...args) { super(...args) }`
    DefaultDerivedConstructor,
}

/// Constant-pool entry. The VM materializes these into heap objects:
/// interned strings, `Float`s, and shared callable templates for closures.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ScopeLocal {
    pub name: Box<[u8]>,
    /// packed binding mode and global-record bit
    pub info: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ScopeLayout {
    pub locals: Box<[ScopeLocal]>,
    pub flags: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct GlobalFunctionDecl {
    pub name: Box<[u8]>,
    pub function: FunctionId,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct GlobalDeclarations {
    pub vars: Box<[Box<[u8]>]>,
    pub funcs: Box<[GlobalFunctionDecl]>,
}

/// The well-known singletons (undefined/null/true/false/0) load through
/// their dedicated `Load*` opcodes instead of the constant pool.
///
/// `Eq`/`Hash` compare [`Float`] by bit pattern, so deduplication never
/// merges distinct values (`0.0` / `-0.0`); NaN re-dedups with itself.
#[derive(Debug, Clone)]
pub enum Constant {
    /// Interned string used as a property name.
    String(Box<[u8]>),
    /// Kette text value; materialized as an immutable UTF-8 string.
    Utf8String(Box<[u8]>),
    /// Raw bytes (Kette bit-string programs); materialized as a byte array.
    Bytes(Box<[u8]>),
    /// Interned symbolic name (Kette atom)
    Atom(Box<[u8]>),
    /// Heap float (non-Smi number literals)
    Float(f64),
    /// Smi-range integer literals too big for the (at most 2-byte signed)
    /// `LoadSmi` operand: they ride the constant pool instead
    Smi(i64),
    /// `CreateClosure` template: the shared callable info of a nested function
    Callable(FunctionId),
    /// The function context's slot names (parallel to its slots, for
    /// dynamic name resolution) and its declaration-context flags;
    /// materialized into a shared `ScopeInfo` referenced by
    /// `CreateFunctionContext`
    ScopeInfo(ScopeLayout),
    /// One script's global var/function declarations, validated and
    /// installed together before the body runs.
    GlobalDeclarations(GlobalDeclarations),
    /// %Object.prototype% (base-class prototype parent)
    ObjectPrototype,
    /// %Function.prototype% (base-class constructor parent)
    FunctionPrototype,
    /// The realm's global object (`this` in global code)
    GlobalObject,
    /// Sparse jump table for `SwitchInt`: min value plus one relative
    /// offset per entry and a default at the end.
    SwitchTable(SwitchTable),
    /// Atom jump table: atom names plus the default-last relative offsets.
    AtomSwitchTable(AtomSwitchTable),
    /// Static metadata for a named restart (`[name_atom, report_str_or_fn, test_fn]`).
    RestartMeta(RestartMeta),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RestartMeta {
    pub name: Box<[u8]>,
    pub report_text: Option<Box<[u8]>>,
    pub report_fn: Option<FunctionId>,
    pub test_fn: Option<FunctionId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SwitchTable {
    pub min: i64,
    pub targets: Box<[i32]>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AtomSwitchTable {
    pub atoms: Box<[Box<[u8]>]>,
    pub targets: Box<[i32]>,
}

impl PartialEq for Constant {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::String(a), Self::String(b))
            | (Self::Utf8String(a), Self::Utf8String(b))
            | (Self::Bytes(a), Self::Bytes(b))
            | (Self::Atom(a), Self::Atom(b)) => a == b,
            (Self::Float(a), Self::Float(b)) => a.to_bits() == b.to_bits(),
            (Self::Smi(a), Self::Smi(b)) => a == b,
            (Self::Callable(a), Self::Callable(b)) => a == b,
            (Self::ScopeInfo(a), Self::ScopeInfo(b)) => a == b,
            (Self::GlobalDeclarations(a), Self::GlobalDeclarations(b)) => a == b,
            (Self::ObjectPrototype, Self::ObjectPrototype)
            | (Self::FunctionPrototype, Self::FunctionPrototype)
            | (Self::GlobalObject, Self::GlobalObject) => true,
            (Self::SwitchTable(a), Self::SwitchTable(b)) => a == b,
            (Self::AtomSwitchTable(a), Self::AtomSwitchTable(b)) => a == b,
            (Self::RestartMeta(a), Self::RestartMeta(b)) => a == b,
            _ => false,
        }
    }
}

impl Eq for Constant {}

impl core::hash::Hash for Constant {
    fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
        core::mem::discriminant(self).hash(state);
        match self {
            Self::String(bytes)
            | Self::Utf8String(bytes)
            | Self::Bytes(bytes)
            | Self::Atom(bytes) => bytes.hash(state),
            Self::Float(f) => f.to_bits().hash(state),
            Self::Smi(v) => v.hash(state),
            Self::Callable(id) => id.hash(state),
            Self::ScopeInfo(layout) => layout.hash(state),
            Self::GlobalDeclarations(decls) => decls.hash(state),
            Self::ObjectPrototype | Self::FunctionPrototype | Self::GlobalObject => {}
            Self::SwitchTable(table) => table.hash(state),
            Self::AtomSwitchTable(table) => table.hash(state),
            Self::RestartMeta(meta) => meta.hash(state),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum HandlerKind {
    #[default]
    Catch = 0,
    Finally = 1,
    Signal = 2,
    Restart = 3,
}

impl HandlerKind {
    pub const fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::Finally,
            2 => Self::Signal,
            3 => Self::Restart,
            _ => Self::Catch,
        }
    }
}

/// A half-open bytecode region `[try_start, try_end)` with a handler or restart target.
/// Entries in `Function::handlers` are sorted innermost-first at build time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HandlerEntry {
    pub try_start: usize,
    pub try_end: usize,
    pub handler_pc: usize,
    pub kind: HandlerKind,
    /// `Signal`: handler `Callable` constant; `Restart`: `Atom` or `RestartMeta` constant.
    pub const_idx: u32,
    /// `Signal`: optional `tag_reg` slot; `Restart`: optional `cond_reg` slot.
    pub reg: Option<i32>,
}

/// A byte range in a compile unit's source.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SourceSpan {
    pub start: u32,
    pub end: u32,
}

impl SourceSpan {
    pub const fn new(start: u32, end: u32) -> Self {
        Self { start, end }
    }

    pub const fn contains(self, start: u32, end: u32) -> bool {
        self.start <= start && end <= self.end
    }

    pub const fn len(self) -> u32 {
        self.end.saturating_sub(self.start)
    }
}

/// How much source information a compile unit keeps.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum SourceInfo {
    #[default]
    Lazy,
    Omit,
    Complete,
}

impl SourceInfo {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "omit" => Some(Self::Omit),
            "lazy" => Some(Self::Lazy),
            "complete" => Some(Self::Complete),
            _ => None,
        }
    }

    pub const fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::Omit,
            2 => Self::Complete,
            _ => Self::Lazy,
        }
    }

    pub const fn as_u8(self) -> u8 {
        self as u8
    }
}

/// What produced a source entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceEntryKind {
    Expr,
    Stmt,
    Get { load: u32 },
    Set { store: u32 },
    Send { load: u32, call: u32 },
    Call { call: u32 },
}

/// One bytecode position mapped to a source range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceEntry {
    pub pc: u32,
    pub span: SourceSpan,
    pub kind: SourceEntryKind,
}

/// A finished, frozen function: emitted code plus its pools and frame
/// metadata. Produced by `FnBuilder::finish`.
#[derive(Debug, Clone, Default)]
pub struct Function {
    pub code: Vec<u8>,
    pub constants: Vec<Constant>,
    pub handlers: Vec<HandlerEntry>,
    pub name: Option<Box<[u8]>>,
    /// Frame size in stack slots.
    pub register_count: u32,
    pub kind: CallableKind,
    /// Frame layout: one register per formal parameter (patterns count one).
    pub arity: u32,
    /// JS-visible `length`: parameters before the first default/rest/pattern.
    pub length: u32,
    /// Feedback-vector slots (inline-cache state) the function needs.
    /// Property-access sites index into it via their feedback operand.
    pub feedback_count: u32,
    /// Parser estimate: `this.<name> = ...` stores in the function's own
    /// body. Seeds constructor object preallocation.
    pub expected_slots: u32,
    pub strict: bool,
    /// Whether call entry must perform OrdinaryCallBindThis on `this`.
    pub needs_bind_this: bool,
    /// Whether a tail call to this function may reuse the current frame
    /// when the callee is the frame's own callable.
    pub tail_callable: bool,
    /// Definition range in the compile unit.
    pub span: SourceSpan,
    /// Source entries, present only when compiled with complete source info.
    pub source: Box<[SourceEntry]>,
}

/// An ordered function table: `functions[0]` is the entry body.
///
/// Functions are added in [`FunctionId`] order; constant-pool
/// [`Constant::Callable`] references are resolved against the same table
/// when the program is materialized.
#[derive(Debug, Default)]
pub struct Program {
    functions: Vec<Function>,
}

impl Program {
    pub fn with_capacity(functions: usize) -> Self {
        Self {
            functions: Vec::with_capacity(functions),
        }
    }

    pub fn len(&self) -> usize {
        self.functions.len()
    }

    pub fn is_empty(&self) -> bool {
        self.functions.is_empty()
    }

    /// Freeze a finished function into the table and return its handle.
    pub fn add_function(&mut self, function: Function) -> FunctionId {
        let id = FunctionId(self.functions.len() as u32);
        self.functions.push(function);
        id
    }

    pub fn function(&self, id: FunctionId) -> &Function {
        &self.functions[id.index()]
    }

    pub fn functions(&self) -> impl Iterator<Item = &Function> {
        self.functions.iter()
    }

    pub fn function_ids(&self) -> impl Iterator<Item = FunctionId> {
        (0..self.functions.len() as u32).map(FunctionId)
    }

    pub fn code<'a>(&self, function: &'a Function) -> &'a [u8] {
        &function.code
    }

    pub fn constants<'a>(&self, function: &'a Function) -> &'a [Constant] {
        &function.constants
    }

    pub fn handlers<'a>(&self, function: &'a Function) -> &'a [HandlerEntry] {
        &function.handlers
    }

    pub fn name<'a>(&self, function: &'a Function) -> Option<&'a [u8]> {
        function.name.as_deref()
    }
}
