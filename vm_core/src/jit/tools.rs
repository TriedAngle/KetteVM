use super::{JitInstall, JitInstallResult};
use crate::{
    Args, CallInfo, CallableInfoObject, Convert, Errors, FixedByteArray, Handle, HandleScope,
    HandleSlice, Heap, HostCtx, KetteTools, Map, MapInit, MapKind, Object, Result as VmResult,
    SetupError, SlotFlags, Smi, StringRef, Tagged, VM, Value, VmError,
};
use bytecode::{OPERAND_SIZES_NARROW, OPERAND_SIZES_WIDE, Opcode, Operand};
use std::time::Duration;

pub fn install(vm: &mut VM) -> Result<(), SetupError> {
    let register = vm.register_native(jit_register);
    let wake = vm.register_native(jit_wake);
    let wait = vm.register_native(jit_wait);
    let next_batch = vm.register_native(jit_next_batch);
    let install_batch = vm.register_native(jit_install_batch);
    let fail = vm.register_native(jit_fail);
    let retry = vm.register_native(jit_retry);
    let describe = vm.register_native(jit_describe);
    let request_info = vm.register_native(jit_request_info);
    let opcode_table = vm.register_native(jit_opcode_table);
    let stats = vm.register_native(jit_stats);

    let mut thread = vm.attach();
    thread.handle_scope(|vm, heap, _, scope| {
        let primitives = KetteTools::primitives(heap, vm.interner(), &scope)
            .expect("KetteTools primitives are installed before the jit tools");
        let prototype = heap
            .known()
            .object_prototype
            .get_handle(heap, &scope)
            .erase();
        let map = heap.allocate_handle::<Map>(
            MapInit {
                kind: MapKind::OBJECT.union(MapKind::EXTENDABLE),
                value_slot_count: 0,
                descriptors: &[],
                prototype,
            },
            &scope,
        );
        let namespace = scope.handle(heap.new_object(&scope, map, HandleSlice::EMPTY));

        let methods = [
            ("register", register, 0),
            ("wake", wake, 0),
            ("wait", wait, 1),
            ("nextBatch", next_batch, 1),
            ("installBatch", install_batch, 1),
            ("fail", fail, 2),
            ("retry", retry, 1),
            ("describe", describe, 1),
            ("requestInfo", request_info, 1),
            ("opcodeTable", opcode_table, 0),
            ("stats", stats, 0),
        ];
        for (name, index, arity) in methods {
            Object::install_method(vm, heap, &scope, namespace, name, index, arity);
        }

        Object::install_data(
            vm,
            heap,
            &scope,
            primitives,
            "jit",
            namespace.erase(),
            SlotFlags::DATA,
        );
    });
    Ok(())
}

fn jit_register<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    _args: Args,
) -> VmResult<Tagged<'a, Value>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    if !vm.register_jit() {
        return Err(Errors::throw_with(
            heap,
            state,
            VmError::EvalError,
            "JIT is disabled",
        ));
    }
    Ok(call.receiver.as_tagged(heap))
}

fn jit_wake<'a>(ctx: HostCtx<'a>, _call: CallInfo<'_>, _args: Args) -> VmResult<Tagged<'a, Value>> {
    ctx.vm.jit().wake();
    Ok(ctx.heap.known().undefined.get(ctx.heap).erase())
}

fn jit_wait<'a>(ctx: HostCtx<'a>, _call: CallInfo<'_>, args: Args) -> VmResult<Tagged<'a, Value>> {
    let HostCtx { vm, heap, .. } = ctx;
    let millis = args
        .get_handle(heap, 0)
        .as_tagged(heap)
        .to_i64()
        .unwrap_or(1000);
    let millis = millis.max(0) as u64;
    let ready = heap.enter_syscall(|| vm.jit().wait(Duration::from_millis(millis)));
    Ok(Convert::boolean(heap, ready))
}

fn jit_next_batch<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> VmResult<Tagged<'a, Value>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let max = args
        .get_handle(heap, 0)
        .as_tagged(heap)
        .to_i64()
        .unwrap_or(16)
        .clamp(0, 256) as usize;
    let batch = vm.jit().take_batch(max);
    Ok(state.handle_scope(|scope| {
        let mut records = Vec::with_capacity(batch.len());
        for item in batch {
            let values = [
                scope.handle(Smi::new(item.token as i64).into_tagged()),
                scope.handle(Smi::new(item.reason as i64).into_tagged()),
            ];
            let staged = scope.stage_handles(&values);
            records.push(scope.handle(heap.new_array(&scope, staged)));
        }
        let staged = scope.stage_handles(&records);
        heap.new_array(&scope, staged).erase()
    }))
}

fn jit_install_batch<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> VmResult<Tagged<'a, Value>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let mut installs = Vec::new();
    let mut results = Vec::new();

    if let Some(batch) = args
        .get_handle(heap, 0)
        .as_tagged(heap)
        .get_as::<Object>(heap)
    {
        for index in 0..batch.as_ref().length() {
            let Some(record) = batch.as_ref().element_value(heap, index) else {
                continue;
            };
            let Some(record) = record.get_as::<Object>(heap) else {
                continue;
            };
            let token = record
                .as_ref()
                .element_value(heap, 0)
                .and_then(|value| value.to_i64());
            let Some(token) = token.and_then(|token| u32::try_from(token).ok()) else {
                continue;
            };
            let Some(code) = record
                .as_ref()
                .element_value(heap, 1)
                .and_then(|value| value.get_as::<FixedByteArray>(heap))
            else {
                vm.jit()
                    .fail(token, "jit.installBatch expects a byte array");
                results.push(JitInstallResult {
                    token,
                    ok: false,
                    message: Some("jit.installBatch expects a byte array".to_string()),
                });
                continue;
            };
            let entry_offset = record
                .as_ref()
                .element_value(heap, 2)
                .and_then(|value| value.to_i64())
                .unwrap_or(0);
            let Ok(entry_offset) = usize::try_from(entry_offset) else {
                vm.jit().fail(token, "invalid jit entry offset");
                results.push(JitInstallResult {
                    token,
                    ok: false,
                    message: Some("invalid jit entry offset".to_string()),
                });
                continue;
            };
            installs.push(JitInstall {
                token,
                code: code.as_ref().as_slice().to_vec(),
                entry_offset,
            });
        }
    }

    results.extend(vm.jit().install_batch(installs));
    Ok(state.handle_scope(|scope| {
        let mut records = Vec::with_capacity(results.len());
        for result in results {
            let mut values = Vec::with_capacity(3);
            values.push(scope.handle(Smi::new(result.token as i64).into_tagged()));
            values.push(scope.handle(Convert::boolean(heap, result.ok)));
            match result.message {
                Some(message) => {
                    let message = vm.interner().intern_str(heap, &scope, &message);
                    values.push(scope.handle(message.as_tagged(heap).erase()));
                }
                None => {
                    values.push(heap.known().null.get_handle(heap, &scope).erase());
                }
            }
            let staged = scope.stage_handles(&values);
            records.push(scope.handle(heap.new_array(&scope, staged)));
        }
        let staged = scope.stage_handles(&records);
        heap.new_array(&scope, staged).erase()
    }))
}

fn jit_fail<'a>(ctx: HostCtx<'a>, _call: CallInfo<'_>, args: Args) -> VmResult<Tagged<'a, Value>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let Some(token) = args
        .get_handle(heap, 0)
        .as_tagged(heap)
        .to_i64()
        .and_then(|token| u32::try_from(token).ok())
    else {
        return Err(Errors::throw_with(
            heap,
            state,
            VmError::InvalidOperandType,
            "jit.fail expects a token",
        ));
    };
    let message = StringRef::try_from(heap, args.get_handle(heap, 1).as_tagged(heap))
        .map(|message| message.to_rust_string(heap))
        .unwrap_or_default();
    Ok(Convert::boolean(heap, vm.jit().fail(token, &message)))
}

fn jit_retry<'a>(ctx: HostCtx<'a>, _call: CallInfo<'_>, args: Args) -> VmResult<Tagged<'a, Value>> {
    let HostCtx { vm, heap, .. } = ctx;
    let ok = args
        .get_handle(heap, 0)
        .as_tagged(heap)
        .to_i64()
        .and_then(|token| u32::try_from(token).ok())
        .is_some_and(|token| vm.jit().retry(token));
    Ok(Convert::boolean(heap, ok))
}

fn jit_describe<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> VmResult<Tagged<'a, Value>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.handle_scope(|scope| {
        let value = args.get_handle(heap, 0).as_tagged(heap);
        let info = if let Some(object) = value.get_as::<Object>(heap) {
            object.as_ref().callable_info(heap)
        } else {
            value.get_as::<CallableInfoObject>(heap)
        };
        let Some(info) = info else {
            return Err(Errors::throw_with(
                heap,
                state,
                VmError::InvalidOperandType,
                "jit.describe expects a function or callable info",
            ));
        };
        let token = info
            .jit_entry()
            .map(|entry| unsafe { entry.as_ref() }.token())
            .map_or(-1, |token| token as i64);
        match snapshot(vm, heap, &scope, scope.handle(info), token, -1) {
            Some(record) => Ok(record.as_tagged(heap)),
            None => Err(Errors::throw_with(
                heap,
                state,
                VmError::InvalidOperandType,
                "jit.describe expects a bytecode function",
            )),
        }
    })
}

fn jit_request_info<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> VmResult<Tagged<'a, Value>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let Some(token) = args
        .get_handle(heap, 0)
        .as_tagged(heap)
        .to_i64()
        .and_then(|token| u32::try_from(token).ok())
    else {
        return Err(Errors::throw_with(
            heap,
            state,
            VmError::InvalidOperandType,
            "jit.requestInfo expects a token",
        ));
    };
    let Some(slot) = vm.jit().request_info_slot(token) else {
        return Err(Errors::throw_with(
            heap,
            state,
            VmError::InvalidOperandType,
            "jit.requestInfo expects an active request token",
        ));
    };
    state.handle_scope(|scope| {
        // Safety: the request keeps this slot rooted and updated until
        // install/fail, and the slot is visited by the GC.
        let info = unsafe { Handle::<CallableInfoObject>::from_location(slot) };
        match snapshot(vm, heap, &scope, info, token as i64, -1) {
            Some(record) => Ok(record.as_tagged(heap)),
            None => Err(Errors::throw_with(
                heap,
                state,
                VmError::InvalidOperandType,
                "jit request has no bytecode",
            )),
        }
    })
}

fn snapshot<'s>(
    vm: &VM,
    heap: &mut Heap,
    scope: &'s HandleScope<'_>,
    info: Handle<'s, CallableInfoObject>,
    token: i64,
    reason: i64,
) -> Option<Handle<'s, Value>> {
    let info_handle = info;
    let info = info.as_tagged(heap);
    let code = info.code(heap)?.as_ref().as_slice().to_vec();

    let mut constants = Vec::with_capacity(info.constants.get(heap).len());
    for index in 0..info.constants.get(heap).len() {
        constants.push(info.constants.get(heap).as_ref().at(heap, index));
    }
    let constants = scope.stage(&constants);

    let mut handlers = Vec::new();
    if let Some(table) = info.handlers.get(heap) {
        for index in 0..table.len() {
            let entry = table.as_ref().entry(index);
            handlers.push(Smi::new(entry.try_start as i64).into_tagged());
            handlers.push(Smi::new(entry.try_end as i64).into_tagged());
            handlers.push(Smi::new(entry.handler_pc as i64).into_tagged());
        }
    }
    let handlers = scope.stage(&handlers);

    let name = info.name(heap).map(|name| {
        StringRef::try_from(heap, name.erase())
            .map(|name| name.to_rust_string(heap))
            .unwrap_or_default()
    });
    let register_count = info.register_count() as i64;
    let formal_min = info.formal_min() as i64;
    let kind = info.function_kind() as i64;
    let flags = info.descriptor() as i64;
    let source_unit = info.source_unit() as i64;
    let source_start = info.source_start() as i64;
    let source_end = info.source_end() as i64;
    let tail_callable = info.tail_callable();

    let bytecode = heap.allocate_handle::<FixedByteArray>(&code, scope);
    let constants = scope.handle(heap.new_array(scope, constants));
    let handlers = scope.handle(heap.new_array(scope, handlers));
    let name = match name {
        Some(text) => {
            let name = vm.interner().intern_str(heap, scope, &text);
            scope.handle(name.as_tagged(heap).erase())
        }
        None => heap.known().null.get_handle(heap, scope).erase(),
    };
    let feedback = KetteTools::feedback_snapshot(vm, heap, scope, info_handle);

    let values = [
        scope.handle(Smi::new(token).into_tagged()),
        scope.handle(Smi::new(reason).into_tagged()),
        name,
        scope.handle(bytecode.as_tagged(heap).erase()),
        scope.handle(constants.as_tagged(heap).erase()),
        scope.handle(handlers.as_tagged(heap).erase()),
        scope.handle(Smi::new(register_count).into_tagged()),
        scope.handle(Smi::new(formal_min).into_tagged()),
        scope.handle(Smi::new(kind).into_tagged()),
        scope.handle(Smi::new(flags).into_tagged()),
        scope.handle(Smi::new(source_unit).into_tagged()),
        scope.handle(Smi::new(source_start).into_tagged()),
        scope.handle(Smi::new(source_end).into_tagged()),
        scope.handle(Convert::boolean(heap, tail_callable)),
        feedback,
    ];
    let staged = scope.stage_handles(&values);
    Some(scope.handle(heap.new_array(scope, staged).erase()))
}

fn jit_opcode_table<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    _args: Args,
) -> VmResult<Tagged<'a, Value>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    Ok(state.handle_scope(|scope| {
        let null = heap.known().null.get_handle(heap, &scope).erase();
        let mut records = Vec::with_capacity(256);
        for byte in 0..=u8::MAX {
            let mut values = Vec::new();
            match Opcode::from_byte(byte) {
                Some(opcode) => {
                    let name = format!("{opcode:?}");
                    let name = vm.interner().intern_str(heap, &scope, &name);
                    values.push(scope.handle(Smi::new(1).into_tagged()));
                    values.push(scope.handle(name.as_tagged(heap).erase()));
                    values.push(scope.handle(
                        Smi::new(OPERAND_SIZES_NARROW[opcode as usize] as i64).into_tagged(),
                    ));
                    values.push(scope.handle(
                        Smi::new(OPERAND_SIZES_WIDE[opcode as usize] as i64).into_tagged(),
                    ));
                    values.push(scope.handle(Convert::boolean(heap, opcode.reads_acc())));
                    values.push(scope.handle(Convert::boolean(heap, opcode.writes_acc())));
                    values.push(
                        scope.handle(
                            Smi::new(opcode.written_reg().map_or(-1, |register| register as i64))
                                .into_tagged(),
                        ),
                    );
                    for operand in opcode.operands() {
                        let kind = match operand {
                            Operand::Register => 0,
                            Operand::RegisterListStart => 1,
                            Operand::RegisterCount => 2,
                            Operand::Immediate => 3,
                            Operand::UImmediate => 4,
                            Operand::Index => 5,
                        };
                        values.push(scope.handle(Smi::new(kind).into_tagged()));
                    }
                }
                None => {
                    values.push(scope.handle(Smi::new(0).into_tagged()));
                    values.push(null);
                    for _ in 0..5 {
                        values.push(scope.handle(Smi::new(0).into_tagged()));
                    }
                }
            }
            let staged = scope.stage_handles(&values);
            records.push(scope.handle(heap.new_array(&scope, staged)));
        }
        let staged = scope.stage_handles(&records);
        heap.new_array(&scope, staged).erase()
    }))
}

fn jit_stats<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    _args: Args,
) -> VmResult<Tagged<'a, Value>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let stats = vm.jit().stats();
    Ok(state.handle_scope(|scope| {
        let values = [
            Convert::boolean(heap, stats.enabled),
            Smi::new(stats.pending as i64).into_tagged(),
            Smi::new(stats.compiling as i64).into_tagged(),
            Smi::new(stats.cold as i64).into_tagged(),
            Smi::new(stats.compiled as i64).into_tagged(),
            Smi::new(stats.failed as i64).into_tagged(),
            Smi::new(stats.code_pages as i64).into_tagged(),
            Smi::new(stats.code_mapped as i64).into_tagged(),
            Smi::new(stats.code_used as i64).into_tagged(),
        ];
        let staged = scope.stage(&values);
        heap.new_array(&scope, staged).erase()
    }))
}
