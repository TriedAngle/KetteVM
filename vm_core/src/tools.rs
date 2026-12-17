use std::path::PathBuf;

use bytecode::{FunctionId, SourceMode, disassemble, disassemble_function};

use crate::materialize::Materialize;
use crate::{
    Args, Array, CallInfo, CallableInfoObject, Dynamic, Errors, FixedArray, Handle, HandleScope,
    HandleSlice, Heap, HostCtx, InlineCache, MapInit, MapKind, Object, ObjectInit, RawCell,
    RawValue, Result, ScriptContextTable, SetupError, SlotFlags, Smi, SourceFunction, SourceUnit,
    StringInterner, StringRef, ThreadState, Thrown, VM, Value, VmError, WeakFixedArray, ic,
};

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Termination {
    Shutdown,
}

pub struct KetteTools;

impl KetteTools {
    /// Cancel live executions and mark the VM shut down.
    pub fn request_shutdown(vm: &VM, heap: &mut Heap, state: &ThreadState) -> Thrown {
        heap.cancel_executions(&|| {});
        vm.note_shutdown();
        state.set_termination(Termination::Shutdown);
        state.set_pending_exception(vm.known().undefined.get(heap));
        Thrown
    }
    pub fn force_minor_gc<'h>(
        ctx: HostCtx<'h>,
        _call: CallInfo<'_>,
        _args: Args,
    ) -> Result<Value<'h>> {
        let HostCtx { vm, heap, .. } = ctx;
        heap.collect_minor();
        Ok(vm.known().undefined.get(heap).erase())
    }

    pub fn force_major_gc<'h>(
        ctx: HostCtx<'h>,
        _call: CallInfo<'_>,
        _args: Args,
    ) -> Result<Value<'h>> {
        let HostCtx { vm, heap, .. } = ctx;
        heap.collect();
        Ok(vm.known().undefined.get(heap).erase())
    }

    pub fn shutdown<'h>(ctx: HostCtx<'h>, _call: CallInfo<'_>, _args: Args) -> Result<Value<'h>> {
        let HostCtx {
            vm, heap, state, ..
        } = ctx;
        Err(Self::request_shutdown(vm, heap, state))
    }

    /// Indirect eval: compile `source` as `language` in a fresh lexical
    /// scope. Free names resolve through the global environment; only
    /// explicit `globalThis` writes persist.
    pub fn eval<'h>(ctx: HostCtx<'h>, _call: CallInfo<'_>, args: Args) -> Result<Value<'h>> {
        let HostCtx {
            vm, heap, state, ..
        } = ctx;
        if args.len() < 2 {
            return Err(Errors::throw_with(
                heap,
                state,
                VmError::EvalError,
                "eval expects (language, source)",
            ));
        }
        let Some(language) = string_arg(heap, args, 0) else {
            return Err(Errors::throw_with(
                heap,
                state,
                VmError::EvalError,
                "eval expects a language string",
            ));
        };
        let Some(source) = string_arg(heap, args, 1) else {
            return Err(Errors::throw_with(
                heap,
                state,
                VmError::EvalError,
                "eval expects a source string",
            ));
        };
        eval_source(
            vm,
            heap,
            state,
            &language,
            &source,
            bytecode::SourceMode::EvalGlobal,
            "<eval>",
        )
    }

    /// REPL eval: compile in `Repl` mode so top-level declarations become
    /// globals of the running image.
    pub fn eval_repl<'h>(ctx: HostCtx<'h>, _call: CallInfo<'_>, args: Args) -> Result<Value<'h>> {
        let HostCtx {
            vm, heap, state, ..
        } = ctx;
        if args.len() < 2 {
            return Err(Errors::throw_with(
                heap,
                state,
                VmError::EvalError,
                "evalRepl expects (language, source)",
            ));
        }
        let Some(language) = string_arg(heap, args, 0) else {
            return Err(Errors::throw_with(
                heap,
                state,
                VmError::EvalError,
                "evalRepl expects a language string",
            ));
        };
        let Some(source) = string_arg(heap, args, 1) else {
            return Err(Errors::throw_with(
                heap,
                state,
                VmError::EvalError,
                "evalRepl expects a source string",
            ));
        };
        let name = if args.len() > 2 {
            string_arg(heap, args, 2).unwrap_or_else(|| "<repl>".to_string())
        } else {
            "<repl>".to_string()
        };
        eval_source(
            vm,
            heap,
            state,
            &language,
            &source,
            bytecode::SourceMode::Repl,
            &name,
        )
    }

    /// Compile `(language, source[, function])` and return its bytecode.
    /// Without a function index, prints every function in the program.
    pub fn bytecode<'h>(ctx: HostCtx<'h>, _call: CallInfo<'_>, args: Args) -> Result<Value<'h>> {
        let HostCtx {
            vm, heap, state, ..
        } = ctx;
        if args.len() < 2 {
            return Err(Errors::throw_with(
                heap,
                state,
                VmError::EvalError,
                "bytecode expects (language, source[, function])",
            ));
        }
        let Some(language) = string_arg(heap, args, 0) else {
            return Err(Errors::throw_with(
                heap,
                state,
                VmError::EvalError,
                "bytecode expects a language string",
            ));
        };
        let Some(source) = string_arg(heap, args, 1) else {
            return Err(Errors::throw_with(
                heap,
                state,
                VmError::EvalError,
                "bytecode expects a source string",
            ));
        };
        let Some(runtime) = vm.runtime_by_language(&language) else {
            return Err(Errors::throw_with(
                heap,
                state,
                VmError::EvalError,
                &format!("unknown eval language '{language}'"),
            ));
        };
        let Some(compiled) = runtime.compile(&source, SourceMode::Script, vm.source_info()) else {
            return Err(Errors::throw_with(
                heap,
                state,
                VmError::EvalError,
                &format!("runtime '{language}' does not provide a compiler"),
            ));
        };
        let program = match compiled {
            Ok(program) => program,
            Err(error) => {
                return Err(Errors::throw_with(
                    heap,
                    state,
                    VmError::EvalError,
                    &error.to_string(),
                ));
            }
        };
        let text = if args.len() > 2 {
            let Some(index) = args.get_handle(heap, 2).get(heap).to_i64() else {
                return Err(Errors::throw_with(
                    heap,
                    state,
                    VmError::EvalError,
                    "bytecode function index must be an integer",
                ));
            };
            if index < 0 || index as usize >= program.len() {
                return Err(Errors::throw_with(
                    heap,
                    state,
                    VmError::EvalError,
                    &format!(
                        "bytecode function index {index} out of range (0..{})",
                        program.len()
                    ),
                ));
            }
            disassemble_function(&program, FunctionId(index as u32))
        } else {
            disassemble(&program)
        };
        Ok(state.handle_scope(|scope| {
            let text = vm.interner().intern_str(heap, &scope, &text);
            text.get(heap).erase()
        }))
    }

    /// Read `path` and run it as an isolated file unit, inferring the
    /// language from the `.ktt` / `.js` extension. Relative paths resolve
    /// against the current process directory.
    pub fn eval_file<'h>(ctx: HostCtx<'h>, _call: CallInfo<'_>, args: Args) -> Result<Value<'h>> {
        let HostCtx {
            vm, heap, state, ..
        } = ctx;
        let Some(path) = string_arg(heap, args, 0) else {
            return Err(Errors::throw_with(
                heap,
                state,
                VmError::EvalError,
                "evalFile expects a path string",
            ));
        };
        let path = PathBuf::from(path);
        let path = if path.is_absolute() {
            path
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(&path))
                .unwrap_or(path)
        };
        let path = std::fs::canonicalize(&path).unwrap_or(path);
        let source = match std::fs::read_to_string(&path) {
            Ok(source) => source,
            Err(error) => {
                return Err(Errors::throw_with(
                    heap,
                    state,
                    VmError::EvalError,
                    &format!("cannot read {}: {error}", path.display()),
                ));
            }
        };
        let language = match path.extension().and_then(|ext| ext.to_str()) {
            Some("ktt") => "kette",
            Some("js") => "js",
            _ => {
                return Err(Errors::throw_with(
                    heap,
                    state,
                    VmError::EvalError,
                    &format!("evalFile expects a .ktt or .js file: {}", path.display()),
                ));
            }
        };
        eval_source(
            vm,
            heap,
            state,
            language,
            &source,
            bytecode::SourceMode::File,
            &path.display().to_string(),
        )
    }

    /// `KetteTools.sendTarget(path, start, end)` — resolve a method send
    /// from the live inline caches. Returns `[state, unit, hash, targets]`,
    /// where each target is `[name, unit, start, end, kind]`.
    pub fn send_target<'h>(ctx: HostCtx<'h>, _call: CallInfo<'_>, args: Args) -> Result<Value<'h>> {
        let HostCtx {
            vm, heap, state, ..
        } = ctx;
        let Some(path) = string_arg(heap, args, 0) else {
            return Err(Errors::throw_with(
                heap,
                state,
                VmError::EvalError,
                "sendTarget expects a path string",
            ));
        };
        let Some(start) = args.get_handle(heap, 1).get(heap).to_i64() else {
            return Err(Errors::throw_with(
                heap,
                state,
                VmError::EvalError,
                "sendTarget expects a byte start",
            ));
        };
        let Some(end) = args.get_handle(heap, 2).get(heap).to_i64() else {
            return Err(Errors::throw_with(
                heap,
                state,
                VmError::EvalError,
                "sendTarget expects a byte end",
            ));
        };
        let start = start.max(0) as u32;
        let end = (end.max(start as i64)) as u32;
        let heap_ref: &Heap = heap;
        let result = vm.with_units(|units| query_send(units, heap_ref, &path, start, end));
        Ok(state.handle_scope(|scope| match result {
            Some(result) => {
                let state_text = vm.interner().intern_str(heap, &scope, &result.state);
                let unit_text = vm.interner().intern_str(heap, &scope, &result.unit);
                let hash_text =
                    vm.interner()
                        .intern_str(heap, &scope, &format!("{:016x}", result.hash));
                let mut targets = Vec::with_capacity(result.targets.len());
                for target in &result.targets {
                    let name = vm.interner().intern_str(heap, &scope, &target.name);
                    let unit = vm.interner().intern_str(heap, &scope, &target.unit);
                    let kind = vm.interner().intern_str(heap, &scope, &target.kind);
                    let values = [
                        name.get(heap).erase(),
                        unit.get(heap).erase(),
                        Smi::new(target.start as i64).into_value(),
                        Smi::new(target.end as i64).into_value(),
                        kind.get(heap).erase(),
                    ];
                    let staged = scope.stage(&values);
                    targets.push(scope.handle(Array::from_values(heap, &scope, staged)));
                }
                let staged = scope.stage_handles(&targets);
                let targets = scope.handle(Array::from_values(heap, &scope, staged));
                let values = [
                    state_text.get(heap).erase(),
                    unit_text.get(heap).erase(),
                    hash_text.get(heap).erase(),
                    targets.get(heap).erase(),
                ];
                let staged = scope.stage(&values);
                Array::from_values(heap, &scope, staged).erase()
            }
            None => {
                let state_text = vm.interner().intern_str(heap, &scope, "missing");
                let empty = vm.interner().intern_str(heap, &scope, "");
                let array_map = heap.known().js_array_map.get_handle(heap, &scope);
                let targets = heap.alloc_handle(&scope, ObjectInit::new(array_map));
                let values = [
                    state_text.get(heap).erase(),
                    empty.get(heap).erase(),
                    empty.get(heap).erase(),
                    targets.get(heap).erase(),
                ];
                let staged = scope.stage(&values);
                Array::from_values(heap, &scope, staged).erase()
            }
        }))
    }

    /// `KetteTools.unitText(name)` — latest source text for a compile unit.
    pub fn unit_text<'h>(ctx: HostCtx<'h>, _call: CallInfo<'_>, args: Args) -> Result<Value<'h>> {
        let HostCtx {
            vm, heap, state, ..
        } = ctx;
        let Some(name) = string_arg(heap, args, 0) else {
            return Err(Errors::throw_with(
                heap,
                state,
                VmError::EvalError,
                "unitText expects a unit name",
            ));
        };
        let text = vm
            .with_units(|units| {
                units
                    .iter()
                    .rev()
                    .find(|unit| unit.name == name)
                    .map(|unit| unit.source.to_string())
            })
            .unwrap_or_default();
        Ok(state.handle_scope(|scope| {
            let text = vm.interner().intern_str(heap, &scope, &text);
            text.get(heap).erase()
        }))
    }

    /// `KetteTools.unitHash(name)` — source hash of the latest unit.
    pub fn unit_hash<'h>(ctx: HostCtx<'h>, _call: CallInfo<'_>, args: Args) -> Result<Value<'h>> {
        let HostCtx {
            vm, heap, state, ..
        } = ctx;
        let Some(name) = string_arg(heap, args, 0) else {
            return Err(Errors::throw_with(
                heap,
                state,
                VmError::EvalError,
                "unitHash expects a unit name",
            ));
        };
        let hash = vm
            .with_units(|units| {
                units
                    .iter()
                    .rev()
                    .find(|unit| unit.name == name)
                    .map(|unit| unit.hash)
            })
            .unwrap_or(0);
        Ok(state.handle_scope(|scope| {
            let text = vm
                .interner()
                .intern_str(heap, &scope, &format!("{hash:016x}"));
            text.get(heap).erase()
        }))
    }

    /// `KetteTools.unitNames()` — names of the live compile units.
    pub fn unit_names<'h>(ctx: HostCtx<'h>, _call: CallInfo<'_>, _args: Args) -> Result<Value<'h>> {
        let HostCtx {
            vm, heap, state, ..
        } = ctx;
        let names = vm.with_units(|units| {
            units
                .iter()
                .map(|unit| unit.name.clone())
                .collect::<Vec<_>>()
        });
        Ok(state.handle_scope(|scope| {
            let mut entries = Vec::with_capacity(names.len());
            for name in &names {
                let text = vm.interner().intern_str(heap, &scope, name);
                entries.push(scope.handle(text.get(heap).erase()));
            }
            let staged = scope.stage_handles(&entries);
            Array::from_values(heap, &scope, staged).erase()
        }))
    }

    /// `KetteTools.setSourceInfo(mode)` — set the source policy for units
    /// compiled later. Accepted modes are "omit", "lazy", and "complete".
    pub fn set_source_info<'h>(
        ctx: HostCtx<'h>,
        _call: CallInfo<'_>,
        args: Args,
    ) -> Result<Value<'h>> {
        let HostCtx {
            vm, heap, state, ..
        } = ctx;
        let Some(text) = string_arg(heap, args, 0) else {
            return Err(Errors::throw_with(
                heap,
                state,
                VmError::EvalError,
                "setSourceInfo expects a mode string",
            ));
        };
        let Some(info) = bytecode::SourceInfo::parse(&text) else {
            return Err(Errors::throw_with(
                heap,
                state,
                VmError::EvalError,
                &format!("unknown source info mode '{text}'"),
            ));
        };
        vm.set_source_info(info);
        Ok(heap.known().undefined.get(heap).erase())
    }

    /// Snapshot one callable's feedback vector.
    ///
    /// One entry per feedback site: `[stateKind, state, handlerKind, handler]`.
    /// `state` is the cached map identity (mono), a copied normal array
    /// (poly), or null. `handler` is the decoded directive payload or an
    /// object identity. Internal objects are reported by identity as a Smi,
    /// so the snapshot is printable and does not alias the live vector.
    pub fn feedback_snapshot<'s>(
        vm: &VM,
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        info: Handle<'_, CallableInfoObject>,
    ) -> Handle<'s, Dynamic> {
        let Some(feedback) = info.get(heap).feedback(heap) else {
            let map = heap.known().js_array_map.get_handle(heap, scope);
            return heap.alloc_handle(scope, ObjectInit::new(map)).erase();
        };
        let vector = scope.handle(feedback);
        let sites = vector.get(heap).len() / 2;
        let null = scope.handle(heap.known().null.get(heap).erase());
        let mut entries = Vec::with_capacity(sites);
        for site in 0..sites {
            let pair = vector.get(heap).read_pair(heap, site * 2);
            let handler = pair.handler.as_strong();
            let (handler_kind, handler_handle) = if pair.handler.is_cleared()
                || handler.is_some_and(|value| value == heap.known().the_hole.get(heap))
            {
                ("none", null)
            } else if let Some(word) = pair.handler.to_i64() {
                (
                    InlineCache::handler_kind_name(word & 0xff),
                    scope.handle(Smi::new(word >> 8).into_value()),
                )
            } else if let Some(strong) = handler {
                ("object", scope.handle(identity(strong)))
            } else {
                ("dead", null)
            };
            let (state_kind, state_handle) = if pair.state.is_cleared() {
                ("cleared", null)
            } else if pair.state.is_weak_ptr() {
                match pair.state.as_strong() {
                    Some(map) => ("mono", scope.handle(identity(map))),
                    None => ("cleared", null),
                }
            } else if let Some(strong) = pair.state.as_strong() {
                if strong == heap.known().the_hole.get(heap) {
                    ("unset", null)
                } else if strong == heap.known().megamorphic_symbol.get(heap) {
                    ("megamorphic", null)
                } else if let Some(pairs) = strong.get_as::<WeakFixedArray>(heap) {
                    let staged = {
                        let mut values = Vec::with_capacity(pairs.len());
                        for i in 0..pairs.len() {
                            let entry = pairs.get(heap, i);
                            let value = if let Some(word) = entry.to_i64() {
                                Smi::new(word >> 8).into_value()
                            } else if let Some(value) = entry.as_strong() {
                                if value == heap.known().the_hole.get(heap) {
                                    null.get(heap)
                                } else {
                                    identity(value)
                                }
                            } else {
                                null.get(heap)
                            };
                            values.push(value);
                        }
                        scope.stage(&values)
                    };
                    (
                        "poly",
                        scope.handle(Array::from_values(heap, scope, staged).erase()),
                    )
                } else {
                    ("strong", scope.handle(identity(strong)))
                }
            } else {
                ("unset", null)
            };
            let state_kind = vm.interner().intern_str(heap, scope, state_kind);
            let handler_kind = vm.interner().intern_str(heap, scope, handler_kind);
            let words = [
                state_kind.get(heap).erase(),
                state_handle.get(heap),
                handler_kind.get(heap).erase(),
                handler_handle.get(heap),
            ];
            let staged = scope.stage(&words);
            entries.push(scope.handle(Array::from_values(heap, scope, staged)));
        }
        let staged = scope.stage_handles(&entries);
        scope.handle(Array::from_values(heap, scope, staged).erase())
    }

    pub fn read_feedback_vector<'h>(
        ctx: HostCtx<'h>,
        _call: CallInfo<'_>,
        args: Args,
    ) -> Result<Value<'h>> {
        let HostCtx {
            vm, heap, state, ..
        } = ctx;
        if args.is_empty() {
            return Err(Errors::throw_with(
                heap,
                state,
                VmError::InvalidOperandType,
                "readFeedbackVector expects a function",
            ));
        }
        state.handle_scope(|scope| {
            let Some(object) = args.get_handle(heap, 0).get(heap).get_as::<Object>(heap) else {
                return Err(Errors::throw_with(
                    heap,
                    state,
                    VmError::InvalidOperandType,
                    "readFeedbackVector expects a function",
                ));
            };
            let Some(info) = object.callable_info(heap) else {
                return Err(Errors::throw_with(
                    heap,
                    state,
                    VmError::InvalidOperandType,
                    "readFeedbackVector expects a function",
                ));
            };
            Ok(Self::feedback_snapshot(vm, heap, &scope, scope.handle(info)).get(heap))
        })
    }

    pub fn install(vm: &mut VM) -> std::result::Result<(), SetupError> {
        let methods = vm.register_methods([
            ("forceMinorGC", Self::force_minor_gc, 0),
            ("forceMajorGC", Self::force_major_gc, 0),
            ("shutdown", Self::shutdown, 0),
            ("eval", Self::eval, 0),
            ("evalFile", Self::eval_file, 0),
            ("bytecode", Self::bytecode, 0),
            ("readFeedbackVector", Self::read_feedback_vector, 0),
            ("evalRepl", Self::eval_repl, 0),
            ("setSourceInfo", Self::set_source_info, 0),
            ("sendTarget", Self::send_target, 0),
            ("unitText", Self::unit_text, 0),
            ("unitNames", Self::unit_names, 0),
            ("unitHash", Self::unit_hash, 0),
        ]);
        let mut thread = vm.attach();
        thread.handle_scope(|vm, heap, _, scope| {
            let roots = vm.known();
            let global = roots.global_object.get_handle(heap, &scope);
            let map = heap.alloc_handle(
                &scope,
                MapInit::object(
                    MapKind::OBJECT.union(MapKind::EXTENDABLE),
                    &[],
                    roots.object_prototype.get_handle(heap, &scope).erase(),
                ),
            );
            let tools = heap.alloc_handle(&scope, ObjectInit::new(map));
            let primitives = heap.alloc_handle(&scope, ObjectInit::new(map));
            Object::install_methods(vm, heap, &scope, tools, &methods);
            Object::install_data(
                vm,
                heap,
                &scope,
                tools,
                "primitives",
                primitives.erase(),
                SlotFlags::DATA,
            );
            Object::install_data(
                vm,
                heap,
                &scope,
                global,
                "KetteTools",
                tools.erase(),
                SlotFlags::DATA,
            );
        });
        Ok(())
    }

    pub fn primitives<'s>(
        heap: &mut Heap,
        interner: &StringInterner,
        scope: &'s HandleScope<'_>,
    ) -> Option<Handle<'s, Object>> {
        let global = heap.known().global_object.get_handle(heap, scope);
        let tools_name = interner.intern_str(heap, scope, "KetteTools");
        let tools =
            Object::get_data_property(heap, global.get(heap).erase(), tools_name.get(heap).erase());
        let tools = scope.handle(tools.get_as::<Object>(heap)?);
        let primitives_name = interner.intern_str(heap, scope, "primitives");
        let primitives = Object::get_data_property(
            heap,
            tools.get(heap).erase(),
            primitives_name.get(heap).erase(),
        );
        Some(scope.handle(primitives.get_as::<Object>(heap)?))
    }
}

struct QueryTarget {
    name: String,
    unit: String,
    start: u32,
    end: u32,
    kind: String,
}

struct QueryResult {
    state: &'static str,
    unit: String,
    hash: u64,
    targets: Vec<QueryTarget>,
}

fn query_send(
    units: &[SourceUnit],
    heap: &Heap,
    path: &str,
    start: u32,
    end: u32,
) -> Option<QueryResult> {
    let unit = units.iter().rev().find(|unit| unit.name == path)?;
    let mut function: Option<(usize, &SourceFunction)> = None;
    for (index, candidate) in unit.functions.iter().enumerate() {
        if candidate.span.contains(start, end)
            && function.map_or(true, |(_, best)| candidate.span.len() < best.span.len())
        {
            function = Some((index, candidate));
        }
    }
    let mut result = QueryResult {
        state: "unset",
        unit: unit.name.clone(),
        hash: unit.hash,
        targets: Vec::new(),
    };
    let Some((function_id, function)) = function else {
        return Some(result);
    };
    let Some(entry) = function
        .entries
        .iter()
        .filter(|entry| {
            matches!(
                entry.kind,
                bytecode::SourceEntryKind::Send { .. }
                    | bytecode::SourceEntryKind::Get { .. }
                    | bytecode::SourceEntryKind::Call { .. }
            ) && entry.span.contains(start, end)
        })
        .min_by_key(|entry| entry.span.len())
    else {
        return Some(result);
    };
    let Some(callables) = &unit.callables else {
        return Some(result);
    };
    let word = callables.load();
    if word == 0 {
        return Some(result);
    }
    let value = unsafe { Value::from_raw_unchecked(RawValue::from_bits(word)) };
    let Some(callables) = value.get_as::<FixedArray>(heap) else {
        return Some(result);
    };
    let Some(info) = callables
        .at(heap, function_id)
        .get_as::<CallableInfoObject>(heap)
    else {
        return Some(result);
    };
    let Some(vector) = info.feedback(heap) else {
        return Some(result);
    };
    let (load, call) = match entry.kind {
        bytecode::SourceEntryKind::Send { load, call } => (Some(load), Some(call)),
        bytecode::SourceEntryKind::Get { load } => (Some(load), None),
        bytecode::SourceEntryKind::Call { call } => (None, Some(call)),
        _ => (None, None),
    };
    if let Some(call) = call.filter(|slot| *slot != u32::MAX) {
        let site = vector.read_pair(heap, call as usize);
        if site.state.is_weak_ptr() {
            if let Some(callee) = site.state.as_strong()
                && let Some(target) = query_target(units, heap, callee)
            {
                result.state = "mono";
                result.targets.push(target);
            }
        } else if site.state.is_strong_ptr() && site.state != heap.known().the_hole.get(heap) {
            result.state = "mega";
        }
    }
    if result.targets.is_empty()
        && let Some(load) = load
        && let Some(value) = ic::InlineCache::load_site_value(
            heap,
            crate::Site {
                vector,
                slot: load as usize,
            },
        )
        && let Some(target) = query_target(units, heap, value)
    {
        result.state = "load";
        result.targets.push(target);
    }
    Some(result)
}

fn query_target(units: &[SourceUnit], heap: &Heap, value: Value<'_>) -> Option<QueryTarget> {
    let object = value.get_as::<Object>(heap)?;
    let info = object.callable_info(heap)?;
    let unit_id = info.source_unit();
    let start = info.source_start();
    let end = info.source_end();
    let name = info
        .name(heap)
        .map(|name| name.to_rust_string(heap))
        .unwrap_or_default();
    if unit_id == 0 {
        return Some(QueryTarget {
            name,
            unit: String::new(),
            start: 0,
            end: 0,
            kind: "native".to_string(),
        });
    }
    let unit = units
        .iter()
        .find(|unit| unit.id == unit_id)
        .map(|unit| unit.name.clone())
        .unwrap_or_default();
    Some(QueryTarget {
        name,
        unit,
        start,
        end: end.max(start),
        kind: "bytecode".to_string(),
    })
}

fn identity<'h>(value: Value<'_>) -> Value<'h> {
    Smi::new(value.raw_addr() as i64).into_value()
}

fn string_arg(heap: &Heap, args: Args, index: usize) -> Option<String> {
    StringRef::try_from(heap, args.get_handle(heap, index).get(heap))
        .map(|text| text.to_rust_string(heap))
}

fn eval_source<'h>(
    vm: &'h VM,
    heap: &'h mut Heap,
    state: &'h ThreadState,
    language: &str,
    source: &str,
    mode: bytecode::SourceMode,
    name: &str,
) -> Result<Value<'h>> {
    let Some(runtime_state) = vm.runtime_by_language(language) else {
        return Err(Errors::throw_with(
            heap,
            state,
            VmError::EvalError,
            &format!("unknown eval language '{language}'"),
        ));
    };
    let runtime = runtime_state.id();
    let source_info = vm.source_info();
    let Some(compiled) = runtime_state.compile(source, mode, source_info) else {
        return Err(Errors::throw_with(
            heap,
            state,
            VmError::EvalError,
            &format!("runtime '{language}' does not provide a compiler"),
        ));
    };
    let program = match compiled {
        Ok(program) => program,
        Err(error) => {
            return Err(Errors::throw_with(
                heap,
                state,
                VmError::EvalError,
                &error.to_string(),
            ));
        }
    };
    let unit_id = vm.next_unit_id();
    let mut unit =
        SourceUnit::from_program(unit_id, name.to_string(), source, source_info, &program);
    let result = state.handle_scope(|scope| {
        let context = ScriptContextTable::eval_global_context(vm, heap, &scope);
        let (closure, callables) = Materialize::closure_vm(
            vm,
            heap,
            state,
            &scope,
            &program,
            runtime,
            context,
            Some(&unit),
        );
        let result = HostCtx::enter(
            vm,
            vm.runtime_by_id(runtime),
            &mut *heap,
            state,
            closure.erase(),
            HandleSlice::EMPTY,
            None,
        );
        if let Some(callables) = callables {
            unit.callables = Some(Box::new(unsafe {
                RawCell::from_word(callables.raw().to_bits())
            }));
        }
        let value = result?;
        Ok(scope.handle(value).get(heap))
    });
    vm.register_unit(unit);
    result
}
