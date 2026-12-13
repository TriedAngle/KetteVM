//! Exotic object MOP dispatch tables (ES 10.1 / 10.4 / 10.5).
//!
//! Ordinary objects share [`ORDINARY`]; Array, Arguments, String, and Proxy
//! each declare only the lookup, storage, and MOP hooks they override.

use crate::access::{self, DefineRequest};
use crate::lookup::Hit;
use crate::proxy::Proxy;
use crate::transition::Transition;
use crate::{
    ContextObject, DenseString, FixedArray, Handle, HandleScope, Heap, Key, MapKind, Object,
    PartialDescriptor, PropertyDescriptor, ProxyObject, Result, SlotName, Smi, StringOwn,
    StringRef, Tagged, ThreadState, VM, Value, VmError, bail,
};

pub type ProbeOwnFn = for<'h> fn(&'h Heap, Tagged<'h, Value>, &Key<'h>) -> Option<Hit<'h>>;
pub type ReadElementFn =
    for<'h> fn(&'h Heap, Tagged<'h, Object>, usize) -> Option<Tagged<'h, Value>>;
pub type ElementSetFn = fn(&Heap, Tagged<'_, Object>, usize, Tagged<'_, Value>);
pub type ElementDeleteFn = fn(&Heap, Tagged<'_, Object>, usize);
pub type CanAddElementFn = fn(&Heap, Tagged<'_, Object>, usize) -> bool;
pub type ReadNativeValueFn =
    for<'h> fn(&'h Heap, Tagged<'h, Object>, Tagged<'h, SlotName>) -> Option<Tagged<'h, Value>>;

pub type GetOwnPropertyFn = for<'s> fn(
    &VM,
    &mut Heap,
    &ThreadState,
    &'s HandleScope<'_>,
    Handle<'_, Value>,
    Handle<'_, Value>,
) -> Result<Option<PropertyDescriptor<'s>>>;
pub type DefineOwnPropertyFn = for<'s> fn(
    &VM,
    &mut Heap,
    &ThreadState,
    &'s HandleScope<'_>,
    DefineRequest<'s>,
) -> Result<bool>;
pub type DeletePropertyFn = fn(
    &VM,
    &mut Heap,
    &ThreadState,
    &HandleScope<'_>,
    Handle<'_, Value>,
    Handle<'_, Value>,
) -> Result<bool>;
pub type OwnPropertyKeysFn = for<'s> fn(
    &VM,
    &mut Heap,
    &ThreadState,
    &'s HandleScope<'_>,
    Handle<'_, Value>,
) -> Result<Vec<Handle<'s, Value>>>;
pub type IsExtendableFn =
    fn(&VM, &mut Heap, &ThreadState, &HandleScope<'_>, Handle<'_, Value>) -> Result<bool>;
pub type PreventExtensionsFn =
    fn(&VM, &mut Heap, &ThreadState, &HandleScope<'_>, Handle<'_, Value>) -> Result<bool>;
pub type GetPrototypeOfFn = for<'s> fn(
    &VM,
    &mut Heap,
    &ThreadState,
    &'s HandleScope<'_>,
    Handle<'_, Value>,
) -> Result<Handle<'s, Value>>;
pub type SetPrototypeOfFn = fn(
    &VM,
    &mut Heap,
    &ThreadState,
    &HandleScope<'_>,
    Handle<'_, Value>,
    Handle<'_, Value>,
) -> Result<bool>;

pub struct ExoticOps {
    pub probe_own: Option<ProbeOwnFn>,
    pub read_element: Option<ReadElementFn>,
    pub on_element_set: Option<ElementSetFn>,
    pub on_element_delete: Option<ElementDeleteFn>,
    pub can_add_element: Option<CanAddElementFn>,
    pub read_native_value: Option<ReadNativeValueFn>,

    pub get_own_property: GetOwnPropertyFn,
    pub define_own_property: DefineOwnPropertyFn,
    pub delete_property: DeletePropertyFn,
    pub own_property_keys: OwnPropertyKeysFn,
    pub is_extendable: IsExtendableFn,
    pub prevent_extensions: PreventExtensionsFn,
    pub get_prototype_of: GetPrototypeOfFn,
    pub set_prototype_of: SetPrototypeOfFn,
}

impl ExoticOps {
    #[inline(always)]
    pub fn for_value(heap: &Heap, value: Tagged<'_, Value>) -> &'static Self {
        let Some(obj) = value.as_heap_object() else {
            return &ORDINARY;
        };
        Self::for_object(heap, obj)
    }

    #[inline(always)]
    pub fn for_object(heap: &Heap, obj: Tagged<'_, Object>) -> &'static Self {
        let kind = obj.map(heap).kind();
        if kind.is_ordinary_object() {
            return &ORDINARY;
        }
        Self::for_exotic_object(heap, obj, kind)
    }

    #[inline]
    pub fn for_exotic_object(heap: &Heap, obj: Tagged<'_, Object>, kind: MapKind) -> &'static Self {
        if kind.is_array() {
            &ARRAY
        } else if kind.is_proxy() {
            &PROXY
        } else if kind.is_arguments() {
            &ARGUMENTS
        } else if StringRef::from_receiver(heap, obj.erase()).is_some() {
            &STRING
        } else {
            &ORDINARY
        }
    }
}

pub const ORDINARY: ExoticOps = ExoticOps {
    probe_own: None,
    read_element: None,
    on_element_set: None,
    on_element_delete: None,
    can_add_element: None,
    read_native_value: None,
    get_own_property: access::ordinary_get_own_property,
    define_own_property: access::ordinary_define_own_property,
    delete_property: access::ordinary_delete_property,
    own_property_keys: access::ordinary_own_property_keys,
    is_extendable: access::ordinary_is_extendable,
    prevent_extensions: access::ordinary_prevent_extensions,
    get_prototype_of: access::ordinary_get_prototype_of,
    set_prototype_of: access::ordinary_set_prototype_of,
};

pub const ARRAY: ExoticOps = ExoticOps {
    can_add_element: Some(array_can_add_element),
    read_native_value: Some(array_read_length),
    define_own_property: array_define_own_property,
    ..ORDINARY
};

pub const ARGUMENTS: ExoticOps = ExoticOps {
    read_element: Some(arguments_mapped_value),
    on_element_set: Some(arguments_mapped_set),
    on_element_delete: Some(arguments_remove_mapping),
    define_own_property: arguments_define_own_property,
    ..ORDINARY
};

pub const STRING: ExoticOps = ExoticOps {
    probe_own: Some(string_probe_own),
    define_own_property: string_define_own_property,
    delete_property: string_delete_property,
    own_property_keys: string_own_property_keys,
    ..ORDINARY
};

pub const PROXY: ExoticOps = ExoticOps {
    probe_own: Some(proxy_probe_own),
    get_own_property: proxy_get_own_property,
    define_own_property: proxy_define_own_property,
    delete_property: proxy_delete_property,
    own_property_keys: proxy_own_property_keys,
    is_extendable: proxy_is_extendable,
    prevent_extensions: proxy_prevent_extensions,
    get_prototype_of: proxy_get_prototype_of,
    set_prototype_of: proxy_set_prototype_of,
    ..ORDINARY
};

// -- Array exotic object (ES 10.4.2) --

fn array_can_add_element(heap: &Heap, obj: Tagged<'_, Object>, index: usize) -> bool {
    !(index >= obj.length() && !obj.map(heap).length_writable(heap))
}

fn array_read_length<'h>(
    heap: &'h Heap,
    obj: Tagged<'h, Object>,
    name: Tagged<'h, SlotName>,
) -> Option<Tagged<'h, Value>> {
    name.erase()
        .ptr_eq(heap.known().strings.length.get(heap))
        .then(|| obj.length.get(heap).erase())
}

/// `Array.[[DefineOwnProperty]] ( P, Desc )`
/// [ES 10.4.2.1](https://tc39.es/ecma262/#sec-array-exotic-objects-defineownproperty-p-desc)
/// Routes `"length"` updates through `ArraySetLength` and delegates all other keys.
fn array_define_own_property<'s>(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    scope: &'s HandleScope<'_>,
    req: DefineRequest<'s>,
) -> Result<bool> {
    if req
        .key
        .as_tagged(heap)
        .as_name()
        .erase()
        .ptr_eq(heap.known().strings.length.get(heap))
    {
        let receiver = scope
            .cast::<Object>(heap, req.target.as_tagged(heap))
            .expect("array exotic target is an Object");
        return array_set_length(vm, heap, state, scope, receiver, req.descriptor);
    }
    access::ordinary_define_own_property(vm, heap, state, scope, req)
}

/// `ArraySetLength ( A, Desc )`
/// [ES 10.4.2.4](https://tc39.es/ecma262/#sec-arraysetlength)
/// Coerces the new length, deletes elements when shrinking, and defers
/// `[[Writable]]: false` until after shrinking.
fn array_set_length<'s>(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    scope: &'s HandleScope<'_>,
    array: Handle<'_, Object>,
    partial: PartialDescriptor<'s>,
) -> Result<bool> {
    if partial.is_accessor_descriptor()
        || partial.configurable == Some(true)
        || partial.enumerable == Some(true)
    {
        return Ok(false);
    }
    let length_value = heap.known().strings.length.get_handle(heap, scope).erase();
    let array_value = scope.handle(array.as_tagged(heap).erase());
    let Some(value) = partial.value else {
        return access::ordinary_define_own_property(
            vm,
            heap,
            state,
            scope,
            DefineRequest {
                target: array_value,
                key: length_value,
                descriptor: partial,
            },
        );
    };
    let new_len = Object::anything_to_array_length(vm, heap, state, value)? as usize;
    // re-read after user coercions: length or writability may have changed
    let old_len = array.as_tagged(heap).length();
    let writable = array.as_tagged(heap).map(heap).length_writable(heap);
    if !writable {
        return Ok(new_len == old_len && partial.writable != Some(true));
    }
    let applied = if new_len != old_len {
        Object::set_array_length(heap, scope, &array, new_len)
    } else {
        true
    };
    if partial.writable == Some(false) {
        let attrs = PartialDescriptor {
            writable: Some(false),
            ..PartialDescriptor::default()
        };
        access::ordinary_define_own_property(
            vm,
            heap,
            state,
            scope,
            DefineRequest {
                target: array_value,
                key: length_value,
                descriptor: attrs,
            },
        )?;
    }
    Ok(applied)
}

// -- Arguments exotic object (ES 10.4.4) --

fn arguments_parameter_map<'h>(
    heap: &'h Heap,
    obj: Tagged<'h, Object>,
) -> Option<Tagged<'h, FixedArray>> {
    obj.slots(heap).at(heap, 0).get_as::<FixedArray>(heap)
}

fn arguments_mapping<'h>(
    heap: &'h Heap,
    obj: Tagged<'h, Object>,
    index: usize,
) -> Option<(Tagged<'h, ContextObject>, usize)> {
    let map = arguments_parameter_map(heap, obj)?;
    if map.len() < 3 {
        return None;
    }
    let context = map.at(heap, 0).get_as::<ContextObject>(heap)?;
    let mut i = 1;
    while i + 1 < map.len() {
        if map.at(heap, i).to_i64() == Some(index as i64) {
            let slot = map.at(heap, i + 1).to_i64()?;
            return usize::try_from(slot).ok().map(|slot| (context, slot));
        }
        i += 2;
    }
    None
}

fn arguments_mapped_value<'h>(
    heap: &'h Heap,
    obj: Tagged<'h, Object>,
    index: usize,
) -> Option<Tagged<'h, Value>> {
    let (context, slot) = arguments_mapping(heap, obj, index)?;
    let slots = context.slots.get(heap);
    (slot < slots.len()).then(|| slots.at(heap, slot))
}

fn arguments_mapped_set(
    heap: &Heap,
    obj: Tagged<'_, Object>,
    index: usize,
    value: Tagged<'_, Value>,
) {
    let Some((context, slot)) = arguments_mapping(heap, obj, index) else {
        return;
    };
    let slots = context.slots.get(heap);
    if slot < slots.len() {
        slots.set(heap, slot, value);
    }
}

fn arguments_remove_mapping(heap: &Heap, obj: Tagged<'_, Object>, index: usize) {
    let Some(map) = arguments_parameter_map(heap, obj) else {
        return;
    };
    let hole = heap.known().the_hole.get(heap).erase();
    let mut i = 1;
    while i + 1 < map.len() {
        if map.at(heap, i).to_i64() == Some(index as i64) {
            map.set(heap, i, hole);
            return;
        }
        i += 2;
    }
}

/// `Arguments.[[DefineOwnProperty]] ( P, Desc )`
/// [ES 10.4.4.2](https://tc39.es/ecma262/#sec-arguments-exotic-objects-defineownproperty-p-desc)
/// Syncs mapped formal parameter bindings before and after ordinary define.
fn arguments_define_own_property<'s>(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    scope: &'s HandleScope<'_>,
    req: DefineRequest<'s>,
) -> Result<bool> {
    let receiver = scope
        .cast::<Object>(heap, req.target.as_tagged(heap))
        .expect("arguments exotic target is an Object");
    let mut mapped_index = None;
    let mut effective = req.descriptor;
    if let Some(Key::Element(i)) = req.key.as_tagged(heap).classify_key(heap)
        && arguments_mapping(heap, receiver.as_tagged(heap), i).is_some()
    {
        mapped_index = Some(i);
        if effective.is_data_descriptor()
            && effective.value.is_none()
            && effective.writable == Some(false)
            && let Some(v) = arguments_mapped_value(heap, receiver.as_tagged(heap), i)
        {
            effective.value = Some(scope.handle(v));
        }
    }
    let allowed = access::ordinary_define_own_property(
        vm,
        heap,
        state,
        scope,
        DefineRequest {
            descriptor: effective,
            ..req
        },
    )?;
    if allowed && let Some(i) = mapped_index {
        let obj = receiver.as_tagged(heap);
        if req.descriptor.is_accessor_descriptor() {
            arguments_remove_mapping(heap, obj, i);
        } else {
            if let Some(v) = req.descriptor.value {
                arguments_mapped_set(heap, obj, i, v.as_tagged(heap));
            }
            if req.descriptor.writable == Some(false) {
                arguments_remove_mapping(heap, obj, i);
            }
        }
    }
    Ok(allowed)
}

// -- String exotic object (ES 10.4.3) --

fn string_probe_own<'h>(heap: &'h Heap, at: Tagged<'h, Value>, key: &Key<'h>) -> Option<Hit<'h>> {
    let s = StringRef::from_receiver(heap, at)?;
    let name = match *key {
        Key::Element(i) => Smi::new(i as i64).into(),
        Key::Name(name) => name,
    };
    s.own_key(heap, name)
        .map(|own| Hit::StringOwn { holder: at, own })
}

pub fn string_own_value<'s>(
    heap: &mut Heap,
    scope: &'s HandleScope<'_>,
    holder: Handle<'_, Value>,
    own: StringOwn,
) -> Handle<'s, Value> {
    match own {
        StringOwn::Length(len) => scope.handle(Smi::new(len as i64).into_tagged()),
        StringOwn::Index(i) => {
            let unit = StringRef::from_receiver(heap, holder.as_tagged(heap))
                .expect("string own hit from string receiver")
                .code_unit(heap, i);
            if (unit as usize) < 256 {
                scope.handle(heap.known().latin1_chars.get(heap).at(heap, unit as usize))
            } else {
                DenseString::from_units(heap, scope, &[unit]).erase()
            }
        }
    }
}

pub fn string_own_descriptor<'s>(
    heap: &mut Heap,
    scope: &'s HandleScope<'_>,
    holder: Handle<'_, Value>,
    own: StringOwn,
) -> PropertyDescriptor<'s> {
    let value = string_own_value(heap, scope, holder, own);
    PropertyDescriptor::Data {
        value,
        writable: false,
        enumerable: matches!(own, StringOwn::Index(_)),
        configurable: false,
    }
}

/// `String.[[DefineOwnProperty]] ( P, Desc )`
/// [ES 10.4.3.2](https://tc39.es/ecma262/#sec-string-exotic-objects-defineownproperty-p-desc)
/// Validates compatibility against virtual string properties before falling back.
fn string_define_own_property<'s>(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    scope: &'s HandleScope<'_>,
    req: DefineRequest<'s>,
) -> Result<bool> {
    let Some(receiver) = scope.cast::<Object>(heap, req.target.as_tagged(heap)) else {
        bail!(heap, state, VmError::CannotDefineOnPrimitive);
    };
    let own = StringRef::from_receiver(heap, req.target.as_tagged(heap))
        .and_then(|s| s.own_key(heap, req.key.as_tagged(heap).as_name()));
    if let Some(own) = own {
        let current = string_own_descriptor(heap, scope, req.target, own);
        let current = PartialDescriptor::from(&current);
        let extendable = receiver.as_tagged(heap).map(heap).kind().is_extendable();
        return Ok(Transition::is_compatible_property_descriptor(
            heap,
            extendable,
            &req.descriptor,
            Some(&current),
        ));
    }
    access::ordinary_define_own_property(vm, heap, state, scope, req)
}

fn string_delete_property(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    scope: &HandleScope<'_>,
    target: Handle<'_, Value>,
    key: Handle<'_, Value>,
) -> Result<bool> {
    if let Some(s) = StringRef::from_receiver(heap, target.as_tagged(heap))
        && s.own_key(heap, key.as_tagged(heap).as_name()).is_some()
    {
        return Ok(false);
    }
    access::ordinary_delete_property(vm, heap, state, scope, target, key)
}

/// `String.[[OwnPropertyKeys]] ( )`
/// [ES 10.4.3.3](https://tc39.es/ecma262/#sec-string-exotic-objects-ownpropertykeys)
/// Emits `0..length`, extra element keys, `"length"`, then remaining own keys.
fn string_own_property_keys<'s>(
    _vm: &VM,
    heap: &mut Heap,
    _state: &ThreadState,
    scope: &'s HandleScope<'_>,
    target: Handle<'_, Value>,
) -> Result<Vec<Handle<'s, Value>>> {
    let raw = target.as_tagged(heap);
    let len = StringRef::from_receiver(heap, raw)
        .expect("string exotic target has string data")
        .len();
    let mut keys = Vec::with_capacity(len + 1);
    for index in 0..len {
        keys.push(scope.handle(Smi::new(index as i64).into_tagged()));
    }
    let Some(object) = scope.cast::<Object>(heap, raw) else {
        keys.push(heap.known().strings.length.get_handle(heap, scope).erase());
        return Ok(keys);
    };
    let object = object.as_tagged(heap);
    for index in object.element_keys(heap) {
        if index >= len {
            keys.push(scope.handle(Smi::new(index as i64).into_tagged()));
        }
    }
    keys.push(heap.known().strings.length.get_handle(heap, scope).erase());
    access::collect_ordinary_named_keys(heap, scope, object, true, &mut keys);
    Ok(keys)
}

// -- Proxy exotic object (ES 10.5) --

fn proxy_probe_own<'h>(heap: &'h Heap, at: Tagged<'h, Value>, _key: &Key<'h>) -> Option<Hit<'h>> {
    at.get_as::<ProxyObject>(heap).map(Hit::Proxy)
}

fn proxy_get_own_property<'s>(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    scope: &'s HandleScope<'_>,
    obj: Handle<'_, Value>,
    key: Handle<'_, Value>,
) -> Result<Option<PropertyDescriptor<'s>>> {
    let proxy = scope
        .cast::<ProxyObject>(heap, obj.as_tagged(heap))
        .expect("proxy exotic target is a ProxyObject");
    Proxy::get_own_property(vm, heap, state, scope, proxy, key)
}

fn proxy_define_own_property<'s>(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    scope: &'s HandleScope<'_>,
    req: DefineRequest<'s>,
) -> Result<bool> {
    let proxy = scope
        .cast::<ProxyObject>(heap, req.target.as_tagged(heap))
        .expect("proxy exotic target is a ProxyObject");
    Proxy::define_own_property(vm, heap, state, scope, proxy, req)
}

fn proxy_delete_property(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    scope: &HandleScope<'_>,
    target: Handle<'_, Value>,
    key: Handle<'_, Value>,
) -> Result<bool> {
    let proxy = scope
        .cast::<ProxyObject>(heap, target.as_tagged(heap))
        .expect("proxy exotic target is a ProxyObject");
    Proxy::delete(vm, heap, state, proxy, key)
}

fn proxy_own_property_keys<'s>(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    scope: &'s HandleScope<'_>,
    target: Handle<'_, Value>,
) -> Result<Vec<Handle<'s, Value>>> {
    let proxy = scope
        .cast::<ProxyObject>(heap, target.as_tagged(heap))
        .expect("proxy exotic target is a ProxyObject");
    Proxy::own_keys(vm, heap, state, scope, proxy)
}

fn proxy_is_extendable(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    scope: &HandleScope<'_>,
    target: Handle<'_, Value>,
) -> Result<bool> {
    let proxy = scope
        .cast::<ProxyObject>(heap, target.as_tagged(heap))
        .expect("proxy exotic target is a ProxyObject");
    Proxy::is_extendable(vm, heap, state, proxy)
}

fn proxy_prevent_extensions(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    scope: &HandleScope<'_>,
    target: Handle<'_, Value>,
) -> Result<bool> {
    let proxy = scope
        .cast::<ProxyObject>(heap, target.as_tagged(heap))
        .expect("proxy exotic target is a ProxyObject");
    Proxy::prevent_extensions(vm, heap, state, proxy)
}

fn proxy_get_prototype_of<'s>(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    scope: &'s HandleScope<'_>,
    value: Handle<'_, Value>,
) -> Result<Handle<'s, Value>> {
    let proxy = scope
        .cast::<ProxyObject>(heap, value.as_tagged(heap))
        .expect("proxy exotic target is a ProxyObject");
    Proxy::get_prototype_of(vm, heap, state, scope, proxy)
}

fn proxy_set_prototype_of(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    scope: &HandleScope<'_>,
    target: Handle<'_, Value>,
    proto: Handle<'_, Value>,
) -> Result<bool> {
    let proxy = scope
        .cast::<ProxyObject>(heap, target.as_tagged(heap))
        .expect("proxy exotic target is a ProxyObject");
    Proxy::set_prototype_of(vm, heap, state, proxy, proto)
}
