use crate::{
    HandlerKind, Opcode, Operand, REGISTER_FILE_START, jump_target, opcodes::IndexKind,
    program::Constant, program::Function, program::Program, try_decode,
};

/// A compiled function (or program) is malformed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValidationError {
    /// An opcode byte has no `Opcode` mapping.
    InvalidOpcode { pc: usize },
    /// The stream ends inside an instruction.
    TruncatedInstruction { pc: usize },
    /// A register operand lies outside the valid parameter (`0..=arity`)
    /// or local (`REGISTER_FILE_START - register_count + 1..=REGISTER_FILE_START`)
    /// slot ranges, or a register list straddles regions.
    RegisterOutOfRange { pc: usize, reg: i32 },
    /// A constant-pool index operand exceeds the pool.
    ConstantIndexOutOfRange { pc: usize, index: u32 },
    /// A feedback operand's `[state, handler]` pair is misaligned or exceeds
    /// the vector, or `feedback_count` is odd.
    FeedbackSlotOutOfRange { pc: usize, slot: u32 },
    /// A jump target is outside the stream or not on an instruction
    /// boundary.
    BadJumpTarget { pc: usize, target: usize },
    /// `JumpLoop` (the safepoint-polling back-edge) targets a later pc.
    ForwardJumpLoop { pc: usize, target: usize },
    /// A handler range endpoint is outside the stream or off an
    /// instruction boundary, or the range is empty/misordered.
    BadHandlerRange { index: usize },
    /// Control can run past the end of the code stream.
    MissingTerminal,
    /// A `Constant::Callable` or `Constant::GlobalDeclarations` entry
    /// references a function table slot that does not exist.
    CallableOutOfRange { constant: usize, id: u32 },
    /// A `SwitchInt`/`SwitchAtom` table is missing, malformed, or of the
    /// wrong kind.
    BadSwitchTable { pc: usize },
}

impl core::fmt::Display for ValidationError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "invalid bytecode: {self:?}")
    }
}

impl std::error::Error for ValidationError {}

/// Validate one function. `program_len` bounds `Constant::Callable`
/// references; pass `0` to skip that check (it belongs to [`validate`]).
pub fn validate_function(f: &Function, program_len: usize) -> Result<(), ValidationError> {
    struct JumpSite {
        pc: usize,
        op: Opcode,
        offset: i32,
    }

    struct SwitchSite {
        pc: usize,
        op: Opcode,
        table: u32,
    }

    if !f.feedback_count.is_multiple_of(2) {
        return Err(ValidationError::FeedbackSlotOutOfRange {
            pc: 0,
            slot: f.feedback_count,
        });
    }

    let frame_min = REGISTER_FILE_START as i64 - f.register_count as i64 + 1;
    let frame_max = REGISTER_FILE_START as i64;
    let in_frame = |reg: i64| (frame_min..=frame_max).contains(&reg);
    let in_params = |reg: i64| (0..=f.arity as i64).contains(&reg);

    let mut starts: Vec<usize> = Vec::new();
    let mut jumps: Vec<JumpSite> = Vec::new();
    let mut switches: Vec<SwitchSite> = Vec::new();
    let mut last = None;

    let mut pc = 0usize;
    while pc < f.code.len() {
        let byte = f.code[pc];
        if byte == Opcode::Wide as u8 {
            let Some(&inner) = f.code.get(pc + 1) else {
                return Err(ValidationError::TruncatedInstruction { pc });
            };
            if inner == Opcode::Wide as u8 || Opcode::from_byte(inner).is_none() {
                return Err(ValidationError::InvalidOpcode { pc });
            }
        } else if Opcode::from_byte(byte).is_none() {
            return Err(ValidationError::InvalidOpcode { pc });
        }
        let Some((op, ops, next)) = try_decode(&f.code, pc) else {
            return Err(ValidationError::TruncatedInstruction { pc });
        };
        starts.push(pc);
        last = Some(op);

        // Encoded register operands are anchor-relative slot offsets:
        // locals live at REGISTER_FILE_START - register_count + 1..=REGISTER_FILE_START
        // (descending from REGISTER_FILE_START), parameters at 0..=arity (receiver = 0, formals = 1..=arity);
        // the frame header (-7..=-1) is invalid.
        for (i, kind) in op.operands().iter().enumerate() {
            match kind {
                Operand::Register => {
                    let reg = ops.reg(i);
                    let r = reg as i64;
                    if !in_frame(r) && !in_params(r) {
                        return Err(ValidationError::RegisterOutOfRange { pc, reg });
                    }
                }
                Operand::RegisterListStart => {
                    let base = ops.reg_list(i);
                    let base64 = base as i64;
                    if !in_frame(base64) && !in_params(base64) {
                        return Err(ValidationError::RegisterOutOfRange { pc, reg: base });
                    }
                    let count = ops.reg_count(i + 1) as i64;
                    if count > 0 {
                        let end = base64 - count + 1;
                        let same_region = (in_frame(base64) && in_frame(end))
                            || (in_params(base64) && in_params(end));
                        if !same_region {
                            return Err(ValidationError::RegisterOutOfRange {
                                pc,
                                reg: end.clamp(i32::MIN as i64, i32::MAX as i64) as i32,
                            });
                        }
                    }
                }
                Operand::RegisterCount => {}
                Operand::Index => match op.index_kinds()[i] {
                    IndexKind::ConstantPool => {
                        let index = ops.idx(i) as u32;
                        if index as usize >= f.constants.len() {
                            return Err(ValidationError::ConstantIndexOutOfRange { pc, index });
                        }
                    }
                    IndexKind::Feedback => {
                        let slot = ops.idx(i) as u32;
                        if !slot.is_multiple_of(2)
                            || slot
                                .checked_add(1)
                                .is_none_or(|end| end >= f.feedback_count)
                        {
                            return Err(ValidationError::FeedbackSlotOutOfRange { pc, slot });
                        }
                    }
                    IndexKind::Unchecked => {}
                },
                Operand::Immediate | Operand::UImmediate => {}
            }
        }

        match op {
            Opcode::Jump | Opcode::JumpLoop => {
                jumps.push(JumpSite {
                    pc,
                    op,
                    offset: ops.imm(0),
                });
            }
            Opcode::JumpIfTruthy
            | Opcode::JumpIfFalsy
            | Opcode::JumpIfNotUndefined
            | Opcode::JumpIfNullish
            | Opcode::JumpIfNotNullish => {
                jumps.push(JumpSite {
                    pc,
                    op,
                    offset: ops.imm(0),
                });
            }
            Opcode::CompareJump => {
                jumps.push(JumpSite {
                    pc,
                    op,
                    offset: ops.imm(2),
                });
            }
            Opcode::SwitchInt | Opcode::SwitchAtom => {
                switches.push(SwitchSite {
                    pc,
                    op,
                    table: ops.idx(1) as u32,
                });
            }
            _ => {}
        }

        pc = next;
    }

    match last {
        Some(
            Opcode::Return
            | Opcode::Jump
            | Opcode::JumpLoop
            | Opcode::Throw
            | Opcode::ResumeUnwind
            | Opcode::SwitchInt
            | Opcode::SwitchAtom,
        ) => {}
        _ => return Err(ValidationError::MissingTerminal),
    }

    for jump in &jumps {
        let target = jump_target(jump.pc, jump.offset);
        if target >= f.code.len() || starts.binary_search(&target).is_err() {
            return Err(ValidationError::BadJumpTarget {
                pc: jump.pc,
                target,
            });
        }
        if jump.op == Opcode::JumpLoop && target > jump.pc {
            return Err(ValidationError::ForwardJumpLoop {
                pc: jump.pc,
                target,
            });
        }
    }

    for site in &switches {
        let targets = match (site.op, f.constants.get(site.table as usize)) {
            (Opcode::SwitchInt, Some(Constant::SwitchTable(table)))
                if !table.targets.is_empty() =>
            {
                &table.targets
            }
            (Opcode::SwitchAtom, Some(Constant::AtomSwitchTable(table)))
                if table.targets.len() == table.atoms.len() + 1 =>
            {
                &table.targets
            }
            _ => return Err(ValidationError::BadSwitchTable { pc: site.pc }),
        };
        for &offset in targets.iter() {
            let target = site.pc as i64 + offset as i64;
            if target < 0
                || target as usize >= f.code.len()
                || starts.binary_search(&(target as usize)).is_err()
            {
                return Err(ValidationError::BadJumpTarget {
                    pc: site.pc,
                    target: target.max(0) as usize,
                });
            }
        }
    }

    let on_inst = |pos: usize| starts.binary_search(&pos).is_ok();
    let on_end = |pos: usize| pos == f.code.len() || on_inst(pos);
    for (index, handler) in f.handlers.iter().enumerate() {
        let const_ok = match handler.kind {
            HandlerKind::Catch | HandlerKind::Finally => true,
            HandlerKind::Signal => matches!(
                f.constants.get(handler.const_idx as usize),
                Some(Constant::Callable(_))
            ),
            HandlerKind::Restart => matches!(
                f.constants.get(handler.const_idx as usize),
                Some(Constant::Atom(_) | Constant::RestartMeta(_))
            ),
        };
        let reg_ok = handler.reg.is_none_or(|reg| {
            let r = reg as i64;
            in_frame(r) || in_params(r)
        });
        let ok = on_inst(handler.try_start)
            && on_end(handler.try_end)
            && on_inst(handler.handler_pc)
            && handler.try_start < handler.try_end
            && const_ok
            && reg_ok;
        if !ok {
            return Err(ValidationError::BadHandlerRange { index });
        }
    }

    if program_len > 0 {
        for (constant, value) in f.constants.iter().enumerate() {
            match value {
                Constant::Callable(id) if id.index() >= program_len => {
                    return Err(ValidationError::CallableOutOfRange { constant, id: id.0 });
                }
                Constant::GlobalDeclarations(decls) => {
                    for decl in &decls.funcs {
                        if decl.function.index() >= program_len {
                            return Err(ValidationError::CallableOutOfRange {
                                constant,
                                id: decl.function.0,
                            });
                        }
                    }
                }
                Constant::RestartMeta(meta) => {
                    for id in [meta.report_fn, meta.test_fn].into_iter().flatten() {
                        if id.index() >= program_len {
                            return Err(ValidationError::CallableOutOfRange {
                                constant,
                                id: id.0,
                            });
                        }
                    }
                }
                _ => {}
            }
        }
    }

    Ok(())
}

/// Validate every function of a program, including cross-references.
pub fn validate(program: &Program) -> Result<(), ValidationError> {
    let len = program.len();
    for function in program.functions() {
        validate_function(function, len)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AtomSwitchTable, FunctionId, GlobalDeclarations, GlobalFunctionDecl, HandlerEntry,
        HandlerKind, SwitchTable, emit,
    };

    fn minimal_fn(code: Vec<u8>) -> Function {
        Function {
            code,
            ..Function::default()
        }
    }

    #[test]
    fn rejects_nested_wide_and_invalid_wide_opcode() {
        let f = minimal_fn(vec![
            Opcode::Wide as u8,
            Opcode::Wide as u8,
            Opcode::Return as u8,
        ]);
        assert_eq!(
            validate_function(&f, 0),
            Err(ValidationError::InvalidOpcode { pc: 0 })
        );

        let f_bad = minimal_fn(vec![Opcode::Wide as u8, 0xFF, Opcode::Return as u8]);
        assert_eq!(
            validate_function(&f_bad, 0),
            Err(ValidationError::InvalidOpcode { pc: 0 })
        );

        let f_trunc = minimal_fn(vec![Opcode::Wide as u8]);
        assert_eq!(
            validate_function(&f_trunc, 0),
            Err(ValidationError::TruncatedInstruction { pc: 0 })
        );

        let f_trunc_op = minimal_fn(vec![Opcode::Wide as u8, Opcode::Load as u8, 0x00]);
        assert_eq!(
            validate_function(&f_trunc_op, 0),
            Err(ValidationError::TruncatedInstruction { pc: 0 })
        );
    }

    #[test]
    fn rejects_register_list_straddling_frame_header() {
        let mut code = Vec::new();
        // base = 0 (this, in params) straddles the header down into REGISTER_FILE_START
        let span = (1 - REGISTER_FILE_START) as u32;
        emit(&mut code, Opcode::CallNoFeedback, &[0, 0, span]);
        emit(&mut code, Opcode::Return, &[]);
        let mut f = minimal_fn(code);
        f.register_count = 4;
        f.arity = 2;
        assert_eq!(
            validate_function(&f, 0),
            Err(ValidationError::RegisterOutOfRange {
                pc: 0,
                reg: REGISTER_FILE_START,
            })
        );

        // Valid list entirely in locals starting at REGISTER_FILE_START
        let mut ok_code = Vec::new();
        emit(
            &mut ok_code,
            Opcode::CallNoFeedback,
            &[REGISTER_FILE_START as u32, REGISTER_FILE_START as u32, 3],
        );
        emit(&mut ok_code, Opcode::Return, &[]);
        let mut ok_f = minimal_fn(ok_code);
        ok_f.register_count = 3;
        assert_eq!(validate_function(&ok_f, 0), Ok(()));
    }

    #[test]
    fn rejects_handler_pc_at_code_end() {
        let mut code = Vec::new();
        emit(&mut code, Opcode::LoadZero, &[]);
        emit(&mut code, Opcode::Return, &[]);
        let len = code.len();
        let mut f = minimal_fn(code);
        f.handlers.push(HandlerEntry {
            try_start: 0,
            try_end: len,
            handler_pc: len,
            kind: HandlerKind::Catch,
            const_idx: 0,
            reg: None,
        });
        assert_eq!(
            validate_function(&f, 0),
            Err(ValidationError::BadHandlerRange { index: 0 })
        );

        f.handlers[0].handler_pc = 1;
        assert_eq!(validate_function(&f, 0), Ok(()));
    }

    #[test]
    fn validates_switch_table_kinds_and_lengths() {
        // SwitchInt with empty SwitchTable
        let mut code = Vec::new();
        emit(&mut code, Opcode::SwitchInt, &[0, 0]);
        let mut f = minimal_fn(code);
        f.constants.push(Constant::SwitchTable(SwitchTable {
            min: 0,
            targets: Box::new([]),
        }));
        assert_eq!(
            validate_function(&f, 0),
            Err(ValidationError::BadSwitchTable { pc: 0 })
        );

        // SwitchInt pointing at AtomSwitchTable
        f.constants[0] = Constant::AtomSwitchTable(AtomSwitchTable {
            atoms: Box::new([b"a".as_slice().into()]),
            targets: Box::new([0, 0]),
        });
        assert_eq!(
            validate_function(&f, 0),
            Err(ValidationError::BadSwitchTable { pc: 0 })
        );

        // SwitchAtom with mismatched targets length
        let mut atom_code = Vec::new();
        emit(&mut atom_code, Opcode::SwitchAtom, &[0, 0]);
        let mut af = minimal_fn(atom_code);
        af.constants
            .push(Constant::AtomSwitchTable(AtomSwitchTable {
                atoms: Box::new([b"a".as_slice().into(), b"b".as_slice().into()]),
                targets: Box::new([0, 0]),
            }));
        assert_eq!(
            validate_function(&af, 0),
            Err(ValidationError::BadSwitchTable { pc: 0 })
        );
    }

    #[test]
    fn validates_feedback_alignment_and_even_count() {
        let mut code = Vec::new();
        emit(&mut code, Opcode::LoadZero, &[]);
        emit(&mut code, Opcode::Return, &[]);
        let mut f = minimal_fn(code);
        f.feedback_count = 3;
        assert_eq!(
            validate_function(&f, 0),
            Err(ValidationError::FeedbackSlotOutOfRange { pc: 0, slot: 3 })
        );

        let mut code2 = Vec::new();
        emit(&mut code2, Opcode::LoadGlobal, &[0, 1]);
        emit(&mut code2, Opcode::Return, &[]);
        let mut f2 = minimal_fn(code2);
        f2.constants.push(Constant::String(b"x".as_slice().into()));
        f2.feedback_count = 4;
        assert_eq!(
            validate_function(&f2, 0),
            Err(ValidationError::FeedbackSlotOutOfRange { pc: 0, slot: 1 })
        );
    }

    #[test]
    fn validates_callable_and_global_decl_ids() {
        let mut code = Vec::new();
        emit(&mut code, Opcode::LoadZero, &[]);
        emit(&mut code, Opcode::Return, &[]);
        let mut f = minimal_fn(code);
        f.constants.push(Constant::Callable(FunctionId(2)));
        assert_eq!(
            validate_function(&f, 2),
            Err(ValidationError::CallableOutOfRange { constant: 0, id: 2 })
        );

        f.constants[0] = Constant::GlobalDeclarations(GlobalDeclarations {
            vars: Box::new([]),
            funcs: Box::new([GlobalFunctionDecl {
                name: b"f".as_slice().into(),
                function: FunctionId(5),
            }]),
        });
        assert_eq!(
            validate_function(&f, 2),
            Err(ValidationError::CallableOutOfRange { constant: 0, id: 5 })
        );
    }
}
