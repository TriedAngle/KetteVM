use crate::{JSRuntime, JsConvert, WrapperKind, register_natives};
use vm_core::{Args, CallInfo, Convert, HostCtx, Object, Value, VmError, bail, extend_lifetime};

register_natives! {
    boolean -> boolean_constructor,
    boolean_value_of,
    boolean_to_string,
}

/// `Boolean ( value )`
/// [ES 20.3.1.1](https://tc39.es/ecma262/#sec-boolean-constructor-boolean-value)
/// Converts `value` with ToBoolean; under `new` it wraps that Boolean.
fn boolean_constructor<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let Some(new_target) = call.new_target else {
        let arg = args.get(heap, 0);
        return Ok(Convert::boolean(heap, arg.is_truthy(heap)));
    };
    state.handle_scope(|scope| -> vm_core::Result<Value<'_>> {
        let arg = args.get(heap, 0);
        let map = vm
            .runtime::<JSRuntime>()
            .known
            .boolean_wrapper_map
            .get_handle(heap, &scope);
        let slots = scope.stage(&[Convert::boolean(heap, arg.is_truthy(heap))]);
        let obj = Object::create_from_constructor(vm, heap, state, &scope, new_target, map, slots)?;
        Ok(obj.get(heap).erase())
    })
}

/// `Boolean.prototype.valueOf ( )`
/// [ES 20.3.3.3](https://tc39.es/ecma262/#sec-boolean.prototype.valueof)
/// Returns the [[BooleanData]] of the receiver (ThisBooleanValue).
fn boolean_value_of<'a>(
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
        WrapperKind::Boolean,
    ) {
        Some(v) => Ok(extend_lifetime!(heap, v)),
        None => bail!(heap, state, VmError::IncompatibleBooleanReceiver),
    }
}

/// `Boolean.prototype.toString ( )`
/// [ES 20.3.3.2](https://tc39.es/ecma262/#sec-boolean.prototype.tostring)
/// Returns "true" or "false" for the receiver's [[BooleanData]].
fn boolean_to_string<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    _args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let Some(v) = JsConvert::wrapper_value(
        call.receiver.get(heap),
        heap,
        vm.known(),
        WrapperKind::Boolean,
    ) else {
        bail!(heap, state, VmError::IncompatibleBooleanReceiver);
    };
    let value = v == vm.known().true_object.get(heap);
    let known = vm.known();
    if value {
        Ok(known.strings.true_.get(heap).erase())
    } else {
        Ok(known.strings.false_.get(heap).erase())
    }
}
