//! Minimal builtin library: the globals the test262 harness needs.
//!
//! Installed once per VM, before any user code runs: `Number`, `Boolean`,
//! `Error`, `TypeError`, `eval`, plus the wrapper/error maps in
//! `WellKnown` and `.prototype`/`.constructor` plumbing for user
//! functions (interpreter `CreateClosure`).

pub mod array;
pub mod boolean;
pub mod convert;
pub mod date;
pub mod error;
pub mod function;
pub mod global;
pub mod math;
pub mod number;
pub mod object;
pub mod proxy;
pub mod string;
pub mod symbol;

pub use convert::{JsConvert, WrapperKind};
pub use symbol::{Symbol, SymbolInit};

/// Generate a module's `register` function from native names.
///
/// `field` maps to `ids.field = vm.register_native(field)`; use
/// `field -> function` when the `BuiltinIndices` field and function names
/// differ.
#[macro_export]
macro_rules! register_natives {
    // Fill the runtime's own builtin table.
    ($($field:ident $(-> $function:path)?),* $(,)?) => {
        $crate::register_natives!(@into $crate::BuiltinIndices; $($field $(-> $function)?),*);
    };
    // Fill another id table, e.g. the compiler's `NativeIds`.
    ($ids:ty; $($field:ident $(-> $function:path)?),* $(,)?) => {
        $crate::register_natives!(@into $ids; $($field $(-> $function)?),*);
    };
    (@into $ids:ty; $($field:ident $(-> $function:path)?),* $(,)?) => {
        pub fn register(vm: &mut ::vm_core::VM, ids: &mut $ids) {
            $(
                ids.$field = vm.register_native(
                    $crate::register_natives!(@function $field $(-> $function)?)
                );
            )*
        }
    };
    (@function $field:ident) => { $field };
    (@function $field:ident -> $function:path) => { $function };
}

use js_compiler::native::NativeIds;
use vm_core::{
    Args, CallInfo, CallableInfoInit, Dynamic, EdgeVisitable, Edit, ElementsKind, ErrorKind,
    FixedArrayInit, FloatInit, FunctionKind, Handle, HandleScope, Heap, HostCtx, LanguageMode, Map,
    MapInit, MapKind, NameToIndexHashTableInit, NativeIndex, Object, ObjectInit,
    PropertyDescriptor, Realm, Runtime, RuntimeId, ScriptContextTableInit, SetupError, SlotFlags,
    SlotName, Smi, ThreadState, Transition, VM, Value, Visitor, VmError, bail,
};

mod control_flow;
mod known;

/// The JS runtime: its state is the runtime itself (one instance per VM).
pub struct JSRuntime {
    pub indices: BuiltinIndices,
    /// Ids of the native functions the compiler emits in `CallNative`.
    pub ids: NativeIds,
    /// JS realm roots (global object, prototypes, literal/closure/error maps, primitive traits).
    pub realm: Realm,
    /// Well-known roots only JS uses.
    pub known: known::JsKnown,
}

impl JSRuntime {
    fn install_method(
        &self,
        vm: &VM,
        heap: &mut Heap,
        scope: &HandleScope<'_>,
        receiver: Handle<'_, Object>,
        name: &str,
        index: NativeIndex,
        length: u32,
    ) {
        let fn_map = self.realm.callable_map.get_handle(heap, scope);
        Object::install_methods_with_map(
            vm,
            heap,
            scope,
            receiver,
            fn_map,
            &[(name, index, length)],
        );
    }
}

fn function_prototype_call<'h>(
    ctx: HostCtx<'h>,
    _call: CallInfo<'_>,
    _args: Args,
) -> vm_core::Result<Value<'h>> {
    Ok(ctx.vm.known().undefined.get(ctx.heap).erase())
}

impl Runtime for JSRuntime {
    const ID: RuntimeId = RuntimeId(1);
    const LANGUAGE: Option<&'static str> = Some("js");

    fn setup(vm: &mut VM, state: &mut Self) -> Result<(), SetupError> {
        state.ids = control_flow::native_ids(vm);
        state.indices = register_builtin_natives(vm);
        let fn_proto_call_idx = vm.register_native(function_prototype_call);
        let throw_type_error_idx = vm.register_native(throw_type_error_native);
        let mut thread = vm.attach();
        thread.handle_scope(|vm, heap, _, scope| {
            let null = heap.known().null.get_handle(heap, &scope).erase();
            let object_prototype_map = heap.alloc_handle(
                &scope,
                MapInit::object(
                    MapKind::OBJECT
                        .union(MapKind::EXTENDABLE)
                        .union(MapKind::IMMUTABLE_PROTO),
                    &[],
                    null,
                ),
            );
            let object_prototype = heap.alloc_handle(&scope, ObjectInit::new(object_prototype_map));
            let object_initial_map = heap.alloc_handle(
                &scope,
                MapInit::object(
                    MapKind::OBJECT.union(MapKind::EXTENDABLE),
                    &[],
                    object_prototype.erase(),
                ),
            );
            let global_object = heap.alloc_handle(&scope, ObjectInit::new(object_initial_map));
            let kette_tools = heap.known().kette_tools.get_handle(heap, &scope);
            Object::install_data(
                vm,
                heap,
                &scope,
                global_object,
                "KetteTools",
                kette_tools.erase(),
                SlotFlags::DATA,
            );

            // %Function.prototype%: callable, non-constructable, [[Prototype]] = %Object.prototype%
            let empty_context = heap.known().empty_context.get_handle(heap, &scope).erase();
            let empty = heap.known().strings.empty.get_handle(heap, &scope);
            let empty_str = vm.interner().intern_str(heap, &scope, "");
            let fn_proto_info = heap.alloc_handle(
                &scope,
                CallableInfoInit::Native {
                    index: fn_proto_call_idx,
                    mode: LanguageMode::Strict,
                },
            );
            fn_proto_info.get(heap).set_metadata_full(
                heap,
                Some(empty_str.get(heap)),
                0,
                0,
                FunctionKind::Normal,
            );
            let fn_proto_map = heap.alloc_handle(
                &scope,
                MapInit::object(
                    MapKind::OBJECT
                        .union(MapKind::CALLABLE)
                        .union(MapKind::EXTENDABLE),
                    &[],
                    object_prototype.erase(),
                )
                .with_internal_slots(2),
            );
            let fn_proto_slots = heap.alloc_handle(
                &scope,
                FixedArrayInit::new(scope.stage(&[
                    fn_proto_info.get(heap).erase(),
                    empty_context.get(heap),
                ])),
            );
            let function_prototype = heap.alloc_handle(
                &scope,
                ObjectInit::new(fn_proto_map).with_slots(fn_proto_slots),
            );
            let length_key = heap.known().strings.length.get_handle(heap, &scope);
            let name_key = heap.known().strings.name.get_handle(heap, &scope);
            for (key, value) in [
                (length_key, scope.handle(Smi::new(0).into_value())),
                (name_key, empty.erase()),
            ] {
                Object::define_own_property_ordinary(
                    heap,
                    &scope,
                    function_prototype,
                    key,
                    PropertyDescriptor::from_flags(value, SlotFlags::CONFIGURABLE),
                );
            }

            let constructor_map = heap.alloc_handle(
                &scope,
                MapInit::object(
                    MapKind::OBJECT
                        .union(MapKind::CALLABLE)
                        .union(MapKind::CONSTRUCTOR)
                        .union(MapKind::EXTENDABLE),
                    &[],
                    function_prototype.erase(),
                )
                .with_internal_slots(2),
            );
            let callable_map = heap.alloc_handle(
                &scope,
                MapInit::object(
                    MapKind::OBJECT
                        .union(MapKind::CALLABLE)
                        .union(MapKind::EXTENDABLE),
                    &[],
                    function_prototype.erase(),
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
                    function_prototype.erase(),
                )
                .with_internal_slots(3),
            );

            let array_prototype_map = heap.alloc_handle(
                &scope,
                MapInit::object(
                    MapKind::ARRAY.union(MapKind::EXTENDABLE),
                    &[],
                    object_prototype.erase(),
                ),
            );
            let array_prototype = heap.alloc_handle(&scope, ObjectInit::new(array_prototype_map));
            let array_length_info = heap.known().array_length_accessor.get_handle(heap, &scope);
            let array_length_descriptor: [(Handle<'_, SlotName>, SlotFlags, Handle<'_, Dynamic>);
                1] = [(
                length_key,
                SlotFlags::ACCESSOR.union(SlotFlags::WRITABLE),
                array_length_info.erase(),
            )];
            let array_map = heap.alloc_handle(
                &scope,
                MapInit::object(
                    MapKind::ARRAY.union(MapKind::EXTENDABLE),
                    &array_length_descriptor,
                    array_prototype.erase(),
                ),
            );
            let holey_array_map = Transition::install(
                heap,
                &scope,
                array_map,
                Edit::Elements(ElementsKind::Holey),
            )
            .target;
            let script_names = heap.alloc_handle(&scope, NameToIndexHashTableInit { capacity: 16 });
            let script_context_table = heap.alloc_handle(
                &scope,
                ScriptContextTableInit {
                    capacity: 0,
                    names: script_names,
                },
            );

            state.realm.global_object.init_value(global_object.get(heap));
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
                .init_value(function_prototype.get(heap));
            state.realm.callable_map.init_value(callable_map.get(heap));
            state
                .realm
                .constructor_map
                .init_value(constructor_map.get(heap));
            state
                .realm
                .class_constructor_map
                .init_value(class_constructor_map.get(heap));
            state
                .realm
                .object_initial_map
                .init_value(object_initial_map.get(heap));
            state
                .realm
                .shared_object_initial_map
                .init_value(object_initial_map.get(heap));
            state.realm.array_map.init_value(array_map.get(heap));
            state.realm.shared_array_map.init_value(array_map.get(heap));
            state
                .realm
                .holey_array_map
                .init_value(holey_array_map.get(heap));
            state
                .realm
                .script_context_table
                .init_value(script_context_table.get(heap));

            state.known.strings.intern_all(heap, vm.interner(), &scope);
            state.known.init(heap, &scope, object_prototype);
            install_throw_type_error(vm, heap, &scope, state, throw_type_error_idx);
            install_builtins(vm, heap, &scope, state);
        });
        Ok(())
    }

    fn realm(&self) -> Option<&Realm> {
        Some(&self.realm)
    }

    fn compile(
        &self,
        source: &str,
        mode: bytecode::SourceMode,
        _source_info: bytecode::SourceInfo,
    ) -> Option<Result<bytecode::Program, bytecode::FrontendError>> {
        Some(js_compiler::compile_js(source, mode, &self.ids))
    }

    fn to_primitive_key<'h>(&self, heap: &'h Heap) -> Option<Value<'h>> {
        Some(self.known.to_primitive_symbol.get(heap).erase())
    }

    fn bind_this<'h>(
        &self,
        vm: &'h VM,
        heap: &'h mut Heap,
        state: &'h ThreadState,
        receiver: Handle<'_, Dynamic>,
    ) -> vm_core::Result<Value<'h>> {
        JsConvert::this_value(vm, heap, state, receiver)
    }
}

impl Default for JSRuntime {
    fn default() -> Self {
        Self {
            indices: BuiltinIndices::default(),
            ids: NativeIds::default(),
            realm: Realm::default(),
            known: known::JsKnown::default(),
        }
    }
}

impl EdgeVisitable for JSRuntime {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        self.realm.visit_edges(visitor);
        self.known.visit_edges(visitor);
    }
}

fn throw_type_error_native<'h>(
    ctx: HostCtx<'h>,
    _call: CallInfo<'_>,
    _args: Args,
) -> vm_core::Result<Value<'h>> {
    let HostCtx { heap, state, .. } = ctx;
    bail!(heap, state, VmError::InvalidOperandType)
}

fn install_throw_type_error(
    vm: &VM,
    heap: &mut Heap,
    scope: &HandleScope<'_>,
    state: &JSRuntime,
    throw_index: NativeIndex,
) {
    let empty = heap.known().strings.empty.get_handle(heap, scope);
    let empty_str = vm.interner().intern_str(heap, scope, "");
    let length_key = heap.known().strings.length.get_handle(heap, scope);
    let name_key = heap.known().strings.name.get_handle(heap, scope);
    let fn_map = state.realm.callable_map.get_handle(heap, scope);
    let throw_type_error = Object::native_function(vm, heap, scope, throw_index, 0, None, fn_map);
    for (key, value) in [
        (length_key, scope.handle(Smi::new(0).into_value())),
        (name_key, empty.erase()),
    ] {
        Object::define_own_property_ordinary(
            heap,
            scope,
            throw_type_error,
            key,
            PropertyDescriptor::from_flags(value, SlotFlags::VALUE),
        );
    }
    if let Some(info) = throw_type_error.get(heap).callable_info(heap) {
        info.set_name(heap, Some(empty_str.get(heap)));
    }
    Object::prevent_extensions_ordinary(heap, scope, throw_type_error);
    state
        .known
        .throw_type_error
        .init_value(throw_type_error.get(heap));
}

pub fn register_builtin_natives(vm: &mut VM) -> BuiltinIndices {
    let mut ids = BuiltinIndices::default();
    array::register(vm, &mut ids);
    boolean::register(vm, &mut ids);
    date::register(vm, &mut ids);
    error::register(vm, &mut ids);
    function::register(vm, &mut ids);
    global::register(vm, &mut ids);
    math::register(vm, &mut ids);
    number::register(vm, &mut ids);
    object::register(vm, &mut ids);
    proxy::register(vm, &mut ids);
    string::register(vm, &mut ids);
    symbol::register(vm, &mut ids);
    ids
}

#[derive(Default)]
pub struct BuiltinIndices {
    pub eval: NativeIndex,
    pub string: NativeIndex,
    pub string_value_of: NativeIndex,
    pub string_to_string: NativeIndex,
    pub string_index_of: NativeIndex,
    pub string_includes: NativeIndex,
    pub string_starts_with: NativeIndex,
    pub string_ends_with: NativeIndex,
    pub reference_error: NativeIndex,
    pub range_error: NativeIndex,
    pub syntax_error: NativeIndex,
    pub eval_error: NativeIndex,
    pub uri_error: NativeIndex,
    pub function_to_string: NativeIndex,
    pub object_to_string: NativeIndex,
    pub number: NativeIndex,
    pub number_is_finite: NativeIndex,
    pub number_is_integer: NativeIndex,
    pub number_is_nan: NativeIndex,
    pub number_is_safe_integer: NativeIndex,
    pub number_value_of: NativeIndex,
    pub number_to_string: NativeIndex,
    pub number_to_exponential: NativeIndex,
    pub number_to_locale_string: NativeIndex,
    pub boolean: NativeIndex,
    pub boolean_value_of: NativeIndex,
    pub boolean_to_string: NativeIndex,
    pub error: NativeIndex,
    pub type_error: NativeIndex,
    pub error_is_error: NativeIndex,
    pub error_to_string: NativeIndex,
    pub object: NativeIndex,
    pub object_create: NativeIndex,
    pub object_define_properties: NativeIndex,
    pub object_get_prototype_of: NativeIndex,
    pub object_set_prototype_of: NativeIndex,
    pub array: NativeIndex,
    pub is_nan: NativeIndex,
    pub is_finite: NativeIndex,
    pub parse_int: NativeIndex,
    pub parse_float: NativeIndex,
    pub array_values: NativeIndex,
    pub array_push: NativeIndex,
    pub array_pop: NativeIndex,
    pub array_map: NativeIndex,
    pub array_reduce: NativeIndex,
    pub array_for_each: NativeIndex,
    pub math_log: NativeIndex,
    pub math_pow: NativeIndex,
    pub number_to_fixed: NativeIndex,
    pub number_to_precision: NativeIndex,
    pub date: NativeIndex,
    pub date_now: NativeIndex,
    pub date_value_of: NativeIndex,
    pub date_get_time: NativeIndex,
    pub date_get_date: NativeIndex,
    pub date_get_day: NativeIndex,
    pub date_get_full_year: NativeIndex,
    pub date_get_hours: NativeIndex,
    pub date_get_milliseconds: NativeIndex,
    pub date_get_minutes: NativeIndex,
    pub date_get_month: NativeIndex,
    pub date_get_seconds: NativeIndex,
    pub date_get_timezone_offset: NativeIndex,
    pub date_get_utc_date: NativeIndex,
    pub date_get_utc_day: NativeIndex,
    pub date_get_utc_full_year: NativeIndex,
    pub date_get_utc_hours: NativeIndex,
    pub date_get_utc_milliseconds: NativeIndex,
    pub date_get_utc_minutes: NativeIndex,
    pub date_get_utc_month: NativeIndex,
    pub date_get_utc_seconds: NativeIndex,
    pub date_get_year: NativeIndex,
    pub date_set_date: NativeIndex,
    pub date_set_full_year: NativeIndex,
    pub date_set_hours: NativeIndex,
    pub date_set_milliseconds: NativeIndex,
    pub date_set_minutes: NativeIndex,
    pub date_set_month: NativeIndex,
    pub date_set_seconds: NativeIndex,
    pub date_set_time: NativeIndex,
    pub date_set_utc_date: NativeIndex,
    pub date_set_utc_full_year: NativeIndex,
    pub date_set_utc_hours: NativeIndex,
    pub date_set_utc_milliseconds: NativeIndex,
    pub date_set_utc_minutes: NativeIndex,
    pub date_set_utc_month: NativeIndex,
    pub date_set_utc_seconds: NativeIndex,
    pub date_set_year: NativeIndex,
    pub date_to_string: NativeIndex,
    pub date_to_iso_string: NativeIndex,
    pub date_to_json: NativeIndex,
    pub date_to_gmt_string: NativeIndex,
    pub date_parse: NativeIndex,
    pub print: NativeIndex,
    pub performance_now: NativeIndex,
    pub array_iterator_next: NativeIndex,
    pub array_iterator_symbol_iterator: NativeIndex,
    pub symbol: NativeIndex,
    pub symbol_description: NativeIndex,
    pub symbol_to_string: NativeIndex,
    pub symbol_value_of: NativeIndex,
    pub symbol_to_primitive: NativeIndex,
    pub symbol_for: NativeIndex,
    pub symbol_key_for: NativeIndex,
    pub object_has_own_property: NativeIndex,
    pub object_is: NativeIndex,
    pub object_property_is_enumerable: NativeIndex,
    pub object_proto_get: NativeIndex,
    pub object_proto_set: NativeIndex,
    pub object_get_own_property_names: NativeIndex,
    pub object_get_own_property_descriptor: NativeIndex,
    pub object_define_property: NativeIndex,
    pub function_bind: NativeIndex,
    pub function_call: NativeIndex,
    pub function_apply: NativeIndex,
    pub function_constructor: NativeIndex,
    pub array_is_array: NativeIndex,
    pub proxy: NativeIndex,
    pub proxy_revocable: NativeIndex,
    pub proxy_revoke: NativeIndex,
    pub object_prevent_extensions: NativeIndex,
    pub object_is_extensible: NativeIndex,
    pub object_seal: NativeIndex,
    pub object_freeze: NativeIndex,
    pub object_is_frozen: NativeIndex,
    pub object_is_sealed: NativeIndex,
    pub math_sqrt: NativeIndex,
    pub math_sin: NativeIndex,
    pub math_cos: NativeIndex,
    pub math_tan: NativeIndex,
    pub math_asin: NativeIndex,
    pub math_acos: NativeIndex,
    pub math_atan: NativeIndex,
    pub math_atan2: NativeIndex,
    pub math_abs: NativeIndex,
    pub math_floor: NativeIndex,
    pub math_ceil: NativeIndex,
    pub math_trunc: NativeIndex,
    pub math_round: NativeIndex,
    pub math_min: NativeIndex,
    pub math_max: NativeIndex,
    pub math_random: NativeIndex,
    pub console_log: NativeIndex,
    pub array_join: NativeIndex,
    pub array_to_string: NativeIndex,
    pub array_slice: NativeIndex,
    pub array_sort: NativeIndex,
    pub array_at: NativeIndex,
    pub array_includes: NativeIndex,
    pub array_index_of: NativeIndex,
    pub array_last_index_of: NativeIndex,
    pub array_fill: NativeIndex,
    pub array_reverse: NativeIndex,
    pub array_shift: NativeIndex,
    pub array_unshift: NativeIndex,
    pub array_of: NativeIndex,
}

/// Install one NativeError class: constructor, prototype, and [[ErrorData]] map.
type ErrorClass<'s> = (Handle<'s, Object>, Handle<'s, Object>, Handle<'s, Map>);

#[allow(clippy::too_many_arguments)]
fn install_constructor<'s>(
    vm: &VM,
    heap: &mut Heap,
    scope: &'s HandleScope<'_>,
    state: &JSRuntime,
    index: NativeIndex,
    name: &str,
    proto_parent: Handle<'_, Object>,
    wrapper: Option<Handle<'_, Dynamic>>,
    length: u32,
) -> (Handle<'s, Object>, Handle<'s, Object>) {
    let ctor_map = state.realm.constructor_map.get_handle(heap, scope);
    let fn_obj = Object::native_function(vm, heap, scope, index, length, Some(name), ctor_map);

    let kind = match wrapper {
        Some(_) => MapKind::OBJECT
            .union(MapKind::EXTENDABLE)
            .union(MapKind::PRIMITIVE_WRAPPER),
        None => MapKind::OBJECT.union(MapKind::EXTENDABLE),
    };
    let map = heap.alloc_handle(
        scope,
        MapInit::object(kind, &[], proto_parent.erase())
            .with_internal_slots(usize::from(wrapper.is_some())),
    );
    let mut init = ObjectInit::new(map);
    if let Some(v) = wrapper {
        let slots = heap.alloc_handle(scope, FixedArrayInit::new(scope.stage(&[v.get(heap)])));
        init = init.with_slots(slots);
    }
    let proto = heap.alloc_handle(scope, init);

    let constructor_name = heap.known().strings.constructor.get_handle(heap, scope);
    Object::define_own_property_ordinary(
        heap,
        scope,
        proto,
        constructor_name,
        PropertyDescriptor::method(fn_obj.erase()),
    );
    let prototype_name = heap.known().strings.prototype.get_handle(heap, scope);
    Object::define_own_property_ordinary(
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

    let global = state.realm.global_object.get_handle(heap, scope);
    Object::install_data(
        vm,
        heap,
        scope,
        global,
        name,
        fn_obj.erase(),
        SlotFlags::METHOD,
    );
    (fn_obj, proto)
}

fn install_error_class<'s>(
    vm: &VM,
    heap: &mut Heap,
    scope: &'s HandleScope<'_>,
    state: &JSRuntime,
    index: NativeIndex,
    class: &str,
    parent: Handle<'_, Object>,
) -> ErrorClass<'s> {
    let (constructor, prototype) =
        install_constructor(vm, heap, scope, state, index, class, parent, None, 1);
    let name = vm.interner().intern_str(heap, scope, class);
    let name_key = heap.known().strings.name.get_handle(heap, scope);
    Object::define_own_property_ordinary(
        heap,
        scope,
        prototype,
        name_key,
        PropertyDescriptor::from_flags(name.erase(), SlotFlags::METHOD),
    );
    let message_key = heap.known().strings.message.get_handle(heap, scope);
    let empty = scope.handle(heap.known().strings.empty.get(heap).erase());
    Object::define_own_property_ordinary(
        heap,
        scope,
        prototype,
        message_key,
        PropertyDescriptor::from_flags(empty, SlotFlags::METHOD),
    );
    let map = heap.alloc_handle(
        scope,
        MapInit::object(
            MapKind::OBJECT
                .union(MapKind::EXTENDABLE)
                .union(MapKind::ERROR),
            &[],
            prototype.erase(),
        ),
    );
    (constructor, prototype, map)
}

/// Build the builtin objects and install them on the global object.
pub fn install_builtins(vm: &VM, heap: &mut Heap, scope: &HandleScope<'_>, state: &JSRuntime) {
    let idx = &state.indices;
    let known = vm.known();
    let wks = &known.strings;
    let wks_empty: Handle<'_, Dynamic> = scope.handle(wks.empty.get(heap).erase());
    let wks_length: Handle<'_, SlotName> = scope.handle(wks.length.get(heap));
    let wks_constructor: Handle<'_, SlotName> = scope.handle(wks.constructor.get(heap));
    let wks_prototype: Handle<'_, SlotName> = scope.handle(wks.prototype.get(heap));
    let fn_map = state.realm.callable_map.get_handle(heap, scope);
    let ctor_map = state.realm.constructor_map.get_handle(heap, scope);

    // `parseInt`/`parseFloat` are single intrinsic function objects shared
    // by the global object and `Number` (ES 21.1.2.13).
    let parse_float_fn = Object::native_function(
        vm,
        heap,
        &scope,
        idx.parse_float,
        1,
        Some("parseFloat"),
        fn_map,
    );
    let parse_int_fn =
        Object::native_function(vm, heap, &scope, idx.parse_int, 2, Some("parseInt"), fn_map);

    // ---- Number ----------------------------------------------------------
    let object_prototype = state.realm.object_prototype.get_handle(heap, &scope);
    let number_zero: Handle<'_, Dynamic> = scope.handle(Smi::new(0).into_value());
    let (number_fn, number_proto) = install_constructor(
        vm,
        heap,
        &scope,
        state,
        idx.number,
        "Number",
        object_prototype,
        Some(number_zero),
        1,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        number_proto,
        "valueOf",
        idx.number_value_of,
        0,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        number_proto,
        "toString",
        idx.number_to_string,
        1,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        number_proto,
        "toExponential",
        idx.number_to_exponential,
        1,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        number_proto,
        "toFixed",
        idx.number_to_fixed,
        1,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        number_proto,
        "toLocaleString",
        idx.number_to_locale_string,
        0,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        number_proto,
        "toPrecision",
        idx.number_to_precision,
        1,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        number_fn,
        "isFinite",
        idx.number_is_finite,
        1,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        number_fn,
        "isInteger",
        idx.number_is_integer,
        1,
    );
    state.install_method(vm, heap, &scope, number_fn, "isNaN", idx.number_is_nan, 1);
    state.install_method(
        vm,
        heap,
        &scope,
        number_fn,
        "isSafeInteger",
        idx.number_is_safe_integer,
        1,
    );
    for (name, value) in [("parseFloat", parse_float_fn), ("parseInt", parse_int_fn)] {
        Object::install_data(
            vm,
            heap,
            scope,
            number_fn,
            name,
            value.erase(),
            SlotFlags::METHOD,
        );
    }
    // static data properties on the Number constructor
    for (name, value) in [
        ("POSITIVE_INFINITY", f64::INFINITY),
        ("NEGATIVE_INFINITY", f64::NEG_INFINITY),
        ("MAX_VALUE", f64::MAX),
        ("MIN_VALUE", 5e-324),
        ("NaN", f64::NAN),
        ("EPSILON", f64::EPSILON),
        ("MAX_SAFE_INTEGER", 9_007_199_254_740_991.0),
        ("MIN_SAFE_INTEGER", -9_007_199_254_740_991.0),
    ] {
        let v = heap.alloc_handle(scope, FloatInit(value));
        Object::install_data(
            vm,
            heap,
            scope,
            number_fn,
            name,
            v.erase(),
            SlotFlags::VALUE,
        );
    }
    state.realm.smi_traits.init_value(number_proto.get(heap));
    state
        .realm
        .integer_traits
        .init_value(number_proto.get(heap));
    state.realm.float_traits.init_value(number_proto.get(heap));
    state.realm.number_traits.init_value(number_proto.get(heap));
    let number_wrapper_map = heap.alloc(
        MapInit::object(
            MapKind::OBJECT
                .union(MapKind::EXTENDABLE)
                .union(MapKind::PRIMITIVE_WRAPPER),
            &[],
            number_proto.erase(),
        )
        .with_internal_slots(1),
    );
    state
        .known
        .number_wrapper_map
        .init_value(number_wrapper_map);
    let _ = number_fn;

    // ---- Boolean ----------------------------------------------------------
    let boolean_false: Handle<'_, Dynamic> = known.false_object.get_handle(heap, &scope).erase();
    let (_, boolean_proto) = install_constructor(
        vm,
        heap,
        &scope,
        state,
        idx.boolean,
        "Boolean",
        object_prototype,
        Some(boolean_false),
        1,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        boolean_proto,
        "valueOf",
        idx.boolean_value_of,
        0,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        boolean_proto,
        "toString",
        idx.boolean_to_string,
        0,
    );
    state.realm.bool_traits.init_value(boolean_proto.get(heap));
    let boolean_wrapper_map = heap.alloc(
        MapInit::object(
            MapKind::OBJECT
                .union(MapKind::EXTENDABLE)
                .union(MapKind::PRIMITIVE_WRAPPER),
            &[],
            boolean_proto.erase(),
        )
        .with_internal_slots(1),
    );
    state
        .known
        .boolean_wrapper_map
        .init_value(boolean_wrapper_map);

    // ---- String -----------------------------------------------------------
    let (_, string_proto) = install_constructor(
        vm,
        heap,
        &scope,
        state,
        idx.string,
        "String",
        object_prototype,
        Some(wks_empty),
        1,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        string_proto,
        "valueOf",
        idx.string_value_of,
        0,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        string_proto,
        "toString",
        idx.string_to_string,
        0,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        string_proto,
        "indexOf",
        idx.string_index_of,
        1,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        string_proto,
        "includes",
        idx.string_includes,
        1,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        string_proto,
        "startsWith",
        idx.string_starts_with,
        1,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        string_proto,
        "endsWith",
        idx.string_ends_with,
        1,
    );
    state.realm.string_traits.init_value(string_proto.get(heap));
    let string_wrapper_map = heap.alloc(
        MapInit::object(
            MapKind::OBJECT
                .union(MapKind::EXTENDABLE)
                .union(MapKind::PRIMITIVE_WRAPPER),
            &[],
            string_proto.erase(),
        )
        .with_internal_slots(1),
    );
    state
        .known
        .string_wrapper_map
        .init_value(string_wrapper_map);

    // ---- Error / TypeError / ReferenceError / RangeError / SyntaxError ------
    let (error_fn, error_proto, error_map) = install_error_class(
        vm,
        heap,
        &scope,
        state,
        idx.error,
        "Error",
        object_prototype,
    );
    state.known.error_map.init_value(error_map.get(heap));
    state.install_method(
        vm,
        heap,
        &scope,
        error_proto,
        "toString",
        idx.error_to_string,
        0,
    );

    let (_, _, type_error_map) = install_error_class(
        vm,
        heap,
        &scope,
        state,
        idx.type_error,
        "TypeError",
        error_proto,
    );
    state
        .known
        .type_error_map
        .init_value(type_error_map.get(heap));

    let (_, _, reference_error_map) = install_error_class(
        vm,
        heap,
        &scope,
        state,
        idx.reference_error,
        "ReferenceError",
        error_proto,
    );
    state
        .known
        .reference_error_map
        .init_value(reference_error_map.get(heap));

    let (_, _, range_error_map) = install_error_class(
        vm,
        heap,
        &scope,
        state,
        idx.range_error,
        "RangeError",
        error_proto,
    );
    state
        .known
        .range_error_map
        .init_value(range_error_map.get(heap));

    let (_, _, syntax_error_map) = install_error_class(
        vm,
        heap,
        &scope,
        state,
        idx.syntax_error,
        "SyntaxError",
        error_proto,
    );
    state
        .known
        .syntax_error_map
        .init_value(syntax_error_map.get(heap));

    let (_, _, eval_error_map) = install_error_class(
        vm,
        heap,
        &scope,
        state,
        idx.eval_error,
        "EvalError",
        error_proto,
    );
    state
        .known
        .eval_error_map
        .init_value(eval_error_map.get(heap));

    let (_, _, uri_error_map) = install_error_class(
        vm,
        heap,
        &scope,
        state,
        idx.uri_error,
        "URIError",
        error_proto,
    );
    state
        .known
        .uri_error_map
        .init_value(uri_error_map.get(heap));

    let mut error_map_slots = [error_map.get(heap).erase(); ErrorKind::COUNT];
    error_map_slots[ErrorKind::Error.index()] = error_map.get(heap).erase();
    error_map_slots[ErrorKind::Eval.index()] = eval_error_map.get(heap).erase();
    error_map_slots[ErrorKind::Range.index()] = range_error_map.get(heap).erase();
    error_map_slots[ErrorKind::Reference.index()] = reference_error_map.get(heap).erase();
    error_map_slots[ErrorKind::Syntax.index()] = syntax_error_map.get(heap).erase();
    error_map_slots[ErrorKind::Type.index()] = type_error_map.get(heap).erase();
    error_map_slots[ErrorKind::Uri.index()] = uri_error_map.get(heap).erase();
    let error_maps = heap.alloc(FixedArrayInit::new(scope.stage(&error_map_slots)));
    state.realm.error_maps.init_value(error_maps);

    state.install_method(vm, heap, &scope, error_fn, "isError", idx.error_is_error, 1);

    // ---- Function (constructor: dynamic bodies via eval, ES 20.2.1) --------
    let function_prototype = state.realm.callable_traits.get_handle(heap, scope);
    let function_fn = Object::native_function(
        vm,
        heap,
        scope,
        idx.function_constructor,
        1,
        Some("Function"),
        ctor_map,
    );
    Object::define_own_property_ordinary(
        heap,
        scope,
        function_prototype,
        wks_constructor,
        PropertyDescriptor::from_flags(function_fn.erase(), SlotFlags::METHOD),
    );
    Object::define_own_property_ordinary(
        heap,
        scope,
        function_fn,
        wks_prototype,
        PropertyDescriptor::from_flags(function_prototype.erase(), SlotFlags::VALUE),
    );
    let global = state.realm.global_object.get_handle(heap, scope);
    Object::install_data(
        vm,
        heap,
        scope,
        global,
        "Function",
        function_fn.erase(),
        SlotFlags::METHOD,
    );

    let bound_kind = MapKind::OBJECT
        .union(MapKind::EXTENDABLE)
        .union(MapKind::CALLABLE)
        .union(MapKind::BOUND);
    let bound_map = heap
        .alloc(MapInit::object(bound_kind, &[], function_prototype.erase()).with_internal_slots(3));
    state.known.bound_function_map.init_value(bound_map);
    let bound_constructor_map = heap.alloc(
        MapInit::object(
            bound_kind.union(MapKind::CONSTRUCTOR),
            &[],
            function_prototype.erase(),
        )
        .with_internal_slots(3),
    );
    state
        .known
        .bound_constructor_map
        .init_value(bound_constructor_map);

    // ---- Function.prototype toString/call/apply/bind ------------------------
    state.install_method(
        vm,
        heap,
        &scope,
        function_prototype,
        "toString",
        idx.function_to_string,
        0,
    );
    // call/apply are plain (non-constructor) runtime functions
    state.install_method(
        vm,
        heap,
        &scope,
        function_prototype,
        "call",
        idx.function_call,
        1,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        function_prototype,
        "apply",
        idx.function_apply,
        2,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        function_prototype,
        "bind",
        idx.function_bind,
        1,
    );
    // ---- eval -------------------------------------------------------------
    let eval_fn = Object::native_function(vm, heap, scope, idx.eval, 1, Some("eval"), fn_map);
    state.known.eval_function.init_value(eval_fn.get(heap));
    Object::install_data(
        vm,
        heap,
        scope,
        global,
        "eval",
        eval_fn.erase(),
        SlotFlags::METHOD,
    );

    // ---- globalThis -------------------------------------------------------
    Object::install_data(
        vm,
        heap,
        scope,
        global,
        "globalThis",
        global.erase(),
        SlotFlags::METHOD,
    );

    // ---- Object.prototype.toString/hasOwnProperty/propertyIsEnumerable ------
    let object_to_string_fn = Object::native_function(
        vm,
        heap,
        scope,
        idx.object_to_string,
        0,
        Some("toString"),
        fn_map,
    );
    state
        .known
        .object_to_string
        .init_value(object_to_string_fn.get(heap));
    let object_to_string_name = known.strings.to_string.get_handle(heap, scope);
    Object::define_own_property_ordinary(
        heap,
        scope,
        object_prototype,
        object_to_string_name,
        PropertyDescriptor::from_flags(object_to_string_fn.erase(), SlotFlags::METHOD),
    );
    state.install_method(
        vm,
        heap,
        &scope,
        object_prototype,
        "hasOwnProperty",
        idx.object_has_own_property,
        1,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        object_prototype,
        "propertyIsEnumerable",
        idx.object_property_is_enumerable,
        1,
    );
    let proto_get =
        Object::native_function(vm, heap, scope, idx.object_proto_get, 0, None, fn_map).erase();
    let proto_set =
        Object::native_function(vm, heap, scope, idx.object_proto_set, 1, None, fn_map).erase();
    let proto_name = vm.interner().intern_str(heap, scope, "__proto__").as_name();
    Object::define_own_property_ordinary(
        heap,
        scope,
        object_prototype,
        proto_name,
        PropertyDescriptor::Accessor {
            get: proto_get,
            set: proto_set,
            enumerable: false,
            configurable: true,
        },
    );

    // ---- Object / isNaN -----------------------------------------------------
    // %Object.prototype% already exists from bootstrap; link the
    // constructor to it (like Array below)
    let object_fn =
        Object::native_function(vm, heap, scope, idx.object, 1, Some("Object"), ctor_map);
    Object::define_own_property_ordinary(
        heap,
        scope,
        object_prototype,
        wks_constructor,
        PropertyDescriptor::from_flags(object_fn.erase(), SlotFlags::METHOD),
    );
    Object::define_own_property_ordinary(
        heap,
        scope,
        object_fn,
        wks_prototype,
        PropertyDescriptor::from_flags(object_prototype.erase(), SlotFlags::VALUE),
    );
    Object::install_data(
        vm,
        heap,
        scope,
        global,
        "Object",
        object_fn.erase(),
        SlotFlags::METHOD,
    );
    state.install_method(vm, heap, &scope, object_fn, "create", idx.object_create, 2);
    state.install_method(
        vm,
        heap,
        &scope,
        object_fn,
        "getPrototypeOf",
        idx.object_get_prototype_of,
        1,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        object_fn,
        "getOwnPropertyNames",
        idx.object_get_own_property_names,
        1,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        object_fn,
        "getOwnPropertyDescriptor",
        idx.object_get_own_property_descriptor,
        2,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        object_fn,
        "defineProperty",
        idx.object_define_property,
        3,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        object_fn,
        "defineProperties",
        idx.object_define_properties,
        2,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        object_fn,
        "setPrototypeOf",
        idx.object_set_prototype_of,
        2,
    );

    // ---- Array ---------------------------------------------------------------
    // %Array.prototype% already exists from bootstrap (an array object
    // whose prototype is %Object.prototype%); just link the constructor
    let array_fn = Object::native_function(vm, heap, scope, idx.array, 1, Some("Array"), ctor_map);
    state.known.array_constructor.init_value(array_fn.get(heap));
    let array_prototype = state.realm.array_prototype.get_handle(heap, scope);
    Object::define_own_property_ordinary(
        heap,
        scope,
        array_prototype,
        wks_constructor,
        PropertyDescriptor::from_flags(array_fn.erase(), SlotFlags::METHOD),
    );
    // ES 23.1.2.5: non-writable, non-enumerable, non-configurable.
    Object::define_own_property_ordinary(
        heap,
        scope,
        array_fn,
        wks_prototype,
        PropertyDescriptor::from_flags(array_prototype.erase(), SlotFlags::VALUE),
    );
    Object::install_data(
        vm,
        heap,
        scope,
        global,
        "Array",
        array_fn.erase(),
        SlotFlags::METHOD,
    );

    state.install_method(vm, heap, &scope, array_prototype, "push", idx.array_push, 1);
    state.install_method(vm, heap, &scope, array_prototype, "pop", idx.array_pop, 0);
    state.install_method(vm, heap, &scope, array_prototype, "map", idx.array_map, 1);
    state.install_method(
        vm,
        heap,
        &scope,
        array_prototype,
        "reduce",
        idx.array_reduce,
        1,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        array_prototype,
        "forEach",
        idx.array_for_each,
        1,
    );
    state.install_method(vm, heap, &scope, array_prototype, "join", idx.array_join, 1);
    state.install_method(
        vm,
        heap,
        &scope,
        array_prototype,
        "slice",
        idx.array_slice,
        2,
    );
    state.install_method(vm, heap, &scope, array_prototype, "sort", idx.array_sort, 1);
    state.install_method(vm, heap, &scope, array_prototype, "at", idx.array_at, 1);
    state.install_method(
        vm,
        heap,
        &scope,
        array_prototype,
        "includes",
        idx.array_includes,
        1,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        array_prototype,
        "indexOf",
        idx.array_index_of,
        1,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        array_prototype,
        "lastIndexOf",
        idx.array_last_index_of,
        1,
    );
    state.install_method(vm, heap, &scope, array_prototype, "fill", idx.array_fill, 1);
    state.install_method(
        vm,
        heap,
        &scope,
        array_prototype,
        "reverse",
        idx.array_reverse,
        0,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        array_prototype,
        "shift",
        idx.array_shift,
        0,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        array_prototype,
        "unshift",
        idx.array_unshift,
        1,
    );
    state.install_method(vm, heap, &scope, array_fn, "of", idx.array_of, 0);
    state.install_method(
        vm,
        heap,
        &scope,
        array_prototype,
        "toString",
        idx.array_to_string,
        0,
    );

    let zero = scope.handle(Smi::new(0).into_value());
    Object::define_own_property_ordinary(
        heap,
        scope,
        array_prototype,
        wks_length,
        PropertyDescriptor::from_flags(zero, SlotFlags::WRITABLE),
    );

    let date_fn = Object::native_function(vm, heap, scope, idx.date, 7, Some("Date"), ctor_map);
    let date_prototype = scope
        .cast::<Object>(heap, state.known.date_prototype.get(heap).erase())
        .expect("date prototype is an object");
    Object::define_own_property_ordinary(
        heap,
        scope,
        date_prototype,
        wks_constructor,
        PropertyDescriptor::from_flags(date_fn.erase(), SlotFlags::METHOD),
    );
    Object::define_own_property_ordinary(
        heap,
        scope,
        date_fn,
        wks_prototype,
        PropertyDescriptor::from_flags(date_prototype.erase(), SlotFlags::VALUE),
    );
    state.install_method(
        vm,
        heap,
        &scope,
        date_prototype,
        "valueOf",
        idx.date_value_of,
        0,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        date_prototype,
        "getTime",
        idx.date_get_time,
        0,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        date_prototype,
        "getDate",
        idx.date_get_date,
        0,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        date_prototype,
        "getDay",
        idx.date_get_day,
        0,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        date_prototype,
        "getFullYear",
        idx.date_get_full_year,
        0,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        date_prototype,
        "getHours",
        idx.date_get_hours,
        0,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        date_prototype,
        "getMilliseconds",
        idx.date_get_milliseconds,
        0,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        date_prototype,
        "getMinutes",
        idx.date_get_minutes,
        0,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        date_prototype,
        "getMonth",
        idx.date_get_month,
        0,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        date_prototype,
        "getSeconds",
        idx.date_get_seconds,
        0,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        date_prototype,
        "getTimezoneOffset",
        idx.date_get_timezone_offset,
        0,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        date_prototype,
        "getUTCDate",
        idx.date_get_utc_date,
        0,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        date_prototype,
        "getUTCDay",
        idx.date_get_utc_day,
        0,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        date_prototype,
        "getUTCFullYear",
        idx.date_get_utc_full_year,
        0,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        date_prototype,
        "getUTCHours",
        idx.date_get_utc_hours,
        0,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        date_prototype,
        "getUTCMilliseconds",
        idx.date_get_utc_milliseconds,
        0,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        date_prototype,
        "getUTCMinutes",
        idx.date_get_utc_minutes,
        0,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        date_prototype,
        "getUTCMonth",
        idx.date_get_utc_month,
        0,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        date_prototype,
        "getUTCSeconds",
        idx.date_get_utc_seconds,
        0,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        date_prototype,
        "getYear",
        idx.date_get_year,
        0,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        date_prototype,
        "setDate",
        idx.date_set_date,
        1,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        date_prototype,
        "setFullYear",
        idx.date_set_full_year,
        3,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        date_prototype,
        "setHours",
        idx.date_set_hours,
        4,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        date_prototype,
        "setMilliseconds",
        idx.date_set_milliseconds,
        1,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        date_prototype,
        "setMinutes",
        idx.date_set_minutes,
        3,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        date_prototype,
        "setMonth",
        idx.date_set_month,
        2,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        date_prototype,
        "setSeconds",
        idx.date_set_seconds,
        2,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        date_prototype,
        "setTime",
        idx.date_set_time,
        1,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        date_prototype,
        "setUTCDate",
        idx.date_set_utc_date,
        1,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        date_prototype,
        "setUTCFullYear",
        idx.date_set_utc_full_year,
        3,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        date_prototype,
        "setUTCHours",
        idx.date_set_utc_hours,
        4,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        date_prototype,
        "setUTCMilliseconds",
        idx.date_set_utc_milliseconds,
        1,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        date_prototype,
        "setUTCMinutes",
        idx.date_set_utc_minutes,
        3,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        date_prototype,
        "setUTCMonth",
        idx.date_set_utc_month,
        2,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        date_prototype,
        "setUTCSeconds",
        idx.date_set_utc_seconds,
        2,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        date_prototype,
        "setYear",
        idx.date_set_year,
        1,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        date_prototype,
        "toString",
        idx.date_to_string,
        0,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        date_prototype,
        "toISOString",
        idx.date_to_iso_string,
        0,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        date_prototype,
        "toJSON",
        idx.date_to_json,
        1,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        date_prototype,
        "toGMTString",
        idx.date_to_gmt_string,
        0,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        date_prototype,
        "toUTCString",
        idx.date_to_gmt_string,
        0,
    );
    state.install_method(vm, heap, scope, date_fn, "parse", idx.date_parse, 1);
    state.install_method(vm, heap, scope, date_fn, "now", idx.date_now, 0);
    Object::install_data(
        vm,
        heap,
        scope,
        global,
        "Date",
        date_fn.erase(),
        SlotFlags::METHOD,
    );

    // Array.isArray
    state.install_method(vm, heap, scope, array_fn, "isArray", idx.array_is_array, 1);

    // ---- Array iteration (the iterator protocol minimum) ---------------------
    // %IteratorPrototype%: @@iterator (returns the receiver)
    let iterator_proto_map = heap.alloc_handle(
        scope,
        MapInit::object(
            MapKind::OBJECT.union(MapKind::EXTENDABLE),
            &[],
            object_prototype.erase(),
        ),
    );
    let iterator_prototype = heap.alloc_handle(scope, ObjectInit::new(iterator_proto_map));
    let sym_iterator_iter = Object::native_function(
        vm,
        heap,
        scope,
        idx.array_iterator_symbol_iterator,
        0,
        Some("[Symbol.iterator]"),
        fn_map,
    );
    let iterator_name = state
        .known
        .iterator_symbol
        .get_handle(heap, scope)
        .as_name();
    Object::define_own_property_ordinary(
        heap,
        scope,
        iterator_prototype,
        iterator_name,
        PropertyDescriptor::from_flags(sym_iterator_iter.erase(), SlotFlags::METHOD),
    );

    // %ArrayIteratorPrototype%: next
    let map = heap.alloc_handle(
        &scope,
        MapInit::object(
            MapKind::OBJECT.union(MapKind::EXTENDABLE),
            &[],
            iterator_prototype.erase(),
        ),
    );
    let array_iterator_prototype = heap.alloc_handle(&scope, ObjectInit::new(map));
    state.install_method(
        vm,
        heap,
        &scope,
        array_iterator_prototype,
        "next",
        idx.array_iterator_next,
        0,
    );

    // Array.prototype.values === Array.prototype[Symbol.iterator]: a
    // runtime returning a fresh array-iterator object
    let values_fn =
        Object::native_function(vm, heap, scope, idx.array_values, 0, Some("values"), fn_map);
    state.known.array_values.init_value(values_fn.get(heap));
    let values_name = known.strings.values.get_handle(heap, scope);
    Object::define_own_property_ordinary(
        heap,
        scope,
        array_prototype,
        values_name,
        PropertyDescriptor::from_flags(values_fn.erase(), SlotFlags::METHOD),
    );
    Object::define_own_property_ordinary(
        heap,
        scope,
        array_prototype,
        iterator_name,
        PropertyDescriptor::from_flags(values_fn.erase(), SlotFlags::METHOD),
    );

    // array-iterator map: slots [iterated array, next index, kind],
    // prototype %ArrayIteratorPrototype%
    let array_iterator_map = heap.alloc_handle(
        scope,
        MapInit::object(
            MapKind::OBJECT.union(MapKind::EXTENDABLE),
            &[],
            array_iterator_prototype.erase(),
        )
        .with_internal_slots(3),
    );

    // iterator-result map: { value, done } both {w+, e+, c+}
    let value_name = known.strings.value.get_handle(heap, &scope);
    let done_name = state.known.strings.done.get_handle(heap, &scope);
    let flags = SlotFlags::WRITABLE
        .union(SlotFlags::CONFIGURABLE)
        .union(SlotFlags::ENUMERABLE);
    let proto = object_prototype.erase();
    let descriptors: [(Handle<'_, SlotName>, SlotFlags, Handle<'_, Dynamic>); 2] = [
        (value_name, flags, scope.handle(Smi::new(0).into_value())),
        (done_name, flags, scope.handle(Smi::new(1).into_value())),
    ];
    let iterator_result_map = heap.alloc_handle(
        scope,
        MapInit::object(
            MapKind::OBJECT.union(MapKind::EXTENDABLE),
            &descriptors,
            proto,
        ),
    );

    // for-in enumerator map: slots [level, keys, index, visited],
    // prototype Object.prototype (it must survive `x in Object.prototype`
    // style probes without special cases; the object is never exposed)
    let for_in_enumerator_map = heap.alloc_handle(
        scope,
        MapInit::object(
            MapKind::OBJECT.union(MapKind::EXTENDABLE),
            &[],
            object_prototype.erase(),
        )
        .with_internal_slots(4),
    );
    state
        .known
        .array_iterator_map
        .init_value(array_iterator_map.get(heap));
    state
        .known
        .array_iterator_prototype
        .init_value(array_iterator_prototype.get(heap));
    state
        .known
        .iterator_result_map
        .init_value(iterator_result_map.get(heap));
    state
        .known
        .for_in_enumerator_map
        .init_value(for_in_enumerator_map.get(heap));

    // ---- Math (namespace object; not callable, not a constructor) --------
    let map = heap.alloc_handle(
        &scope,
        MapInit::object(
            MapKind::OBJECT.union(MapKind::EXTENDABLE),
            &[],
            object_prototype.erase(),
        ),
    );
    let math_object = heap.alloc_handle(&scope, ObjectInit::new(map));
    state.install_method(vm, heap, &scope, math_object, "sqrt", idx.math_sqrt, 1);
    state.install_method(vm, heap, &scope, math_object, "sin", idx.math_sin, 1);
    state.install_method(vm, heap, &scope, math_object, "cos", idx.math_cos, 1);
    state.install_method(vm, heap, &scope, math_object, "tan", idx.math_tan, 1);
    state.install_method(vm, heap, &scope, math_object, "asin", idx.math_asin, 1);
    state.install_method(vm, heap, &scope, math_object, "acos", idx.math_acos, 1);
    state.install_method(vm, heap, &scope, math_object, "atan", idx.math_atan, 1);
    state.install_method(vm, heap, &scope, math_object, "atan2", idx.math_atan2, 2);
    state.install_method(vm, heap, &scope, math_object, "log", idx.math_log, 1);
    state.install_method(vm, heap, &scope, math_object, "pow", idx.math_pow, 2);
    state.install_method(vm, heap, &scope, math_object, "abs", idx.math_abs, 1);
    state.install_method(vm, heap, &scope, math_object, "floor", idx.math_floor, 1);
    state.install_method(vm, heap, &scope, math_object, "ceil", idx.math_ceil, 1);
    state.install_method(vm, heap, &scope, math_object, "trunc", idx.math_trunc, 1);
    state.install_method(vm, heap, &scope, math_object, "round", idx.math_round, 1);
    state.install_method(vm, heap, &scope, math_object, "min", idx.math_min, 2);
    state.install_method(vm, heap, &scope, math_object, "max", idx.math_max, 2);
    state.install_method(vm, heap, &scope, math_object, "random", idx.math_random, 0);
    for (name, value) in [
        ("E", std::f64::consts::E),
        ("LN10", std::f64::consts::LN_10),
        ("LN2", std::f64::consts::LN_2),
        ("LOG2E", std::f64::consts::LOG2_E),
        ("LOG10E", std::f64::consts::LOG10_E),
        ("PI", std::f64::consts::PI),
        ("SQRT1_2", std::f64::consts::FRAC_1_SQRT_2),
        ("SQRT2", std::f64::consts::SQRT_2),
    ] {
        let v = heap.alloc_handle(scope, FloatInit(value));
        Object::install_data(
            vm,
            heap,
            scope,
            math_object,
            name,
            v.erase(),
            SlotFlags::VALUE,
        );
    }
    Object::install_data(
        vm,
        heap,
        scope,
        global,
        "Math",
        math_object.erase(),
        SlotFlags::METHOD,
    );

    // ---- console (namespace object; shell convenience, not ES) -----------
    let map = heap.alloc_handle(
        scope,
        MapInit::object(
            MapKind::OBJECT.union(MapKind::EXTENDABLE),
            &[],
            object_prototype.erase(),
        ),
    );
    let console_object = heap.alloc_handle(scope, ObjectInit::new(map));
    state.install_method(vm, heap, scope, console_object, "log", idx.console_log, 0);
    Object::install_data(
        vm,
        heap,
        scope,
        global,
        "console",
        console_object.erase(),
        SlotFlags::METHOD,
    );

    state.install_method(vm, heap, scope, global, "isNaN", idx.is_nan, 1);
    state.install_method(vm, heap, scope, global, "isFinite", idx.is_finite, 1);
    Object::install_data(
        vm,
        heap,
        scope,
        global,
        "parseFloat",
        parse_float_fn.erase(),
        SlotFlags::METHOD,
    );
    Object::install_data(
        vm,
        heap,
        scope,
        global,
        "parseInt",
        parse_int_fn.erase(),
        SlotFlags::METHOD,
    );

    // ---- print / performance (shell conveniences; not ES) --------------------
    state.install_method(vm, heap, scope, global, "print", idx.print, 0);

    let map = heap.alloc_handle(
        scope,
        MapInit::object(
            MapKind::OBJECT.union(MapKind::EXTENDABLE),
            &[],
            object_prototype.erase(),
        ),
    );
    let performance_object = heap.alloc_handle(scope, ObjectInit::new(map));
    state.install_method(
        vm,
        heap,
        scope,
        performance_object,
        "now",
        idx.performance_now,
        0,
    );
    Object::install_data(
        vm,
        heap,
        scope,
        global,
        "performance",
        performance_object.erase(),
        SlotFlags::METHOD,
    );

    // ---- Symbol -----------------------------------------------------------
    // `new Symbol()` throws from the constructor body (ES 20.4.1.1 step 1),
    // so the function itself carries [[Construct]].
    let symbol_fn =
        Object::native_function(vm, heap, scope, idx.symbol, 0, Some("Symbol"), ctor_map);
    Object::install_data(
        vm,
        heap,
        scope,
        global,
        "Symbol",
        symbol_fn.erase(),
        SlotFlags::METHOD,
    );

    // %Symbol.prototype% is ordinary; Symbol instances use the wrapper
    // map below with [[SymbolData]] in slot 0.
    let symbol_prototype_map = heap.alloc_handle(
        &scope,
        MapInit::object(
            MapKind::OBJECT.union(MapKind::EXTENDABLE),
            &[],
            object_prototype.erase(),
        ),
    );
    let symbol_prototype = heap.alloc_handle(&scope, ObjectInit::new(symbol_prototype_map));
    let symbol_wrapper_map = heap.alloc_handle(
        &scope,
        MapInit::object(
            MapKind::OBJECT
                .union(MapKind::EXTENDABLE)
                .union(MapKind::PRIMITIVE_WRAPPER),
            &[],
            symbol_prototype.erase(),
        )
        .with_internal_slots(1),
    );
    state
        .known
        .symbol_wrapper_map
        .init_value(symbol_wrapper_map.get(heap));
    state
        .known
        .symbol_map
        .get(heap)
        .set_prototype(heap, symbol_prototype.get(heap).erase());

    let hole = known.the_hole.get_handle(heap, &scope).erase();
    state.realm.null_traits.init_value(hole.get(heap));
    state.realm.undefined_traits.init_value(hole.get(heap));

    for (slot, proto) in [
        (&state.realm.smi_identity_map, number_proto.erase()),
        (&state.realm.float_identity_map, number_proto.erase()),
        (&state.realm.string_identity_map, string_proto.erase()),
        (&state.realm.bool_identity_map, boolean_proto.erase()),
        (&state.realm.null_identity_map, hole),
        (&state.realm.undefined_identity_map, hole),
    ] {
        let map = heap.alloc(MapInit::object(MapKind::OBJECT, &[], proto));
        slot.init_value(map);
    }
    // Symbol.prototype is non-writable, non-enumerable, non-configurable.
    Object::define_own_property_ordinary(
        heap,
        scope,
        symbol_fn,
        wks_prototype,
        PropertyDescriptor::from_flags(symbol_prototype.erase(), SlotFlags::VALUE),
    );
    Object::define_own_property_ordinary(
        heap,
        scope,
        symbol_prototype,
        wks_constructor,
        PropertyDescriptor::from_flags(symbol_fn.erase(), SlotFlags::METHOD),
    );

    // Symbol.prototype.description is an accessor; the setter is absent.
    let desc_getter = Object::native_function(
        vm,
        heap,
        scope,
        idx.symbol_description,
        0,
        Some("get description"),
        fn_map,
    );
    let desc_set = known.undefined.get_handle(heap, scope).erase();
    let description_name = vm
        .interner()
        .intern_str(heap, scope, "description")
        .as_name();
    Object::define_own_property_ordinary(
        heap,
        scope,
        symbol_prototype,
        description_name,
        PropertyDescriptor::Accessor {
            get: desc_getter.erase(),
            set: desc_set,
            enumerable: false,
            configurable: true,
        },
    );
    state.install_method(
        vm,
        heap,
        scope,
        symbol_prototype,
        "toString",
        idx.symbol_to_string,
        0,
    );
    state.install_method(
        vm,
        heap,
        scope,
        symbol_prototype,
        "valueOf",
        idx.symbol_value_of,
        0,
    );
    // Symbol.prototype[@@toPrimitive] returns the wrapped symbol.
    let to_primitive = Object::native_function(
        vm,
        heap,
        scope,
        idx.symbol_to_primitive,
        1,
        Some("[Symbol.toPrimitive]"),
        fn_map,
    );
    let to_primitive_key = state
        .known
        .to_primitive_symbol
        .get_handle(heap, scope)
        .as_name();
    Object::define_own_property_ordinary(
        heap,
        scope,
        symbol_prototype,
        to_primitive_key,
        PropertyDescriptor::from_flags(to_primitive.erase(), SlotFlags::CONFIGURABLE),
    );
    state.install_method(vm, heap, &scope, symbol_fn, "for", idx.symbol_for, 1);
    state.install_method(vm, heap, &scope, symbol_fn, "keyFor", idx.symbol_key_for, 1);

    // The engine's @@iterator/@@toPrimitive/@@toStringTag are the
    // well-known symbols; the other well-known symbols are only ever
    // observed by user code.
    for (name, description) in [
        ("asyncDispose", "Symbol.asyncDispose"),
        ("asyncIterator", "Symbol.asyncIterator"),
        ("dispose", "Symbol.dispose"),
        ("hasInstance", "Symbol.hasInstance"),
        ("isConcatSpreadable", "Symbol.isConcatSpreadable"),
        ("iterator", "Symbol.iterator"),
        ("match", "Symbol.match"),
        ("matchAll", "Symbol.matchAll"),
        ("replace", "Symbol.replace"),
        ("search", "Symbol.search"),
        ("species", "Symbol.species"),
        ("split", "Symbol.split"),
        ("toPrimitive", "Symbol.toPrimitive"),
        ("toStringTag", "Symbol.toStringTag"),
        ("unscopables", "Symbol.unscopables"),
    ] {
        let symbol_map = state.known.symbol_map.get_handle(heap, &scope);
        let value = match name {
            "iterator" => state.known.iterator_symbol.get_handle(heap, &scope).erase(),
            "toPrimitive" => state
                .known
                .to_primitive_symbol
                .get_handle(heap, &scope)
                .erase(),
            "toStringTag" => scope.handle(state.known.to_string_tag_symbol.get(heap).erase()),
            _ => {
                let description = vm.interner().intern_str(heap, &scope, description);
                heap.alloc_handle(
                    &scope,
                    SymbolInit {
                        map: symbol_map,
                        description: Some(description),
                    },
                )
                .erase()
            }
        };
        Object::install_data(vm, heap, scope, symbol_fn, name, value, SlotFlags::VALUE);
    }
    // Symbol.prototype[@@toStringTag] = "Symbol".
    let to_string_tag_key = state
        .known
        .to_string_tag_symbol
        .get_handle(heap, scope)
        .as_name();
    let symbol_tag = vm.interner().intern_str(heap, scope, "Symbol");
    Object::define_own_property_ordinary(
        heap,
        scope,
        symbol_prototype,
        to_string_tag_key,
        PropertyDescriptor::from_flags(symbol_tag.erase(), SlotFlags::CONFIGURABLE),
    );

    // ---- Proxy ------------------------------------------------------------
    // The Proxy constructor is a runtime function *without* a
    // `.prototype` property (ES 20.2.1: "Proxy.prototype is
    // undefined"); `install_constructor` cannot be used.
    let proxy_fn = Object::native_function(vm, heap, scope, idx.proxy, 2, Some("Proxy"), ctor_map);
    Object::install_data(
        vm,
        heap,
        scope,
        global,
        "Proxy",
        proxy_fn.erase(),
        SlotFlags::METHOD,
    );
    // Proxy.revocable: a non-constructor function returning
    // { proxy, revoke }; the revoke closure is the JS template
    // installed by REVOKE_PRELUDE (natives cannot carry state).
    state.install_method(
        vm,
        heap,
        scope,
        proxy_fn,
        "revocable",
        idx.proxy_revocable,
        2,
    );
    // ---- Object extensibility statics --------------------------------------
    state.install_method(vm, heap, &scope, object_fn, "is", idx.object_is, 2);
    state.install_method(
        vm,
        heap,
        &scope,
        object_fn,
        "preventExtensions",
        idx.object_prevent_extensions,
        1,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        object_fn,
        "isExtensible",
        idx.object_is_extensible,
        1,
    );
    state.install_method(vm, heap, &scope, object_fn, "seal", idx.object_seal, 1);
    state.install_method(vm, heap, &scope, object_fn, "freeze", idx.object_freeze, 1);
    state.install_method(
        vm,
        heap,
        &scope,
        object_fn,
        "isFrozen",
        idx.object_is_frozen,
        1,
    );
    state.install_method(
        vm,
        heap,
        &scope,
        object_fn,
        "isSealed",
        idx.object_is_sealed,
        1,
    );

    // ---- value properties of the global object -----------------------------
    let infinity = heap.alloc_handle(scope, FloatInit(f64::INFINITY));
    let nan = heap.alloc_handle(scope, FloatInit(f64::NAN));
    let undefined = known.undefined.get_handle(heap, scope);
    // spec attributes are {writable: false, enumerable: false,
    // configurable: false} (ES 19.1.1); non-configurability is what
    // `delete NaN` observes, writable/enumerable stay permissive until
    // non-writable stores stop throwing in sloppy code.
    let global_flags = SlotFlags::WRITABLE.union(SlotFlags::ENUMERABLE);
    for (name, value) in [
        ("Infinity", infinity.erase()),
        ("NaN", nan.erase()),
        ("undefined", undefined.erase()),
    ] {
        Object::install_data(vm, heap, scope, global, name, value, global_flags);
    }
}
