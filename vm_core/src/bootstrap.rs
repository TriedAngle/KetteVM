use crate::{
    AccessorInfo, AccessorInfoInit, AccessorPair, Atom, AtomicI64Object, AtomicRefObject,
    CallableInfoObject, Cell, CellInit, Code, ContextInit, ContextObject, DataHandler, DenseString,
    Dynamic, Edit, ElementsKind, ExternalString, FeedbackVector, FixedArray, FixedArrayInit,
    FixedByteArray, Float, GcAlloc, Handle, HandleScope, HandleSlice, HandlerTable, Heap, Map,
    MapInit, MapKind, MaybeWeakVal, NameDictionary, NameToIndexHashTable, NameToIndexHashTableInit,
    NumberDictionary, Object, ObjectInit, PropertyDescriptor, PrototypeInfo, ProxyObject, Ref,
    RefInit, ScopeInfo, ScopeInfoInit, ScriptContextTable, ScriptContextTableInit, SlotFlags,
    SlotName, Smi, StringInterner, Symbol, SymbolInit, ThreadObject, Transition, Tuple, TupleInit,
    Utf8String, WakePortObject, WeakFixedArray,
};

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
                // Safety: root tables are embedded in GC-visited VM/runtime state and initialized before reads.
                unsafe {
                    Self {
                        $($field: $crate::GcSlot::<$ty>::uninit(),)*
                        $($($nested: Default::default(),)*)?
                    }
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
                // Safety: string root tables are embedded in GC-visited VM/runtime state and interned before reads.
                unsafe {
                    Self {
                        $($field: $crate::GcSlot::<$crate::SlotName>::uninit(),)*
                    }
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
        /// Shared immutable empty backing for objects without slots.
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
        pub ref_map: Map,
        pub accessor_pair_map: Map,
        pub accessor_info_map: Map,
        pub callable_map: Map,
        pub handler_table_map: Map,
        pub context_map: Map,
        pub scope_info_map: Map,
        pub script_context_table_map: Map,
        pub name_index_table_map: Map,
        pub thread_object_map: Map,
        pub wake_port_map: Map,
        pub atomic_i64_map: Map,
        pub atomic_ref_map: Map,
        pub feedback_vector_map: Map,
        pub cell_map: Map,
        pub prototype_info_map: Map,
        pub data_handler_map: Map,
        pub invalid_prototype_validity_cell: Cell,
        pub empty_scope_info: ScopeInfo,
        // js primitives and object maps
        pub undefined: Object,
        pub undefined_map: Map,
        pub null: Object,
        pub null_map: Map,
        pub false_object: Object,
        pub true_object: Object,
        pub boolean_map: Map,
        pub js_array_map: Map,
        pub holey_array_map: Map,
        pub tuple_map: Map,
        pub tuple_shared_map: Map,
        pub empty_tuple: Tuple,
        pub error_map: Map,
        pub type_error_map: Map,
        pub reference_error_map: Map,
        pub range_error_map: Map,
        pub syntax_error_map: Map,
        pub eval_error_map: Map,
        pub uri_error_map: Map,
        /// Boxed primitive wrapper maps (`slots[0]` = primitive value).
        pub number_wrapper_map: Map,
        pub boolean_wrapper_map: Map,
        pub string_wrapper_map: Map,
        pub symbol_wrapper_map: Map,
        /// Bound-function maps (`slots` = `[target, boundThis, boundArgs]`).
        pub bound_function_map: Map,
        pub bound_constructor_map: Map,
        pub number_prototype: Object,
        pub boolean_prototype: Object,
        pub string_prototype: Object,
        pub symbol_prototype: Object,
        // prototypes
        pub object_prototype: Object,
        pub array_prototype: Object,
        /// `%Function.prototype%` (ES 19.2.3).
        pub function_prototype: Object,
        /// `%ThrowTypeError%` (ES 10.2.3).
        pub throw_type_error: Object,
        pub global_object: Object,
        pub script_context_table: ScriptContextTable,
        /// `[[GlobalSymbolRegistry]]`: `[key, symbol]` pairs.
        // TODO: use a dictionary/map
        pub global_symbol_registry: FixedArray,
        /// Interned atoms: `[name, atom]` pairs.
        pub atom_registry: FixedArray,
        pub object_initial_map: Map,
        /// Function map (`slots` = `[callable_info, closure_context]`).
        pub function_map: Map,
        pub non_constructor_function_map: Map,
        pub class_constructor_map: Map,
        pub to_primitive_symbol: Symbol,
        /// IC megamorphic sentinel (never user-visible).
        pub megamorphic_symbol: Ref,
        pub number_dictionary_map: Map,
        pub name_dictionary_map: Map,
        pub proxy_map: Map,
        pub proxy_callable_map: Map,
        pub proxy_constructor_map: Map,
        /// Pre-allocated single-char Latin-1 strings `[0..256]`.
        pub latin1_chars: FixedArray,
        /// Canonical threading and synchronization atoms.
        pub atom_yielded: Atom,
        pub atom_parked: Atom,
        pub atom_terminated: Atom,
        pub atom_busy: Atom,
        pub atom_down: Atom,
        pub atom_normal: Atom,
        pub atom_exception: Atom,
        pub atom_cancelled: Atom,
        pub atom_ok: Atom,
        pub atom_not_equal: Atom,
        pub atom_timed_out: Atom,
    } nested {
        pub strings: WellKnownStrings,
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
    pub fn bootstrap_basics(heap: &mut Heap, scope: &HandleScope<'_>) {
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
                MapKind::ODDBALL.union(MapKind::BY_REF),
                &[],
                scope.handle(Smi::new(0).into_value()),
            ),
        );
        let the_hole = heap.alloc_handle(&scope, ObjectInit::new(the_hole_map));

        let null_map = heap.alloc_handle(
            &scope,
            MapInit::object(
                MapKind::ODDBALL.union(MapKind::BY_REF),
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
        let float_map = alloc_map::<Float>(heap, &scope, MapKind::BY_REF);
        let thread_object_map = alloc_map::<ThreadObject>(
            heap,
            &scope,
            MapKind::OBJECT_SUBTYPE
                .union(MapKind::EXTENDABLE)
                .union(MapKind::BY_REF),
        );
        known
            .thread_object_map
            .init_value(thread_object_map.get(heap));
        let wake_port_map = alloc_map::<WakePortObject>(
            heap,
            &scope,
            MapKind::RECEIVER
                .with_elements(ElementsKind::None)
                .union(MapKind::BY_REF),
        );
        known.wake_port_map.init_value(wake_port_map.get(heap));
        let atomic_i64_map = alloc_map::<AtomicI64Object>(
            heap,
            &scope,
            MapKind::RECEIVER
                .with_elements(ElementsKind::None)
                .union(MapKind::BY_REF),
        );
        known.atomic_i64_map.init_value(atomic_i64_map.get(heap));
        let atomic_ref_map = alloc_map::<AtomicRefObject>(
            heap,
            &scope,
            MapKind::RECEIVER
                .with_elements(ElementsKind::None)
                .union(MapKind::BY_REF),
        );
        known.atomic_ref_map.init_value(atomic_ref_map.get(heap));
        let byte_array_map = alloc_map::<FixedByteArray>(heap, &scope, MapKind::NONE);
        let code_map = alloc_map::<Code>(heap, &scope, MapKind::NONE);
        let dense_latin1_string_map =
            alloc_map::<DenseString>(heap, &scope, MapKind::LATIN1.union(MapKind::BY_REF));
        let dense_utf16_string_map = alloc_map::<DenseString>(heap, &scope, MapKind::BY_REF);
        let utf8_string_map =
            alloc_map::<Utf8String>(heap, &scope, MapKind::UTF8.union(MapKind::BY_REF));
        let external_latin1_string_map = alloc_map::<ExternalString>(heap, &scope, MapKind::LATIN1);
        let external_utf16_string_map = alloc_map::<ExternalString>(heap, &scope, MapKind::NONE);
        let external_utf8_string_map = alloc_map::<ExternalString>(heap, &scope, MapKind::UTF8);
        let symbol_map = alloc_map::<Symbol>(heap, &scope, MapKind::BY_REF);
        let atom_map = alloc_map::<Atom>(heap, &scope, MapKind::BY_REF);
        let ref_map = alloc_map::<Ref>(heap, &scope, MapKind::BY_REF);
        let accessor_pair_map = alloc_map::<AccessorPair>(heap, &scope, MapKind::NONE);
        let accessor_info_map = alloc_map::<AccessorInfo>(heap, &scope, MapKind::NONE);
        let callable_map = alloc_map::<CallableInfoObject>(heap, &scope, MapKind::BY_REF);
        let handler_table_map = alloc_map::<HandlerTable>(heap, &scope, MapKind::BY_REF);
        let context_map = alloc_map::<ContextObject>(heap, &scope, MapKind::NONE);
        let scope_info_map = alloc_map::<ScopeInfo>(heap, &scope, MapKind::BY_REF);
        let script_context_table_map = alloc_map::<ScriptContextTable>(heap, &scope, MapKind::NONE);
        let name_index_table_map = alloc_map::<NameToIndexHashTable>(heap, &scope, MapKind::NONE);
        let feedback_vector_map = alloc_map::<FeedbackVector>(heap, &scope, MapKind::NONE);
        let data_handler_map = alloc_map::<DataHandler>(heap, &scope, MapKind::NONE);
        let number_dictionary_map = alloc_map::<NumberDictionary>(heap, &scope, MapKind::NONE);
        let name_dictionary_map = alloc_map::<NameDictionary>(heap, &scope, MapKind::NONE);
        let tuple_map = alloc_map::<Tuple>(heap, &scope, MapKind::NONE);
        let tuple_shared_map = alloc_map::<Tuple>(heap, &scope, MapKind::BY_REF);
        known.tuple_map.init_value(tuple_map.get(heap));
        known
            .tuple_shared_map
            .init_value(tuple_shared_map.get(heap));
        let empty_tuple = heap.alloc_handle(&scope, TupleInit::new(HandleSlice::EMPTY));
        known.empty_tuple.init_value(empty_tuple.get(heap));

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
        known.ref_map.init_value(ref_map.get(heap));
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

    pub fn intern_strings(heap: &mut Heap, interner: &StringInterner, scope: &HandleScope<'_>) {
        heap.known().strings.intern_all(heap, interner, scope);
    }

    pub fn bootstrap(heap: &mut Heap, scope: &HandleScope<'_>) {
        let known = heap.known();
        debug_assert!(
            known.the_hole.try_smi().is_none(),
            "bootstrap_basics must run before bootstrap_well_known"
        );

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
        let undefined_map = alloc_parent_map(
            heap,
            &scope,
            MapKind::ODDBALL.union(MapKind::BY_REF),
            object_prototype,
        );
        let boolean_map = alloc_parent_map(
            heap,
            &scope,
            MapKind::ODDBALL.union(MapKind::BY_REF),
            object_prototype,
        );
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
        known.megamorphic_symbol.init_value(heap.alloc(RefInit));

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

        // Intern threading/sync atoms single-threaded during bootstrap.
        let intern_atom = |heap: &mut Heap, text: &str| Atom::intern_str(heap, scope, text);
        let yielded = intern_atom(heap, "yielded");
        let parked = intern_atom(heap, "parked");
        let terminated = intern_atom(heap, "terminated");
        let busy = intern_atom(heap, "busy");
        let down = intern_atom(heap, "down");
        let normal = intern_atom(heap, "normal");
        let exception = intern_atom(heap, "exception");
        let cancelled = intern_atom(heap, "cancelled");
        let ok = intern_atom(heap, "ok");
        let not_equal = intern_atom(heap, "notEqual");
        let timed_out = intern_atom(heap, "timedOut");
        known.atom_yielded.init_value(yielded.get(heap));
        known.atom_parked.init_value(parked.get(heap));
        known.atom_terminated.init_value(terminated.get(heap));
        known.atom_busy.init_value(busy.get(heap));
        known.atom_down.init_value(down.get(heap));
        known.atom_normal.init_value(normal.get(heap));
        known.atom_exception.init_value(exception.get(heap));
        known.atom_cancelled.init_value(cancelled.get(heap));
        known.atom_ok.init_value(ok.get(heap));
        known.atom_not_equal.init_value(not_equal.get(heap));
        known.atom_timed_out.init_value(timed_out.get(heap));
    }
}
