use crate::{
    BaseObject, CallableInfoInit, CallableInfoObject, DenseString, Dynamic, Float, FunctionKind,
    Handle, HandleScope, HandleSlice, Heap, HeapRef, Map, MapInit, MapKind, Name, NativeIndex,
    PropertyDescriptor, Result, SlotFlags, Smi, StringRef, ThreadState, VM, Value, WellKnown,
    mode_from_strict,
};

#[derive(Copy, Clone, PartialEq, Eq)]
pub enum WrapperKind {
    Number,
    Boolean,
    String,
}

impl WrapperKind {
    pub fn classify(heap: &Heap, roots: &WellKnown, v: Value<'_>) -> Option<WrapperKind> {
        if v.is_smi() || v.get_as::<Float>(heap).is_some() {
            Some(WrapperKind::Number)
        } else if StringRef::try_from(heap, v).is_some() {
            Some(WrapperKind::String)
        } else if v == roots.true_object.get(heap) || v == roots.false_object.get(heap) {
            Some(WrapperKind::Boolean)
        } else {
            None
        }
    }

    pub fn wrapper_map<'a>(self, heap: &'a Heap, roots: &'a WellKnown) -> HeapRef<'a, Map> {
        match self {
            WrapperKind::Number => roots.number_wrapper_map.get(heap),
            WrapperKind::Boolean => roots.boolean_wrapper_map.get(heap),
            WrapperKind::String => roots.string_wrapper_map.get(heap),
        }
    }
}

impl BaseObject {
    /// Callable + constructable: `new f()` is legal ([[Call]] and [[Construct]]).
    pub fn native_constructor<'s>(
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        index: NativeIndex,
        length: u32,
    ) -> Handle<'s, BaseObject> {
        Self::make_native_object(heap, scope, index, true, length, None)
    }

    /// Callable only: `new f()` throws TypeError ([[Call]] without [[Construct]]).
    pub fn native_function<'s>(
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        index: NativeIndex,
        length: u32,
    ) -> Handle<'s, BaseObject> {
        Self::make_native_object(heap, scope, index, false, length, None)
    }

    /// [`BaseObject::native_function`] with an explicit map.
    pub fn native_function_with_map<'s>(
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        index: NativeIndex,
        length: u32,
        map: Handle<'_, Map>,
    ) -> Handle<'s, BaseObject> {
        Self::make_native_object(heap, scope, index, false, length, Some(map))
    }

    fn make_native_object<'s>(
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        index: NativeIndex,
        constructor: bool,
        length: u32,
        map: Option<Handle<'_, Map>>,
    ) -> Handle<'s, BaseObject> {
        let info = heap.allocate_handle::<CallableInfoObject>(
            CallableInfoInit::Native {
                index,
                mode: mode_from_strict(true),
            },
            scope,
        );
        info.get(heap)
            .set_metadata_full(heap, None, 0, length as usize, FunctionKind::Normal);
        let map = map.unwrap_or_else(|| {
            if constructor {
                heap.known().function_map.get_handle(heap, scope)
            } else {
                heap.known()
                    .non_constructor_function_map
                    .get_handle(heap, scope)
            }
        });
        let empty_context = heap.known().empty_context.get_handle(heap, scope);
        let obj = heap.new_object(
            scope,
            map,
            scope.stage(&[
                info.get(heap).erase(),
                empty_context.get(heap).erase(),
                Smi::new(0).into_value(),
            ]),
        );
        let obj = scope.handle(obj);
        let length_name = heap.known().strings.length.get_handle(heap, scope);
        BaseObject::define_own_property_ordinary(
            heap,
            scope,
            obj,
            length_name,
            PropertyDescriptor::Data {
                value: scope.handle(Smi::new(length as i64).into_value()),
                writable: false,
                enumerable: false,
                configurable: true,
            },
        );
        obj
    }

    pub fn install_constructor<'s>(
        vm: &VM,
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        index: NativeIndex,
        name: &str,
        proto_parent: Handle<'_, BaseObject>,
        length: u32,
    ) -> (Handle<'s, BaseObject>, Handle<'s, BaseObject>) {
        Self::install_constructor_with(vm, heap, scope, index, name, proto_parent, None, length)
    }

    pub fn install_wrapper_constructor<'s>(
        vm: &VM,
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        index: NativeIndex,
        name: &str,
        proto_parent: Handle<'_, BaseObject>,
        value: Handle<'_, Dynamic>,
        length: u32,
    ) -> (Handle<'s, BaseObject>, Handle<'s, BaseObject>) {
        Self::install_constructor_with(
            vm,
            heap,
            scope,
            index,
            name,
            proto_parent,
            Some(value),
            length,
        )
    }

    fn install_constructor_with<'s>(
        vm: &VM,
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        index: NativeIndex,
        name: &str,
        proto_parent: Handle<'_, BaseObject>,
        wrapper: Option<Handle<'_, Dynamic>>,
        length: u32,
    ) -> (Handle<'s, BaseObject>, Handle<'s, BaseObject>) {
        let name_str = vm.interner().intern_str(heap, scope, name);
        let fn_obj = Self::make_native_object(heap, scope, index, true, length, None);
        Self::set_builtin_name(vm, heap, scope, fn_obj, name);

        let kind = match wrapper {
            Some(_) => MapKind::OBJECT
                .union(MapKind::EXTENDABLE)
                .union(MapKind::PRIMITIVE_WRAPPER),
            None => MapKind::OBJECT.union(MapKind::EXTENDABLE),
        };
        let map = heap.allocate_handle::<Map>(
            MapInit {
                kind,
                value_slot_count: usize::from(wrapper.is_some()),
                descriptors: &[],
                prototype: proto_parent.erase(),
            },
            scope,
        );
        let proto = scope.handle(match wrapper {
            Some(v) => heap.new_object(scope, map, scope.stage(&[v.get(heap)])),
            None => heap.new_object(scope, map, HandleSlice::EMPTY),
        });

        let constructor_name = heap.known().strings.constructor.get_handle(heap, scope);
        BaseObject::define_own_property_ordinary(
            heap,
            scope,
            proto,
            constructor_name,
            PropertyDescriptor::method(fn_obj.erase()),
        );
        let prototype_name = heap.known().strings.prototype.get_handle(heap, scope);
        BaseObject::define_own_property_ordinary(
            heap,
            scope,
            fn_obj,
            prototype_name,
            PropertyDescriptor::Data {
                value: proto.erase(),
                writable: false,
                enumerable: false,
                configurable: false,
            },
        );

        let global = heap.known().global_object.get_handle(heap, scope);
        let name = scope.handle(Name::from(name_str.get(heap)));
        BaseObject::define_own_property_ordinary(
            heap,
            scope,
            global,
            name,
            PropertyDescriptor::method(fn_obj.erase()),
        );
        (fn_obj, proto)
    }

    /// `name` of a builtin function: { writable: false, enumerable: false, configurable: true }
    pub fn set_builtin_name(
        vm: &VM,
        heap: &mut Heap,
        scope: &HandleScope<'_>,
        function: Handle<'_, BaseObject>,
        name: &str,
    ) {
        let name_str: Handle<'_, DenseString> = vm.interner().intern_str(heap, scope, name);
        let name_key = heap.known().strings.name.get_handle(heap, scope);
        BaseObject::define_own_property_ordinary(
            heap,
            scope,
            function,
            name_key,
            PropertyDescriptor::non_enumerable(name_str.erase()),
        );
        if let Some(info) = function.get(heap).callable_info(heap) {
            info.set_name(heap, Some(name_str.get(heap).erase()));
        }
    }

    pub fn install_method(
        vm: &VM,
        heap: &mut Heap,
        scope: &HandleScope<'_>,
        receiver: Handle<'_, BaseObject>,
        name: &str,
        index: NativeIndex,
        length: u32,
    ) {
        Self::install_method_with_map(vm, heap, scope, receiver, name, index, length, None);
    }

    pub fn install_method_with_map(
        vm: &VM,
        heap: &mut Heap,
        scope: &HandleScope<'_>,
        receiver: Handle<'_, BaseObject>,
        name: &str,
        index: NativeIndex,
        length: u32,
        map: Option<Handle<'_, Map>>,
    ) {
        let method = Self::make_native_object(heap, scope, index, false, length, map);
        Self::set_builtin_name(vm, heap, scope, method, name);
        Self::install_data(
            vm,
            heap,
            scope,
            receiver,
            name,
            method.erase(),
            SlotFlags::METHOD,
        );
    }

    pub fn install_data(
        vm: &VM,
        heap: &mut Heap,
        scope: &HandleScope<'_>,
        receiver: Handle<'_, BaseObject>,
        name: &str,
        value: Handle<'_, Dynamic>,
        flags: SlotFlags,
    ) {
        let key = vm.interner().intern_str(heap, scope, name);
        let key = scope.handle(Name::from(key.get(heap)));
        let value = scope.handle(value.get(heap));
        BaseObject::define_own_property_ordinary(
            heap,
            scope,
            receiver,
            key,
            PropertyDescriptor::from_flags(value, flags),
        );
    }

    /// `OrdinaryCreateFromConstructor ( newTarget, "%X.prototype%", [[PrimitiveValue]] )`
    /// [ES 10.1.14](https://tc39.es/ecma262/#sec-ordinarycreatefromconstructor)
    /// Wrapper object whose `[[Prototype]]` is `newTarget.prototype`.
    pub fn create_wrapper_from_constructor<'a>(
        vm: &'a VM,
        heap: &'a mut Heap,
        state: &ThreadState,
        new_target: Handle<'_, Dynamic>,
        kind: WrapperKind,
        value: Handle<'_, Dynamic>,
    ) -> Result<Value<'a>> {
        state.handle_scope(|scope| {
            let map = scope.handle(kind.wrapper_map(heap, vm.known()));
            let slots = scope.stage(&[value.get(heap)]);
            let obj = BaseObject::create_from_constructor(
                vm, heap, state, &scope, new_target, map, slots,
            )?;
            Ok(obj.get(heap).erase())
        })
    }
}

impl<'a> Value<'a> {
    pub fn wrapper_value(
        self,
        heap: &'a Heap,
        roots: &WellKnown,
        kind: WrapperKind,
    ) -> Option<Value<'a>> {
        if WrapperKind::classify(heap, roots, self) == Some(kind) {
            return Some(self);
        }
        let obj = self.get_as::<BaseObject>(heap)?;
        let map = obj.map(heap);
        if !map.kind().contains(MapKind::PRIMITIVE_WRAPPER) {
            return None;
        }
        let value = obj.slots(heap).at(heap, 0);
        (WrapperKind::classify(heap, roots, value) == Some(kind)).then_some(value)
    }
}
