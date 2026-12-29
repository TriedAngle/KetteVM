use std::io::Write;

use vm_core::{
    Args, Array, Atom, CallInfo, CallableInfoObject, Cloner, Convert, DefineRequest, DenseString,
    Dynamic, EdgeVisitable, Edit, ElementsKind, Errors, FixedArray, FixedArrayInit, Float,
    GetRequest, Handle, HandleScope, Hash, Heap, HeapRef, Hit, HoleArrayInit, HostCtx, Key,
    LanguageMode, Lookup, LookupMode, Map, MapInit, MapKind, NameToIndexHashTableInit, NativeIndex,
    Object, ObjectInit, ParentMode, PartialDescriptor, PropertyDescriptor, PropertyHit,
    PropertyLocation, Prototype, Realm, Ref, Runtime, RuntimeId, ScriptContextTableInit,
    SetApplied, SetRequest, SetupError, SlotFlags, Smi, StoreSemantics, StringData, StringRef,
    ThreadState, Transition, Tuple, VM, Value, Visitor, VmCore, VmError, bail, threading,
    tools::KetteTools,
};

pub mod array_ops;
pub mod bit_array;
pub mod bitops;
pub mod byteops;
pub mod conditions;
pub mod ops;
pub mod process;
pub mod range;
pub mod range_ops;
pub mod textops;

vm_core::define_roots! {
    pub struct KetteKnown {
        pub bit_array_map: Map,
        pub range_map: Map,
        pub restart_map: Map,
    }
}

/// The Kette runtime: its state is the runtime itself (one instance per VM).
#[derive(Default)]
pub struct KetteRuntime {
    pub builtins: kette_compiler::KetteBuiltins,
    /// Id of the native that shallow-clones an object.
    pub clone: NativeIndex,
    pub add_parent_uncached: NativeIndex,
    pub delete_property: NativeIndex,
    pub define_in_place: NativeIndex,
    pub define_in_place_from: NativeIndex,
    pub publish_flat_module: NativeIndex,
    pub realm: vm_core::Realm,
    pub known: KetteKnown,
}

impl EdgeVisitable for KetteRuntime {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        self.realm.visit_edges(visitor);
        self.known.visit_edges(visitor);
    }
}

impl Runtime for KetteRuntime {
    const ID: RuntimeId = RuntimeId(2);
    const LANGUAGE: Option<&'static str> = Some("kette");

    fn realm(&self) -> Option<&vm_core::Realm> {
        Some(&self.realm)
    }

    fn range_bounds(&self, heap: &Heap, value: Value<'_>) -> Option<(i64, i64, bool)> {
        value
            .cast::<range::Range>(heap)
            .map(|r| (r.start(), r.end(), r.inclusive()))
    }

    fn compile(
        &self,
        source: &str,
        mode: bytecode::SourceMode,
        source_info: bytecode::SourceInfo,
    ) -> Option<Result<bytecode::Program, bytecode::FrontendError>> {
        Some(kette_compiler::compile_kette(
            source,
            mode,
            source_info,
            self.builtins,
        ))
    }

    fn setup(vm: &mut VM, state: &mut Self) -> Result<(), SetupError> {
        state.builtins = kette_compiler::KetteBuiltins {
            declare_globals: vm.register_native(VmCore::declare_globals),
            install_accessor: vm.register_native(install_accessor),
            call_spread: vm.register_native(call_spread),
            unwind_handler: vm.register_leaf_native(conditions::unwind_handler),
            mailbox_wait: vm.register_leaf_native(threading::thread_mailbox_wait_deadline),
            mailbox_peek: vm.register_leaf_native(threading::thread_mailbox_peek),
            mailbox_take: vm.register_leaf_native(threading::thread_mailbox_take),
            mailbox_skip: vm.register_leaf_native(threading::thread_mailbox_skip),
            mailbox_reset: vm.register_leaf_native(threading::thread_mailbox_reset),
            mailbox_seek_ref: vm.register_leaf_native(threading::thread_mailbox_seek_ref),
            mailbox_deadline: vm.register_leaf_native(threading::thread_mailbox_deadline),
            make_tuple: vm.register_leaf_native(tuple_make),
        };
        let callable_apply_fn = vm.register_native(callable_apply);
        let cond_resume = vm.register_leaf_native(conditions::resume);
        let cond_abort = vm.register_leaf_native(conditions::abort);
        let cond_invoke_restart = vm.register_native(conditions::invoke_restart);
        let cond_find_restart = vm.register_native(conditions::find_restart);
        let cond_compute_restarts = vm.register_native(conditions::compute_restarts);
        let restart_name = vm.register_leaf_native(conditions::restart_name);
        let restart_report = vm.register_leaf_native(conditions::restart_report);
        let restart_invoke = vm.register_native(conditions::restart_invoke);
        let restart_to_string = vm.register_native(conditions::restart_to_string);
        state.clone = vm.register_native(object_clone);
        state.add_parent_uncached = vm.register_native(object_add_parent_uncached);
        state.delete_property = vm.register_native(object_delete_property);
        state.define_in_place = vm.register_native(object_define_in_place);
        state.define_in_place_from = vm.register_native(object_define_in_place_from);
        state.publish_flat_module = vm.register_native(tools_publish_flat_module);
        let clone = state.clone;
        let print = vm.register_native(console_print);
        let write = vm.register_native(console_write);
        let is_plain = vm.register_native(object_is_plain);
        let is_indexable = vm.register_native(object_is_indexable);
        let is_callable = vm.register_native(object_is_callable);
        let obj_eq = vm.register_leaf_native(object_eq);
        let obj_to_string = vm.register_native(object_to_string);
        let oddball_clone_fn = vm.register_leaf_native(oddball_clone);
        let set_indexable = vm.register_native(object_set_indexable);
        let object_shared_fn = vm.register_native(object_shared);
        let object_freeze_fn = vm.register_native(object_freeze);
        let object_is_frozen_fn = vm.register_leaf_native(object_is_frozen);
        let object_is_shared_fn = vm.register_leaf_native(object_is_shared);
        let array_shared_fn = vm.register_native(array_shared);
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
        let text_find = vm.register_native(textops::find);
        let text_includes = vm.register_native(textops::includes);
        let text_starts_with = vm.register_native(textops::starts_with);
        let text_ends_with = vm.register_native(textops::ends_with);
        let text_char_from_scalar = vm.register_native(textops::char_from_scalar);
        let kette_array_constructor = vm.register_native(array_constructor);
        let array_is_array = vm.register_leaf_native(array_ops::is_array);
        let array_push = vm.register_native(array_ops::push);
        let array_pop = vm.register_native(array_ops::pop);
        let array_shift = vm.register_native(array_ops::shift);
        let array_unshift = vm.register_native(array_ops::unshift);
        let array_slice = vm.register_native(array_ops::slice);
        let array_concat = vm.register_native(array_ops::concat);
        let array_fill = vm.register_native(array_ops::fill);
        let array_reverse = vm.register_native(array_ops::reverse);
        let array_join = vm.register_native(array_ops::join);
        let array_to_string = vm.register_native(array_ops::to_string);
        let array_includes = vm.register_native(array_ops::includes);
        let array_for_each = vm.register_native(array_ops::for_each);
        let array_sort = vm.register_native(array_ops::sort);
        let own_property_names = vm.register_native(object_own_property_names);
        let get_prototype_of = vm.register_native(object_get_prototype_of);
        let number_from_string_fn = vm.register_native(number_from_string);
        let error_to_string_fn = vm.register_native(error_to_string);
        let json_parse = vm.register_native(vm_std::json::parse_native);
        let json_stringify = vm.register_native(vm_std::json::stringify_native);
        let tools_methods = KetteTools::register_methods(vm);
        let tuple_len = vm.register_leaf_native(tuple_len);
        let tuple_get = vm.register_leaf_native(tuple_get);
        let tuple_immutable_set = vm.register_native(tuple_immutable_set);
        let tuple_to_array = vm.register_native(tuple_to_array);
        let tuple_to_string = vm.register_native(tuple_to_string);
        let tuple_is_tuple = vm.register_leaf_native(tuple_is_tuple);
        let tuple_from_array = vm.register_native(tuple_from_array);
        let process = process::Process::capture();
        let mut thread = vm.attach();
        thread.handle_scope(|thread_vm, heap, thread_state, scope| {
            let null = heap.known().null.get_handle(heap, &scope).erase();

            let object_prototype_map = realm_map(
                heap,
                &scope,
                MapKind::OBJECT.union(MapKind::EXTENDABLE),
                null,
            );
            let object_prototype = realm_object(heap, &scope, object_prototype_map);
            let clonable_traits_map = realm_map(
                heap,
                &scope,
                MapKind::OBJECT.union(MapKind::EXTENDABLE),
                object_prototype.erase(),
            );
            let clonable_traits = realm_object(heap, &scope, clonable_traits_map);
            let oddball_traits_map = realm_map(
                heap,
                &scope,
                MapKind::OBJECT.union(MapKind::EXTENDABLE),
                object_prototype.erase(),
            );
            let oddball_traits = realm_object(heap, &scope, oddball_traits_map);
            let array_prototype_map = realm_map(
                heap,
                &scope,
                MapKind::OBJECT.union(MapKind::EXTENDABLE),
                clonable_traits.erase(),
            );
            let array_prototype = realm_object(heap, &scope, array_prototype_map);
            let object_initial_map = realm_map(
                heap,
                &scope,
                MapKind::OBJECT.union(MapKind::EXTENDABLE),
                clonable_traits.erase(),
            );
            let shared_object_initial_map = realm_map(
                heap,
                &scope,
                MapKind::OBJECT
                    .union(MapKind::EXTENDABLE)
                    .union(MapKind::BY_REF),
                clonable_traits.erase(),
            );
            let callable_traits_map = realm_map(
                heap,
                &scope,
                MapKind::OBJECT.union(MapKind::EXTENDABLE),
                object_prototype.erase(),
            );
            let callable_traits = realm_object(heap, &scope, callable_traits_map);
            let callable_map = heap.alloc_handle(
                &scope,
                MapInit::object(
                    MapKind::OBJECT
                        .union(MapKind::CALLABLE)
                        .union(MapKind::EXTENDABLE),
                    &[],
                    callable_traits.erase(),
                )
                .with_internal_slots(2),
            );

            let length_name = heap.known().strings.length.get_handle(heap, &scope);
            let length_value = heap
                .known()
                .array_length_accessor
                .get_handle(heap, &scope)
                .erase();
            let length_descriptors = [(
                length_name,
                SlotFlags::ACCESSOR.union(SlotFlags::WRITABLE),
                length_value,
            )];
            let array_map = heap.alloc_handle(
                &scope,
                MapInit::object(
                    MapKind::ARRAY.union(MapKind::EXTENDABLE),
                    &length_descriptors,
                    array_prototype.erase(),
                ),
            );
            let shared_array_map = heap.alloc_handle(
                &scope,
                MapInit::object(
                    MapKind::ARRAY
                        .union(MapKind::EXTENDABLE)
                        .union(MapKind::BY_REF),
                    &length_descriptors,
                    array_prototype.erase(),
                ),
            );

            let holey_array_map =
                Transition::install(heap, &scope, array_map, Edit::Elements(ElementsKind::Holey))
                    .target;

            let global_map = realm_map(
                heap,
                &scope,
                MapKind::OBJECT.union(MapKind::EXTENDABLE),
                oddball_traits.erase(),
            );
            let global = realm_object(heap, &scope, global_map);
            let names = heap.alloc_handle(&scope, NameToIndexHashTableInit { capacity: 16 });
            let script_context_table =
                heap.alloc_handle(&scope, ScriptContextTableInit { capacity: 0, names });

            let number_traits_map = realm_map(
                heap,
                &scope,
                MapKind::OBJECT.union(MapKind::EXTENDABLE),
                oddball_traits.erase(),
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
                oddball_traits.erase(),
            );
            let string_traits = realm_object(heap, &scope, string_traits_map);
            let bool_traits_map = realm_map(
                heap,
                &scope,
                MapKind::OBJECT.union(MapKind::EXTENDABLE),
                oddball_traits.erase(),
            );
            let bool_traits = realm_object(heap, &scope, bool_traits_map);
            let null_traits_map = realm_map(
                heap,
                &scope,
                MapKind::OBJECT.union(MapKind::EXTENDABLE),
                oddball_traits.erase(),
            );
            let null_traits = realm_object(heap, &scope, null_traits_map);
            let undefined_traits_map = realm_map(
                heap,
                &scope,
                MapKind::OBJECT.union(MapKind::EXTENDABLE),
                null_traits.erase(),
            );
            let undefined_traits = realm_object(heap, &scope, undefined_traits_map);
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
            let null_identity_map = realm_map(
                heap,
                &scope,
                MapKind::OBJECT.union(MapKind::EXTENDABLE),
                null_traits.erase(),
            );
            let undefined_identity_map = realm_map(
                heap,
                &scope,
                MapKind::OBJECT.union(MapKind::EXTENDABLE),
                undefined_traits.erase(),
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
                .constructor_map
                .init_value(callable_map.get(heap));
            state
                .realm
                .class_constructor_map
                .init_value(callable_map.get(heap));
            state
                .realm
                .object_initial_map
                .init_value(object_initial_map.get(heap));
            state
                .realm
                .shared_object_initial_map
                .init_value(shared_object_initial_map.get(heap));
            state.realm.array_map.init_value(array_map.get(heap));
            state
                .realm
                .shared_array_map
                .init_value(shared_array_map.get(heap));
            state
                .realm
                .holey_array_map
                .init_value(holey_array_map.get(heap));
            state
                .realm
                .script_context_table
                .init_value(script_context_table.get(heap));

            let error_proto_map = realm_map(
                heap,
                &scope,
                MapKind::OBJECT.union(MapKind::EXTENDABLE),
                object_prototype.erase(),
            );
            let error_proto = realm_object(heap, &scope, error_proto_map);
            install_methods(
                thread_vm,
                heap,
                &scope,
                error_proto,
                callable_map,
                &[("toString", error_to_string_fn, 0)],
            );
            let error_names = [
                "Error",
                "EvalError",
                "RangeError",
                "ReferenceError",
                "SyntaxError",
                "TypeError",
                "URIError",
            ];
            let mut kette_error_maps = Vec::with_capacity(error_names.len());
            for err_name in error_names {
                let kind_proto_map = realm_map(
                    heap,
                    &scope,
                    MapKind::OBJECT.union(MapKind::EXTENDABLE),
                    error_proto.erase(),
                );
                let kind_proto = realm_object(heap, &scope, kind_proto_map);
                let name_str = thread_vm.interner().intern_str(heap, &scope, err_name);
                Object::install_data(
                    thread_vm,
                    heap,
                    &scope,
                    kind_proto,
                    "name",
                    name_str.erase(),
                    SlotFlags::METHOD,
                );
                let err_map = realm_map(
                    heap,
                    &scope,
                    MapKind::OBJECT.union(MapKind::EXTENDABLE),
                    kind_proto.erase(),
                );
                kette_error_maps.push(err_map.erase());
            }
            let error_maps = heap.alloc_handle(
                &scope,
                FixedArrayInit::new(scope.stage_handles(&kette_error_maps)),
            );
            state.realm.error_maps.init_value(error_maps.get(heap));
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
                .null_traits
                .init_value(null_traits.get(heap).erase());
            state
                .realm
                .undefined_traits
                .init_value(undefined_traits.get(heap).erase());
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
            state
                .realm
                .null_identity_map
                .init_value(null_identity_map.get(heap));
            state
                .realm
                .undefined_identity_map
                .init_value(undefined_identity_map.get(heap));

            let module_map = realm_map(
                heap,
                &scope,
                MapKind::OBJECT.union(MapKind::EXTENDABLE),
                oddball_traits.erase(),
            );
            install_methods(
                thread_vm,
                heap,
                &scope,
                object_prototype,
                callable_map,
                &[
                    ("getOwnPropertyNames", own_property_names, 1),
                    ("getPrototypeOf", get_prototype_of, 1),
                ],
            );
            define_value(
                thread_vm,
                heap,
                &scope,
                global,
                "Object",
                object_prototype.erase(),
            );
            define_value(
                thread_vm,
                heap,
                &scope,
                global,
                "Clonable",
                clonable_traits.erase(),
            );
            define_value(
                thread_vm,
                heap,
                &scope,
                global,
                "Oddball",
                oddball_traits.erase(),
            );
            install_methods(
                thread_vm,
                heap,
                &scope,
                callable_traits,
                callable_map,
                &[("apply", callable_apply_fn, 2)],
            );
            define_value(
                thread_vm,
                heap,
                &scope,
                global,
                "Callable",
                callable_traits.erase(),
            );

            let array_module = Object::native_function(
                thread_vm,
                heap,
                &scope,
                kette_array_constructor,
                1,
                None,
                callable_map,
            );
            install_methods(
                thread_vm,
                heap,
                &scope,
                array_module,
                callable_map,
                &[
                    ("isArray", array_is_array, 1),
                    ("shared", array_shared_fn, 1),
                ],
            );
            install_methods(
                thread_vm,
                heap,
                &scope,
                array_prototype,
                callable_map,
                &[
                    ("push", array_push, 1),
                    ("pop", array_pop, 0),
                    ("shift", array_shift, 0),
                    ("unshift", array_unshift, 1),
                    ("slice", array_slice, 2),
                    ("concat", array_concat, 1),
                    ("fill", array_fill, 1),
                    ("reverse", array_reverse, 0),
                    ("join", array_join, 1),
                    ("toString", array_to_string, 0),
                    ("includes", array_includes, 1),
                    ("forEach", array_for_each, 1),
                    ("sort", array_sort, 1),
                ],
            );
            define_value(
                thread_vm,
                heap,
                &scope,
                array_module,
                "parent",
                array_prototype.erase(),
            );
            define_value(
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
                "parent",
                string_traits.erase(),
            );
            define_value(
                thread_vm,
                heap,
                &scope,
                global,
                "String",
                string_module.erase(),
            );

            install_methods(
                thread_vm,
                heap,
                &scope,
                number_traits,
                callable_map,
                &[("fromString", number_from_string_fn, 1)],
            );
            for (name, traits) in [
                ("NumberTraits", number_traits),
                ("IntegerTraits", integer_traits),
                ("SmiTraits", smi_traits),
                ("FloatTraits", float_traits),
                ("NullTraits", null_traits),
                ("UndefinedTraits", undefined_traits),
            ] {
                define_value(thread_vm, heap, &scope, global, name, traits.erase());
            }

            let json = realm_object(heap, &scope, module_map);
            install_methods(
                thread_vm,
                heap,
                &scope,
                json,
                callable_map,
                &[("parse", json_parse, 2), ("stringify", json_stringify, 3)],
            );
            define_value(thread_vm, heap, &scope, global, "JSON", json.erase());

            define_value(
                thread_vm,
                heap,
                &scope,
                object_prototype,
                "globals",
                global.erase(),
            );
            if let Some(js_realm) = thread_vm.runtime_by_language("js").and_then(|r| r.realm()) {
                let js_global = js_realm.global_object.get_handle(heap, &scope);
                define_value(
                    thread_vm,
                    heap,
                    &scope,
                    global,
                    "JsGlobalThis",
                    js_global.erase(),
                );
                define_value(
                    thread_vm,
                    heap,
                    &scope,
                    js_global,
                    "ketteGlobal",
                    global.erase(),
                );
            }
            define_value(
                thread_vm,
                heap,
                &scope,
                global,
                "undefined",
                heap.known().undefined.get_handle(heap, &scope).erase(),
            );

            let map = module_map;
            let console = heap.alloc_handle(&scope, ObjectInit::new(map));
            install_methods(
                thread_vm,
                heap,
                &scope,
                console,
                callable_map,
                &[("print", print, 0), ("write", write, 1)],
            );
            let console_name = thread_vm.interner().intern_str(heap, &scope, "Console");
            let console_name = scope.handle(console_name.get(heap));
            install_methods(
                thread_vm,
                heap,
                &scope,
                global,
                callable_map,
                &[
                    ("print", print, 0),
                    ("resume", cond_resume, 1),
                    ("abort", cond_abort, 1),
                    ("invokeRestart", cond_invoke_restart, 1),
                    ("findRestart", cond_find_restart, 1),
                    ("computeRestarts", cond_compute_restarts, 0),
                ],
            );
            let restart_proto_map = realm_map(
                heap,
                &scope,
                MapKind::OBJECT.union(MapKind::EXTENDABLE),
                object_prototype.erase(),
            );
            let restart_proto = heap.alloc_handle(&scope, ObjectInit::new(restart_proto_map));
            install_methods(
                thread_vm,
                heap,
                &scope,
                restart_proto,
                callable_map,
                &[
                    ("invoke", restart_invoke, 0),
                    ("toString", restart_to_string, 0),
                ],
            );
            let undef = heap.known().undefined.get_handle(heap, &scope).erase();
            for (prop, getter_id) in [("name", restart_name), ("report", restart_report)] {
                let key = thread_vm.interner().intern_str(heap, &scope, prop);
                let getter = Object::native_function(
                    thread_vm,
                    heap,
                    &scope,
                    getter_id,
                    0,
                    Some(prop),
                    callable_map,
                );
                Object::define_own_property_ordinary(
                    heap,
                    &scope,
                    restart_proto,
                    key.as_name(),
                    PropertyDescriptor::Accessor {
                        get: getter.erase(),
                        set: undef,
                        enumerable: true,
                        configurable: true,
                    },
                );
            }
            let restart_map = heap.alloc_handle(
                &scope,
                MapInit::for_type::<conditions::RestartObject>(
                    MapKind::NONE,
                    &[],
                    restart_proto.erase(),
                ),
            );
            state.known.restart_map.init_value(restart_map.get(heap));
            define_value(
                thread_vm,
                heap,
                &scope,
                global,
                "Restart",
                restart_proto.erase(),
            );
            Object::define_own_property_ordinary(
                heap,
                &scope,
                global,
                console_name.as_name(),
                PropertyDescriptor::data(console.erase()),
            );

            // Operator protocol: primitives resolve through their realm
            // trait chain; ordinary objects inherit Clonable -> Object.
            install_methods(
                thread_vm,
                heap,
                &scope,
                object_prototype,
                callable_map,
                &[
                    ("toString", obj_to_string, 0),
                    ("eq", obj_eq, 1),
                    ("==", eq, 1),
                    ("!=", ne, 1),
                    ("!", not, 0),
                ],
            );
            install_methods(
                thread_vm,
                heap,
                &scope,
                clonable_traits,
                callable_map,
                &[("clone", clone, 1)],
            );
            install_methods(
                thread_vm,
                heap,
                &scope,
                oddball_traits,
                callable_map,
                &[("clone", oddball_clone_fn, 0)],
            );
            install_methods(
                thread_vm,
                heap,
                &scope,
                number_traits,
                callable_map,
                &[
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
                    ("toChar", text_char_from_scalar, 0),
                ],
            );
            install_methods(
                thread_vm,
                heap,
                &scope,
                number_traits,
                callable_map,
                &[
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
                ],
            );
            // String operands coerce for arithmetic and bitwise operators.
            install_methods(
                thread_vm,
                heap,
                &scope,
                string_traits,
                callable_map,
                &[
                    ("+", string_add, 1),
                    ("<", string_lt, 1),
                    ("<=", string_lte, 1),
                    (">", string_gt, 1),
                    (">=", string_gte, 1),
                    ("-", sub, 1),
                    ("*", mul, 1),
                    ("/", div, 1),
                    ("%", rem, 1),
                    ("&&&", band, 1),
                    ("|||", bor, 1),
                    ("^^^", bxor, 1),
                    ("<<<", shl, 1),
                    (">>>", shr, 1),
                ],
            );

            let proto_map = heap.alloc_handle(
                &scope,
                MapInit::object(
                    MapKind::OBJECT.union(MapKind::EXTENDABLE),
                    &[],
                    object_prototype.erase(),
                ),
            );
            let bit_prototype = heap.alloc_handle(&scope, ObjectInit::new(proto_map));
            let bit_array_map = heap.alloc_handle(
                &scope,
                MapInit::for_shared_type::<bit_array::BitArray>(
                    MapKind::NONE,
                    &[],
                    bit_prototype.erase(),
                ),
            );
            state
                .known
                .bit_array_map
                .init_value(bit_array_map.get(heap));
            install_methods(
                thread_vm,
                heap,
                &scope,
                bit_prototype,
                callable_map,
                &[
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
                ],
            );
            let bit_module = heap.alloc_handle(&scope, ObjectInit::new(module_map));
            install_methods(
                thread_vm,
                heap,
                &scope,
                bit_module,
                callable_map,
                &[("build", bit_build, 1), ("match", bit_match, 2)],
            );
            define_value(
                thread_vm,
                heap,
                &scope,
                bit_module,
                "parent",
                bit_prototype.erase(),
            );
            let bit_array_name = thread_vm.interner().intern_str(heap, &scope, "BitArray");
            Object::define_own_property_ordinary(
                heap,
                &scope,
                global,
                bit_array_name.as_name(),
                PropertyDescriptor::data(bit_module.erase()),
            );

            let oddball_proto_map = heap.alloc_handle(
                &scope,
                MapInit::object(
                    MapKind::OBJECT.union(MapKind::EXTENDABLE),
                    &[],
                    oddball_traits.erase(),
                ),
            );
            let tuple_prototype = heap.alloc_handle(&scope, ObjectInit::new(oddball_proto_map));
            install_methods(
                thread_vm,
                heap,
                &scope,
                tuple_prototype,
                callable_map,
                &[
                    ("[]", tuple_get, 1),
                    ("[]=", tuple_immutable_set, 2),
                    ("at", tuple_get, 1),
                    ("toArray", tuple_to_array, 0),
                    ("toString", tuple_to_string, 0),
                ],
            );
            for name in ["length", "size"] {
                install_getter(
                    thread_vm,
                    heap,
                    thread_state,
                    &scope,
                    scope.handle(tuple_prototype.get(heap).erase()),
                    name,
                    tuple_len,
                    callable_map,
                );
            }
            for map in [
                heap.known().atom_map.get(heap),
                heap.known().ref_map.get(heap),
            ] {
                map.set_prototype(heap, oddball_traits.get(heap).erase());
            }
            for tuple_map in [
                heap.known().tuple_map.get_handle(heap, &scope),
                heap.known().tuple_shared_map.get_handle(heap, &scope),
            ] {
                let m = tuple_map.get(heap);
                m.set_prototype(heap, tuple_prototype.get(heap).erase());
                m.mark_flags(MapKind::INDEXABLE, heap);
            }
            let tuple_module = heap.alloc_handle(&scope, ObjectInit::new(module_map));
            install_methods(
                thread_vm,
                heap,
                &scope,
                tuple_module,
                callable_map,
                &[
                    ("isTuple", tuple_is_tuple, 1),
                    ("fromArray", tuple_from_array, 1),
                ],
            );
            define_value(
                thread_vm,
                heap,
                &scope,
                tuple_module,
                "parent",
                tuple_prototype.erase(),
            );
            define_value(
                thread_vm,
                heap,
                &scope,
                global,
                "Tuple",
                tuple_module.erase(),
            );

            let range_proto_map = heap.alloc_handle(
                &scope,
                MapInit::object(
                    MapKind::OBJECT.union(MapKind::EXTENDABLE),
                    &[],
                    object_prototype.erase(),
                ),
            );
            let range_prototype = heap.alloc_handle(&scope, ObjectInit::new(range_proto_map));
            let range_map = heap.alloc_handle(
                &scope,
                MapInit::for_type::<range::Range>(MapKind::NONE, &[], range_prototype.erase()),
            );
            state.known.range_map.init_value(range_map.get(heap));
            install_methods(
                thread_vm,
                heap,
                &scope,
                range_prototype,
                callable_map,
                &[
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
                ],
            );
            let range_module = heap.alloc_handle(&scope, ObjectInit::new(module_map));
            install_methods(
                thread_vm,
                heap,
                &scope,
                range_module,
                callable_map,
                &[
                    ("new", range_new, 3),
                    ("inclusive", range_inclusive, 2),
                    ("exclusive", range_exclusive, 2),
                ],
            );
            define_value(
                thread_vm,
                heap,
                &scope,
                range_module,
                "parent",
                range_prototype.erase(),
            );

            let range_name = thread_vm.interner().intern_str(heap, &scope, "Range");
            Object::define_own_property_ordinary(
                heap,
                &scope,
                global,
                range_name.as_name(),
                PropertyDescriptor::data(range_module.erase()),
            );

            let byte_array_map = heap.known().byte_array_map.get_handle(heap, &scope);
            let byte_proto_map = heap.alloc_handle(
                &scope,
                MapInit::object(
                    MapKind::OBJECT.union(MapKind::EXTENDABLE),
                    &[],
                    object_prototype.erase(),
                ),
            );
            let byte_prototype = heap.alloc_handle(&scope, ObjectInit::new(byte_proto_map));
            byte_array_map
                .get(heap)
                .set_prototype(heap, byte_prototype.get(heap).erase());
            install_methods(
                thread_vm,
                heap,
                &scope,
                byte_prototype,
                callable_map,
                &[
                    ("[]", byte_get, 1),
                    ("[]=", byte_set, 2),
                    ("byteAt", byte_get, 1),
                    ("slice", byte_slice, 2),
                    ("text", byte_text, 2),
                    ("copyFrom", byte_copy_from, 4),
                    ("copyWithin", byte_copy_within, 3),
                    ("writeText", byte_write_text, 2),
                    ("fill", byte_fill, 3),
                ],
            );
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
            let byte_module = heap.alloc_handle(&scope, ObjectInit::new(module_map));
            install_methods(
                thread_vm,
                heap,
                &scope,
                byte_module,
                callable_map,
                &[("new", byte_new, 1), ("fromText", byte_from_text, 1)],
            );
            define_value(
                thread_vm,
                heap,
                &scope,
                byte_module,
                "parent",
                byte_prototype.erase(),
            );
            let byte_name = thread_vm.interner().intern_str(heap, &scope, "ByteArray");
            Object::define_own_property_ordinary(
                heap,
                &scope,
                global,
                byte_name.as_name(),
                PropertyDescriptor::data(byte_module.erase()),
            );

            install_methods(
                thread_vm,
                heap,
                &scope,
                string_traits,
                callable_map,
                &[
                    ("[]=", text_immutable_set, 2),
                    ("unitAt", text_unit_at, 1),
                    ("unitSlice", text_unit_slice, 2),
                    ("byteAt", text_byte_at, 1),
                    ("byteSlice", text_byte_slice, 2),
                    ("bytes", text_bytes, 0),
                    ("scalarAt", text_scalar_at, 1),
                    ("scalarCodeAt", text_scalar_code_at, 1),
                    ("size", text_size, 0),
                    ("find?", text_find, 2),
                    ("includes", text_includes, 2),
                    ("startsWith", text_starts_with, 2),
                    ("endsWith", text_ends_with, 2),
                ],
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
            install_methods(
                thread_vm,
                heap,
                &scope,
                object_prototype,
                callable_map,
                &[
                    ("isPlain", is_plain, 1),
                    ("isIndexable", is_indexable, 1),
                    ("isCallable", is_callable, 1),
                    ("setIndexable", set_indexable, 2),
                    ("getProperty", get_property, 2),
                    ("setProperty", set_property, 3),
                    ("keyHash", key_hash, 1),
                    ("addParent", add_parent, 3),
                    ("addParentUncached", add_parent_uncached, 3),
                    ("deleteProperty", delete_property, 2),
                    ("defineInPlace", define_in_place, 2),
                    ("defineInPlaceFrom", define_in_place_from, 2),
                    ("shared", object_shared_fn, 1),
                    ("freeze", object_freeze_fn, 1),
                    ("isFrozen", object_is_frozen_fn, 1),
                    ("isShared", object_is_shared_fn, 1),
                ],
            );

            let primitives = KetteTools::primitives(heap, &scope);
            let tools = realm_object(heap, &scope, module_map);
            install_methods(
                thread_vm,
                heap,
                &scope,
                tools,
                callable_map,
                &tools_methods,
            );
            install_methods(
                thread_vm,
                heap,
                &scope,
                tools,
                callable_map,
                &[
                    ("publishFlatModule", publish_flat_module, 6),
                    ("isTailCallable", is_tail_callable, 1),
                ],
            );
            Object::install_data(
                thread_vm,
                heap,
                &scope,
                tools,
                "primitives",
                primitives.erase(),
                SlotFlags::DATA,
            );
            define_value(thread_vm, heap, &scope, global, "KetteTools", tools.erase());

            // Re-root Kette-owned VM primitives onto Kette traits so none chain into JS.
            if let Some(proto) = heap
                .known()
                .native_function_map
                .get(heap)
                .prototype
                .get(heap)
                .cast::<Object>(heap)
            {
                proto
                    .map(heap)
                    .set_prototype(heap, callable_traits.get(heap).erase());
            }
            for map_root in [
                heap.known().thread_object_map.get(heap),
                heap.known().wake_port_map.get(heap),
                heap.known().atomic_i64_map.get(heap),
                heap.known().atomic_ref_map.get(heap),
            ] {
                if let Some(proto) = map_root.prototype.get(heap).cast::<Object>(heap) {
                    proto
                        .map(heap)
                        .set_prototype(heap, oddball_traits.get(heap).erase());
                }
            }
            primitives
                .get(heap)
                .map(heap)
                .set_prototype(heap, oddball_traits.get(heap).erase());
            for sub_name in ["atomic", "poller", "jit", "ffi"] {
                let key = thread_vm.interner().intern_str(heap, &scope, sub_name);
                if let Some(sub) = Object::get_data_property(
                    heap,
                    primitives.get(heap).erase(),
                    key.get(heap).erase(),
                )
                .cast::<Object>(heap)
                {
                    let sub = scope.handle(sub);
                    sub.get(heap)
                        .map(heap)
                        .set_prototype(heap, oddball_traits.get(heap).erase());
                    if sub_name == "ffi" {
                        for proto_name in ["bufferParent", "typeParent", "libraryParent"] {
                            let pkey = thread_vm.interner().intern_str(heap, &scope, proto_name);
                            if let Some(proto) = Object::get_data_property(
                                heap,
                                sub.get(heap).erase(),
                                pkey.get(heap).erase(),
                            )
                            .cast::<Object>(heap)
                            {
                                proto
                                    .map(heap)
                                    .set_prototype(heap, object_prototype.get(heap).erase());
                            }
                        }
                    }
                }
            }

            let atom_name = thread_vm.interner().intern_str(heap, &scope, "Atom");
            let atom_name = scope.handle(atom_name.get(heap).erase());
            let atom = heap.alloc_handle(&scope, ObjectInit::new(map));
            install_methods(
                thread_vm,
                heap,
                &scope,
                atom,
                callable_map,
                &[
                    ("toString", atom_to_string, 1),
                    ("fromExistingString", atom_from_existing_string, 1),
                    ("isAtom", atom_is_atom, 1),
                ],
            );
            Object::define_own_property_ordinary(
                heap,
                &scope,
                global,
                scope.handle(atom_name.get(heap).as_name()),
                PropertyDescriptor::data(atom.erase()),
            );

            // `os` exposes host process state; live POSIX calls live in
            // `std/sys.ktt` instead.
            let os = heap.alloc_handle(&scope, ObjectInit::new(map));

            let mut argument_handles = Vec::with_capacity(process.arguments.len());
            for argument in &process.arguments {
                let argument = thread_vm.interner().intern_str(heap, &scope, argument);
                argument_handles.push(argument.erase());
            }
            let staged = scope.stage_handles(&argument_handles);
            let arguments = scope.handle(Array::from_values_with_map(
                heap, &scope, array_map, staged,
            ));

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

            let env_map = heap.alloc_handle(
                &scope,
                MapInit::object(
                    MapKind::OBJECT.union(MapKind::EXTENDABLE),
                    &[],
                    object_prototype.erase(),
                ),
            );
            let env = heap.alloc_handle(&scope, ObjectInit::new(env_map));
            for (key, value) in &process.env {
                let value = thread_vm.interner().intern_str(heap, &scope, value);
                Object::install_data(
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
                Object::install_data(thread_vm, heap, &scope, env, name, value, SlotFlags::DATA);
            }

            let os_name = thread_vm
                .interner()
                .intern_str(heap, &scope, std::env::consts::OS)
                .erase();
            for (name, value) in [("name", os_name), ("cwd", cwd)] {
                Object::install_data(thread_vm, heap, &scope, os, name, value, SlotFlags::DATA);
            }
            install_methods(
                thread_vm,
                heap,
                &scope,
                os,
                callable_map,
                &[("setCwd", set_cwd, 1), ("exit", exit, 1)],
            );

            Object::install_data(
                thread_vm,
                heap,
                &scope,
                primitives,
                "env",
                env.erase(),
                SlotFlags::DATA,
            );
            Object::install_data(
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

fn define_value(
    vm: &VM,
    heap: &mut Heap,
    scope: &HandleScope<'_>,
    object: Handle<'_, Object>,
    name: &str,
    value: Handle<'_, Dynamic>,
) {
    Object::install_data(vm, heap, scope, object, name, value, SlotFlags::METHOD);
}

fn realm_map<'s>(
    heap: &mut Heap,
    scope: &'s HandleScope<'_>,
    kind: MapKind,
    prototype: Handle<'_, Dynamic>,
) -> Handle<'s, Map> {
    heap.alloc_handle(scope, MapInit::object(kind, &[], prototype))
}

fn realm_object<'s>(
    heap: &mut Heap,
    scope: &'s HandleScope<'_>,
    map: Handle<'_, Map>,
) -> Handle<'s, Object> {
    heap.alloc_handle(scope, ObjectInit::new(map))
}

fn alloc_realm_array<'h>(
    heap: &'h mut Heap,
    state: &ThreadState,
    scope: &HandleScope<'_>,
    map: Handle<'_, Map>,
    args: Args,
) -> vm_core::Result<Value<'h>> {
    let array = match Array::parse_length_arg(heap, state, args)? {
        Some(len) => {
            let array = if len > 0 && len <= Array::MAX_PREALLOCATE {
                let elements = heap.alloc_handle(scope, HoleArrayInit { len });
                heap.alloc_handle(scope, ObjectInit::new(map).with_elements(elements, 0))
            } else {
                heap.alloc_handle(scope, ObjectInit::new(map))
            };
            Object::set_array_length(heap, scope, &array, len);
            array
        }
        None => {
            let values: Vec<Value<'_>> = args.iter(heap).collect();
            let staged = scope.stage(&values);
            let mut init = ObjectInit::new(map);
            if !staged.is_empty() {
                let elements = heap.alloc_handle(scope, FixedArrayInit::new(staged));
                init = init.with_elements(elements, staged.len());
            }
            heap.alloc_handle(scope, init)
        }
    };
    Ok(array.get(heap).erase())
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
        let map = realm.array_map.get_handle(heap, &scope);
        alloc_realm_array(heap, state, &scope, map, args)
    })
}

fn string_arg(heap: &Heap, args: Args, index: usize) -> Option<String> {
    StringRef::try_from(heap, args.get_handle(heap, index).get(heap))
        .map(|text| text.to_rust_string(heap))
}

/// `os.setCwd(path)` - changes the process directory and returns the new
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

/// `os.exit(code)` - stops the VM and records the process exit status.
fn os_exit<'a>(ctx: HostCtx<'a>, _call: CallInfo<'_>, args: Args) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let code = args.get(heap, 0).to_i64().unwrap_or(0) as i32;
    vm.set_exit_code(code);
    Err(KetteTools::request_shutdown(vm, heap, state))
}

/// `clone ( [fields] )`
/// Shallow-clones an object and, when `fields` is provided, overlays validated own slots.
/// Cloning a frozen prototype initializes its own data slots on the fresh clone, preserving
/// `BY_REF` when all overlaid values are `BY_REF` and demoting to `FROZEN` otherwise.
fn object_clone<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.handle_scope(|scope| {
        let receiver = scope.handle(call.receiver.get(heap));
        let Some(clone) = Cloner::shallow(heap, &scope, receiver) else {
            bail!(heap, state, VmError::InvalidOperandType);
        };
        if args.is_empty() || args.get(heap, 0).is_nullish(heap) {
            return Ok(clone.get(heap).erase());
        }
        let fields = args.get_handle(heap, 0);
        if fields.get(heap).cast::<Object>(heap).is_none() {
            bail!(heap, state, VmError::InvalidOperandType);
        }
        let kind = clone.get(heap).map(heap).kind();
        let frozen = kind.is_frozen();
        let was_by_ref = kind.is_by_ref();
        let mut demote_by_ref = false;
        let keys = Object::own_property_keys(vm, heap, state, &scope, fields)?;
        for key in keys {
            let key = scope.handle(key.get(heap));
            let direct = match Lookup::find_value(
                heap,
                clone.get(heap).erase(),
                key.get(heap),
                LookupMode::Own,
            ) {
                Hit::Property(p) if !p.flags.is_accessor() && (frozen || p.flags.is_writable()) => {
                    Some(p.location)
                }
                Hit::Property(p) if !frozen && p.flags.is_accessor() => None,
                Hit::Property(_) | Hit::Parent { .. } | Hit::StringOwn { .. } => {
                    return Err(Errors::throw_with(
                        heap,
                        state,
                        VmError::InvalidOperandType,
                        "clone: slot is not writable",
                    ));
                }
                Hit::Miss | Hit::Proxy(_) => {
                    return Err(Errors::throw_with(
                        heap,
                        state,
                        VmError::InvalidOperandType,
                        "clone: unknown slot",
                    ));
                }
            };
            let value =
                Object::get_property(vm, heap, state, GetRequest::new(fields, key.erase()))?;
            let value = scope.handle(value);
            if let Some(location) = direct {
                if frozen && was_by_ref && !Cloner::is_by_ref(heap, value.get(heap)) {
                    demote_by_ref = true;
                }
                let obj = clone.get(heap);
                match location {
                    PropertyLocation::MapSlot { offset, .. } => {
                        obj.slots(heap).set(heap, offset as usize, value.get(heap));
                    }
                    PropertyLocation::Dictionary(entry) => {
                        let dict = obj.property_dictionary(heap).expect("dictionary hit");
                        dict.value_slot(entry).set(heap, dict, value.get(heap));
                    }
                    PropertyLocation::Element(index) => {
                        if let Some(dict) = obj.element_dictionary(heap) {
                            let entry = dict.find(heap, index).expect("element hit");
                            dict.value_slot(entry).set(heap, dict, value.get(heap));
                        } else {
                            obj.elements_array(heap).expect("dense element hit").set(
                                heap,
                                index,
                                value.get(heap),
                            );
                        }
                    }
                }
            } else if let SetApplied::Rejected = Object::set_property(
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
            )? {
                return Err(Errors::throw_with(
                    heap,
                    state,
                    VmError::InvalidOperandType,
                    "clone: slot is not writable",
                ));
            }
        }
        if demote_by_ref {
            let old_map = scope.handle(clone.get(heap).map(heap));
            let base = old_map
                .get(heap)
                .pred
                .get(heap)
                .filter(|p| !p.kind().is_frozen())
                .map_or(old_map, |p| scope.handle(p));
            let target =
                Transition::install(heap, &scope, base, Edit::Freeze { by_ref: false }).target;
            let raw = clone.get(heap);
            raw.header.set_map(heap, raw, target.get(heap));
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
    Ok(Smi::new(Hash::key(heap, value) as i64).into_value())
}

fn oddball_clone<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    _args: Args,
) -> vm_core::Result<Value<'a>> {
    Ok(call.receiver.get(ctx.heap))
}

/// `Object.getOwnPropertyNames(obj)` - own string property names as a Kette array.
fn object_own_property_names<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let realm = ctx.realm();
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let value = args.get_handle(heap, 0);
    state.handle_scope(|scope| {
        if value.get(heap).cast::<Object>(heap).is_none() {
            return Ok(
                Array::from_values_in_realm(heap, &scope, realm, scope.stage(&[])).erase(),
            );
        }
        let keys = Object::own_property_keys(vm, heap, state, &scope, value)?;
        let mut names = Vec::with_capacity(keys.len());
        for key in keys {
            let v = key.get(heap);
            if v.is_symbol(heap) {
                continue;
            }
            let name = if v.is_smi() {
                scope.handle(Convert::to_string(vm, heap, state, &scope, key)?)
            } else {
                key
            };
            names.push(name);
        }
        let staged = scope.stage_handles(&names);
        Ok(Array::from_values_in_realm(heap, &scope, realm, staged).erase())
    })
}

/// `Object.getPrototypeOf(value)` - direct prototype or primitive trait in Kette's realm.
fn object_get_prototype_of<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let realm = ctx.realm();
    let HostCtx { heap, .. } = ctx;
    let value = args.get(heap, 0);
    if let Some(kind) = value.primitive_kind(heap) {
        return Ok(realm
            .and_then(|r| r.primitive_prototype(heap, kind))
            .unwrap_or_else(|| heap.known().null.get(heap).erase()));
    }
    if let Some(obj) = value.as_heap_object() {
        return Ok(obj.map(heap).prototype.get(heap));
    }
    Ok(heap.known().null.get(heap).erase())
}

/// `Error.toString()` for Kette VM errors (`"Name: message"` or `"Name"`).
fn error_to_string<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    _args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.handle_scope(|scope| {
        let name_key = heap.known().strings.name.get_handle(heap, &scope).erase();
        let message_key = heap
            .known()
            .strings
            .message
            .get_handle(heap, &scope)
            .erase();
        let name_val = scope.handle(Object::get_property(
            vm,
            heap,
            state,
            GetRequest::new(call.receiver, name_key),
        )?);
        let msg_val = scope.handle(Object::get_property(
            vm,
            heap,
            state,
            GetRequest::new(call.receiver, message_key),
        )?);
        let name = if name_val.get(heap).is_nullish(heap) {
            "Error".to_string()
        } else {
            let s = scope.handle(Object::to_string(vm, heap, state, name_val)?);
            s.get(heap)
                .cast::<DenseString>(heap)
                .map(|d| d.to_rust_string(heap))
                .unwrap_or_else(|| "Error".to_string())
        };
        let msg = if msg_val.get(heap).is_nullish(heap) {
            String::new()
        } else {
            let s = scope.handle(Object::to_string(vm, heap, state, msg_val)?);
            s.get(heap)
                .cast::<DenseString>(heap)
                .map(|d| d.to_rust_string(heap))
                .unwrap_or_default()
        };
        let text = if msg.is_empty() {
            name
        } else {
            format!("{name}: {msg}")
        };
        Ok(DenseString::from_utf8(heap, &scope, &text)
            .get(heap)
            .erase())
    })
}

/// `NumberTraits.fromString(string)` - strict base-10 integer parse; returns `null` on failure.
fn number_from_string<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let input = args.get_handle(heap, 0);
    state.handle_scope(|scope| {
        let text = scope.handle(Object::to_string(vm, heap, state, input)?);
        let Some(dense) = text.get(heap).cast::<DenseString>(heap) else {
            return Ok(heap.known().null.get(heap).erase());
        };
        let text = dense.to_rust_string(heap);
        let bytes = text.as_bytes();
        if bytes.is_empty() {
            return Ok(heap.known().null.get(heap).erase());
        }
        let mut index = 0;
        let mut negative = false;
        if bytes[0] == b'-' || bytes[0] == b'+' {
            negative = bytes[0] == b'-';
            index = 1;
        }
        if index == bytes.len() {
            return Ok(heap.known().null.get(heap).erase());
        }
        let mut value: i64 = 0;
        while index < bytes.len() {
            let byte = bytes[index];
            if !byte.is_ascii_digit() {
                return Ok(heap.known().null.get(heap).erase());
            }
            let Some(next) = value
                .checked_mul(10)
                .and_then(|n| n.checked_add(i64::from(byte - b'0')))
            else {
                return Ok(heap.known().null.get(heap).erase());
            };
            value = next;
            index += 1;
        }
        let value = if negative { -value } else { value };
        Ok(Float::from_f64(heap, value as f64))
    })
}

/// `Object.isPlain(value)` - true for ordinary objects with the default object parent.
fn object_is_plain<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { runtime, heap, .. } = ctx;
    let value = args.get(heap, 0);
    let default_prototype = runtime.realm().map(|realm| {
        realm
            .object_initial_map
            .get(heap)
            .prototype
            .get_acquire(heap)
            .raw()
    });
    let plain = value.as_object(heap).is_some_and(|object| {
        let map = object.map(heap);
        map.kind().is_plain_object()
            && default_prototype == Some(map.prototype.get_acquire(heap).raw())
    });
    let known = heap.known();
    if plain {
        Ok(known.true_object.get(heap).erase())
    } else {
        Ok(known.false_object.get(heap).erase())
    }
}

/// `Object.isIndexable(value)` - whether `[]` owns index syntax for this value.
fn object_is_indexable<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, .. } = ctx;
    let value = args.get(heap, 0);
    let indexable = value
        .as_heap_object()
        .is_some_and(|object| object.map(heap).is_indexable());
    let known = heap.known();
    if indexable {
        Ok(known.true_object.get(heap).erase())
    } else {
        Ok(known.false_object.get(heap).erase())
    }
}

fn object_eq<'a>(ctx: HostCtx<'a>, call: CallInfo<'_>, args: Args) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, .. } = ctx;
    let a = call.receiver.get(heap);
    let b = args.get(heap, 0);
    let same = a == b
        || match (a.as_number(heap), b.as_number(heap)) {
            (Some(x), Some(y)) => x.to_bits() == y.to_bits(),
            _ => false,
        };
    let known = heap.known();
    Ok(if same {
        known.true_object.get(heap).erase()
    } else {
        known.false_object.get(heap).erase()
    })
}

fn object_to_string<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    _args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    let text = if call.receiver.get(heap).is_callable(heap) {
        "<callable>"
    } else {
        "<object>"
    };
    state.handle_scope(|scope| Ok(DenseString::from_utf8(heap, scope, text).get(heap).erase()))
}

/// `Object.isCallable(value)` - whether the value has a call target.
fn object_is_callable<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, .. } = ctx;
    let value = args.get(heap, 0);
    let callable = value.is_callable(heap)
        || value
            .as_heap_object()
            .is_some_and(|object| object.map(heap).has_callable_parent());
    let known = heap.known();
    if callable {
        Ok(known.true_object.get(heap).erase())
    } else {
        Ok(known.false_object.get(heap).erase())
    }
}

fn append_array_like<'s>(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    scope: &'s HandleScope<'_>,
    object: Handle<'_, Dynamic>,
    out: &mut Vec<Handle<'s, Dynamic>>,
) -> vm_core::Result<()> {
    if let Some(tuple) = object.get(heap).cast::<Tuple>(heap) {
        let len = tuple.len();
        out.reserve(len);
        for i in 0..len {
            out.push(scope.handle(tuple.at(heap, i)));
        }
        return Ok(());
    }
    if let Some(obj) = object.get(heap).cast::<Object>(heap)
        && obj.is_array_exotic(heap)
        && obj.map(heap).kind().elements() == ElementsKind::Packed
    {
        let len = obj.length();
        if len == 0 {
            return Ok(());
        }
        if let Some(elements) = obj.elements(heap).cast::<FixedArray>(heap) {
            let bound = len.min(elements.len());
            out.reserve(bound);
            for i in 0..bound {
                out.push(scope.handle(elements.at(heap, i)));
            }
            return Ok(());
        }
    }
    if object.get(heap).is_primitive(heap) {
        bail!(heap, state, VmError::CreateListFromArrayLikeNonObject);
    }
    let length = Object::length_of_array_like(vm, heap, state, scope, object)?;
    out.reserve(length as usize);
    for index in 0..length {
        let index = scope.handle(Smi::new(index as i64).into_value());
        let key = scope.handle(Object::to_property_key(vm, heap, state, index)?);
        let value = Object::get_property(vm, heap, state, GetRequest::new(object, key.erase()))?;
        out.push(scope.handle(value));
    }
    Ok(())
}

fn enter_callable<'h>(
    vm: &'h VM,
    heap: &'h mut Heap,
    state: &'h ThreadState,
    scope: &HandleScope<'_>,
    callee: Handle<'_, Dynamic>,
    receiver: Handle<'_, Dynamic>,
    elements: &[Handle<'_, Dynamic>],
) -> vm_core::Result<Value<'h>> {
    let mut call_args = Vec::with_capacity(elements.len() + 1);
    call_args.push(receiver.get(heap));
    call_args.extend(elements.iter().map(|e| e.get(heap)));
    let staged = scope.stage(&call_args);
    HostCtx::enter(
        vm,
        state.runtime(vm, heap),
        heap,
        state,
        callee,
        staged,
        None,
    )
}

fn callable_apply<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let callee = call.receiver;
    let receiver = if args.is_empty() {
        callee
    } else {
        args.get_handle(heap, 0)
    };
    state.handle_scope(|scope| {
        let mut elements = Vec::new();
        if args.len() > 1 {
            let arg_array = args.get_handle(heap, 1);
            if !arg_array.get(heap).is_nullish(heap) {
                append_array_like(vm, heap, state, &scope, arg_array, &mut elements)?;
            }
        }
        enter_callable(vm, heap, state, &scope, callee, receiver, &elements)
    })
}

fn call_spread<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let callee = args.get_handle(heap, 0);
    let receiver = args.get_handle(heap, 1);
    let mask_val = args.get_handle(heap, 2);
    state.handle_scope(|scope| {
        let Some(mask_str) = mask_val.get(heap).cast::<DenseString>(heap) else {
            bail!(heap, state, VmError::InvalidOperandType);
        };
        let StringData::Latin1(bytes) = mask_str.data(heap) else {
            bail!(heap, state, VmError::InvalidOperandType);
        };
        let mask = bytes.to_vec();
        let mut elements = Vec::with_capacity(mask.len());
        for (i, &flag) in mask.iter().enumerate() {
            let arg = args.get_handle(heap, 3 + i);
            if flag == b'1' {
                append_array_like(vm, heap, state, &scope, arg, &mut elements)?;
            } else {
                elements.push(arg);
            }
        }
        enter_callable(vm, heap, state, &scope, callee, receiver, &elements)
    })
}

/// `Object.setIndexable(value, enabled)` - mark a value as using `[]`/`[]=`.
fn object_set_indexable<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, .. } = ctx;
    let value = args.get(heap, 0);
    let enabled = args.get(heap, 1).is_truthy(heap);
    let changed = value.as_heap_object().is_some_and(|object| {
        if enabled && !object.map(heap).kind().is_frozen() {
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

/// `Object.shared([template])` - births a mutable `MapKind::BY_REF` object
/// rooted in `realm.shared_object_initial_map`, optionally copying `template`'s
/// prototype/parents and own properties shallowly.
fn object_shared<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let realm = ctx.realm();
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let Some(realm) = realm else {
        bail!(heap, state, VmError::InvalidOperandType);
    };
    state.handle_scope(|scope| {
        if args.is_empty() || args.get(heap, 0).is_nullish(heap) {
            let map = realm.shared_object_initial_map.get_handle(heap, &scope);
            return Ok(heap.alloc(ObjectInit::new(map)).erase());
        }
        let template_val = args.get_handle(heap, 0);
        let Some(src) = scope.cast::<Object>(heap, template_val.get(heap)) else {
            bail!(heap, state, VmError::InvalidOperandType);
        };
        let kind = src.get(heap).map(heap).kind();
        if kind.is_array() {
            return copy_array_to_shared(heap, &scope, realm, src);
        }
        if !kind.is_plain_object_or_array() || kind.intersects(MapKind::INTERNAL_SLOTS) {
            bail!(heap, state, VmError::InvalidOperandType);
        }
        let map = realm.shared_object_initial_map.get_handle(heap, &scope);
        let shared = heap.alloc_handle(&scope, ObjectInit::new(map));
        let default_proto = realm
            .object_initial_map
            .get(heap)
            .prototype
            .get_acquire(heap);
        let src_proto = src.get(heap).prototype(heap);
        if !src_proto.ptr_eq(default_proto) {
            let proto = if src.get(heap).map(heap).is_multi_parent()
                && let Some(pairs) = src_proto.cast::<FixedArray>(heap)
            {
                let pairs = scope.handle(pairs);
                let len = pairs.get(heap).len();
                let mut copied = Vec::with_capacity(len);
                for i in 0..len {
                    copied.push(scope.handle(pairs.get(heap).at(heap, i)));
                }
                let staged = scope.stage_handles(&copied);
                heap.alloc_handle(&scope, FixedArrayInit::new(staged))
                    .erase()
            } else {
                scope.handle(src_proto)
            };
            if let Err(err) = Object::set_prototype_ordinary(heap, &scope, shared, proto) {
                bail!(heap, state, err);
            }
        }
        let keys = Object::own_property_keys(vm, heap, state, &scope, src.erase())?;
        for key in keys {
            if let Some(desc) = Object::get_own_property_ordinary(heap, &scope, src.erase(), key) {
                if let Some(Key::Element(i)) = key.get(heap).classify_key(heap) {
                    Object::define_element(heap, &scope, shared, i, desc, None);
                } else {
                    let name = scope.handle(key.get(heap).as_name());
                    Object::define_own_property_ordinary(heap, &scope, shared, name, desc);
                }
            }
        }
        Ok(shared.get(heap).erase())
    })
}

fn copy_array_to_shared<'h>(
    heap: &'h mut Heap,
    scope: &HandleScope<'_>,
    realm: &Realm,
    src: Handle<'_, Object>,
) -> vm_core::Result<Value<'h>> {
    let len = src.get(heap).length();
    let map = realm.shared_array_map.get_handle(heap, scope);
    if len == 0 {
        return Ok(heap.alloc(ObjectInit::new(map)).erase());
    }
    let hole = heap.known().the_hole.get(heap);
    let mut has_hole = false;
    let mut handles = Vec::with_capacity(len);
    for i in 0..len {
        match src.get(heap).element_value(heap, i) {
            Some(v) => handles.push(scope.handle(v)),
            None => {
                has_hole = true;
                handles.push(scope.handle(hole.erase()));
            }
        }
    }
    let staged = scope.stage_handles(&handles);
    let copied = heap.alloc_handle(scope, FixedArrayInit::new(staged));
    let arr = heap.alloc_handle(scope, ObjectInit::new(map).with_elements(copied, len));
    if has_hole {
        Object::promote_holey(heap, scope, &arr);
    }
    Ok(arr.get(heap).erase())
}

/// `Array.shared([array | length | ...values])` - births a mutable
/// `MapKind::BY_REF` array rooted in `realm.shared_array_map`.
fn array_shared<'a>(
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
        if args.len() == 1
            && let Some(src) = scope.cast::<Object>(heap, args.get(heap, 0))
            && src.get(heap).is_array_exotic(heap)
        {
            return copy_array_to_shared(heap, &scope, realm, src);
        }
        let map = realm.shared_array_map.get_handle(heap, &scope);
        alloc_realm_array(heap, state, &scope, map, args)
    })
}

/// `Object.freeze(value)` - deep-freezes objects, arrays, and tuples, promoting
/// deeply immutable subgraphs to `MapKind::BY_REF`.
fn object_freeze<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    let value = args.get_handle(heap, 0);
    state.handle_scope(|scope| Ok(Cloner::freeze(heap, &scope, value).get(heap)))
}

/// `Object.isFrozen(value)` - whether `value` is immutable (`FROZEN` or primitive/tuple).
fn object_is_frozen<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, .. } = ctx;
    let value = args.get(heap, 0);
    let frozen = if let Some(obj) = value.cast::<Object>(heap) {
        obj.map(heap).kind().is_frozen()
    } else {
        value.is_primitive(heap)
            || value.cast::<Tuple>(heap).is_some()
            || value.cast::<Atom>(heap).is_some()
            || value.cast::<Ref>(heap).is_some()
    };
    Ok(Convert::boolean(heap, frozen))
}

/// `Object.isShared(value)` - whether `value` is passed by reference across threads.
fn object_is_shared<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, .. } = ctx;
    Ok(Convert::boolean(
        heap,
        Cloner::is_by_ref(heap, args.get(heap, 0)),
    ))
}

/// `Object.getProperty(object, name)` - data-property lookup, bypassing the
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
        let key = scope.handle(Object::to_property_key(vm, heap, state, key)?);
        Ok(Object::get_data_property(
            heap,
            object.get(heap),
            key.get(heap).erase(),
        ))
    })
}

/// `Object.setProperty(object, name, value)` - ordinary property write,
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
        let key = scope.handle(Object::to_property_key(vm, heap, state, raw_key)?);
        let value = scope.handle(raw_value.get(heap));
        let applied = match Object::set_property(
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
            SetApplied::Rejected => Err(Errors::throw(heap, state, VmError::InvalidOperandType)),
            _ => Ok(value.get(heap)),
        }
    })
}

/// `Object.addParent(object, name, parent)` - append or replace one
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
        let Some(target) = target.get(heap).as_object(heap) else {
            bail!(heap, state, VmError::InvalidOperandType);
        };
        let target = scope.handle(target);
        let key = Object::to_property_key(vm, heap, state, raw_key)?;
        let key = scope.handle(key);
        Object::add_parent(vm, heap, state, target, key, parent, ParentMode::Preserve)?;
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
        let Some(target) = target.get(heap).as_object(heap) else {
            bail!(heap, state, VmError::InvalidOperandType);
        };
        let target = scope.handle(target);
        let key = Object::to_property_key(vm, heap, state, raw_key)?;
        let key = scope.handle(key);
        Object::add_parent(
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
    objects: Vec<(Handle<'s, Object>, Handle<'s, Object>)>,
    infos: Vec<(
        Handle<'s, CallableInfoObject>,
        Handle<'s, CallableInfoObject>,
    )>,
    writes: Vec<(Handle<'s, Object>, usize, Handle<'s, Dynamic>)>,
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
    for key in Object::own_property_keys(vm, heap, state, scope, next_object.erase()).ok()? {
        let Some(new_property) =
            Object::get_own_property_ordinary(heap, scope, next_object.erase(), key)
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
            match Object::get_own_property_ordinary(heap, scope, current_object.erase(), key) {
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
    target: Handle<'s, Object>,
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

        let Some(storage) = Cloner::shallow(heap, &scope, staging_object.erase()) else {
            return heap.known().false_object.get(heap).erase();
        };
        let prototype = module_object
            .get(heap)
            .map(heap)
            .prototype
            .get_acquire(heap);
        if !storage
            .get(heap)
            .map(heap)
            .prototype
            .get(heap)
            .ptr_eq(prototype)
        {
            let prototype = scope.handle(prototype);
            if Object::set_prototype_ordinary(heap, &scope, storage, prototype).is_err() {
                return heap.known().false_object.get(heap).erase();
            }
        }

        let mut plan = TransitionPlan::new();
        plan.objects.push((module_object, storage));
        let undefined = heap.known().undefined.get_handle(heap, &scope).erase();
        let Some(keys) =
            Object::own_property_keys(vm, heap, state, &scope, staging_object.erase()).ok()
        else {
            return heap.known().false_object.get(heap).erase();
        };
        for key in keys {
            let Some(new_property) =
                Object::get_own_property_ordinary(heap, &scope, staging_object.erase(), key)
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
            let old_value =
                match Object::get_own_property_ordinary(heap, &scope, module_object.erase(), key) {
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
                Object::define_own_property(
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
            Object::own_property_keys(vm, heap, state, &scope, module_object.erase()).ok()
        else {
            return heap.known().false_object.get(heap).erase();
        };
        for key in module_keys {
            if Object::get_own_property_ordinary(heap, &scope, staging_object.erase(), key)
                .is_some()
            {
                continue;
            }
            if key.get(heap).cast::<Atom>(heap).is_none()
                && (!preserve_extras
                    || Object::get_own_property_ordinary(heap, &scope, old_owners, key).is_some())
            {
                continue;
            }
            let Some(property) =
                Object::get_own_property_ordinary(heap, &scope, module_object.erase(), key)
            else {
                continue;
            };
            if !matches!(
                Object::define_own_property(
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
        target.slots(heap).set(heap, *offset, value.get(heap));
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

    let storage = Cloner::shallow(heap, scope, new_object.erase())?;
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
            .slots(heap)
            .set(heap, 0, old_info.get(heap).erase());
    }

    let keys = Object::own_property_keys(vm, heap, state, scope, new_object.erase()).ok()?;
    for key in keys {
        let Some(new_property) =
            Object::get_own_property_ordinary(heap, scope, new_object.erase(), key)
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
            }) = Object::get_own_property_ordinary(heap, scope, old_object.erase(), key)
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
            if !Object::define_own_property(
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

    let old_array = old_object.get(heap).map(heap).kind().is_array();
    let new_array = new_object.get(heap).map(heap).kind().is_array();
    let old_keys = Object::own_property_keys(vm, heap, state, scope, old_object.erase()).ok()?;
    for key in old_keys {
        if Object::get_own_property_ordinary(heap, scope, new_object.erase(), key).is_some() {
            continue;
        }
        if (old_array || new_array)
            && matches!(key.get(heap).classify_key(heap), Some(Key::Element(_)))
        {
            continue;
        }
        let Some(property) =
            Object::get_own_property_ordinary(heap, scope, old_object.erase(), key)
        else {
            continue;
        };
        if !Object::define_own_property(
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
fn definable_object<'a>(heap: &'a Heap, value: Value<'a>) -> Option<HeapRef<'a, Object>> {
    let object = value.as_object(heap)?;
    object
        .map(heap)
        .kind()
        .is_plain_object_or_array()
        .then_some(object)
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
        let key = Object::to_property_key(vm, heap, state, raw_key)?;
        let key = scope.handle(key);
        let ok = Object::delete_property(vm, heap, state, target.erase(), key.erase())?;
        let known = heap.known();
        Ok(if ok {
            known.true_object.get(heap).erase()
        } else {
            known.false_object.get(heap).erase()
        })
    })
}

fn install_methods(
    vm: &VM,
    heap: &mut Heap,
    scope: &HandleScope<'_>,
    receiver: Handle<'_, Object>,
    map: Handle<'_, Map>,
    methods: &[(&str, NativeIndex, u32)],
) {
    for &(name, index, length) in methods {
        let method = Object::native_function(vm, heap, scope, index, length, Some(name), map);
        Object::install_data(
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
    let getter = Object::native_function(vm, heap, scope, index, 0, None, map);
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
    Object::define_property_or_throw(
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
        let key = Object::to_property_key(vm, heap, state, raw_key)?;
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
        Object::define_property_or_throw(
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
    if let Some(atom) = args.get(heap, 0).cast::<Atom>(heap) {
        return Ok(atom.name(heap).erase());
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
        let Some(name) = registry.as_ref().at(heap, index).cast::<DenseString>(heap) else {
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
    Ok(Convert::boolean(
        heap,
        args.get(heap, 0).cast::<Atom>(heap).is_some(),
    ))
}

fn is_tail_callable<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, .. } = ctx;
    let value = args.get_handle(heap, 0).get(heap);
    let tail = value
        .as_object(heap)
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
        let t = scope.handle(Object::to_string(vm, heap, state, v)?);
        let text = t
            .get(heap)
            .cast::<DenseString>(heap)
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
        let t = scope.handle(Object::to_string(vm, heap, state, v)?);
        let text = t
            .get(heap)
            .cast::<DenseString>(heap)
            .map(|s| s.to_rust_string(heap))
            .unwrap_or_default();
        println!("{text}");
        Ok(vm.known().undefined.get(heap).erase())
    })
}

fn tuple_make<'a>(ctx: HostCtx<'a>, _call: CallInfo<'_>, args: Args) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    if args.is_empty() {
        return Ok(heap.known().empty_tuple.get(heap).erase());
    }
    let slice = state.stack().slice(args);
    Ok(Tuple::from_values(heap, slice).erase())
}

fn tuple_len<'a>(ctx: HostCtx<'a>, call: CallInfo<'_>, _args: Args) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(tuple) = call.receiver.get(heap).cast::<Tuple>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType);
    };
    Ok(Smi::new(tuple.len() as i64).into_value())
}

fn tuple_get<'a>(ctx: HostCtx<'a>, call: CallInfo<'_>, args: Args) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(tuple) = call.receiver.get(heap).cast::<Tuple>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType);
    };
    if let Some(index) = args.get(heap, 0).to_i64()
        && index >= 0
        && (index as usize) < tuple.len()
    {
        return Ok(tuple.at(heap, index as usize));
    }
    Ok(heap.known().undefined.get(heap).erase())
}

fn tuple_immutable_set<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    _args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    Err(Errors::throw_with(
        heap,
        state,
        VmError::InvalidOperandType,
        "tuple is immutable",
    ))
}

fn tuple_is_tuple<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, .. } = ctx;
    let known = heap.known();
    if args.get(heap, 0).cast::<Tuple>(heap).is_some() {
        Ok(known.true_object.get(heap).erase())
    } else {
        Ok(known.false_object.get(heap).erase())
    }
}

fn tuple_to_array<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    _args: Args,
) -> vm_core::Result<Value<'a>> {
    let realm = ctx.realm();
    let HostCtx { heap, state, .. } = ctx;
    state.handle_scope(|scope| {
        let Some(tuple) = scope.cast::<Tuple>(heap, call.receiver.get(heap)) else {
            bail!(heap, state, VmError::InvalidOperandType);
        };
        let len = tuple.get(heap).len();
        let values: Vec<Value<'_>> = (0..len).map(|i| tuple.get(heap).at(heap, i)).collect();
        let staged = scope.stage(&values);
        Ok(Array::from_values_in_realm(heap, scope, realm, staged).erase())
    })
}

fn tuple_from_array<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let source = args.get_handle(heap, 0);
    state.handle_scope(|scope| {
        let mut items = Vec::new();
        append_array_like(vm, heap, state, scope, source, &mut items)?;
        let values: Vec<Value<'_>> = items.iter().map(|h| h.get(heap)).collect();
        let staged = scope.stage(&values);
        Ok(Tuple::from_values(heap, staged).erase())
    })
}

fn tuple_to_string<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    _args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.handle_scope(|scope| {
        let Some(tuple) = scope.cast::<Tuple>(heap, call.receiver.get(heap)) else {
            bail!(heap, state, VmError::InvalidOperandType);
        };
        let bytes = ops::value_to_bytes(vm, heap, state, scope, tuple.erase())?;
        Ok(
            DenseString::from_utf8(heap, scope, &String::from_utf8_lossy(&bytes))
                .get(heap)
                .erase(),
        )
    })
}
