use vm_core::{
    Args, CallInfo, Convert, HostCtx, Object, Tagged, Value, VmError, WrapperKind, bail,
    extend_lifetime,
};

use crate::register_natives;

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
) -> vm_core::Result<Tagged<'a, Value>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let Some(new_target) = call.new_target else {
        let arg = args.get(heap, 0);
        return Ok(Convert::boolean(heap, arg.is_truthy(heap)));
    };
    state.handle_scope(|scope| -> vm_core::Result<Tagged<'_, Value>> {
        let arg = args.get(heap, 0);
        let value = scope.handle(Convert::boolean(heap, arg.is_truthy(heap)));
        let obj = scope.handle(Object::create_wrapper_from_constructor(
            vm,
            heap,
            state,
            new_target,
            WrapperKind::Boolean,
            value,
        )?);
        Ok(obj.as_tagged(heap).erase())
    })
}

/// `Boolean.prototype.valueOf ( )`
/// [ES 20.3.3.3](https://tc39.es/ecma262/#sec-boolean.prototype.valueof)
/// Returns the [[BooleanData]] of the receiver (ThisBooleanValue).
fn boolean_value_of<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    _args: Args,
) -> vm_core::Result<Tagged<'a, Value>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    match call
        .receiver
        .as_tagged(heap)
        .wrapper_value(heap, vm.known(), WrapperKind::Boolean)
    {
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
) -> vm_core::Result<Tagged<'a, Value>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let Some(v) =
        call.receiver
            .as_tagged(heap)
            .wrapper_value(heap, vm.known(), WrapperKind::Boolean)
    else {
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
