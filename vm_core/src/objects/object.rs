use crate::{
    Atom, AtomicGcSlot, CallableInfoInit, CallableInfoObject, Code, ContextObject, Convert,
    DenseString, Dynamic, EdgeVisitable, ExternalString, FixedArray, Float, FunctionDataVal,
    FunctionKind, GcAlloc, GcAllocRaw, GcObject, GcSlot, Handle, HandleScope, HandleSlice, Header,
    Heap, HeapObject, HeapRef, Hint, HostCtx, Key, LanguageMode, Map, MapInit, MapKind, Name,
    NameDictionary, NativeIndex, NumberDictionary, ObjectVtable, PropertyDescriptor, RawValue,
    Result, SlotFlags, SlotName, Smi, Symbol, ThreadState, Utf8String, VM, Value, Visitor, VmError,
    WrapperKind, bail, errors::Errors,
};
use core::alloc::Layout;
use core::ptr::NonNull;

macro_rules! build_closure {
    ($heap:expr, $scope:expr, $info:expr, $context:expr, $map:expr) => {{
        let heap = $heap;
        let scope = $scope;
        let info = $info;
        let context = $context;
        let map = $map;

        let info_ref = info.get(heap);
        let kind = info_ref.function_kind();
        let formal_length = info_ref.formal_length();
        let function_name = match info_ref.name(heap) {
            Some(name) => scope.handle(name.erase()),
            None => heap.known().strings.empty.get_handle(heap, scope).erase(),
        };
        let args = if kind.is_class_constructor() {
            scope.stage(&[
                info.erase().get(heap),
                context.erase().get(heap),
                heap.known().undefined.get_value(heap),
            ])
        } else {
            scope.stage(&[info.erase().get(heap), context.erase().get(heap)])
        };
        let function = heap.new_object(scope, map, args).as_handle(scope);

        let length_key = heap.known().strings.length.get_handle(heap, scope);
        let name_key = heap.known().strings.name.get_handle(heap, scope);
        assert!(
            Object::define_own_property_ordinary(
                heap,
                scope,
                function,
                length_key,
                PropertyDescriptor::Data {
                    value: scope.handle(Smi::new(formal_length as i64).into_value()),
                    writable: false,
                    enumerable: false,
                    configurable: true,
                },
            ),
            "fresh closure accepts length"
        );
        assert!(
            Object::define_own_property_ordinary(
                heap,
                scope,
                function,
                name_key,
                PropertyDescriptor::Data {
                    value: function_name.erase(),
                    writable: false,
                    enumerable: false,
                    configurable: true,
                },
            ),
            "fresh closure accepts name"
        );

        if kind.needs_prototype() {
            let proto_map = heap.known().object_initial_map.get_handle(heap, scope);
            let proto = heap
                .new_object(scope, proto_map, HandleSlice::EMPTY)
                .as_handle(scope);
            let constructor = heap.known().strings.constructor.get_handle(heap, scope);
            let prototype = heap.known().strings.prototype.get_handle(heap, scope);
            assert!(
                Object::define_own_property_ordinary(
                    heap,
                    scope,
                    proto,
                    constructor,
                    PropertyDescriptor::Data {
                        value: function.erase(),
                        writable: true,
                        enumerable: false,
                        configurable: true,
                    },
                ),
                "fresh prototype accepts constructor"
            );
            assert!(
                Object::define_own_property_ordinary(
                    heap,
                    scope,
                    function,
                    prototype,
                    PropertyDescriptor::Data {
                        value: proto.erase(),
                        writable: true,
                        enumerable: false,
                        configurable: false,
                    },
                ),
                "fresh closure accepts prototype"
            );
        }

        function.get(heap)
    }};
}

/// What a set action did, for callers that only need to update caches.
pub enum SetApplied {
    Done,
    Transition,
    CallSetter,
    Rejected,
}

#[repr(C)]
pub struct Object {
    pub header: Header,
    pub slots: GcSlot<FixedArray>,
    /// Dense elements are a `FixedArray`; dictionary elements are a
    /// `NumberDictionary`. The map's elements kind selects the shape.
    pub elements: GcSlot<Dynamic>,
    pub length: GcSlot<Smi>,
    /// Lazily assigned identity hash (`Smi`). Zero means unset.
    pub identity_hash: AtomicGcSlot<Smi>,
}

pub enum CallTarget<'h> {
    Bytecode {
        target: HeapRef<'h, Object>,
        info: HeapRef<'h, CallableInfoObject>,
        context: HeapRef<'h, ContextObject>,
        code: HeapRef<'h, Code>,
        kind: FunctionKind,
    },
    Native(NativeIndex),
    Proxy(HeapRef<'h, HeapObject>),
    Bound {
        target: Value<'h>,
        bound_this: Value<'h>,
        bound_args: Value<'h>,
    },
}

impl<'h> Value<'h> {
    #[inline]
    pub fn is_callable(self, heap: &Heap) -> bool {
        let Some(obj) = self.as_heap_object() else {
            return false;
        };
        obj.map(heap).kind().is_callable()
    }

    pub fn private_find(self, heap: &'h Heap, key: Value<'h>) -> Option<&'h GcSlot> {
        let o = self.get_as::<Object>(heap)?;
        if let Some(dict) = o.property_dictionary(heap) {
            let entry = dict.find(heap, key.as_name())?;
            if dict.is_accessor_at(heap, entry) {
                return None;
            }
            return Some(dict.as_ref().value_slot(entry));
        }
        let map = o.map(heap);
        for d in map.descriptors() {
            if d.name(heap) == key.as_name() && !d.flags().is_accessor() {
                return Some(o.slot(heap, d.offset()));
            }
        }
        None
    }

    pub fn private_set(self, heap: &'h Heap, key: Value<'h>, value: Value<'h>) -> bool {
        let Some(o) = self.get_as::<Object>(heap) else {
            return false;
        };
        if let Some(dict) = o.property_dictionary(heap) {
            let Some(entry) = dict.find(heap, key.as_name()) else {
                return false;
            };
            if dict.is_accessor_at(heap, entry) {
                return false;
            }
            dict.value_slot(entry).set(heap, dict, value);
            return true;
        }
        let map = o.map(heap);
        for d in map.descriptors() {
            if d.name(heap) == key.as_name() && !d.flags().is_accessor() {
                o.slots(heap).set(heap, d.offset(), value);
                return true;
            }
        }
        false
    }

    #[inline(always)]
    pub fn call_target(self, heap: &'h Heap) -> Option<CallTarget<'h>> {
        let any = self.as_heap_object()?.with_map(heap);
        let map = any.map();
        let kind = map.kind();
        if kind.is_proxy() {
            return Some(CallTarget::Proxy(any.object()));
        }
        if !kind.is_callable() {
            if !map.has_callable_parent() {
                return None;
            }
            let parent = any.object().callable_parent(heap)?;
            return parent.erase().call_target(heap);
        }
        if kind.is_custom_callable() {
            return any.object().custom_call_target(heap);
        }
        let obj = any.cast::<Object>()?;
        if kind.is_bound() {
            let slots = obj.slots(heap);
            return Some(CallTarget::Bound {
                target: slots.at(heap, 0),
                bound_this: slots.at(heap, 1),
                bound_args: slots.at(heap, 2),
            });
        }
        let slots = obj.slots(heap);
        let info_obj = slots.at(heap, 0).as_heap_object()?;
        debug_assert!(info_obj.is::<CallableInfoObject>(heap));
        let info = unsafe { info_obj.cast_unchecked::<CallableInfoObject>() };
        let code = match info.function_data(heap) {
            FunctionDataVal::Native(index) => return Some(CallTarget::Native(index)),
            FunctionDataVal::Code(code) => code,
        };
        let context_obj = slots.at(heap, 1).as_heap_object()?;
        debug_assert!(context_obj.is::<ContextObject>(heap));
        let context = unsafe { context_obj.cast_unchecked::<ContextObject>() };
        let kind = info.function_kind();
        Some(CallTarget::Bytecode {
            target: obj,
            info,
            context,
            code,
            kind,
        })
    }
}

fn parent_list_callable<'h>(
    heap: &'h Heap,
    list: Value<'h>,
    visited: &mut Vec<usize>,
) -> Option<HeapRef<'h, HeapObject>> {
    let pairs = list.get_as::<FixedArray>(heap)?;
    let mut i = 1;
    while i < pairs.len() {
        let value = pairs.at(heap, i);
        i += 2;
        if let Some(found) = callable_value(heap, value, visited) {
            return Some(found);
        }
    }
    None
}

fn callable_value<'h>(
    heap: &'h Heap,
    value: Value<'h>,
    visited: &mut Vec<usize>,
) -> Option<HeapRef<'h, HeapObject>> {
    if !value.is_strong_ptr() {
        return None;
    }
    if value.get_as::<FixedArray>(heap).is_some() {
        return parent_list_callable(heap, value, visited);
    }
    let parent = value.as_heap_object()?;
    let id = parent.raw_addr() as usize;
    if visited.contains(&id) {
        return None;
    }
    visited.push(id);
    let map = parent.map(heap);
    if map.kind().is_callable() {
        return Some(parent);
    }
    if map.has_callable_parent() {
        return parent.callable_parent_in(heap, visited);
    }
    None
}

impl<'h> HeapRef<'h, HeapObject> {
    /// First callable object reachable through parent slots, in lookup order.
    pub fn callable_parent(self, heap: &'h Heap) -> Option<HeapRef<'h, HeapObject>> {
        let mut visited = vec![self.raw_addr() as usize];
        self.callable_parent_in(heap, &mut visited)
    }

    fn callable_parent_in(
        self,
        heap: &'h Heap,
        visited: &mut Vec<usize>,
    ) -> Option<HeapRef<'h, HeapObject>> {
        let map = self.map(heap);
        let proto = map.prototype.get(heap);
        if map.is_multi_parent() {
            return parent_list_callable(heap, proto, visited);
        }
        callable_value(heap, proto, visited)
    }
}

fn clone_fixed_array<'s>(
    heap: &mut Heap,
    scope: &'s HandleScope<'_>,
    source: Handle<'s, FixedArray>,
) -> Handle<'s, FixedArray> {
    let len = source.get(heap).len();
    if len == 0 {
        return scope.handle(heap.known().empty_fixed_array.get(heap));
    }
    let clone = heap.allocate_hole_array(len).as_handle(scope);
    for i in 0..len {
        clone.get(heap).set(heap, i, source.get(heap).at(heap, i));
    }
    clone
}

pub struct ObjectInit<'a> {
    pub map: Handle<'a, Map>,
    pub slots: Handle<'a, FixedArray>,
    pub elements: Handle<'a, FixedArray>,
    pub length: usize,
}

/// Fresh arguments object inputs (ES 10.4.4.6 / 10.4.4.7).
pub struct ArgumentsCreate<'a> {
    pub values: HandleSlice<'a>,
    pub function: Handle<'a, Dynamic>,
    pub parameter_map: Option<Handle<'a, FixedArray>>,
    pub iterator_key: Handle<'a, SlotName>,
    pub iterator: Handle<'a, Dynamic>,
    pub throw_type_error: Handle<'a, Dynamic>,
}

pub struct ObjectSlotsInit<'m, 'v> {
    pub map: Handle<'m, Map>,
    pub values: HandleSlice<'v>,
    pub elements: Handle<'m, FixedArray>,
    pub length: usize,
}

pub struct ObjectRawInit<'h> {
    pub map: HeapRef<'h, Map>,
    pub slots: HeapRef<'h, FixedArray>,
    pub elements: HeapRef<'h, FixedArray>,
    pub length: usize,
}

impl GcAllocRaw for Object {
    type RawInit<'h> = ObjectRawInit<'h>;

    fn layout_for_raw(_config: &Self::RawInit<'_>) -> Layout {
        Object::layout_for()
    }

    #[inline(always)]
    fn init_raw_fields(&mut self, heap: &Heap, config: &Self::RawInit<'_>) {
        if heap.allocation_is_young() {
            self.init_raw_young(config.map, config.slots, config.elements, config.length);
        } else {
            self.init_raw(
                heap,
                config.map,
                config.slots,
                config.elements,
                config.length,
            );
        }
    }
}

static OBJECT_VTABLE: ObjectVtable =
    ObjectVtable::new::<Object>("Object", Some(Layout::new::<Object>()));

unsafe impl GcObject for Object {
    #[inline(always)]
    fn matches_map(map: &Map) -> bool {
        map.kind().has_object_layout()
    }

    fn header(&self) -> &Header {
        &self.header
    }
}

impl GcAlloc for Object {
    type Init<'a> = ObjectInit<'a>;
    const VTABLE: &'static ObjectVtable = &OBJECT_VTABLE;

    fn layout_for(_config: &Self::Init<'_>) -> Layout {
        Self::layout_for()
    }

    fn init(&mut self, heap: &Heap, config: &Self::Init<'_>) {
        let map = config.map.get(heap);
        let slots = config.slots.get(heap);
        let elements = config.elements.get(heap);
        if heap.allocation_is_young() {
            self.init_raw_young(map, slots, elements, config.length);
        } else {
            self.init_raw(heap, map, slots, elements, config.length);
        }
    }

    fn layout(&self) -> Layout {
        Self::layout_for()
    }
}

impl EdgeVisitable for Object {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        visitor.visit_atomic(self.header.map.as_raw());
        visitor.visit(self.slots.as_raw());
        visitor.visit(self.elements.as_raw());
    }
}

impl Object {
    pub const VTABLE: &'static ObjectVtable = &OBJECT_VTABLE;

    pub fn layout_for() -> Layout {
        Layout::new::<Self>()
    }

    #[inline(always)]
    pub fn callable_info<'h>(&self, heap: &'h Heap) -> Option<HeapRef<'h, CallableInfoObject>> {
        let map = self.map(heap);
        let kind = map.kind();
        if !kind.is_callable() || kind.is_bound() || kind.is_proxy() {
            return None;
        }
        if kind.is_custom_callable() {
            let ptr = NonNull::from(self).cast::<HeapObject>();
            return unsafe { HeapRef::from_non_null(ptr) }.custom_callable_info(heap);
        }
        self.slots(heap)
            .at(heap, 0)
            .get_as::<CallableInfoObject>(heap)
    }

    pub fn constant_slot_name<'h>(&self, heap: &'h Heap, idx: usize) -> Name<'h> {
        self.callable_info(heap)
            .expect("callable must have callable info")
            .constant_slot_name(heap, idx)
    }

    #[inline(always)]
    pub fn map<'h>(&self, heap: &'h Heap) -> HeapRef<'h, Map> {
        self.header.map.get(heap)
    }

    #[inline(always)]
    pub fn prototype<'h>(&self, heap: &'h Heap) -> Value<'h> {
        self.map(heap).prototype.get(heap)
    }

    #[inline(always)]
    pub fn slots<'h>(&self, heap: &'h Heap) -> HeapRef<'h, FixedArray> {
        self.slots.get(heap)
    }

    #[inline(always)]
    pub fn is_slow_properties(&self, heap: &Heap) -> bool {
        self.map(heap).kind().is_properties_dictionary()
    }

    #[inline(always)]
    pub fn property_dictionary<'h>(&self, heap: &'h Heap) -> Option<HeapRef<'h, NameDictionary>> {
        if !self.is_slow_properties(heap) {
            return None;
        }
        self.slots(heap).at(heap, 0).get_as::<NameDictionary>(heap)
    }

    #[inline(always)]
    pub fn slot<'h>(&self, heap: &'h Heap, offset: usize) -> &'h GcSlot {
        self.slots(heap).as_ref().element_slot(offset)
    }

    pub fn parent_name<'h>(&self, heap: &'h Heap, name: Name<'h>) -> Option<(usize, Value<'h>)> {
        let pairs = self
            .map(heap)
            .prototype
            .get(heap)
            .get_as::<FixedArray>(heap)?;
        let name = name.erase();
        let mut i = 0;
        while i < pairs.len() {
            if pairs.at(heap, i).ptr_eq(name) {
                return Some((i + 1, pairs.at(heap, i + 1)));
            }
            i += 2;
        }
        None
    }

    #[inline]
    pub fn init_raw(
        &mut self,
        heap: &Heap,
        map: HeapRef<'_, Map>,
        slots: HeapRef<'_, FixedArray>,
        elements: HeapRef<'_, FixedArray>,
        length: usize,
    ) {
        self.header.map.set(heap, &*self, map);
        self.slots.set(heap, &*self, slots);
        self.elements.set(heap, &*self, elements.erase());
        self.length.set_smi(Smi::new(length as i64));
        self.identity_hash.init_raw(Smi::new(0).encode());
    }

    #[inline(always)]
    pub fn init_raw_young(
        &mut self,
        map: HeapRef<'_, Map>,
        slots: HeapRef<'_, FixedArray>,
        elements: HeapRef<'_, FixedArray>,
        length: usize,
    ) {
        self.init_raw_young_words(map.raw(), slots.raw(), elements.raw(), length);
    }

    #[inline(always)]
    pub fn init_raw_young_words(
        &mut self,
        map: RawValue,
        slots: RawValue,
        elements: RawValue,
        length: usize,
    ) {
        debug_assert!(map.is_strong_ptr());
        debug_assert!(slots.is_strong_ptr());
        debug_assert!(elements.is_strong_ptr());
        self.header.map.init_raw(map);
        self.slots.init_raw(slots);
        self.elements.init_raw(elements);
        self.length.set_smi(Smi::new(length as i64));
        self.identity_hash.init_raw(Smi::new(0).encode());
    }

    pub fn clone_shallow<'s>(
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        receiver: Handle<'_, Dynamic>,
    ) -> Option<Handle<'s, Object>> {
        let source = scope.handle(receiver.get(heap).get_as::<Object>(heap)?);
        let kind = source.get(heap).map(heap).kind();
        if kind.is_proxy()
            || kind.is_bound()
            || kind.is_arguments()
            || !kind.is_plain_object_or_array()
        {
            return None;
        }
        let map = scope.handle(source.get(heap).map(heap));
        let slots = clone_fixed_array(heap, scope, scope.handle(source.get(heap).slots(heap)));
        let length = source.get(heap).length();
        let empty = scope.handle(heap.known().empty_fixed_array.get(heap));
        let clone = heap.allocate_handle::<Object>(
            ObjectInit {
                map,
                slots,
                elements: empty,
                length,
            },
            scope,
        );
        if let Some(dictionary) = source.get(heap).property_dictionary(heap) {
            let dictionary = scope.handle(dictionary);
            let dictionary = NameDictionary::clone_shallow(heap, scope, &dictionary);
            clone
                .get(heap)
                .slots(heap)
                .set(heap, 0, dictionary.get(heap).erase());
        }
        if kind.is_dictionary_elements() {
            if let Some(dictionary) = source.get(heap).element_dictionary(heap) {
                let dictionary = scope.handle(dictionary);
                let dictionary = NumberDictionary::clone_shallow(heap, scope, &dictionary);
                let clone = clone.get(heap);
                clone
                    .elements
                    .set(heap, clone, dictionary.get(heap).erase());
            }
        } else if let Some(elements) = source.get(heap).elements_array(heap) {
            let elements = clone_fixed_array(heap, scope, scope.handle(elements));
            let clone = clone.get(heap);
            clone.elements.set(heap, clone, elements.get(heap).erase());
        }
        Some(clone)
    }

    #[inline(always)]
    pub fn create_closure<'h>(
        heap: &'h mut Heap,
        scope: &HandleScope<'_>,
        info: Handle<'_, CallableInfoObject>,
        context: Handle<'_, ContextObject>,
    ) -> HeapRef<'h, Object> {
        let info_ref = info.get(heap);
        let kind = info_ref.function_kind();
        let map = scope.handle(if kind.is_class_constructor() {
            heap.known().class_constructor_map.get(heap)
        } else if kind.is_constructible() {
            heap.known().function_map.get(heap)
        } else {
            heap.known().non_constructor_function_map.get(heap)
        });
        build_closure!(heap, scope, info, context, map)
    }

    #[inline(always)]
    pub fn create_closure_with_map<'h>(
        heap: &'h mut Heap,
        scope: &HandleScope<'_>,
        info: Handle<'_, CallableInfoObject>,
        context: Handle<'_, ContextObject>,
        map: Handle<'_, Map>,
    ) -> HeapRef<'h, Object> {
        build_closure!(heap, scope, info, context, map)
    }

    pub fn create_arguments<'h>(
        heap: &'h mut Heap,
        scope: &HandleScope<'_>,
        init: ArgumentsCreate<'_>,
    ) -> HeapRef<'h, Object> {
        let kind = MapKind::OBJECT
            .union(MapKind::EXTENDABLE)
            .union(MapKind::ARGUMENTS);
        let map = heap.allocate_handle::<Map>(
            MapInit {
                vtable: Object::VTABLE,
                kind,
                internal_slots: 1,
                descriptors: &[],
                prototype: heap
                    .known()
                    .object_prototype
                    .get_handle(heap, scope)
                    .erase(),
            },
            scope,
        );
        let elements = if init.values.is_empty() {
            scope.handle(heap.known().empty_fixed_array.get(heap))
        } else {
            heap.allocate_handle::<FixedArray>(init.values, scope)
        };
        let parameter_map = match init.parameter_map {
            Some(map) => map.get(heap).erase(),
            None => heap.known().undefined.get(heap).erase(),
        };
        let obj = scope.handle(heap.allocate_object(
            scope,
            ObjectSlotsInit {
                map,
                values: scope.stage(&[parameter_map]),
                elements,
                length: init.values.len(),
            },
        ));

        let length_key = heap.known().strings.length.get_handle(heap, scope);
        assert!(
            Object::define_own_property_ordinary(
                heap,
                scope,
                obj,
                length_key,
                PropertyDescriptor::Data {
                    value: scope.handle(Smi::new(init.values.len() as i64).into_value()),
                    writable: true,
                    enumerable: false,
                    configurable: true,
                },
            ),
            "arguments length is configurable"
        );
        let callee_key = heap.known().strings.callee.get_handle(heap, scope);
        let callee = match init.parameter_map {
            Some(_) => PropertyDescriptor::Data {
                value: init.function,
                writable: true,
                enumerable: false,
                configurable: true,
            },
            None => PropertyDescriptor::Accessor {
                get: init.throw_type_error,
                set: init.throw_type_error,
                enumerable: false,
                configurable: false,
            },
        };
        assert!(
            Object::define_own_property_ordinary(heap, scope, obj, callee_key, callee),
            "fresh arguments object accepts callee"
        );
        assert!(
            Object::define_own_property_ordinary(
                heap,
                scope,
                obj,
                init.iterator_key,
                PropertyDescriptor::Data {
                    value: init.iterator,
                    writable: true,
                    enumerable: false,
                    configurable: true,
                },
            ),
            "arguments iterator is configurable"
        );
        obj.get(heap)
    }

    pub fn to_primitive<'h>(
        vm: &'h VM,
        heap: &'h mut Heap,
        state: &'h ThreadState,
        value: Handle<'_, Dynamic>,
        hint: Hint,
    ) -> Result<Value<'h>> {
        if value.get(heap).is_primitive(heap) {
            return Ok(value.get(heap));
        }
        let runtime = state.runtime(vm, heap);
        HostCtx::new(vm, runtime, heap, state).handle_scope(|vm, heap, state, scope| {
            let sym = heap
                .known()
                .to_primitive_symbol
                .get_handle(heap, &scope)
                .erase();
            let exotic = scope.handle(Object::get_property(
                vm,
                heap,
                state,
                crate::GetRequest::new(value, sym),
            )?);
            if exotic.get(heap) != heap.known().undefined.get(heap)
                && exotic.get(heap) != heap.known().null.get(heap)
            {
                if !exotic.get(heap).is_callable(heap) {
                    bail!(heap, state, VmError::SymbolToPrimitiveNotCallable);
                }
                let s = &heap.known().strings;
                let hint_string = scope.handle(match hint {
                    Hint::Default => s.default.get(heap).erase(),
                    Hint::Number => s.number.get(heap).erase(),
                    Hint::String => s.string.get(heap).erase(),
                });
                let args = scope.stage(&[value.get(heap), hint_string.get(heap)]);
                let result = scope.handle(HostCtx::enter(
                    vm, runtime, &mut *heap, state, exotic, args, None,
                )?);
                return if result.get(heap).is_primitive(heap) {
                    Ok(result.get(heap))
                } else {
                    bail!(heap, state, VmError::SymbolToPrimitiveNotPrimitive)
                };
            }

            let method_names: [Handle<'_, Dynamic>; 2] = {
                let s = &heap.known().strings;
                if hint == Hint::String {
                    [
                        scope.handle(s.to_string.get(heap).erase()),
                        scope.handle(s.value_of.get(heap).erase()),
                    ]
                } else {
                    [
                        scope.handle(s.value_of.get(heap).erase()),
                        scope.handle(s.to_string.get(heap).erase()),
                    ]
                }
            };
            for name in method_names {
                let method = scope.handle(Object::get_property(
                    vm,
                    heap,
                    state,
                    crate::GetRequest::new(value, name),
                )?);
                if !method.get(heap).is_callable(heap) {
                    continue;
                }
                let args = scope.stage(&[value.get(heap)]);
                let result = scope.handle(HostCtx::enter(
                    vm, runtime, &mut *heap, state, method, args, None,
                )?);
                if result.get(heap).is_primitive(heap) {
                    return Ok(result.get(heap));
                }
            }
            bail!(heap, state, VmError::CannotConvertObjectToPrimitive)
        })
    }

    pub fn to_numeric(
        vm: &VM,
        heap: &mut Heap,
        state: &ThreadState,
        value: Handle<'_, Dynamic>,
    ) -> Result<f64> {
        state.handle_scope(|scope| {
            let v = scope.handle(Self::to_primitive(vm, heap, state, value, Hint::Number)?);
            v.get(heap)
                .to_number(heap)
                .ok_or_else(|| Errors::throw(heap, state, VmError::CannotConvertToNumber))
        })
    }

    pub fn to_string<'h>(
        vm: &VM,
        heap: &'h mut Heap,
        state: &ThreadState,
        value: Handle<'_, Dynamic>,
    ) -> Result<Value<'h>> {
        state.handle_scope(|scope| {
            let primitive: Handle<'_, Dynamic> = if value.get(heap).is_primitive(heap) {
                value
            } else {
                scope.handle(Self::to_primitive(vm, heap, state, value, Hint::String)?)
            };
            let stringified = Convert::to_string(vm, heap, state, &scope, primitive)?;
            Ok(scope.handle(stringified).get(heap))
        })
    }

    pub fn numeric_op<'h>(
        vm: &'h VM,
        heap: &'h mut Heap,
        state: &'h ThreadState,
        a: Handle<'_, Dynamic>,
        b: Handle<'_, Dynamic>,
        op: fn(f64, f64) -> f64,
    ) -> Result<Value<'h>> {
        let a = Self::to_numeric(vm, heap, state, a)?;
        let b = Self::to_numeric(vm, heap, state, b)?;
        Ok(heap.new_number(op(a, b)))
    }

    pub fn to_property_key<'h>(
        vm: &VM,
        heap: &'h mut Heap,
        state: &ThreadState,
        v: Handle<'_, Dynamic>,
    ) -> Result<Name<'h>> {
        if let Some(Key::Element(i)) = v.get(heap).classify_key(heap) {
            return Ok(Name::from(Smi::new(i as i64)));
        }
        state.handle_scope(|scope| {
            let mut already_dense = false;
            if let Some(obj) = v.get(heap).as_heap_object() {
                let obj = obj.with_map(heap);
                if obj.cast::<Atom>().is_some() || obj.cast::<Symbol>().is_some() {
                    return Ok(v.get(heap).as_name());
                }
                if let Some(text) = obj.cast::<Utf8String>() {
                    let bytes = text.bytes(heap).to_vec();
                    let interned = vm.interner().intern_name_utf8(heap, &scope, &bytes);
                    let word = interned.get(heap);
                    if let Some(Key::Element(i)) = word.erase().classify_key(heap) {
                        return Ok(Name::from(Smi::new(i as i64)));
                    }
                    return Ok(word.into());
                }
                already_dense = obj.cast::<DenseString>().is_some();
            }
            let primitive = if already_dense {
                v
            } else {
                scope.handle(Self::to_primitive(vm, heap, state, v, Hint::String)?)
            };
            if primitive.get(heap).get_as::<Symbol>(heap).is_some() {
                return Ok(primitive.get(heap).as_name());
            }
            let stringified = Convert::to_string(vm, heap, state, &scope, primitive)?;
            let stringified = scope.handle(stringified);
            let interned = match scope.cast::<DenseString>(heap, stringified.get(heap)) {
                Some(s) => vm.interner().intern_value(heap, &scope, &s),
                None => bail!(heap, state, VmError::CannotConvertSymbolToString),
            };
            let word = interned.get(heap);
            if let Some(Key::Element(i)) = word.erase().classify_key(heap) {
                return Ok(Name::from(Smi::new(i as i64)));
            }
            Ok(word.into())
        })
    }

    #[inline(always)]
    pub fn type_of<'h>(heap: &'h Heap, v: Value<'h>) -> Value<'h> {
        let known = heap.known();
        let s = &known.strings;
        if v.is_smi() {
            return s.number.get(heap).erase();
        }
        let Some(obj) = v.as_heap_object() else {
            return s.object.get(heap).erase();
        };
        let obj = obj.with_map(heap);
        let type_name = if obj.cast::<Float>().is_some() {
            s.number.get(heap)
        } else if v == known.undefined.get(heap) || v == known.the_hole.get(heap) {
            s.undefined.get(heap)
        } else if v == known.true_object.get(heap) || v == known.false_object.get(heap) {
            s.boolean.get(heap)
        } else if obj.cast::<DenseString>().is_some()
            || obj.cast::<Utf8String>().is_some()
            || obj.cast::<ExternalString>().is_some()
        {
            s.string.get(heap)
        } else if obj.cast::<Symbol>().is_some() {
            s.symbol.get(heap)
        } else if obj.map().kind().is_callable() {
            s.function.get(heap)
        } else {
            s.object.get(heap)
        };
        type_name.erase()
    }

    pub fn instance_of(
        vm: &VM,
        heap: &mut Heap,
        state: &ThreadState,
        object: Handle<'_, Dynamic>,
        callable: Handle<'_, Dynamic>,
    ) -> Result<bool> {
        if !callable.get(heap).is_callable(heap) {
            bail!(heap, state, VmError::InstanceofRightNotCallable);
        }
        if object.get(heap).is_primitive(heap) {
            return Ok(false);
        }
        state.handle_scope(|scope| {
            let proto_key = heap
                .known()
                .strings
                .prototype
                .get_handle(heap, &scope)
                .erase();
            let proto = scope.handle(Object::get_property(
                vm,
                heap,
                state,
                crate::GetRequest::new(callable, proto_key),
            )?);
            if proto.get(heap).is_primitive(heap) {
                bail!(heap, state, VmError::FunctionPrototypeNotObject);
            }
            Ok(Self::has_proto_in_chain(
                heap,
                object.get(heap),
                proto.get(heap),
            ))
        })
    }

    pub fn has_proto_in_chain<'h>(heap: &'h Heap, object: Value<'h>, target: Value<'h>) -> bool {
        let Some(obj) = object.as_heap_object() else {
            return false;
        };
        let map = obj.map(heap);
        let proto = map.prototype.get(heap);
        if proto.ptr_eq(target) {
            return true;
        }
        if proto == heap.known().null.get(heap) {
            return false;
        }
        if map.is_multi_parent()
            && let Some(parents) = proto.get_as::<FixedArray>(heap)
        {
            for i in 0..parents.len() {
                if Self::has_proto_in_chain(heap, parents.at(heap, i), target) {
                    return true;
                }
            }
            return false;
        }
        Self::has_proto_in_chain(heap, proto, target)
    }

    pub fn create_from_constructor<'s>(
        vm: &VM,
        heap: &mut Heap,
        state: &ThreadState,
        scope: &'s HandleScope<'_>,
        new_target: Handle<'_, Dynamic>,
        map: Handle<'_, Map>,
        slots: HandleSlice<'_>,
    ) -> Result<Handle<'s, Object>> {
        let proto_name = heap
            .known()
            .strings
            .prototype
            .get_handle(heap, scope)
            .erase();
        let proto = scope.handle(Object::get_property(
            vm,
            heap,
            state,
            crate::GetRequest::new(new_target, proto_name),
        )?);
        let obj = scope.handle(heap.new_object(scope, map, slots));
        if let Some(proto) = scope.cast::<Object>(heap, proto.get(heap))
            && let Err(err) = Object::set_prototype_ordinary(heap, scope, obj, proto.erase())
        {
            bail!(heap, state, err);
        }
        Ok(obj)
    }

    pub fn construct_forward<'h>(
        vm: &'h VM,
        heap: &'h mut Heap,
        state: &'h ThreadState,
        target: Handle<'_, Dynamic>,
        args: &[Handle<'_, Dynamic>],
        new_target: Handle<'_, Dynamic>,
    ) -> Result<Value<'h>> {
        let runtime = state.runtime(vm, heap);
        let is_bound = target
            .get(heap)
            .as_heap_object()
            .is_some_and(|function| function.map(heap).kind().is_bound());
        if is_bound {
            return HostCtx::enter_bound(vm, runtime, heap, state, target, args, Some(new_target));
        }
        state.handle_scope(|scope| {
            let derived = target
                .get(heap)
                .get_as::<Object>(heap)
                .filter(|obj| obj.map(heap).kind().is_class_constructor())
                .and_then(|obj| obj.callable_info(heap))
                .is_some_and(|info| info.function_kind().is_derived_class_constructor());
            let receiver = if derived {
                heap.known().the_hole.get_handle(heap, &scope).erase()
            } else {
                scope.handle(Self::create_construct_receiver_value(
                    vm, heap, state, new_target,
                )?)
            };
            let mut all: Vec<Value<'_>> = Vec::with_capacity(args.len() + 1);
            all.push(receiver.get(heap));
            all.extend(args.iter().map(|arg| arg.get(heap)));
            let staged = scope.stage(&all);
            let result = scope.handle(HostCtx::enter(
                vm,
                runtime,
                heap,
                state,
                target,
                staged,
                Some(new_target),
            )?);
            if result.get(heap).is_primitive(heap) {
                if derived {
                    bail!(heap, state, VmError::DerivedConstructorReturnedNonObject);
                }
                return Ok(receiver.get(heap));
            }
            Ok(result.get(heap))
        })
    }

    pub fn create_construct_receiver_value<'h>(
        vm: &VM,
        heap: &'h mut Heap,
        state: &ThreadState,
        new_target: Handle<'_, Dynamic>,
    ) -> Result<Value<'h>> {
        state.handle_scope(|scope| {
            let map = heap.known().object_initial_map.get_handle(heap, &scope);
            let obj = Self::create_from_constructor(
                vm,
                heap,
                state,
                &scope,
                new_target,
                map,
                HandleSlice::EMPTY,
            )?;
            Ok(obj.get(heap).erase())
        })
    }

    pub fn builtin_tag(heap: &Heap, value: Value<'_>) -> Option<&'static str> {
        let Some(object) = value.as_heap_object() else {
            return Some("Object");
        };
        let object = object.with_map(heap);
        let kind = object.map().kind();
        if kind.is_array() {
            return Some("Array");
        }
        if kind.is_proxy() && Self::is_array(heap, value)? {
            return Some("Array");
        }
        if kind.is_arguments() {
            return Some("Arguments");
        }
        if kind.is_callable() {
            return Some("Function");
        }
        if kind.is_error() {
            return Some("Error");
        }
        if kind.contains(MapKind::PRIMITIVE_WRAPPER)
            && let Some(base) = object.cast::<Object>()
        {
            let value = base.slots(heap).at(heap, 0);
            return Some(match WrapperKind::classify(heap, heap.known(), value) {
                Some(WrapperKind::Boolean) => "Boolean",
                Some(WrapperKind::Number) => "Number",
                Some(WrapperKind::String) => "String",
                None => "Object",
            });
        }
        if kind.contains(MapKind::DATE) {
            return Some("Date");
        }
        // TODO: step 13 ("RegExp") once RegExp objects exist.
        Some("Object")
    }

    /// Create a native function object with `map`, `length`, and optional `name`.
    pub fn native_function<'s>(
        vm: &VM,
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        index: NativeIndex,
        length: u32,
        name: Option<&str>,
        map: Handle<'_, Map>,
    ) -> Handle<'s, Object> {
        let name_str = name.map(|n| vm.interner().intern_str(heap, scope, n));
        let info = heap.allocate_handle::<CallableInfoObject>(
            CallableInfoInit::Native {
                index,
                mode: LanguageMode::Strict,
            },
            scope,
        );
        info.get(heap).set_metadata_full(
            heap,
            name_str.map(|s| s.get(heap)),
            0,
            length as usize,
            FunctionKind::Normal,
        );
        let empty_context = heap.known().empty_context.get_handle(heap, scope);
        let obj = scope.handle(heap.new_object(
            scope,
            map,
            scope.stage(&[
                info.get(heap).erase(),
                empty_context.get(heap).erase(),
                Smi::new(0).into_value(),
            ]),
        ));
        let length_name = heap.known().strings.length.get_handle(heap, scope);
        Object::define_own_property_ordinary(
            heap,
            scope,
            obj,
            length_name,
            PropertyDescriptor::non_enumerable(scope.handle(Smi::new(length as i64).into_value())),
        );
        if let Some(name_str) = name_str {
            let name_key = heap.known().strings.name.get_handle(heap, scope);
            Object::define_own_property_ordinary(
                heap,
                scope,
                obj,
                name_key,
                PropertyDescriptor::non_enumerable(name_str.erase()),
            );
        }
        obj
    }

    pub fn install_method(
        vm: &VM,
        heap: &mut Heap,
        scope: &HandleScope<'_>,
        receiver: Handle<'_, Object>,
        name: &str,
        index: NativeIndex,
        length: u32,
    ) {
        Self::install_methods(vm, heap, scope, receiver, &[(name, index, length)]);
    }

    pub fn install_methods(
        vm: &VM,
        heap: &mut Heap,
        scope: &HandleScope<'_>,
        receiver: Handle<'_, Object>,
        methods: &[(&str, NativeIndex, u32)],
    ) {
        let map = heap
            .known()
            .non_constructor_function_map
            .get_handle(heap, scope);
        for &(name, index, length) in methods {
            let method = Self::native_function(vm, heap, scope, index, length, Some(name), map);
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
    }

    pub fn install_data(
        vm: &VM,
        heap: &mut Heap,
        scope: &HandleScope<'_>,
        receiver: Handle<'_, Object>,
        name: &str,
        value: Handle<'_, Dynamic>,
        flags: SlotFlags,
    ) {
        let key = vm.interner().intern_str(heap, scope, name);
        let key = scope.handle(Name::from(key.get(heap)));
        Object::define_own_property_ordinary(
            heap,
            scope,
            receiver,
            key,
            PropertyDescriptor::from_flags(value, flags),
        );
    }
}
