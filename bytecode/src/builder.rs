use crate::{
    CallableKind, Opcode, Operand, Scale, emit, program::AtomSwitchTable, program::Constant,
    program::Function, program::HandlerEntry, program::HandlerKind, program::SourceEntry,
    program::SourceEntryKind, program::SourceSpan, program::SwitchTable,
};
use core::ops::{Deref, DerefMut};
use std::{collections::HashMap, sync::atomic::AtomicU32, sync::atomic::Ordering};

/// One staged argument of a runtime call: where the value for a window
/// slot comes from. [`RtArg::Acc`] captures the accumulator's current
/// value — always before any loads run, so later `Reg`/`Const`/`Smi`
/// entries may clobber the accumulator freely.
#[derive(Debug, Clone, Copy)]
pub enum RtArg {
    Acc,
    Reg(Reg),
    Const(ConstIdx),
    Smi(u32),
}

impl FnBuilder {
    /// Emit a `CallNative` with its argument window staged from a
    /// declarative list: `&[RtArg::Acc, RtArg::Reg(obj), RtArg::Const(k)]`
    /// stages the accumulator into window slot 0 (the lowest address,
    /// `base + len - 1`), `obj` into slot 1, and the pooled constant into
    /// slot 2, then calls.
    pub fn call_native_staged(&mut self, f: impl Into<u32>, args: &[RtArg]) {
        let f = f.into();
        if args.is_empty() {
            self.call_native(f, RegList::new(self.this_reg(), 0));
            return;
        }
        let mut b = self.temp_scope();
        let base = b.reserve(args.len() as u32);
        let slot = |i: usize| Reg::new(base.index() + (args.len() - 1 - i) as i32);
        for (i, arg) in args.iter().enumerate() {
            if matches!(arg, RtArg::Acc) {
                b.store(slot(i));
            }
        }
        for (i, arg) in args.iter().enumerate() {
            let dst = slot(i);
            match arg {
                RtArg::Acc => {}
                RtArg::Reg(r) => {
                    b.move_reg(dst, *r);
                }
                RtArg::Const(c) => {
                    b.load_constant(*c);
                    b.store(dst);
                }
                RtArg::Smi(v) => {
                    b.load_smi(*v as i32);
                    b.store(dst);
                }
            }
        }
        b.call_native(f, RegList::new(base, args.len() as u32));
    }
}

/// Emits an operand-less opcode that writes the accumulator.
macro_rules! acc_void {
    ($name:ident, $opcode:ident) => {
        pub fn $name(&mut self) {
            self.emit_tracked(Opcode::$opcode, &[]);
        }
    };
}

/// Emits an operand-less terminal opcode that reads the accumulator.
macro_rules! acc_terminal {
    ($name:ident, $opcode:ident) => {
        pub fn $name(&mut self) {
            self.emit_tracked(Opcode::$opcode, &[]);
            self.acc = Acc::Dead;
        }
    };
}

/// Emits a well-known-singleton load with elision.
macro_rules! singleton_load {
    ($name:ident, $opcode:ident, $acc:ident) => {
        pub fn $name(&mut self) {
            if self.acc == Acc::$acc {
                return;
            }
            self.emit_tracked(Opcode::$opcode, &[]);
            self.acc = Acc::$acc;
        }
    };
}

/// Emits `acc = acc <op> r`.
macro_rules! acc_reg_op {
    ($name:ident, $opcode:ident) => {
        pub fn $name(&mut self, r: Reg) {
            self.emit_tracked(Opcode::$opcode, &[r.operand()]);
        }
    };
}

/// Emits `acc = r <op> imm`.
macro_rules! acc_imm_op {
    ($name:ident, $opcode:ident) => {
        pub fn $name(&mut self, r: Reg, imm: i32) {
            self.emit_tracked(Opcode::$opcode, &[r.operand(), imm as u32]);
        }
    };
}

/// The register file's first slot
pub const REGISTER_FILE_START: i32 = -9;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Reg(i32);

impl Reg {
    pub const fn new(index: i32) -> Self {
        Self(index)
    }

    pub const fn index(self) -> i32 {
        self.0
    }

    pub const fn operand(self) -> u32 {
        if self.0 >= 0 {
            (REGISTER_FILE_START - self.0) as u32
        } else {
            (-self.0 - 1) as u32
        }
    }
}

/// Constant-pool index handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ConstIdx(u32);

/// Feedback-slot handle: the base of one `[state, handler]` inline-cache pair
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Feedback(u32);

impl Feedback {
    pub fn index(self) -> u32 {
        self.0
    }
}

/// A contiguous register range for call arguments:
/// `base`, `base + 1`, ..., `base + count - 1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RegList {
    pub base: Reg,
    pub count: u32,
}

impl RegList {
    pub const fn new(base: Reg, count: u32) -> Self {
        Self { base, count }
    }

    fn operands(self) -> [u32; 2] {
        [self.base.operand(), self.count]
    }
}

/// An unbound bytecode position: must be bound once via [`FnBuilder::bind`],
/// which consumes it and returns a [`BoundLabel`]. Forward jumps borrow it via
/// `&label` or [`Label::target`].
#[must_use = "labels must be bound with FnBuilder::bind"]
#[derive(Debug, PartialEq, Eq)]
pub struct Label {
    id: u32,
    origin: u32,
}

impl Label {
    pub fn target(&self) -> JumpTarget {
        JumpTarget {
            id: self.id,
            origin: self.origin,
        }
    }
}

/// A bytecode position already anchored at an earlier PC (returned by
/// [`FnBuilder::bind`] or [`FnBuilder::bind_here`]); valid for [`FnBuilder::jump_loop`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoundLabel {
    id: u32,
    origin: u32,
}

/// A copyable jump destination derived from either an unbound `&Label` or a [`BoundLabel`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JumpTarget {
    id: u32,
    origin: u32,
}

impl From<&Label> for JumpTarget {
    fn from(label: &Label) -> Self {
        label.target()
    }
}

impl From<BoundLabel> for JumpTarget {
    fn from(label: BoundLabel) -> Self {
        Self {
            id: label.id,
            origin: label.origin,
        }
    }
}

/// An open try region returned by [`FnBuilder::begin_try`]; must be closed
/// with [`FnBuilder::end_try`].
#[must_use = "try blocks must be ended with FnBuilder::end_try"]
#[derive(Debug, PartialEq, Eq)]
pub struct OpenTry {
    id: u32,
    origin: u32,
}

/// A closed try region returned by [`FnBuilder::end_try`]; must bind its
/// catch entry with [`FnBuilder::handler_entry`].
#[must_use = "try blocks must bind their handler with FnBuilder::handler_entry"]
#[derive(Debug, PartialEq, Eq)]
pub struct EndedTry {
    id: u32,
    origin: u32,
}

/// Execution metadata for the finished [`Function`].
#[derive(Debug, Clone, Default)]
pub struct FunctionMeta {
    pub name: Option<Box<[u8]>>,
    pub kind: CallableKind,
    /// JS-visible `length`: parameters before the first default/rest/pattern.
    pub length: u32,
    pub strict: bool,
    /// Non-strict function observing `this`: call entry must apply
    /// OrdinaryCallBindThis (nullish -> global object, primitive -> wrapper).
    pub needs_bind_this: bool,
    pub span: SourceSpan,
}

/// A function failed to build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildError {
    /// A jump targets a label that was never bound.
    UnboundLabel,
    /// A try range is missing its `end_try` or `handler_entry` anchor.
    UnfinishedHandler,
    /// Temporary registers were still allocated when `finish` ran.
    UnbalancedTemps,
    /// A jump offset exceeds the widened (16-bit) range.
    JumpOutOfRange,
    /// A switch table is too large or has an invalid range.
    SwitchTooLarge,
}

impl core::fmt::Display for BuildError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::UnboundLabel => f.write_str("jump targets a label that was never bound"),
            Self::UnfinishedHandler => f.write_str("try range missing end_try/handler_entry"),
            Self::UnbalancedTemps => f.write_str("temporary registers still allocated at finish"),
            Self::JumpOutOfRange => f.write_str("jump offset exceeds the 16-bit range"),
            Self::SwitchTooLarge => f.write_str("switch table range is too large"),
        }
    }
}

impl std::error::Error for BuildError {}

/// What the accumulator provably holds at the current emission position.
/// `Dead` means "not defined here"
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Acc {
    Dead,
    Unknown,
    Reg(i32),
    Const(u32),
    Smi(i32),
    Zero,
    Undefined,
    Null,
    True,
    False,
    Hole,
}

#[derive(Debug)]
struct SwitchRec {
    /// Label anchored at the switch instruction.
    at: BoundLabel,
    const_idx: u32,
    /// One target per case, with the default last.
    labels: Vec<JumpTarget>,
}

#[derive(Debug)]
struct JumpRec {
    /// Emission-buffer position of the (narrow placeholder) jump.
    at: usize,
    op: Opcode,
    target: u32,
    /// Leading (non-offset) operands of a fused jump like
    /// `CompareJump { reg, kind, offset }`.
    prefix_len: u8,
    prefix: [u32; 2],
}

/// The physically last emitted instruction, when it is fusable into a
/// superinstruction by the next emission. Anchors (labels, handler
/// ranges) and any other emission clear it.
#[derive(Debug, Clone, Copy)]
enum LastOp {
    None,
    /// `LoadSmi imm` at `at`
    LoadSmi {
        at: usize,
        imm: i32,
    },
    /// a comparison reading `reg` at `at`
    Compare {
        at: usize,
        op: Opcode,
        reg: i32,
    },
}

/// The comparison index encoded into `CompareJump`'s kind operand.
fn fused_compare_kind(op: Opcode, jump_if_falsy: bool) -> u32 {
    let cmp = match op {
        Opcode::Equal => 0,
        Opcode::EqualStrict => 1,
        Opcode::LessThan => 2,
        Opcode::LessThanOrEqual => 3,
        Opcode::GreaterThan => 4,
        Opcode::GreaterThanOrEqual => 5,
        _ => unreachable!("not a fusable comparison"),
    };
    cmp * 2 + u32::from(jump_if_falsy)
}

#[derive(Debug, Default)]
struct LabelRec {
    bind: Option<usize>,
}

#[derive(Debug)]
struct HandlerRec {
    try_start: usize,
    try_end: Option<usize>,
    handler_pc: Option<usize>,
    kind: HandlerKind,
    const_idx: u32,
    reg: Option<i32>,
}

/// Layout event: a position whose final offset must be known
#[derive(Clone, Copy)]
enum Ev {
    Label(u32),
    TryStart(u32),
    TryEnd(u32),
    Handler(u32),
    Source(u32),
    Jump(u32),
}

#[derive(Debug, Clone, Copy)]
struct SourceEntryRec {
    pos: usize,
    span: SourceSpan,
    kind: SourceEntryKind,
}

static BUILDER_GEN: AtomicU32 = AtomicU32::new(1);

/// RAII temp scope: borrows the builder (or frontend wrapper) for its lifetime
/// and releases every temp allocated since creation on drop, including on `?`.
pub struct TempScope<'a, T: AsMut<FnBuilder>> {
    owner: &'a mut T,
    mark: u32,
}

impl<'a, T: AsMut<FnBuilder>> TempScope<'a, T> {
    /// Open a temp scope borrowing `owner`.
    pub fn new(owner: &'a mut T) -> Self {
        let mark = owner.as_mut().temp_depth;
        Self { owner, mark }
    }

    /// Open a nested temp scope whose allocations release before this scope.
    pub fn temp_scope(&mut self) -> TempScope<'_, T> {
        let mark = self.owner.as_mut().temp_depth;
        TempScope {
            owner: self.owner,
            mark,
        }
    }

    /// Allocate the next temporary register.
    pub fn temp(&mut self) -> Reg {
        let b = self.owner.as_mut();
        let index = b.temp_depth;
        b.temp_depth = index + 1;
        Reg(b.temp_base as i32 + index as i32)
    }

    /// Allocate `n` consecutive temporaries and return the first.
    pub fn reserve(&mut self, n: u32) -> Reg {
        let b = self.owner.as_mut();
        let index = b.temp_depth;
        b.temp_depth = index + n;
        Reg(b.temp_base as i32 + index as i32)
    }

    /// Store the accumulator into a fresh temporary in this scope.
    pub fn stage_acc(&mut self) -> Reg {
        let t = self.temp();
        self.owner.as_mut().store(t);
        t
    }
}

impl<T: AsMut<FnBuilder>> Deref for TempScope<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.owner
    }
}

impl<T: AsMut<FnBuilder>> DerefMut for TempScope<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        self.owner
    }
}

impl<T: AsMut<FnBuilder>> AsMut<FnBuilder> for TempScope<'_, T> {
    fn as_mut(&mut self) -> &mut FnBuilder {
        self.owner.as_mut()
    }
}

impl<T: AsMut<FnBuilder>> Drop for TempScope<'_, T> {
    fn drop(&mut self) {
        let b = self.owner.as_mut();
        debug_assert!(b.temp_depth >= self.mark, "temp scopes must drop LIFO");
        b.temp_depth = self.mark;
    }
}

/// Emits the bytecode of one function.
#[derive(Debug)]
pub struct FnBuilder {
    origin: u32,
    arity: u32,

    // emission state
    code: Vec<u8>,
    jumps: Vec<JumpRec>,
    switch_tables: Vec<SwitchRec>,
    labels: Vec<LabelRec>,
    handlers: Vec<HandlerRec>,

    // pools
    constants: Vec<Constant>,
    string_pool: HashMap<Box<[u8]>, u32>,
    other_pool: HashMap<Constant, u32>,
    feedback_slots: u32,

    /// `this.<name> = ...` assignments seen while emitting the body.
    expected_slots: u32,

    source_entries: Vec<SourceEntryRec>,

    // accumulator analysis
    acc: Acc,

    // superinstruction fusion state
    last: LastOp,

    // register allocation
    temp_base: u32,
    temp_depth: u32,
    /// Most negative register operand emitted (deepest local).
    min_slot: i32,
}

impl AsMut<FnBuilder> for FnBuilder {
    fn as_mut(&mut self) -> &mut FnBuilder {
        self
    }
}

impl FnBuilder {
    /// Start a function with `arity` formal parameters (addressable as
    /// `param(0)..param(arity - 1)`, i.e. registers `-2..=-(arity + 1)`;
    /// the receiver is always register `-1`, see [`FnBuilder::this_reg`]).
    pub fn new(arity: u32) -> Self {
        Self {
            origin: BUILDER_GEN.fetch_add(1, Ordering::Relaxed),
            arity,
            code: Vec::new(),
            jumps: Vec::new(),
            switch_tables: Vec::new(),
            labels: Vec::new(),
            handlers: Vec::new(),
            constants: Vec::new(),
            string_pool: HashMap::new(),
            other_pool: HashMap::new(),
            feedback_slots: 0,
            expected_slots: 0,
            source_entries: Vec::new(),
            acc: Acc::Dead,
            last: LastOp::None,
            temp_base: 0,
            temp_depth: 0,
            min_slot: REGISTER_FILE_START + 1,
        }
    }

    /// The first register index handed out by [`TempScope::temp`]: set this
    /// to one past the frontend's own locals so temps never collide.
    pub fn set_temp_base(&mut self, base: u32) {
        debug_assert_eq!(self.temp_depth, 0, "temp base set with temps live");
        self.temp_base = base;
    }

    /// The receiver register (`this`): parameter-area slot 0.
    pub fn this_reg(&self) -> Reg {
        Reg(-1)
    }

    /// The register holding formal parameter `i`: `-2`-based within the
    /// parameter area, after the receiver at `-1` (`i` must be below
    /// `arity`).
    pub fn param(&self, i: u32) -> Reg {
        debug_assert!(
            i < self.arity,
            "parameter {i} out of range (arity {})",
            self.arity
        );
        Reg(-(i as i32) - 2)
    }

    /// Intern a constant, reusing an equal existing pool entry.
    ///
    /// Floats compare bit-exact, so `0.0` and `-0.0` stay distinct and a
    /// NaN literal re-dedups with itself.
    pub fn constant(&mut self, c: Constant) -> ConstIdx {
        if let Constant::String(bytes) = &c {
            if let Some(idx) = self.string_pool.get(bytes.as_ref()) {
                return ConstIdx(*idx);
            }
            let idx = self.constants.len() as u32;
            self.string_pool.insert(bytes.clone(), idx);
            self.constants.push(c);
            return ConstIdx(idx);
        }
        if let Some(idx) = self.other_pool.get(&c) {
            return ConstIdx(*idx);
        }
        let idx = self.constants.len() as u32;
        self.other_pool.insert(c.clone(), idx);
        self.constants.push(c);
        ConstIdx(idx)
    }

    /// Intern a string constant by borrowed bytes.
    pub fn name(&mut self, bytes: &[u8]) -> ConstIdx {
        if let Some(idx) = self.string_pool.get(bytes) {
            return ConstIdx(*idx);
        }
        let idx = self.constants.len() as u32;
        self.constants.push(Constant::String(bytes.into()));
        self.string_pool.insert(bytes.into(), idx);
        ConstIdx(idx)
    }

    /// The constant at `index`, if it is still in the pool.
    pub fn constant_ref(&self, index: ConstIdx) -> Option<&Constant> {
        self.constants.get(index.0 as usize)
    }

    /// Current bytecode position, for a source entry recorded after emission.
    /// Clears pending fusion so a later rewind cannot cross this anchor.
    pub fn source_position(&mut self) -> usize {
        self.last = LastOp::None;
        self.code.len()
    }

    /// Record a source range anchored at `pos`.
    pub fn record_source_at(&mut self, pos: usize, span: SourceSpan, kind: SourceEntryKind) {
        self.last = LastOp::None;
        self.source_entries.push(SourceEntryRec { pos, span, kind });
    }

    /// Reserve one inline-cache `[state, handler]` feedback pair.
    pub fn new_feedback(&mut self) -> Feedback {
        let slot = self.feedback_slots;
        self.feedback_slots += 2;
        Feedback(slot)
    }

    /// Open a [`TempScope`], the only way to allocate temps.
    pub fn temp_scope(&mut self) -> TempScope<'_, Self> {
        TempScope::new(self)
    }

    /// Whether the fall-through path is still reachable: false after
    /// `Return`/`Throw`/an unconditional jump, until the next `bind`.
    /// Frontends use this to stop emitting unreachable statements (whose
    /// accumulator reads would be meaningless).
    pub fn is_live(&self) -> bool {
        self.acc != Acc::Dead
    }

    // -- labels and handlers --------------------------------------------------

    pub fn new_label(&mut self) -> Label {
        let id = self.labels.len() as u32;
        self.labels.push(LabelRec::default());
        Label {
            id,
            origin: self.origin,
        }
    }

    /// Fix `label` at the next instruction's position, consuming it so it
    /// cannot be bound twice. Every path into a bound label joins here, so
    /// accumulator knowledge is discarded.
    pub fn bind(&mut self, label: Label) -> BoundLabel {
        self.check_target(label.target());
        let rec = &mut self.labels[label.id as usize];
        debug_assert!(rec.bind.is_none(), "label bound twice");
        rec.bind = Some(self.code.len());
        self.acc = Acc::Unknown;
        self.last = LastOp::None;
        BoundLabel {
            id: label.id,
            origin: label.origin,
        }
    }

    /// Create and immediately bind a label at the current bytecode position.
    pub fn bind_here(&mut self) -> BoundLabel {
        let label = self.new_label();
        self.bind(label)
    }

    pub fn begin_try(&mut self) -> OpenTry {
        self.begin_handler(HandlerKind::Catch, 0, None)
    }

    pub fn begin_finally(&mut self) -> OpenTry {
        self.begin_handler(HandlerKind::Finally, 0, None)
    }

    pub fn begin_signal(&mut self, fn_const: ConstIdx, tag_reg: Option<Reg>) -> OpenTry {
        if let Some(r) = tag_reg {
            self.track_operand(r.operand() as i32);
        }
        self.begin_handler(
            HandlerKind::Signal,
            fn_const.0,
            tag_reg.map(|r| r.operand() as i32),
        )
    }

    pub fn begin_restart(&mut self, meta_const: ConstIdx, cond_reg: Option<Reg>) -> OpenTry {
        if let Some(r) = cond_reg {
            self.track_operand(r.operand() as i32);
        }
        self.begin_handler(
            HandlerKind::Restart,
            meta_const.0,
            cond_reg.map(|r| r.operand() as i32),
        )
    }

    fn begin_handler(&mut self, kind: HandlerKind, const_idx: u32, reg: Option<i32>) -> OpenTry {
        let id = self.handlers.len() as u32;
        self.handlers.push(HandlerRec {
            try_start: self.code.len(),
            try_end: None,
            handler_pc: None,
            kind,
            const_idx,
            reg,
        });
        self.last = LastOp::None;
        OpenTry {
            id,
            origin: self.origin,
        }
    }

    /// Anchor the exclusive end of a try region. Exceptions raised at pcs
    /// in `[try_start, try_end)` transfer to the handler.
    pub fn end_try(&mut self, t: OpenTry) -> EndedTry {
        self.check_try(t.id, t.origin);
        let rec = &mut self.handlers[t.id as usize];
        debug_assert!(rec.try_end.is_none(), "try range ended twice");
        rec.try_end = Some(self.code.len());
        self.last = LastOp::None;
        EndedTry {
            id: t.id,
            origin: t.origin,
        }
    }

    /// Anchor the handler entry: control resumes here with the exception
    /// in the accumulator.
    pub fn handler_entry(&mut self, t: EndedTry) {
        self.check_try(t.id, t.origin);
        let rec = &mut self.handlers[t.id as usize];
        debug_assert!(rec.handler_pc.is_none(), "handler anchored twice");
        rec.handler_pc = Some(self.code.len());
        self.acc = Acc::Unknown;
        self.last = LastOp::None;
    }

    pub fn load(&mut self, r: Reg) {
        if self.acc == Acc::Reg(r.operand() as i32) {
            return;
        }
        self.emit_tracked(Opcode::Load, &[r.operand()]);
        self.acc = Acc::Reg(r.operand() as i32);
    }

    /// Load a Smi; `0` emits `LoadZero`, values in `i16::MIN..=i16::MAX` emit
    /// `LoadSmi`, and wider values ride the constant pool.
    pub fn load_smi(&mut self, v: i32) {
        if v == 0 {
            self.load_zero();
        } else if v >= i16::MIN as i32 && v <= i16::MAX as i32 {
            if self.acc == Acc::Smi(v) {
                return;
            }
            self.emit_tracked(Opcode::LoadSmi, &[v as u32]);
            self.acc = Acc::Smi(v);
        } else {
            let idx = self.constant(Constant::Smi(v as i64));
            self.load_constant(idx);
        }
    }

    /// Load an integer using the narrowest representation: `LoadZero` for `0`,
    /// `LoadSmi` for 16-bit signed values, `Constant::Smi` for 63-bit signed
    /// Smi values, or `Constant::Float` otherwise.
    pub fn load_i64(&mut self, v: i64) {
        const SMI_MAX: i64 = i64::MAX >> 1;
        const SMI_MIN: i64 = !SMI_MAX;
        if v == 0 {
            self.load_zero();
        } else if (i16::MIN as i64..=i16::MAX as i64).contains(&v) {
            self.load_smi(v as i32);
        } else if (SMI_MIN..=SMI_MAX).contains(&v) {
            let idx = self.constant(Constant::Smi(v));
            self.load_constant(idx);
        } else {
            let idx = self.constant(Constant::Float(v as f64));
            self.load_constant(idx);
        }
    }

    pub fn load_constant(&mut self, idx: ConstIdx) {
        if self.acc == Acc::Const(idx.0) {
            return;
        }
        self.emit_tracked(Opcode::LoadConstant, &[idx.0]);
        self.acc = Acc::Const(idx.0);
    }

    singleton_load!(load_zero, LoadZero, Zero);
    singleton_load!(load_undefined, LoadUndefined, Undefined);
    singleton_load!(load_null, LoadNull, Null);
    singleton_load!(load_true, LoadTrue, True);
    singleton_load!(load_false, LoadFalse, False);
    singleton_load!(load_hole, LoadHole, Hole);

    pub fn load_global(&mut self, name: ConstIdx, fb: Feedback) {
        self.emit_tracked(Opcode::LoadGlobal, &[name.0, fb.0]);
    }

    pub fn load_global_no_throw(&mut self, name: ConstIdx, fb: Feedback) {
        self.emit_tracked(Opcode::LoadGlobalNoThrow, &[name.0, fb.0]);
    }

    pub fn load_named_property(&mut self, obj: Reg, name: ConstIdx, fb: Feedback) {
        self.emit_tracked(Opcode::LoadNamedProperty, &[obj.operand(), name.0, fb.0]);
    }

    /// `callee = obj[name]; acc = callee(arg)` with the method load cached.
    pub fn binary_op(&mut self, callee: Reg, obj: Reg, arg: Reg, name: ConstIdx, load: Feedback) {
        self.emit_tracked(
            Opcode::BinaryOp,
            &[
                callee.operand(),
                obj.operand(),
                arg.operand(),
                name.0,
                load.0,
            ],
        );
    }

    /// `callee = obj[name]; acc = callee()` with the method load cached.
    pub fn unary_op(&mut self, callee: Reg, obj: Reg, name: ConstIdx, load: Feedback) {
        self.emit_tracked(
            Opcode::UnaryOp,
            &[callee.operand(), obj.operand(), name.0, load.0],
        );
    }

    pub fn load_own_slot_or_hole(&mut self, obj: Reg, name: ConstIdx) {
        self.emit_tracked(Opcode::LoadOwnSlotOrHole, &[obj.operand(), name.0]);
    }

    pub fn own_slot_count(&mut self, obj: Reg) {
        self.emit_tracked(Opcode::OwnSlotCount, &[obj.operand()]);
    }

    pub fn test_type(&mut self, value: Reg, type_value: Reg, kind: u32, fb: Feedback) {
        self.emit_tracked(
            Opcode::TestType,
            &[value.operand(), type_value.operand(), kind, fb.0],
        );
    }

    pub fn load_length(&mut self, value: Reg, fb: Feedback) {
        self.emit_tracked(Opcode::LoadLength, &[value.operand(), fb.0]);
    }

    /// Keyed load: the key is in the accumulator, the result replaces it.
    /// A directly preceding `LoadSmi` with an in-range non-negative value
    /// fuses into [`Opcode::LoadElementImm`].
    pub fn load_keyed_property(&mut self, obj: Reg, fb: Feedback) {
        if let LastOp::LoadSmi { at, imm } = self.last
            && (0..=u16::MAX as i32).contains(&imm)
        {
            self.code.truncate(at);
            self.last = LastOp::None;
            self.emit_tracked(Opcode::LoadElementImm, &[obj.operand(), imm as u32, fb.0]);
            return;
        }
        self.emit_tracked(Opcode::LoadKeyedProperty, &[obj.operand(), fb.0]);
    }

    pub fn load_indexed(&mut self, obj: Reg, fb: Feedback) {
        self.emit_tracked(Opcode::LoadIndexed, &[obj.operand(), fb.0]);
    }

    pub fn load_indexed_or_hole(&mut self, obj: Reg, fb: Feedback) {
        self.emit_tracked(Opcode::LoadIndexedOrHole, &[obj.operand(), fb.0]);
    }

    /// Keyed read with the key already in a register.
    pub fn load_keyed_property_reg(&mut self, obj: Reg, key: Reg, fb: Feedback) {
        self.emit_tracked(
            Opcode::LoadKeyedPropertyReg,
            &[obj.operand(), key.operand(), fb.0],
        );
    }

    acc_void!(load_new_target, LoadNewTarget);
    acc_void!(load_current_closure, LoadCurrentClosure);
    acc_void!(load_context, LoadContext);

    /// Store the accumulator into `r`. The store is elided when the accumulator already holds `r`
    pub fn store(&mut self, r: Reg) {
        if self.acc == Acc::Reg(r.operand() as i32) {
            return;
        }
        self.emit_tracked(Opcode::Store, &[r.operand()]);
        self.acc = Acc::Reg(r.operand() as i32);
    }

    pub fn store_global(&mut self, name: ConstIdx, fb: Feedback) {
        self.emit_tracked(Opcode::StoreGlobal, &[name.0, fb.0]);
    }

    pub fn store_named_property(&mut self, obj: Reg, name: ConstIdx, fb: Feedback) {
        self.emit_tracked(Opcode::StoreNamedProperty, &[obj.operand(), name.0, fb.0]);
    }

    pub fn store_named_property_no_shadow(&mut self, obj: Reg, name: ConstIdx, fb: Feedback) {
        self.emit_tracked(
            Opcode::StoreNamedPropertyNoShadow,
            &[obj.operand(), name.0, fb.0],
        );
    }

    pub fn add_parent(&mut self, obj: Reg, name: ConstIdx) {
        self.emit_tracked(Opcode::AddParent, &[obj.operand(), name.0]);
    }

    pub fn store_keyed_property(&mut self, obj: Reg, key: Reg, fb: Feedback) {
        self.emit_tracked(
            Opcode::StoreKeyedProperty,
            &[obj.operand(), key.operand(), fb.0],
        );
    }

    pub fn define_named_own_property(
        &mut self,
        obj: Reg,
        name: ConstIdx,
        flags: u32,
        fb: Feedback,
    ) {
        self.emit_tracked(
            Opcode::DefineNamedOwnProperty,
            &[obj.operand(), name.0, flags, fb.0],
        );
    }

    pub fn define_keyed_own_property(&mut self, obj: Reg, key: Reg, flags: u32, fb: Feedback) {
        self.emit_tracked(
            Opcode::DefineKeyedOwnProperty,
            &[obj.operand(), key.operand(), flags, fb.0],
        );
    }

    pub fn store_in_array_literal(&mut self, array: Reg, index: u32, fb: Feedback) {
        self.emit_tracked(Opcode::StoreInArrayLiteral, &[array.operand(), index, fb.0]);
    }

    pub fn store_keyed_property_no_shadow(&mut self, obj: Reg, key: Reg, fb: Feedback) {
        self.emit_tracked(
            Opcode::StoreKeyedPropertyNoShadow,
            &[obj.operand(), key.operand(), fb.0],
        );
    }

    pub fn store_indexed(&mut self, obj: Reg, key: Reg, fb: Feedback) {
        self.emit_tracked(Opcode::StoreIndexed, &[obj.operand(), key.operand(), fb.0]);
    }

    /// `dst <- src` (the `Move` opcode takes the destination first).
    pub fn move_reg(&mut self, dst: Reg, src: Reg) {
        self.emit_tracked(Opcode::Move, &[dst.operand(), src.operand()]);
    }

    pub fn load_context_slot(&mut self, slot: u32, depth: u32) {
        self.emit_tracked(Opcode::LoadContextSlot, &[slot, depth]);
    }

    pub fn store_context_slot(&mut self, slot: u32, depth: u32) {
        self.emit_tracked(Opcode::StoreContextSlot, &[slot, depth]);
    }

    pub fn create_function_context(&mut self, scope: ConstIdx) {
        self.emit_tracked(Opcode::CreateFunctionContext, &[scope.0]);
    }

    pub fn create_block_context(&mut self, slot_count: u32) {
        self.emit_tracked(Opcode::CreateBlockContext, &[slot_count]);
    }

    /// Push the context in the accumulator; `save` receives the old one.
    pub fn push_context(&mut self, save: Reg) {
        self.emit_tracked(Opcode::PushContext, &[save.operand()]);
    }

    pub fn pop_context(&mut self, restore: Reg) {
        self.emit_tracked(Opcode::PopContext, &[restore.operand()]);
    }

    acc_void!(throw_reference_error_if_hole, ThrowReferenceErrorIfHole);

    pub fn call(&mut self, callee: Reg, args: RegList, fb: Feedback) {
        let [base, count] = args.operands();
        self.emit_tracked(Opcode::Call, &[callee.operand(), base, count, fb.0]);
    }

    pub fn call_no_feedback(&mut self, callee: Reg, args: RegList) {
        let [base, count] = args.operands();
        self.emit_tracked(Opcode::CallNoFeedback, &[callee.operand(), base, count]);
    }

    /// Call `callee` with receiver `recv` and staged argument registers `args`.
    /// Uses `CallMethod0/1/2` for up to 2 arguments; otherwise stages a
    /// contiguous `Call` window in a temporary scope.
    pub fn call_method_regs(&mut self, callee: Reg, recv: Reg, args: &[Reg], fb: Feedback) {
        match args {
            [] => self.call_method0(callee, recv, fb),
            [arg0] => self.call_method1(callee, recv, *arg0, fb),
            [arg0, arg1] => self.call_method2(callee, recv, *arg0, *arg1, fb),
            _ => {
                let count = args.len() as u32;
                let mut b = self.temp_scope();
                let base = b.reserve(count + 1);
                let top = base.index() + count as i32;
                b.move_reg(Reg::new(top), recv);
                for (i, &arg) in args.iter().enumerate() {
                    b.move_reg(Reg::new(top - 1 - i as i32), arg);
                }
                b.call(callee, RegList::new(base, count + 1), fb);
            }
        }
    }

    /// Call `callee` with an `undefined` receiver and staged argument
    /// registers `args`. Uses `CallFunction0/1/2` for up to 2 arguments;
    /// otherwise stages a contiguous `Call` window in a temporary scope.
    pub fn call_function_regs(&mut self, callee: Reg, args: &[Reg], fb: Feedback) {
        match args {
            [] => self.call_function0(callee, fb),
            [arg0] => self.call_function1(callee, *arg0, fb),
            [arg0, arg1] => self.call_function2(callee, *arg0, *arg1, fb),
            _ => {
                let count = args.len() as u32;
                let mut b = self.temp_scope();
                let base = b.reserve(count + 1);
                let top = base.index() + count as i32;
                b.load_undefined();
                b.store(Reg::new(top));
                for (i, &arg) in args.iter().enumerate() {
                    b.move_reg(Reg::new(top - 1 - i as i32), arg);
                }
                b.call(callee, RegList::new(base, count + 1), fb);
            }
        }
    }

    pub fn tail_guard(&mut self, callee: Reg) {
        self.emit_tracked(Opcode::TailGuard, &[callee.operand()]);
    }

    /// `acc = callee()` with the receiver implicitly `undefined`.
    pub fn call_function0(&mut self, callee: Reg, fb: Feedback) {
        self.emit_tracked(Opcode::CallFunction0, &[callee.operand(), fb.0]);
    }

    /// `acc = callee(arg0)` with the receiver implicitly `undefined`.
    pub fn call_function1(&mut self, callee: Reg, arg0: Reg, fb: Feedback) {
        self.emit_tracked(
            Opcode::CallFunction1,
            &[callee.operand(), arg0.operand(), fb.0],
        );
    }

    /// `acc = callee(arg0, arg1)` with the receiver implicitly `undefined`.
    pub fn call_function2(&mut self, callee: Reg, arg0: Reg, arg1: Reg, fb: Feedback) {
        self.emit_tracked(
            Opcode::CallFunction2,
            &[callee.operand(), arg0.operand(), arg1.operand(), fb.0],
        );
    }

    /// `acc = callee(recv)` with the receiver in its own register: no
    /// contiguous argument window is built.
    pub fn call_method0(&mut self, callee: Reg, recv: Reg, fb: Feedback) {
        self.emit_tracked(
            Opcode::CallMethod0,
            &[callee.operand(), recv.operand(), fb.0],
        );
    }

    /// `acc = callee(recv, arg0)`.
    pub fn call_method1(&mut self, callee: Reg, recv: Reg, arg0: Reg, fb: Feedback) {
        self.emit_tracked(
            Opcode::CallMethod1,
            &[callee.operand(), recv.operand(), arg0.operand(), fb.0],
        );
    }

    /// `acc = callee(recv, arg0, arg1)`.
    pub fn call_method2(&mut self, callee: Reg, recv: Reg, arg0: Reg, arg1: Reg, fb: Feedback) {
        self.emit_tracked(
            Opcode::CallMethod2,
            &[
                callee.operand(),
                recv.operand(),
                arg0.operand(),
                arg1.operand(),
                fb.0,
            ],
        );
    }

    pub fn call_native(&mut self, f: impl Into<u32>, args: RegList) {
        let [base, count] = args.operands();
        self.emit_tracked(Opcode::CallNative, &[f.into(), base, count]);
    }

    pub fn construct(&mut self, callee: Reg, args: RegList) {
        let [base, count] = args.operands();
        self.emit_tracked(Opcode::Construct, &[callee.operand(), base, count]);
    }

    acc_void!(create_empty_object_literal, CreateEmptyObjectLiteral);
    acc_void!(create_empty_array_literal, CreateEmptyArrayLiteral);

    pub fn create_object_literal(&mut self, fb: Feedback) {
        self.emit_tracked(Opcode::CreateObjectLiteral, &[fb.0]);
    }

    pub fn finalize_object_literal(&mut self, obj: Reg, fb: Feedback) {
        self.emit_tracked(Opcode::FinalizeObjectLiteral, &[obj.operand(), fb.0]);
    }

    pub fn create_sized_array_literal(&mut self, capacity: u32) {
        self.emit_tracked(Opcode::CreateSizedArrayLiteral, &[capacity]);
    }

    pub fn create_rest_parameter(&mut self, first: u32) {
        self.emit_tracked(Opcode::CreateRestParameter, &[first]);
    }

    /// Create a closure from a [`Constant::Callable`] template in the pool.
    /// Each execution creates a fresh closure, so unlike
    /// [`FnBuilder::load_constant`] two calls never alias.
    pub fn create_closure(&mut self, template: ConstIdx) {
        self.emit_tracked(Opcode::CreateClosure, &[template.0]);
    }

    acc_reg_op!(add, Add);
    acc_reg_op!(sub, Sub);
    acc_reg_op!(mul, Mul);
    acc_reg_op!(div, Div);
    acc_reg_op!(mod_, Mod);
    acc_reg_op!(exp, Exp);
    acc_reg_op!(bitwise_or, BitwiseOr);
    acc_reg_op!(bitwise_xor, BitwiseXor);
    acc_reg_op!(bitwise_and, BitwiseAnd);
    acc_reg_op!(shift_left, ShiftLeft);
    acc_reg_op!(shift_right, ShiftRight);
    acc_reg_op!(shift_right_logical, ShiftRightLogical);

    acc_imm_op!(add_immediate, AddImmediate);
    acc_imm_op!(sub_immediate, SubImmediate);
    acc_imm_op!(mul_immediate, MulImmediate);
    acc_imm_op!(div_immediate, DivImmediate);
    acc_imm_op!(mod_immediate, ModImmediate);
    acc_imm_op!(exp_immediate, ExpImmediate);
    acc_imm_op!(bitwise_or_immediate, BitwiseOrImmediate);
    acc_imm_op!(bitwise_xor_immediate, BitwiseXorImmediate);
    acc_imm_op!(bitwise_and_immediate, BitwiseAndImmediate);
    acc_imm_op!(shift_left_immediate, ShiftLeftImmediate);
    acc_imm_op!(shift_right_immediate, ShiftRightImmediate);
    acc_imm_op!(shift_right_logical_immediate, ShiftRightLogicalImmediate);

    /// `r = ToNumeric(r) + 1` in place; acc = old numeric value.
    pub fn inc_loc(&mut self, r: Reg) {
        self.emit_tracked(Opcode::IncLoc, &[r.operand()]);
    }

    /// `r = ToNumeric(r) - 1` in place; acc = old numeric value.
    pub fn dec_loc(&mut self, r: Reg) {
        self.emit_tracked(Opcode::DecLoc, &[r.operand()]);
    }

    /// `dst = dst + src` in place; acc = the result.
    pub fn add_loc(&mut self, dst: Reg, src: Reg) {
        self.emit_tracked(Opcode::AddLoc, &[dst.operand(), src.operand()]);
    }

    /// `dst = dst - src` in place; acc = the result.
    pub fn sub_loc(&mut self, dst: Reg, src: Reg) {
        self.emit_tracked(Opcode::SubLoc, &[dst.operand(), src.operand()]);
    }

    // -- tests and comparisons: acc = acc op reg -----------------------------------

    acc_reg_op!(test_reference_equal, TestReferenceEqual);
    acc_reg_op!(instance_of, InstanceOf);
    acc_reg_op!(equal_strict, EqualStrict);
    acc_reg_op!(equal, Equal);
    acc_reg_op!(less_than, LessThan);
    acc_reg_op!(less_than_or_equal, LessThanOrEqual);
    acc_reg_op!(greater_than, GreaterThan);
    acc_reg_op!(greater_than_or_equal, GreaterThanOrEqual);

    acc_void!(test_typeof, TestTypeof);
    acc_void!(negate, Negate);

    // -- control flow -----------------------------------------------------------------

    pub fn jump(&mut self, target: impl Into<JumpTarget>) {
        self.emit_jump_op(Opcode::Jump, target.into());
    }

    /// Backward loop edge: like [`FnBuilder::jump`], but the interpreter
    /// polls GC safepoints before transferring. Requires a [`BoundLabel`] so
    /// forward loop jumps are impossible.
    pub fn jump_loop(&mut self, target: BoundLabel) {
        self.emit_jump_op(Opcode::JumpLoop, target.into());
    }

    /// Emit a dense integer switch. `cases` must be unique and within
    /// `min..=max`; missing values use `default`.
    pub fn array_slice(&mut self, src: Reg, from: u32) {
        self.emit_tracked(Opcode::ArraySlice, &[src.operand(), from]);
    }

    pub fn switch_int(
        &mut self,
        value: Reg,
        min: i64,
        cases: &[(i64, JumpTarget)],
        default: impl Into<JumpTarget>,
    ) -> Result<(), BuildError> {
        let default = default.into();
        self.check_target(default);
        let mut max = min;
        for &(case, label) in cases {
            self.check_target(label);
            if case < min {
                return Err(BuildError::SwitchTooLarge);
            }
            max = max.max(case);
        }
        let range = max
            .checked_sub(min)
            .and_then(|v| v.checked_add(1))
            .ok_or(BuildError::SwitchTooLarge)?;
        if range <= 0 || range > 0x1_0000 {
            return Err(BuildError::SwitchTooLarge);
        }
        let mut seen = vec![false; range as usize];
        let mut labels = vec![default; range as usize + 1];
        for &(case, label) in cases {
            let slot = (case - min) as usize;
            if seen[slot] {
                return Err(BuildError::SwitchTooLarge);
            }
            seen[slot] = true;
            labels[slot] = label;
        }
        let table = Constant::SwitchTable(SwitchTable {
            min,
            targets: vec![0i32; range as usize + 1].into_boxed_slice(),
        });
        self.emit_switch(Opcode::SwitchInt, value, table, labels);
        Ok(())
    }

    /// Emit an atom jump. `cases` must have unique atom names; the default
    /// is the final target.
    pub fn switch_atom(
        &mut self,
        value: Reg,
        cases: &[(Box<[u8]>, JumpTarget)],
        default: impl Into<JumpTarget>,
    ) -> Result<(), BuildError> {
        let default = default.into();
        self.check_target(default);
        let mut labels = Vec::with_capacity(cases.len() + 1);
        let mut atoms = Vec::with_capacity(cases.len());
        for (atom, label) in cases {
            self.check_target(*label);
            atoms.push(atom.clone());
            labels.push(*label);
        }
        labels.push(default);
        let table = Constant::AtomSwitchTable(AtomSwitchTable {
            atoms: atoms.into_boxed_slice(),
            targets: vec![0i32; labels.len()].into_boxed_slice(),
        });
        self.emit_switch(Opcode::SwitchAtom, value, table, labels);
        Ok(())
    }

    fn emit_switch(&mut self, op: Opcode, value: Reg, table: Constant, labels: Vec<JumpTarget>) {
        let const_idx = self.constants.len() as u32;
        self.constants.push(table);
        let at = self.bind_here();
        self.emit_tracked(op, &[value.operand(), const_idx]);
        self.acc = Acc::Dead;
        self.last = LastOp::None;
        self.switch_tables.push(SwitchRec {
            at,
            const_idx,
            labels,
        });
    }

    pub fn jump_if_truthy(&mut self, target: impl Into<JumpTarget>) {
        self.emit_cond_jump(Opcode::JumpIfTruthy, target.into());
    }

    pub fn jump_if_falsy(&mut self, target: impl Into<JumpTarget>) {
        self.emit_cond_jump(Opcode::JumpIfFalsy, target.into());
    }

    /// A conditional jump fuses with a directly preceding comparison
    /// into [`Opcode::CompareJump`].
    fn emit_cond_jump(&mut self, plain: Opcode, target: JumpTarget) {
        self.check_target(target);
        if plain.reads_acc() {
            debug_assert!(
                self.acc != Acc::Dead,
                "{plain:?} reads the accumulator, which is not defined here"
            );
        }
        if let LastOp::Compare { at, op, reg } = self.last {
            let kind = fused_compare_kind(op, plain == Opcode::JumpIfFalsy);
            self.code.truncate(at);
            self.last = LastOp::None;
            self.emit_jump_with_prefix(Opcode::CompareJump, &[reg as u32, kind], target);
            return;
        }
        self.emit_jump_op(plain, target);
    }

    pub fn jump_if_not_undefined(&mut self, target: impl Into<JumpTarget>) {
        self.emit_jump_op(Opcode::JumpIfNotUndefined, target.into());
    }

    pub fn jump_if_nullish(&mut self, target: impl Into<JumpTarget>) {
        self.emit_jump_op(Opcode::JumpIfNullish, target.into());
    }

    pub fn jump_if_not_nullish(&mut self, target: impl Into<JumpTarget>) {
        self.emit_jump_op(Opcode::JumpIfNotNullish, target.into());
    }

    // -- exceptions ----------------------------------------------------------------------

    /// Return the accumulator to the caller.
    pub fn ret(&mut self) {
        self.emit_tracked(Opcode::Return, &[]);
        self.acc = Acc::Dead;
    }

    acc_terminal!(throw, Throw);

    pub fn signal(&mut self) {
        self.emit_tracked(Opcode::Signal, &[]);
        self.acc = Acc::Unknown;
    }

    acc_terminal!(resume_unwind, ResumeUnwind);

    /// Record one `this.<name> = ...` store seen in the body: a hint for
    /// how many property slots a constructed instance will need.
    pub fn note_this_property(&mut self) {
        self.expected_slots = self.expected_slots.saturating_add(1);
    }

    /// Resolve labels, lay out the final code (widening long jumps), and
    /// freeze the function.
    pub fn finish(mut self, meta: FunctionMeta) -> Result<Function, BuildError> {
        if self.temp_depth != 0 {
            return Err(BuildError::UnbalancedTemps);
        }
        for jump in &self.jumps {
            if self.labels[jump.target as usize].bind.is_none() {
                return Err(BuildError::UnboundLabel);
            }
        }
        for switch in &self.switch_tables {
            for label in &switch.labels {
                if self.labels[label.id as usize].bind.is_none() {
                    return Err(BuildError::UnboundLabel);
                }
            }
        }
        for handler in &self.handlers {
            if handler.try_end.is_none() || handler.handler_pc.is_none() {
                return Err(BuildError::UnfinishedHandler);
            }
        }

        let (code, label_out, jump_out, handler_out, source_out) = self.layout()?;

        for switch in &self.switch_tables {
            let pc = label_out[switch.at.id as usize] as i64;
            let mut targets = Vec::with_capacity(switch.labels.len());
            for label in &switch.labels {
                let offset = label_out[label.id as usize] as i64 - pc;
                targets.push(i32::try_from(offset).map_err(|_| BuildError::JumpOutOfRange)?);
            }
            match &mut self.constants[switch.const_idx as usize] {
                Constant::SwitchTable(table) => table.targets = targets.into_boxed_slice(),
                Constant::AtomSwitchTable(table) => {
                    table.targets = targets.into_boxed_slice();
                }
                _ => unreachable!("switch table constant was replaced"),
            }
        }

        for (i, jump) in self.jumps.iter().enumerate() {
            if jump.op == Opcode::JumpLoop {
                let offset = label_out[jump.target as usize] as i64 - jump_out[i] as i64;
                debug_assert!(offset <= 0, "JumpLoop must target an earlier pc");
            }
        }

        let mut keyed_handlers: Vec<(usize, HandlerEntry)> = self
            .handlers
            .iter()
            .enumerate()
            .filter_map(|(i, rec)| {
                let [try_start, try_end, handler_pc] = handler_out[i];
                (try_start < try_end).then_some((
                    i,
                    HandlerEntry {
                        try_start,
                        try_end,
                        handler_pc,
                        kind: rec.kind,
                        const_idx: rec.const_idx,
                        reg: rec.reg,
                    },
                ))
            })
            .collect();
        // Sort innermost-first so linear scan visits covering handlers in exact nesting order.
        keyed_handlers.sort_by(|(i1, a), (i2, b)| {
            b.try_start
                .cmp(&a.try_start)
                .then_with(|| a.try_end.cmp(&b.try_end))
                .then_with(|| i2.cmp(i1))
        });
        let handlers = keyed_handlers.into_iter().map(|(_, h)| h).collect();

        Ok(Function {
            code,
            constants: self.constants,
            handlers,
            name: meta.name,
            register_count: (REGISTER_FILE_START - self.min_slot + 1).max(0) as u32,
            kind: meta.kind,
            arity: self.arity,
            length: meta.length,
            feedback_count: self.feedback_slots,
            expected_slots: self.expected_slots,
            strict: meta.strict,
            needs_bind_this: meta.needs_bind_this,
            tail_callable: false,
            span: meta.span,
            source: self
                .source_entries
                .iter()
                .enumerate()
                .map(|(i, entry)| SourceEntry {
                    pc: source_out[i] as u32,
                    span: entry.span,
                    kind: entry.kind,
                })
                .collect(),
        })
    }

    /// Lay out the final code stream. Phase 1 iterates jump widths (0 =
    /// narrow, 2 = `Wide` prefix + 16-bit immediate) on position arithmetic
    /// only — widening is monotone, so it converges within `jumps` passes,
    /// each O(events) with no copying. Phase 2 copies the emission buffer
    /// once, re-encoding each jump at its final scale and patching the
    /// final offset. Returns the code plus the resolved final positions of
    /// every label bind, jump site, and handler anchor.
    #[allow(clippy::type_complexity)]
    fn layout(
        &mut self,
    ) -> Result<(Vec<u8>, Vec<usize>, Vec<usize>, Vec<[usize; 3]>, Vec<usize>), BuildError> {
        let mut events: Vec<(usize, bool, Ev)> = Vec::new();
        for (i, label) in self.labels.iter().enumerate() {
            if let Some(pos) = label.bind {
                events.push((pos, false, Ev::Label(i as u32)));
            }
        }
        for (i, handler) in self.handlers.iter().enumerate() {
            events.push((handler.try_start, false, Ev::TryStart(i as u32)));
            events.push((handler.try_end.unwrap(), false, Ev::TryEnd(i as u32)));
            events.push((handler.handler_pc.unwrap(), false, Ev::Handler(i as u32)));
        }
        for (i, jump) in self.jumps.iter().enumerate() {
            events.push((jump.at, true, Ev::Jump(i as u32)));
        }
        for (i, entry) in self.source_entries.iter().enumerate() {
            events.push((entry.pos, false, Ev::Source(i as u32)));
        }
        // at equal positions labels/anchors come before the jump starting
        // there: they resolve to the jump instruction's start
        events.sort_by_key(|&(pos, is_jump, _)| (pos, is_jump));

        let mut extra: Vec<usize> = self
            .jumps
            .iter()
            .map(|jump| {
                let needs_wide = jump
                    .op
                    .operands()
                    .iter()
                    .zip(&jump.prefix)
                    .take(jump.prefix_len as usize)
                    .any(|(&kind, &operand)| !kind.fits(operand, Scale::Byte1));
                if needs_wide {
                    jump.op.size(Scale::Byte2) + 1 - jump.op.size(Scale::Byte1)
                } else {
                    0
                }
            })
            .collect();
        let mut label_out = vec![usize::MAX; self.labels.len()];
        let mut jump_out = vec![usize::MAX; self.jumps.len()];
        let mut handler_out = vec![[usize::MAX; 3]; self.handlers.len()];
        let mut source_out = vec![usize::MAX; self.source_entries.len()];

        // Phase 1: width fixpoint. A jump widened in one pass shifts every
        // later event by 2 bytes, which can push further jumps out of
        // range; since widths only grow, at most `jumps` widenings occur.
        let mut passes = self.jumps.len() + 1;
        loop {
            let mut shift = 0usize;
            for &(epos, _, ev) in &events {
                let pos = epos + shift;
                match ev {
                    Ev::Label(i) => label_out[i as usize] = pos,
                    Ev::TryStart(i) => handler_out[i as usize][0] = pos,
                    Ev::TryEnd(i) => handler_out[i as usize][1] = pos,
                    Ev::Handler(i) => handler_out[i as usize][2] = pos,
                    Ev::Source(i) => source_out[i as usize] = pos,
                    Ev::Jump(i) => {
                        jump_out[i as usize] = pos;
                        shift += extra[i as usize];
                    }
                }
            }
            let mut changed = false;
            for (i, jump) in self.jumps.iter().enumerate() {
                let offset = label_out[jump.target as usize] as i64 - jump_out[i] as i64;
                if extra[i] == 0 && !(i8::MIN as i64..=i8::MAX as i64).contains(&offset) {
                    // widening scales every operand and adds the Wide
                    // prefix byte (Opcode::size excludes it)
                    extra[i] = jump.op.size(Scale::Byte2) + 1 - jump.op.size(Scale::Byte1);
                    changed = true;
                }
            }
            if !changed {
                break;
            }
            passes -= 1;
            debug_assert!(passes > 0, "jump relaxation did not converge");
        }

        // Phase 2: single copy with final scales and offsets.
        let extra_total: usize = extra.iter().sum();
        let mut out = Vec::with_capacity(self.code.len() + extra_total);
        let mut pos = 0usize;
        for &(epos, _, ev) in &events {
            out.extend_from_slice(&self.code[pos..epos]);
            if let Ev::Jump(i) = ev {
                let jump = &self.jumps[i as usize];
                let offset = label_out[jump.target as usize] as i64 - out.len() as i64;
                let kinds = jump.op.operands();
                let scale = if extra[i as usize] != 0 {
                    out.push(Opcode::Wide as u8);
                    Scale::Byte2
                } else {
                    Scale::Byte1
                };
                out.push(jump.op as u8);
                for (&kind, &operand) in kinds
                    .iter()
                    .zip(&jump.prefix)
                    .take(jump.prefix_len as usize)
                {
                    kind.encode(&mut out, operand, scale);
                }
                let offset_kind = kinds[jump.prefix_len as usize];
                let offset_u32 =
                    i32::try_from(offset).map_err(|_| BuildError::JumpOutOfRange)? as u32;
                if !offset_kind.fits(offset_u32, scale) {
                    return Err(BuildError::JumpOutOfRange);
                }
                offset_kind.encode(&mut out, offset_u32, scale);
                pos = epos + jump.op.size(Scale::Byte1); // skip the placeholder
            } else {
                pos = epos;
            }
        }
        out.extend_from_slice(&self.code[pos..]);

        Ok((out, label_out, jump_out, handler_out, source_out))
    }

    /// Tracks an emitted register operand in slot-offset space: negative
    /// operands below `REGISTER_FILE_START` are locals and size the frame
    /// (most negative = deepest register); positive operands are
    /// parameters and do not.
    fn track_operand(&mut self, op: i32) {
        if op <= REGISTER_FILE_START && self.min_slot > op {
            self.min_slot = op;
        }
    }

    fn emit_tracked(&mut self, op: Opcode, operands: &[u32]) {
        let kinds = op.operands();
        debug_assert_eq!(
            kinds.len(),
            operands.len(),
            "operand count mismatch for {op:?}"
        );
        if op.reads_acc() {
            debug_assert!(
                self.acc != Acc::Dead,
                "{op:?} reads the accumulator, which is not defined here \
                 (missing load, or emission after an unconditional transfer without a bind)"
            );
        }
        for (i, kind) in kinds.iter().enumerate() {
            match kind {
                Operand::Register => self.track_operand(operands[i] as i32),
                Operand::RegisterListStart => {
                    // the element count follows immediately; the whole
                    // window (base-register operand down count slots) must
                    // fit the frame
                    debug_assert_eq!(kinds.get(i + 1), Some(&Operand::RegisterCount));
                    let base = operands[i] as i32;
                    let count = operands[i + 1];
                    // an empty window still encodes an operand the
                    // validator checks
                    let lowest = if count > 0 {
                        base - count as i32 + 1
                    } else {
                        base
                    };
                    self.track_operand(lowest);
                }
                _ => {}
            }
        }
        if let Some(i) = op.written_reg()
            && self.acc == Acc::Reg(operands[i] as i32)
        {
            self.acc = Acc::Unknown;
        }
        if op.writes_acc() {
            self.acc = Acc::Unknown;
        }
        let at = self.code.len();
        emit(&mut self.code, op, operands);
        self.last = match (op, operands.first().copied()) {
            (Opcode::LoadSmi, Some(v)) => LastOp::LoadSmi { at, imm: v as i32 },
            (Opcode::LoadZero, _) => LastOp::LoadSmi { at, imm: 0 },
            (
                Opcode::Equal
                | Opcode::EqualStrict
                | Opcode::LessThan
                | Opcode::LessThanOrEqual
                | Opcode::GreaterThan
                | Opcode::GreaterThanOrEqual,
                Some(r),
            ) => LastOp::Compare {
                at,
                op,
                reg: r as i32,
            },
            _ => LastOp::None,
        };
    }

    fn emit_jump_op(&mut self, op: Opcode, target: JumpTarget) {
        self.emit_jump_with_prefix(op, &[], target);
    }

    /// Emit a jump whose operands are `prefix..` followed by the final
    /// offset (a label fixup, widened at finish). The placeholder is the
    /// narrow encoding with a zero offset.
    fn emit_jump_with_prefix(&mut self, op: Opcode, prefix: &[u32], target: JumpTarget) {
        self.check_target(target);
        if op.reads_acc() {
            debug_assert!(
                self.acc != Acc::Dead,
                "{op:?} reads the accumulator, which is not defined here"
            );
        }
        let kinds = op.operands();
        debug_assert_eq!(
            kinds.len(),
            prefix.len() + 1,
            "jump ops take prefix operands plus the final offset"
        );
        for (&kind, &operand) in kinds.iter().zip(prefix) {
            if kind == Operand::Register {
                self.track_operand(operand as i32);
            }
        }
        let at = self.code.len();
        self.code.push(op as u8);
        self.code.resize(at + op.size(Scale::Byte1), 0); // narrow placeholder, patched at finish
        self.jumps.push(JumpRec {
            at,
            op,
            target: target.id,
            prefix_len: prefix.len() as u8,
            prefix: [
                prefix.first().copied().unwrap_or(0),
                prefix.get(1).copied().unwrap_or(0),
            ],
        });
        if op == Opcode::Jump || op == Opcode::JumpLoop {
            self.acc = Acc::Dead;
        }
        self.last = LastOp::None;
    }

    fn check_target(&self, target: JumpTarget) {
        debug_assert_eq!(
            target.origin, self.origin,
            "label created by a different FnBuilder"
        );
        debug_assert!(
            (target.id as usize) < self.labels.len(),
            "label id out of range"
        );
    }

    fn check_try(&self, id: u32, origin: u32) {
        debug_assert_eq!(
            origin, self.origin,
            "try block created by a different FnBuilder"
        );
        debug_assert!(
            (id as usize) < self.handlers.len(),
            "try block id out of range"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{try_decode, validate_function};

    fn decode_all(code: &[u8]) -> Vec<(Opcode, Vec<u32>)> {
        let mut out = Vec::new();
        let mut pc = 0;
        while pc < code.len() {
            let (op, ops, next) = try_decode(code, pc).expect("valid instruction");
            let vals = (0..op.operands().len()).map(|i| ops.uimm(i)).collect();
            out.push((op, vals));
            pc = next;
        }
        out
    }

    #[test]
    fn load_zero_and_load_smi_zero_elide_and_fuse() {
        let mut b = FnBuilder::new(0);
        b.load_smi(0);
        b.load_zero();
        b.load_smi(0);
        b.ret();
        let f = b.finish(FunctionMeta::default()).unwrap();
        assert_eq!(validate_function(&f, 0), Ok(()));
        let ops = decode_all(&f.code);
        assert_eq!(ops.len(), 2);
        assert_eq!(ops[0].0, Opcode::LoadZero);
        assert_eq!(ops[1].0, Opcode::Return);

        // Fusion into LoadElementImm 0 from both load_smi(0) and load_zero()
        let mut b2 = FnBuilder::new(0);
        let obj = b2.this_reg();
        let fb = b2.new_feedback();
        b2.load_smi(0);
        b2.load_keyed_property(obj, fb);
        let fb2 = b2.new_feedback();
        b2.load_zero();
        b2.load_keyed_property(obj, fb2);
        b2.ret();
        let f2 = b2.finish(FunctionMeta::default()).unwrap();
        assert_eq!(validate_function(&f2, 0), Ok(()));
        let ops2 = decode_all(&f2.code);
        assert_eq!(ops2[0].0, Opcode::LoadElementImm);
        assert_eq!(ops2[0].1[1], 0);
        assert_eq!(ops2[1].0, Opcode::LoadElementImm);
        assert_eq!(ops2[1].1[1], 0);
    }

    #[test]
    fn load_i64_selects_narrowest_representation() {
        const SMI_MAX: i64 = i64::MAX >> 1;
        const SMI_MIN: i64 = !SMI_MAX;

        let mut b = FnBuilder::new(0);
        b.load_i64(0);
        b.load_i64(42);
        b.load_i64(i16::MIN as i64);
        b.load_i64(i16::MAX as i64 + 1);
        b.load_i64(SMI_MAX);
        b.load_i64(SMI_MIN);
        b.load_i64(i64::MAX);
        b.load_i64(i64::MIN);
        b.ret();
        let f = b.finish(FunctionMeta::default()).unwrap();
        assert_eq!(validate_function(&f, 0), Ok(()));
        let ops = decode_all(&f.code);
        assert_eq!(ops[0].0, Opcode::LoadZero);
        assert_eq!(ops[1].0, Opcode::LoadSmi);
        assert_eq!(ops[2].0, Opcode::LoadSmi);
        assert_eq!(ops[3].0, Opcode::LoadConstant);
        assert_eq!(ops[4].0, Opcode::LoadConstant);
        assert_eq!(ops[5].0, Opcode::LoadConstant);
        assert_eq!(ops[6].0, Opcode::LoadConstant);
        assert_eq!(ops[7].0, Opcode::LoadConstant);
        assert_eq!(
            f.constants,
            vec![
                Constant::Smi(i16::MAX as i64 + 1),
                Constant::Smi(SMI_MAX),
                Constant::Smi(SMI_MIN),
                Constant::Float(i64::MAX as f64),
                Constant::Float(i64::MIN as f64),
            ]
        );
    }

    #[test]
    fn call_method_and_function_regs_layout() {
        let mut b = FnBuilder::new(4);
        let recv = b.this_reg();
        let callee = b.param(0);
        let a0 = b.param(1);
        let a1 = b.param(2);
        let a2 = b.param(3);

        let fb0 = b.new_feedback();
        b.call_method_regs(callee, recv, &[], fb0);
        let fb1 = b.new_feedback();
        b.call_method_regs(callee, recv, &[a0], fb1);
        let fb2 = b.new_feedback();
        b.call_method_regs(callee, recv, &[a0, a1], fb2);
        let fb3 = b.new_feedback();
        b.call_method_regs(callee, recv, &[a0, a1, a2], fb3);

        let fb4 = b.new_feedback();
        b.call_function_regs(callee, &[], fb4);
        let fb5 = b.new_feedback();
        b.call_function_regs(callee, &[a0], fb5);
        let fb6 = b.new_feedback();
        b.call_function_regs(callee, &[a0, a1], fb6);
        let fb7 = b.new_feedback();
        b.call_function_regs(callee, &[a0, a1, a2], fb7);
        b.ret();

        let f = b.finish(FunctionMeta::default()).unwrap();
        assert_eq!(validate_function(&f, 0), Ok(()));
        let ops = decode_all(&f.code);
        assert_eq!(ops[0].0, Opcode::CallMethod0);
        assert_eq!(ops[1].0, Opcode::CallMethod1);
        assert_eq!(ops[2].0, Opcode::CallMethod2);
        // 3-arg method call: Move recv -> Reg(3), Move a0->Reg(2), a1->Reg(1), a2->Reg(0), Call(callee, Reg(0), 4, fb3)
        assert_eq!(
            ops[3],
            (Opcode::Move, vec![Reg::new(3).operand(), recv.operand()])
        );
        assert_eq!(
            ops[4],
            (Opcode::Move, vec![Reg::new(2).operand(), a0.operand()])
        );
        assert_eq!(
            ops[5],
            (Opcode::Move, vec![Reg::new(1).operand(), a1.operand()])
        );
        assert_eq!(
            ops[6],
            (Opcode::Move, vec![Reg::new(0).operand(), a2.operand()])
        );
        assert_eq!(
            ops[7],
            (
                Opcode::Call,
                vec![callee.operand(), Reg::new(0).operand(), 4, fb3.index()]
            )
        );
        assert_eq!(ops[8].0, Opcode::CallFunction0);
        assert_eq!(ops[9].0, Opcode::CallFunction1);
        assert_eq!(ops[10].0, Opcode::CallFunction2);
        // 3-arg function call: LoadUndefined, Store Reg(3), Move a0..a2, Call(callee, Reg(0), 4, fb7)
        assert_eq!(ops[11].0, Opcode::LoadUndefined);
        assert_eq!(ops[12], (Opcode::Store, vec![Reg::new(3).operand()]));
        assert_eq!(
            ops[16],
            (
                Opcode::Call,
                vec![callee.operand(), Reg::new(0).operand(), 4, fb7.index()]
            )
        );
    }

    #[test]
    fn typed_arith_immediate_inc_dec_and_call_no_feedback() {
        let mut b = FnBuilder::new(1);
        let r = b.param(0);
        b.load(r);
        b.add(r);
        b.add_immediate(r, 1);
        b.sub_immediate(r, -2);
        b.mul_immediate(r, 3);
        b.div_immediate(r, 4);
        b.mod_immediate(r, 5);
        b.exp_immediate(r, 6);
        b.bitwise_or_immediate(r, 7);
        b.bitwise_xor_immediate(r, 8);
        b.bitwise_and_immediate(r, 9);
        b.shift_left_immediate(r, 1);
        b.shift_right_immediate(r, 1);
        b.shift_right_logical_immediate(r, 1);
        b.inc_loc(r);
        b.dec_loc(r);
        b.call_no_feedback(r, RegList::new(b.this_reg(), 1));
        b.ret();
        let f = b.finish(FunctionMeta::default()).unwrap();
        assert_eq!(validate_function(&f, 0), Ok(()));
    }

    #[test]
    fn switch_int_rejects_out_of_range_and_duplicate_cases() {
        let mut b = FnBuilder::new(1);
        let r = b.param(0);
        let l0 = b.new_label();
        let def = b.new_label();
        assert_eq!(
            b.switch_int(r, 5, &[(4, l0.target())], &def),
            Err(BuildError::SwitchTooLarge)
        );
        assert_eq!(
            b.switch_int(r, 0, &[(1, l0.target()), (1, l0.target())], &def),
            Err(BuildError::SwitchTooLarge)
        );
        // Duplicate matching default target must also be rejected
        assert_eq!(
            b.switch_int(r, 0, &[(0, def.target()), (0, def.target())], &def),
            Err(BuildError::SwitchTooLarge)
        );
        let _ = b.bind(l0);
        let _ = b.bind(def);
    }
}
