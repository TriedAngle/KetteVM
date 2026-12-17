use crate::ffi::FfiTypes;
use crate::{
    AccessorInfo, AccessorInfoInit, AccessorPair, Atom, AtomicI64Object, AtomicRefObject, CValue,
    CallableInfoObject, Cell, CellInit, Code, ContextInit, ContextObject, DataHandler, DenseString,
    Dynamic, Edit, ElementsKind, ExternalString, FeedbackVector, FixedArray, FixedArrayInit,
    FixedByteArray, Float, ForeignLibrary, GcAlloc, Handle, HandleData, HandleScope, HandleSlice,
    HandlerTable, Heap, Map, MapInit, MapKind, MaybeWeakVal, NameDictionary, NameToIndexHashTable,
    NameToIndexHashTableInit, NumberDictionary, Object, ObjectInit, PropertyDescriptor,
    PrototypeInfo, ProxyObject, ScopeInfo, ScopeInfoInit, ScriptContextTable,
    ScriptContextTableInit, SlotFlags, SlotName, Smi, StringInterner, Symbol, SymbolInit,
    ThreadObject, Transition, TypeInfo, Utf8String, WeakFixedArray,
};
use core::ptr::NonNull;

/// Define a GC-rooted table of `GcSlot<T>` fields (plus optional nested
/// `EdgeVisitable + Default` sub-tables). Generates the struct, `Default`,
/// `Send`/`Sync`, and `EdgeVisitable`.
#[macro_export]
macro_rules! define_roots {
    (
        $(#[$meta:meta])*
        $vis:vis struct $name:ident {
            $(
                $(#[$fmeta:meta])*
                $fvis:vis $field:ident : $ty:ty
            ),* $(,)?
        }
        $(
            nested {
                $(
                    $(#[$nmeta:meta])*
                    $nvis:vis $nested:ident : $nty:ty
                ),* $(,)?
            }
        )?
    ) => {
        $(#[$meta])*
        $vis struct $name {
            $(
                $(#[$fmeta])*
                $fvis $field: $crate::GcSlot<$ty>,
            )*
            $($(
                $(#[$nmeta])*
                $nvis $nested: $nty,
            )*)?
        }

        impl Default for $name {
            fn default() -> Self {
                Self {
                    $($field: $crate::GcSlot::<$ty>::smi_zero(),)*
                    $($($nested: Default::default(),)*)?
                }
            }
        }

        // Safety: root-table slots are populated during single-threaded setup
        // and visited by the collector under stop-the-world.
        unsafe impl Send for $name {}
        unsafe impl Sync for $name {}

        impl $crate::EdgeVisitable for $name {
            fn visit_edges(&self, visitor: &mut dyn $crate::Visitor) {
                $(visitor.visit(self.$field.as_raw());)*
                $($($crate::EdgeVisitable::visit_edges(&self.$nested, visitor);)*)?
            }
        }
    };
}

/// Define a GC-rooted table of interned `SlotName` strings with `Default`,
/// `Send`/`Sync`, `EdgeVisitable`, and `intern_all`.
#[macro_export]
macro_rules! define_well_known_strings {
    (
        $(#[$meta:meta])*
        $vis:vis struct $name:ident {
            $(
                $(#[$fmeta:meta])*
                $field:ident => $text:literal
            ),* $(,)?
        }
    ) => {
        $(#[$meta])*
        $vis struct $name {
            $(
                $(#[$fmeta])*
                pub $field: $crate::GcSlot<$crate::SlotName>,
            )*
        }

        impl Default for $name {
            fn default() -> Self {
                Self {
                    $($field: $crate::GcSlot::<$crate::SlotName>::smi_zero(),)*
                }
            }
        }

        // Safety: root-table slots are populated during single-threaded setup
        // and visited by the collector under stop-the-world.
        unsafe impl Send for $name {}
        unsafe impl Sync for $name {}

        impl $name {
            /// Intern every well-known string directly into its root slot.
            /// The destination must already be reachable from the root set:
            /// each interning call may allocate and collect, and a partially
            /// built local table would lose the strings interned so far.
            pub fn intern_all(
                &self,
                heap: &mut $crate::Heap,
                interner: &$crate::StringInterner,
                scope: &$crate::HandleScope<'_>,
            ) {
                $(
                    let interned = interner.intern_str(heap, scope, $text);
                    let value: $crate::Name<'_> = interned.get(heap).into();
                    self.$field.init_value(value);
                )*
            }
        }

        impl $crate::EdgeVisitable for $name {
            fn visit_edges(&self, visitor: &mut dyn $crate::Visitor) {
                $(visitor.visit(self.$field.as_raw());)*
            }
        }
    };
}

define_roots! {
    pub struct WellKnown {
        // vm internal machinery: sentinels, canonical empties, builtin maps
        pub map_map: Map,
        pub the_hole: Object,
        /// Shared empty backing for objects without data slots (never written in
        /// place; the first property store swaps in a fresh array).
        pub empty_fixed_array: FixedArray,
        /// TODO: Placeholder for now
        pub empty_context: ContextObject,
        pub smi_map: Map,
        pub float_map: Map,
        pub array_map: Map,
        pub weak_array_map: Map,
        pub byte_array_map: Map,
        pub code_map: Map,
        pub dense_latin1_string_map: Map,
        pub dense_utf16_string_map: Map,
        pub utf8_string_map: Map,
        pub external_latin1_string_map: Map,
        pub external_utf16_string_map: Map,
        pub external_utf8_string_map: Map,
        pub symbol_map: Map,
        pub atom_map: Map,
        pub accessor_pair_map: Map,
        pub accessor_info_map: Map,
        pub callable_map: Map,
        pub handler_table_map: Map,
        pub context_map: Map,
        pub scope_info_map: Map,
        pub script_context_table_map: Map,
        pub name_index_table_map: Map,
        /// A loaded foreign library object; `[handle, path]` internal slots.
        pub foreign_library_map: Map,
        /// A callable C value (a foreign function).
        pub c_function_map: Map,
        /// A guest-visible C type descriptor: one internal `TypeId` slot.
        pub c_type_map: Map,
        /// Storage for a C aggregate value.
        pub c_value_map: Map,
        /// Guest `Thread` objects.
        pub thread_object_map: Map,
        /// 64-bit atomic cells.
        pub atomic_i64_map: Map,
        /// Atomic reference cells.
        pub atomic_ref_map: Map,
        pub feedback_vector_map: Map,
        /// Maps of the prototype-validity machinery: `Cell` and `PrototypeInfo`.
        pub cell_map: Map,
        pub prototype_info_map: Map,
        pub data_handler_map: Map,
        pub invalid_prototype_validity_cell: Cell,
        /// Shared immutable scope description for contexts without named slots
        /// (block/catch contexts, the empty context)
        pub empty_scope_info: ScopeInfo,
        // js userspace primitives and object base maps
        pub undefined: Object,
        pub undefined_map: Map,
        pub null: Object,
        pub null_map: Map,
        pub false_object: Object,
        pub true_object: Object,
        pub boolean_map: Map,
        /// Base map for ECMAScript array objects (elements + length, prototype
        /// %Array.prototype%).
        pub js_array_map: Map,
        /// Sibling of `js_array_map` with `ElementsKind::Holey`.
        pub holey_array_map: Map,
        /// Base map for ECMAScript error objects
        pub error_map: Map,
        /// Per-class error maps (prototype chain carries `.constructor`);
        /// installed by the builtins bootstrap.
        pub type_error_map: Map,
        pub reference_error_map: Map,
        pub range_error_map: Map,
        pub syntax_error_map: Map,
        pub eval_error_map: Map,
        pub uri_error_map: Map,
        /// Wrapper maps for boxed primitives (slots[0] = the primitive value);
        pub number_wrapper_map: Map,
        pub boolean_wrapper_map: Map,
        pub string_wrapper_map: Map,
        pub symbol_wrapper_map: Map,
        /// Bound-function maps (slots `[target, boundThis, boundArgs]`); the
        /// bound prototype is the target's, applied per instance.
        pub bound_function_map: Map,
        pub bound_constructor_map: Map,
        pub number_prototype: Object,
        pub boolean_prototype: Object,
        pub string_prototype: Object,
        pub symbol_prototype: Object,
        // prototypes
        /// `%Object.prototype%`: root of the ordinary-object prototype hierarchy.
        pub object_prototype: Object,
        /// `%Array.prototype%`: an array object, parent of all array instance maps.
        pub array_prototype: Object,
        /// `%Function.prototype%` (ES 19.2.3): the canonical empty function — a
        /// callable, non-constructable function whose `[[Prototype]]` is
        /// `%Object.prototype%`; the `[[Prototype]]` of ordinary function objects.
        pub function_prototype: Object,
        /// `%ThrowTypeError%` (ES 10.2.3): the frozen function that throws a
        /// TypeError when called.
        pub throw_type_error: Object,
        /// The realm global object: global variables are properties on it
        /// (top-level `var`/assignments; lexical script-context globals later).
        pub global_object: Object,
        /// Loaded script contexts and their name index.
        pub script_context_table: ScriptContextTable,
        /// Agent-record `[[GlobalSymbolRegistry]]`: a `FixedArray` of
        /// `[key, symbol]` pairs in registration order.
        /// TODO: this can be done better probably
        pub global_symbol_registry: FixedArray,
        /// Agent-record-style registry of interned atoms: `[name, atom]` pairs.
        pub atom_registry: FixedArray,
        /// Initial map of `%Object.prototype%`: every fresh `{}` gets it
        /// (extendable, parent = object_prototype). Shared with `global_object`.
        pub object_initial_map: Map,
        /// Function object map
        /// slots[0] = shared CallableInfoObject, slots[1] = closure context.
        pub function_map: Map,
        /// Callable function objects without [[Construct]] (arrows, methods,
        /// getters and setters).
        pub non_constructor_function_map: Map,
        /// Constructible class functions whose ordinary [[Call]] path throws.
        pub class_constructor_map: Map,
        /// The `@@toPrimitive` well-known symbol
        pub to_primitive_symbol: Symbol,
        /// Inline-cache state sentinel (never user-visible): a feedback slot
        /// holding it permanently takes the slow path
        pub megamorphic_symbol: Symbol,
        pub number_dictionary_map: Map,
        pub name_dictionary_map: Map,
        /// Proxy maps (kind PROXY + capability bits copied from the target;
        /// 0 descriptors, null prototype — a proxy owns nothing directly).
        pub proxy_map: Map,
        pub proxy_callable_map: Map,
        pub proxy_constructor_map: Map,
        /// Pre-allocated single-code-unit Latin-1 strings `[0..256]` for fast string indexing.
        pub latin1_chars: FixedArray,
    } nested {
        pub strings: WellKnownStrings,
        pub ffi_types: FfiTypes,
    }
}

define_well_known_strings! {
    pub struct WellKnownStrings {
        empty => "",
        length => "length",
        index_get => "[]",
        index_set => "[]=",
        name => "name",
        message => "message",
        cause => "cause",
        prototype => "prototype",
        constructor => "constructor",
        callee => "callee",
        to_string => "toString",
        value_of => "valueOf",
        into_array => "intoArray",
        next => "next",
        value => "value",
        values => "values",
        default => "default",
        number => "number",
        string => "string",
        boolean => "boolean",
        object => "object",
        function => "function",
        symbol => "symbol",
        undefined => "undefined",
        error => "Error",
        null => "null",
        true_ => "true",
        false_ => "false",
        // property descriptor object fields (ES 6.2.6)
        get => "get",
        set => "set",
        writable => "writable",
        enumerable => "enumerable",
        configurable => "configurable",
        // proxy traps (ES 20.2) + Proxy.revocable surface
        has => "has",
        delete_property => "deleteProperty",
        own_keys => "ownKeys",
        get_own_property_descriptor => "getOwnPropertyDescriptor",
        define_property => "defineProperty",
        get_prototype_of => "getPrototypeOf",
        set_prototype_of => "setPrototypeOf",
        is_extensible => "isExtensible",
        prevent_extensions => "preventExtensions",
        apply => "apply",
        construct => "construct",
    }
}

fn alloc_map<'s, T: GcAlloc>(
    heap: &mut Heap,
    scope: &'s HandleScope<'_>,
    kind: MapKind,
) -> Handle<'s, Map> {
    let prototype = heap.known().null.get_handle(heap, scope).erase();
    heap.alloc_handle(scope, MapInit::for_type::<T>(kind, &[], prototype))
}

fn alloc_parent_map<'s>(
    heap: &mut Heap,
    scope: &'s HandleScope<'_>,
    kind: MapKind,
    parent: Handle<'_, Object>,
) -> Handle<'s, Map> {
    heap.alloc_handle(scope, MapInit::object(kind, &[], parent.erase()))
}

fn alloc_object<'s>(
    heap: &mut Heap,
    scope: &'s HandleScope<'_>,
    map: Handle<'_, Map>,
) -> Handle<'s, Object> {
    heap.alloc_handle(scope, ObjectInit::new(map))
}

fn alloc_symbol<'s>(
    heap: &mut Heap,
    scope: &'s HandleScope<'_>,
    description: &str,
) -> Handle<'s, Symbol> {
    let description = DenseString::from_utf8(heap, scope, description);
    heap.alloc_handle(
        scope,
        SymbolInit {
            description: Some(description),
        },
    )
}

impl WellKnown {
    pub fn bootstrap_basics(heap: &mut Heap) {
        let data = HandleData::new(Smi::new(0).into_value());
        let scope = unsafe { HandleScope::from_raw(NonNull::from(&data)) };
        let known = heap.known();

        let map_map = heap.alloc_handle(
            &scope,
            MapInit::for_type::<Map>(MapKind::NONE, &[], scope.handle(Smi::new(0).into_value())),
        );
        let m = map_map.get(heap);
        m.header.map.set_release(heap, m, m);
        known.map_map.init_value(m);

        let array_map = heap.alloc_handle(
            &scope,
            MapInit::for_type::<FixedArray>(
                MapKind::NONE,
                &[],
                scope.handle(Smi::new(0).into_value()),
            ),
        );
        known.array_map.init_value(array_map.get(heap));
        let weak_array_map = heap.alloc_handle(
            &scope,
            MapInit::for_type::<WeakFixedArray>(
                MapKind::NONE,
                &[],
                scope.handle(Smi::new(0).into_value()),
            ),
        );
        known.weak_array_map.init_value(weak_array_map.get(heap));
        let empty_fixed_array = heap.alloc_handle(&scope, FixedArrayInit::new(HandleSlice::EMPTY));
        known
            .empty_fixed_array
            .init_value(empty_fixed_array.get(heap));

        let the_hole_map = heap.alloc_handle(
            &scope,
            MapInit::object(
                MapKind::ODDBALL,
                &[],
                scope.handle(Smi::new(0).into_value()),
            ),
        );
        let the_hole = heap.alloc_handle(&scope, ObjectInit::new(the_hole_map));

        let null_map = heap.alloc_handle(
            &scope,
            MapInit::object(
                MapKind::ODDBALL,
                &[],
                scope.handle(Smi::new(0).into_value()),
            ),
        );
        let null = heap.alloc_handle(&scope, ObjectInit::new(null_map));

        known.the_hole.init_value(the_hole.get(heap));
        known.null.init_value(null.get(heap));
        known.null_map.init_value(null_map.get(heap));

        let am = array_map.get(heap);
        am.prototype.set_release(heap, am, null.get(heap).erase());
        let wam = weak_array_map.get(heap);
        wam.prototype.set_release(heap, wam, null.get(heap).erase());
        let hm = the_hole_map.get(heap);
        hm.prototype.set_release(heap, hm, null.get(heap).erase());
        let nm = null_map.get(heap);
        nm.prototype.set_release(heap, nm, null.get(heap).erase());

        let cell_map = alloc_map::<Cell>(heap, &scope, MapKind::NONE);
        let prototype_info_map = alloc_map::<PrototypeInfo>(heap, &scope, MapKind::NONE);
        known.cell_map.init_value(cell_map.get(heap));
        known
            .prototype_info_map
            .init_value(prototype_info_map.get(heap));
        let invalid_prototype_validity_cell = heap.alloc_handle(
            &scope,
            CellInit {
                value: MaybeWeakVal::CLEARED,
            },
        );
        known
            .invalid_prototype_validity_cell
            .init_value(invalid_prototype_validity_cell.get(heap));

        // builtin maps: every allocation init path looks these up, so they must
        // exist before any other object is created (incl. interned strings)
        let smi_map = alloc_map::<Object>(heap, &scope, MapKind::OBJECT);
        let float_map = alloc_map::<Float>(heap, &scope, MapKind::NONE);
        let foreign_library_map = alloc_map::<ForeignLibrary>(heap, &scope, MapKind::EXTENDABLE);
        known
            .foreign_library_map
            .init_value(foreign_library_map.get(heap));
        let c_function_map = alloc_map::<CValue>(
            heap,
            &scope,
            MapKind::OBJECT_SUBTYPE
                .union(MapKind::CALLABLE)
                .union(MapKind::CUSTOM_CALLABLE),
        );
        known.c_function_map.init_value(c_function_map.get(heap));
        let c_type_map = alloc_map::<TypeInfo>(heap, &scope, MapKind::NONE);
        known.c_type_map.init_value(c_type_map.get(heap));
        let c_value_map = alloc_map::<CValue>(heap, &scope, MapKind::OBJECT_SUBTYPE);
        known.c_value_map.init_value(c_value_map.get(heap));
        let thread_object_map = alloc_map::<ThreadObject>(
            heap,
            &scope,
            MapKind::OBJECT_SUBTYPE.union(MapKind::EXTENDABLE),
        );
        known
            .thread_object_map
            .init_value(thread_object_map.get(heap));
        let atomic_i64_map = alloc_map::<AtomicI64Object>(
            heap,
            &scope,
            MapKind::RECEIVER.with_elements(ElementsKind::None),
        );
        known.atomic_i64_map.init_value(atomic_i64_map.get(heap));
        let atomic_ref_map = alloc_map::<AtomicRefObject>(
            heap,
            &scope,
            MapKind::RECEIVER.with_elements(ElementsKind::None),
        );
        known.atomic_ref_map.init_value(atomic_ref_map.get(heap));
        let byte_array_map = alloc_map::<FixedByteArray>(heap, &scope, MapKind::NONE);
        let code_map = alloc_map::<Code>(heap, &scope, MapKind::NONE);
        let dense_latin1_string_map = alloc_map::<DenseString>(heap, &scope, MapKind::LATIN1);
        let dense_utf16_string_map = alloc_map::<DenseString>(heap, &scope, MapKind::NONE);
        let utf8_string_map = alloc_map::<Utf8String>(heap, &scope, MapKind::UTF8);
        let external_latin1_string_map = alloc_map::<ExternalString>(heap, &scope, MapKind::LATIN1);
        let external_utf16_string_map = alloc_map::<ExternalString>(heap, &scope, MapKind::NONE);
        let external_utf8_string_map = alloc_map::<ExternalString>(heap, &scope, MapKind::UTF8);
        let symbol_map = alloc_map::<Symbol>(heap, &scope, MapKind::NONE);
        let atom_map = alloc_map::<Atom>(heap, &scope, MapKind::NONE);
        let accessor_pair_map = alloc_map::<AccessorPair>(heap, &scope, MapKind::NONE);
        let accessor_info_map = alloc_map::<AccessorInfo>(heap, &scope, MapKind::NONE);
        let callable_map = alloc_map::<CallableInfoObject>(heap, &scope, MapKind::NONE);
        let handler_table_map = alloc_map::<HandlerTable>(heap, &scope, MapKind::NONE);
        let context_map = alloc_map::<ContextObject>(heap, &scope, MapKind::NONE);
        let scope_info_map = alloc_map::<ScopeInfo>(heap, &scope, MapKind::NONE);
        let script_context_table_map = alloc_map::<ScriptContextTable>(heap, &scope, MapKind::NONE);
        let name_index_table_map = alloc_map::<NameToIndexHashTable>(heap, &scope, MapKind::NONE);
        let feedback_vector_map = alloc_map::<FeedbackVector>(heap, &scope, MapKind::NONE);
        let data_handler_map = alloc_map::<DataHandler>(heap, &scope, MapKind::NONE);
        let number_dictionary_map = alloc_map::<NumberDictionary>(heap, &scope, MapKind::NONE);
        let name_dictionary_map = alloc_map::<NameDictionary>(heap, &scope, MapKind::NONE);

        let function_map = heap.alloc_handle(
            &scope,
            MapInit::object(
                // TODO: arrow/generator functions get a non-constructor map
                // once the compiler distinguishes them
                MapKind::OBJECT
                    .union(MapKind::CALLABLE)
                    .union(MapKind::CONSTRUCTOR)
                    .union(MapKind::EXTENDABLE),
                &[],
                null.erase(),
            )
            .with_internal_slots(2),
        );
        let non_constructor_function_map = heap.alloc_handle(
            &scope,
            MapInit::object(
                MapKind::OBJECT
                    .union(MapKind::CALLABLE)
                    .union(MapKind::EXTENDABLE),
                &[],
                null.erase(),
            )
            .with_internal_slots(2),
        );
        let class_constructor_map = heap.alloc_handle(
            &scope,
            MapInit::object(
                MapKind::OBJECT
                    .union(MapKind::CALLABLE)
                    .union(MapKind::CONSTRUCTOR)
                    .union(MapKind::EXTENDABLE)
                    .union(MapKind::CLASS_CONSTRUCTOR),
                &[],
                null.erase(),
            )
            // slots: [callable info, closure context, instance-field array]
            .with_internal_slots(3),
        );

        known.smi_map.init_value(smi_map.get(heap));
        known.float_map.init_value(float_map.get(heap));
        known.byte_array_map.init_value(byte_array_map.get(heap));
        known.code_map.init_value(code_map.get(heap));
        known
            .dense_latin1_string_map
            .init_value(dense_latin1_string_map.get(heap));
        known
            .dense_utf16_string_map
            .init_value(dense_utf16_string_map.get(heap));
        known.utf8_string_map.init_value(utf8_string_map.get(heap));
        known
            .external_latin1_string_map
            .init_value(external_latin1_string_map.get(heap));
        known
            .external_utf16_string_map
            .init_value(external_utf16_string_map.get(heap));
        known
            .external_utf8_string_map
            .init_value(external_utf8_string_map.get(heap));
        known.symbol_map.init_value(symbol_map.get(heap));
        known.atom_map.init_value(atom_map.get(heap));
        known
            .accessor_pair_map
            .init_value(accessor_pair_map.get(heap));
        known
            .accessor_info_map
            .init_value(accessor_info_map.get(heap));
        known.callable_map.init_value(callable_map.get(heap));
        known
            .handler_table_map
            .init_value(handler_table_map.get(heap));
        known.context_map.init_value(context_map.get(heap));
        known.scope_info_map.init_value(scope_info_map.get(heap));
        known
            .script_context_table_map
            .init_value(script_context_table_map.get(heap));
        known
            .name_index_table_map
            .init_value(name_index_table_map.get(heap));
        known
            .feedback_vector_map
            .init_value(feedback_vector_map.get(heap));
        known
            .data_handler_map
            .init_value(data_handler_map.get(heap));
        known
            .number_dictionary_map
            .init_value(number_dictionary_map.get(heap));
        known
            .name_dictionary_map
            .init_value(name_dictionary_map.get(heap));
        known.function_map.init_value(function_map.get(heap));
        known
            .non_constructor_function_map
            .init_value(non_constructor_function_map.get(heap));
        known
            .class_constructor_map
            .init_value(class_constructor_map.get(heap));
    }

    pub fn intern_strings(heap: &mut Heap, interner: &StringInterner) {
        let data = HandleData::new(heap.known().the_hole.get(heap).erase());
        let scope = unsafe { HandleScope::from_raw(NonNull::from(&data)) };
        heap.known().strings.intern_all(heap, interner, &scope);
    }

    pub fn bootstrap(heap: &mut Heap) {
        let known = heap.known();
        debug_assert!(
            known.the_hole.try_smi().is_none(),
            "bootstrap_basics must run before bootstrap_well_known"
        );

        let data = HandleData::new(known.the_hole.get(heap).erase());
        let scope = unsafe { HandleScope::from_raw(NonNull::from(&data)) };

        let object_prototype_map = alloc_map::<Object>(
            heap,
            &scope,
            MapKind::OBJECT
                .union(MapKind::EXTENDABLE)
                .union(MapKind::IMMUTABLE_PROTO),
        );
        let empty_slots = known.empty_fixed_array.get_handle(heap, &scope);
        let mut latin1_chars = Vec::with_capacity(256);
        for b in 0u8..=255u8 {
            let ch = DenseString::from_units(heap, &scope, &[b as u16]);
            latin1_chars.push(ch.erase());
        }
        let latin1_table = heap.alloc_handle(
            &scope,
            FixedArrayInit::new(scope.stage_handles(&latin1_chars)),
        );
        known.latin1_chars.init_value(latin1_table.get(heap));
        known
            .global_symbol_registry
            .init_value(empty_slots.get(heap));
        known.atom_registry.init_value(empty_slots.get(heap));
        let object_prototype = alloc_object(heap, &scope, object_prototype_map);
        let undefined_map = alloc_parent_map(heap, &scope, MapKind::ODDBALL, object_prototype);
        let boolean_map = alloc_parent_map(heap, &scope, MapKind::ODDBALL, object_prototype);
        let undefined = alloc_object(heap, &scope, undefined_map);
        let false_object = alloc_object(heap, &scope, boolean_map);
        let true_object = alloc_object(heap, &scope, boolean_map);
        known.undefined.init_value(undefined.get(heap));
        known.undefined_map.init_value(undefined_map.get(heap));
        known.false_object.init_value(false_object.get(heap));
        known.true_object.init_value(true_object.get(heap));
        known.boolean_map.init_value(boolean_map.get(heap));
        known
            .object_prototype
            .init_value(object_prototype.get(heap));

        let array_prototype_map = alloc_parent_map(
            heap,
            &scope,
            MapKind::ARRAY.union(MapKind::EXTENDABLE),
            object_prototype,
        );
        let array_prototype = alloc_object(heap, &scope, array_prototype_map);
        let length_name = known.strings.length.get_handle(heap, &scope);
        let array_length_info = heap
            // the front end fills in the native getter/setter once it has
            // registered its runtime table (`AccessorInfo::set_natives`)
            .alloc_handle(
                &scope,
                AccessorInfoInit {
                    getter: None,
                    setter: None,
                    data: None,
                },
            );
        let array_length_descriptor: [(Handle<'_, SlotName>, SlotFlags, Handle<'_, Dynamic>); 1] =
            [(
                length_name,
                SlotFlags::ACCESSOR.union(SlotFlags::WRITABLE),
                array_length_info.erase(),
            )];
        let js_array_map = heap.alloc_handle(
            &scope,
            MapInit::object(
                MapKind::ARRAY.union(MapKind::EXTENDABLE),
                &array_length_descriptor,
                array_prototype.erase(),
            ),
        );

        let error_prototype_map = alloc_parent_map(
            heap,
            &scope,
            MapKind::OBJECT.union(MapKind::EXTENDABLE),
            object_prototype,
        );
        let error_prototype = alloc_object(heap, &scope, error_prototype_map);
        let name_key = known.strings.name.get_handle(heap, &scope);
        let message_key = known.strings.message.get_handle(heap, &scope);
        let error_name = known.strings.error.get_handle(heap, &scope);
        let empty = known.strings.empty.get_handle(heap, &scope);
        for (key, value) in [(name_key, error_name.erase()), (message_key, empty.erase())] {
            assert!(
                Object::define_own_property_ordinary(
                    heap,
                    &scope,
                    error_prototype,
                    key,
                    PropertyDescriptor::method(value),
                ),
                "bootstrap: error prototype properties must be definable"
            );
        }

        let error_map = alloc_parent_map(
            heap,
            &scope,
            MapKind::OBJECT
                .union(MapKind::EXTENDABLE)
                .union(MapKind::ERROR),
            error_prototype,
        );

        let object_initial_map = alloc_parent_map(
            heap,
            &scope,
            MapKind::OBJECT.union(MapKind::EXTENDABLE),
            object_prototype,
        );
        let global_object = alloc_object(heap, &scope, object_initial_map);
        let script_names = heap.alloc_handle(&scope, NameToIndexHashTableInit { capacity: 16 });
        let script_context_table = heap.alloc_handle(
            &scope,
            ScriptContextTableInit {
                capacity: 0,
                names: script_names,
            },
        );

        known
            .to_primitive_symbol
            .init_value(alloc_symbol(heap, &scope, "Symbol.toPrimitive").get(heap));
        // IC state sentinel (never user-visible): a feedback slot holding it
        // permanently takes the slow path
        known
            .megamorphic_symbol
            .init_value(alloc_symbol(heap, &scope, "<megamorphic>").get(heap));

        let empty_scope_info = heap.alloc_handle(
            &scope,
            ScopeInfoInit {
                names: HandleSlice::EMPTY,
                infos: &[],
                flags: 0,
            },
        );
        let empty_context = heap.alloc_handle(
            &scope,
            ContextInit {
                outer: None,
                slots: empty_slots,
                scope_info: empty_scope_info,
            },
        );

        known.array_prototype.init_value(array_prototype.get(heap));
        known.error_map.init_value(error_map.get(heap));

        known.type_error_map.init_value(error_map.get(heap));
        known.reference_error_map.init_value(error_map.get(heap));
        known.range_error_map.init_value(error_map.get(heap));
        known.syntax_error_map.init_value(error_map.get(heap));
        known.eval_error_map.init_value(error_map.get(heap));
        known.uri_error_map.init_value(error_map.get(heap));
        known.number_wrapper_map.init_value(error_map.get(heap));
        known.boolean_wrapper_map.init_value(error_map.get(heap));
        known.string_wrapper_map.init_value(error_map.get(heap));
        known.symbol_wrapper_map.init_value(error_map.get(heap));
        known.bound_function_map.init_value(error_map.get(heap));
        known.bound_constructor_map.init_value(error_map.get(heap));
        known
            .symbol_prototype
            .init_value(object_prototype.get(heap));
        let holey_array_map = Transition::install(
            heap,
            &scope,
            js_array_map,
            Edit::Elements(ElementsKind::Holey),
        )
        .target;
        known.js_array_map.init_value(js_array_map.get(heap));
        known.holey_array_map.init_value(holey_array_map.get(heap));

        let proxy_map = alloc_map::<ProxyObject>(heap, &scope, MapKind::PROXY);
        let proxy_callable_map =
            alloc_map::<ProxyObject>(heap, &scope, MapKind::PROXY.union(MapKind::CALLABLE));
        let proxy_constructor_map = alloc_map::<ProxyObject>(
            heap,
            &scope,
            MapKind::PROXY
                .union(MapKind::CALLABLE)
                .union(MapKind::CONSTRUCTOR),
        );
        known.proxy_map.init_value(proxy_map.get(heap));
        known
            .proxy_callable_map
            .init_value(proxy_callable_map.get(heap));
        known
            .proxy_constructor_map
            .init_value(proxy_constructor_map.get(heap));

        known.empty_context.init_value(empty_context.get(heap));
        known
            .empty_scope_info
            .init_value(empty_scope_info.get(heap));
        known.global_object.init_value(global_object.get(heap));
        known
            .script_context_table
            .init_value(script_context_table.get(heap));
        known
            .object_initial_map
            .init_value(object_initial_map.get(heap));

        let null = known.null.get(heap);
        let empty_fixed_array = known.empty_fixed_array.get(heap);
        null.slots.set(heap, null, empty_fixed_array);
        null.elements.set(heap, null, empty_fixed_array.erase());
    }
}
