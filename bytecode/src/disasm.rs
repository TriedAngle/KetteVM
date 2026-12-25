use std::fmt::Write;

use crate::{
    Constant, Function, FunctionId, HandlerKind, Opcode, Operand, Operands, Program,
    opcodes::IndexKind, try_decode,
};

/// Render a whole program as human-readable bytecode.
pub fn disassemble(program: &Program) -> String {
    let mut out = String::new();
    for id in program.function_ids() {
        if !out.is_empty() {
            out.push('\n');
        }
        write_function(&mut out, program, id);
    }
    out
}

/// Render one function as human-readable bytecode.
pub fn disassemble_function(program: &Program, id: FunctionId) -> String {
    let mut out = String::new();
    write_function(&mut out, program, id);
    out
}

fn write_function(out: &mut String, program: &Program, id: FunctionId) {
    let function = program.function(id);
    let name = function
        .name
        .as_deref()
        .map(|name| String::from_utf8_lossy(name).into_owned())
        .unwrap_or_else(|| "<anonymous>".to_string());
    writeln!(
        out,
        "function {} {name} arity={} registers={} feedback={} tail_callable={}",
        id.0,
        function.arity,
        function.register_count,
        function.feedback_count,
        function.tail_callable,
    )
    .expect("write to string");

    if !function.constants.is_empty() {
        writeln!(out, "  constants:").expect("write to string");
        for (index, constant) in function.constants.iter().enumerate() {
            writeln!(out, "    c{index} = {}", format_constant(constant, true))
                .expect("write to string");
        }
    }

    writeln!(out, "  code:").expect("write to string");
    let mut pc = 0usize;
    while pc < function.code.len() {
        let Some((op, operands, next)) = try_decode(&function.code, pc) else {
            writeln!(out, "    {pc:04} <truncated or invalid>").expect("write to string");
            break;
        };
        write!(out, "    {pc:04} {:<28}", format!("{op:?}")).expect("write to string");
        for index in 0..op.operands().len() {
            if index > 0 {
                out.push(' ');
            }
            write_operand(out, function, op, &operands, index);
        }
        out.push('\n');
        pc = next;
    }

    if !function.handlers.is_empty() {
        writeln!(out, "  handlers:").expect("write to string");
        for handler in &function.handlers {
            let label = match handler.kind {
                HandlerKind::Catch => "catch",
                HandlerKind::Finally => "finally",
                HandlerKind::Signal => "signal",
                HandlerKind::Restart => "restart",
            };
            write!(
                out,
                "    try={}..{} {label}={}",
                handler.try_start, handler.try_end, handler.handler_pc
            )
            .expect("write to string");
            if matches!(handler.kind, HandlerKind::Signal | HandlerKind::Restart) {
                let summary = function
                    .constants
                    .get(handler.const_idx as usize)
                    .map(|c| format_constant(c, false))
                    .unwrap_or_else(|| "?".to_string());
                write!(out, " c{}({summary})", handler.const_idx).expect("write to string");
            }
            if let Some(reg) = handler.reg {
                write!(out, " r{reg}").expect("write to string");
            }
            out.push('\n');
        }
    }
}

fn write_operand(
    out: &mut String,
    function: &Function,
    op: Opcode,
    operands: &Operands<'_>,
    index: usize,
) {
    match op.operands()[index] {
        Operand::Register => write!(out, "r{}", operands.reg(index)).expect("write to string"),
        Operand::RegisterListStart => {
            write!(out, "r{}", operands.reg_list(index)).expect("write to string")
        }
        Operand::RegisterCount => {
            write!(out, "#{}", operands.reg_count(index)).expect("write to string")
        }
        Operand::Immediate => write!(out, "{}", operands.imm(index)).expect("write to string"),
        Operand::UImmediate => write!(out, "{}", operands.uimm(index)).expect("write to string"),
        Operand::Index => {
            let value = operands.idx(index);
            match op.index_kinds()[index] {
                IndexKind::ConstantPool => {
                    let summary = function
                        .constants
                        .get(value)
                        .map(|c| format_constant(c, false))
                        .unwrap_or_else(|| "?".to_string());
                    write!(out, "c{value}({summary})").expect("write to string")
                }
                IndexKind::Feedback => write!(out, "f{value}").expect("write to string"),
                IndexKind::Unchecked => write!(out, "{value}").expect("write to string"),
            }
        }
    }
}

fn format_constant(constant: &Constant, verbose: bool) -> String {
    match constant {
        Constant::String(bytes) => {
            let text = String::from_utf8_lossy(bytes);
            if verbose {
                format!("String({text:?})")
            } else {
                format!("{text:?}")
            }
        }
        Constant::Utf8String(bytes) => {
            let text = String::from_utf8_lossy(bytes);
            if verbose {
                format!("Utf8String({text:?})")
            } else {
                format!("utf8{text:?}")
            }
        }
        Constant::Bytes(bytes) => {
            if verbose {
                format!("Bytes({} bytes)", bytes.len())
            } else {
                format!("bytes[{}]", bytes.len())
            }
        }
        Constant::Atom(bytes) => {
            let text = String::from_utf8_lossy(bytes);
            if verbose {
                format!("Atom(:{text})")
            } else {
                format!(":{text}")
            }
        }
        Constant::Float(value) => {
            if verbose {
                format!("Float({value:?})")
            } else {
                format!("{value:?}")
            }
        }
        Constant::Smi(value) => {
            if verbose {
                format!("Smi({value})")
            } else {
                value.to_string()
            }
        }
        Constant::Callable(id) => {
            if verbose {
                format!("Callable({})", id.0)
            } else {
                format!("fn{}", id.0)
            }
        }
        Constant::ScopeInfo(layout) => {
            if verbose {
                format!(
                    "ScopeInfo({:?})",
                    layout
                        .locals
                        .iter()
                        .map(|local| String::from_utf8_lossy(&local.name).into_owned())
                        .collect::<Vec<_>>()
                )
            } else {
                format!("scope({} locals)", layout.locals.len())
            }
        }
        Constant::GlobalDeclarations(declarations) => {
            if verbose {
                format!(
                    "GlobalDeclarations(vars={:?}, funcs={:?})",
                    declarations
                        .vars
                        .iter()
                        .map(|name| String::from_utf8_lossy(name).into_owned())
                        .collect::<Vec<_>>(),
                    declarations
                        .funcs
                        .iter()
                        .map(|function| (
                            String::from_utf8_lossy(&function.name).into_owned(),
                            function.function.0,
                        ))
                        .collect::<Vec<_>>()
                )
            } else {
                format!("globals({} vars)", declarations.vars.len())
            }
        }
        Constant::ObjectPrototype => "ObjectPrototype".to_string(),
        Constant::FunctionPrototype => "FunctionPrototype".to_string(),
        Constant::GlobalObject => "GlobalObject".to_string(),
        Constant::SwitchTable(table) => {
            format!(
                "SwitchTable(min={}, targets={:?})",
                table.min, table.targets
            )
        }
        Constant::AtomSwitchTable(table) => {
            let atoms: Vec<String> = table
                .atoms
                .iter()
                .map(|atom| format!(":{}", String::from_utf8_lossy(atom)))
                .collect();
            format!(
                "AtomSwitchTable(atoms={atoms:?}, targets={:?})",
                table.targets
            )
        }
        Constant::RestartMeta(meta) => {
            format!("RestartMeta(:{})", String::from_utf8_lossy(&meta.name))
        }
    }
}
