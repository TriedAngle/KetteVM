//! `Object` property and prototype operations over `lookup`, `transition`, and `prototype`.

use crate::exotic::ExoticOps;
use crate::lookup::{
    Hit, LoadFeedback, Lookup, LookupMode, PropertyHit, PropertyKind, PropertyLocation,
    StoreFeedback, StoreOutcome,
};
use crate::prototype::Prototype;
use crate::proxy::Proxy;
use crate::transition::{Edit, Resolved, Row, Slots, Transition};
use crate::{
    AccessorInfo, AccessorPairInit, Args, CallInfo, DenseString, Dynamic, ElementsKind, FixedArray,
    FixedArrayInit, Handle, HandleScope, Heap, HeapRef, HostCtx, Key, LanguageMode, Map, MapKind,
    Name, NameDictionary, NativeIndex, Object, PartialDescriptor, PropertyDescriptor, Realm,
    Result, SetApplied, SlotFlags, SlotName, Smi, StringOwn, ThreadState, VM, Value,
    VmError, bail,
};

pub const MAX_FAST_PROPERTIES: usize = 1024;

/// Store semantics: Self-style writes through to an inherited writable slot;
/// JS-style shadows it with a new own property on the receiver.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum StoreSemantics {
    WriteThrough,
    Shadow,
}

/// Storage location of an own property, for apply without a second lookup.
enum OwnPropertyLocation<'s> {
    MapSlot(usize),
    Dictionary(usize),
    Element(usize),
    NativeAccessor {
        index: usize,
        info: Handle<'s, AccessorInfo>,
        flags: SlotFlags,
    },
    Parent,
}

struct OwnProperty<'s> {
    desc: PropertyDescriptor<'s>,
    location: Option<OwnPropertyLocation<'s>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum MissMode {
    Undefined,
    Hole,
    Throw,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ParentMode {
    /// Preserve existing prototype only if receiver is callable; publish transition.
    Default,
    /// Preserve existing single prototype as fallback; publish transition.
    Preserve,
    /// Preserve existing single prototype without publishing a transition edge.
    PreserveUncached,
}

#[derive(Clone, Copy)]
pub struct GetRequest<'s, 'r> {
    pub holder: Handle<'s, Dynamic>,
    pub receiver: Handle<'s, Dynamic>,
    pub key: Handle<'s, Dynamic>,
    pub realm: Option<&'r Realm>,
    pub identity: Option<Handle<'s, Map>>,
    pub on_miss: MissMode,
}

impl<'s, 'r> GetRequest<'s, 'r> {
    pub fn new(holder: Handle<'s, Dynamic>, key: Handle<'s, Dynamic>) -> Self {
        Self {
            holder,
            receiver: holder,
            key,
            realm: None,
            identity: None,
            on_miss: MissMode::Undefined,
        }
    }
}

#[derive(Clone, Copy)]
pub struct SetRequest<'s> {
    pub start: Handle<'s, Dynamic>,
    pub receiver: Handle<'s, Dynamic>,
    pub key: Handle<'s, Dynamic>,
    pub value: Handle<'s, Dynamic>,
    pub semantics: StoreSemantics,
    pub contextual: bool,
    pub mode: LanguageMode,
}

#[derive(Clone, Copy)]
pub struct DefineRequest<'s> {
    pub target: Handle<'s, Dynamic>,
    pub key: Handle<'s, Dynamic>,
    pub descriptor: PartialDescriptor<'s>,
}

pub enum AddOwnOutcome<'s> {
    Rejected,
    AddedSlowOrElement,
    Transition(Resolved<Handle<'s, Map>>),
}

struct DefineTarget<'s> {
    receiver: Handle<'s, Object>,
    name: Handle<'s, SlotName>,
    current: Option<OwnProperty<'s>>,
}

impl Object {
    /// `[[Get]] ( propertyKey, receiver )`
    /// [ES 10.1.8](https://tc39.es/ecma262/#sec-ordinary-object-internal-methods-and-internal-slots-get-p-receiver)
    /// Single-walk property read returning both value and IC feedback.
    pub fn get_property_with_feedback<'s>(
        vm: &VM,
        heap: &mut Heap,
        state: &ThreadState,
        scope: &'s HandleScope<'_>,
        req: GetRequest<'_, '_>,
    ) -> Result<(Handle<'s, Dynamic>, LoadFeedback<'s>)> {
        if req.holder.get(heap).is_nullish(heap) {
            bail!(heap, state, VmError::CannotReadPropertyOfNullish);
        }
        let hit = Lookup::find_value(
            heap,
            req.holder.get(heap),
            req.key.get(heap),
            LookupMode::Chain { realm: req.realm },
        );
        let feedback = req.identity.map_or(LoadFeedback::Slow, |id| {
            LoadFeedback::from_hit(
                heap,
                scope,
                req.receiver.get(heap),
                id.get(heap),
                req.key.get(heap).as_name(),
                &hit,
            )
        });
        let value = match hit {
            Hit::Miss => match req.on_miss {
                MissMode::Undefined => heap.known().undefined.get_handle(heap, scope).erase(),
                MissMode::Hole => heap.known().the_hole.get_handle(heap, scope).erase(),
                MissMode::Throw => {
                    let text = req
                        .key
                        .get(heap)
                        .cast::<DenseString>(heap)
                        .map(|s| s.to_rust_string(heap))
                        .unwrap_or_default();
                    bail!(heap, state, VmError::NotDefined, &text);
                }
            },
            Hit::Proxy(proxy) => {
                let proxy = scope.handle(proxy);
                if req.on_miss == MissMode::Hole && !Proxy::has(vm, heap, state, proxy, req.key)? {
                    heap.known().the_hole.get_handle(heap, scope).erase()
                } else {
                    Proxy::get(vm, heap, state, scope, proxy, req.receiver, req.key)?
                }
            }
            Hit::Parent { value, .. }
            | Hit::Property(PropertyHit {
                kind: PropertyKind::Data(value),
                ..
            }) => scope.handle(value),
            Hit::StringOwn { holder, own } => {
                let holder = scope.handle(holder);
                StringOwn::value(heap, scope, holder, own)
            }
            Hit::Property(PropertyHit {
                kind: PropertyKind::Accessor(pair),
                ..
            }) => {
                let undefined = heap.known().undefined.get_handle(heap, scope).erase();
                let getter = scope.handle(pair.get.get(heap));
                if getter.get(heap) == undefined.get(heap) {
                    undefined
                } else {
                    let args = scope.stage(&[req.receiver.get(heap)]);
                    scope.handle(HostCtx::enter(
                        vm,
                        state.runtime(vm, heap),
                        heap,
                        state,
                        getter,
                        args,
                        None,
                    )?)
                }
            }
            Hit::Property(PropertyHit {
                holder,
                kind: PropertyKind::Native(info),
                ..
            }) => {
                let getter = info.getter();
                let accessor = scope.handle(info.erase());
                let holder = scope.handle(holder.erase());
                scope.handle(native_get(vm, heap, state, getter, accessor, holder)?)
            }
        };
        Ok((value, feedback))
    }

    pub fn get_property<'h>(
        vm: &'h VM,
        heap: &'h mut Heap,
        state: &'h ThreadState,
        req: GetRequest<'_, '_>,
    ) -> Result<Value<'h>> {
        state.handle_scope(|scope| {
            let (value, _) = Self::get_property_with_feedback(vm, heap, state, &scope, req)?;
            Ok(value.get(heap))
        })
    }

    pub fn get_data_property<'h>(heap: &'h Heap, start: Value<'h>, key: Value<'h>) -> Value<'h> {
        match Lookup::find_value(heap, start, key, LookupMode::Chain { realm: None }) {
            Hit::Parent { value, .. }
            | Hit::Property(PropertyHit {
                kind: PropertyKind::Data(value),
                ..
            }) => value,
            Hit::Property(PropertyHit {
                holder,
                kind: PropertyKind::Native(_),
                ..
            }) => ExoticOps::for_object(heap, holder.upcast())
                .read_native_value
                .and_then(|read| read(heap, holder, key.as_name()))
                .unwrap_or_else(|| heap.known().undefined.get(heap).erase()),
            _ => heap.known().undefined.get(heap).erase(),
        }
    }

    /// `[[Set]] ( propertyKey, value, receiver )`
    /// [ES 10.1.9](https://tc39.es/ecma262/#sec-ordinary-object-internal-methods-and-internal-slots-set-p-v-receiver)
    /// Single-walk property store returning both `SetApplied` and `StoreFeedback`.
    pub fn set_property_with_feedback<'s>(
        vm: &VM,
        heap: &mut Heap,
        state: &ThreadState,
        scope: &'s HandleScope<'_>,
        req: SetRequest<'_>,
    ) -> Result<StoreOutcome<'s>> {
        if req.receiver.get(heap).is_nullish(heap) {
            bail!(heap, state, VmError::CannotSetPropertyOfNullish);
        }
        let slow = |applied| StoreOutcome {
            applied,
            feedback: StoreFeedback::Slow,
        };
        let receiver_is_object = req.receiver.get(heap).is_object(heap);
        let same_origin = req.start.get(heap).ptr_eq(req.receiver.get(heap));
        let hit = Lookup::find_value(
            heap,
            req.start.get(heap),
            req.key.get(heap),
            LookupMode::Chain { realm: None },
        );
        let outcome = match hit {
            Hit::Proxy(proxy) => {
                let proxy = scope.handle(proxy);
                let ok = Proxy::set(vm, heap, state, proxy, req)?;
                slow(if ok {
                    SetApplied::Done
                } else {
                    SetApplied::Rejected
                })
            }
            Hit::StringOwn { .. } => slow(SetApplied::Rejected),
            Hit::Property(p) => match p.kind {
                PropertyKind::Accessor(pair) => {
                    let setter = scope.handle(pair.set.get(heap));
                    let pair_h = matches!(p.location, PropertyLocation::MapSlot { .. })
                        .then(|| scope.handle(pair));
                    let own = p.holder.erase().ptr_eq(req.receiver.get(heap));
                    let applied =
                        run_setter(vm, heap, state, scope, req.receiver, req.value, setter)?;
                    StoreOutcome {
                        applied,
                        feedback: pair_h.map_or(StoreFeedback::Slow, |pair| {
                            StoreFeedback::Setter { pair, own }
                        }),
                    }
                }
                PropertyKind::Native(info) => {
                    let own = p.holder.erase().ptr_eq(req.receiver.get(heap));
                    if !own {
                        if !receiver_is_object {
                            slow(SetApplied::Rejected)
                        } else {
                            define_missing(vm, heap, state, scope, req, same_origin)?
                        }
                    } else if !p.flags.is_writable() {
                        slow(SetApplied::Rejected)
                    } else {
                        let setter = info.setter();
                        let accessor = scope.handle(info.erase());
                        let feedback = setter.map_or(StoreFeedback::Slow, |index| {
                            StoreFeedback::NativeSetter {
                                index,
                                info: accessor,
                            }
                        });
                        let applied = native_set(
                            vm,
                            heap,
                            state,
                            scope,
                            setter,
                            CallInfo {
                                callee: Some(accessor),
                                receiver: req.receiver,
                                new_target: None,
                            },
                            req.value,
                        )?;
                        StoreOutcome { applied, feedback }
                    }
                }
                PropertyKind::Data(_) => {
                    let receiver = req.receiver.get(heap);
                    let own = p.holder.erase().ptr_eq(receiver);
                    if !p.flags.is_writable() || !receiver_is_object {
                        slow(SetApplied::Rejected)
                    } else if !own && req.semantics == StoreSemantics::Shadow {
                        define_missing(vm, heap, state, scope, req, same_origin)?
                    } else {
                        match p.location {
                            PropertyLocation::MapSlot { offset, .. } => {
                                let offset = offset as usize;
                                p.holder.slots(heap).set(heap, offset, req.value.get(heap));
                                StoreOutcome {
                                    applied: SetApplied::Done,
                                    feedback: if own {
                                        StoreFeedback::Field { offset }
                                    } else {
                                        StoreFeedback::Slow
                                    },
                                }
                            }
                            PropertyLocation::Dictionary(entry) => {
                                let dict = p
                                    .holder
                                    .property_dictionary(heap)
                                    .expect("slow holder has a dictionary");
                                dict.set_entry(
                                    heap,
                                    entry,
                                    req.value.get(heap),
                                    dict.details_at(heap, entry),
                                );
                                slow(SetApplied::Done)
                            }
                            PropertyLocation::Element(index) => {
                                if own
                                    && let Some(on_set) =
                                        ExoticOps::for_object(heap, p.holder.upcast())
                                            .on_element_set
                                {
                                    on_set(heap, p.holder, index, req.value.get(heap));
                                }
                                let holder = scope.handle(p.holder);
                                let value = scope.handle(req.value.get(heap));
                                Object::store_array_element(heap, scope, &holder, index, &value);
                                slow(SetApplied::Done)
                            }
                        }
                    }
                }
            },
            Hit::Parent { holder, slot, .. } => {
                if holder.erase().ptr_eq(req.receiver.get(heap)) {
                    if holder.map(heap).kind().is_frozen() {
                        slow(SetApplied::Rejected)
                    } else {
                        let pairs = holder
                            .map(heap)
                            .prototype
                            .get(heap)
                            .cast::<FixedArray>(heap)
                            .expect("parent hit implies a parent list");
                        let value = req.value.get(heap);
                        pairs.element_slot(slot).set(heap, pairs, value);
                        Map::mark_prototype_value(heap, value);
                        slow(SetApplied::Done)
                    }
                } else if receiver_is_object {
                    define_missing(vm, heap, state, scope, req, same_origin)?
                } else {
                    slow(SetApplied::Rejected)
                }
            }
            Hit::Miss => {
                if !receiver_is_object {
                    slow(SetApplied::Rejected)
                } else {
                    if req.contextual
                        && req.mode.is_strict()
                        && state.runtime(vm, heap).realm().is_some_and(|r| {
                            req.receiver
                                .get(heap)
                                .ptr_eq(r.global_object.get(heap).erase())
                        })
                    {
                        bail!(heap, state, VmError::UninitializedVariable);
                    }
                    define_missing(vm, heap, state, scope, req, same_origin)?
                }
            }
        };
        if matches!(outcome.applied, SetApplied::Rejected) && req.mode.is_strict() {
            bail!(heap, state, VmError::CannotSetProperty);
        }
        Ok(outcome)
    }

    pub fn set_property(
        vm: &VM,
        heap: &mut Heap,
        state: &ThreadState,
        req: SetRequest<'_>,
    ) -> Result<SetApplied> {
        state.handle_scope(|scope| {
            Ok(Self::set_property_with_feedback(vm, heap, state, &scope, req)?.applied)
        })
    }

    /// `[[HasProperty]] ( propertyKey )`
    /// [ES 10.1.7](https://tc39.es/ecma262/#sec-ordinary-object-internal-methods-and-internal-slots-hasproperty-p)
    pub fn has_property(
        vm: &VM,
        heap: &mut Heap,
        state: &ThreadState,
        start: Handle<'_, Dynamic>,
        key: Handle<'_, Dynamic>,
    ) -> Result<bool> {
        state.handle_scope(|scope| {
            if start.get(heap).is_nullish(heap) {
                bail!(heap, state, VmError::CannotCheckPropertyOfNullish);
            }
            match Lookup::find_value(
                heap,
                start.get(heap),
                key.get(heap),
                LookupMode::Chain { realm: None },
            ) {
                Hit::Proxy(proxy) => {
                    let proxy = scope.handle(proxy);
                    Proxy::has(vm, heap, state, proxy, key)
                }
                Hit::Miss => Ok(false),
                _ => Ok(true),
            }
        })
    }

    /// `[[GetOwnProperty]] ( propertyKey )`
    /// [ES 10.1.5](https://tc39.es/ecma262/#sec-ordinary-object-internal-methods-and-internal-slots-getownproperty-p)
    /// [ES 10.4.3.1](https://tc39.es/ecma262/#sec-string-exotic-objects-getownproperty-p)
    /// [ES 10.5.5](https://tc39.es/ecma262/#sec-proxy-object-internal-methods-and-internal-slots-getownproperty-p)
    pub fn get_own_property<'s>(
        vm: &VM,
        heap: &mut Heap,
        state: &ThreadState,
        scope: &'s HandleScope<'_>,
        obj: Handle<'_, Dynamic>,
        key: Handle<'_, Dynamic>,
    ) -> Result<Option<PropertyDescriptor<'s>>> {
        if obj.get(heap).is_nullish(heap) {
            bail!(heap, state, VmError::CannotGetPropertyOfNullish);
        }
        (ExoticOps::for_value(heap, obj.get(heap)).get_own_property)(
            vm, heap, state, scope, obj, key,
        )
    }

    /// `[[OwnPropertyKeys]] ( )`
    /// [ES 10.1.11](https://tc39.es/ecma262/#sec-ordinary-object-internal-methods-and-internal-slots-ownpropertykeys)
    /// [ES 10.4.3.3](https://tc39.es/ecma262/#sec-string-exotic-objects-ownpropertykeys)
    /// [ES 10.5.11](https://tc39.es/ecma262/#sec-proxy-object-internal-methods-and-internal-slots-ownpropertykeys)
    pub fn own_property_keys<'s>(
        vm: &VM,
        heap: &mut Heap,
        state: &ThreadState,
        scope: &'s HandleScope<'_>,
        target: Handle<'_, Dynamic>,
    ) -> Result<Vec<Handle<'s, Dynamic>>> {
        (ExoticOps::for_value(heap, target.get(heap)).own_property_keys)(
            vm, heap, state, scope, target,
        )
    }

    pub fn get_own_property_ordinary<'s>(
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        receiver: Handle<'_, Dynamic>,
        key: Handle<'_, Dynamic>,
    ) -> Option<PropertyDescriptor<'s>> {
        own_property_located(heap, scope, receiver, key).map(|p| p.desc)
    }

    /// Add an absent own property: handles canonical elements, slow dictionary
    /// migration, indexable marking, and map transitions.
    pub fn add_own_property<'s>(
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        receiver: Handle<'_, Object>,
        name: Handle<'s, SlotName>,
        desc: PropertyDescriptor<'s>,
    ) -> AddOwnOutcome<'s> {
        if let Some(Key::Element(i)) = name.get(heap).erase().classify_key(heap) {
            let obj = receiver.get(heap);
            let can_add = ExoticOps::for_object(heap, obj.upcast())
                .can_add_element
                .is_none_or(|check| check(heap, obj, i));
            let absent = Self::element_own_descriptor(heap, scope, obj, i).is_none();
            if absent && (!can_add || !obj.map(heap).kind().is_extendable()) {
                return AddOwnOutcome::Rejected;
            }
            return if Self::define_element(heap, scope, receiver, i, desc, None) {
                AddOwnOutcome::AddedSlowOrElement
            } else {
                AddOwnOutcome::Rejected
            };
        }
        let obj = receiver.get(heap);
        if !obj.map(heap).kind().is_extendable() {
            return AddOwnOutcome::Rejected;
        }
        let strings = &heap.known().strings;
        let name_word = name.get(heap).erase();
        if name_word.ptr_eq(strings.index_get.get(heap).erase())
            || name_word.ptr_eq(strings.index_set.get(heap).erase())
        {
            let map = obj.map(heap);
            map.mark_flags(MapKind::INDEXABLE, heap);
            Prototype::invalidate(heap, map, MapKind::INDEXABLE);
        }
        let map = obj.map(heap);
        let should_migrate = !obj.is_slow_properties(heap)
            && map.descriptor_count() >= MAX_FAST_PROPERTIES
            && map.kind().is_plain_object()
            && !map.kind().has_internal_slots()
            && map.descriptors().iter().all(|d| {
                !(d.flags().is_accessor() && d.value.get(heap).cast::<AccessorInfo>(heap).is_some())
            });
        if should_migrate {
            let old_map = NameDictionary::migrate_object(heap, scope, receiver);
            Prototype::invalidate(heap, old_map.get(heap), MapKind::NONE);
        }
        if receiver.get(heap).is_slow_properties(heap) {
            let dict = scope.handle(
                receiver
                    .get(heap)
                    .property_dictionary(heap)
                    .expect("slow receiver has a property dictionary"),
            );
            let value = descriptor_to_dict_value(heap, scope, desc);
            let table = NameDictionary::insert(heap, scope, &dict, name, value, desc.flags());
            if table.get(heap) != dict.get(heap) {
                receiver
                    .get(heap)
                    .slots(heap)
                    .set(heap, 0, table.get(heap).erase());
            }
            Prototype::invalidate(heap, receiver.get(heap).map(heap), MapKind::NONE);
            return AddOwnOutcome::AddedSlowOrElement;
        }
        let flags = desc.flags();
        let (row, value) = descriptor_to_row(desc);
        let resolved = Transition::apply_edit(
            heap,
            scope,
            receiver,
            Edit::Add { name, flags, row },
            value,
            MapKind::NONE,
        );
        AddOwnOutcome::Transition(resolved)
    }

    /// `[[DefineOwnProperty]] ( propertyKey, propertyDesc )`
    /// [ES 10.1.6](https://tc39.es/ecma262/#sec-ordinary-object-internal-methods-and-internal-slots-defineownproperty-p-desc)
    /// [ES 10.4.2.1](https://tc39.es/ecma262/#sec-array-exotic-objects-defineownproperty-p-desc)
    /// [ES 10.4.3.2](https://tc39.es/ecma262/#sec-string-exotic-objects-defineownproperty-p-desc)
    /// [ES 10.4.4.2](https://tc39.es/ecma262/#sec-arguments-exotic-objects-defineownproperty-p-desc)
    /// [ES 10.5.6](https://tc39.es/ecma262/#sec-proxy-object-internal-methods-and-internal-slots-defineownproperty-p-desc)
    pub fn define_own_property<'s>(
        vm: &VM,
        heap: &mut Heap,
        state: &ThreadState,
        scope: &'s HandleScope<'_>,
        req: DefineRequest<'s>,
    ) -> Result<bool> {
        (ExoticOps::for_value(heap, req.target.get(heap)).define_own_property)(
            vm, heap, state, scope, req,
        )
    }

    /// `DefinePropertyOrThrow ( O, P, desc )`
    /// [ES 7.3.7](https://tc39.es/ecma262/#sec-definepropertyorthrow)
    /// Defines an own property or throws a `TypeError` when rejected.
    pub fn define_property_or_throw<'s>(
        vm: &VM,
        heap: &mut Heap,
        state: &ThreadState,
        scope: &'s HandleScope<'_>,
        req: DefineRequest<'s>,
    ) -> Result<()> {
        if !Self::define_own_property(vm, heap, state, scope, req)? {
            bail!(heap, state, VmError::CannotRedefineProperty);
        }
        Ok(())
    }

    pub fn define_own_property_ordinary<'s>(
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        receiver: Handle<'_, Object>,
        name: Handle<'s, SlotName>,
        desc: PropertyDescriptor<'s>,
    ) -> bool {
        let receiver_val = scope.handle(receiver.get(heap).erase());
        let name_val = scope.handle(name.get(heap).erase());
        let current = own_property_located(heap, scope, receiver_val, name_val);
        let partial = PartialDescriptor::from(&desc);
        define_own_apply(
            heap,
            scope,
            DefineTarget {
                receiver,
                name,
                current,
            },
            &partial,
        )
    }

    /// `[[Delete]] ( propertyKey )`
    /// [ES 10.1.10](https://tc39.es/ecma262/#sec-ordinary-object-internal-methods-and-internal-slots-delete-p)
    /// [ES 10.5.10](https://tc39.es/ecma262/#sec-proxy-object-internal-methods-and-internal-slots-delete-p)
    pub fn delete_property(
        vm: &VM,
        heap: &mut Heap,
        state: &ThreadState,
        target: Handle<'_, Dynamic>,
        key: Handle<'_, Dynamic>,
    ) -> Result<bool> {
        state.handle_scope(|scope| {
            let raw = target.get(heap);
            if raw.is_nullish(heap) {
                bail!(heap, state, VmError::CannotDeletePropertyOfNullish);
            }
            (ExoticOps::for_value(heap, raw).delete_property)(vm, heap, state, &scope, target, key)
        })
    }

    pub fn delete_own_property(
        _vm: &VM,
        heap: &mut Heap,
        state: &ThreadState,
        scope: &HandleScope<'_>,
        receiver: Handle<'_, Object>,
        key: Handle<'_, Dynamic>,
    ) -> Result<bool> {
        let Some(classified) = key.get(heap).classify_key(heap) else {
            bail!(heap, state, VmError::InvalidPropertyKey);
        };
        match classified {
            Key::Element(i) => {
                let obj = receiver.get(heap);
                if let Some(dict) = obj.element_dictionary(heap) {
                    if let Some(entry) = dict.find(heap, i) {
                        if !dict.details_at(heap, entry).is_configurable() {
                            return Ok(false);
                        }
                        dict.delete(heap, i);
                        Prototype::invalidate(heap, obj.map(heap), MapKind::NONE);
                    }
                } else if i < obj.max_element_index(heap)
                    && let Some(elements) = obj.elements_array(heap)
                    && i < elements.len()
                    && elements.at(heap, i) != heap.known().the_hole.get(heap)
                {
                    if obj.map(heap).kind().is_frozen() {
                        return Ok(false);
                    }
                    elements.set(heap, i, heap.known().the_hole.get(heap).erase());
                    Self::promote_elements(heap, scope, receiver, ElementsKind::Holey);
                    Prototype::invalidate(heap, receiver.get(heap).map(heap), MapKind::NONE);
                }
                let obj = receiver.get(heap);
                if let Some(on_delete) = ExoticOps::for_object(heap, obj.upcast()).on_element_delete
                {
                    on_delete(heap, obj, i);
                }
                Ok(true)
            }
            Key::Name(name) => {
                let obj = receiver.get(heap);
                if let Some(dict) = obj.property_dictionary(heap) {
                    let Some(entry) = dict.find(heap, name) else {
                        return Ok(true);
                    };
                    if !dict.details_at(heap, entry).is_configurable() {
                        return Ok(false);
                    }
                    dict.delete(heap, name);
                    Prototype::invalidate(heap, obj.map(heap), MapKind::NONE);
                    return Ok(true);
                }
                let map = obj.map(heap);
                let Some(index) = map.descriptors().iter().position(|d| d.name(heap) == name)
                else {
                    return Ok(true);
                };
                if !map.descriptor(index).flags().is_configurable() {
                    return Ok(false);
                }
                Transition::apply_edit(
                    heap,
                    scope,
                    receiver,
                    Edit::Remove { index },
                    None,
                    MapKind::NONE,
                );
                Ok(true)
            }
        }
    }

    /// `[[IsExtensible]] ( )`
    /// [ES 10.1.3](https://tc39.es/ecma262/#sec-ordinary-object-internal-methods-and-internal-slots-isextensible)
    /// [ES 10.5.3](https://tc39.es/ecma262/#sec-proxy-object-internal-methods-and-internal-slots-isextensible)
    pub fn is_extendable(
        vm: &VM,
        heap: &mut Heap,
        state: &ThreadState,
        target: Handle<'_, Dynamic>,
    ) -> Result<bool> {
        state.handle_scope(|scope| {
            (ExoticOps::for_value(heap, target.get(heap)).is_extendable)(
                vm, heap, state, &scope, target,
            )
        })
    }

    /// `[[PreventExtensions]] ( )`
    /// [ES 10.1.4](https://tc39.es/ecma262/#sec-ordinary-object-internal-methods-and-internal-slots-preventextensions)
    /// [ES 10.5.4](https://tc39.es/ecma262/#sec-proxy-object-internal-methods-and-internal-slots-preventextensions)
    pub fn prevent_extensions(
        vm: &VM,
        heap: &mut Heap,
        state: &ThreadState,
        target: Handle<'_, Dynamic>,
    ) -> Result<bool> {
        state.handle_scope(|scope| {
            (ExoticOps::for_value(heap, target.get(heap)).prevent_extensions)(
                vm, heap, state, &scope, target,
            )
        })
    }

    pub fn prevent_extensions_ordinary(
        heap: &mut Heap,
        scope: &HandleScope<'_>,
        receiver: Handle<'_, Object>,
    ) {
        if receiver.get(heap).map(heap).kind().is_extendable() {
            Transition::apply_edit(
                heap,
                scope,
                receiver,
                Edit::PreventExtensions,
                None,
                MapKind::NONE,
            );
        }
    }

    pub fn promote_elements(
        heap: &mut Heap,
        scope: &HandleScope<'_>,
        receiver: Handle<'_, Object>,
        elements: ElementsKind,
    ) {
        if receiver.get(heap).map(heap).kind().elements() == elements {
            return;
        }
        Transition::apply_edit(
            heap,
            scope,
            receiver,
            Edit::Elements(elements),
            None,
            MapKind::NONE,
        );
    }

    /// `[[GetPrototypeOf]] ( )`
    /// [ES 10.1.2](https://tc39.es/ecma262/#sec-ordinary-object-internal-methods-and-internal-slots-getprototypeof)
    /// [ES 10.5.1](https://tc39.es/ecma262/#sec-proxy-object-internal-methods-and-internal-slots-getprototypeof)
    pub fn get_prototype_of<'s>(
        vm: &VM,
        heap: &mut Heap,
        state: &ThreadState,
        scope: &'s HandleScope<'_>,
        value: Handle<'_, Dynamic>,
    ) -> Result<Handle<'s, Dynamic>> {
        let raw = value.get(heap);
        if let Some(kind) = raw.primitive_kind(heap) {
            if let Some(proto) = state
                .runtime(vm, heap)
                .realm()
                .and_then(|r| r.primitive_prototype(heap, kind))
            {
                return Ok(scope.handle(proto));
            }
            bail!(heap, state, VmError::CannotConvertNullishToObject);
        }
        (ExoticOps::for_value(heap, raw).get_prototype_of)(vm, heap, state, scope, value)
    }

    /// `[[SetPrototypeOf]] ( V )`
    /// [ES 10.1.2.1](https://tc39.es/ecma262/#sec-ordinarysetprototypeof)
    /// [ES 10.5.2](https://tc39.es/ecma262/#sec-proxy-object-internal-methods-and-internal-slots-setprototypeof-v)
    pub fn set_prototype_of(
        vm: &VM,
        heap: &mut Heap,
        state: &ThreadState,
        target: Handle<'_, Dynamic>,
        proto: Handle<'_, Dynamic>,
    ) -> Result<bool> {
        state.handle_scope(|scope| {
            (ExoticOps::for_value(heap, target.get(heap)).set_prototype_of)(
                vm, heap, state, &scope, target, proto,
            )
        })
    }

    /// Ordinary `[[SetPrototypeOf]]` returning the specific rejection reason.
    pub fn set_prototype_ordinary(
        heap: &mut Heap,
        scope: &HandleScope<'_>,
        receiver: Handle<'_, Object>,
        proto: Handle<'_, Dynamic>,
    ) -> core::result::Result<(), VmError> {
        set_prototype_checked(heap, scope, receiver, proto, true)
    }

    /// Kette multi-parent addition.
    pub fn add_parent(
        vm: &VM,
        heap: &mut Heap,
        state: &ThreadState,
        receiver: Handle<'_, Object>,
        name: Handle<'_, SlotName>,
        value: Handle<'_, Dynamic>,
        mode: ParentMode,
    ) -> Result<()> {
        state.handle_scope(|scope| {
            let receiver = scope.handle(receiver.get(heap));
            let name = scope.handle(name.get(heap));
            let value = scope.handle(value.get(heap));
            if !receiver.get(heap).map(heap).kind().is_extendable() {
                bail!(heap, state, VmError::NotExtensible);
            }
            if let Some(Key::Element(i)) = name.get(heap).erase().classify_key(heap) {
                Self::define_element(
                    heap,
                    &scope,
                    receiver,
                    i,
                    PropertyDescriptor::data(value),
                    None,
                );
                return Ok(());
            }
            let preserve_existing = match mode {
                ParentMode::Default => receiver.get(heap).map(heap).kind().is_callable(),
                ParentMode::Preserve | ParentMode::PreserveUncached => true,
            };
            let cache_transition = !matches!(mode, ParentMode::PreserveUncached);
            let mut pairs: Vec<Handle<'_, Dynamic>> = Vec::new();
            let next_name = name.get(heap).erase();
            let mut replaced = false;
            let base = scope.handle(receiver.get(heap).prototype(heap));
            if let Some(existing) = base.get(heap).cast::<FixedArray>(heap) {
                let mut i = 0;
                while i < existing.len() {
                    let existing_name = existing.at(heap, i);
                    if !replaced && existing_name.ptr_eq(next_name) {
                        pairs.push(name.erase());
                        pairs.push(value);
                        replaced = true;
                    } else {
                        pairs.push(scope.handle(existing_name));
                        pairs.push(scope.handle(existing.at(heap, i + 1)));
                    }
                    i += 2;
                }
            } else if preserve_existing && base.get(heap).as_heap_object().is_some() {
                let label = vm.interner().intern_str(heap, &scope, "[[Prototype]]");
                pairs.push(label.erase());
                pairs.push(base);
            }
            if !replaced {
                if preserve_existing {
                    pairs.splice(0..0, [name.erase(), value]);
                } else {
                    pairs.push(name.erase());
                    pairs.push(value);
                }
            }
            let pairs = heap.alloc_handle(&scope, FixedArrayInit::new(scope.stage_handles(&pairs)));
            if let Err(err) =
                set_prototype_checked(heap, &scope, receiver, pairs.erase(), cache_transition)
            {
                bail!(heap, state, err);
            }
            Ok(())
        })
    }
}

fn own_property_located<'s>(
    heap: &mut Heap,
    scope: &'s HandleScope<'_>,
    receiver: Handle<'_, Dynamic>,
    key: Handle<'_, Dynamic>,
) -> Option<OwnProperty<'s>> {
    let hit = Lookup::find_value(heap, receiver.get(heap), key.get(heap), LookupMode::Own);
    let (desc, location) = match hit {
        Hit::Property(p) => {
            let loc = match p.location {
                PropertyLocation::MapSlot { index, .. } => {
                    OwnPropertyLocation::MapSlot(index as usize)
                }
                PropertyLocation::Dictionary(entry) => OwnPropertyLocation::Dictionary(entry),
                PropertyLocation::Element(index) => OwnPropertyLocation::Element(index),
            };
            match p.kind {
                PropertyKind::Data(value) => (
                    PropertyDescriptor::Data {
                        value: scope.handle(value),
                        writable: p.flags.is_writable(),
                        enumerable: p.flags.is_enumerable(),
                        configurable: p.flags.is_configurable(),
                    },
                    Some(loc),
                ),
                PropertyKind::Accessor(pair) => (
                    PropertyDescriptor::Accessor {
                        get: scope.handle(pair.get.get(heap)),
                        set: scope.handle(pair.set.get(heap)),
                        enumerable: p.flags.is_enumerable(),
                        configurable: p.flags.is_configurable(),
                    },
                    Some(loc),
                ),
                PropertyKind::Native(info) => {
                    let value = ExoticOps::for_object(heap, p.holder.upcast()).read_native_value?(
                        heap,
                        p.holder,
                        key.get(heap).as_name(),
                    )?;
                    let OwnPropertyLocation::MapSlot(index) = loc else {
                        unreachable!("native accessor lives in a map slot");
                    };
                    (
                        PropertyDescriptor::Data {
                            value: scope.handle(value),
                            writable: p.flags.is_writable(),
                            enumerable: p.flags.is_enumerable(),
                            configurable: p.flags.is_configurable(),
                        },
                        Some(OwnPropertyLocation::NativeAccessor {
                            index,
                            info: scope.handle(info),
                            flags: p.flags,
                        }),
                    )
                }
            }
        }
        Hit::Parent { holder, value, .. } => {
            let frozen = holder.map(heap).kind().is_frozen();
            (
                PropertyDescriptor::Data {
                    value: scope.handle(value),
                    writable: !frozen,
                    enumerable: true,
                    configurable: !frozen,
                },
                Some(OwnPropertyLocation::Parent),
            )
        }
        Hit::StringOwn { holder, own } => {
            let holder = scope.handle(holder);
            (StringOwn::descriptor(heap, scope, holder, own), None)
        }
        Hit::Proxy(_) | Hit::Miss => return None,
    };
    Some(OwnProperty { desc, location })
}

// -- Ordinary MOP internal methods (ES 10.1), wired into `exotic::ORDINARY` --

impl Object {
    pub fn ordinary_get_own_property<'s>(
        _vm: &VM,
        heap: &mut Heap,
        _state: &ThreadState,
        scope: &'s HandleScope<'_>,
        obj: Handle<'_, Dynamic>,
        key: Handle<'_, Dynamic>,
    ) -> Result<Option<PropertyDescriptor<'s>>> {
        Ok(Object::get_own_property_ordinary(heap, scope, obj, key))
    }

    pub fn ordinary_define_own_property<'s>(
        _vm: &VM,
        heap: &mut Heap,
        state: &ThreadState,
        scope: &'s HandleScope<'_>,
        req: DefineRequest<'s>,
    ) -> Result<bool> {
        let raw = req.target.get(heap);
        let Some(receiver) = scope.cast::<Object>(heap, raw) else {
            if raw.is_primitive(heap) {
                bail!(heap, state, VmError::CannotDefineOnPrimitive);
            }
            return Ok(false);
        };
        let current = own_property_located(heap, scope, req.target, req.key);
        let slot_name = scope.handle(req.key.get(heap).as_name());
        Ok(define_own_apply(
            heap,
            scope,
            DefineTarget {
                receiver,
                name: slot_name,
                current,
            },
            &req.descriptor,
        ))
    }

    pub fn ordinary_delete_property(
        vm: &VM,
        heap: &mut Heap,
        state: &ThreadState,
        scope: &HandleScope<'_>,
        target: Handle<'_, Dynamic>,
        key: Handle<'_, Dynamic>,
    ) -> Result<bool> {
        let Some(receiver) = scope.cast::<Object>(heap, target.get(heap)) else {
            return Ok(true);
        };
        Object::delete_own_property(vm, heap, state, scope, receiver, key)
    }

    pub fn ordinary_own_property_keys<'s>(
        _vm: &VM,
        heap: &mut Heap,
        _state: &ThreadState,
        scope: &'s HandleScope<'_>,
        target: Handle<'_, Dynamic>,
    ) -> Result<Vec<Handle<'s, Dynamic>>> {
        let mut keys = Vec::new();
        let Some(object) = target.get(heap).cast::<Object>(heap) else {
            return Ok(keys);
        };
        for index in object.element_keys(heap) {
            keys.push(scope.handle(Smi::new(index as i64).into_value()));
        }
        Self::collect_ordinary_named_keys(heap, scope, object, false, &mut keys);
        Ok(keys)
    }

    pub fn collect_ordinary_named_keys<'s>(
        heap: &Heap,
        scope: &'s HandleScope<'_>,
        object: HeapRef<'_, Object>,
        skip_length: bool,
        keys: &mut Vec<Handle<'s, Dynamic>>,
    ) {
        let length_sym = heap.known().strings.length.get(heap).erase();
        let push_name = |name: Name<'_>, symbols: bool, keys: &mut Vec<Handle<'s, Dynamic>>| {
            let word = name.erase();
            if word.is_symbol(heap) != symbols {
                return;
            }
            if skip_length && word.ptr_eq(length_sym) {
                return;
            }
            if matches!(word.classify_key(heap), Some(Key::Element(_))) {
                return;
            }
            keys.push(scope.handle(word));
        };
        if let Some(dict) = object.property_dictionary(heap) {
            let mut entries: Vec<(usize, Name<'_>)> = Vec::new();
            dict.for_each_entry(heap, |name, _, _, order| entries.push((order, name)));
            entries.sort_unstable_by_key(|(order, _)| *order);
            for symbols in [false, true] {
                for (_, name) in &entries {
                    push_name(*name, symbols, keys);
                }
            }
        } else {
            for symbols in [false, true] {
                for d in object.map(heap).descriptors() {
                    push_name(d.name(heap), symbols, keys);
                }
            }
        }
    }

    pub fn ordinary_is_extendable(
        _vm: &VM,
        heap: &mut Heap,
        _state: &ThreadState,
        _scope: &HandleScope<'_>,
        target: Handle<'_, Dynamic>,
    ) -> Result<bool> {
        Ok(target
            .get(heap)
            .as_heap_object()
            .is_some_and(|o| o.map(heap).kind().is_extendable()))
    }

    pub fn ordinary_prevent_extensions(
        _vm: &VM,
        heap: &mut Heap,
        state: &ThreadState,
        scope: &HandleScope<'_>,
        target: Handle<'_, Dynamic>,
    ) -> Result<bool> {
        let raw = target.get(heap);
        if let Some(receiver) = scope.cast::<Object>(heap, raw) {
            Object::prevent_extensions_ordinary(heap, scope, receiver);
            return Ok(true);
        }
        let Some(obj) = raw.as_heap_object() else {
            bail!(heap, state, VmError::PreventExtensionsTargetNotObject);
        };
        Ok(!obj.map(heap).kind().is_extendable())
    }

    pub fn ordinary_get_prototype_of<'s>(
        _vm: &VM,
        heap: &mut Heap,
        _state: &ThreadState,
        scope: &'s HandleScope<'_>,
        value: Handle<'_, Dynamic>,
    ) -> Result<Handle<'s, Dynamic>> {
        let receiver = value
            .get(heap)
            .as_heap_object()
            .expect("[[GetPrototypeOf]] receiver is an object");
        let map = receiver.map(heap);
        let proto = if map.is_multi_parent() {
            map.prototype
                .get(heap)
                .cast::<FixedArray>(heap)
                .filter(|pairs| pairs.len() >= 2)
                .map(|pairs| pairs.at(heap, 1))
                .unwrap_or_else(|| heap.known().null.get(heap).erase())
        } else {
            map.prototype.get_acquire(heap)
        };
        Ok(scope.handle(proto))
    }

    pub fn ordinary_set_prototype_of(
        _vm: &VM,
        heap: &mut Heap,
        state: &ThreadState,
        scope: &HandleScope<'_>,
        target: Handle<'_, Dynamic>,
        proto: Handle<'_, Dynamic>,
    ) -> Result<bool> {
        let Some(receiver) = scope.cast::<Object>(heap, target.get(heap)) else {
            bail!(heap, state, VmError::PrototypeReceiverNotObject);
        };
        Ok(set_prototype_checked(heap, scope, receiver, proto, true).is_ok())
    }
}

fn set_prototype_checked(
    heap: &mut Heap,
    scope: &HandleScope<'_>,
    receiver: Handle<'_, Object>,
    proto: Handle<'_, Dynamic>,
    cache_transition: bool,
) -> core::result::Result<(), VmError> {
    let proto_word = proto.get(heap);
    let known = heap.known();
    let is_null = proto_word.ptr_eq(known.null.get(heap).erase());
    let is_hole = proto_word.ptr_eq(known.the_hole.get(heap).erase());
    if !is_null && !is_hole && (proto_word.is_primitive(heap) || !proto_word.is_strong_ptr()) {
        return Ok(());
    }
    let map = receiver.get(heap).map(heap);
    if map.prototype.get_acquire(heap).ptr_eq(proto_word) {
        return Ok(());
    }
    if map.kind().is_immutable_prototype() {
        return Err(VmError::ImmutablePrototype);
    }
    if !map.kind().is_extendable() {
        return Err(VmError::NotExtensible);
    }
    if Prototype::has_cycle(heap, receiver.get(heap).erase(), proto_word) {
        return Err(VmError::CyclicPrototype);
    }
    let source = scope.handle(receiver.get(heap).map(heap));
    let proto = scope.handle(proto.get(heap));
    let resolved = if cache_transition {
        Transition::install(heap, scope, source, Edit::Prototype(proto))
    } else {
        Transition::derive(heap, scope, source, Edit::Prototype(proto))
    };
    if resolved.target.get(heap).is_multi_parent() {
        Prototype::register_multi_parent(heap, scope, resolved.target);
    }
    let target_ref = resolved.target.get(heap);
    let mut propagate = MapKind::NONE;
    if target_ref.kind().is_callable() || target_ref.has_callable_parent() {
        propagate = propagate.union(MapKind::CALLABLE_PARENT);
    }
    if target_ref.is_indexable() {
        propagate = propagate.union(MapKind::INDEXABLE);
    }
    Transition::apply(heap, scope, receiver, resolved, None, propagate);
    Ok(())
}

fn define_missing<'s>(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    scope: &'s HandleScope<'_>,
    req: SetRequest<'_>,
    same_origin: bool,
) -> Result<StoreOutcome<'s>> {
    let mut feedback = StoreFeedback::Slow;
    let applied = if same_origin
        && let Some(Key::Name(name)) = req.key.get(heap).classify_key(heap)
        && let Some(obj) = scope.cast::<Object>(heap, req.receiver.get(heap))
    {
        let name = scope.handle(name);
        let value = scope.handle(req.value.get(heap));
        match Object::add_own_property(heap, scope, obj, name, PropertyDescriptor::data(value)) {
            AddOwnOutcome::Rejected => SetApplied::Rejected,
            AddOwnOutcome::AddedSlowOrElement => SetApplied::Transition,
            AddOwnOutcome::Transition(resolved) => {
                if let Slots::Store { offset } = resolved.slots {
                    feedback = StoreFeedback::Transition {
                        target: resolved.target,
                        offset,
                    };
                }
                SetApplied::Transition
            }
        }
    } else {
        let target = scope.handle(req.receiver.get(heap));
        let key = scope.handle(req.key.get(heap));
        let value = scope.handle(req.value.get(heap));
        let current = Object::get_own_property(vm, heap, state, scope, target, key)?;
        let partial = match current {
            Some(d) if !d.is_data_descriptor() || !d.is_writable() => {
                return Ok(StoreOutcome {
                    applied: SetApplied::Rejected,
                    feedback,
                });
            }
            Some(_) => PartialDescriptor::value(value),
            None => PartialDescriptor::data(value),
        };
        let ok = Object::define_own_property(
            vm,
            heap,
            state,
            scope,
            DefineRequest {
                target,
                key,
                descriptor: partial,
            },
        )?;
        if ok {
            SetApplied::Transition
        } else {
            SetApplied::Rejected
        }
    };
    Ok(StoreOutcome { applied, feedback })
}

fn define_own_apply<'s>(
    heap: &mut Heap,
    scope: &'s HandleScope<'_>,
    target: DefineTarget<'s>,
    partial: &PartialDescriptor<'s>,
) -> bool {
    let undefined = heap.known().undefined.get_handle(heap, scope).erase();
    let extendable = target.receiver.get(heap).map(heap).kind().is_extendable();
    let current_partial = target
        .current
        .as_ref()
        .map(|c| PartialDescriptor::from(&c.desc));
    if !Transition::is_compatible_property_descriptor(
        heap,
        extendable,
        partial,
        current_partial.as_ref(),
    ) {
        return false;
    }
    let Some(current) = target.current else {
        let full = partial.complete_against(undefined, None);
        return !matches!(
            Object::add_own_property(heap, scope, target.receiver, target.name, full),
            AddOwnOutcome::Rejected
        );
    };
    let full = partial.complete_against(undefined, Some(&current.desc));
    let same_shape = match (&current.desc, &full) {
        (
            PropertyDescriptor::Accessor {
                get: cg, set: cs, ..
            },
            PropertyDescriptor::Accessor {
                get: fg, set: fs, ..
            },
        ) => {
            full.flags() == current.desc.flags()
                && cg.get(heap).ptr_eq(fg.get(heap))
                && cs.get(heap).ptr_eq(fs.get(heap))
        }
        (PropertyDescriptor::Data { .. }, PropertyDescriptor::Data { .. }) => {
            full.flags() == current.desc.flags()
        }
        _ => false,
    };
    match current.location {
        None => true,
        Some(OwnPropertyLocation::Parent) => !matches!(
            Object::add_own_property(heap, scope, target.receiver, target.name, full),
            AddOwnOutcome::Rejected
        ),
        Some(OwnPropertyLocation::Element(index)) => Object::define_element(
            heap,
            scope,
            target.receiver,
            index,
            full,
            Some(&current.desc),
        ),
        Some(OwnPropertyLocation::MapSlot(index)) if same_shape => {
            if partial.value.is_some()
                && let PropertyDescriptor::Data { value, .. } = full
            {
                let obj = target.receiver.get(heap);
                let offset = obj.map(heap).descriptor(index).offset();
                obj.slots(heap).set(heap, offset, value.get(heap));
            }
            true
        }
        Some(OwnPropertyLocation::Dictionary(entry)) if same_shape => {
            if let Some(value) = partial.value {
                let dict = target
                    .receiver
                    .get(heap)
                    .property_dictionary(heap)
                    .expect("slow receiver has a dictionary");
                let details = dict.details_at(heap, entry);
                dict.set_entry(heap, entry, value.get(heap), details);
            }
            true
        }
        Some(OwnPropertyLocation::MapSlot(index)) => {
            let flags = full.flags();
            let (row, value) = descriptor_to_row(full);
            Transition::apply_edit(
                heap,
                scope,
                target.receiver,
                Edit::Replace { index, flags, row },
                value,
                MapKind::NONE,
            );
            true
        }
        Some(OwnPropertyLocation::Dictionary(entry)) => {
            let dict = scope.handle(
                target
                    .receiver
                    .get(heap)
                    .property_dictionary(heap)
                    .expect("slow receiver has a dictionary"),
            );
            let flags = full.flags();
            let value = descriptor_to_dict_value(heap, scope, full);
            dict.get(heap)
                .set_entry(heap, entry, value.get(heap), flags);
            Prototype::invalidate(heap, target.receiver.get(heap).map(heap), MapKind::NONE);
            true
        }
        Some(OwnPropertyLocation::NativeAccessor { index, info, flags }) => {
            debug_assert!(
                partial.value.is_none(),
                "exotic value updates are handled before ordinary define"
            );
            let new_flags = full.flags().union(SlotFlags::ACCESSOR);
            if new_flags != flags {
                Transition::apply_edit(
                    heap,
                    scope,
                    target.receiver,
                    Edit::Replace {
                        index,
                        flags: new_flags,
                        row: Row::Native(info.erase()),
                    },
                    None,
                    MapKind::NONE,
                );
            }
            true
        }
    }
}

fn descriptor_to_row<'s>(
    desc: PropertyDescriptor<'s>,
) -> (Row<Handle<'s, Dynamic>>, Option<Handle<'s, Dynamic>>) {
    match desc {
        PropertyDescriptor::Data { value, .. } => (Row::Data, Some(value)),
        PropertyDescriptor::Accessor { get, set, .. } => (Row::Accessor { get, set }, None),
    }
}

fn descriptor_to_dict_value<'s>(
    heap: &mut Heap,
    scope: &'s HandleScope<'_>,
    desc: PropertyDescriptor<'s>,
) -> Handle<'s, Dynamic> {
    match desc {
        PropertyDescriptor::Data { value, .. } => value,
        PropertyDescriptor::Accessor { get, set, .. } => heap
            .alloc_handle(scope, AccessorPairInit { get, set })
            .erase(),
    }
}

fn run_setter(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    scope: &HandleScope<'_>,
    receiver: Handle<'_, Dynamic>,
    value: Handle<'_, Dynamic>,
    setter: Handle<'_, Dynamic>,
) -> Result<SetApplied> {
    if setter.get(heap) == heap.known().undefined.get(heap) {
        return Ok(SetApplied::Rejected);
    }
    let args = scope.stage(&[receiver.get(heap), value.get(heap)]);
    HostCtx::enter(vm, state.runtime(vm, heap), heap, state, setter, args, None)?;
    Ok(SetApplied::CallSetter)
}

fn native_get<'h>(
    vm: &'h VM,
    heap: &'h mut Heap,
    state: &'h ThreadState,
    getter: Option<NativeIndex>,
    accessor: Handle<'_, Dynamic>,
    holder: Handle<'_, Dynamic>,
) -> Result<Value<'h>> {
    let Some(index) = getter else {
        return Ok(heap.known().undefined.get(heap).erase());
    };
    let info = CallInfo {
        callee: Some(accessor),
        receiver: holder,
        new_target: None,
    };
    vm.native(index)(
        HostCtx::new(vm, state.runtime(vm, heap), heap, state),
        info,
        Args::EMPTY,
    )
}

fn native_set(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    scope: &HandleScope<'_>,
    setter: Option<NativeIndex>,
    info: CallInfo<'_>,
    value: Handle<'_, Dynamic>,
) -> Result<SetApplied> {
    let Some(index) = setter else {
        return Ok(SetApplied::Rejected);
    };
    let args = scope.stage(&[value.get(heap)]).as_args();
    let result = scope.handle(vm.native(index)(
        HostCtx::new(vm, state.runtime(vm, heap), heap, state),
        info,
        args,
    )?);
    if result.get(heap) == heap.known().false_object.get(heap).erase() {
        Ok(SetApplied::Rejected)
    } else {
        Ok(SetApplied::CallSetter)
    }
}
