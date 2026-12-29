//! Compiler-emitted natives: control flow, class construction, super and eval.
use crate::{JSRuntime, Symbol, SymbolInit};
use js_compiler::native::NativeIds;
use vm_core::{
    Args, ArgumentsCreate, BindingMode, CallInfo, ContextObject, Convert, DenseString, Dynamic,
    Errors, FixedArray, FixedArrayInit, GetRequest, Handle, HandleScope, Heap, HeapRef, Hit,
    HostCtx, Key, LanguageMode, Lookup, LookupMode, Name, Object, ObjectInit, PartialDescriptor,
    PropertyDescriptor, PropertyHit, PropertyKind, Result, Runtime, SlotName, Smi, StoreSemantics,
    StringData, StringOwn, ThreadState, VM, Value, VmCore, VmError, bail, extend_lifetime,
    materialize::Materialize,
};

mod for_in;
mod iterators;

register_natives! {
    NativeIds;
    has_property,
    copy_data_properties,
    create_private_name,
    private_get,
    private_set,
    private_in,
    set_class_fields,
    init_instance_fields,
    require_object_coercible,
    delete_property_operator,
    delete_identifier_sloppy,
    delete_super_property,
    set_function_name,
    install_accessor,
    set_prototype,
    throw_if_not_constructor_or_null,
    throw_if_not_object_or_null,
    throw_super_not_called_if_hole,
    throw_super_already_called_if_not_hole,
    construct_super,
    construct_super_all_args,
    construct_super_via,
    load_dynamic_name,
    store_dynamic_name,
    declare_eval_var,
    declare_eval_function,
    resolve_direct_eval,
    store_repl_global_init,
    validate_eval_declarations,
    declare_globals -> VmCore::declare_globals,
    throw_const_assign -> throw_const_assign_error,
    create_arguments,
    super_get_property,
    super_set_property,
}

/// Fill the compiler's id table from this module and its submodules.
pub fn native_ids(vm: &mut VM) -> NativeIds {
    let mut ids = NativeIds::default();
    for_in::register(vm, &mut ids);
    iterators::register(vm, &mut ids);
    register(vm, &mut ids);
    ids
}

/// RequireObjectCoercible ( arg )
/// [ES 7.2.1](https://tc39.es/ecma262/#sec-requireobjectcoercible)
/// Throws on null/undefined; returns the argument for the destructuring caller.
fn require_object_coercible<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    let nullish = args.get(heap, 0).is_nullish(heap);
    if nullish {
        bail!(heap, state, VmError::InvalidOperandType);
    }
    Ok(args.get(heap, 0))
}

/// `delete obj.key`
/// [ES 13.5.1.2](https://tc39.es/ecma262/#sec-delete-operator-runtime-semantics-evaluation)
/// (target, key) -> bool; [[Delete]] on the base object.
fn delete_property_operator<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let target = args.get_handle(heap, 0);
    let raw_key = args.get_handle(heap, 1);
    let strict = state
        .stack()
        .frame_header(state.frame_base())
        .info(heap)
        .mode()
        .is_strict();
    state.handle_scope(|scope| {
        // ToObject(ref.[[Base]]) runs before the key's ToPropertyKey, so a
        // nullish base throws without coercing a computed key
        if target.get(heap).is_nullish(heap) {
            bail!(heap, state, VmError::InvalidOperandType);
        }

        let key = Object::to_property_key(vm, heap, state, raw_key)?;
        let key = scope.handle(key);
        // proxies run their `deleteProperty` trap (ES 20.2.5.4); the
        // returned boolean flows through the strict handling below
        let ok = match Object::delete_property(vm, heap, state, target, key.erase()) {
            Ok(ok) => ok,
            Err(err) => return Err(err),
        };
        if strict && !ok {
            bail!(heap, state, VmError::InvalidOperandType);
        }
        Ok(Convert::boolean(heap, ok))
    })
}

/// `delete x` for a dynamic name in sloppy code
/// [ES 9.1.1.4.7](https://tc39.es/ecma262/#sec-global-environment-records-deletebinding)
/// `DeleteBinding` for the frame's environment chain.
fn delete_identifier_sloppy<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let name = args.get_handle(heap, 0);
    let ok = (state.handle_scope(|scope| {
        match dynamic_lookup_frame(vm, heap, state, &scope, name) {
            // environment-record slots are never deletable
            Ok(Some(DynamicBinding::Slot(_))) => Ok(false),
            // an eval-declared binding lives on a context extension object
            Ok(Some(DynamicBinding::Extension { holder, .. })) => {
                Object::delete_property(vm, heap, state, holder, name)
            }
            // unresolved: the global object's own property decides
            Ok(None) => {
                let global = vm
                    .runtime::<JSRuntime>()
                    .realm
                    .global_object
                    .get_handle(heap, &scope)
                    .erase();
                Object::delete_property(vm, heap, state, global, name)
            }
            Err(err) => Err(err),
        }
    }))?;
    Ok(Convert::boolean(heap, ok))
}

/// `delete super.property`
/// [ES 13.5.1.2](https://tc39.es/ecma262/#sec-delete-operator-runtime-semantics-evaluation)
/// ReferenceError in both language modes; the key is never coerced.
fn delete_super_property<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    _args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    Err(Errors::throw(heap, state, VmError::UninitializedVariable))
}

/// `in` operator
/// [ES 13.10.1](https://tc39.es/ecma262/#sec-relational-operators-runtime-semantics-evaluation)
/// (key, obj) -> bool; proxies run their `has` trap.
fn has_property<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let key = args.get_handle(heap, 0);
    let obj = args.get_handle(heap, 1);
    // a non-Object right operand is a TypeError, thrown before the key is
    // coerced
    if !obj.get(heap).is_object(heap) {
        bail!(heap, state, VmError::InvalidOperandType);
    }
    state.handle_scope(|scope| -> vm_core::Result<Value<'_>> {
        let key = Object::to_property_key(vm, heap, state, key)?;
        let key = scope.handle(key);
        let has = Object::has_property(vm, heap, state, obj, key.erase())?;
        Ok(Convert::boolean(heap, has))
    })
}

/// CopyDataProperties ( target, source, excludedItems )
/// [ES 7.3.25](https://tc39.es/ecma262/#sec-copydataproperties)
/// Object rest/spread: (excluded..., target, source) -> target.
fn copy_data_properties<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let n = args.len();
    if n < 2 {
        bail!(heap, state, VmError::WrongArgumentCount);
    }
    // the register window roots the target, the source and the exclusions
    // across the copy (getters run user code)
    let target = args.get_handle(heap, n - 2);
    let source = args.get_handle(heap, n - 1);
    if source.get(heap).is_nullish(heap) {
        return Ok(target.get(heap));
    }
    state.handle_scope(|scope| -> vm_core::Result<Value<'_>> {
        // the compiler passes property keys; the ABI hands them over raw
        let mut excluded: Vec<Handle<'_, SlotName>> = Vec::with_capacity(n - 2);
        for i in 0..n - 2 {
            let key = Object::to_property_key(vm, heap, state, args.get_handle(heap, i))?;
            excluded.push(scope.handle(key));
        }
        let target = scope
            .cast::<Object>(heap, target.get(heap))
            .expect("copy target is an object");
        let keys = Object::own_property_keys(vm, heap, state, &scope, source)?;
        for key in keys {
            let name = scope.handle(key.get(heap).as_name());
            if excluded.iter().any(|e| e.get(heap) == name.get(heap)) {
                continue;
            }
            // [[GetOwnProperty]] is re-read per key: an earlier getter may
            // have deleted or hidden a later key
            let enumerable =
                match Lookup::find_value(heap, source.get(heap), key.get(heap), LookupMode::Own) {
                    Hit::Property(p) => p.flags.is_enumerable(),
                    Hit::StringOwn { own, .. } => matches!(own, StringOwn::Index(_)),
                    Hit::Proxy(_) => {
                        Object::get_own_property(vm, heap, state, &scope, source, key)?
                            .is_some_and(|d| d.is_enumerable())
                    }
                    Hit::Parent { .. } | Hit::Miss => false,
                };
            if !enumerable {
                continue;
            }
            let value = scope.handle(Object::get_property(
                vm,
                heap,
                state,
                GetRequest::new(source, key),
            )?);
            // CreateDataPropertyOrThrow
            let target_value = scope.handle(target.get(heap).erase());
            let name_value = scope.handle(name.get(heap).erase());
            Object::define_property_or_throw(
                vm,
                heap,
                state,
                &scope,
                vm_core::DefineRequest {
                    target: target_value,
                    key: name_value,
                    descriptor: PartialDescriptor::data(value),
                },
            )?;
        }
        Ok(target.get(heap).erase())
    })
}

/// A fresh private name: (description) -> Symbol.
fn create_private_name<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    Ok(state.handle_scope(|scope| {
        let map = vm
            .runtime::<JSRuntime>()
            .known
            .symbol_map
            .get_handle(heap, &scope);
        let description = args.get(heap, 1);
        let description = scope.cast::<DenseString>(heap, description);
        heap.alloc(SymbolInit { map, description }).erase()
    }))
}

/// PrivateGet (ES 7.3.30): (obj, key) -> value, TypeError when absent.
fn private_get<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    let obj = args.get(heap, 0);
    let key = args.get(heap, 1);
    match obj.private_find(heap, key) {
        Some(s) => Ok(s.get(heap)),
        None => Err(Errors::throw(heap, state, VmError::InvalidOperandType)),
    }
}

/// PrivateSet (ES 7.3.31): (obj, key, value), TypeError when absent.
fn private_set<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    let obj = args.get_handle(heap, 0);
    let key = args.get_handle(heap, 1);
    let value = args.get_handle(heap, 2);
    if obj
        .get(heap)
        .private_set(heap, key.get(heap), value.get(heap))
    {
        Ok(value.get(heap))
    } else {
        Err(Errors::throw(heap, state, VmError::InvalidOperandType))
    }
}

/// `#x in obj`: (key, obj) -> bool (own private presence only).
fn private_in<'a>(ctx: HostCtx<'a>, _call: CallInfo<'_>, args: Args) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, .. } = ctx;
    let key = args.get_handle(heap, 0);
    let obj = args.get_handle(heap, 1);
    let has = obj.get(heap).private_find(heap, key.get(heap)).is_some();
    Ok(Convert::boolean(heap, has))
}

/// Attach the instance-field array to the class constructor:
/// (ctor, fields).
fn set_class_fields<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    let ctor = args.get_handle(heap, 0);
    let fields = args.get_handle(heap, 1);
    let mut ok = false;
    if let Some(obj) = ctor.get(heap).as_object(heap) {
        let slots = obj.slots(heap);
        if obj.map(heap).kind().is_class_constructor() && slots.len() >= 3 {
            slots.set(heap, 2, fields.get(heap));
            ok = true;
        }
    }
    if !ok {
        bail!(heap, state, VmError::InvalidOperandType);
    }
    Ok(ctor.get(heap))
}

/// InitializeInstanceElements (ES 7.3.33): (ctor, instance) -> instance.
/// Runs each field initializer with the instance as receiver and defines
/// the result onto it ({w+, e+, c+}).
fn init_instance_fields<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let ctor = args.get_handle(heap, 0);
    let instance = args.get_handle(heap, 1);
    state.handle_scope(|scope| -> vm_core::Result<Value<'a>> {
        let Some(obj) = ctor.get(heap).as_object(heap) else {
            bail!(heap, state, VmError::InvalidOperandType);
        };
        let slots = obj.slots(heap);
        if slots.len() < 3 {
            bail!(heap, state, VmError::InvalidOperandType);
        }
        let fields = slots.at(heap, 2);
        if fields == vm.known().undefined.get(heap) {
            return Ok(instance.get(heap));
        }
        // root the field list across the initializer calls below
        let fields = scope.handle(fields);
        let count = fields
            .get(heap)
            .as_object(heap)
            .map(|o| o.length())
            .unwrap_or(0);
        let mut i = 0;
        while i + 1 < count {
            let raw_key = fields
                .get(heap)
                .as_object(heap)
                .and_then(|o| o.element_value(heap, i))
                .unwrap_or_else(|| vm.known().undefined.get(heap).erase());
            // computed keys need ToPropertyKey canonicalization
            let key = Object::to_property_key(vm, heap, state, scope.handle(raw_key))?;
            let key = scope.handle(key);
            // recompute the initializer after the coercion (it allocated)
            let init = fields
                .get(heap)
                .as_object(heap)
                .and_then(|o| o.element_value(heap, i + 1))
                .unwrap_or_else(|| vm.known().undefined.get(heap).erase());
            let inst = instance.get(heap);
            let call_args = scope.stage(&[inst]);
            let value = scope.handle(HostCtx::enter(
                vm,
                state.runtime(vm, heap),
                heap,
                state,
                scope.handle(init),
                call_args,
                None,
            )?);
            let key_value = scope.handle(key.get(heap).erase());
            let instance_h = scope.handle(instance.get(heap));
            Object::define_property_or_throw(
                vm,
                heap,
                state,
                &scope,
                vm_core::DefineRequest {
                    target: instance_h,
                    key: key_value,
                    descriptor: PartialDescriptor::data(value),
                },
            )?;
            i += 2;
        }
        Ok(instance.get(heap))
    })
}

/// Where a dynamically resolved (direct eval) name lives.
enum DynamicBinding<'s> {
    /// An environment-record slot (possibly the hole): not deletable.
    Slot(Handle<'s, Dynamic>),
    /// A property of a context extension object, created by a sloppy eval
    /// declaration: deletable (ES 19.2.1.3 CreateMutableBinding(..., true)).
    Extension {
        holder: Handle<'s, Dynamic>,
        value: Handle<'s, Dynamic>,
    },
}

/// Walk the current frame's context chain looking for a binding named
/// `name` (direct eval). The result is rooted in `scope` so callers may
/// allocate before inspecting it.
fn dynamic_lookup_frame<'s>(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    scope: &'s HandleScope<'_>,
    name: Handle<'_, Dynamic>,
) -> Result<Option<DynamicBinding<'s>>> {
    let Some(context) = state.current_context(heap) else {
        unreachable!("no active frame");
    };
    let Some(mut context) = context.cast::<ContextObject>(heap) else {
        unreachable!("frame context is not a context");
    };
    loop {
        let ctx = context;
        if !ctx.scope_info.get(heap).is_repl_context()
            && let Some((i, _)) = ctx
                .scope_info
                .get(heap)
                .context_slot_index(heap, name.get(heap))
        {
            return Ok(Some(DynamicBinding::Slot(
                scope.handle(ctx.slots.get(heap).as_ref().element_slot(i).get(heap)),
            )));
        }
        if let Some(extension) = ctx.extension.get(heap)
            && let Some(value) = extension_property(heap, scope, extension, name)
        {
            return Ok(Some(DynamicBinding::Extension {
                holder: scope.handle(extension.erase()),
                value,
            }));
        }
        match ctx.outer.get(heap) {
            Some(outer) => context = outer,
            None => {
                let table = vm
                    .runtime::<JSRuntime>()
                    .realm
                    .script_context_table
                    .get(heap);
                let Some(found) = table.lookup(heap, name.get(heap)) else {
                    return Ok(None);
                };
                let context = table.context(heap, found.context_index);
                return Ok(Some(DynamicBinding::Slot(
                    scope.handle(
                        context
                            .slots
                            .get(heap)
                            .as_ref()
                            .element_slot(found.slot_index)
                            .get(heap),
                    ),
                )));
            }
        }
    }
}

/// Own-property lookup on a context extension object. Extension objects are
/// internal variable environments: they behave as if they have no prototype.
fn extension_property<'s>(
    heap: &Heap,
    scope: &'s HandleScope<'_>,
    extension: HeapRef<'_, Object>,
    name: Handle<'_, Dynamic>,
) -> Option<Handle<'s, Dynamic>> {
    match Lookup::find_value(heap, extension.erase(), name.get(heap), LookupMode::Own) {
        Hit::Miss => None,
        Hit::Property(PropertyHit {
            kind: PropertyKind::Data(value),
            ..
        })
        | Hit::Parent { value, .. } => Some(scope.handle(value)),
        _ => Some(heap.known().undefined.get_handle(heap, scope).erase()),
    }
}

/// The current frame's super constructor and new.target (direct
/// super() calls, ES 15.4.3): the running closure's [[Prototype]] must
/// be a constructor.
fn frame_super_parts<'a>(heap: &'a Heap, state: &ThreadState) -> Option<(Value<'a>, Value<'a>)> {
    if !state.is_frame_active() {
        return None;
    }
    let base = state.frame_base();
    let callee = state.stack().super_constructor(heap, base)?;
    Some((callee, state.stack().frame_header(base).new_target(heap)))
}

/// A full [[Get]] that treats non-callable getters (an absent half of an
/// accessor pair) as undefined instead of throwing.
fn get_property_lenient<'a>(
    ctx: HostCtx<'a>,
    receiver: Handle<'_, Dynamic>,
    name: Handle<'_, Dynamic>,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    Ok(extend_lifetime!(
        heap,
        Object::get_property(vm, heap, state, GetRequest::new(receiver, name))?
    ))
}

/// SetFunctionName (ES 8.4.4): (fn, key, prefix) -> fn. Redefines `name`
/// on the closure ({w−, e−, c+}); the prefix discriminant (a Smi) is
/// 0 none, 1 "get ", 2 "set ". Class members named `name` define over the
/// constructor after ClassDefinitionEvaluation set its name — an already
/// explicitly defined `name` wins (ES 15.7.14: SetFunctionName happens
/// before element installation).
fn set_function_name<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let fn_value = args.get_handle(heap, 0);
    let raw_key = args.get_handle(heap, 1);
    let prefix = args.get(heap, 2).to_i64().unwrap_or(0);
    // name construction allocates (interning): the closure stays rooted
    // in its argument handle across it
    state.handle_scope(|scope| {
        let key = Object::to_property_key(vm, heap, state, raw_key)?;
        // root the name: the tagged result anchors the `&mut` borrow
        let key = scope.handle(key).erase();
        // a Symbol key contributes "[description]", any other key is
        // ToString'd, and a prefix prepends "prefix ".
        let mut units: Vec<u16> = match prefix {
            1 => b"get ".iter().map(|&b| b as u16).collect(),
            2 => b"set ".iter().map(|&b| b as u16).collect(),
            _ => Vec::new(),
        };
        if let Some(symbol) = key.get(heap).cast::<Symbol>(heap) {
            units.push('[' as u16);
            let description = scope.handle(symbol.as_ref().description(heap));
            if let Some(description) = description.get(heap).cast::<DenseString>(heap) {
                description.as_ref().data(heap).write_units(&mut units);
            }
            units.push(']' as u16);
        } else {
            let text = scope.handle(Convert::to_string(vm, heap, state, &scope, key)?);
            let text = text
                .get(heap)
                .cast::<DenseString>(heap)
                .expect("ToString yields a string");
            text.as_ref().data(heap).write_units(&mut units);
        }
        let name = vm
            .interner()
            .intern(heap, &scope, StringData::Utf16(&units))
            .erase();
        let Some(fn_obj) = scope.cast::<Object>(heap, fn_value.get(heap)) else {
            bail!(heap, state, VmError::InvalidOperandType);
        };
        let name_key = vm.known().strings.name.get_handle(heap, &scope);
        // the closure's own placeholder is never writable nor an accessor,
        // so only explicit member defines match here
        let fn_value = scope.handle(fn_obj.get(heap).erase());
        let explicit = match Object::get_own_property_ordinary(
            heap,
            &scope,
            fn_value,
            scope.handle(name_key.get(heap).erase()),
        ) {
            Some(PropertyDescriptor::Data { writable, .. }) => writable,
            Some(PropertyDescriptor::Accessor { .. }) => true,
            None => false,
        };
        let defined = if explicit {
            true
        } else {
            Object::define_own_property_ordinary(
                heap,
                &scope,
                fn_obj,
                name_key,
                PropertyDescriptor::Data {
                    value: name,
                    writable: false,
                    enumerable: false,
                    configurable: true,
                },
            )
        };
        if !defined {
            bail!(heap, state, VmError::InvalidOperandType);
        }
        Ok(fn_value.get(heap))
    })
}

/// Accessor member installation (ES 14.3.10): (target, key, closure,
/// flags). Defines one accessor half, merging with an existing pair under
/// the same key; flags bit 0 marks the getter half, PropertyFlags bits
/// carry enumerability.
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
    let flags = args.get(heap, 3).to_i64().map(|v| v as u32).unwrap_or(0);
    // the key coercion allocates: target and closure stay rooted in
    // their argument handles across it
    state.handle_scope(|scope| {
        let key = Object::to_property_key(vm, heap, state, raw_key)?;
        // root the name: the tagged result anchors the `&mut` borrow
        let key = scope.handle(key);
        let is_getter = flags & 1 != 0;
        let enumerable = flags & bytecode::PropertyFlags::DontEnum.bits() == 0;
        // ES 7.3.5 ToPropertyDescriptor target: Type(O) must be Object
        if target.get(heap).is_primitive(heap) {
            bail!(heap, state, VmError::InvalidOperandType);
        }
        let target_h = scope.handle(target.get(heap));
        let closure_h = scope.handle(closure.get(heap));
        let partial = PartialDescriptor {
            get: is_getter.then_some(closure_h),
            set: (!is_getter).then_some(closure_h),
            enumerable: Some(enumerable),
            configurable: Some(true),
            ..PartialDescriptor::default()
        };
        Object::define_property_or_throw(
            vm,
            heap,
            state,
            &scope,
            vm_core::DefineRequest {
                target: target_h,
                key: key.erase(),
                descriptor: partial,
            },
        )?;
        Ok(closure.get(heap))
    })
}

/// [[SetPrototypeOf]] (class prototype wiring): (obj, proto) -> obj.
fn set_prototype<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    state.handle_scope(|scope| -> vm_core::Result<Value<'_>> {
        let obj = args.get_handle(heap, 0);
        let proto = args.get_handle(heap, 1);
        let obj_ref = scope
            .cast::<Object>(heap, obj.get(heap))
            .expect("obj is an object");
        if let Err(err) = Object::set_prototype_ordinary(heap, &scope, obj_ref, proto) {
            bail!(heap, state, err);
        }
        Ok(obj.get(heap))
    })
}

/// Class extends validation (ES 15.7.14 step 15.e): (value) -> value,
/// TypeError unless the superclass is null or a constructor.
fn throw_if_not_constructor_or_null<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let v = args.get_handle(heap, 0);
    let null = vm.known().null.get(heap);
    let ok = v.get(heap) == null
        || v.get(heap)
            .as_heap_object()
            .is_some_and(|obj| obj.map(heap).kind().is_constructor());
    if !ok {
        bail!(heap, state, VmError::InvalidOperandType);
    }
    Ok(v.get(heap))
}

/// superCtor.prototype validation: (value) -> value, TypeError unless the
/// value is an Object or null.
fn throw_if_not_object_or_null<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let v = args.get_handle(heap, 0);
    let null = vm.known().null.get(heap);
    let ok = v.get(heap) == null || !v.get(heap).is_primitive(heap);
    if !ok {
        bail!(heap, state, VmError::InvalidOperandType);
    }
    Ok(v.get(heap))
}

/// [[ThisBindingStatus]] guard of derived constructors (ES 10.2.2):
/// (value) -> value, ReferenceError when `this` is still the hole.
fn throw_super_not_called_if_hole<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let v = args.get_handle(heap, 0);
    if v.get(heap) == vm.known().the_hole.get(heap) {
        // "Must call super constructor before accessing 'this'"
        bail!(heap, state, VmError::UninitializedVariable);
    }
    Ok(v.get(heap))
}

/// InitializeThisBinding guard (ES 10.2.2): (value) -> value,
/// ReferenceError unless `this` is still the hole (super() runs once).
fn throw_super_already_called_if_not_hole<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let v = args.get_handle(heap, 0);
    if v.get(heap) != vm.known().the_hole.get(heap) {
        // "Super constructor may only be called once"
        bail!(heap, state, VmError::UninitializedVariable);
    }
    Ok(v.get(heap))
}

/// The shared ConstructSuper tail: construct `callee` with `new_target`,
/// giving derived parents the hole receiver. The instance lands in the
/// return value; the exception sentinel escapes when user code threw.
fn construct_super_construct<'a>(
    ctx: HostCtx<'a>,
    callee: Handle<'_, Dynamic>,
    new_target: Handle<'_, Dynamic>,
    args: &[Handle<'_, Dynamic>],
) -> vm_core::Result<Value<'a>> {
    let runtime = ctx.runtime;
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.handle_scope(|scope| {
        let new_target_tagged = new_target.get(heap);
        if new_target_tagged == vm.known().undefined.get(heap)
            || new_target_tagged == vm.known().the_hole.get(heap)
        {
            // not inside a [[Construct]]: reachable via an arrow that escaped
            // the constructor
            bail!(heap, state, VmError::InvalidOperandType);
        }
        let derived = callee
            .get(heap)
            .as_object(heap)
            .and_then(|obj| obj.callable_info(heap))
            .is_some_and(|info| info.function_kind().is_derived_class_constructor());
        let Some(callee) = scope.cast::<Object>(heap, callee.get(heap)) else {
            bail!(heap, state, VmError::InvalidOperandType);
        };
        let Some(new_target) = scope.cast::<Object>(heap, new_target.get(heap)) else {
            bail!(heap, state, VmError::InvalidOperandType);
        };
        let (receiver, allocated) = if derived {
            (vm.known().the_hole.get_handle(heap, &scope).erase(), false)
        } else {
            // TODO: native constructors allocate their own receiver, so this
            // synthesized object is unused (and Array reads
            // `new.target.prototype` again).
            // the receiver must stay rooted across the callee call:
            // a primitive return falls back to it after the call
            // allocated (and possibly moved it)
            let r = Object::create_construct_receiver_value(vm, heap, state, new_target.erase())?;
            (scope.handle(r), true)
        };
        let mut args_v = Vec::with_capacity(args.len() + 1);
        args_v.push(receiver);
        args_v.extend_from_slice(args);
        let call_args = scope.stage_handles(&args_v);
        let result = scope.handle(HostCtx::enter(
            vm,
            runtime,
            heap,
            state,
            callee.erase(),
            call_args,
            Some(new_target.erase()),
        )?);
        if result.get(heap).is_primitive(heap) {
            if allocated {
                Ok(receiver.get(heap))
            } else {
                // a derived constructor returned a primitive: only
                // reachable via `return <primitive>` (ES 9.2.2.1)
                Err(Errors::throw(heap, state, VmError::InvalidOperandType))
            }
        } else {
            Ok(result.get(heap))
        }
    })
}

/// super(...): (args...) -> instance. Resolves the super constructor and
/// new.target from the executing frame.
fn construct_super<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm,
        runtime,
        heap,
        state,
    } = ctx;
    state.handle_scope(|scope| {
        let Some((callee, new_target)) = frame_super_parts(heap, state) else {
            bail!(heap, state, VmError::InvalidSuperCall);
        };
        // keep the resolved parts rooted across the construct below
        let callee = scope.handle(callee);
        let new_target = scope.handle(new_target);
        let arg_words: Vec<Handle<'_, Dynamic>> =
            args.iter(heap).map(|t| scope.handle(t)).collect();
        construct_super_construct(
            HostCtx::new(vm, runtime, heap, state),
            callee,
            new_target,
            &arg_words,
        )
    })
}

/// super() forwarding the frame's full argument list (synthesized default
/// derived constructors, ES 15.7.13): () -> instance.
fn construct_super_all_args<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    _args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm,
        runtime,
        heap,
        state,
    } = ctx;
    state.handle_scope(|scope| {
        let Some((callee, new_target)) = frame_super_parts(heap, state) else {
            bail!(heap, state, VmError::InvalidSuperCall);
        };
        let callee = scope.handle(callee);
        let new_target = scope.handle(new_target);
        if !state.is_frame_active() {
            bail!(heap, state, VmError::InvalidOperandType);
        }
        let base = state.frame_base();
        let argc = state.stack().argc(base).saturating_sub(1);
        // params descend below the frame anchor: read them one by one in
        // argument order (formal j at operand -(j+1))
        let arg_words: Vec<Handle<'_, Dynamic>> = (1..=argc)
            .map(|j| scope.handle(state.stack().reg(heap, base, j as i32)))
            .collect();
        construct_super_construct(
            HostCtx::new(vm, runtime, heap, state),
            callee,
            new_target,
            &arg_words,
        )
    })
}

/// Arrow-delegated super(): (args..., closure, new_target) -> instance.
/// The constructor closure and its new.target ride the tail of the
/// argument window (threaded through .this_function).
fn construct_super_via<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm,
        runtime,
        heap,
        state,
    } = ctx;
    let n = args.len();
    if n < 2 {
        bail!(heap, state, VmError::WrongArgumentCount);
    }
    state.handle_scope(|scope| {
        let closure = args.get_handle(heap, n - 2);
        let new_target = args.get_handle(heap, n - 1);
        let Some(obj) = closure.get(heap).as_object(heap) else {
            bail!(heap, state, VmError::InvalidOperandType);
        };
        let proto = obj.prototype(heap);
        let Some(proto_obj) = proto.as_heap_object() else {
            bail!(heap, state, VmError::InvalidOperandType);
        };
        if !proto_obj.map(heap).kind().is_constructor() {
            bail!(heap, state, VmError::InvalidOperandType);
        }
        let callee = scope.handle(proto);
        let arg_words: Vec<Handle<'_, Dynamic>> =
            (0..n - 2).map(|i| args.get_handle(heap, i)).collect();
        construct_super_construct(
            HostCtx::new(vm, runtime, heap, state),
            callee,
            new_target,
            &arg_words,
        )
    })
}

/// Direct-eval name load: (name) -> value. Walks the frame context chain
/// by name (slots, then extension objects); unresolved names fall back to
/// the global object.
fn load_dynamic_name<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let name = args.get_handle(heap, 0);
    state.handle_scope(|scope| {
        let found = dynamic_lookup_frame(vm, heap, state, &scope, name)?;
        match found {
            Some(DynamicBinding::Slot(slot)) if slot.get(heap) != vm.known().the_hole.get(heap) => {
                Ok(slot.get(heap))
            }
            Some(DynamicBinding::Slot(_)) => {
                Err(Errors::throw(heap, state, VmError::UninitializedVariable))
            }
            Some(DynamicBinding::Extension { value, .. }) => Ok(value.get(heap)),
            None => {
                // unresolved: fall back to a global object property
                let global = vm
                    .runtime::<JSRuntime>()
                    .realm
                    .global_object
                    .get_handle(heap, &scope)
                    .erase();
                get_property_lenient(
                    HostCtx::new(vm, state.runtime(vm, heap), heap, state),
                    global,
                    name,
                )
            }
        }
    })
}

/// Direct-eval name store: (value, name) -> value. Walks the caller's
/// context chain in order (slots then extension object per context);
/// unresolved names store on the global object.
fn store_dynamic_name<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let value = args.get_handle(heap, 0);
    let name = args.get_handle(heap, 1);
    state.handle_scope(|scope| {
        debug_assert!(state.is_frame_active());
        let mode = state
            .stack()
            .frame_header(state.frame_base())
            .info(heap)
            .mode();

        let Some(context) = state.current_context(heap) else {
            unreachable!("no active frame");
        };
        let Some(mut context) = context.cast::<ContextObject>(heap) else {
            unreachable!("frame context is not a context");
        };
        let target = loop {
            let ctx = context;
            if !ctx.scope_info.get(heap).is_repl_context()
                && let Some((i, info)) = ctx
                    .scope_info
                    .get(heap)
                    .context_slot_index(heap, name.get(heap))
            {
                let slot = ctx.slots.get(heap).as_ref().element_slot(i);
                if slot.get(heap) == heap.known().the_hole.get(heap).erase() {
                    bail!(heap, state, VmError::UninitializedVariable);
                }
                if BindingMode::from_info(info).is_immutable() {
                    bail!(heap, state, VmError::ConstAssign);
                }
                ctx.slots.get(heap).set(heap, i, value.get(heap));
                return Ok(value.get(heap));
            }
            if let Some(extension) = ctx.extension.get(heap)
                && extension_property(heap, &scope, extension, name).is_some()
            {
                break scope.handle(extension.erase());
            }
            match ctx.outer.get(heap) {
                Some(outer) => context = outer,
                None => {
                    break vm
                        .runtime::<JSRuntime>()
                        .realm
                        .global_object
                        .get_handle(heap, &scope)
                        .erase();
                }
            }
        };
        let table = vm
            .runtime::<JSRuntime>()
            .realm
            .script_context_table
            .get(heap);
        if let Some(found) = table.lookup(heap, name.get(heap)) {
            let ctx = table.context(heap, found.context_index);
            let slot = ctx.slots.get(heap).as_ref().element_slot(found.slot_index);
            if slot.get(heap) == heap.known().the_hole.get(heap).erase() {
                bail!(heap, state, VmError::UninitializedVariable);
            }
            if BindingMode::from_info(found.info).is_immutable() {
                bail!(heap, state, VmError::ConstAssign);
            }
            ctx.slots
                .get(heap)
                .set(heap, found.slot_index, value.get(heap));
            return Ok(value.get(heap));
        }

        let key = scope.handle(name.get(heap));
        Object::set_property(
            vm,
            heap,
            state,
            vm_core::SetRequest {
                start: target,
                receiver: target,
                key: key,
                value: value,
                semantics: StoreSemantics::WriteThrough,
                contextual: true,
                mode: mode,
            },
        )?;
        Ok(value.get(heap))
    })
}

fn store_repl_global_init<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let js = ctx.runtime::<JSRuntime>();
    let HostCtx { heap, state, .. } = ctx;
    let value = args.get_handle(heap, 0);
    let name = args.get_handle(heap, 1);
    state.handle_scope(|_scope| {
        let table = js.realm.script_context_table.get(heap);
        let Some(found) = table.lookup(heap, name.get(heap)) else {
            bail!(heap, state, VmError::UninitializedVariable);
        };
        let context = table.context(heap, found.context_index);
        context
            .slots
            .get(heap)
            .set(heap, found.slot_index, value.get(heap));
        Ok(value.get(heap))
    })
}

/// Sloppy direct-eval declaration. `value == None` is a var; otherwise a
/// function declaration is installed with that value.
fn resolve_direct_eval<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let js = &ctx.runtime::<JSRuntime>();
    let ids = &js.ids;
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let callee = args.get_handle(heap, 0);
    if callee.get(heap) != js.known.eval_function.get(heap).erase() {
        return Ok(callee.get(heap));
    }
    let source = args.get_handle(heap, 1);
    let Some(text) = source
        .get(heap)
        .cast::<DenseString>(heap)
        .map(|s| s.to_rust_string(heap))
    else {
        return Ok(callee.get(heap));
    };
    let strict = state.is_frame_active()
        && state
            .stack()
            .frame_header(state.frame_base())
            .info(heap)
            .mode()
            == LanguageMode::Strict;
    let mode = if strict {
        bytecode::SourceMode::EvalStrict
    } else {
        bytecode::SourceMode::Eval
    };
    let program = match js_compiler::compile_js(&text, mode, ids) {
        Ok(program) => program,
        Err(_) => {
            bail!(heap, state, VmError::InvalidDeclaration);
        }
    };
    state.handle_scope(|scope| {
        let Some(context) = state.current_context(heap) else {
            unreachable!("no active frame");
        };
        let Some(context) = scope.cast::<ContextObject>(heap, context) else {
            bail!(heap, state, VmError::InvalidOperandType);
        };
        Ok(Materialize::closure_vm(
            vm,
            heap,
            state,
            &scope,
            &program,
            JSRuntime::ID,
            context,
            None,
        )
        .0
        .get(heap)
        .erase())
    })
}

fn validate_eval_binding<'s>(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    scope: &'s HandleScope<'_>,
    name: Handle<'_, Dynamic>,
    is_function: bool,
) -> Result<Handle<'s, ContextObject>> {
    let Some(context) = state.current_context(heap) else {
        unreachable!("no active frame");
    };
    let Some(mut context) = context.cast::<ContextObject>(heap) else {
        unreachable!("frame context is not a context");
    };
    loop {
        let scope_info = context.scope_info.get(heap);
        if let Some((_, info)) = scope_info.context_slot_index(heap, name.get(heap))
            && BindingMode::from_info(info).is_lexical()
        {
            bail!(heap, state, VmError::InvalidDeclaration);
        }
        if scope_info.is_declaration_context() {
            break;
        }
        let Some(outer) = context.outer.get(heap) else {
            unreachable!("invalid context chain");
        };
        context = outer;
    }
    let Some(context) = scope.cast::<ContextObject>(heap, context.erase()) else {
        unreachable!("invalid context chain");
    };
    let ctx = context.get(heap);
    if let Some((_, info)) = ctx
        .scope_info
        .get(heap)
        .context_slot_index(heap, name.get(heap))
    {
        if BindingMode::from_info(info).is_lexical() {
            bail!(heap, state, VmError::InvalidDeclaration);
        }
        return Ok(context);
    }
    if let Some(extension) = ctx.extension.get(heap)
        && extension_property(heap, scope, extension, name).is_some()
    {
        return Ok(context);
    }
    if ctx.scope_info.get(heap).is_script_context() {
        let realm = &vm.runtime::<JSRuntime>().realm;
        if realm
            .script_context_table
            .get(heap)
            .lookup(heap, name.get(heap))
            .is_some()
        {
            bail!(heap, state, VmError::InvalidDeclaration);
        }
        let global = realm.global_object.get_handle(heap, scope).erase();
        if is_function {
            if !VmCore::can_declare_global_function_in(heap, scope, global, name) {
                bail!(heap, state, VmError::InvalidGlobalDeclaration);
            }
        } else if !VmCore::can_declare_global_var_in(heap, scope, global, name) {
            bail!(heap, state, VmError::InvalidGlobalDeclaration);
        }
    }
    Ok(context)
}

fn declare_eval_binding<'a>(
    ctx: HostCtx<'a>,
    name: Handle<'_, Dynamic>,
    value: Option<Handle<'_, Dynamic>>,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.handle_scope(|scope| {
        let context = validate_eval_binding(vm, heap, state, &scope, name, value.is_some())?;
        let ctx = context.get(heap);
        if let Some((slot, info)) = ctx
            .scope_info
            .get(heap)
            .context_slot_index(heap, name.get(heap))
        {
            if BindingMode::from_info(info).is_lexical() {
                bail!(heap, state, VmError::InvalidDeclaration);
            }
            if let Some(value) = value {
                ctx.slots.get(heap).set(heap, slot, value.get(heap));
            }
            return Ok(vm.known().undefined.get(heap).erase());
        }

        if let Some(extension) = ctx.extension.get(heap)
            && extension_property(heap, &scope, extension, name).is_some()
        {
            if let Some(value) = value {
                let Some(extension) = scope.cast::<Object>(heap, extension.erase()) else {
                    bail!(heap, state, VmError::InvalidOperandType);
                };
                let key = scope.handle(name.get(heap).as_name());
                let defined = Object::define_own_property_ordinary(
                    heap,
                    &scope,
                    extension,
                    key,
                    PropertyDescriptor::data(value),
                );
                if !defined {
                    bail!(heap, state, VmError::InvalidOperandType);
                }
            }
            return Ok(vm.known().undefined.get(heap).erase());
        }

        if ctx.scope_info.get(heap).is_script_context() {
            let global = vm
                .runtime::<JSRuntime>()
                .realm
                .global_object
                .get_handle(heap, &scope)
                .erase();
            let defined = if let Some(value) = value {
                VmCore::create_global_function_binding_in(heap, &scope, global, name, value, true)
            } else {
                VmCore::create_global_var_binding_in(heap, &scope, global, name, true)
            };
            if !defined {
                bail!(heap, state, VmError::InvalidGlobalDeclaration);
            }
            return Ok(vm.known().undefined.get(heap).erase());
        }

        let extension = match ctx.extension.get(heap) {
            Some(extension) => extension.as_handle(&scope),
            None => {
                let map = vm
                    .runtime::<JSRuntime>()
                    .realm
                    .object_initial_map
                    .get_handle(heap, &scope);
                let extension = heap.alloc_handle(&scope, ObjectInit::new(map));
                let ctx = context.get(heap);
                ctx.extension.set(heap, ctx, Some(extension.get(heap)));
                extension
            }
        };
        let target = scope
            .cast::<Object>(heap, extension.get(heap).erase())
            .expect("context extension is an object");
        let key = scope.handle(name.get(heap).as_name());
        let value = match value {
            Some(value) => value,
            None => vm.known().undefined.get_handle(heap, &scope).erase(),
        };
        let defined = Object::define_own_property_ordinary(
            heap,
            &scope,
            target,
            key,
            PropertyDescriptor::data(value),
        );
        if !defined {
            bail!(heap, state, VmError::InvalidOperandType);
        }
        Ok(vm.known().undefined.get(heap).erase())
    })
}

fn validate_eval_declarations<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let declarations = args.get_handle(heap, 0);
    state.handle_scope(|scope| {
        let Some(meta) = scope.cast::<FixedArray>(heap, declarations.get(heap)) else {
            bail!(heap, state, VmError::InvalidOperandType);
        };
        let Some((vars, funcs, _)) = VmCore::read_global_declarations(heap, &scope, meta.get(heap))
        else {
            bail!(heap, state, VmError::InvalidGlobalDeclarations);
        };
        for name in &vars {
            validate_eval_binding(vm, heap, state, &scope, *name, false)?;
        }
        for name in &funcs {
            validate_eval_binding(vm, heap, state, &scope, *name, true)?;
        }
        Ok(vm.known().undefined.get(heap).erase())
    })
}

fn declare_eval_var<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let name = args.get_handle(ctx.heap, 0);
    declare_eval_binding(ctx, name, None)
}

fn declare_eval_function<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let name = args.get_handle(ctx.heap, 0);
    let value = args.get_handle(ctx.heap, 1);
    declare_eval_binding(ctx, name, Some(value))
}

fn throw_const_assign_error<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    _args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    Err(Errors::throw(heap, state, VmError::ConstAssign))
}

/// `CreateUnmappedArgumentsObject ( argList )`
/// [ES 10.4.4.6](https://tc39.es/ecma262/#sec-createunmappedargumentsobject)
/// `CreateMappedArgumentsObject ( func, formals, argList, envRecord )`
/// [ES 10.4.4.7](https://tc39.es/ecma262/#sec-createmappedargumentsobject)
/// (mapped, index0, slot0, ...) -> arguments object. The pairs map argument
/// indices to the function-context slots holding the parameter bindings.
fn create_arguments<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let js = ctx.runtime::<JSRuntime>();
    let known = &js.known;
    let realm = &js.realm;
    let HostCtx { heap, state, .. } = ctx;
    let mapped = args.get(heap, 0).to_i64().unwrap_or(0) != 0;
    state.handle_scope(|scope| {
        if !state.is_frame_active() {
            bail!(heap, state, VmError::InvalidOperandType);
        }
        let base = state.frame_base();
        let argc = state.stack().argc(base).saturating_sub(1); // receiver included
        let values: Vec<Handle<'_, Dynamic>> = (0..argc)
            .map(|i| scope.handle(state.stack().reg(heap, base, (i + 1) as i32)))
            .collect();
        let function = scope.handle(state.stack().callable(heap, base));
        let parameter_map = if mapped {
            let context = state.stack().context(heap, base);
            let mut entries: Vec<Handle<'_, Dynamic>> =
                Vec::with_capacity(1 + (args.len().saturating_sub(1) / 2) * 2);
            entries.push(scope.handle(context.erase()));
            let mut i = 1;
            while i + 1 < args.len() {
                let index = args.get(heap, i).to_i64().unwrap_or(-1);
                let slot = args.get(heap, i + 1).to_i64().unwrap_or(-1);
                if index >= 0 && slot >= 0 && (index as usize) < argc {
                    entries.push(scope.handle(Smi::new(index).into_value()));
                    entries.push(scope.handle(Smi::new(slot).into_value()));
                }
                i += 2;
            }
            Some(heap.alloc_handle(&scope, FixedArrayInit::new(scope.stage_handles(&entries))))
        } else {
            None
        };
        let iterator_key = known.iterator_symbol.get_handle(heap, &scope).as_name();
        let iterator = known.array_values.get_handle(heap, &scope).erase();
        let throw_type_error = known.throw_type_error.get_handle(heap, &scope).erase();
        let prototype = realm.object_prototype.get_handle(heap, &scope).erase();
        Ok(Object::create_arguments(
            heap,
            &scope,
            ArgumentsCreate {
                prototype,
                values: scope.stage_handles(&values),
                function: function.erase(),
                parameter_map,
                iterator_key,
                iterator,
                throw_type_error,
            },
        )
        .erase())
    })
}

/// super.x load: (home, recv, key) -> value. GetSuperBase of the home
/// object walked with the split receiver/lookup-start; key coercion runs
/// after the parent link is resolved (user toString must not change the
/// chain searched).
fn super_get_property<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let home = args.get_handle(heap, 0);
    let recv = args.get_handle(heap, 1);
    let raw_key = args.get_handle(heap, 2);
    if recv.get(heap).ptr_eq(vm.known().the_hole.get(heap).erase()) {
        // super.x before super() in a derived constructor
        bail!(heap, state, VmError::UninitializedVariable);
    }
    // the key coercion allocates: home/recv stay rooted in their
    // argument handles across it
    state.handle_scope(|scope| -> vm_core::Result<Value<'_>> {
        let key = Object::to_property_key(vm, heap, state, raw_key)?;
        // root the name: the tagged result anchors the `&mut` borrow
        let key = scope.handle(key);
        let proto = home.get(heap).as_object(heap).map(|o| o.prototype(heap));
        let name = match key
            .get(heap)
            .erase()
            .classify_key(heap)
            .expect("property keys are classifiable")
        {
            Key::Element(i) => Name::from(Smi::new(i as i64)),
            Key::Name(name) => name,
        };
        let Some(proto) = proto else {
            return Ok(vm.known().undefined.get(heap).erase());
        };
        let start = scope.handle(proto);
        let key = scope.handle(name.erase());
        let result = scope.handle(Object::get_property(
            vm,
            heap,
            state,
            vm_core::GetRequest {
                receiver: recv,
                ..GetRequest::new(start, key)
            },
        )?);
        Ok(result.get(heap))
    })
}

/// super.x store: (home, recv, key, value, semantics) -> value. ES stores
/// shadow inherited data properties on `this` unless the write-through
/// semantics flag is set; the parent link is resolved before any user key
/// coercion runs.
fn super_set_property<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let home = args.get_handle(heap, 0);
    let recv = args.get_handle(heap, 1);
    let raw_key = args.get_handle(heap, 2);
    let value = args.get_handle(heap, 3);
    let semantics_flag = args.get(heap, 4).to_i64().map(|v| v as u32).unwrap_or(0);
    if recv.get(heap).ptr_eq(vm.known().the_hole.get(heap).erase()) {
        bail!(heap, state, VmError::UninitializedVariable);
    }
    // the key coercion allocates: home/recv/value stay rooted in their
    // argument handles across it
    state.handle_scope(|scope| -> vm_core::Result<Value<'_>> {
        let key = Object::to_property_key(vm, heap, state, raw_key)?;
        // root the name: the tagged result anchors the `&mut` borrow
        let key = scope.handle(key);
        let semantics = if semantics_flag & bytecode::SUPER_STORE_WRITE_THROUGH != 0 {
            StoreSemantics::WriteThrough
        } else {
            StoreSemantics::Shadow
        };
        let proto = home.get(heap).as_object(heap).map(|o| o.prototype(heap));
        let start = match proto {
            Some(proto) => scope.handle(proto),
            None => recv,
        };
        Object::set_property(
            vm,
            heap,
            state,
            vm_core::SetRequest {
                start: start,
                receiver: recv,
                key: key.erase(),
                value: value,
                semantics: semantics,
                contextual: false,
                mode: LanguageMode::Strict,
            },
        )?;
        Ok(value.get(heap))
    })
}
