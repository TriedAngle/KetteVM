//! Materialization: `bytecode::Program` → VM heap objects.
//!
//! Each compiled function becomes a `Code` (instruction bytes) wrapped in
//! a `CallableInfoObject` (language mode, constants, handler table);
//! closures reference them from the constants table. Constants are converted to heap values: interned strings,
//! `Float`s, oddball singletons, and child callable infos.
//!
//! The materializer is frontend-agnostic: it consumes the compiled program
//! function table and knows nothing about the language that produced it.

use crate::SourceUnit;

use crate::{
    Atom, CallableInfoInit, CallableInfoObject, CodeInit, ContextObject, DenseString, Dynamic,
    FeedbackVectorInit, FixedArray, FixedArrayInit, FixedByteArrayInit, Float, FunctionKind,
    Handle, HandleScope, HandleSlice, HandlerEntryInit, HandlerTableInit, Heap, HoleArrayInit,
    LanguageMode, Object, ObjectInit, RuntimeId, ScopeInfoInit, Smi, StringData, ThreadState,
    Utf8String, VM,
};
use bytecode::{AtomSwitchTable, CallableKind, Constant, FunctionId, Program};

pub struct Materialize;

impl Materialize {
    pub fn closure_vm<'s>(
        vm: &VM,
        heap: &mut Heap,
        state: &ThreadState,
        scope: &'s HandleScope<'_>,
        program: &Program,
        runtime: RuntimeId,
        context: Handle<'s, ContextObject>,
        unit: Option<&SourceUnit>,
    ) -> (Handle<'s, Object>, Option<Handle<'s, FixedArray>>) {
        let _span = trace::info_span!("vm::materialize").entered();
        let unit_id = unit.map_or(0, |unit| unit.id);
        let mut infos: Vec<Option<Handle<'s, CallableInfoObject>>> =
            (0..program.len()).map(|_| None).collect();
        let info = materialize_function(
            vm,
            heap,
            state,
            scope,
            program,
            runtime,
            &mut infos,
            FunctionId::SCRIPT,
            unit_id,
        );
        let callables = if unit.is_some() {
            let callables = heap.alloc_handle(scope, HoleArrayInit { len: program.len() });
            for (fid, info) in infos.iter().enumerate() {
                if let Some(info) = info {
                    callables.get(heap).set(heap, fid, info.get(heap).erase());
                }
            }
            Some(callables)
        } else {
            None
        };

        let map = vm
            .runtime_by_id(runtime)
            .realm()
            .map(|r| r.callable_map.get_handle(heap, scope))
            .unwrap_or_else(|| heap.known().native_function_map.get_handle(heap, scope));
        let slots = heap.alloc_handle(
            scope,
            FixedArrayInit::new(scope.stage(&[info.get(heap).erase(), context.get(heap).erase()])),
        );
        let object = heap.alloc_handle(scope, ObjectInit::new(map).with_slots(slots));
        (object, callables)
    }
}

#[allow(clippy::too_many_arguments)]
fn materialize_function<'s>(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    scope: &'s HandleScope<'_>,
    program: &Program,
    runtime: RuntimeId,
    infos: &mut [Option<Handle<'s, CallableInfoObject>>],
    fid: FunctionId,
    unit_id: u32,
) -> Handle<'s, CallableInfoObject> {
    if let Some(info) = infos[fid.index()] {
        return info;
    }
    let _span = trace::debug_span!("vm::materialize_function", fid = fid.0).entered();
    let function = program.function(fid);

    let constants = program.constants(function);
    let mut materialized: Vec<Handle<'s, Dynamic>> = Vec::with_capacity(constants.len());
    for constant in constants {
        let value = match constant {
            Constant::String(bytes) => intern(heap, state, scope, vm, bytes).erase(),
            Constant::Utf8String(bytes) => match Utf8String::from_bytes(heap, scope, bytes) {
                Some(text) => text.erase(),
                None => intern(heap, state, scope, vm, bytes).erase(),
            },
            Constant::Bytes(bytes) => heap
                .alloc_handle(scope, FixedByteArrayInit(bytes.as_ref()))
                .erase(),
            Constant::Atom(bytes) => {
                let name = intern(heap, state, scope, vm, bytes);
                Atom::intern(heap, scope, name).erase()
            }
            Constant::Smi(v) => scope.handle(Smi::new(*v).into_value()),
            Constant::Float(f) => scope.handle(Float::from_f64(heap, *f)),
            Constant::Callable(child) => {
                let info = materialize_function(
                    vm, heap, state, scope, program, runtime, infos, *child, unit_id,
                );
                info.erase()
            }
            Constant::ScopeInfo(layout) => {
                let names: Vec<Handle<'s, Dynamic>> = layout
                    .locals
                    .iter()
                    .map(|local| intern(heap, state, scope, vm, &local.name).erase())
                    .collect();
                let names: HandleSlice<'s> = scope.stage_handles(&names);
                let infos: Vec<i64> = layout.locals.iter().map(|l| l.info as i64).collect();
                heap.alloc_handle(
                    scope,
                    ScopeInfoInit {
                        names,
                        infos: &infos,
                        flags: layout.flags,
                    },
                )
                .erase()
            }
            Constant::GlobalDeclarations(decls) => {
                let mut values: Vec<Handle<'s, Dynamic>> = Vec::new();
                values.push(scope.handle(Smi::new(decls.vars.len() as i64).into_value()));
                for name in &decls.vars {
                    values.push(intern(heap, state, scope, vm, name).erase());
                }
                values.push(scope.handle(Smi::new(decls.funcs.len() as i64).into_value()));
                for decl in &decls.funcs {
                    values.push(intern(heap, state, scope, vm, &decl.name).erase());
                }
                for decl in &decls.funcs {
                    let info = materialize_function(
                        vm,
                        heap,
                        state,
                        scope,
                        program,
                        runtime,
                        infos,
                        decl.function,
                        unit_id,
                    );
                    values.push(info.erase());
                }
                heap.alloc_handle(scope, FixedArrayInit::new(scope.stage_handles(&values)))
                    .erase()
            }
            Constant::ObjectPrototype => vm
                .runtime_by_id(runtime)
                .realm()
                .expect("Constant::ObjectPrototype requires a realm")
                .object_prototype
                .get_handle(heap, scope)
                .erase(),
            Constant::FunctionPrototype => vm
                .runtime_by_id(runtime)
                .realm()
                .expect("Constant::FunctionPrototype requires a realm")
                .callable_traits
                .get_handle(heap, scope)
                .erase(),
            Constant::GlobalObject => vm
                .runtime_by_id(runtime)
                .realm()
                .expect("Constant::GlobalObject requires a realm")
                .global_object
                .get_handle(heap, scope)
                .erase(),
            Constant::SwitchTable(table) => {
                let mut values: Vec<Handle<'s, Dynamic>> =
                    Vec::with_capacity(table.targets.len() + 1);
                values.push(scope.handle(Smi::new(table.min).into_value()));
                for &target in table.targets.iter() {
                    values.push(scope.handle(Smi::new(target as i64).into_value()));
                }
                heap.alloc_handle(scope, FixedArrayInit::new(scope.stage_handles(&values)))
                    .erase()
            }
            Constant::AtomSwitchTable(table) => {
                materialize_atom_switch(vm, heap, state, scope, table).erase()
            }
            Constant::RestartMeta(meta) => {
                let name = intern(heap, state, scope, vm, &meta.name);
                let atom = Atom::intern(heap, scope, name).erase();
                let report = if let Some(text) = &meta.report_text {
                    let s = core::str::from_utf8(text).expect("valid utf8 restart report");
                    DenseString::from_utf8(heap, scope, s).erase()
                } else if let Some(fid) = meta.report_fn {
                    materialize_function(
                        vm, heap, state, scope, program, runtime, infos, fid, unit_id,
                    )
                    .erase()
                } else {
                    heap.known().null.get_handle(heap, scope).erase()
                };
                let test = if let Some(fid) = meta.test_fn {
                    materialize_function(
                        vm, heap, state, scope, program, runtime, infos, fid, unit_id,
                    )
                    .erase()
                } else {
                    heap.known().null.get_handle(heap, scope).erase()
                };
                let values = scope.stage_handles(&[atom, report, test]);
                heap.alloc_handle(scope, FixedArrayInit::new(values))
                    .erase()
            }
        };
        materialized.push(value);
    }

    let code = heap.alloc_handle(
        scope,
        CodeInit {
            runtime,
            bytes: program.code(function),
        },
    );
    let constants = heap.alloc_handle(
        scope,
        FixedArrayInit::new(scope.stage_handles(&materialized)),
    );
    let handlers = if program.handlers(function).is_empty() {
        None
    } else {
        let entries: Vec<HandlerEntryInit> = program
            .handlers(function)
            .iter()
            .map(|h| HandlerEntryInit {
                try_start: h.try_start,
                try_end: h.try_end,
                handler_pc: h.handler_pc,
                kind: h.kind,
                const_idx: h.const_idx,
                reg: h.reg,
            })
            .collect();
        Some(heap.alloc_handle(scope, HandlerTableInit { entries: &entries }))
    };

    let info = heap.alloc_handle(
        scope,
        CallableInfoInit::Bytecode {
            code,
            constants,
            register_count: function.register_count as usize,
            handlers,
            expected_slots: function.expected_slots as usize,
            mode: LanguageMode::from_strict(function.strict),
            tail_callable: function.tail_callable,
            needs_bind_this: function.needs_bind_this,
            source_unit: unit_id,
            source_span: function.span,
        },
    );
    #[cfg(feature = "jit")]
    if let Some(entry) = vm.jit().new_entry() {
        info.get(heap).attach_jit_entry(entry);
        unsafe { entry.as_ref() }.attach_info(info.get(heap));
    }
    if function.feedback_count > 0 {
        let feedback = heap.alloc_handle(
            scope,
            FeedbackVectorInit {
                length: function.feedback_count as usize,
            },
        );
        info.get(heap).set_feedback(heap, feedback);
    }
    let name: Option<Handle<'s, DenseString>> = program
        .name(function)
        .map(|name| intern(heap, state, scope, vm, name));
    let kind = match function.kind {
        CallableKind::Normal => FunctionKind::Normal,
        CallableKind::Generator => FunctionKind::Generator,
        CallableKind::Arrow => FunctionKind::Arrow,
        CallableKind::Method => FunctionKind::Method,
        CallableKind::Getter => FunctionKind::Getter,
        CallableKind::Setter => FunctionKind::Setter,
        CallableKind::BaseClassConstructor => FunctionKind::BaseClassConstructor,
        CallableKind::DerivedClassConstructor => FunctionKind::DerivedClassConstructor,
        CallableKind::DefaultDerivedConstructor => FunctionKind::DefaultDerivedConstructor,
    };
    info.get(heap).set_metadata_full(
        heap,
        name.map(|h| h.get(heap)),
        function.arity as usize,
        function.length as usize,
        kind,
    );
    infos[fid.index()] = Some(info);
    info
}

fn materialize_atom_switch<'s>(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    scope: &'s HandleScope<'_>,
    table: &AtomSwitchTable,
) -> Handle<'s, FixedArray> {
    let default = *table.targets.last().expect("atom switch default");
    let mut entries: Vec<(u32, i32)> = table
        .atoms
        .iter()
        .zip(table.targets.iter())
        .map(|(name, &target)| {
            let name = intern(heap, state, scope, vm, name);
            let atom = Atom::intern(heap, scope, name);
            (atom.get(heap).id(), target)
        })
        .collect();
    entries.sort_by_key(|(id, _)| *id);
    let min = entries.first().map_or(0, |(id, _)| *id);
    let max = entries.last().map_or(0, |(id, _)| *id);
    let range = max.saturating_sub(min) as usize + 1;
    let mut values: Vec<Handle<'s, Dynamic>> = Vec::new();
    if range <= 1024 && range <= entries.len().saturating_mul(4) {
        values.reserve(range + 2);
        values.push(scope.handle(Smi::new(min as i64).into_value()));
        let mut at = 0;
        for offset in 0..range {
            let target = if at < entries.len() && entries[at].0 == min + offset as u32 {
                let target = entries[at].1;
                at += 1;
                target
            } else {
                default
            };
            values.push(scope.handle(Smi::new(target as i64).into_value()));
        }
        values.push(scope.handle(Smi::new(default as i64).into_value()));
    } else {
        values.reserve(entries.len() * 2 + 3);
        values.push(scope.handle(Smi::new(-1).into_value()));
        values.push(scope.handle(Smi::new(entries.len() as i64).into_value()));
        values.push(scope.handle(Smi::new(default as i64).into_value()));
        for (id, target) in entries {
            values.push(scope.handle(Smi::new(id as i64).into_value()));
            values.push(scope.handle(Smi::new(target as i64).into_value()));
        }
    }
    heap.alloc_handle(scope, FixedArrayInit::new(scope.stage_handles(&values)))
}

fn intern<'s>(
    heap: &mut Heap,
    _state: &ThreadState,
    scope: &'s HandleScope<'_>,
    vm: &VM,
    s: &[u8],
) -> Handle<'s, DenseString> {
    let units =
        DenseString::decode_wtf8(s).expect("frontends produce valid WTF-8 string constants");
    vm.interner().intern(heap, scope, StringData::Utf16(&units))
}
