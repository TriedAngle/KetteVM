use crate::symbol::{Symbol, descriptive_string};
use crate::{JSRuntime, JsConvert, WrapperKind, register_natives};
use vm_core::{
    Args, CallInfo, Convert, Dynamic, Handle, HandleScope, Heap, HostCtx, Object, Smi, StringRef,
    ThreadState, VM, Value, VmError, bail, extend_lifetime,
};

register_natives! {
    string -> string_constructor,
    string_value_of,
    string_to_string,
    string_index_of,
    string_includes,
    string_starts_with,
    string_ends_with,
}

/// `String ( value )`
/// [ES 22.1.1.1](https://tc39.es/ecma262/#sec-string-constructor-string-value)
/// Converts `value` to a string (describing Symbols); under `new` it wraps it.
fn string_constructor<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.handle_scope(|scope| -> vm_core::Result<Value<'_>> {
        // ES 22.1.1.1: a missing argument is the empty string, not "undefined".
        let arg = if !args.is_empty() {
            args.get_handle(heap, 0)
        } else {
            heap.known().strings.empty.get_handle(heap, &scope).erase()
        };
        if call.new_target.is_none()
            && let Some(sym) = arg.get(heap).cast::<Symbol>(heap)
        {
            let sym = scope.handle(sym);
            return Ok(descriptive_string(heap, &scope, sym).get(heap).erase());
        }
        let s = scope.handle(Object::to_string(vm, heap, state, arg)?);
        let Some(new_target) = call.new_target else {
            return Ok(s.get(heap));
        };
        let map = vm
            .runtime::<JSRuntime>()
            .known
            .string_wrapper_map
            .get_handle(heap, &scope);
        let slots = scope.stage(&[s.get(heap)]);
        let obj = Object::create_from_constructor(vm, heap, state, &scope, new_target, map, slots)?;
        Ok(obj.get(heap).erase())
    })
}

/// `String.prototype.valueOf ( )`
/// [ES 22.1.3.35](https://tc39.es/ecma262/#sec-string.prototype.valueof)
/// Returns the [[StringData]] of the receiver.
fn string_value_of<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    _args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    match JsConvert::wrapper_value(
        call.receiver.get(heap),
        heap,
        vm.known(),
        WrapperKind::String,
    ) {
        Some(v) => Ok(extend_lifetime!(heap, v)),
        None => bail!(heap, state, VmError::IncompatibleStringReceiver),
    }
}

/// `String.prototype.toString ( )`
/// [ES 22.1.3.29](https://tc39.es/ecma262/#sec-string.prototype.tostring)
/// Returns the [[StringData]] of the receiver.
fn string_to_string<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    string_value_of(ctx, call, args)
}

fn coerce_search_pair<'s>(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    scope: &'s HandleScope<'_>,
    receiver: Handle<'_, Dynamic>,
    search: Handle<'_, Dynamic>,
) -> vm_core::Result<(Handle<'s, Dynamic>, Handle<'s, Dynamic>)> {
    if receiver.get(heap).is_nullish(heap) {
        bail!(heap, state, VmError::CannotConvertNullishToObject);
    }
    let s = scope.handle(Object::to_string(vm, heap, state, receiver)?);
    let needle = scope.handle(Object::to_string(vm, heap, state, search)?);
    Ok((s, needle))
}

/// `String.prototype.indexOf ( searchString [ , position ] )`
/// [ES 22.1.3.9](https://tc39.es/ecma262/#sec-string.prototype.indexof)
/// Returns the first UTF-16 code-unit index of `searchString` at or after `position`, or `-1`.
fn string_index_of<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.handle_scope(|scope| {
        let (s, needle) = coerce_search_pair(
            vm,
            heap,
            state,
            &scope,
            call.receiver,
            args.get_handle(heap, 0),
        )?;
        let pos = JsConvert::to_integer_or_infinity(vm, heap, state, args.get_handle(heap, 1))?;
        let s_ref = StringRef::try_from(heap, s.get(heap)).expect("ToString returns a string");
        let n_ref = StringRef::try_from(heap, needle.get(heap)).expect("ToString returns a string");
        let start = pos.clamp(0.0, s_ref.len() as f64) as usize;
        let idx = s_ref
            .find_units(heap, n_ref, start)
            .map_or(-1, |i| i as i64);
        Ok(Smi::new(idx).into_value())
    })
}

/// `String.prototype.includes ( searchString [ , position ] )`
/// [ES 22.1.3.8](https://tc39.es/ecma262/#sec-string.prototype.includes)
/// Returns `true` if `searchString` occurs at or after `position`.
fn string_includes<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.handle_scope(|scope| {
        // TODO: throw TypeError when searchString is a RegExp (IsRegExp check).
        let (s, needle) = coerce_search_pair(
            vm,
            heap,
            state,
            &scope,
            call.receiver,
            args.get_handle(heap, 0),
        )?;
        let pos = JsConvert::to_integer_or_infinity(vm, heap, state, args.get_handle(heap, 1))?;
        let s_ref = StringRef::try_from(heap, s.get(heap)).expect("ToString returns a string");
        let n_ref = StringRef::try_from(heap, needle.get(heap)).expect("ToString returns a string");
        let start = pos.clamp(0.0, s_ref.len() as f64) as usize;
        Ok(Convert::boolean(
            heap,
            s_ref.find_units(heap, n_ref, start).is_some(),
        ))
    })
}

/// `String.prototype.startsWith ( searchString [ , position ] )`
/// [ES 22.1.3.26](https://tc39.es/ecma262/#sec-string.prototype.startswith)
/// Returns `true` if the code units starting at `position` match `searchString`.
fn string_starts_with<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.handle_scope(|scope| {
        // TODO: throw TypeError when searchString is a RegExp (IsRegExp check).
        let (s, needle) = coerce_search_pair(
            vm,
            heap,
            state,
            &scope,
            call.receiver,
            args.get_handle(heap, 0),
        )?;
        let pos = JsConvert::to_integer_or_infinity(vm, heap, state, args.get_handle(heap, 1))?;
        let s_ref = StringRef::try_from(heap, s.get(heap)).expect("ToString returns a string");
        let n_ref = StringRef::try_from(heap, needle.get(heap)).expect("ToString returns a string");
        let start = pos.clamp(0.0, s_ref.len() as f64) as usize;
        Ok(Convert::boolean(
            heap,
            s_ref.starts_with_units(heap, n_ref, start),
        ))
    })
}

/// `String.prototype.endsWith ( searchString [ , endPosition ] )`
/// [ES 22.1.3.7](https://tc39.es/ecma262/#sec-string.prototype.endswith)
/// Returns `true` if the code units ending at `endPosition` match `searchString`.
fn string_ends_with<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.handle_scope(|scope| {
        // TODO: throw TypeError when searchString is a RegExp (IsRegExp check).
        let (s, needle) = coerce_search_pair(
            vm,
            heap,
            state,
            &scope,
            call.receiver,
            args.get_handle(heap, 0),
        )?;
        let end_arg = args.get_handle(heap, 1);
        let len = StringRef::try_from(heap, s.get(heap))
            .expect("ToString returns a string")
            .len();
        let pos = if end_arg.get(heap) == heap.known().undefined.get(heap) {
            len as f64
        } else {
            JsConvert::to_integer_or_infinity(vm, heap, state, end_arg)?
        };
        let s_ref = StringRef::try_from(heap, s.get(heap)).expect("ToString returns a string");
        let n_ref = StringRef::try_from(heap, needle.get(heap)).expect("ToString returns a string");
        let end = pos.clamp(0.0, len as f64) as usize;
        Ok(Convert::boolean(
            heap,
            s_ref.ends_with_units(heap, n_ref, end),
        ))
    })
}
