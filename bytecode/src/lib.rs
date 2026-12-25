mod builder;
mod disasm;
mod opcodes;
mod program;
mod validate;

pub use builder::{
    BoundLabel, BuildError, ConstIdx, EndedTry, Feedback, FnBuilder, FunctionMeta, JumpTarget,
    Label, OpenTry, REGISTER_FILE_START, Reg, RegList, RtArg, TempScope,
};
pub use disasm::{disassemble, disassemble_function};
pub use opcodes::{OPERAND_SIZES_NARROW, OPERAND_SIZES_WIDE, Opcode};

/// Primitive kinds accepted by [`Opcode::TestType`]; `User` compares maps.
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestTypeKind {
    Object = 0,
    Array = 1,
    String = 2,
    Number = 3,
    Boolean = 4,
    Null = 5,
    Undefined = 6,
    Function = 7,
    User = 8,
    IntoArray = 9,
    Tuple = 10,
}
pub use program::{
    AtomSwitchTable, CallableKind, Constant, FrontendDiagnostic, FrontendError, FrontendErrorKind,
    Function, FunctionId, GlobalDeclarations, GlobalFunctionDecl, HandlerEntry, HandlerKind,
    Program, RestartMeta, ScopeLayout, ScopeLocal, SourceEntry, SourceEntryKind, SourceInfo,
    SourceMode, SourceSpan, SwitchTable,
};
pub use validate::{ValidationError, validate, validate_function};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum PropertyFlags {
    /// the data value is not writable
    ReadOnly = 1 << 0,
    /// the property is not enumerable
    DontEnum = 1 << 1,
    /// the property is not configurable
    DontDelete = 1 << 2,
    /// acc holds an `AccessorPair` (get/set) instead of a data value
    Accessor = 1 << 3,
}

impl PropertyFlags {
    /// The operand encoding of this attribute.
    pub const fn bits(self) -> u32 {
        self as u32
    }
}

impl core::ops::BitOr for PropertyFlags {
    type Output = u32;
    fn bitor(self, rhs: Self) -> u32 {
        self.bits() | rhs.bits()
    }
}

impl core::ops::BitOr<PropertyFlags> for u32 {
    type Output = u32;
    fn bitor(self, rhs: PropertyFlags) -> Self::Output {
        self | rhs.bits()
    }
}

/// `Store*PropertyToSuper` semantics-flag operand: ES stores shadow
/// inherited data properties on `this`; the alternative write-through
/// variant writes at the holder (Self-style semantics).
pub const SUPER_STORE_WRITE_THROUGH: u32 = 1;

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Operand {
    Register,          // scalable, signed (negative indices are parameters)
    RegisterListStart, // first register of a start+count range; scalable, signed
    RegisterCount,     // UImmediate (scales with the stream like the rest)
    Immediate,         // scalable, signed
    UImmediate,        // scalable
    Index,             // scalable
}

impl Operand {
    pub const fn size_in_stream(self, scale: Scale) -> usize {
        // Every operand widens with the stream. Keeping `RegisterCount`
        // scalable lets the interpreter use a uniform `base + I * STRIDE`
        // operand stride (and `STRIDE * operands().len()` instruction
        // sizing) in both encodings, at the cost of one extra byte per
        // call in the wide form.
        scale as usize
    }

    pub const fn is_signed(self) -> bool {
        use Operand::*;
        matches!(self, Register | RegisterListStart | Immediate)
    }

    pub const fn fits(self, v: u32, scale: Scale) -> bool {
        if self.is_signed() {
            let x = v as i32;
            match scale {
                Scale::Byte1 => x >= i8::MIN as i32 && x <= i8::MAX as i32,
                Scale::Byte2 => x >= i16::MIN as i32 && x <= i16::MAX as i32,
            }
        } else {
            match scale {
                Scale::Byte1 => v <= u8::MAX as u32,
                Scale::Byte2 => v <= u16::MAX as u32,
            }
        }
    }

    pub fn encode(self, out: &mut Vec<u8>, v: u32, scale: Scale) {
        assert!(
            self.fits(v, scale),
            "operand {v} does not fit in {} byte(s)",
            scale as usize
        );
        match scale {
            Scale::Byte1 => out.push(v as u8),
            Scale::Byte2 => out.extend_from_slice(&(v as u16).to_le_bytes()),
        }
    }
}

/// A lazy cursor over one instruction's operands: values are read
/// straight from the operand slice on access.
#[derive(Clone, Copy)]
pub struct Operands<'c> {
    bytes: &'c [u8],
    op: Opcode,
    scale: Scale,
}

impl<'c> Operands<'c> {
    /// Read operand `i` from the stream.
    #[inline(always)]
    fn read(&self, i: usize) -> u32 {
        let kind = self.op.operands()[i];
        let off = i * self.scale as usize;
        match self.scale {
            Scale::Byte1 => {
                let b = self.bytes[off] as u32;
                if kind.is_signed() {
                    (b as i8) as i32 as u32
                } else {
                    b
                }
            }
            Scale::Byte2 => {
                let w = u16::from_le_bytes([self.bytes[off], self.bytes[off + 1]]) as u32;
                if kind.is_signed() {
                    (w as i16) as i32 as u32
                } else {
                    w
                }
            }
        }
    }

    #[inline]
    pub fn reg(&self, i: usize) -> i32 {
        self.read(i) as i32
    }

    #[inline]
    pub fn reg_list(&self, i: usize) -> i32 {
        self.read(i) as i32
    }

    #[inline]
    pub fn reg_count(&self, i: usize) -> usize {
        self.read(i) as usize
    }

    #[inline]
    pub fn imm(&self, i: usize) -> i32 {
        self.read(i) as i32
    }

    #[inline]
    pub fn uimm(&self, i: usize) -> u32 {
        self.read(i)
    }

    #[inline]
    pub fn idx(&self, i: usize) -> usize {
        self.read(i) as usize
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Scale {
    Byte1 = 1, // default
    Byte2 = 2, // wide
}

pub fn emit(code: &mut Vec<u8>, op: Opcode, operands: &[u32]) {
    let kinds = op.operands();
    assert_eq!(kinds.len(), operands.len(), "operand count mismatch");

    let wide = kinds
        .iter()
        .zip(operands)
        .any(|(&kind, &value)| !kind.fits(value, Scale::Byte1));
    let scale = if wide { Scale::Byte2 } else { Scale::Byte1 };
    if wide {
        code.push(Opcode::Wide as u8);
    }
    code.push(op as u8);

    for (&kind, &value) in kinds.iter().zip(operands) {
        kind.encode(code, value, scale);
    }
}

/// Fallible decode: `None` on an unknown opcode byte, a nested `Wide`,
/// or a stream that ends inside an instruction.
pub fn try_decode<'c>(code: &'c [u8], mut pc: usize) -> Option<(Opcode, Operands<'c>, usize)> {
    let mut byte = *code.get(pc)?;
    pc += 1;
    let wide = byte == Opcode::Wide as u8;
    if wide {
        byte = *code.get(pc)?;
        if byte == Opcode::Wide as u8 {
            return None;
        }
        pc += 1;
    }
    let op = Opcode::from_byte(byte)?;
    let idx = op as usize;
    let size = (if wide {
        opcodes::OPERAND_SIZES_WIDE
    } else {
        opcodes::OPERAND_SIZES_NARROW
    })[idx] as usize;
    let end = pc.checked_add(size)?;
    let bytes = code.get(pc..end)?;
    let scale = if wide { Scale::Byte2 } else { Scale::Byte1 };
    Some((op, Operands { bytes, op, scale }, end))
}

pub fn jump_target(pc: usize, offset: i32) -> usize {
    pc.wrapping_add_signed(offset as isize)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn operand_fits_and_encode_roundtrip() {
        assert!(Operand::Register.fits((-128i32) as u32, Scale::Byte1));
        assert!(Operand::Register.fits(127, Scale::Byte1));
        assert!(!Operand::Register.fits((-129i32) as u32, Scale::Byte1));
        assert!(!Operand::Register.fits(128, Scale::Byte1));
        assert!(Operand::Register.fits((-32768i32) as u32, Scale::Byte2));
        assert!(Operand::Register.fits(32767, Scale::Byte2));
        assert!(!Operand::Register.fits((-32769i32) as u32, Scale::Byte2));

        assert!(Operand::Index.fits(0, Scale::Byte1));
        assert!(Operand::Index.fits(255, Scale::Byte1));
        assert!(!Operand::Index.fits(256, Scale::Byte1));
        assert!(Operand::Index.fits(65535, Scale::Byte2));
        assert!(!Operand::Index.fits(65536, Scale::Byte2));

        let mut code = Vec::new();
        emit(&mut code, Opcode::LoadSmi, &[(-10i32) as u32]);
        emit(&mut code, Opcode::LoadSmi, &[(-500i32) as u32]);
        emit(
            &mut code,
            Opcode::LoadNamedProperty,
            &[(-8i32) as u32, 300, 2],
        );

        let (op0, ops0, pc1) = try_decode(&code, 0).unwrap();
        assert_eq!(op0, Opcode::LoadSmi);
        assert_eq!(ops0.imm(0), -10);
        assert_eq!(pc1, 2);

        let (op1, ops1, pc2) = try_decode(&code, pc1).unwrap();
        assert_eq!(op1, Opcode::LoadSmi);
        assert_eq!(ops1.imm(0), -500);
        assert_eq!(pc2, 6);

        let (op2, ops2, pc3) = try_decode(&code, pc2).unwrap();
        assert_eq!(op2, Opcode::LoadNamedProperty);
        assert_eq!(ops2.reg(0), -8);
        assert_eq!(ops2.idx(1), 300);
        assert_eq!(ops2.idx(2), 2);
        assert_eq!(pc3, code.len());
    }

    #[test]
    fn try_decode_rejects_nested_wide_and_truncation() {
        assert!(try_decode(&[Opcode::Wide as u8, Opcode::Wide as u8], 0).is_none());
        assert!(
            try_decode(
                &[Opcode::Wide as u8, Opcode::Wide as u8, Opcode::Return as u8],
                0
            )
            .is_none()
        );
        assert!(try_decode(&[Opcode::Wide as u8], 0).is_none());
        assert!(try_decode(&[Opcode::Wide as u8, 0xFF], 0).is_none());
        assert!(try_decode(&[Opcode::Wide as u8, Opcode::Load as u8, 0x00], 0).is_none());
    }

    #[test]
    fn opcode_written_reg_metadata() {
        assert_eq!(Opcode::BinaryOp.written_reg(), Some(0));
        assert_eq!(Opcode::UnaryOp.written_reg(), Some(0));
    }

    #[test]
    fn constant_eq_and_hash_distinguish_float_bits() {
        let pos_zero = Constant::Float(0.0);
        let neg_zero = Constant::Float(-0.0);
        assert_ne!(pos_zero, neg_zero);

        let nan1 = Constant::Float(f64::NAN);
        let nan2 = Constant::Float(f64::NAN);
        assert_eq!(nan1, nan2);

        let mut set = HashSet::new();
        set.insert(pos_zero);
        set.insert(neg_zero);
        set.insert(nan1);
        set.insert(nan2);
        assert_eq!(set.len(), 3);
    }

    #[test]
    fn disasm_formats_verbose_and_short_constants() {
        let mut b = FnBuilder::new(0);
        let s = b.name(b"hello");
        let a = b.constant(Constant::Atom(b"ok".as_slice().into()));
        b.load_constant(s);
        b.load_constant(a);
        b.ret();
        let f = b.finish(FunctionMeta::default()).unwrap();
        let mut program = Program::default();
        let id = program.add_function(f);
        let text = disassemble_function(&program, id);
        assert!(text.contains("c0 = String(\"hello\")"));
        assert!(text.contains("c1 = Atom(:ok)"));
        assert!(text.contains("c0(\"hello\")"));
        assert!(text.contains("c1(:ok)"));
    }
}
