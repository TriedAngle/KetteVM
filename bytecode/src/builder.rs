use crate::{
    CallableKind, Opcode, Operand, Scale, emit, program::AtomSwitchTable, program::Constant,
    program::Function, program::HandlerEntry, program::SourceEntry, program::SourceEntryKind,
    program::SourceSpan, program::SwitchTable,
};
use core::cell::Cell;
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
        let temps = self.temp_scope();
        let base = temps.reserve(args.len() as u32);
        let slot = |i: usize| Reg::new(base.index() + (args.len() - 1 - i) as i32);
        if let Some(i) = args.iter().position(|a| matches!(a, RtArg::Acc)) {
            self.store(slot(i));
        }
        for (i, arg) in args.iter().enumerate() {
            let dst = slot(i);
            match arg {
                RtArg::Acc => {}
                RtArg::Reg(r) => {
                    self.load(*r);
                    self.store(dst);
                }
                RtArg::Const(c) => {
                    self.load_constant(*c);
                    self.store(dst);
                }
                RtArg::Smi(v) => {
                    self.load_smi(*v as i32);
                    self.store(dst);
                }
            }
        }
        self.call_native(f, RegList::new(base, args.len() as u32));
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

/// The register file's first slot
pub const REGISTER_FILE_START: i32 = -8;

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

impl ConstIdx {}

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

/// A not-yet-known bytecode position: jump targets are bound with
/// [`FnBuilder::bind`] and resolved during [`FnBuilder::finish`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Label {
    id: u32,
    origin: u32,
}

/// A try/catch range under construction: [`FnBuilder::begin_try`] anchors
/// the region start, [`FnBuilder::end_try`] its exclusive end, and
/// [`FnBuilder::handler_entry`] the pc the exception transfers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TryBlock {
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
    at: Label,
    const_idx: u32,
    /// One label per target, with the default last.
    labels: Vec<Label>,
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

/// Write one operand's narrow/wide stream bytes (the shared encoding of
/// [`emit`], for jump patching in `layout`).
fn push_operand_bytes(out: &mut Vec<u8>, kind: Operand, v: u32, scale: Scale) {
    if kind.is_signed() {
        let x = v as i32;
        match scale {
            Scale::Byte1 => {
                assert!(
                    (i8::MIN as i32..=i8::MAX as i32).contains(&x),
                    "signed operand {x} does not fit in 1 byte"
                );
                out.push(x as i8 as u8);
            }
            Scale::Byte2 => {
                assert!(
                    (i16::MIN as i32..=i16::MAX as i32).contains(&x),
                    "signed operand {x} does not fit in 2 bytes"
                );
                out.extend_from_slice(&(x as i16).to_le_bytes());
            }
        }
    } else {
        match scale {
            Scale::Byte1 => {
                assert!(v <= u8::MAX as u32, "operand {v} does not fit in 1 byte");
                out.push(v as u8);
            }
            Scale::Byte2 => {
                assert!(v <= u16::MAX as u32, "operand {v} does not fit in 2 bytes");
                out.extend_from_slice(&(v as u16).to_le_bytes());
            }
        }
    }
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

/// RAII temp scope: releases every temp allocated since creation on drop,
/// including on `?` and early return.
pub struct TempScope {
    depth: *const Cell<u32>,
    base: u32,
    mark: u32,
}

impl TempScope {
    fn depth(&self) -> &Cell<u32> {
        // SAFETY: the guard drops before the builder (see `TempScope`).
        unsafe { &*self.depth }
    }

    /// Allocate the next temporary register.
    pub fn temp(&self) -> Reg {
        let depth = self.depth();
        let index = depth.get();
        depth.set(index + 1);
        Reg(self.base as i32 + index as i32)
    }

    /// Allocate `n` consecutive temporaries and return the first.
    pub fn reserve(&self, n: u32) -> Reg {
        let base = self.temp();
        for _ in 1..n {
            self.temp();
        }
        base
    }
}

impl Drop for TempScope {
    fn drop(&mut self) {
        let depth = self.depth();
        let current = depth.get();
        debug_assert!(current >= self.mark, "temp scopes must drop LIFO");
        depth.set(current.min(self.mark));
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
    /// [`TempScope`] points here; the builder must not move while a scope lives.
    temp_depth: Cell<u32>,
    /// Most negative register operand emitted (deepest local).
    min_slot: i32,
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
            temp_depth: Cell::new(0),
            min_slot: REGISTER_FILE_START + 1,
        }
    }

    /// The first register index handed out by [`FnBuilder::temp`]: set this
    /// to one past the frontend's own locals so temps never collide.
    pub fn set_temp_base(&mut self, base: u32) {
        debug_assert_eq!(self.temp_depth.get(), 0, "temp base set with temps live");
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
    pub fn source_position(&self) -> usize {
        self.code.len()
    }

    /// Record a source range anchored at `pos`.
    pub fn record_source_at(&mut self, pos: usize, span: SourceSpan, kind: SourceEntryKind) {
        self.source_entries.push(SourceEntryRec { pos, span, kind });
    }

    /// Reserve one inline-cache `[state, handler]` feedback pair.
    pub fn new_feedback(&mut self) -> Feedback {
        let slot = self.feedback_slots;
        self.feedback_slots += 2;
        Feedback(slot)
    }

    /// Open a [`TempScope`], the only way to allocate temps.
    pub fn temp_scope(&self) -> TempScope {
        TempScope {
            // SAFETY: see the `TempScope` contract.
            depth: &self.temp_depth as *const Cell<u32>,
            base: self.temp_base,
            mark: self.temp_depth.get(),
        }
    }

    /// Store the accumulator into a fresh temporary from `temps`.
    pub fn stage_acc(&mut self, temps: &TempScope) -> Reg {
        let t = temps.temp();
        self.store(t);
        t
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

    /// Fix `label` at the next instruction's position. Every path into a
    /// bound label joins here, so accumulator knowledge is discarded.
    pub fn bind(&mut self, label: Label) {
        self.check_label(label);
        let rec = &mut self.labels[label.id as usize];
        debug_assert!(rec.bind.is_none(), "label bound twice");
        rec.bind = Some(self.code.len());
        self.acc = Acc::Unknown;
        self.last = LastOp::None;
    }

    /// Anchor the start of a try region at the next instruction.
    pub fn begin_try(&mut self) -> TryBlock {
        let id = self.handlers.len() as u32;
        self.handlers.push(HandlerRec {
            try_start: self.code.len(),
            try_end: None,
            handler_pc: None,
        });
        self.last = LastOp::None;
        TryBlock {
            id,
            origin: self.origin,
        }
    }

    /// Anchor the exclusive end of a try region. Exceptions raised at pcs
    /// in `[try_start, try_end)` transfer to the handler.
    pub fn end_try(&mut self, t: TryBlock) {
        self.check_try(t);
        let rec = &mut self.handlers[t.id as usize];
        debug_assert!(rec.try_end.is_none(), "try range ended twice");
        rec.try_end = Some(self.code.len());
        self.last = LastOp::None;
    }

    /// Anchor the handler entry: control resumes here with the exception
    /// in the accumulator.
    pub fn handler_entry(&mut self, t: TryBlock) {
        self.check_try(t);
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

    /// Load a Smi; values beyond the (widened) 16-bit operand range ride
    /// the constant pool instead.
    pub fn load_smi(&mut self, v: i32) {
        if v >= i16::MIN as i32 && v <= i16::MAX as i32 {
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

    pub fn jump(&mut self, target: Label) {
        self.emit_jump_op(Opcode::Jump, target);
    }

    /// Backward loop edge: like [`FnBuilder::jump`], but the interpreter
    /// polls GC safepoints before transferring. Must target an earlier pc.
    pub fn jump_loop(&mut self, target: Label) {
        self.emit_jump_op(Opcode::JumpLoop, target);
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
        cases: &[(i64, Label)],
        default: Label,
    ) -> Result<(), BuildError> {
        self.check_label(default);
        let mut max = min;
        for &(case, label) in cases {
            self.check_label(label);
            max = max.max(case);
        }
        let range = max
            .checked_sub(min)
            .and_then(|v| v.checked_add(1))
            .ok_or(BuildError::SwitchTooLarge)?;
        if range <= 0 || range > 0x1_0000 {
            return Err(BuildError::SwitchTooLarge);
        }
        let mut labels = vec![default; range as usize + 1];
        for &(case, label) in cases {
            debug_assert!(min <= case && case <= max);
            debug_assert_eq!(labels[(case - min) as usize], default);
            labels[(case - min) as usize] = label;
        }
        labels[range as usize] = default;
        let const_idx = self.constants.len() as u32;
        self.constants.push(Constant::SwitchTable(SwitchTable {
            min,
            targets: vec![0i32; range as usize + 1].into_boxed_slice(),
        }));
        let at = self.new_label();
        self.bind(at);
        self.emit_tracked(Opcode::SwitchInt, &[value.operand(), const_idx]);
        self.acc = Acc::Dead;
        self.last = LastOp::None;
        self.switch_tables.push(SwitchRec {
            at,
            const_idx,
            labels,
        });
        Ok(())
    }

    /// Emit an atom jump. `cases` must have unique atom names; the default
    /// is the final target.
    pub fn switch_atom(
        &mut self,
        value: Reg,
        cases: &[(Box<[u8]>, Label)],
        default: Label,
    ) -> Result<(), BuildError> {
        self.check_label(default);
        let mut labels = Vec::with_capacity(cases.len() + 1);
        let mut atoms = Vec::with_capacity(cases.len());
        for (atom, label) in cases {
            self.check_label(*label);
            atoms.push(atom.clone());
            labels.push(*label);
        }
        labels.push(default);
        let const_idx = self.constants.len() as u32;
        self.constants
            .push(Constant::AtomSwitchTable(AtomSwitchTable {
                atoms: atoms.into_boxed_slice(),
                targets: vec![0i32; labels.len()].into_boxed_slice(),
            }));
        let at = self.new_label();
        self.bind(at);
        self.emit_tracked(Opcode::SwitchAtom, &[value.operand(), const_idx]);
        self.acc = Acc::Dead;
        self.last = LastOp::None;
        self.switch_tables.push(SwitchRec {
            at,
            const_idx,
            labels,
        });
        Ok(())
    }

    pub fn jump_if_truthy(&mut self, target: Label) {
        self.emit_cond_jump(Opcode::JumpIfTruthy, target);
    }

    pub fn jump_if_falsy(&mut self, target: Label) {
        self.emit_cond_jump(Opcode::JumpIfFalsy, target);
    }

    /// A conditional jump fuses with a directly preceding comparison
    /// into [`Opcode::CompareJump`].
    fn emit_cond_jump(&mut self, plain: Opcode, target: Label) {
        self.check_label(target);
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

    pub fn jump_if_not_undefined(&mut self, target: Label) {
        self.emit_jump_op(Opcode::JumpIfNotUndefined, target);
    }

    pub fn jump_if_nullish(&mut self, target: Label) {
        self.emit_jump_op(Opcode::JumpIfNullish, target);
    }

    pub fn jump_if_not_nullish(&mut self, target: Label) {
        self.emit_jump_op(Opcode::JumpIfNotNullish, target);
    }

    // -- exceptions ----------------------------------------------------------------------

    /// Return the accumulator to the caller.
    pub fn ret(&mut self) {
        self.emit_tracked(Opcode::Return, &[]);
        self.acc = Acc::Dead;
    }

    acc_terminal!(throw, Throw);

    // -- escape hatch ----------------------------------------------------------------------

    /// Emit an instruction by raw opcode and operands, with generic
    /// accumulator/register tracking only. Jumps and `Wide` are rejected:
    /// they need label bookkeeping the raw path cannot provide.
    pub fn raw(&mut self, op: Opcode, operands: &[u32]) {
        debug_assert!(
            !matches!(
                op,
                Opcode::Wide
                    | Opcode::Jump
                    | Opcode::JumpLoop
                    | Opcode::JumpIfTruthy
                    | Opcode::JumpIfFalsy
                    | Opcode::JumpIfNotUndefined
                    | Opcode::JumpIfNullish
                    | Opcode::JumpIfNotNullish
            ),
            "{op:?} must go through the label/jump methods"
        );
        self.emit_tracked(op, operands);
    }

    /// Record one `this.<name> = ...` store seen in the body: a hint for
    /// how many property slots a constructed instance will need.
    pub fn note_this_property(&mut self) {
        self.expected_slots = self.expected_slots.saturating_add(1);
    }

    /// Resolve labels, lay out the final code (widening long jumps), and
    /// freeze the function.
    pub fn finish(mut self, meta: FunctionMeta) -> Result<Function, BuildError> {
        if self.temp_depth.get() != 0 {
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

        let handlers = self
            .handlers
            .iter()
            .enumerate()
            .map(|(i, _)| HandlerEntry {
                try_start: handler_out[i][0],
                try_end: handler_out[i][1],
                handler_pc: handler_out[i][2],
            })
            .collect();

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
                    .any(|(kind, &operand)| {
                        if kind.is_signed() {
                            !(i8::MIN as i32..=i8::MAX as i32).contains(&(operand as i32))
                        } else {
                            operand > u8::MAX as u32
                        }
                    });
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
                    push_operand_bytes(&mut out, kind, operand, scale);
                }
                match scale {
                    Scale::Byte2 => {
                        let off = i16::try_from(offset).map_err(|_| BuildError::JumpOutOfRange)?;
                        out.extend_from_slice(&off.to_le_bytes());
                    }
                    Scale::Byte1 => out.push(offset as i8 as u8),
                }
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

    fn emit_jump_op(&mut self, op: Opcode, target: Label) {
        self.emit_jump_with_prefix(op, &[], target);
    }

    /// Emit a jump whose operands are `prefix..` followed by the final
    /// offset (a label fixup, widened at finish). The placeholder is the
    /// narrow encoding with a zero offset.
    fn emit_jump_with_prefix(&mut self, op: Opcode, prefix: &[u32], target: Label) {
        self.check_label(target);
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

    fn check_label(&self, label: Label) {
        debug_assert_eq!(
            label.origin, self.origin,
            "label created by a different FnBuilder"
        );
        debug_assert!(
            (label.id as usize) < self.labels.len(),
            "label id out of range"
        );
    }

    fn check_try(&self, t: TryBlock) {
        debug_assert_eq!(
            t.origin, self.origin,
            "try block created by a different FnBuilder"
        );
        debug_assert!(
            (t.id as usize) < self.handlers.len(),
            "try block id out of range"
        );
    }
}
