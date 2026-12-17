//! Exotic object MOP dispatch tables (ES 10.1 / 10.4 / 10.5).

use crate::access::DefineRequest;
use crate::lookup::Hit;
use crate::proxy::Proxy;
use crate::transition::Transition;
use crate::{
    ContextObject, DenseString, Dynamic, FixedArray, Handle, HandleScope, Heap, HeapObject,
    HeapRef, Key, MapKind, Name, Object, PartialDescriptor, PropertyDescriptor, ProxyObject,
    Result, Smi, StringOwn, StringRef, ThreadState, VM, Value, VmError, bail,
};

pub type ProbeOwnFn = for<'h> fn(&'h Heap, Value<'h>, &Key<'h>) -> Option<Hit<'h>>;
pub type ReadElementFn = for<'h> fn(&'h Heap, HeapRef<'h, Object>, usize) -> Option<Value<'h>>;
pub type ElementSetFn = fn(&Heap, HeapRef<'_, Object>, usize, Value<'_>);
pub type ElementDeleteFn = fn(&Heap, HeapRef<'_, Object>, usize);
pub type CanAddElementFn = fn(&Heap, HeapRef<'_, Object>, usize) -> bool;
pub type ReadNativeValueFn =
    for<'h> fn(&'h Heap, HeapRef<'h, Object>, Name<'h>) -> Option<Value<'h>>;

pub type GetOwnPropertyFn = for<'s> fn(
    &VM,
    &mut Heap,
    &ThreadState,
    &'s HandleScope<'_>,
    Handle<'_, Dynamic>,
    Handle<'_, Dynamic>,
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
    Handle<'_, Dynamic>,
    Handle<'_, Dynamic>,
) -> Result<bool>;
pub type OwnPropertyKeysFn = for<'s> fn(
    &VM,
    &mut Heap,
    &ThreadState,
    &'s HandleScope<'_>,
    Handle<'_, Dynamic>,
) -> Result<Vec<Handle<'s, Dynamic>>>;
pub type IsExtendableFn =
    fn(&VM, &mut Heap, &ThreadState, &HandleScope<'_>, Handle<'_, Dynamic>) -> Result<bool>;
pub type PreventExtensionsFn =
    fn(&VM, &mut Heap, &ThreadState, &HandleScope<'_>, Handle<'_, Dynamic>) -> Result<bool>;
pub type GetPrototypeOfFn = for<'s> fn(
    &VM,
    &mut Heap,
    &ThreadState,
    &'s HandleScope<'_>,
    Handle<'_, Dynamic>,
) -> Result<Handle<'s, Dynamic>>;
pub type SetPrototypeOfFn = fn(
    &VM,
    &mut Heap,
    &ThreadState,
    &HandleScope<'_>,
    Handle<'_, Dynamic>,
    Handle<'_, Dynamic>,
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
    pub fn for_value(heap: &Heap, value: Value<'_>) -> &'static Self {
        let Some(obj) = value.as_heap_object() else {
            return &ORDINARY;
        };
        Self::for_object(heap, obj)
    }

    #[inline(always)]
    pub fn for_object(heap: &Heap, obj: HeapRef<'_, HeapObject>) -> &'static Self {
        let kind = obj.map(heap).kind();
        if kind.is_ordinary_object() {
            return &ORDINARY;
        }
        Self::for_exotic_object(heap, obj, kind)
    }

    #[inline]
    pub fn for_exotic_object(
        heap: &Heap,
        obj: HeapRef<'_, HeapObject>,
        kind: MapKind,
    ) -> &'static Self {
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
    get_own_property: Object::ordinary_get_own_property,
    define_own_property: Object::ordinary_define_own_property,
    delete_property: Object::ordinary_delete_property,
    own_property_keys: Object::ordinary_own_property_keys,
    is_extendable: Object::ordinary_is_extendable,
    prevent_extensions: Object::ordinary_prevent_extensions,
    get_prototype_of: Object::ordinary_get_prototype_of,
    set_prototype_of: Object::ordinary_set_prototype_of,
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

fn array_can_add_element(heap: &Heap, obj: HeapRef<'_, Object>, index: usize) -> bool {
    !(index >= obj.length() && !obj.map(heap).length_writable(heap))
}

fn array_read_length<'h>(
    heap: &'h Heap,
    obj: HeapRef<'h, Object>,
    name: Name<'h>,
) -> Option<Value<'h>> {
    (name == heap.known().strings.length.get(heap)).then(|| obj.length.get(heap).into_value())
}

fn array_define_own_property<'s>(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    scope: &'s HandleScope<'_>,
    req: DefineRequest<'s>,
) -> Result<bool> {
    if req.key.get(heap).as_name() == heap.known().strings.length.get(heap) {
        let receiver = scope
            .cast::<Object>(heap, req.target.get(heap))
            .expect("array exotic target is a Object");
        return array_set_length(vm, heap, state, scope, receiver, req.descriptor);
    }
    Object::ordinary_define_own_property(vm, heap, state, scope, req)
}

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
    let array_value = scope.handle(array.get(heap).erase());
    let Some(value) = partial.value else {
        return Object::ordinary_define_own_property(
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
    let old_len = array.get(heap).length();
    let writable = array.get(heap).map(heap).length_writable(heap);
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
        Object::ordinary_define_own_property(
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
    obj: HeapRef<'h, Object>,
) -> Option<HeapRef<'h, FixedArray>> {
    obj.slots(heap).at(heap, 0).get_as::<FixedArray>(heap)
}

fn arguments_mapping<'h>(
    heap: &'h Heap,
    obj: HeapRef<'h, Object>,
    index: usize,
) -> Option<(HeapRef<'h, ContextObject>, usize)> {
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
    obj: HeapRef<'h, Object>,
    index: usize,
) -> Option<Value<'h>> {
    let (context, slot) = arguments_mapping(heap, obj, index)?;
    let slots = context.slots.get(heap);
    (slot < slots.len()).then(|| slots.at(heap, slot))
}

fn arguments_mapped_set(heap: &Heap, obj: HeapRef<'_, Object>, index: usize, value: Value<'_>) {
    let Some((context, slot)) = arguments_mapping(heap, obj, index) else {
        return;
    };
    let slots = context.slots.get(heap);
    if slot < slots.len() {
        slots.set(heap, slot, value);
    }
}

fn arguments_remove_mapping(heap: &Heap, obj: HeapRef<'_, Object>, index: usize) {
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

fn arguments_define_own_property<'s>(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    scope: &'s HandleScope<'_>,
    req: DefineRequest<'s>,
) -> Result<bool> {
    let receiver = scope
        .cast::<Object>(heap, req.target.get(heap))
        .expect("arguments exotic target is a Object");
    let mut mapped_index = None;
    let mut effective = req.descriptor;
    if let Some(Key::Element(i)) = req.key.get(heap).classify_key(heap)
        && arguments_mapping(heap, receiver.get(heap), i).is_some()
    {
        mapped_index = Some(i);
        if effective.is_data_descriptor()
            && effective.value.is_none()
            && effective.writable == Some(false)
            && let Some(v) = arguments_mapped_value(heap, receiver.get(heap), i)
        {
            effective.value = Some(scope.handle(v));
        }
    }
    let allowed = Object::ordinary_define_own_property(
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
        let obj = receiver.get(heap);
        if req.descriptor.is_accessor_descriptor() {
            arguments_remove_mapping(heap, obj, i);
        } else {
            if let Some(v) = req.descriptor.value {
                arguments_mapped_set(heap, obj, i, v.get(heap));
            }
            if req.descriptor.writable == Some(false) {
                arguments_remove_mapping(heap, obj, i);
            }
        }
    }
    Ok(allowed)
}

// -- String exotic object (ES 10.4.3) --

fn string_probe_own<'h>(heap: &'h Heap, at: Value<'h>, key: &Key<'h>) -> Option<Hit<'h>> {
    let s = StringRef::from_receiver(heap, at)?;
    let name = match *key {
        Key::Element(i) => Smi::new(i as i64).into(),
        Key::Name(name) => name,
    };
    s.own_key(heap, name)
        .map(|own| Hit::StringOwn { holder: at, own })
}

impl StringOwn {
    pub fn value<'s>(
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        holder: Handle<'_, Dynamic>,
        own: StringOwn,
    ) -> Handle<'s, Dynamic> {
        match own {
            StringOwn::Length(len) => scope.handle(Smi::new(len as i64).into_value()),
            StringOwn::Index(i) => {
                let unit = StringRef::from_receiver(heap, holder.get(heap))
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

    pub fn descriptor<'s>(
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        holder: Handle<'_, Dynamic>,
        own: StringOwn,
    ) -> PropertyDescriptor<'s> {
        let value = Self::value(heap, scope, holder, own);
        PropertyDescriptor::Data {
            value,
            writable: false,
            enumerable: matches!(own, StringOwn::Index(_)),
            configurable: false,
        }
    }
}

fn string_define_own_property<'s>(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    scope: &'s HandleScope<'_>,
    req: DefineRequest<'s>,
) -> Result<bool> {
    let Some(receiver) = scope.cast::<Object>(heap, req.target.get(heap)) else {
        bail!(heap, state, VmError::CannotDefineOnPrimitive);
    };
    let own = StringRef::from_receiver(heap, req.target.get(heap))
        .and_then(|s| s.own_key(heap, req.key.get(heap).as_name()));
    if let Some(own) = own {
        let current = StringOwn::descriptor(heap, scope, req.target, own);
        let current = PartialDescriptor::from(&current);
        let extendable = receiver.get(heap).map(heap).kind().is_extendable();
        return Ok(Transition::is_compatible_property_descriptor(
            heap,
            extendable,
            &req.descriptor,
            Some(&current),
        ));
    }
    Object::ordinary_define_own_property(vm, heap, state, scope, req)
}

fn string_delete_property(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    scope: &HandleScope<'_>,
    target: Handle<'_, Dynamic>,
    key: Handle<'_, Dynamic>,
) -> Result<bool> {
    if let Some(s) = StringRef::from_receiver(heap, target.get(heap))
        && s.own_key(heap, key.get(heap).as_name()).is_some()
    {
        return Ok(false);
    }
    Object::ordinary_delete_property(vm, heap, state, scope, target, key)
}

fn string_own_property_keys<'s>(
    _vm: &VM,
    heap: &mut Heap,
    _state: &ThreadState,
    scope: &'s HandleScope<'_>,
    target: Handle<'_, Dynamic>,
) -> Result<Vec<Handle<'s, Dynamic>>> {
    let raw = target.get(heap);
    let len = StringRef::from_receiver(heap, raw)
        .expect("string exotic target has string data")
        .len();
    let mut keys = Vec::with_capacity(len + 1);
    for index in 0..len {
        keys.push(scope.handle(Smi::new(index as i64).into_value()));
    }
    let Some(object) = scope.cast::<Object>(heap, raw) else {
        keys.push(heap.known().strings.length.get_handle(heap, scope).erase());
        return Ok(keys);
    };
    let object = object.get(heap);
    for index in object.element_keys(heap) {
        if index >= len {
            keys.push(scope.handle(Smi::new(index as i64).into_value()));
        }
    }
    keys.push(heap.known().strings.length.get_handle(heap, scope).erase());
    Object::collect_ordinary_named_keys(heap, scope, object, true, &mut keys);
    Ok(keys)
}

// -- Proxy exotic object (ES 10.5) --

fn proxy_probe_own<'h>(heap: &'h Heap, at: Value<'h>, _key: &Key<'h>) -> Option<Hit<'h>> {
    at.get_as::<ProxyObject>(heap).map(Hit::Proxy)
}

fn proxy_get_own_property<'s>(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    scope: &'s HandleScope<'_>,
    obj: Handle<'_, Dynamic>,
    key: Handle<'_, Dynamic>,
) -> Result<Option<PropertyDescriptor<'s>>> {
    let proxy = scope
        .cast::<ProxyObject>(heap, obj.get(heap))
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
        .cast::<ProxyObject>(heap, req.target.get(heap))
        .expect("proxy exotic target is a ProxyObject");
    Proxy::define_own_property(vm, heap, state, scope, proxy, req)
}

fn proxy_delete_property(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    scope: &HandleScope<'_>,
    target: Handle<'_, Dynamic>,
    key: Handle<'_, Dynamic>,
) -> Result<bool> {
    let proxy = scope
        .cast::<ProxyObject>(heap, target.get(heap))
        .expect("proxy exotic target is a ProxyObject");
    Proxy::delete(vm, heap, state, proxy, key)
}

fn proxy_own_property_keys<'s>(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    scope: &'s HandleScope<'_>,
    target: Handle<'_, Dynamic>,
) -> Result<Vec<Handle<'s, Dynamic>>> {
    let proxy = scope
        .cast::<ProxyObject>(heap, target.get(heap))
        .expect("proxy exotic target is a ProxyObject");
    Proxy::own_keys(vm, heap, state, scope, proxy)
}

fn proxy_is_extendable(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    scope: &HandleScope<'_>,
    target: Handle<'_, Dynamic>,
) -> Result<bool> {
    let proxy = scope
        .cast::<ProxyObject>(heap, target.get(heap))
        .expect("proxy exotic target is a ProxyObject");
    Proxy::is_extendable(vm, heap, state, proxy)
}

fn proxy_prevent_extensions(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    scope: &HandleScope<'_>,
    target: Handle<'_, Dynamic>,
) -> Result<bool> {
    let proxy = scope
        .cast::<ProxyObject>(heap, target.get(heap))
        .expect("proxy exotic target is a ProxyObject");
    Proxy::prevent_extensions(vm, heap, state, proxy)
}

fn proxy_get_prototype_of<'s>(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    scope: &'s HandleScope<'_>,
    value: Handle<'_, Dynamic>,
) -> Result<Handle<'s, Dynamic>> {
    let proxy = scope
        .cast::<ProxyObject>(heap, value.get(heap))
        .expect("proxy exotic target is a ProxyObject");
    Proxy::get_prototype_of(vm, heap, state, scope, proxy)
}

fn proxy_set_prototype_of(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    scope: &HandleScope<'_>,
    target: Handle<'_, Dynamic>,
    proto: Handle<'_, Dynamic>,
) -> Result<bool> {
    let proxy = scope
        .cast::<ProxyObject>(heap, target.get(heap))
        .expect("proxy exotic target is a ProxyObject");
    Proxy::set_prototype_of(vm, heap, state, proxy, proto)
}
