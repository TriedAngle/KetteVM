//! ES 28.2: the Proxy constructor and Proxy.revocable.

use crate::JSRuntime;
use vm_core::{
    Args, Array, CallInfo, FixedArrayInit, HostCtx, Object, ObjectInit, PropertyDescriptor, Smi,
    Value, VmError, bail, proxy::Proxy,
};

use crate::register_natives;

register_natives! {
    proxy -> proxy_constructor,
    proxy_revocable,
    proxy_revoke,
}

/// `Proxy ( target, handler )`
/// [ES 28.2.1.1](https://tc39.es/ecma262/#sec-proxy-target-handler)
/// Requires `new`; both arguments must be Objects. The proxy map mirrors the
/// target's callability so `typeof` and `[[Call]]`/`[[Construct]]` dispatch
/// stay observable.
fn proxy_constructor<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let construct = call.new_target.is_some();
    let HostCtx { heap, state, .. } = ctx;
    if !construct {
        bail!(heap, state, VmError::ProxyRequiresNew);
    }
    let target = args.get_handle(heap, 0);
    let handler = args.get_handle(heap, 1);
    let ok = target.get(heap).is_object(heap) && handler.get(heap).is_object(heap);
    if !ok {
        bail!(heap, state, VmError::ProxyBadTargetOrHandler);
    }
    Ok(state.handle_scope(|scope| Proxy::allocate(heap, &scope, target, handler).erase()))
}

/// `Proxy.revocable ( target, handler )`
/// [ES 28.2.2.1](https://tc39.es/ecma262/#sec-proxy.revocable)
/// Returns `{ proxy, revoke }`; `revoke` is a built-in function with no
/// arguments that revokes `proxy` and returns `undefined` (idempotently).
fn proxy_revocable<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let known = &ctx.runtime::<JSRuntime>().known;
    let idx = &ctx.runtime::<JSRuntime>().indices;
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let target = args.get_handle(heap, 0);
    let handler = args.get_handle(heap, 1);
    let ok = target.get(heap).is_object(heap) && handler.get(heap).is_object(heap);
    if !ok {
        bail!(heap, state, VmError::ProxyBadTargetOrHandler);
    }
    state.handle_scope(|scope| -> vm_core::Result<Value<'_>> {
        let proxy = scope.handle(Proxy::allocate(heap, &scope, target, handler));
        // revoke = `%__revokeProxy%` bound to the proxy (ES 20.2.4: a
        // built-in function with [[RevocableProxy]]; the revocation itself
        // is idempotent, so no done-flag is needed). A bound function has
        // no `prototype` own property, like a built-in.
        let fn_map = vm
            .known()
            .non_constructor_function_map
            .get_handle(heap, &scope);
        let target = Object::native_function(vm, heap, &scope, idx.proxy_revoke, 0, None, fn_map);
        let bound_args = scope.handle(Array::from_values(
            heap,
            &scope,
            scope.stage(&[proxy.get(heap).erase()]),
        ));
        let map = vm.known().bound_function_map.get_handle(heap, &scope);
        let slots = heap.alloc_handle(
            &scope,
            FixedArrayInit::new(scope.stage(&[
                target.get(heap).erase(),
                vm.known().undefined.get(heap).erase(),
                bound_args.get(heap).erase(),
            ])),
        );
        let bound = heap.alloc_handle(&scope, ObjectInit::new(map).with_slots(slots));
        let prototype = vm
            .known()
            .function_prototype
            .get_handle(heap, &scope)
            .erase();
        if let Err(err) = Object::set_prototype_ordinary(heap, &scope, bound, prototype) {
            bail!(heap, state, err);
        }
        // Built-in function properties: length 0 first, then name "".
        let length_key = vm.known().strings.length.get_handle(heap, &scope);
        let zero = scope.handle(Smi::new(0).into_value());
        let length_attrs = PropertyDescriptor::Data {
            value: zero,
            writable: false,
            enumerable: false,
            configurable: true,
        };
        let _ = Object::define_own_property_ordinary(heap, &scope, bound, length_key, length_attrs);
        let name_key = vm.known().strings.name.get_handle(heap, &scope);
        let name_value = heap.known().strings.empty.get_handle(heap, &scope).erase();
        let builtin_attrs = PropertyDescriptor::Data {
            value: name_value,
            writable: false,
            enumerable: false,
            configurable: true,
        };
        let _ = Object::define_own_property_ordinary(heap, &scope, bound, name_key, builtin_attrs);
        let revoke = bound.get(heap).erase();
        let revoke = scope.handle(revoke);
        let map = vm.known().object_initial_map.get_handle(heap, &scope);
        let obj = heap.alloc_handle(&scope, ObjectInit::new(map));
        let proxy_name = known.strings.proxy.get_handle(heap, &scope);
        let _ = Object::define_own_property_ordinary(
            heap,
            &scope,
            obj,
            proxy_name,
            PropertyDescriptor::data(proxy.erase()),
        );
        let revoke_name = known.strings.revoke.get_handle(heap, &scope);
        let _ = Object::define_own_property_ordinary(
            heap,
            &scope,
            obj,
            revoke_name,
            PropertyDescriptor::data(revoke.erase()),
        );
        Ok(obj.get(heap).erase())
    })
}

/// Hidden `__revokeProxy(p)`: nulls the proxy's target/handler slots
/// (idempotent — a null handler already means revoked). Called only by
/// the REVOKE_PRELUDE closure, which guards it with a done-flag.
fn proxy_revoke<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let proxy = args.get_handle(heap, 0);
    state.handle_scope(|scope| {
        if let Some(proxy) = scope.cast::<vm_core::ProxyObject>(heap, proxy.get(heap)) {
            Proxy::revoke(heap, proxy);
        }
    });
    Ok(vm.known().undefined.get(heap).erase())
}
