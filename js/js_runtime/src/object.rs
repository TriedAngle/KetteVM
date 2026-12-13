//! ES 20.1: the Object constructor, statics, and prototype methods.
use crate::JSRuntime;
use vm_core::{
    Args, CallInfo, Compare, Convert, DenseString, Errors, Handle, HandleScope, HandleSlice, Heap,
    HostCtx, NativeIndex, Object, PartialDescriptor, Result, Symbol, Tagged, ThreadState, VM,
    Value, VmError, bail,
};

use crate::register_natives;

register_natives! {
    object_to_string,
    object -> object_constructor,
    object_create,
    object_define_properties,
    object_get_prototype_of,
    object_set_prototype_of,
    object_has_own_property,
    object_is,
    object_property_is_enumerable,
    object_proto_get,
    object_proto_set,
    object_get_own_property_names,
    object_get_own_property_descriptor,
    object_define_property,
    object_prevent_extensions,
    object_is_extensible,
    object_seal,
    object_freeze,
    object_is_frozen,
    object_is_sealed,
}

/// `Object.prototype.toString ( )`
/// [ES 20.1.3.6](https://tc39.es/ecma262/#sec-object.prototype.tostring)
/// The builtin tag from internal slots, overridden by a String `@@toStringTag`.
fn object_to_string<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    _args: Args,
) -> vm_core::Result<Tagged<'a, Value>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    // May run from another front end (e.g. Kette printing an object).
    let known = &vm.runtime::<JSRuntime>().known;

    fn tag_string<'a>(heap: &'a mut Heap, scope: &HandleScope<'_>, tag: &str) -> Tagged<'a, Value> {
        DenseString::from_utf8(heap, scope, &format!("[object {tag}]"))
            .as_tagged(heap)
            .erase()
    }

    state.handle_scope(|scope| {
        let receiver = scope.handle(call.receiver.as_tagged(heap));
        let value = receiver.as_tagged(heap);
        if value == vm.known().undefined.get(heap) {
            return Ok(tag_string(heap, &scope, "Undefined"));
        }
        if value == vm.known().null.get(heap) {
            return Ok(tag_string(heap, &scope, "Null"));
        }
        let object = if value.is_primitive(heap) {
            match Convert::to_object(vm, heap, state, &scope, receiver) {
                Ok(object) => scope.handle(object.as_tagged(heap).erase()),
                // TODO: BigInt wrappers are unimplemented.
                Err(_) => return Ok(tag_string(heap, &scope, "Object")),
            }
        } else {
            receiver
        };
        let Some(default_tag) = Object::builtin_tag(heap, object.as_tagged(heap)) else {
            bail!(heap, state, VmError::RevokedProxy);
        };
        let symbol = known.to_string_tag_symbol.get_handle(heap, &scope).erase();
        let tag = scope.handle(Object::get_property(
            vm,
            heap,
            state,
            vm_core::GetRequest::new(object, symbol),
        )?);
        let tag = tag
            .as_tagged(heap)
            .get_as::<DenseString>(heap)
            .map(|tag| tag.to_rust_string(heap))
            .unwrap_or_else(|| default_tag.to_string());
        Ok(tag_string(heap, &scope, &tag))
    })
}

/// `Object ( value )`
/// [ES 20.1.1.1](https://tc39.es/ecma262/#sec-object-value)
/// Boxes primitives; a `new.target` other than `%Object%` creates an object
/// from its prototype and ignores `value`.
fn object_constructor<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Tagged<'a, Value>> {
    let object_index = ctx.runtime::<JSRuntime>().indices.object;
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.handle_scope(|scope| -> vm_core::Result<Tagged<'_, Value>> {
        if let Some(new_target) = call.new_target
            && !is_native_function(heap, new_target.as_tagged(heap), object_index)
        {
            let map = vm.known().object_initial_map.get_handle(heap, &scope);
            let object = Object::create_from_constructor(
                vm,
                heap,
                state,
                &scope,
                new_target,
                map,
                HandleSlice::EMPTY,
            )?;
            return Ok(object.as_tagged(heap).erase());
        }
        let value = args.get_handle(heap, 0);
        if value.as_tagged(heap).is_nullish(heap) {
            return Ok(heap
                .new_object(
                    &scope,
                    vm.known().object_initial_map.get_handle(heap, &scope),
                    HandleSlice::EMPTY,
                )
                .erase());
        }
        // TODO: BigInt wrappers are unimplemented.
        match Convert::to_object(vm, heap, state, &scope, value) {
            Ok(object) => Ok(object.as_tagged(heap).erase()),
            Err(err) => Err(err),
        }
    })
}

fn is_native_function(heap: &Heap, value: Tagged<'_, Value>, index: NativeIndex) -> bool {
    value
        .as_heap_object()
        .and_then(|object| object.callable_info(heap))
        .and_then(|info| info.native_index(heap))
        == Some(index)
}

/// `Object.getPrototypeOf ( obj )`
/// [ES 20.1.2.12](https://tc39.es/ecma262/#sec-object.getprototypeof)
/// Coerces `obj` with `ToObject`, then returns its [[Prototype]].
fn object_get_prototype_of<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Tagged<'a, Value>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let value = args.get_handle(heap, 0);
    state.handle_scope(|scope| {
        let proto = Object::get_prototype_of(vm, heap, state, &scope, value)?;
        Ok(proto.as_tagged(heap))
    })
}

/// `get Object.prototype.__proto__`
/// [ES 20.1.3.8.1](https://tc39.es/ecma262/#sec-get-object.prototype.__proto__)
/// Coerces `this` with `ToObject`, then returns its [[Prototype]].
fn object_proto_get<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    _args: Args,
) -> vm_core::Result<Tagged<'a, Value>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let value = call.receiver;
    state.handle_scope(|scope| {
        let proto = Object::get_prototype_of(vm, heap, state, &scope, value)?;
        Ok(proto.as_tagged(heap))
    })
}

/// `set Object.prototype.__proto__`
/// [ES 20.1.3.8.2](https://tc39.es/ecma262/#sec-set-object.prototype.__proto__)
/// Changes [[Prototype]]; primitives and invalid `proto` values are ignored.
fn object_proto_set<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Tagged<'a, Value>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let receiver = call.receiver;
    let proto = args.get_handle(heap, 0);
    // RequireObjectCoercible precedes every other step.
    if receiver.as_tagged(heap).is_nullish(heap) {
        bail!(heap, state, VmError::InvalidOperandType);
    }
    // A non-object, non-null proto is ignored (step 2).
    if proto.as_tagged(heap).is_primitive(heap)
        && !proto
            .as_tagged(heap)
            .ptr_eq(vm.known().null.get(heap).erase())
    {
        return Ok(vm.known().undefined.get(heap).erase());
    }
    if receiver.as_tagged(heap).is_primitive(heap) {
        return Ok(vm.known().undefined.get(heap).erase());
    }
    let status = Object::set_prototype_of(vm, heap, state, receiver, proto)?;
    if !status {
        bail!(heap, state, VmError::ProxySetPrototypeOfFalse);
    }
    Ok(vm.known().undefined.get(heap).erase())
}

/// `Object.create ( proto, properties )`
/// [ES 20.1.2.2](https://tc39.es/ecma262/#sec-object.create)
/// A fresh ordinary object with `proto` as its [[Prototype]].
fn object_create<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Tagged<'a, Value>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.handle_scope(|scope| {
        let proto = args.get_handle(heap, 0);
        // If Type(proto) is neither Object nor Null, throw a TypeError
        if proto.as_tagged(heap).is_primitive(heap)
            && !proto
                .as_tagged(heap)
                .ptr_eq(vm.known().null.get(heap).erase())
        {
            bail!(heap, state, VmError::InvalidOperandType);
        }
        let map = vm.known().object_initial_map.get_handle(heap, &scope);
        let obj = heap
            .new_object(&scope, map, HandleSlice::EMPTY)
            .as_handle(&scope);
        if let Err(err) = Object::set_prototype_ordinary(heap, &scope, obj, proto) {
            bail!(heap, state, err);
        }
        let properties = args.get_handle(heap, 1);
        if !properties
            .as_tagged(heap)
            .ptr_eq(vm.known().undefined.get(heap).erase())
        {
            define_properties(vm, heap, state, &scope, obj, properties)?;
        }
        Ok(obj.as_tagged(heap).erase())
    })
}

/// `Object.prototype.hasOwnProperty ( value )`
/// [ES 20.1.3.2](https://tc39.es/ecma262/#sec-object.prototype.hasownproperty)
/// `HasOwnProperty` after coercing `this`; the key is coerced first.
fn object_has_own_property<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Tagged<'a, Value>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.handle_scope(|scope| -> vm_core::Result<Tagged<'_, Value>> {
        // ToPropertyKey precedes ToObject (ES 20.1.3.2 steps 1-2)
        let raw_key = args.get_handle(heap, 0);
        let key = Object::to_property_key(vm, heap, state, raw_key)?;
        let key = scope.handle(key).erase();
        let receiver = call.receiver;
        let receiver = Convert::to_object(vm, heap, state, &scope, receiver)?;
        let found =
            Object::get_own_property(vm, heap, state, &scope, receiver.erase(), key)?.is_some();
        Ok(Convert::boolean(heap, found))
    })
}

/// `Object.prototype.propertyIsEnumerable ( value )`
/// [ES 20.1.3.4](https://tc39.es/ecma262/#sec-object.prototype.propertyisenumerable)
/// `[[GetOwnProperty]]` of the coerced receiver; only own properties count.
fn object_property_is_enumerable<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Tagged<'a, Value>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.handle_scope(|scope| -> vm_core::Result<Tagged<'_, Value>> {
        // ToPropertyKey precedes ToObject (ES 20.1.3.4 steps 1-2)
        let raw_key = args.get_handle(heap, 0);
        let key = Object::to_property_key(vm, heap, state, raw_key)?;
        let key = scope.handle(key).erase();
        let receiver = call.receiver;
        let receiver = Convert::to_object(vm, heap, state, &scope, receiver)?;
        let enumerable =
            match Object::get_own_property(vm, heap, state, &scope, receiver.erase(), key)? {
                Some(own) => own.is_enumerable(),
                None => false,
            };
        Ok(Convert::boolean(heap, enumerable))
    })
}

/// `Object.getOwnPropertyNames ( obj )`
/// [ES 20.1.2.10](https://tc39.es/ecma262/#sec-object.getownpropertynames)
/// `GetOwnPropertyKeys(obj, string)`: the non-symbol keys of the object,
/// in ordinary property order.
fn object_get_own_property_names<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Tagged<'a, Value>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let value = args.get_handle(heap, 0);
    state.handle_scope(|scope| -> vm_core::Result<Tagged<'_, Value>> {
        // GetOwnPropertyKeys starts with ToObject (ES 20.1.2.11.1)
        let target = Convert::to_object(vm, heap, state, &scope, value)?;
        let keys = Object::own_property_keys(vm, heap, state, &scope, target.erase())?;
        let mut names: Vec<Handle<'_, Value>> = Vec::with_capacity(keys.len());
        for key in keys {
            let value = key.as_tagged(heap);
            if value.get_as::<Symbol>(heap).is_some() {
                continue;
            }
            // Internal element keys are Smis; [[OwnPropertyKeys]] yields the
            // string spelling of every array index.
            let name = if value.is_smi() {
                scope.handle(Convert::to_string(vm, heap, state, &scope, key)?)
            } else {
                key
            };
            names.push(name);
        }
        let staged = scope.stage_handles(&names);
        Ok(heap.new_array(&scope, staged).erase())
    })
}

/// `Object.getOwnPropertyDescriptor ( obj, key )`
/// [ES 20.1.2.7](https://tc39.es/ecma262/#sec-object.getownpropertydescriptor)
/// `[[GetOwnProperty]]` converted with FromPropertyDescriptor.
fn object_get_own_property_descriptor<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Tagged<'a, Value>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.handle_scope(|scope| -> vm_core::Result<Tagged<'_, Value>> {
        let raw_target = args.get_handle(heap, 0);
        let target = Convert::to_object(vm, heap, state, &scope, raw_target)?;
        let raw_key = args.get_handle(heap, 1);
        let key = Object::to_property_key(vm, heap, state, raw_key)?;
        let key = scope.handle(key).erase();
        let Some(own) = Object::get_own_property(vm, heap, state, &scope, target.erase(), key)?
        else {
            return Ok(vm.known().undefined.get(heap).erase());
        };
        let partial = PartialDescriptor::from(&own);
        Ok(Object::from_property_descriptor(heap, &scope, &partial)?.as_tagged(heap))
    })
}

/// `ObjectDefineProperties ( obj, properties )`
/// [ES 20.1.2.3.1](https://tc39.es/ecma262/#sec-objectdefineproperties)
/// Collects every enumerable own descriptor first, then defines them all.
fn define_properties<'s>(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    scope: &'s HandleScope<'_>,
    obj: Handle<'_, Object>,
    properties: Handle<'_, Value>,
) -> Result<()> {
    let properties = Convert::to_object(vm, heap, state, scope, properties)?.erase();
    let keys = Object::own_property_keys(vm, heap, state, scope, properties)?;
    let mut descriptors: Vec<(Handle<'s, Value>, PartialDescriptor<'s>)> =
        Vec::with_capacity(keys.len());
    for key in keys {
        let Some(current) = Object::get_own_property(vm, heap, state, scope, properties, key)?
        else {
            continue;
        };
        if !current.is_enumerable() {
            continue;
        }
        let desc_obj =
            Object::get_property(vm, heap, state, vm_core::GetRequest::new(properties, key))?;
        let desc_obj = scope.handle(desc_obj);
        let partial = Object::to_property_descriptor(vm, heap, state, scope, desc_obj)?;
        descriptors.push((key, partial));
    }
    let obj = scope.handle(obj.as_tagged(heap).erase());
    for (key, partial) in descriptors {
        Object::define_property_or_throw(
            vm,
            heap,
            state,
            scope,
            vm_core::DefineRequest {
                target: obj,
                key,
                descriptor: partial,
            },
        )?;
    }
    Ok(())
}

/// `Object.defineProperties ( obj, properties )`
/// [ES 20.1.2.3](https://tc39.es/ecma262/#sec-object.defineproperties)
/// Defines own properties from the enumerable descriptors of `properties`.
fn object_define_properties<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Tagged<'a, Value>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.handle_scope(|scope| {
        let obj = args.get_handle(heap, 0);
        if obj.as_tagged(heap).is_primitive(heap) {
            bail!(heap, state, VmError::CannotDefineOnPrimitive);
        }
        let obj = scope
            .cast::<Object>(heap, obj.as_tagged(heap))
            .expect("checked to be an object");
        let properties = args.get_handle(heap, 1);
        define_properties(vm, heap, state, &scope, obj, properties)?;
        Ok(obj.as_tagged(heap).erase())
    })
}

// TODO: implement Reflect.defineProperty (ES 28.1.3.3) on top of
// Object::define_property.
/// `Object.defineProperty ( obj, key, attrs )`
/// [ES 20.1.2.4](https://tc39.es/ecma262/#sec-object.defineproperty)
/// ToPropertyDescriptor + [[DefineOwnProperty]] through the
/// `defineProperty` trap for proxies.
fn object_define_property<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Tagged<'a, Value>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.handle_scope(|scope| {
        let target = scope.handle(args.get(heap, 0));
        let key = scope.handle(args.get(heap, 1));
        let attrs = scope.handle(args.get(heap, 2));
        if target.as_tagged(heap).is_primitive(heap) {
            bail!(heap, state, VmError::CannotDefineOnPrimitive);
        }
        let key = scope.handle(Object::to_property_key(vm, heap, state, key)?);
        let descriptor = Object::to_property_descriptor(vm, heap, state, &scope, attrs)?;
        Object::define_property_or_throw(
            vm,
            heap,
            state,
            &scope,
            vm_core::DefineRequest {
                target,
                key: key.erase(),
                descriptor,
            },
        )?;
        Ok(target.as_tagged(heap).erase())
    })
}

/// `Object.setPrototypeOf ( obj, proto )`
/// [ES 20.1.2.23](https://tc39.es/ecma262/#sec-object.setprototypeof)
/// Sets the [[Prototype]] of `obj`; primitives are returned unchanged after
/// the `proto` argument is validated.
fn object_set_prototype_of<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Tagged<'a, Value>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.handle_scope(|scope| {
        let obj = args.get(heap, 0);
        let obj = scope.handle(obj);
        let proto = args.get(heap, 1);
        let proto = scope.handle(proto);
        if obj.as_tagged(heap).is_nullish(heap) {
            bail!(heap, state, VmError::InvalidOperandType);
        }
        if proto.as_tagged(heap).is_primitive(heap)
            && !proto
                .as_tagged(heap)
                .ptr_eq(vm.known().null.get(heap).erase())
        {
            bail!(heap, state, VmError::InvalidOperandType);
        }
        if obj.as_tagged(heap).is_primitive(heap) {
            return Ok(obj.as_tagged(heap).erase());
        }

        let status = Object::set_prototype_of(vm, heap, state, obj, proto)?;
        if !status {
            bail!(heap, state, VmError::ProxySetPrototypeOfFalse);
        }
        Ok(obj.as_tagged(heap).erase())
    })
}

/// `Object.preventExtensions ( obj )`
/// [ES 20.1.2.20](https://tc39.es/ecma262/#sec-object.preventextensions)
/// Prevents adding new own properties; primitives are returned unchanged.
fn object_prevent_extensions<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Tagged<'a, Value>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.handle_scope(|scope| -> vm_core::Result<Tagged<'_, Value>> {
        let target = args.get(heap, 0);
        let target = scope.handle(target);
        // the (possibly proxy) receiver is returned after traps ran user
        // code: keep it rooted across the call
        if !target.as_tagged(heap).is_object(heap) {
            return Ok(target.as_tagged(heap).erase()); // primitives returned unchanged
        }
        let v = Object::prevent_extensions(vm, heap, state, target)?;
        if !v {
            Err(Errors::throw(heap, state, VmError::NotExtensible))
        } else {
            // re-read through the handle: the trap above ran user
            // code and may have moved the receiver
            Ok(target.as_tagged(heap).erase())
        }
    })
}

/// `Object.is ( value1, value2 )`
/// [ES 20.1.2.15](https://tc39.es/ecma262/#sec-object.is)
/// SameValue: `NaN` equals `NaN`, `+0` and `-0` are distinct.
fn object_is<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Tagged<'a, Value>> {
    let HostCtx { heap, .. } = ctx;
    let value1 = args.get(heap, 0);
    let value2 = args.get(heap, 1);
    Ok(Convert::boolean(
        heap,
        Compare::same_value(heap, value1, value2),
    ))
}

/// `Object.isExtensible ( obj )`
/// [ES 20.1.2.16](https://tc39.es/ecma262/#sec-object.isextensible)
/// Non-objects are not extensible.
fn object_is_extensible<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Tagged<'a, Value>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let obj = args.get_handle(heap, 0);
    if !obj.as_tagged(heap).is_object(heap) {
        return Ok(Convert::boolean(heap, false));
    }
    let extensible = Object::is_extendable(vm, heap, state, obj)?;
    Ok(Convert::boolean(heap, extensible))
}

/// `SetIntegrityLevel ( obj, level )`
/// [ES 7.3.15](https://tc39.es/ecma262/#sec-setintegritylevel)
/// Prevents extensions, then defines every own property as non-configurable
/// (and non-writable for `frozen`). This is the generic internal-method
/// path, so proxies run `ownKeys` / `getOwnPropertyDescriptor` /
/// `defineProperty` traps.
fn set_integrity_level(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    scope: &HandleScope<'_>,
    target: Handle<'_, Value>,
    frozen: bool,
) -> Result<bool> {
    let status = Object::prevent_extensions(vm, heap, state, target)?;
    if !status {
        return Ok(false);
    }
    let target = scope.handle(target.as_tagged(heap));
    let keys = Object::own_property_keys(vm, heap, state, scope, target)?;
    for key in keys {
        let Some(current) = Object::get_own_property(vm, heap, state, scope, target, key)? else {
            continue;
        };
        let partial = if frozen && current.is_data_descriptor() {
            PartialDescriptor {
                writable: Some(false),
                configurable: Some(false),
                ..PartialDescriptor::default()
            }
        } else {
            PartialDescriptor {
                configurable: Some(false),
                ..PartialDescriptor::default()
            }
        };
        Object::define_property_or_throw(
            vm,
            heap,
            state,
            scope,
            vm_core::DefineRequest {
                target,
                key,
                descriptor: partial,
            },
        )?;
    }
    Ok(true)
}

/// `TestIntegrityLevel ( obj, level )`
/// [ES 7.3.16](https://tc39.es/ecma262/#sec-testintegritylevel)
fn test_integrity_level(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    scope: &HandleScope<'_>,
    target: Handle<'_, Value>,
    frozen: bool,
) -> Result<bool> {
    if Object::is_extendable(vm, heap, state, target)? {
        return Ok(false);
    }
    let keys = Object::own_property_keys(vm, heap, state, scope, target)?;
    for key in keys {
        let Some(current) = Object::get_own_property(vm, heap, state, scope, target, key)? else {
            continue;
        };
        if current.is_configurable() {
            return Ok(false);
        }
        if frozen && current.is_data_descriptor() && current.is_writable() {
            return Ok(false);
        }
    }
    Ok(true)
}

/// `Object.seal ( obj )`
/// [ES 20.1.2.22](https://tc39.es/ecma262/#sec-object.seal)
/// Prevents extensions and makes every own property non-configurable.
fn object_seal<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Tagged<'a, Value>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let target = args.get_handle(heap, 0);
    if !target.as_tagged(heap).is_object(heap) {
        return Ok(target.as_tagged(heap).erase());
    }
    state.handle_scope(|scope| {
        let ok = set_integrity_level(vm, heap, state, &scope, target, false)?;
        if !ok {
            bail!(heap, state, VmError::NotExtensible);
        }
        Ok(target.as_tagged(heap).erase())
    })
}

/// `Object.freeze ( obj )`
/// [ES 20.1.2.6](https://tc39.es/ecma262/#sec-object.freeze)
/// Prevents extensions and makes every own property non-configurable and
/// non-writable.
fn object_freeze<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Tagged<'a, Value>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let target = args.get_handle(heap, 0);
    if !target.as_tagged(heap).is_object(heap) {
        return Ok(target.as_tagged(heap).erase());
    }
    state.handle_scope(|scope| {
        let ok = set_integrity_level(vm, heap, state, &scope, target, true)?;
        if !ok {
            bail!(heap, state, VmError::NotExtensible);
        }
        Ok(target.as_tagged(heap).erase())
    })
}

/// `Object.isFrozen ( obj )`
/// [ES 20.1.2.17](https://tc39.es/ecma262/#sec-object.isfrozen)
/// Whether the object is non-extensible with no configurable or writable
/// data properties.
fn object_is_frozen<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Tagged<'a, Value>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let target = args.get_handle(heap, 0);
    if !target.as_tagged(heap).is_object(heap) {
        return Ok(Convert::boolean(heap, true));
    }
    state.handle_scope(|scope| -> vm_core::Result<Tagged<'_, Value>> {
        let frozen = test_integrity_level(vm, heap, state, &scope, target, true)?;
        Ok(Convert::boolean(heap, frozen))
    })
}

/// `Object.isSealed ( obj )`
/// [ES 20.1.2.18](https://tc39.es/ecma262/#sec-object.issealed)
/// Whether the object is non-extensible with no configurable properties.
fn object_is_sealed<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Tagged<'a, Value>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let target = args.get_handle(heap, 0);
    if !target.as_tagged(heap).is_object(heap) {
        return Ok(Convert::boolean(heap, true));
    }
    state.handle_scope(|scope| -> vm_core::Result<Tagged<'_, Value>> {
        let frozen = test_integrity_level(vm, heap, state, &scope, target, false)?;
        Ok(Convert::boolean(heap, frozen))
    })
}
