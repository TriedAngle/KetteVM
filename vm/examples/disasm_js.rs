//! Disassemble selected JS functions from source files.
//!
//!     cargo run --release -p vm --example disasm_js -- <needle> files...

use bytecode::{SourceInfo, SourceMode, disassemble_function};
use mark_sweep::{MarkSweep, MarkSweepConfig};
use vm::{DefaultInterpreter, JSRuntime, Runtime, VM, VmCore};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(needle) = args.first() else {
        eprintln!("usage: disasm_js <needle> <files...>");
        return;
    };
    let mut src = String::new();
    for path in &args[1..] {
        src.push_str(&std::fs::read_to_string(path).expect("read source"));
        src.push('\n');
    }
    let vm = VM::new::<MarkSweep, DefaultInterpreter>(MarkSweepConfig::default())
        .expect("heap")
        .add::<VmCore>()
        .expect("vm core")
        .add::<JSRuntime>()
        .expect("js runtime");
    let program = vm
        .runtime::<JSRuntime>()
        .compile(&src, SourceMode::Script, SourceInfo::Complete)
        .expect("js compiler")
        .expect("compile");
    if let Some(ids) = needle.strip_prefix('#') {
        for id in ids.split(',') {
            let id: u32 = id.parse().expect("function id");
            print!(
                "{}",
                disassemble_function(&program, bytecode::FunctionId(id))
            );
            println!();
        }
        return;
    }
    for id in program.function_ids() {
        let function = program.function(id);
        let Some(name) = program.name(function) else {
            continue;
        };
        let name = String::from_utf8_lossy(name);
        if name.contains(needle.as_str()) {
            print!("{}", disassemble_function(&program, id));
            println!();
        }
    }
}
