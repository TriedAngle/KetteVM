use std::io::Write;

use vm_core::{
    Args, Atom, BaseObject, CallInfo, CallableInfoObject, Convert, DefineRequest, DenseString,
    Dynamic, EdgeVisitable, Edit, ElementsKind, Errors, Float, GetRequest, Handle, HandleScope,
    HandleSlice, Heap, HeapRef, Hit, HostCtx, Key, LanguageMode, Lookup, LookupMode, Map, MapInit,
    MapKind, NameToIndexHashTable, NameToIndexHashTableInit, NativeIndex, ObjectKind, ParentMode,
    PartialDescriptor, PropertyDescriptor, PropertyHit, PropertyLocation, Prototype, Runtime,
    RuntimeId, ScriptContextTable, ScriptContextTableInit, SetRequest, SetupError, SlotFlags, Smi,
    StoreSemantics, StringRef, Symbol, ThreadState, Transition, VM, Value, Visitor, VmError, bail,
    intrinsics::declare_globals, key_hash, request_shutdown, tools::KetteTools,
};

pub mod bitops;
pub mod byteops;
pub mod ops;
pub mod process;
pub mod range_ops;
pub mod textops;

/// The Kette runtime: its state is the runtime itself (one instance per VM).
#[derive(Default)]
pub struct KetteRuntime {
    /// Id of the native that installs the top-level declarations.
    pub declare_globals: NativeIndex,
    /// Id of the native that installs one accessor half.
    pub install_accessor: NativeIndex,
    /// Id of the native that shallow-clones an object.
    pub clone: NativeIndex,
    pub add_parent_uncached: NativeIndex,
    pub delete_property: NativeIndex,
    pub define_in_place: NativeIndex,
    pub define_in_place_from: NativeIndex,
    pub publish_flat_module: NativeIndex,
    pub realm: vm_core::Realm,
}

impl EdgeVisitable for KetteRuntime {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        self.realm.visit_edges(visitor);
    }
}

impl Runtime for KetteRuntime {
    const ID: RuntimeId = RuntimeId(2);

    fn realm(&self) -> Option<&vm_core::Realm> {
        Some(&self.realm)
    }

    fn setup(vm: &mut VM, state: &mut Self) -> Result<(), SetupError> {
        state.declare_globals = vm.register_native(declare_globals);
        state.install_accessor = vm.register_native(install_accessor);
        state.clone = vm.register_native(object_clone);
        let clone_with = vm.register_native(object_clone_with);
        state.add_parent_uncached = vm.register_native(object_add_parent_uncached);
        state.delete_property = vm.register_native(object_delete_property);
        state.define_in_place = vm.register_native(object_define_in_place);
        state.define_in_place_from = vm.register_native(object_define_in_place_from);
        state.publish_flat_module = vm.register_native(tools_publish_flat_module);
        let clone = state.clone;
        let print = vm.register_native(console_print);
        let write = vm.register_native(console_write);
        let is_type = vm.register_native(object_is_type);
        let is_plain = vm.register_native(object_is_plain);
        let is_indexable = vm.register_native(object_is_indexable);
        let is_callable = vm.register_native(object_is_callable);
        let set_indexable = vm.register_native(object_set_indexable);
        let get_property = vm.register_native(object_get_property);
        let set_property = vm.register_native(object_set_property);
        let key_hash = vm.register_native(object_key_hash);
        let add_parent = vm.register_native(object_add_parent);
        let add_parent_uncached = state.add_parent_uncached;
        let delete_property = state.delete_property;
        let define_in_place = state.define_in_place;
        let define_in_place_from = state.define_in_place_from;
        let publish_flat_module = state.publish_flat_module;
        let is_tail_callable = vm.register_native(is_tail_callable);
        let atom_to_string = vm.register_native(atom_to_string);
        let atom_from_existing_string = vm.register_native(atom_from_existing_string);
        let atom_is_atom = vm.register_native(atom_is_atom);
        let set_cwd = vm.register_native(os_set_cwd);
        let exit = vm.register_native(os_exit);
        let add = vm.register_native(ops::number_add);
        let sub = vm.register_native(ops::number_sub);
        let mul = vm.register_native(ops::number_mul);
        let div = vm.register_native(ops::number_div);
        let rem = vm.register_native(ops::number_rem);
        let lt = vm.register_native(ops::number_lt);
        let lte = vm.register_native(ops::number_lte);
        let gt = vm.register_native(ops::number_gt);
        let gte = vm.register_native(ops::number_gte);
        let band = vm.register_native(ops::number_band);
        let bor = vm.register_native(ops::number_bor);
        let bxor = vm.register_native(ops::number_bxor);
        let shl = vm.register_native(ops::number_shift_left);
        let shr = vm.register_native(ops::number_shift_right);
        let bnot = vm.register_native(ops::number_bnot);
        let sin = vm.register_native(ops::sin);
        let cos = vm.register_native(ops::cos);
        let tan = vm.register_native(ops::tan);
        let asin = vm.register_native(ops::asin);
        let acos = vm.register_native(ops::acos);
        let atan = vm.register_native(ops::atan);
        let atan2 = vm.register_native(ops::atan2);
        let num_floor = vm.register_native(ops::floor);
        let num_ceil = vm.register_native(ops::ceil);
        let num_round = vm.register_native(ops::round);
        let num_trunc = vm.register_native(ops::trunc);
        let num_abs = vm.register_native(ops::abs);
        let num_sqrt = vm.register_native(ops::sqrt);
        let num_log = vm.register_native(ops::log);
        let num_pow = vm.register_native(ops::pow);
        let num_min = vm.register_native(ops::min);
        let num_max = vm.register_native(ops::max);
        let string_add = vm.register_native(ops::string_add);
        let string_lt = vm.register_native(ops::string_lt);
        let string_lte = vm.register_native(ops::string_lte);
        let string_gt = vm.register_native(ops::string_gt);
        let string_gte = vm.register_native(ops::string_gte);
        let eq = vm.register_native(ops::any_eq);
        let ne = vm.register_native(ops::any_ne);
        let not = vm.register_native(ops::any_not);
        let bit_build = vm.register_native(bitops::bit_build);
        let bit_match = vm.register_native(bitops::bit_match);
        let bit_size = vm.register_native(bitops::bit_size);
        let byte_size = vm.register_native(bitops::byte_size);
        let is_binary = vm.register_native(bitops::is_binary);
        let bit_at = vm.register_native(bitops::bit_at);
        let bit_slice = vm.register_native(bitops::slice);
        let bit_copy = vm.register_native(bitops::copy);
        let bit_concat = vm.register_native(bitops::concat);
        let bit_xor = vm.register_native(bitops::xor);
        let bit_text = vm.register_native(bitops::to_string);
        let range_new = vm.register_native(range_ops::new);
        let range_inclusive = vm.register_native(range_ops::inclusive);
        let range_exclusive = vm.register_native(range_ops::exclusive);
        let range_iterator = vm.register_native(range_ops::iterator);
        let range_has_next = vm.register_native(range_ops::has_next);
        let range_next = vm.register_native(range_ops::next);
        let range_size = vm.register_native(range_ops::size);
        let range_is_empty = vm.register_native(range_ops::is_empty);
        let range_get = vm.register_native(range_ops::get);
        let range_contains = vm.register_native(range_ops::contains);
        let range_start = vm.register_native(range_ops::start);
        let range_end = vm.register_native(range_ops::end);
        let range_text = vm.register_native(range_ops::to_string);
        let byte_new = vm.register_native(byteops::new);
        let byte_from_text = vm.register_native(byteops::from_text);
        let byte_buffer_size = vm.register_native(byteops::size);
        let byte_get = vm.register_native(byteops::get);
        let byte_set = vm.register_native(byteops::set);
        let byte_slice = vm.register_native(byteops::slice);
        let byte_text = vm.register_native(byteops::text);
        let byte_copy_from = vm.register_native(byteops::copy_from);
        let byte_copy_within = vm.register_native(byteops::copy_within);
        let byte_write_text = vm.register_native(byteops::write_text);
        let byte_fill = vm.register_native(byteops::fill);
        let text_size = vm.register_native(textops::size);
        let text_byte_at = vm.register_native(textops::byte_at);
        let text_immutable_set = vm.register_native(textops::immutable_set);
        let text_scalar_count = vm.register_native(textops::scalar_count);
        let text_line_count = vm.register_native(textops::line_count);
        let text_bytes = vm.register_native(textops::bytes);
        let text_byte_slice = vm.register_native(textops::byte_slice);
        let text_scalar_at = vm.register_native(textops::scalar_at);
        let text_scalar_code_at = vm.register_native(textops::scalar_code_at);
        let text_unit_size = vm.register_native(textops::unit_size);
        let text_unit_at = vm.register_native(textops::unit_at);
        let text_unit_slice = vm.register_native(textops::unit_slice);
        let text_char_from_scalar = vm.register_native(textops::char_from_scalar);
        let kette_array_constructor = vm.register_native(array_constructor);
        let process = process::Process::capture();
        let mut thread = vm.attach();
        thread.handle_scope(|thread_vm, heap, thread_state, scope| {
            let shared_object_prototype = heap.known().object_prototype.get_handle(heap, &scope);
            let shared_array_prototype = heap.known().array_prototype.get_handle(heap, &scope);

            let object_prototype_map = realm_map(
                heap,
                &scope,
                MapKind::OBJECT.union(MapKind::EXTENDABLE),
                shared_object_prototype.erase(),
            );
            let object_prototype = realm_object(heap, &scope, object_prototype_map);
            let array_prototype_map = realm_map(
                heap,
                &scope,
                MapKind::ARRAY.union(MapKind::EXTENDABLE),
                shared_array_prototype.erase(),
            );
            let array_prototype = realm_object(heap, &scope, array_prototype_map);
            let object_initial_map = realm_map(
                heap,
                &scope,
                MapKind::OBJECT.union(MapKind::EXTENDABLE),
                object_prototype.erase(),
            );
            let callable_traits = realm_object(heap, &scope, object_initial_map);
            let callable_map = heap.allocate_handle::<Map>(
                MapInit {
                    kind: MapKind::OBJECT
                        .union(MapKind::CALLABLE)
                        .union(MapKind::EXTENDABLE),
                    value_slot_count: 2,
                    descriptors: &[],
                    prototype: callable_traits.erase(),
                },
                &scope,
            );

            let array_template = heap.known().js_array_map.get_handle(heap, &scope);
            let length_descriptor = array_template.get(heap).as_ref().descriptor(0);
            let length_name = scope.handle(length_descriptor.name(heap));
            let length_value = scope.handle(length_descriptor.value.get(heap));
            let length_descriptors = [(length_name, length_descriptor.flags(), length_value)];
            let array_map = heap.allocate_handle::<Map>(
                MapInit {
                    kind: MapKind::ARRAY.union(MapKind::EXTENDABLE),
                    value_slot_count: 0,
                    descriptors: &length_descriptors,
                    prototype: array_prototype.erase(),
                },
                &scope,
            );

            let holey_array_map =
                Transition::install(heap, &scope, array_map, Edit::Elements(ElementsKind::Holey))
                    .target;

            let global = realm_object(heap, &scope, object_initial_map);
            let names = heap.allocate_handle::<NameToIndexHashTable>(
                NameToIndexHashTableInit { capacity: 16 },
                &scope,
            );
            let script_context_table = heap.allocate_handle::<ScriptContextTable>(
                ScriptContextTableInit { capacity: 0, names },
                &scope,
            );

            let number_traits_map = realm_map(
                heap,
                &scope,
                MapKind::OBJECT.union(MapKind::EXTENDABLE),
                object_prototype.erase(),
            );
            let number_traits = realm_object(heap, &scope, number_traits_map);
            let integer_traits_map = realm_map(
                heap,
                &scope,
                MapKind::OBJECT.union(MapKind::EXTENDABLE),
                number_traits.erase(),
            );
            let integer_traits = realm_object(heap, &scope, integer_traits_map);
            let smi_traits_map = realm_map(
                heap,
                &scope,
                MapKind::OBJECT.union(MapKind::EXTENDABLE),
                integer_traits.erase(),
            );
            let smi_traits = realm_object(heap, &scope, smi_traits_map);
            let float_traits_map = realm_map(
                heap,
                &scope,
                MapKind::OBJECT.union(MapKind::EXTENDABLE),
                number_traits.erase(),
            );
            let float_traits = realm_object(heap, &scope, float_traits_map);
            let string_traits_map = realm_map(
                heap,
                &scope,
                MapKind::OBJECT.union(MapKind::EXTENDABLE),
                object_prototype.erase(),
            );
            let string_traits = realm_object(heap, &scope, string_traits_map);
            let bool_traits_map = realm_map(
                heap,
                &scope,
                MapKind::OBJECT.union(MapKind::EXTENDABLE),
                object_prototype.erase(),
            );
            let bool_traits = realm_object(heap, &scope, bool_traits_map);
            let smi_identity_map = realm_map(
                heap,
                &scope,
                MapKind::OBJECT.union(MapKind::EXTENDABLE),
                smi_traits.erase(),
            );
            let float_identity_map = realm_map(
                heap,
                &scope,
                MapKind::OBJECT.union(MapKind::EXTENDABLE),
                float_traits.erase(),
            );
            let string_identity_map = realm_map(
                heap,
                &scope,
                MapKind::OBJECT.union(MapKind::EXTENDABLE),
                string_traits.erase(),
            );
            let bool_identity_map = realm_map(
                heap,
                &scope,
                MapKind::OBJECT.union(MapKind::EXTENDABLE),
                bool_traits.erase(),
            );

            state.realm.global_object.init_value(global.get(heap));
            state
                .realm
                .object_prototype
                .init_value(object_prototype.get(heap));
            state
                .realm
                .array_prototype
                .init_value(array_prototype.get(heap));
            state
                .realm
                .callable_traits
                .init_value(callable_traits.get(heap));
            state.realm.callable_map.init_value(callable_map.get(heap));
            state
                .realm
                .object_initial_map
                .init_value(object_initial_map.get(heap));
            state.realm.array_map.init_value(array_map.get(heap));
            state
                .realm
                .holey_array_map
                .init_value(holey_array_map.get(heap));
            state
                .realm
                .script_context_table
                .init_value(script_context_table.get(heap));
            state.realm.smi_traits.init_value(smi_traits.get(heap));
            state
                .realm
                .integer_traits
                .init_value(integer_traits.get(heap));
            state.realm.float_traits.init_value(float_traits.get(heap));
            state
                .realm
                .number_traits
                .init_value(number_traits.get(heap));
            state
                .realm
                .string_traits
                .init_value(string_traits.get(heap));
            state.realm.bool_traits.init_value(bool_traits.get(heap));
            state
                .realm
                .smi_identity_map
                .init_value(smi_identity_map.get(heap));
            state
                .realm
                .float_identity_map
                .init_value(float_identity_map.get(heap));
            state
                .realm
                .string_identity_map
                .init_value(string_identity_map.get(heap));
            state
                .realm
                .bool_identity_map
                .init_value(bool_identity_map.get(heap));

            let module_map = realm_map(
                heap,
                &scope,
                MapKind::OBJECT.union(MapKind::EXTENDABLE),
                object_prototype.erase(),
            );
            let object_module = realm_object(heap, &scope, module_map);
            if let Some(shared) = shared_global_get(thread_vm, heap, thread_state, &scope, "Object")
            {
                for name in ["getOwnPropertyNames", "getPrototypeOf", "is"] {
                    if let Some(value) =
                        property_of(thread_vm, heap, thread_state, &scope, shared, name)
                    {
                        define_value(thread_vm, heap, &scope, object_module, name, value);
                    }
                }
            }
            define_value(
                thread_vm,
                heap,
                &scope,
                object_module,
                "prototype",
                object_prototype.erase(),
            );
            define_value(
                thread_vm,
                heap,
                &scope,
                object_module,
                "parent",
                object_prototype.erase(),
            );
            define_global(
                thread_vm,
                heap,
                &scope,
                global,
                "Object",
                object_module.erase(),
            );
            define_global(
                thread_vm,
                heap,
                &scope,
                global,
                "Callable",
                callable_traits.erase(),
            );

            let array_module = BaseObject::native_function_with_map(
                heap,
                &scope,
                kette_array_constructor,
                1,
                callable_map,
            );
            if let Some(shared) = shared_global_get(thread_vm, heap, thread_state, &scope, "Array")
                && let Some(is_array) =
                    property_of(thread_vm, heap, thread_state, &scope, shared, "isArray")
            {
                define_value(thread_vm, heap, &scope, array_module, "isArray", is_array);
            }
            define_value(
                thread_vm,
                heap,
                &scope,
                array_module,
                "prototype",
                array_prototype.erase(),
            );
            define_value(
                thread_vm,
                heap,
                &scope,
                array_module,
                "parent",
                array_prototype.erase(),
            );
            define_global(
                thread_vm,
                heap,
                &scope,
                global,
                "Array",
                array_module.erase(),
            );

            let string_module = realm_object(heap, &scope, module_map);
            define_value(
                thread_vm,
                heap,
                &scope,
                string_module,
                "prototype",
                string_traits.erase(),
            );
            define_value(
                thread_vm,
                heap,
                &scope,
                string_module,
                "parent",
                string_traits.erase(),
            );
            define_global(
                thread_vm,
                heap,
                &scope,
                global,
                "String",
                string_module.erase(),
            );

            let number_module = realm_object(heap, &scope, module_map);
            if let Some(shared) = shared_global_get(thread_vm, heap, thread_state, &scope, "Number")
                && let Some(from_string) =
                    property_of(thread_vm, heap, thread_state, &scope, shared, "fromString")
            {
                define_value(
                    thread_vm,
                    heap,
                    &scope,
                    number_module,
                    "fromString",
                    from_string,
                );
            }
            define_value(
                thread_vm,
                heap,
                &scope,
                number_module,
                "prototype",
                number_traits.erase(),
            );
            define_global(
                thread_vm,
                heap,
                &scope,
                global,
                "Number",
                number_module.erase(),
            );

            for name in ["Math", "JSON", "KetteTools"] {
                if let Some(value) = shared_global_get(thread_vm, heap, thread_state, &scope, name)
                {
                    define_global(thread_vm, heap, &scope, global, name, value);
                }
            }
            define_value(
                thread_vm,
                heap,
                &scope,
                global,
                "globalThis",
                global.erase(),
            );
            define_value(
                thread_vm,
                heap,
                &scope,
                global,
                "jsGlobal",
                heap.known().global_object.get_handle(heap, &scope).erase(),
            );
            define_value(
                thread_vm,
                heap,
                &scope,
                global,
                "undefined",
                heap.known().undefined.get_handle(heap, &scope).erase(),
            );

            define_value(
                thread_vm,
                heap,
                &scope,
                heap.known().global_object.get_handle(heap, &scope),
                "ketteGlobal",
                global.erase(),
            );

            let map = module_map;
            let console = scope.handle(heap.new_object(&scope, map, HandleSlice::EMPTY));
            BaseObject::install_method_with_map(
                thread_vm,
                heap,
                &scope,
                console,
                "print",
                print,
                0,
                Some(callable_map),
            );
            BaseObject::install_method_with_map(
                thread_vm,
                heap,
                &scope,
                console,
                "write",
                write,
                1,
                Some(callable_map),
            );
            let console_name = thread_vm.interner().intern_str(heap, &scope, "Console");
            let console_name = scope.handle(console_name.get(heap));
            BaseObject::install_method_with_map(
                thread_vm,
                heap,
                &scope,
                global,
                "print",
                print,
                0,
                Some(callable_map),
            );
            BaseObject::define_own_property_ordinary(
                heap,
                &scope,
                global,
                console_name.as_name(),
                PropertyDescriptor::data(console.erase()),
            );
            BaseObject::install_method_with_map(
                thread_vm,
                heap,
                &scope,
                object_prototype,
                "clone",
                clone,
                0,
                Some(callable_map),
            );
            BaseObject::install_method_with_map(
                thread_vm,
                heap,
                &scope,
                object_prototype,
                "cloneWith",
                clone_with,
                1,
                Some(callable_map),
            );

            // Operator protocol: primitives resolve through their realm
            // trait chain; ordinary objects use the Kette object prototype.
            for (name, index, length) in [("==", eq, 1), ("!=", ne, 1), ("!", not, 0)] {
                BaseObject::install_method_with_map(
                    thread_vm,
                    heap,
                    &scope,
                    object_prototype,
                    name,
                    index,
                    length,
                    Some(callable_map),
                );
            }
            for (name, index, length) in [
                ("+", add, 1),
                ("-", sub, 1),
                ("*", mul, 1),
                ("/", div, 1),
                ("%", rem, 1),
                ("<", lt, 1),
                ("<=", lte, 1),
                (">", gt, 1),
                (">=", gte, 1),
                ("&&&", band, 1),
                ("|||", bor, 1),
                ("^^^", bxor, 1),
                ("<<<", shl, 1),
                (">>>", shr, 1),
                ("~~~", bnot, 0),
            ] {
                BaseObject::install_method_with_map(
                    thread_vm,
                    heap,
                    &scope,
                    number_traits,
                    name,
                    index,
                    length,
                    Some(callable_map),
                );
            }
            BaseObject::install_method_with_map(
                thread_vm,
                heap,
                &scope,
                number_traits,
                "toChar",
                text_char_from_scalar,
                0,
                Some(callable_map),
            );
            for traits in [float_traits, number_traits] {
                for (name, index, length) in [
                    ("sin", sin, 0),
                    ("cos", cos, 0),
                    ("tan", tan, 0),
                    ("asin", asin, 0),
                    ("acos", acos, 0),
                    ("atan", atan, 0),
                    ("atan2", atan2, 1),
                    ("sqrt", num_sqrt, 0),
                    ("log", num_log, 0),
                    ("pow", num_pow, 1),
                    ("floor", num_floor, 0),
                    ("ceil", num_ceil, 0),
                    ("round", num_round, 0),
                    ("trunc", num_trunc, 0),
                    ("abs", num_abs, 0),
                    ("min", num_min, 1),
                    ("max", num_max, 1),
                ] {
                    BaseObject::install_method_with_map(
                        thread_vm,
                        heap,
                        &scope,
                        traits,
                        name,
                        index,
                        length,
                        Some(callable_map),
                    );
                }
            }
            for (name, index, length) in [
                ("+", string_add, 1),
                ("<", string_lt, 1),
                ("<=", string_lte, 1),
                (">", string_gt, 1),
                (">=", string_gte, 1),
            ] {
                BaseObject::install_method_with_map(
                    thread_vm,
                    heap,
                    &scope,
                    string_traits,
                    name,
                    index,
                    length,
                    Some(callable_map),
                );
            }
            // String operands coerce for arithmetic and bitwise operators.
            for (name, index, length) in [
                ("-", sub, 1),
                ("*", mul, 1),
                ("/", div, 1),
                ("%", rem, 1),
                ("&&&", band, 1),
                ("|||", bor, 1),
                ("^^^", bxor, 1),
                ("<<<", shl, 1),
                (">>>", shr, 1),
            ] {
                BaseObject::install_method_with_map(
                    thread_vm,
                    heap,
                    &scope,
                    string_traits,
                    name,
                    index,
                    length,
                    Some(callable_map),
                );
            }

            let bit_array_map = heap.known().bit_array_map.get_handle(heap, &scope);
            let proto_map = heap.allocate_handle::<Map>(
                MapInit {
                    kind: MapKind::OBJECT.union(MapKind::EXTENDABLE),
                    value_slot_count: 0,
                    descriptors: &[],
                    prototype: object_prototype.erase(),
                },
                &scope,
            );
            let bit_prototype =
                scope.handle(heap.new_object(&scope, proto_map, HandleSlice::EMPTY));
            bit_array_map.get(heap).prototype.set(
                heap,
                bit_array_map.get(heap),
                bit_prototype.get(heap).erase(),
            );
            for (name, index, length) in [
                ("bitSize", bit_size, 0),
                ("byteSize", byte_size, 0),
                ("isBinary", is_binary, 0),
                ("at", bit_at, 1),
                ("slice", bit_slice, 2),
                ("copy", bit_copy, 0),
                ("concat", bit_concat, 1),
                ("xor", bit_xor, 1),
                ("<>", bit_concat, 1),
                ("toString", bit_text, 0),
            ] {
                BaseObject::install_method_with_map(
                    thread_vm,
                    heap,
                    &scope,
                    bit_prototype,
                    name,
                    index,
                    length,
                    Some(callable_map),
                );
            }
            let bit_module = scope.handle(heap.new_object(&scope, proto_map, HandleSlice::EMPTY));
            BaseObject::install_method_with_map(
                thread_vm,
                heap,
                &scope,
                bit_module,
                "build",
                bit_build,
                1,
                Some(callable_map),
            );
            BaseObject::install_method_with_map(
                thread_vm,
                heap,
                &scope,
                bit_module,
                "match",
                bit_match,
                2,
                Some(callable_map),
            );
            let bit_array_name = thread_vm.interner().intern_str(heap, &scope, "BitArray");
            BaseObject::define_own_property_ordinary(
                heap,
                &scope,
                global,
                bit_array_name.as_name(),
                PropertyDescriptor::data(bit_module.erase()),
            );

            let range_map = heap.known().range_map.get_handle(heap, &scope);
            let range_proto_map = heap.allocate_handle::<Map>(
                MapInit {
                    kind: MapKind::OBJECT.union(MapKind::EXTENDABLE),
                    value_slot_count: 0,
                    descriptors: &[],
                    prototype: object_prototype.erase(),
                },
                &scope,
            );
            let range_prototype =
                scope.handle(heap.new_object(&scope, range_proto_map, HandleSlice::EMPTY));
            range_map.get(heap).prototype.set(
                heap,
                range_map.get(heap),
                range_prototype.get(heap).erase(),
            );
            for (name, index, length) in [
                ("iterator", range_iterator, 0),
                ("hasNext", range_has_next, 0),
                ("next", range_next, 0),
                ("size", range_size, 0),
                ("isEmpty", range_is_empty, 0),
                ("get", range_get, 1),
                ("[]", range_get, 1),
                ("contains", range_contains, 1),
                ("start", range_start, 0),
                ("end", range_end, 0),
                ("toString", range_text, 0),
            ] {
                BaseObject::install_method_with_map(
                    thread_vm,
                    heap,
                    &scope,
                    range_prototype,
                    name,
                    index,
                    length,
                    Some(callable_map),
                );
            }
            let range_module = scope.handle(heap.new_object(&scope, proto_map, HandleSlice::EMPTY));
            BaseObject::install_method_with_map(
                thread_vm,
                heap,
                &scope,
                range_module,
                "new",
                range_new,
                3,
                Some(callable_map),
            );
            BaseObject::install_method_with_map(
                thread_vm,
                heap,
                &scope,
                range_module,
                "inclusive",
                range_inclusive,
                2,
                Some(callable_map),
            );
            BaseObject::install_method_with_map(
                thread_vm,
                heap,
                &scope,
                range_module,
                "exclusive",
                range_exclusive,
                2,
                Some(callable_map),
            );
            let prototype_name = thread_vm.interner().intern_str(heap, &scope, "prototype");
            BaseObject::define_own_property_ordinary(
                heap,
                &scope,
                range_module,
                prototype_name.as_name(),
                PropertyDescriptor::data(range_prototype.erase()),
            );
            let parent_name = thread_vm.interner().intern_str(heap, &scope, "parent");
            BaseObject::define_own_property_ordinary(
                heap,
                &scope,
                range_module,
                parent_name.as_name(),
                PropertyDescriptor::data(range_prototype.erase()),
            );

            let range_name = thread_vm.interner().intern_str(heap, &scope, "Range");
            BaseObject::define_own_property_ordinary(
                heap,
                &scope,
                global,
                range_name.as_name(),
                PropertyDescriptor::data(range_module.erase()),
            );

            let byte_array_map = heap.known().byte_array_map.get_handle(heap, &scope);
            let byte_proto_map = heap.allocate_handle::<Map>(
                MapInit {
                    kind: MapKind::OBJECT.union(MapKind::EXTENDABLE),
                    value_slot_count: 0,
                    descriptors: &[],
                    prototype: object_prototype.erase(),
                },
                &scope,
            );
            let byte_prototype =
                scope.handle(heap.new_object(&scope, byte_proto_map, HandleSlice::EMPTY));
            byte_array_map.get(heap).prototype.set(
                heap,
                byte_array_map.get(heap),
                byte_prototype.get(heap).erase(),
            );
            for (name, index, length) in [
                ("[]", byte_get, 1),
                ("[]=", byte_set, 2),
                ("byteAt", byte_get, 1),
                ("slice", byte_slice, 2),
                ("text", byte_text, 2),
                ("copyFrom", byte_copy_from, 4),
                ("copyWithin", byte_copy_within, 3),
                ("writeText", byte_write_text, 2),
                ("fill", byte_fill, 3),
            ] {
                BaseObject::install_method_with_map(
                    thread_vm,
                    heap,
                    &scope,
                    byte_prototype,
                    name,
                    index,
                    length,
                    Some(callable_map),
                );
            }
            install_getter(
                thread_vm,
                heap,
                thread_state,
                &scope,
                scope.handle(byte_prototype.get(heap).erase()),
                "size",
                byte_buffer_size,
                callable_map,
            );
            install_getter(
                thread_vm,
                heap,
                thread_state,
                &scope,
                scope.handle(byte_prototype.get(heap).erase()),
                "length",
                byte_buffer_size,
                callable_map,
            );
            let byte_module =
                scope.handle(heap.new_object(&scope, byte_proto_map, HandleSlice::EMPTY));
            BaseObject::install_method_with_map(
                thread_vm,
                heap,
                &scope,
                byte_module,
                "new",
                byte_new,
                1,
                Some(callable_map),
            );
            BaseObject::install_method_with_map(
                thread_vm,
                heap,
                &scope,
                byte_module,
                "fromText",
                byte_from_text,
                1,
                Some(callable_map),
            );
            let byte_name = thread_vm.interner().intern_str(heap, &scope, "ByteArray");
            BaseObject::define_own_property_ordinary(
                heap,
                &scope,
                global,
                byte_name.as_name(),
                PropertyDescriptor::data(byte_module.erase()),
            );

            BaseObject::install_method_with_map(
                thread_vm,
                heap,
                &scope,
                string_traits,
                "[]=",
                text_immutable_set,
                2,
                Some(callable_map),
            );
            BaseObject::install_method_with_map(
                thread_vm,
                heap,
                &scope,
                string_traits,
                "unitAt",
                text_unit_at,
                1,
                Some(callable_map),
            );
            BaseObject::install_method_with_map(
                thread_vm,
                heap,
                &scope,
                string_traits,
                "unitSlice",
                text_unit_slice,
                2,
                Some(callable_map),
            );
            BaseObject::install_method_with_map(
                thread_vm,
                heap,
                &scope,
                string_traits,
                "byteAt",
                text_byte_at,
                1,
                Some(callable_map),
            );
            BaseObject::install_method_with_map(
                thread_vm,
                heap,
                &scope,
                string_traits,
                "byteSlice",
                text_byte_slice,
                2,
                Some(callable_map),
            );
            BaseObject::install_method_with_map(
                thread_vm,
                heap,
                &scope,
                string_traits,
                "bytes",
                text_bytes,
                0,
                Some(callable_map),
            );
            BaseObject::install_method_with_map(
                thread_vm,
                heap,
                &scope,
                string_traits,
                "scalarAt",
                text_scalar_at,
                1,
                Some(callable_map),
            );
            BaseObject::install_method_with_map(
                thread_vm,
                heap,
                &scope,
                string_traits,
                "scalarCodeAt",
                text_scalar_code_at,
                1,
                Some(callable_map),
            );
            BaseObject::install_method_with_map(
                thread_vm,
                heap,
                &scope,
                string_traits,
                "size",
                text_size,
                0,
                Some(callable_map),
            );
            for (name, index) in [
                ("scalarCount", text_scalar_count),
                ("lineCount", text_line_count),
            ] {
                install_getter(
                    thread_vm,
                    heap,
                    thread_state,
                    &scope,
                    scope.handle(string_traits.get(heap).erase()),
                    name,
                    index,
                    callable_map,
                );
            }
            install_getter(
                thread_vm,
                heap,
                thread_state,
                &scope,
                scope.handle(string_traits.get(heap).erase()),
                "unitSize",
                text_unit_size,
                callable_map,
            );
            let object_key = thread_vm.interner().intern_str(heap, &scope, "Object");
            let object_key = scope.handle(object_key.get(heap).erase());
            let object_ctor = BaseObject::get_property(
                thread_vm,
                heap,
                thread_state,
                GetRequest::new(global.erase(), object_key.erase()),
            );
            if let Ok(object_ctor) = object_ctor {
                let object_ctor = scope.handle(object_ctor);
                if let Some(object_ctor) = object_ctor.get(heap).as_base_object(heap) {
                    let object_ctor = scope.handle(object_ctor);
                    BaseObject::install_method_with_map(
                        thread_vm,
                        heap,
                        &scope,
                        object_ctor,
                        "isType",
                        is_type,
                        2,
                        Some(callable_map),
                    );
                    BaseObject::install_method_with_map(
                        thread_vm,
                        heap,
                        &scope,
                        object_ctor,
                        "isPlain",
                        is_plain,
                        1,
                        Some(callable_map),
                    );
                    BaseObject::install_method_with_map(
                        thread_vm,
                        heap,
                        &scope,
                        object_ctor,
                        "isIndexable",
                        is_indexable,
                        1,
                        Some(callable_map),
                    );
                    BaseObject::install_method_with_map(
                        thread_vm,
                        heap,
                        &scope,
                        object_ctor,
                        "isCallable",
                        is_callable,
                        1,
                        Some(callable_map),
                    );
                    BaseObject::install_method_with_map(
                        thread_vm,
                        heap,
                        &scope,
                        object_ctor,
                        "setIndexable",
                        set_indexable,
                        2,
                        Some(callable_map),
                    );
                    BaseObject::install_method_with_map(
                        thread_vm,
                        heap,
                        &scope,
                        object_ctor,
                        "getProperty",
                        get_property,
                        2,
                        Some(callable_map),
                    );
                    BaseObject::install_method_with_map(
                        thread_vm,
                        heap,
                        &scope,
                        object_ctor,
                        "setProperty",
                        set_property,
                        3,
                        Some(callable_map),
                    );
                    BaseObject::install_method_with_map(
                        thread_vm,
                        heap,
                        &scope,
                        object_ctor,
                        "keyHash",
                        key_hash,
                        1,
                        Some(callable_map),
                    );
                    BaseObject::install_method_with_map(
                        thread_vm,
                        heap,
                        &scope,
                        object_ctor,
                        "addParent",
                        add_parent,
                        3,
                        Some(callable_map),
                    );
                    BaseObject::install_method_with_map(
                        thread_vm,
                        heap,
                        &scope,
                        object_ctor,
                        "addParentUncached",
                        add_parent_uncached,
                        3,
                        Some(callable_map),
                    );
                    BaseObject::install_method_with_map(
                        thread_vm,
                        heap,
                        &scope,
                        object_ctor,
                        "deleteProperty",
                        delete_property,
                        2,
                        Some(callable_map),
                    );
                    BaseObject::install_method_with_map(
                        thread_vm,
                        heap,
                        &scope,
                        object_ctor,
                        "defineInPlace",
                        define_in_place,
                        2,
                        Some(callable_map),
                    );
                    BaseObject::install_method_with_map(
                        thread_vm,
                        heap,
                        &scope,
                        object_ctor,
                        "defineInPlaceFrom",
                        define_in_place_from,
                        2,
                        Some(callable_map),
                    );
                }
            }

            let tools_key = thread_vm.interner().intern_str(heap, &scope, "KetteTools");
            let tools_key = scope.handle(tools_key.get(heap).erase());
            let tools = BaseObject::get_property(
                thread_vm,
                heap,
                thread_state,
                GetRequest::new(global.erase(), tools_key),
            )
            .ok()
            .map(|t| scope.handle(t));
            if let Some(tools) = tools.and_then(|t| scope.cast::<BaseObject>(heap, t.get(heap))) {
                BaseObject::install_method_with_map(
                    thread_vm,
                    heap,
                    &scope,
                    tools,
                    "publishFlatModule",
                    publish_flat_module,
                    6,
                    Some(callable_map),
                );
                BaseObject::install_method_with_map(
                    thread_vm,
                    heap,
                    &scope,
                    tools,
                    "isTailCallable",
                    is_tail_callable,
                    1,
                    Some(callable_map),
                );
            }

            let atom_name = thread_vm.interner().intern_str(heap, &scope, "Atom");
            let atom_name = scope.handle(atom_name.get(heap).erase());
            let atom = scope.handle(heap.new_object(&scope, map, HandleSlice::EMPTY));
            BaseObject::install_method_with_map(
                thread_vm,
                heap,
                &scope,
                atom,
                "toString",
                atom_to_string,
                1,
                Some(callable_map),
            );
            BaseObject::install_method_with_map(
                thread_vm,
                heap,
                &scope,
                atom,
                "fromExistingString",
                atom_from_existing_string,
                1,
                Some(callable_map),
            );
            BaseObject::install_method_with_map(
                thread_vm,
                heap,
                &scope,
                atom,
                "isAtom",
                atom_is_atom,
                1,
                Some(callable_map),
            );
            BaseObject::define_own_property_ordinary(
                heap,
                &scope,
                global,
                scope.handle(atom_name.get(heap).as_name()),
                PropertyDescriptor::data(atom.erase()),
            );

            let none = heap.known().null.get_handle(heap, &scope).erase();
            BaseObject::install_data(
                thread_vm,
                heap,
                &scope,
                global,
                "None",
                none,
                SlotFlags::DATA,
            );

            // `os` exposes host process state; live POSIX calls live in
            // `std/sys.ktt` instead.
            let primitives = KetteTools::primitives(heap, thread_vm.interner(), &scope)
                .expect("KetteTools primitives are installed before the Kette runtime");
            let os = scope.handle(heap.new_object(&scope, map, HandleSlice::EMPTY));

            let mut argument_handles = Vec::with_capacity(process.arguments.len());
            for argument in &process.arguments {
                let argument = thread_vm.interner().intern_str(heap, &scope, argument);
                argument_handles.push(argument.erase());
            }
            let staged = scope.stage_handles(&argument_handles);
            let arguments = scope.handle(heap.new_array(&scope, staged));

            let script = match &process.script {
                Some(script) => thread_vm
                    .interner()
                    .intern_str(heap, &scope, script)
                    .erase(),
                None => heap.known().null.get_handle(heap, &scope).erase(),
            };
            let executable = match &process.executable {
                Some(executable) => thread_vm
                    .interner()
                    .intern_str(heap, &scope, executable)
                    .erase(),
                None => heap.known().null.get_handle(heap, &scope).erase(),
            };
            let cwd = match &process.cwd {
                Some(cwd) => thread_vm.interner().intern_str(heap, &scope, cwd).erase(),
                None => heap.known().null.get_handle(heap, &scope).erase(),
            };

            let env_map = heap.allocate_handle::<Map>(
                MapInit {
                    kind: MapKind::OBJECT.union(MapKind::EXTENDABLE),
                    value_slot_count: 0,
                    descriptors: &[],
                    prototype: object_prototype.erase(),
                },
                &scope,
            );
            let env = scope.handle(heap.new_object(&scope, env_map, HandleSlice::EMPTY));
            for (key, value) in &process.env {
                let value = thread_vm.interner().intern_str(heap, &scope, value);
                BaseObject::install_data(
                    thread_vm,
                    heap,
                    &scope,
                    env,
                    key,
                    value.erase(),
                    SlotFlags::DATA,
                );
            }

            for (name, value) in [
                ("arguments", arguments.erase()),
                ("script", script),
                ("executable", executable),
            ] {
                BaseObject::install_data(
                    thread_vm,
                    heap,
                    &scope,
                    env,
                    name,
                    value,
                    SlotFlags::DATA,
                );
            }

            let os_name = thread_vm
                .interner()
                .intern_str(heap, &scope, std::env::consts::OS)
                .erase();
            for (name, value) in [("name", os_name), ("cwd", cwd)] {
                BaseObject::install_data(thread_vm, heap, &scope, os, name, value, SlotFlags::DATA);
            }
            BaseObject::install_method_with_map(
                thread_vm,
                heap,
                &scope,
                os,
                "setCwd",
                set_cwd,
                1,
                Some(callable_map),
            );
            BaseObject::install_method_with_map(
                thread_vm,
                heap,
                &scope,
                os,
                "exit",
                exit,
                1,
                Some(callable_map),
            );

            BaseObject::install_data(
                thread_vm,
                heap,
                &scope,
                primitives,
                "env",
                env.erase(),
                SlotFlags::DATA,
            );
            BaseObject::install_data(
                thread_vm,
                heap,
                &scope,
                primitives,
                "os",
                os.erase(),
                SlotFlags::DATA,
            );

            Ok(())
        })
    }
}

fn shared_global_get<'s>(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    scope: &'s HandleScope<'_>,
    name: &str,
) -> Option<Handle<'s, Dynamic>> {
    let global = heap.known().global_object.get_handle(heap, scope).erase();
    let key = vm.interner().intern_str(heap, scope, name);
    let key = scope.handle(key.get(heap).erase());
    BaseObject::get_property(vm, heap, state, GetRequest::new(global, key))
        .ok()
        .map(|value| scope.handle(value))
}

fn property_of<'s>(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    scope: &'s HandleScope<'_>,
    object: Handle<'_, Dynamic>,
    name: &str,
) -> Option<Handle<'s, Dynamic>> {
    let key = vm.interner().intern_str(heap, scope, name);
    let key = scope.handle(key.get(heap).erase());
    BaseObject::get_property(vm, heap, state, GetRequest::new(object, key))
        .ok()
        .map(|value| scope.handle(value))
}

fn define_value(
    vm: &VM,
    heap: &mut Heap,
    scope: &HandleScope<'_>,
    object: Handle<'_, BaseObject>,
    name: &str,
    value: Handle<'_, Dynamic>,
) {
    BaseObject::install_data(vm, heap, scope, object, name, value, SlotFlags::METHOD);
}

fn define_global(
    vm: &VM,
    heap: &mut Heap,
    scope: &HandleScope<'_>,
    global: Handle<'_, BaseObject>,
    name: &str,
    value: Handle<'_, Dynamic>,
) {
    BaseObject::install_data(vm, heap, scope, global, name, value, SlotFlags::METHOD);
}

fn realm_map<'s>(
    heap: &mut Heap,
    scope: &'s HandleScope<'_>,
    kind: MapKind,
    prototype: Handle<'_, Dynamic>,
) -> Handle<'s, Map> {
    heap.allocate_handle::<Map>(
        MapInit {
            kind,
            value_slot_count: 0,
            descriptors: &[],
            prototype,
        },
        scope,
    )
}

fn realm_object<'s>(
    heap: &mut Heap,
    scope: &'s HandleScope<'_>,
    map: Handle<'_, Map>,
) -> Handle<'s, BaseObject> {
    scope.handle(heap.new_object(scope, map, HandleSlice::EMPTY))
}

/// `Array ( ...values )` for the Kette realm.

fn array_constructor<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let realm = ctx.realm();
    let HostCtx { heap, state, .. } = ctx;
    let Some(realm) = realm else {
        bail!(heap, state, VmError::InvalidOperandType);
    };
    state.handle_scope(|scope| {
        let single_len = if args.len() == 1 {
            let value = args.get(heap, 0);
            let number = if let Some(smi) = Smi::decode(value.raw()) {
                Some(smi.value() as f64)
            } else {
                value.get_as::<Float>(heap).map(|f| f.value)
            };
            match number {
                Some(number) => {
                    let len = Convert::number_to_uint32(number);
                    if len as f64 != number {
                        bail!(heap, state, VmError::IndexOutOfBounds);
                    }
                    Some(len as usize)
                }
                None => None,
            }
        } else {
            None
        };
        let array = match single_len {
            Some(len) => {
                let array = heap
                    .new_array_with_capacity_with_realm(&scope, len, Some(realm))
                    .as_handle(&scope);
                BaseObject::set_array_length(heap, &scope, &array, len);
                array
            }
            None => {
                let values: Vec<Value<'_>> = args.iter(heap).collect();
                let staged = scope.stage(&values);
                heap.new_array_with_realm(&scope, staged, Some(realm))
                    .as_handle(&scope)
            }
        };
        Ok(array.get(heap).erase())
    })
}

fn string_arg(heap: &Heap, args: Args, index: usize) -> Option<String> {
    StringRef::try_from(heap, args.get_handle(heap, index).get(heap))
        .map(|text| text.to_rust_string(heap))
}

/// `os.setCwd(path)` — changes the process directory and returns the new
/// path.
fn os_set_cwd<'a>(ctx: HostCtx<'a>, _call: CallInfo<'_>, args: Args) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let Some(path) = string_arg(heap, args, 0) else {
        bail!(heap, state, VmError::InvalidOperandType);
    };
    if let Err(error) = std::env::set_current_dir(&path) {
        let message = format!("cannot change directory to '{path}': {error}");
        return Err(Errors::throw_with(heap, state, VmError::OsError, &message));
    }
    let cwd = std::env::current_dir().unwrap_or_default();
    let cwd = cwd.to_string_lossy();
    Ok(state.handle_scope(|scope| {
        let cwd = vm.interner().intern_str(heap, &scope, &cwd);
        cwd.get(heap).erase()
    }))
}

/// `os.exit(code)` — stops the VM and records the process exit status.
fn os_exit<'a>(ctx: HostCtx<'a>, _call: CallInfo<'_>, args: Args) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let code = args.get(heap, 0).to_i64().unwrap_or(0) as i32;
    vm.set_exit_code(code);
    Err(request_shutdown(vm, heap, state))
}

fn object_clone<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    _args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    state.handle_scope(|scope| {
        let receiver = scope.handle(call.receiver.get(heap));
        let Some(clone) = BaseObject::clone_shallow(heap, &scope, receiver) else {
            bail!(heap, state, VmError::InvalidOperandType);
        };
        Ok(clone.get(heap).erase())
    })
}

/// `cloneWith ( fields )`
/// Shallow-clones an object and overlays validated own slots.
fn object_clone_with<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.handle_scope(|scope| {
        let receiver = scope.handle(call.receiver.get(heap));
        let fields = args.get_handle(heap, 0);
        let Some(clone) = BaseObject::clone_shallow(heap, &scope, receiver) else {
            bail!(heap, state, VmError::InvalidOperandType);
        };
        if fields.get(heap).is_nullish(heap) {
            return Ok(clone.get(heap).erase());
        }
        if fields.get(heap).as_object().is_none() {
            bail!(heap, state, VmError::InvalidOperandType);
        }
        let keys = BaseObject::own_property_keys(vm, heap, state, &scope, fields)?;
        for key in keys {
            let key = scope.handle(key.get(heap));
            if BaseObject::get_own_property(vm, heap, state, &scope, receiver.erase(), key.erase())?
                .is_none()
            {
                return Err(Errors::throw_with(
                    heap,
                    state,
                    VmError::InvalidOperandType,
                    "cloneWith: unknown slot",
                ));
            }
            let value =
                BaseObject::get_property(vm, heap, state, GetRequest::new(fields, key.erase()))?;
            let value = scope.handle(value);
            let applied = BaseObject::set_property(
                vm,
                heap,
                state,
                SetRequest {
                    start: clone.erase(),
                    receiver: clone.erase(),
                    key: key.erase(),
                    value: value.erase(),
                    semantics: StoreSemantics::Shadow,
                    contextual: false,
                    mode: LanguageMode::Strict,
                },
            )?;
            if let vm_core::SetApplied::Rejected = applied {
                return Err(Errors::throw_with(
                    heap,
                    state,
                    VmError::InvalidOperandType,
                    "cloneWith: slot is not writable",
                ));
            }
        }
        Ok(clone.get(heap).erase())
    })
}

/// `Object.keyHash(value)`: hash consistent with Kette `==`.
fn object_key_hash<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, .. } = ctx;
    let value = args.get(heap, 0);
    Ok(Smi::new(key_hash(heap, value) as i64).into_value())
}

/// `Object.isPlain(value)` — true for ordinary objects with the object parent.
fn object_is_plain<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        runtime,
        vm,
        heap,
        state,
    } = ctx;
    let value = args.get_handle(heap, 0);
    let object_prototype = runtime
        .realm()
        .map(|realm| realm.object_prototype.get(heap).raw());
    let plain = value.get(heap).as_object().is_some()
        && state.handle_scope(|scope| {
            let value = scope.handle(value.get(heap));
            match BaseObject::get_prototype_of(vm, heap, state, &scope, value) {
                Ok(proto) => object_prototype == Some(proto.get(heap).raw()),
                Err(_) => false,
            }
        });
    let known = heap.known();
    if plain {
        Ok(known.true_object.get(heap).erase())
    } else {
        Ok(known.false_object.get(heap).erase())
    }
}

/// `Object.isIndexable(value)` — whether `[]` owns index syntax for this value.
fn object_is_indexable<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, .. } = ctx;
    let value = args.get(heap, 0);
    let indexable = value
        .as_object()
        .is_some_and(|object| object.map(heap).is_indexable());
    let known = heap.known();
    if indexable {
        Ok(known.true_object.get(heap).erase())
    } else {
        Ok(known.false_object.get(heap).erase())
    }
}

/// `Object.isCallable(value)` — whether the value has a call target.
fn object_is_callable<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, .. } = ctx;
    let value = args.get(heap, 0);
    let callable = value.is_callable(heap)
        || value
            .as_object()
            .is_some_and(|object| object.map(heap).has_callable_parent());
    let known = heap.known();
    if callable {
        Ok(known.true_object.get(heap).erase())
    } else {
        Ok(known.false_object.get(heap).erase())
    }
}

/// `Object.setIndexable(value, enabled)` — mark a value as using `[]`/`[]=`.
fn object_set_indexable<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, .. } = ctx;
    let value = args.get(heap, 0);
    let enabled = args.get(heap, 1).is_truthy(heap);
    let changed = value.as_object().is_some_and(|object| {
        if enabled {
            object.map(heap).mark_flags(MapKind::INDEXABLE, heap);
        }
        object.map(heap).is_indexable()
    });
    let known = heap.known();
    if changed {
        Ok(known.true_object.get(heap).erase())
    } else {
        Ok(known.false_object.get(heap).erase())
    }
}

/// `Object.getProperty(object, name)` — data-property lookup, bypassing the
/// `[]` index protocol.
fn object_get_property<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let object = args.get_handle(ctx.heap, 0);
    let key = args.get_handle(ctx.heap, 1);
    ctx.handle_scope(|vm, heap, state, scope| {
        let object = scope.handle(object.get(heap));
        let key = scope.handle(BaseObject::to_property_key(vm, heap, state, key)?);
        Ok(BaseObject::get_data_property(
            heap,
            object.get(heap),
            key.get(heap).erase(),
        ))
    })
}

/// `Object.setProperty(object, name, value)` — ordinary property write,
/// bypassing the `[]=` index protocol.
fn object_set_property<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let object = args.get_handle(ctx.heap, 0);
    let raw_key = args.get_handle(ctx.heap, 1);
    let raw_value = args.get_handle(ctx.heap, 2);
    ctx.handle_scope(|vm, heap, state, scope| {
        let object = scope.handle(object.get(heap));
        let key = scope.handle(BaseObject::to_property_key(vm, heap, state, raw_key)?);
        let value = scope.handle(raw_value.get(heap));
        let applied = match BaseObject::set_property(
            vm,
            heap,
            state,
            SetRequest {
                start: object,
                receiver: object,
                key: key.erase(),
                value: value.erase(),
                semantics: StoreSemantics::Shadow,
                contextual: false,
                mode: LanguageMode::Strict,
            },
        ) {
            Ok(applied) => applied,
            Err(_) => return Err(Errors::throw(heap, state, VmError::InvalidOperandType)),
        };
        match applied {
            vm_core::SetApplied::Rejected => {
                Err(Errors::throw(heap, state, VmError::InvalidOperandType))
            }
            _ => Ok(value.get(heap)),
        }
    })
}

/// `Object.isType(object, type)` — map identity, the VM's notion of type.
fn object_is_type<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, .. } = ctx;
    let object = args.get(heap, 0);
    let ty = args.get(heap, 1);
    let same = match (object.as_object(), ty.as_object()) {
        (Some(object), Some(ty)) => object.map(heap).ptr_eq(ty.map(heap)),
        _ => false,
    };
    let known = heap.known();
    if same {
        Ok(known.true_object.get(heap).erase())
    } else {
        Ok(known.false_object.get(heap).erase())
    }
}

/// `Object.addParent(object, name, parent)` — append or replace one
/// Self-style parent on an existing object.
fn object_add_parent<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let target = args.get_handle(heap, 0);
    let raw_key = args.get_handle(heap, 1);
    let parent = args.get_handle(heap, 2);
    state.handle_scope(|scope| {
        let Some(target) = target.get(heap).as_base_object(heap) else {
            bail!(heap, state, VmError::InvalidOperandType);
        };
        let target = scope.handle(target);
        let key = BaseObject::to_property_key(vm, heap, state, raw_key)?;
        let key = scope.handle(key);
        BaseObject::add_parent(vm, heap, state, target, key, parent, ParentMode::Preserve)?;
        Ok(target.get(heap).erase())
    })
}

/// `Object.addParentUncached(object, name, parent)`
/// Replaces a parent without caching a prototype transition.
fn object_add_parent_uncached<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let target = args.get_handle(heap, 0);
    let raw_key = args.get_handle(heap, 1);
    let parent = args.get_handle(heap, 2);
    state.handle_scope(|scope| {
        let Some(target) = target.get(heap).as_base_object(heap) else {
            bail!(heap, state, VmError::InvalidOperandType);
        };
        let target = scope.handle(target);
        let key = BaseObject::to_property_key(vm, heap, state, raw_key)?;
        let key = scope.handle(key);
        BaseObject::add_parent(
            vm,
            heap,
            state,
            target,
            key,
            parent,
            ParentMode::PreserveUncached,
        )?;
        Ok(target.get(heap).erase())
    })
}

/// `Object.defineInPlace(object, template)`
/// Updates an ordinary object from `template` in place, recursively reusing
/// existing nested object identities and preserving unrelated properties.
fn object_define_in_place<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let old = args.get_handle(heap, 0);
    let new = args.get_handle(heap, 1);
    Ok(state.handle_scope(|scope| {
        let old = scope.handle(old.get(heap));
        let new = scope.handle(new.get(heap));
        let Some(old_object) = definable_object(heap, old.get(heap)) else {
            return heap.known().null.get(heap).erase();
        };
        let Some(new_object) = definable_object(heap, new.get(heap)) else {
            return heap.known().null.get(heap).erase();
        };
        let old_object = scope.handle(old_object);
        let new_object = scope.handle(new_object);
        let mut plan = TransitionPlan::new();
        let Some(canonical) = plan_define_in_place(
            vm,
            heap,
            state,
            &scope,
            old_object.erase(),
            new_object.erase(),
            &mut plan,
        ) else {
            return heap.known().null.get(heap).erase();
        };
        heap.exclusive(|heap| apply_plan(heap, &plan));
        canonical.get(heap)
    }))
}

struct TransitionPlan<'s> {
    objects: Vec<(Handle<'s, BaseObject>, Handle<'s, BaseObject>)>,
    infos: Vec<(
        Handle<'s, CallableInfoObject>,
        Handle<'s, CallableInfoObject>,
    )>,
    writes: Vec<(Handle<'s, BaseObject>, usize, Handle<'s, Dynamic>)>,
}

impl<'s> TransitionPlan<'s> {
    fn new() -> Self {
        Self {
            objects: Vec::new(),
            infos: Vec::new(),
            writes: Vec::new(),
        }
    }
}

/// `Object.defineInPlaceFrom(current, next)`
/// Plans in-place transitions for every value in `next` paired with the same
/// key in `current`, then applies the plan under one stop-the-world section.
fn object_define_in_place_from<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let current = args.get_handle(heap, 0);
    let next = args.get_handle(heap, 1);
    Ok(state.handle_scope(|scope| {
        let current = scope.handle(current.get(heap));
        let next = scope.handle(next.get(heap));
        let mut plan = TransitionPlan::new();
        if plan_from(vm, heap, state, &scope, current, next, &mut plan).is_none() {
            return heap.known().false_object.get(heap).erase();
        }
        heap.exclusive(|heap| apply_plan(heap, &plan));
        next.get(heap)
    }))
}

fn plan_from<'s>(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    scope: &'s HandleScope<'_>,
    current: Handle<'s, Dynamic>,
    next: Handle<'s, Dynamic>,
    plan: &mut TransitionPlan<'s>,
) -> Option<()> {
    let current_object = scope.handle(definable_object(heap, current.get(heap))?);
    let next_object = scope.handle(definable_object(heap, next.get(heap))?);
    let undefined = heap.known().undefined.get_handle(heap, scope).erase();
    for key in BaseObject::own_property_keys(vm, heap, state, scope, next_object.erase()).ok()? {
        let Some(new_property) =
            BaseObject::get_own_property_ordinary(heap, scope, next_object.erase(), key)
        else {
            continue;
        };
        let PropertyDescriptor::Data {
            value: new_value, ..
        } = new_property
        else {
            continue;
        };
        let old_value =
            match BaseObject::get_own_property_ordinary(heap, scope, current_object.erase(), key) {
                Some(PropertyDescriptor::Data {
                    value: old_value, ..
                }) => old_value,
                _ => undefined,
            };
        let canonical = plan_define_in_place(vm, heap, state, scope, old_value, new_value, plan)?;
        if canonical.get(heap).ptr_eq(new_value.get(heap)) {
            continue;
        }
        plan_write(heap, next_object, key, canonical, plan)?;
    }
    Some(())
}

fn plan_write<'s>(
    heap: &Heap,
    target: Handle<'s, BaseObject>,
    key: Handle<'s, Dynamic>,
    value: Handle<'s, Dynamic>,
    plan: &mut TransitionPlan<'s>,
) -> Option<()> {
    let Hit::Property(PropertyHit {
        location: PropertyLocation::MapSlot { offset, .. },
        ..
    }) = Lookup::find_value(
        heap,
        target.get(heap).erase(),
        key.get(heap),
        LookupMode::Own,
    )
    else {
        return None;
    };
    plan.writes.push((target, offset as usize, value));
    Some(())
}

/// `KetteTools.publishFlatModule(module, staging, entry, oldOwners, owners,
/// preserveExtras)`
fn tools_publish_flat_module<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let module = args.get_handle(heap, 0);
    let staging = args.get_handle(heap, 1);
    let entry = args.get_handle(heap, 2);
    let old_owners = args.get_handle(heap, 3);
    let owners = args.get_handle(heap, 4);
    let preserve_extras = args.get_handle(heap, 5);
    Ok(state.handle_scope(|scope| {
        let module = scope.handle(module.get(heap));
        let staging = scope.handle(staging.get(heap));
        let entry = scope.handle(entry.get(heap));
        let old_owners = scope.handle(old_owners.get(heap));
        let owners = scope.handle(owners.get(heap));

        let Some(module_object) = definable_object(heap, module.get(heap)) else {
            return heap.known().false_object.get(heap).erase();
        };
        let Some(staging_object) = definable_object(heap, staging.get(heap)) else {
            return heap.known().false_object.get(heap).erase();
        };
        let Some(entry_object) = definable_object(heap, entry.get(heap)) else {
            return heap.known().false_object.get(heap).erase();
        };
        if definable_object(heap, old_owners.get(heap)).is_none() {
            return heap.known().false_object.get(heap).erase();
        }
        let module_object = scope.handle(module_object);
        let staging_object = scope.handle(staging_object);
        let entry_object = scope.handle(entry_object);

        let Some(storage) = BaseObject::clone_shallow(heap, &scope, staging_object.erase()) else {
            return heap.known().false_object.get(heap).erase();
        };
        let prototype = module_object.get(heap).map(heap).prototype.get(heap);
        if !storage
            .get(heap)
            .map(heap)
            .prototype
            .get(heap)
            .ptr_eq(prototype)
        {
            let prototype = scope.handle(prototype);
            if BaseObject::set_prototype_ordinary(heap, &scope, storage, prototype).is_err() {
                return heap.known().false_object.get(heap).erase();
            }
        }

        let mut plan = TransitionPlan::new();
        plan.objects.push((module_object, storage));
        let undefined = heap.known().undefined.get_handle(heap, &scope).erase();
        let Some(keys) =
            BaseObject::own_property_keys(vm, heap, state, &scope, staging_object.erase()).ok()
        else {
            return heap.known().false_object.get(heap).erase();
        };
        for key in keys {
            let Some(new_property) =
                BaseObject::get_own_property_ordinary(heap, &scope, staging_object.erase(), key)
            else {
                continue;
            };
            let PropertyDescriptor::Data {
                value: new_value,
                writable,
                enumerable,
                configurable,
            } = new_property
            else {
                continue;
            };
            let old_value = match BaseObject::get_own_property_ordinary(
                heap,
                &scope,
                module_object.erase(),
                key,
            ) {
                Some(PropertyDescriptor::Data {
                    value: old_value, ..
                }) => old_value,
                _ => undefined,
            };
            let Some(canonical) =
                plan_define_in_place(vm, heap, state, &scope, old_value, new_value, &mut plan)
            else {
                return heap.known().false_object.get(heap).erase();
            };
            if canonical.get(heap).ptr_eq(new_value.get(heap)) {
                continue;
            }
            let desc = PartialDescriptor {
                value: Some(canonical),
                writable: Some(writable),
                enumerable: Some(enumerable),
                configurable: Some(configurable),
                ..PartialDescriptor::default()
            };
            if !matches!(
                BaseObject::define_own_property(
                    vm,
                    heap,
                    state,
                    &scope,
                    DefineRequest {
                        target: storage.erase(),
                        key,
                        descriptor: desc,
                    },
                ),
                Ok(true)
            ) {
                return heap.known().false_object.get(heap).erase();
            }
        }

        let preserve_extras = preserve_extras.get(heap).is_truthy(heap);
        let Some(module_keys) =
            BaseObject::own_property_keys(vm, heap, state, &scope, module_object.erase()).ok()
        else {
            return heap.known().false_object.get(heap).erase();
        };
        for key in module_keys {
            if BaseObject::get_own_property_ordinary(heap, &scope, staging_object.erase(), key)
                .is_some()
            {
                continue;
            }
            if key.get(heap).get_as::<Symbol>(heap).is_none()
                && key.get(heap).get_as::<Atom>(heap).is_none()
                && (!preserve_extras
                    || BaseObject::get_own_property_ordinary(heap, &scope, old_owners, key)
                        .is_some())
            {
                continue;
            }
            let Some(property) =
                BaseObject::get_own_property_ordinary(heap, &scope, module_object.erase(), key)
            else {
                continue;
            };
            if !matches!(
                BaseObject::define_own_property(
                    vm,
                    heap,
                    state,
                    &scope,
                    DefineRequest {
                        target: storage.erase(),
                        key,
                        descriptor: PartialDescriptor::from(&property),
                    },
                ),
                Ok(true)
            ) {
                return heap.known().false_object.get(heap).erase();
            }
        }

        let owners_name = vm.interner().intern_str(heap, &scope, "owners");
        let owners_name = scope.handle(owners_name.get(heap).erase());
        if plan_write(heap, entry_object, owners_name, owners, &mut plan).is_none() {
            return heap.known().false_object.get(heap).erase();
        }

        heap.exclusive(|heap| apply_plan(heap, &plan));
        module.get(heap)
    }))
}

fn apply_plan(heap: &Heap, plan: &TransitionPlan<'_>) {
    for (old_info, new_info) in &plan.infos {
        old_info
            .get(heap)
            .as_ref()
            .copy_from(heap, new_info.get(heap));
    }
    for (old, storage) in &plan.objects {
        let old_object = old.get(heap);
        let storage_object = storage.get(heap);
        let old_map = old_object.map(heap);
        let new_map = storage_object.map(heap);
        if !old_map.ptr_eq(new_map) {
            Prototype::invalidate(heap, old_map, MapKind::NONE);
        }
        old_object.header.set_map(heap, old_object, new_map);
        old_object
            .slots
            .set(heap, old_object, storage_object.slots(heap));
        old_object
            .elements
            .set(heap, old_object, storage_object.elements(heap));
        old_object
            .length
            .set_smi(Smi::new(storage_object.length() as i64));
    }
    for (target, offset, value) in &plan.writes {
        let target = target.get(heap);
        target
            .slot(heap, *offset)
            .set(heap, target, value.get(heap));
    }
}

fn plan_define_in_place<'s>(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    scope: &'s HandleScope<'_>,
    old: Handle<'s, Dynamic>,
    new: Handle<'s, Dynamic>,
    plan: &mut TransitionPlan<'s>,
) -> Option<Handle<'s, Dynamic>> {
    let Some(old_object) = definable_object(heap, old.get(heap)) else {
        return Some(new);
    };
    let Some(new_object) = definable_object(heap, new.get(heap)) else {
        return Some(new);
    };
    if old_object.ptr_eq(new_object) {
        return Some(old);
    }
    let old_object = scope.handle(old_object);
    let new_object = scope.handle(new_object);
    if plan
        .objects
        .iter()
        .any(|(seen, _)| seen.get(heap).ptr_eq(old_object.get(heap)))
    {
        return Some(old);
    }

    let storage = BaseObject::clone_shallow(heap, scope, new_object.erase())?;
    plan.objects.push((old_object, storage));

    let old_callable = old_object.get(heap).erase().is_callable(heap);
    let new_callable = new_object.get(heap).erase().is_callable(heap);
    if old_callable
        && new_callable
        && let (Some(old_info), Some(new_info)) = (
            old_object.get(heap).callable_info(heap),
            new_object.get(heap).callable_info(heap),
        )
    {
        let old_info = scope.handle(old_info);
        let new_info = scope.handle(new_info);
        if !old_info.get(heap).ptr_eq(new_info.get(heap))
            && !plan
                .infos
                .iter()
                .any(|(seen, _)| seen.get(heap).ptr_eq(old_info.get(heap)))
        {
            plan.infos.push((old_info, new_info));
        }
        storage
            .get(heap)
            .slot(heap, 0)
            .set(heap, storage.get(heap), old_info.get(heap).erase());
    }

    let keys = BaseObject::own_property_keys(vm, heap, state, scope, new_object.erase()).ok()?;
    for key in keys {
        let Some(new_property) =
            BaseObject::get_own_property_ordinary(heap, scope, new_object.erase(), key)
        else {
            continue;
        };
        if let PropertyDescriptor::Data {
            value: new_value,
            writable,
            enumerable,
            configurable,
        } = new_property
            && let Some(PropertyDescriptor::Data {
                value: old_value, ..
            }) = BaseObject::get_own_property_ordinary(heap, scope, old_object.erase(), key)
            && definable_object(heap, old_value.get(heap)).is_some()
            && definable_object(heap, new_value.get(heap)).is_some()
        {
            let canonical =
                plan_define_in_place(vm, heap, state, scope, old_value, new_value, plan)?;
            let desc = PartialDescriptor {
                value: Some(canonical),
                writable: Some(writable),
                enumerable: Some(enumerable),
                configurable: Some(configurable),
                ..PartialDescriptor::default()
            };
            if !BaseObject::define_own_property(
                vm,
                heap,
                state,
                scope,
                DefineRequest {
                    target: storage.erase(),
                    key,
                    descriptor: desc,
                },
            )
            .ok()?
            {
                return None;
            }
        }
    }

    let old_kind = old_object.get(heap).map(heap).kind().kind();
    let new_kind = new_object.get(heap).map(heap).kind().kind();
    let old_keys =
        BaseObject::own_property_keys(vm, heap, state, scope, old_object.erase()).ok()?;
    for key in old_keys {
        if BaseObject::get_own_property_ordinary(heap, scope, new_object.erase(), key).is_some() {
            continue;
        }
        if (old_kind == ObjectKind::Array || new_kind == ObjectKind::Array)
            && matches!(key.get(heap).classify_key(heap), Some(Key::Element(_)))
        {
            continue;
        }
        let Some(property) =
            BaseObject::get_own_property_ordinary(heap, scope, old_object.erase(), key)
        else {
            continue;
        };
        if !BaseObject::define_own_property(
            vm,
            heap,
            state,
            scope,
            DefineRequest {
                target: storage.erase(),
                key,
                descriptor: PartialDescriptor::from(&property),
            },
        )
        .ok()?
        {
            return None;
        }
    }
    Some(old)
}

/// JS receivers with the shared object layout; proxies and strings use
/// different Rust layouts and cannot be traversed as ordinary objects.
fn definable_object<'a>(heap: &'a Heap, value: Value<'a>) -> Option<HeapRef<'a, BaseObject>> {
    let object = value.as_base_object(heap)?;
    let kind = object.map(heap).kind().kind();
    matches!(kind, ObjectKind::Object | ObjectKind::Array).then_some(object)
}

/// `Object.deleteProperty(object, name)`
/// Ordinary `[[Delete]]`.
fn object_delete_property<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let target = args.get_handle(heap, 0);
    let raw_key = args.get_handle(heap, 1);
    state.handle_scope(|scope| {
        let target = scope.handle(target.get(heap));
        let key = BaseObject::to_property_key(vm, heap, state, raw_key)?;
        let key = scope.handle(key);
        let ok = BaseObject::delete_property(vm, heap, state, target.erase(), key.erase())?;
        let known = heap.known();
        Ok(if ok {
            known.true_object.get(heap).erase()
        } else {
            known.false_object.get(heap).erase()
        })
    })
}

fn install_getter<'s>(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    scope: &'s HandleScope<'_>,
    target: Handle<'s, Dynamic>,
    name: &str,
    index: NativeIndex,
    map: Handle<'_, Map>,
) {
    let getter = BaseObject::native_function_with_map(heap, scope, index, 0, map);
    let getter = scope.handle(getter.get(heap).erase());
    let undefined = heap.known().undefined.get_handle(heap, scope);
    let undefined = scope.handle(undefined.get(heap).erase());
    let key = vm.interner().intern_str(heap, scope, name);
    let key = scope.handle(key.get(heap).erase());
    let partial = PartialDescriptor {
        get: Some(getter),
        set: Some(undefined),
        enumerable: Some(true),
        configurable: Some(true),
        ..PartialDescriptor::default()
    };
    BaseObject::define_property_or_throw(
        vm,
        heap,
        state,
        scope,
        DefineRequest {
            target,
            key,
            descriptor: partial,
        },
    )
    .expect("install getter");
}

fn install_accessor<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let target = args.get_handle(heap, 0);
    let raw_key = args.get_handle(heap, 1);
    let closure = args.get_handle(heap, 2);
    let flags = args.get(heap, 3).to_i64().unwrap_or(0) as u32;
    state.handle_scope(|scope| {
        let key = BaseObject::to_property_key(vm, heap, state, raw_key)?;
        let key = scope.handle(key);
        if target.get(heap).is_primitive(heap) {
            bail!(heap, state, VmError::InvalidOperandType);
        }
        if !closure.get(heap).is_callable(heap) {
            bail!(heap, state, VmError::NotCallable);
        }
        let is_getter = flags & 1 != 0;
        let target = scope.handle(target.get(heap));
        let closure = scope.handle(closure.get(heap));
        let partial = PartialDescriptor {
            get: is_getter.then_some(closure),
            set: (!is_getter).then_some(closure),
            enumerable: Some(true),
            configurable: Some(true),
            ..PartialDescriptor::default()
        };
        BaseObject::define_property_or_throw(
            vm,
            heap,
            state,
            &scope,
            DefineRequest {
                target,
                key: key.erase(),
                descriptor: partial,
            },
        )?;
        Ok(closure.get(heap))
    })
}

fn atom_to_string<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    let value = args.get_handle(heap, 0).get(heap);
    if let Some(atom) = value.get_as::<Atom>(heap) {
        return Ok(atom.as_ref().name(heap).erase());
    }
    Err(Errors::throw_with(
        heap,
        state,
        VmError::InvalidOperandType,
        "Atom.toString expects an atom",
    ))
}

fn atom_from_existing_string<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    let value = args.get_handle(heap, 0).get(heap);
    let Some(string) = StringRef::try_from(heap, value) else {
        return Err(Errors::throw_with(
            heap,
            state,
            VmError::InvalidOperandType,
            "Atom.fromExistingString expects a string",
        ));
    };
    let text = string.to_rust_string(heap);
    let registry = heap.known().atom_registry.get(heap);
    for index in (0..registry.as_ref().len()).step_by(2) {
        let Some(name) = registry
            .as_ref()
            .at(heap, index)
            .get_as::<DenseString>(heap)
        else {
            continue;
        };
        if StringRef::try_from(heap, name.erase())
            .is_some_and(|name| name.to_rust_string(heap) == text)
        {
            return Ok(registry.as_ref().at(heap, index + 1));
        }
    }
    Ok(heap.known().null.get(heap).erase())
}

fn atom_is_atom<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, .. } = ctx;
    let value = args.get_handle(heap, 0).get(heap);
    if value.get_as::<Atom>(heap).is_some() {
        Ok(heap.known().true_object.get(heap).erase())
    } else {
        Ok(heap.known().false_object.get(heap).erase())
    }
}

fn is_tail_callable<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, .. } = ctx;
    let value = args.get_handle(heap, 0).get(heap);
    let tail = value
        .as_base_object(heap)
        .and_then(|object| object.callable_info(heap))
        .is_some_and(|info| info.tail_callable());
    if tail {
        Ok(heap.known().true_object.get(heap).erase())
    } else {
        Ok(heap.known().false_object.get(heap).erase())
    }
}

fn console_write<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    if args.is_empty() {
        return Ok(vm.known().undefined.get(heap).erase());
    }
    let v = args.get_handle(heap, 0);
    state.handle_scope(|scope| {
        let t = scope.handle(BaseObject::to_string(vm, heap, state, v)?);
        let text = t
            .get(heap)
            .get_as::<DenseString>(heap)
            .map(|s| s.to_rust_string(heap))
            .unwrap_or_default();
        print!("{text}");
        let _ = std::io::stdout().flush();
        Ok(vm.known().undefined.get(heap).erase())
    })
}

fn console_print<'a>(
    nctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = nctx;
    if args.is_empty() {
        println!();
        return Ok(vm.known().undefined.get(heap).erase());
    }
    let v = args.get_handle(heap, 0);
    state.handle_scope(|scope| {
        let t = scope.handle(BaseObject::to_string(vm, heap, state, v)?);
        let text = t
            .get(heap)
            .get_as::<DenseString>(heap)
            .map(|s| s.to_rust_string(heap))
            .unwrap_or_default();
        println!("{text}");
        Ok(vm.known().undefined.get(heap).erase())
    })
}
