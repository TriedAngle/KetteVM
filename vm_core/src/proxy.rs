//! Proxy exotic object internal methods (ES 10.5).
//!
//! All 11 object MOP entry points live on `Object` in `access.rs` and
//! dispatch here with a typed `Handle<ProxyObject>`. Trapless forwarding
//! chains are walked iteratively; invariants share common spec checks.

use crate::access::{DefineRequest, GetRequest, MissMode, SetRequest};
use crate::lookup::{Hit, Lookup, LookupMode, PropertyHit, PropertyKind};
use crate::transition::Transition;
use crate::{
    Args, Compare, Convert, Handle, HandleScope, Heap, HostCtx, Key, LanguageMode, Object,
    PartialDescriptor, PropertyDescriptor, ProxyInit, ProxyObject, Result, SetApplied, SlotName,
    Smi, StoreSemantics, StringRef, Symbol, Tagged, ThreadState, VM, Value, VmError, bail,
    errors::Errors,
};

macro_rules! proxy_traps {
    ($( $variant:ident => ($name:literal, $field:ident) ),* $(,)?) => {
        #[derive(Debug, Copy, Clone, PartialEq, Eq)]
        enum Trap {
            $( $variant, )*
        }

        impl Trap {
            const fn as_str(self) -> &'static str {
                match self {
                    $( Self::$variant => $name, )*
                }
            }

            fn name<'a>(self, heap: &'a Heap) -> Tagged<'a, SlotName> {
                let s = &heap.known().strings;
                match self {
                    $( Self::$variant => s.$field.get(heap), )*
                }
            }
        }
    };
}

proxy_traps! {
    Get => ("get", get),
    Set => ("set", set),
    Has => ("has", has),
    DeleteProperty => ("deleteProperty", delete_property),
    GetOwnPropertyDescriptor => ("getOwnPropertyDescriptor", get_own_property_descriptor),
    DefineProperty => ("defineProperty", define_property),
    GetPrototypeOf => ("getPrototypeOf", get_prototype_of),
    SetPrototypeOf => ("setPrototypeOf", set_prototype_of),
    IsExtensible => ("isExtensible", is_extensible),
    PreventExtensions => ("preventExtensions", prevent_extensions),
    OwnKeys => ("ownKeys", own_keys),
    Apply => ("apply", apply),
    Construct => ("construct", construct),
}

enum TrapStep<'s> {
    Forward(Handle<'s, Value>),
    Ready {
        target: Handle<'s, Value>,
        handler: Handle<'s, Value>,
        trap: Handle<'s, Value>,
    },
}

enum TrapResult<'s> {
    Forward(Handle<'s, Value>),
    Called {
        target: Handle<'s, Value>,
        result: Handle<'s, Value>,
    },
}

enum AccessCheck<'s> {
    Get(Handle<'s, Value>),
    Set(Handle<'s, Value>),
}

/// Revocation check + `GetMethod(handler, trap)`, walking trapless nested proxies in a loop.
fn enter_trap<'s>(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    scope: &'s HandleScope<'_>,
    proxy: Handle<'_, ProxyObject>,
    trap: Trap,
) -> Result<TrapStep<'s>> {
    let mut proxy = scope.handle(proxy.as_tagged(heap));
    loop {
        let (target, handler) = proxy.as_tagged(heap).parts(heap);
        if handler.ptr_eq(heap.known().null.get(heap).erase()) {
            bail!(heap, state, VmError::ProxyRevoked, trap.as_str());
        }
        let target = scope.handle(target);
        let handler = scope.handle(handler);
        let key = trap.name(heap).erase();
        let method = match Lookup::find_value(
            heap,
            handler.as_tagged(heap),
            key,
            LookupMode::Chain { realm: None },
        ) {
            Hit::Miss => {
                if let Some(next) = scope.cast::<ProxyObject>(heap, target.as_tagged(heap)) {
                    proxy = next;
                    continue;
                }
                return Ok(TrapStep::Forward(target));
            }
            Hit::Parent { value, .. }
            | Hit::Property(PropertyHit {
                kind: PropertyKind::Data(value),
                ..
            }) => scope.handle(value),
            _ => {
                let key = scope.handle(key);
                scope.handle(Object::get_property(
                    vm,
                    heap,
                    state,
                    GetRequest {
                        holder: handler,
                        receiver: handler,
                        key,
                        realm: None,
                        identity: None,
                        on_miss: MissMode::Undefined,
                    },
                )?)
            }
        };
        if method.as_tagged(heap).is_nullish(heap) {
            if let Some(next) = scope.cast::<ProxyObject>(heap, target.as_tagged(heap)) {
                proxy = next;
                continue;
            }
            return Ok(TrapStep::Forward(target));
        }
        if !method.as_tagged(heap).is_callable(heap) {
            bail!(heap, state, VmError::ProxyTrapNotFunction);
        }
        return Ok(TrapStep::Ready {
            target,
            handler,
            trap: method,
        });
    }
}

fn call_trap<'s>(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    scope: &'s HandleScope<'_>,
    trap: Handle<'_, Value>,
    args: &[Handle<'_, Value>],
) -> Result<Handle<'s, Value>> {
    let result = HostCtx::enter(
        vm,
        state.runtime(vm, heap),
        heap,
        state,
        trap,
        scope.stage_handles(args),
        None,
    )?;
    Ok(scope.handle(result))
}

struct TrapCall<'k, 'e, 's> {
    trap: Trap,
    key: Option<Handle<'k, Value>>,
    extra: &'s [Handle<'e, Value>],
}

fn run_trap<'s>(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    scope: &'s HandleScope<'_>,
    proxy: Handle<'_, ProxyObject>,
    call: TrapCall<'_, '_, '_>,
) -> Result<TrapResult<'s>> {
    let (target, handler, method) = match enter_trap(vm, heap, state, scope, proxy, call.trap)? {
        TrapStep::Forward(target) => return Ok(TrapResult::Forward(target)),
        TrapStep::Ready {
            target,
            handler,
            trap,
        } => (target, handler, trap),
    };
    let mut args = Vec::with_capacity(2 + usize::from(call.key.is_some()) + call.extra.len());
    args.push(handler);
    args.push(target);
    if let Some(k) = call.key {
        let key_arg = if k.as_tagged(heap).is_smi() {
            scope.handle(Convert::to_string(vm, heap, state, scope, k)?)
        } else {
            scope.handle(k.as_tagged(heap))
        };
        args.push(key_arg);
    }
    args.extend(call.extra.iter().map(|h| scope.handle(h.as_tagged(heap))));
    let result = call_trap(vm, heap, state, scope, method, &args)?;
    Ok(TrapResult::Called { target, result })
}

fn check_proto_match(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    scope: &HandleScope<'_>,
    target: Handle<'_, Value>,
    expected: Handle<'_, Value>,
    mismatch: VmError,
) -> Result<()> {
    if !Object::is_extendable(vm, heap, state, target)? {
        let target_proto = Object::get_prototype_of(vm, heap, state, scope, target)?;
        if !Compare::same_value(heap, expected.as_tagged(heap), target_proto.as_tagged(heap)) {
            return Err(Errors::throw(heap, state, mismatch));
        }
    }
    Ok(())
}

fn check_false_invariant(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    scope: &HandleScope<'_>,
    target: Handle<'_, Value>,
    key: Handle<'_, Value>,
    errors: (VmError, VmError),
) -> Result<()> {
    if let Some(d) = Object::get_own_property(vm, heap, state, scope, target, key)? {
        if !d.is_configurable() {
            return Err(Errors::throw(heap, state, errors.0));
        }
        if !Object::is_extendable(vm, heap, state, target)? {
            return Err(Errors::throw(heap, state, errors.1));
        }
    }
    Ok(())
}

fn check_get_set_invariant(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    scope: &HandleScope<'_>,
    target: Handle<'_, Value>,
    key: Handle<'_, Value>,
    check: AccessCheck<'_>,
) -> Result<()> {
    let Some(d) = Object::get_own_property(vm, heap, state, scope, target, key)?
        .filter(|d| !d.is_configurable())
    else {
        return Ok(());
    };
    let undefined = heap.known().undefined.get(heap).erase();
    let (is_set, checked) = match check {
        AccessCheck::Get(v) => (false, v),
        AccessCheck::Set(v) => (true, v),
    };
    match &d {
        PropertyDescriptor::Data { value, .. }
            if !d.is_writable()
                && !Compare::same_value(heap, checked.as_tagged(heap), value.as_tagged(heap)) =>
        {
            let err = if is_set {
                VmError::ProxySetMismatch
            } else {
                VmError::ProxyGetMismatch
            };
            bail!(heap, state, err);
        }
        PropertyDescriptor::Accessor { get, set, .. } => {
            if is_set && set.as_tagged(heap).ptr_eq(undefined) {
                bail!(heap, state, VmError::ProxySetAccessorNoSetter);
            }
            if !is_set
                && get.as_tagged(heap).ptr_eq(undefined)
                && !checked.as_tagged(heap).ptr_eq(undefined)
            {
                bail!(heap, state, VmError::ProxyGetAccessorUndefined);
            }
        }
        _ => {}
    }
    Ok(())
}

fn check_descriptor_invariant(
    heap: &mut Heap,
    state: &ThreadState,
    extensible: bool,
    desc: &PartialDescriptor<'_>,
    target_desc: Option<&PropertyDescriptor<'_>>,
    is_define: bool,
) -> Result<()> {
    let setting_non_config = desc.configurable == Some(false);
    let target_partial = target_desc.map(PartialDescriptor::from);
    if !Transition::is_compatible_property_descriptor(
        heap,
        extensible,
        desc,
        target_partial.as_ref(),
    ) {
        let err = if is_define {
            VmError::ProxyDefineIncompatible
        } else {
            VmError::ProxyGetOwnPropertyDescriptorIncompatible
        };
        bail!(heap, state, err);
    }
    match target_desc {
        None => {
            if is_define && !extensible {
                bail!(heap, state, VmError::ProxyDefineNonExtensible);
            }
            if setting_non_config {
                let err = if is_define {
                    VmError::ProxyDefineNewConfigurable
                } else {
                    VmError::ProxyGetOwnPropertyDescriptorNewConfigurable
                };
                bail!(heap, state, err);
            }
        }
        Some(t) => {
            if setting_non_config && t.is_configurable() {
                let err = if is_define {
                    VmError::ProxyDefineUnconfigure
                } else {
                    VmError::ProxyGetOwnPropertyDescriptorUnconfigure
                };
                bail!(heap, state, err);
            }
            if !t.is_configurable()
                && t.is_data_descriptor()
                && t.is_writable()
                && desc.is_data_descriptor()
                && desc.writable == Some(false)
            {
                let err = if is_define {
                    VmError::ProxyDefineUnwritable
                } else {
                    VmError::ProxyGetOwnPropertyDescriptorUnwritable
                };
                bail!(heap, state, err);
            }
        }
    }
    Ok(())
}

fn same_key(heap: &Heap, a: Tagged<'_, Value>, b: Tagged<'_, Value>) -> bool {
    match (a.classify_key(heap), b.classify_key(heap)) {
        (Some(Key::Element(a)), Some(Key::Element(b))) => a == b,
        (Some(Key::Name(a)), Some(Key::Name(b))) => a.erase().ptr_eq(b.erase()),
        _ => false,
    }
}

pub struct Proxy;

impl Proxy {
    pub fn allocate<'a>(
        heap: &'a mut Heap,
        scope: &HandleScope<'_>,
        target: Handle<'_, Value>,
        handler: Handle<'_, Value>,
    ) -> Tagged<'a, ProxyObject> {
        let target = scope.handle(target.as_tagged(heap));
        let handler = scope.handle(handler.as_tagged(heap));
        let known = heap.known();
        let kind = target
            .as_tagged(heap)
            .as_heap_object()
            .expect("proxy target must be a JSReceiver")
            .map(heap)
            .kind();
        let map = scope.handle(if kind.is_constructor() {
            known.proxy_constructor_map.get(heap)
        } else if kind.is_callable() {
            known.proxy_callable_map.get(heap)
        } else {
            known.proxy_map.get(heap)
        });
        heap.allocate::<ProxyObject>(ProxyInit {
            map,
            target,
            handler,
        })
    }

    pub fn revoke(heap: &mut Heap, proxy: Handle<'_, ProxyObject>) {
        let p = proxy.as_tagged(heap);
        if p.is_revoked(heap) {
            return;
        }
        let host = p.erase();
        let null = heap.known().null.get(heap).erase();
        p.target.set(heap, host, null);
        p.handler.set(heap, host, null);
    }

    /// `[[GetPrototypeOf]] ( )`
    /// [ES 10.5.1](https://tc39.es/ecma262/#sec-proxy-object-internal-methods-and-internal-slots-getprototypeof)
    pub fn get_prototype_of<'s>(
        vm: &VM,
        heap: &mut Heap,
        state: &ThreadState,
        scope: &'s HandleScope<'_>,
        proxy: Handle<'s, ProxyObject>,
    ) -> Result<Handle<'s, Value>> {
        let (target, result) = match run_trap(
            vm,
            heap,
            state,
            scope,
            proxy,
            TrapCall {
                trap: Trap::GetPrototypeOf,
                key: None,
                extra: &[],
            },
        )? {
            TrapResult::Forward(target) => {
                return Object::get_prototype_of(vm, heap, state, scope, target);
            }
            TrapResult::Called { target, result } => (target, result),
        };
        let is_null = result
            .as_tagged(heap)
            .ptr_eq(heap.known().null.get(heap).erase());
        if result.as_tagged(heap).is_primitive(heap) && !is_null {
            bail!(heap, state, VmError::ProxyGetPrototypeOfNotObject);
        }
        check_proto_match(
            vm,
            heap,
            state,
            scope,
            target,
            result,
            VmError::ProxyGetPrototypeOfMismatch,
        )?;
        Ok(result)
    }

    /// `[[SetPrototypeOf]] ( V )`
    /// [ES 10.5.2](https://tc39.es/ecma262/#sec-proxy-object-internal-methods-and-internal-slots-setprototypeof-v)
    pub fn set_prototype_of(
        vm: &VM,
        heap: &mut Heap,
        state: &ThreadState,
        proxy: Handle<'_, ProxyObject>,
        proto: Handle<'_, Value>,
    ) -> Result<bool> {
        state.handle_scope(|scope| {
            let (target, result) = match run_trap(
                vm,
                heap,
                state,
                &scope,
                proxy,
                TrapCall {
                    trap: Trap::SetPrototypeOf,
                    key: None,
                    extra: &[proto],
                },
            )? {
                TrapResult::Forward(target) => {
                    return Object::set_prototype_of(vm, heap, state, target, proto);
                }
                TrapResult::Called { target, result } => (target, result),
            };
            if !result.as_tagged(heap).is_truthy(heap) {
                return Ok(false);
            }
            check_proto_match(
                vm,
                heap,
                state,
                &scope,
                target,
                proto,
                VmError::ProxySetPrototypeOfMismatch,
            )?;
            Ok(true)
        })
    }

    /// `[[IsExtensible]] ( )`
    /// [ES 10.5.3](https://tc39.es/ecma262/#sec-proxy-object-internal-methods-and-internal-slots-isextensible)
    pub fn is_extendable(
        vm: &VM,
        heap: &mut Heap,
        state: &ThreadState,
        proxy: Handle<'_, ProxyObject>,
    ) -> Result<bool> {
        state.handle_scope(|scope| {
            let (target, result) = match run_trap(
                vm,
                heap,
                state,
                &scope,
                proxy,
                TrapCall {
                    trap: Trap::IsExtensible,
                    key: None,
                    extra: &[],
                },
            )? {
                TrapResult::Forward(target) => {
                    return Object::is_extendable(vm, heap, state, target);
                }
                TrapResult::Called { target, result } => (target, result),
            };
            let trap_bool = result.as_tagged(heap).is_truthy(heap);
            if trap_bool != Object::is_extendable(vm, heap, state, target)? {
                bail!(heap, state, VmError::ProxyExtensibilityMismatch);
            }
            Ok(trap_bool)
        })
    }

    /// `[[PreventExtensions]] ( )`
    /// [ES 10.5.4](https://tc39.es/ecma262/#sec-proxy-object-internal-methods-and-internal-slots-preventextensions)
    pub fn prevent_extensions(
        vm: &VM,
        heap: &mut Heap,
        state: &ThreadState,
        proxy: Handle<'_, ProxyObject>,
    ) -> Result<bool> {
        state.handle_scope(|scope| {
            let (target, result) = match run_trap(
                vm,
                heap,
                state,
                &scope,
                proxy,
                TrapCall {
                    trap: Trap::PreventExtensions,
                    key: None,
                    extra: &[],
                },
            )? {
                TrapResult::Forward(target) => {
                    return Object::prevent_extensions(vm, heap, state, target);
                }
                TrapResult::Called { target, result } => (target, result),
            };
            if !result.as_tagged(heap).is_truthy(heap) {
                return Ok(false);
            }
            if Object::is_extendable(vm, heap, state, target)? {
                bail!(heap, state, VmError::ProxyPreventExtensionsTrue);
            }
            Ok(true)
        })
    }

    /// `[[GetOwnProperty]] ( P )`
    /// [ES 10.5.5](https://tc39.es/ecma262/#sec-proxy-object-internal-methods-and-internal-slots-getownproperty-p)
    pub fn get_own_property<'s>(
        vm: &VM,
        heap: &mut Heap,
        state: &ThreadState,
        scope: &'s HandleScope<'_>,
        proxy: Handle<'s, ProxyObject>,
        key: Handle<'_, Value>,
    ) -> Result<Option<PropertyDescriptor<'s>>> {
        let (target, result) = match run_trap(
            vm,
            heap,
            state,
            scope,
            proxy,
            TrapCall {
                trap: Trap::GetOwnPropertyDescriptor,
                key: Some(key),
                extra: &[],
            },
        )? {
            TrapResult::Forward(target) => {
                return Object::get_own_property(vm, heap, state, scope, target, key);
            }
            TrapResult::Called { target, result } => (target, result),
        };
        let undefined = heap.known().undefined.get_handle(heap, scope).erase();
        let is_undefined = result.as_tagged(heap).ptr_eq(undefined.as_tagged(heap));
        if !is_undefined && result.as_tagged(heap).is_primitive(heap) {
            bail!(heap, state, VmError::ProxyGetOwnPropertyDescriptorInvalid);
        }
        if is_undefined {
            check_false_invariant(
                vm,
                heap,
                state,
                scope,
                target,
                key,
                (
                    VmError::ProxyGetOwnPropertyDescriptorNonConfigurable,
                    VmError::ProxyGetOwnPropertyDescriptorNonExtensible,
                ),
            )?;
            return Ok(None);
        }
        let target_desc = Object::get_own_property(vm, heap, state, scope, target, key)?;
        let extensible = Object::is_extendable(vm, heap, state, target)?;
        let partial = Object::to_property_descriptor(vm, heap, state, scope, result)?;
        let desc = partial.complete_against(undefined, None);
        let desc_partial = PartialDescriptor::from(&desc);
        check_descriptor_invariant(
            heap,
            state,
            extensible,
            &desc_partial,
            target_desc.as_ref(),
            false,
        )?;
        Ok(Some(desc))
    }

    /// `[[DefineOwnProperty]] ( P, Desc )`
    /// [ES 10.5.6](https://tc39.es/ecma262/#sec-proxy-object-internal-methods-and-internal-slots-defineownproperty-p-desc)
    pub fn define_own_property<'s>(
        vm: &VM,
        heap: &mut Heap,
        state: &ThreadState,
        scope: &'s HandleScope<'_>,
        proxy: Handle<'s, ProxyObject>,
        req: DefineRequest<'s>,
    ) -> Result<bool> {
        let (target, handler, trap) =
            match enter_trap(vm, heap, state, scope, proxy, Trap::DefineProperty)? {
                TrapStep::Forward(target) => {
                    return Object::define_own_property(
                        vm,
                        heap,
                        state,
                        scope,
                        DefineRequest { target, ..req },
                    );
                }
                TrapStep::Ready {
                    target,
                    handler,
                    trap,
                } => (target, handler, trap),
            };
        let desc_obj = Object::from_property_descriptor(heap, scope, &req.descriptor)?;
        let key_arg = if req.key.as_tagged(heap).is_smi() {
            scope.handle(Convert::to_string(vm, heap, state, scope, req.key)?)
        } else {
            scope.handle(req.key.as_tagged(heap))
        };
        let result = call_trap(
            vm,
            heap,
            state,
            scope,
            trap,
            &[handler, target, key_arg, desc_obj],
        )?;
        if !result.as_tagged(heap).is_truthy(heap) {
            return Ok(false);
        }
        let desc = Object::get_own_property(vm, heap, state, scope, target, req.key)?;
        let extensible = Object::is_extendable(vm, heap, state, target)?;
        check_descriptor_invariant(
            heap,
            state,
            extensible,
            &req.descriptor,
            desc.as_ref(),
            true,
        )?;
        Ok(true)
    }

    /// `[[HasProperty]] ( P )`
    /// [ES 10.5.7](https://tc39.es/ecma262/#sec-proxy-object-internal-methods-and-internal-slots-hasproperty-p)
    pub fn has(
        vm: &VM,
        heap: &mut Heap,
        state: &ThreadState,
        proxy: Handle<'_, ProxyObject>,
        key: Handle<'_, Value>,
    ) -> Result<bool> {
        state.handle_scope(|scope| {
            let (target, result) = match run_trap(
                vm,
                heap,
                state,
                &scope,
                proxy,
                TrapCall {
                    trap: Trap::Has,
                    key: Some(key),
                    extra: &[],
                },
            )? {
                TrapResult::Forward(target) => {
                    return Object::has_property(vm, heap, state, target, key);
                }
                TrapResult::Called { target, result } => (target, result),
            };
            if result.as_tagged(heap).is_truthy(heap) {
                return Ok(true);
            }
            check_false_invariant(
                vm,
                heap,
                state,
                &scope,
                target,
                key,
                (
                    VmError::ProxyHasNonConfigurable,
                    VmError::ProxyHasHiddenNonExtensible,
                ),
            )?;
            Ok(false)
        })
    }

    /// `[[Get]] ( P, Receiver )`
    /// [ES 10.5.8](https://tc39.es/ecma262/#sec-proxy-object-internal-methods-and-internal-slots-get-p-receiver)
    pub fn get<'s>(
        vm: &VM,
        heap: &mut Heap,
        state: &ThreadState,
        scope: &'s HandleScope<'_>,
        proxy: Handle<'_, ProxyObject>,
        receiver: Handle<'_, Value>,
        key: Handle<'_, Value>,
    ) -> Result<Handle<'s, Value>> {
        let (target, result) = match run_trap(
            vm,
            heap,
            state,
            scope,
            proxy,
            TrapCall {
                trap: Trap::Get,
                key: Some(key),
                extra: &[receiver],
            },
        )? {
            TrapResult::Forward(target) => {
                let value = Object::get_property(
                    vm,
                    heap,
                    state,
                    GetRequest {
                        holder: target,
                        receiver,
                        key,
                        realm: None,
                        identity: None,
                        on_miss: MissMode::Undefined,
                    },
                )?;
                return Ok(scope.handle(value));
            }
            TrapResult::Called { target, result } => (target, result),
        };
        check_get_set_invariant(
            vm,
            heap,
            state,
            scope,
            target,
            key,
            AccessCheck::Get(result),
        )?;
        Ok(result)
    }

    /// `[[Set]] ( P, V, Receiver )`
    /// [ES 10.5.9](https://tc39.es/ecma262/#sec-proxy-object-internal-methods-and-internal-slots-set-p-v-receiver)
    pub fn set(
        vm: &VM,
        heap: &mut Heap,
        state: &ThreadState,
        proxy: Handle<'_, ProxyObject>,
        req: SetRequest<'_>,
    ) -> Result<bool> {
        state.handle_scope(|scope| {
            let (target, result) = match run_trap(
                vm,
                heap,
                state,
                &scope,
                proxy,
                TrapCall {
                    trap: Trap::Set,
                    key: Some(req.key),
                    extra: &[req.value, req.receiver],
                },
            )? {
                TrapResult::Forward(target) => {
                    let applied = Object::set_property(
                        vm,
                        heap,
                        state,
                        SetRequest {
                            start: target,
                            semantics: StoreSemantics::Shadow,
                            contextual: false,
                            mode: LanguageMode::Sloppy,
                            ..req
                        },
                    )?;
                    return Ok(!matches!(applied, SetApplied::Rejected));
                }
                TrapResult::Called { target, result } => (target, result),
            };
            if !result.as_tagged(heap).is_truthy(heap) {
                return Ok(false);
            }
            check_get_set_invariant(
                vm,
                heap,
                state,
                &scope,
                target,
                req.key,
                AccessCheck::Set(req.value),
            )?;
            Ok(true)
        })
    }

    /// `[[Delete]] ( P )`
    /// [ES 10.5.10](https://tc39.es/ecma262/#sec-proxy-object-internal-methods-and-internal-slots-delete-p)
    pub fn delete(
        vm: &VM,
        heap: &mut Heap,
        state: &ThreadState,
        proxy: Handle<'_, ProxyObject>,
        key: Handle<'_, Value>,
    ) -> Result<bool> {
        state.handle_scope(|scope| {
            let (target, result) = match run_trap(
                vm,
                heap,
                state,
                &scope,
                proxy,
                TrapCall {
                    trap: Trap::DeleteProperty,
                    key: Some(key),
                    extra: &[],
                },
            )? {
                TrapResult::Forward(target) => {
                    return Object::delete_property(vm, heap, state, target, key);
                }
                TrapResult::Called { target, result } => (target, result),
            };
            if !result.as_tagged(heap).is_truthy(heap) {
                return Ok(false);
            }
            check_false_invariant(
                vm,
                heap,
                state,
                &scope,
                target,
                key,
                (
                    VmError::ProxyDeleteNonConfigurable,
                    VmError::ProxyDeleteNonExtensible,
                ),
            )?;
            Ok(true)
        })
    }

    /// `[[OwnPropertyKeys]] ( )`
    /// [ES 10.5.11](https://tc39.es/ecma262/#sec-proxy-object-internal-methods-and-internal-slots-ownpropertykeys)
    pub fn own_keys<'s>(
        vm: &VM,
        heap: &mut Heap,
        state: &ThreadState,
        scope: &'s HandleScope<'_>,
        proxy: Handle<'s, ProxyObject>,
    ) -> Result<Vec<Handle<'s, Value>>> {
        let (target, raw) = match run_trap(
            vm,
            heap,
            state,
            scope,
            proxy,
            TrapCall {
                trap: Trap::OwnKeys,
                key: None,
                extra: &[],
            },
        )? {
            TrapResult::Forward(target) => {
                return Object::own_property_keys(vm, heap, state, scope, target);
            }
            TrapResult::Called { target, result } => (target, result),
        };
        if raw.as_tagged(heap).is_primitive(heap) {
            bail!(heap, state, VmError::CreateListFromArrayLikeNonObject);
        }
        let length = Object::length_of_array_like(vm, heap, state, scope, raw)?;
        let mut trap_result: Vec<Handle<'s, Value>> = Vec::with_capacity(length as usize);
        for index in 0..length {
            let key = scope.handle(Smi::new(index as i64).into_tagged());
            let value = scope.handle(Object::get_property(
                vm,
                heap,
                state,
                GetRequest {
                    holder: raw,
                    receiver: raw,
                    key: key.erase(),
                    realm: None,
                    identity: None,
                    on_miss: MissMode::Undefined,
                },
            )?);
            if StringRef::try_from(heap, value.as_tagged(heap)).is_none()
                && value.as_tagged(heap).get_as::<Symbol>(heap).is_none()
            {
                bail!(heap, state, VmError::ProxyOwnKeysInvalidKey);
            }
            if trap_result
                .iter()
                .any(|other| same_key(heap, other.as_tagged(heap), value.as_tagged(heap)))
            {
                bail!(heap, state, VmError::ProxyOwnKeysDuplicate);
            }
            trap_result.push(value);
        }

        let extensible = Object::is_extendable(vm, heap, state, target)?;
        let target_keys = Object::own_property_keys(vm, heap, state, scope, target)?;
        let (mut configurable, mut non_configurable) = (Vec::new(), Vec::new());
        for key in target_keys {
            let desc = Object::get_own_property(vm, heap, state, scope, target, key)?;
            if desc.is_some_and(|d| !d.is_configurable()) {
                non_configurable.push(key);
            } else {
                configurable.push(key);
            }
        }
        if extensible && non_configurable.is_empty() {
            return Ok(trap_result);
        }
        let mut unchecked = trap_result.clone();
        for (keys, err, check) in [
            (
                &non_configurable,
                VmError::ProxyOwnKeysNonConfigurable,
                true,
            ),
            (
                &configurable,
                VmError::ProxyOwnKeysNonExtensible,
                !extensible,
            ),
        ] {
            if !check {
                continue;
            }
            for &key in keys {
                let Some(pos) = unchecked
                    .iter()
                    .position(|item| same_key(heap, item.as_tagged(heap), key.as_tagged(heap)))
                else {
                    return Err(Errors::throw(heap, state, err));
                };
                unchecked.remove(pos);
            }
        }
        if !extensible && !unchecked.is_empty() {
            bail!(heap, state, VmError::ProxyOwnKeysNonExtensible);
        }
        Ok(trap_result)
    }

    /// `[[Call]] ( thisArgument, argumentsList )`
    /// [ES 10.5.12](https://tc39.es/ecma262/#sec-proxy-object-internal-methods-and-internal-slots-call-thisargument-argumentslist)
    pub fn apply<'a>(
        vm: &'a VM,
        heap: &'a mut Heap,
        state: &'a ThreadState,
        proxy: Handle<'_, ProxyObject>,
        args: Args,
    ) -> Result<Tagged<'a, Value>> {
        state.handle_scope(|scope| {
            let args: Vec<Handle<'_, Value>> = (0..args.len())
                .map(|i| scope.handle(args.get_handle(heap, i).as_tagged(heap)))
                .collect();
            let this_arg = args
                .first()
                .copied()
                .unwrap_or_else(|| heap.known().undefined.get_handle(heap, &scope).erase());
            let (target, handler, trap) =
                match enter_trap(vm, heap, state, &scope, proxy, Trap::Apply)? {
                    TrapStep::Forward(target) => {
                        let mut all = Vec::with_capacity(args.len().max(1));
                        all.push(this_arg.as_tagged(heap));
                        for h in args.iter().skip(1) {
                            all.push(h.as_tagged(heap));
                        }
                        return HostCtx::enter(
                            vm,
                            state.runtime(vm, heap),
                            heap,
                            state,
                            target,
                            scope.stage(&all),
                            None,
                        );
                    }
                    TrapStep::Ready {
                        target,
                        handler,
                        trap,
                    } => (target, handler, trap),
                };
            let rest = if args.len() > 1 { &args[1..] } else { &[] };
            let arr = heap
                .new_array(&scope, scope.stage_handles(rest))
                .as_handle(&scope)
                .erase();
            let result = call_trap(
                vm,
                heap,
                state,
                &scope,
                trap,
                &[handler, target, this_arg, arr],
            )?;
            Ok(result.as_tagged(heap))
        })
    }

    /// `[[Construct]] ( argumentsList, newTarget )`
    /// [ES 10.5.13](https://tc39.es/ecma262/#sec-proxy-object-internal-methods-and-internal-slots-construct-argumentslist-newtarget)
    pub fn construct<'a>(
        vm: &'a VM,
        heap: &'a mut Heap,
        state: &'a ThreadState,
        proxy: Handle<'_, ProxyObject>,
        args: Args,
        new_target: Handle<'_, Value>,
    ) -> Result<Tagged<'a, Value>> {
        state.handle_scope(|scope| {
            let args: Vec<Handle<'_, Value>> = (0..args.len())
                .map(|i| scope.handle(args.get_handle(heap, i).as_tagged(heap)))
                .collect();
            let (target, handler, trap) =
                match enter_trap(vm, heap, state, &scope, proxy, Trap::Construct)? {
                    TrapStep::Forward(target) => {
                        return Object::construct_forward(
                            vm, heap, state, target, &args, new_target,
                        );
                    }
                    TrapStep::Ready {
                        target,
                        handler,
                        trap,
                    } => (target, handler, trap),
                };
            let arr = heap
                .new_array(&scope, scope.stage_handles(&args))
                .as_handle(&scope)
                .erase();
            let result = call_trap(
                vm,
                heap,
                state,
                &scope,
                trap,
                &[handler, target, arr, new_target],
            )?;
            if result.as_tagged(heap).is_primitive(heap) {
                bail!(heap, state, VmError::ProxyConstructNotObject);
            }
            Ok(result.as_tagged(heap))
        })
    }
}
