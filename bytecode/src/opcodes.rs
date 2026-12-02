use crate::{Operand, Scale};

/// Which table an [`Operand::Index`] operand addresses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexKind {
    /// The function's constant pool.
    ConstantPool,
    /// The function's feedback vector (`[state, handler]` pairs).
    Feedback,
    /// Not statically checkable (e.g. context slots, bounded by the
    /// runtime scope chain).
    Unchecked,
}

/// Packed per-operand metadata for the interpreter's decode tables:
/// `0` = no such operand, otherwise low 4 bits = byte offset from the
/// first operand byte PLUS ONE (so `0` stays the "absent" marker),
/// bit 4 = two-byte operand, bit 5 = signed.
const fn pack_row(kinds: &[Operand], wide: bool) -> [u8; 5] {
    let mut row = [0u8; 5];
    let mut off = 0usize;
    let mut i = 0;
    while i < kinds.len() {
        let k = kinds[i];
        let size = k.size_in_stream(if wide { Scale::Byte2 } else { Scale::Byte1 });
        row[i] = (off + 1) as u8
            | if size == 2 { 0x10 } else { 0 }
            | if k.is_signed() { 0x20 } else { 0 };
        off += size;
        i += 1;
    }
    row
}

/// Total operand bytes after the (already peeled) opcode byte.
const fn total_size(kinds: &[Operand], wide: bool) -> u8 {
    let mut n = 0usize;
    let mut i = 0;
    while i < kinds.len() {
        n += kinds[i].size_in_stream(if wide { Scale::Byte2 } else { Scale::Byte1 });
        i += 1;
    }
    n as u8
}

macro_rules! define_opcodes {
    // -- per-entry expansion helpers ---------------------------------------
    (@reads) => { false };
    (@reads none) => { false };
    (@reads reads) => { true };
    (@reads writes) => { false };
    (@reads reads_writes) => { true };
    (@writes) => { false };
    (@writes none) => { false };
    (@writes reads) => { false };
    (@writes writes) => { true };
    (@writes reads_writes) => { true };
    (@wreg) => { None };
    (@wreg $n:literal) => { Some($n) };
    (@ikinds) => { &[] };
    (@ikinds $($i:ident),+ $(,)?) => { &[$(IndexKind::$i),+] };

    // -- the table -----------------------------------------------------------
    ($(
        $(#[$meta:meta])*
        $name:ident {
            operands: [$($operand:ident),* $(,)?]
            $(, acc: $acc:ident)?
            $(, writes_reg: $wr:literal)?
            $(, indices: [$($index:ident),* $(,)?])?
            $(,)?
        }
    ),* $(,)?) => {
        #[repr(u8)]
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum Opcode {
            $($(#[$meta])* $name),*
        }

        impl Opcode {
            pub const fn from_byte(byte: u8) -> Option<Self> {
                Some(match byte {
                    $(b if b == Self::$name as u8 => Self::$name,)*
                    _ => return None,
                })
            }

            pub const fn operands(self) -> &'static [Operand] {
                match self {
                    $(Self::$name => &[$(Operand::$operand),*],)*
                }
            }

            /// The instruction reads the implicit accumulator.
            pub const fn reads_acc(self) -> bool {
                match self {
                    $(Self::$name => define_opcodes!(@reads $($acc)?),)*
                }
            }

            /// The instruction overwrites the implicit accumulator.
            pub const fn writes_acc(self) -> bool {
                match self {
                    $(Self::$name => define_opcodes!(@writes $($acc)?),)*
                }
            }

            /// The operand index of the register this opcode writes, if any.
            pub const fn written_reg(self) -> Option<usize> {
                match self {
                    $(Self::$name => define_opcodes!(@wreg $($wr)?),)*
                }
            }

            /// Which table each operand addresses, parallel to
            /// [`Opcode::operands`] (non-`Index` operands are
            /// [`IndexKind::Unchecked`]).
            pub const fn index_kinds(self) -> &'static [IndexKind] {
                match self {
                    $(Self::$name => define_opcodes!(@ikinds $($($index),*)?)),*
                }
            }

            pub const fn size(self, scale: Scale) -> usize {
                let ops = self.operands();
                let mut size = 1usize;

                let mut i = 0;
                while i < ops.len() {
                    size += ops[i].size_in_stream(scale);
                    i += 1;
                }
                size
            }

            /// # Safety
            /// `byte` must be a valid opcode discriminant — the
            /// interpreter only walks streams that passed `validate`.
            pub const unsafe fn from_byte_unchecked(byte: u8) -> Self {
                debug_assert!(Self::from_byte(byte).is_some());
                unsafe { core::mem::transmute::<u8, Self>(byte) }
            }
        }

        /// Packed decode rows (see [`pack_row`]), narrow and wide scale,
        /// indexed by opcode discriminant (dense by construction: every
        /// valid discriminant indexes in range).
        pub static OPERAND_ROWS_NARROW: &[[u8; 5]] =
            &[$(pack_row(&[$(Operand::$operand),*], false)),*];
        pub static OPERAND_ROWS_WIDE: &[[u8; 5]] =
            &[$(pack_row(&[$(Operand::$operand),*], true)),*];
        /// Total operand bytes per instruction, narrow and wide scale.
        pub static OPERAND_SIZES_NARROW: &[u8] =
            &[$(total_size(&[$(Operand::$operand),*], false)),*];
        pub static OPERAND_SIZES_WIDE: &[u8] =
            &[$(total_size(&[$(Operand::$operand),*], true)),*];

        // `indices` must stay parallel to `operands`.
        const _: () = {
            $(
                assert!(
                    Opcode::$name.operands().len() == Opcode::$name.index_kinds().len(),
                    "index kinds must be parallel to operands"
                );
            )*
        };
    };
}

define_opcodes! {
    Wide { operands: [], indices: [] },
    Return { operands: [], acc: reads, indices: [] },

    // -- accumulator loads -------------------------------------------------
    Load { operands: [Register], acc: writes, indices: [Unchecked] },        // reg -> acc
    LoadSmi { operands: [Immediate], acc: writes, indices: [Unchecked] },    // imm -> acc
    LoadConstant { operands: [Index], acc: writes, indices: [ConstantPool] }, // idx -> acc

    // well-known singletons: the hottest loaded values skip the
    // constant-pool round trip (1-byte instructions, no pool slot)
    LoadZero { operands: [], acc: writes, indices: [] },      // -> acc (Smi 0)
    LoadUndefined { operands: [], acc: writes, indices: [] }, // -> acc
    LoadNull { operands: [], acc: writes, indices: [] },      // -> acc
    LoadTrue { operands: [], acc: writes, indices: [] },      // -> acc
    LoadFalse { operands: [], acc: writes, indices: [] },     // -> acc
    /// acc = TheHole (TDZ staging of non-simple parameter lists)
    LoadHole { operands: [], acc: writes, indices: [] },      // -> acc

    LoadGlobal { operands: [Index, Index], acc: writes, indices: [ConstantPool, Feedback] }, // idx (constant pool name) idx (feedback) -> acc
    /// typeof on an unresolved global yields "undefined" instead of throwing
    LoadGlobalNoThrow { operands: [Index, Index], acc: writes, indices: [ConstantPool, Feedback] },

    // dynamic name resolution (direct eval) walks the frame context chain
    // by name through the runtime functions Load/StoreDynamicName
    LoadNamedProperty { operands: [Register, Index, Index], acc: writes, indices: [Unchecked, ConstantPool, Feedback] }, // reg (obj) idx (constant pool index string) idx (feedback) -> acc
    /// Own enumerable data slot only; accessors, parents, and prototypes are holes.
    LoadOwnSlotOrHole { operands: [Register, Index], acc: writes, indices: [Unchecked, ConstantPool] },
    /// Number of non-index own enumerable data slots.
    OwnSlotCount { operands: [Register], acc: writes, indices: [Unchecked] },
    LoadKeyedProperty { operands: [Register, Index], acc: reads_writes, indices: [Unchecked, Feedback] }, // reg (obj) idx (feedback); key in acc -> acc

    LoadIndexed { operands: [Register, Index], acc: reads_writes, indices: [Unchecked, Feedback] },
    /// Array element load that reports a hole/missing element as hole.
    LoadIndexedOrHole { operands: [Register, Index], acc: reads_writes, indices: [Unchecked, Feedback] },

    /// new.target of the current frame (undefined for plain calls)
    LoadNewTarget { operands: [], acc: writes, indices: [] }, // -> acc

    // -- stores ------------------------------------------------------------
    Store { operands: [Register], acc: reads, writes_reg: 0, indices: [Unchecked] }, // acc -> reg
    StoreGlobal { operands: [Index, Index], acc: reads, indices: [ConstantPool, Feedback] }, // acc -> idx (constant pool name) idx (feedback)

    StoreNamedProperty { operands: [Register, Index, Index], acc: reads, indices: [Unchecked, ConstantPool, Feedback] }, // acc -> reg (obj) idx (constant pool index string) idx (feedback)
    /// write-through variant: inherited data properties are written at the
    /// holder, never shadowed on the receiver
    StoreNamedPropertyNoShadow { operands: [Register, Index, Index], acc: reads, indices: [Unchecked, ConstantPool, Feedback] },

    /// acc -> reg (obj) idx (constant pool name): append a named parent to
    /// the object's parent list. Parents are stored as inline
    /// `[name, parent, ...]` pairs, one [[Prototype]] array per object —
    /// one parent or many, always the pair encoding. Creates no slot.
    AddParent { operands: [Register, Index], acc: reads, indices: [Unchecked, ConstantPool] },

    StoreKeyedProperty { operands: [Register, Register, Index], acc: reads, indices: [Unchecked, Unchecked, Feedback] }, // acc -> reg (obj) reg (key) idx (feedback)
    StoreKeyedPropertyNoShadow { operands: [Register, Register, Index], acc: reads, indices: [Unchecked, Unchecked, Feedback] },

    StoreIndexed { operands: [Register, Register, Index], acc: reads, indices: [Unchecked, Unchecked, Feedback] },

    /// Own data-property define for a constant-pool name. Literal slots
    /// use this instead of `StoreNamedProperty`: inherited properties and
    /// non-writable function metadata are redefined, never assigned.
    DefineNamedOwnProperty { operands: [Register, Index, UImmediate, Index], acc: reads, indices: [Unchecked, ConstantPool, Unchecked, Feedback] }, // acc -> reg (obj) idx (name) uimm (flags) idx (feedback)
    /// Own data-property define with the key in a register.
    DefineKeyedOwnProperty { operands: [Register, Register, UImmediate, Index], acc: reads, indices: [Unchecked, Unchecked, Unchecked, Feedback] }, // acc -> reg (obj) reg (key) uimm (flags) idx (feedback)

    /// Array-literal element define at a sequential immediate index.
    StoreInArrayLiteral { operands: [Register, UImmediate, Index], acc: reads, indices: [Unchecked, Unchecked, Feedback] }, // acc -> reg (array) uimm (index) idx (feedback)


    Move { operands: [Register, Register], writes_reg: 0, indices: [Unchecked, Unchecked] }, // reg (dst) <- reg (src)

    // -- contexts ----------------------------------------------------------
    LoadContextSlot { operands: [Index, UImmediate], acc: writes, indices: [Unchecked, Unchecked] },  // idx (slot) uimm (depth) -> acc; from the frame context
    StoreContextSlot { operands: [Index, UImmediate], acc: reads, indices: [Unchecked, Unchecked] },  // acc -> idx (slot) uimm (depth); frame context

    CreateFunctionContext { operands: [Index], acc: writes, indices: [ConstantPool] }, // idx (constants: the scope's ScopeInfo) -> acc; outer = frame context
    CreateBlockContext { operands: [UImmediate], acc: writes, indices: [Unchecked] },  // uimm (slot count) -> acc; outer = frame context
    PushContext { operands: [Register], acc: reads, writes_reg: 0, indices: [Unchecked] }, // acc (context) -> frame context; reg <- old context
    PopContext { operands: [Register], indices: [Unchecked] },                       // reg (context) -> frame context
    ThrowReferenceErrorIfHole { operands: [], acc: reads, indices: [] },             // acc -> throw ReferenceError if the hole

    // the frame's current context (PushContext/PopContext operand value);
    // lets the compiler snapshot it for absolute restores (try handlers)
    LoadContext { operands: [], acc: writes, indices: [] }, // -> acc

    // -- calls -------------------------------------------------------------

    // for methods the `self` is the first element in the reglist
    Call { operands: [Register, RegisterListStart, RegisterCount, Index], acc: writes, indices: [Unchecked, Unchecked, Unchecked, Feedback] }, // reg (callee) reglist (base) regcount (count) idx (feedback) -> acc
    CallNoFeedback { operands: [Register, RegisterListStart, RegisterCount], acc: writes, indices: [Unchecked, Unchecked, Unchecked] },
    /// Write whether the register holds the current frame's callable.
    TailGuard { operands: [Register], acc: writes, indices: [Unchecked] },
    /// Test a value against a primitive kind or a type object's map.
    TestType { operands: [Register, Register, UImmediate, Index], acc: writes, indices: [Unchecked, Unchecked, Unchecked, Feedback] },
    /// Load an array/string length with a `length`/`size` property fallback.
    LoadLength { operands: [Register, Index], acc: writes, indices: [Unchecked, Feedback] },
    CallNative { operands: [Index, RegisterListStart, RegisterCount], acc: writes, indices: [Unchecked, Unchecked, Unchecked] }, // idx (native function index) reglist (base) regcount (count) -> acc

    Construct { operands: [Register, RegisterListStart, RegisterCount], acc: writes, indices: [Unchecked, Unchecked, Unchecked] }, // reg (callee) reglist (base) regcount (count) -> acc (constructed object)

    // -- literals and closures --------------------------------------------
    CreateEmptyObjectLiteral { operands: [], acc: writes, indices: [] }, // -> acc (object_initial_map, no slots)
    /// Clone the shape cached at the literal site once it is warm; cold
    /// sites allocate an empty object like `CreateEmptyObjectLiteral`.
    CreateObjectLiteral { operands: [Index], acc: writes, indices: [Feedback] },
    /// Publish the shape produced by the preceding literal property stores.
    FinalizeObjectLiteral { operands: [Register, Index], acc: reads, indices: [Unchecked, Feedback] },
    CreateEmptyArrayLiteral { operands: [], acc: writes, indices: [] },  // -> acc (js_array_map, empty elements)
    /// `acc = []` with the elements backing store pre-sized to the
    /// operand capacity (filled with holes, `length` 0): literal element
    /// stores then append within headroom instead of reallocating.
    CreateSizedArrayLiteral { operands: [UImmediate], acc: writes, indices: [Unchecked] },
    /// Collect frame arguments from `first` into a fresh array.
    CreateRestParameter { operands: [UImmediate], acc: writes, indices: [Unchecked] },

    CreateClosure { operands: [Index], acc: writes, indices: [ConstantPool] }, // idx -> acc

    /// the currently executing closure (frame callable)
    LoadCurrentClosure { operands: [], acc: writes, indices: [] }, // -> acc

    Add { operands: [Register], acc: reads_writes, indices: [Unchecked] },
    Sub { operands: [Register], acc: reads_writes, indices: [Unchecked] },
    Mul { operands: [Register], acc: reads_writes, indices: [Unchecked] },
    Div { operands: [Register], acc: reads_writes, indices: [Unchecked] },
    Mod { operands: [Register], acc: reads_writes, indices: [Unchecked] },
    Exp { operands: [Register], acc: reads_writes, indices: [Unchecked] },
    BitwiseOr { operands: [Register], acc: reads_writes, indices: [Unchecked] },
    BitwiseXor { operands: [Register], acc: reads_writes, indices: [Unchecked] },
    BitwiseAnd { operands: [Register], acc: reads_writes, indices: [Unchecked] },
    ShiftLeft { operands: [Register], acc: reads_writes, indices: [Unchecked] },
    ShiftRight { operands: [Register], acc: reads_writes, indices: [Unchecked] },
    ShiftRightLogical { operands: [Register], acc: reads_writes, indices: [Unchecked] },

    // -- immediate binary arithmetic: acc = reg op imm ---
    AddImmediate { operands: [Register, Immediate], acc: writes, indices: [Unchecked, Unchecked] },
    SubImmediate { operands: [Register, Immediate], acc: writes, indices: [Unchecked, Unchecked] },
    MulImmediate { operands: [Register, Immediate], acc: writes, indices: [Unchecked, Unchecked] },
    DivImmediate { operands: [Register, Immediate], acc: writes, indices: [Unchecked, Unchecked] },
    ModImmediate { operands: [Register, Immediate], acc: writes, indices: [Unchecked, Unchecked] },
    ExpImmediate { operands: [Register, Immediate], acc: writes, indices: [Unchecked, Unchecked] },
    BitwiseOrImmediate { operands: [Register, Immediate], acc: writes, indices: [Unchecked, Unchecked] },
    BitwiseXorImmediate { operands: [Register, Immediate], acc: writes, indices: [Unchecked, Unchecked] },
    BitwiseAndImmediate { operands: [Register, Immediate], acc: writes, indices: [Unchecked, Unchecked] },
    ShiftLeftImmediate { operands: [Register, Immediate], acc: writes, indices: [Unchecked, Unchecked] },
    ShiftRightImmediate { operands: [Register, Immediate], acc: writes, indices: [Unchecked, Unchecked] },
    ShiftRightLogicalImmediate { operands: [Register, Immediate], acc: writes, indices: [Unchecked, Unchecked] },

    // -- control flow (jumps and branches) ----------------------------------
    Jump { operands: [Immediate], indices: [Unchecked] },     // imm (offset)
    /// Dense integer switch: `reg` selects a relative target from the
    /// `Constant::SwitchTable`; entries are `[min, offsets..., default]`.
    SwitchInt { operands: [Register, Index], indices: [Unchecked, ConstantPool] },
    /// Atom jump: `reg` selects a relative target from an
    /// `Constant::AtomSwitchTable` by its intern id.
    SwitchAtom { operands: [Register, Index], indices: [Unchecked, ConstantPool] },
    /// `acc = array[reg..]`: copy a real array's tail into a fresh array.
    ArraySlice { operands: [Register, UImmediate], acc: writes, indices: [Unchecked, Unchecked] },
    JumpLoop { operands: [Immediate], indices: [Unchecked] }, // imm (negative offset); safepoint-polls before jumping

    JumpIfTruthy { operands: [Immediate], acc: reads, indices: [Unchecked] }, // imm; jump if ToBoolean(acc) == true
    JumpIfFalsy { operands: [Immediate], acc: reads, indices: [Unchecked] },  // imm; jump if ToBoolean(acc) == false

    /// jump unless acc is `undefined` (pattern/param default guards)
    JumpIfNotUndefined { operands: [Immediate], acc: reads, indices: [Unchecked] },


    // -- tests and comparisons ---------------------------------------------
    TestReferenceEqual { operands: [Register], acc: reads_writes, indices: [Unchecked] }, // reg; acc = true singleton iff bits(reg) == bits(acc), else false

    TestTypeof { operands: [], acc: reads_writes, indices: [] }, // -> acc = interned type string
    Negate { operands: [], acc: reads_writes, indices: [] },     // -> acc = -acc (Smi fast path, -0.0 preserved, else ToNumber)
    InstanceOf { operands: [Register], acc: reads_writes, indices: [Unchecked] }, // reg; acc = acc instanceof reg

    // comparisons: acc = acc op reg, yielding the true/false singleton
    EqualStrict { operands: [Register], acc: reads_writes, indices: [Unchecked] },        // reg; ES Strict Equality Comparison (===)
    Equal { operands: [Register], acc: reads_writes, indices: [Unchecked] },              // reg; ES IsLooselyEqual (==)
    LessThan { operands: [Register], acc: reads_writes, indices: [Unchecked] },           // reg; ES Abstract Relational Comparison <
    LessThanOrEqual { operands: [Register], acc: reads_writes, indices: [Unchecked] },    // reg; <=
    GreaterThan { operands: [Register], acc: reads_writes, indices: [Unchecked] },        // reg; >
    GreaterThanOrEqual { operands: [Register], acc: reads_writes, indices: [Unchecked] }, // reg; >=

    // -- superinstructions (builder-fused pairs) -----------------------------
    /// Fused compare + conditional jump: `acc = compare(acc, reg)`, then
    /// jump when the result's truthiness matches the polarity encoded in
    /// the kind operand (`cmp * 2 + jump_if_falsy`). cmp: 0 `==`, 1 `===`,
    /// 2 `<`, 3 `<=`, 4 `>`, 5 `>=`.
    CompareJump { operands: [Register, UImmediate, Immediate], acc: reads_writes, indices: [Unchecked, Unchecked, Unchecked] },
    /// Fused load-immediate + keyed element read: `acc = reg[idx]`, with
    /// the element-IC feedback slot.
    LoadElementImm { operands: [Register, UImmediate, Index], acc: writes, indices: [Unchecked, Unchecked, Feedback] },

    // exception handling
    Throw { operands: [], acc: reads, indices: [] }, // acc -> pending exception

    /// `regs[r] = ToNumeric(regs[r]) ± 1` in place; acc becomes the numeric
    /// *old* value (postfix semantics). Prefix forms follow with a `Load`.
    IncLoc { operands: [Register], acc: writes, writes_reg: 0, indices: [Unchecked] },
    DecLoc { operands: [Register], acc: writes, writes_reg: 0, indices: [Unchecked] },

    /// `regs[dst] = regs[dst] + regs[src]` in place; acc becomes the result.
    AddLoc { operands: [Register, Register], acc: writes, writes_reg: 0, indices: [Unchecked, Unchecked] },
    /// `regs[dst] = regs[dst] - regs[src]` in place; acc becomes the result.
    SubLoc { operands: [Register, Register], acc: writes, writes_reg: 0, indices: [Unchecked, Unchecked] },
    /// Keyed read with the key in a register: `acc = regs[recv][regs[key]]`.
    LoadKeyedPropertyReg { operands: [Register, Register, Index], acc: writes, indices: [Unchecked, Unchecked, Feedback] },

    CallFunction0 { operands: [Register, Index], acc: writes, indices: [Unchecked, Feedback] },                              // callee, fb -> acc
    CallFunction1 { operands: [Register, Register, Index], acc: writes, indices: [Unchecked, Unchecked, Feedback] },          // callee, arg0, fb -> acc
    CallFunction2 { operands: [Register, Register, Register, Index], acc: writes, indices: [Unchecked, Unchecked, Unchecked, Feedback] }, // callee, arg0, arg1, fb -> acc


    CallMethod0 { operands: [Register, Register, Index], acc: writes, indices: [Unchecked, Unchecked, Feedback] },                              // callee, receiver, fb -> acc
    CallMethod1 { operands: [Register, Register, Register, Index], acc: writes, indices: [Unchecked, Unchecked, Unchecked, Feedback] },          // callee, receiver, arg0, fb -> acc
    CallMethod2 { operands: [Register, Register, Register, Register, Index], acc: writes, indices: [Unchecked, Unchecked, Unchecked, Unchecked, Feedback] }, // callee, receiver, arg0, arg1, fb -> acc

    /// jump when acc is `undefined` or `null` (`??=` short-circuit)
    JumpIfNullish { operands: [Immediate], acc: reads, indices: [Unchecked] },

    /// OrdinaryCallBindThis for a non-strict function: convert the receiver
    /// in place (nullish -> global object, primitive -> wrapper).
    BindThis { operands: [], indices: [] },

    /// `receiver[name](arg)`: the receiver's operator method. The method
    /// lookup is cached on the receiver map; the call target resolves
    /// directly (no second feedback site). `acc` receives the result.
    /// Kette-only; JavaScript keeps the dedicated arithmetic opcodes.
    BinaryOp { operands: [Register, Register, Register, Index, Index], acc: writes, indices: [Unchecked, Unchecked, Unchecked, ConstantPool, Feedback] }, // callee, receiver, arg, name, load fb
    /// `receiver[name]()`: the unary form of [`Opcode::BinaryOp`].
    UnaryOp { operands: [Register, Register, Index, Index], acc: writes, indices: [Unchecked, Unchecked, ConstantPool, Feedback] }, // callee, receiver, name, load fb

}
