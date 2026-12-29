use crate::JSRuntime;
use js_compiler::native::NativeIds;
use vm_core::{
    Args, CallInfo, DenseString, Dynamic, FixedArray, FixedArrayInit, Handle, HandleScope, Heap,
    HostCtx, Object, ObjectInit, Realm, Result, Smi, StringRef, ThreadState, VM, Value, VmError,
    bail, proxy::Proxy,
};

register_natives! {
    NativeIds;
    for_in_enumerate,
    for_in_next,
}

/// Enumerator slots (`for_in_enumerator_map`): [level, the level's key
/// snapshot, the snapshot cursor, the registered keys].
const FOR_IN_LEVEL: usize = 0;
const FOR_IN_KEYS: usize = 1;
const FOR_IN_INDEX: usize = 2;
const FOR_IN_VISITED: usize = 3;

/// for-in head (`ForIn/OfHeadEvaluation`, enumerate)
/// [ES 14.7.5.6](https://tc39.es/ecma262/#sec-for-in-and-for-of-statements-runtime-semantics-evaluation)
/// Returns an enumerator for `subject`, or undefined for null/undefined.
pub fn for_in_enumerate<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let js = ctx.runtime::<JSRuntime>();
    let known = &js.known;
    let realm = &js.realm;
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let subject = args.get_handle(heap, 0);
    state.handle_scope(|scope| -> vm_core::Result<Value<'_>> {
        if subject.get(heap).is_nullish(heap) {
            return Ok(vm.known().undefined.get(heap).erase());
        }
        let Some(level) = for_in_initial_level(heap, realm, subject.get(heap)) else {
            return Ok(vm.known().undefined.get(heap).erase());
        };
        let level = scope.handle(level);
        let keys = for_in_level_keys(vm, heap, state, &scope, level)?;
        let staged = scope.stage_handles(&keys);
        let keys = heap.alloc_handle(&scope, FixedArrayInit::new(staged));
        let empty = vm.known().empty_fixed_array.get(heap);
        let map = known.for_in_enumerator_map.get_handle(heap, &scope);
        let words = [
            level.get(heap),
            keys.get(heap).erase(),
            Smi::new(0).into_value(),
            empty.erase(),
        ];
        let slots = heap.alloc_handle(&scope, FixedArrayInit::new(scope.stage(&words)));
        let enumerator = heap.alloc(ObjectInit::new(map).with_slots(slots));
        Ok(enumerator.erase())
    })
}

/// Level 0: the subject itself (a string keeps its virtual index keys), or
/// the intrinsic prototype for the other primitives.
fn for_in_initial_level<'a>(
    heap: &'a Heap,
    realm: &Realm,
    subject: Value<'a>,
) -> Option<Value<'a>> {
    if StringRef::from_receiver(heap, subject).is_some() {
        return Some(subject);
    }
    if let Some(kind) = subject.primitive_kind(heap) {
        return realm.primitive_prototype(heap, kind);
    }
    if subject.is_symbol(heap) {
        let proto = subject
            .as_heap_object()?
            .map(heap)
            .prototype
            .get_acquire(heap);
        return (!proto.is_nullish(heap) && proto != heap.known().the_hole.get(heap))
            .then_some(proto);
    }
    Some(subject)
}

/// `[[OwnPropertyKeys]]` of one level as interned string keys: symbols are
/// dropped, index keys stringified, order preserved.
fn for_in_level_keys<'s>(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    scope: &'s HandleScope<'_>,
    level: Handle<'_, Dynamic>,
) -> Result<Vec<Handle<'s, Dynamic>>> {
    let own = Object::own_property_keys(vm, heap, state, scope, level)?;
    let mut keys: Vec<Handle<'s, Dynamic>> = Vec::with_capacity(own.len());
    for key in own {
        let key = key.get(heap);
        if key.is_symbol(heap) {
            continue;
        }
        let interned = match Smi::decode(key.raw()) {
            Some(smi) => vm
                .interner()
                .intern_str(heap, scope, &smi.value().to_string()),
            None => {
                let string = scope.handle(
                    key.cast::<DenseString>(heap)
                        .expect("an own key is a string or a symbol"),
                );
                vm.interner().intern_value(heap, scope, &string)
            }
        };
        keys.push(interned.erase());
    }
    Ok(keys)
}

/// for-in step (`%ForInIteratorPrototype%.next`)
/// [ES 14.7.5.10.2.1](https://tc39.es/ecma262/#sec-%foriniteratorprototype%.next)
/// Returns the next key, or undefined when the chain is exhausted.
pub fn for_in_next<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let enumerator = args.get_handle(heap, 0);
    state.handle_scope(|scope| {
        if enumerator.get(heap) == vm.known().undefined.get(heap) {
            return Ok(vm.known().undefined.get(heap).erase());
        }
        let Some(enumerator) = scope.cast::<Object>(heap, enumerator.get(heap)) else {
            bail!(heap, state, VmError::InvalidOperandType);
        };
        loop {
            let keys = enumerator
                .get(heap)
                .slots(heap)
                .at(heap, FOR_IN_KEYS)
                .cast::<FixedArray>(heap)
                .expect("for-in keys slot");
            let index = Smi::decode(
                enumerator
                    .get(heap)
                    .slots(heap)
                    .at(heap, FOR_IN_INDEX)
                    .raw(),
            )
            .expect("for-in cursor slot")
            .value() as usize;

            // snapshot exhausted: advance to the prototype and snapshot it
            if index == keys.len() {
                if !for_in_advance(vm, heap, state, &scope, enumerator)? {
                    return Ok(vm.known().undefined.get(heap).erase());
                }
                continue;
            }
            let key = scope.handle(keys.at(heap, index));
            enumerator.get(heap).slots(heap).set(
                heap,
                FOR_IN_INDEX,
                Smi::new(index as i64 + 1).into_value(),
            );
            let level = scope.handle(enumerator.get(heap).slots(heap).at(heap, FOR_IN_LEVEL));

            let visited = enumerator
                .get(heap)
                .slots(heap)
                .at(heap, FOR_IN_VISITED)
                .cast::<FixedArray>(heap)
                .expect("for-in visited slot");
            let raw = key.get(heap).raw();
            if visited
                .as_slice()
                .iter()
                .any(|slot| slot.get(heap).raw() == raw)
            {
                continue;
            }

            let Some(own) = Object::get_own_property(vm, heap, state, &scope, level, key)? else {
                continue;
            };
            // register yielded and shadowing keys, each at most once
            let previous = enumerator
                .get(heap)
                .slots(heap)
                .at(heap, FOR_IN_VISITED)
                .cast::<FixedArray>(heap)
                .expect("for-in visited slot");
            let mut registered: Vec<Value<'_>> = previous
                .as_slice()
                .iter()
                .map(|slot| slot.get(heap))
                .collect();
            registered.push(key.get(heap));
            let staged = scope.stage(&registered);
            let table = heap.alloc_handle(&scope, FixedArrayInit::new(staged));
            enumerator
                .get(heap)
                .slots(heap)
                .set(heap, FOR_IN_VISITED, table.get(heap).erase());
            if own.is_enumerable() {
                return Ok(key.get(heap));
            }
        }
    })
}

/// Advance the enumerator to `[[GetPrototypeOf]]` and snapshot that level;
/// `false` when the chain is exhausted.
fn for_in_advance(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    scope: &HandleScope<'_>,
    enumerator: Handle<'_, Object>,
) -> Result<bool> {
    let level = scope.handle(enumerator.get(heap).slots(heap).at(heap, FOR_IN_LEVEL));
    let Some(proto) = for_in_next_level(vm, heap, state, level)? else {
        return Ok(false);
    };
    let proto = scope.handle(proto);
    let keys = for_in_level_keys(vm, heap, state, scope, proto)?;
    let staged = scope.stage_handles(&keys);
    let keys = heap.alloc_handle(scope, FixedArrayInit::new(staged));
    let slots = enumerator.get(heap).slots(heap);
    slots.set(heap, FOR_IN_LEVEL, proto.get(heap));
    slots.set(heap, FOR_IN_KEYS, keys.get(heap).erase());
    slots.set(heap, FOR_IN_INDEX, Smi::new(0).into_value());
    Ok(true)
}

/// `[[GetPrototypeOf]]` of `level`; `None` ends the walk (null, the internal
/// hole, or a Self-style multi-parent list).
fn for_in_next_level<'a>(
    vm: &VM,
    heap: &'a mut Heap,
    state: &ThreadState,
    level: Handle<'_, Dynamic>,
) -> Result<Option<Value<'a>>> {
    if let Some(kind) = level.get(heap).primitive_kind(heap) {
        return Ok(vm
            .runtime::<JSRuntime>()
            .realm
            .primitive_prototype(heap, kind));
    }
    if level.get(heap).cast::<vm_core::ProxyObject>(heap).is_some() {
        return state.handle_scope(|scope| {
            let proxy = scope
                .cast::<vm_core::ProxyObject>(heap, level.get(heap))
                .expect("checked proxy");
            let null = heap.known().null.get(heap).raw();
            let proto = Proxy::get_prototype_of(vm, heap, state, &scope, proxy)?;
            let proto = proto.get(heap);
            Ok((proto.raw() != null).then_some(proto))
        });
    }
    let Some(any) = level.get(heap).as_heap_object() else {
        return Ok(None);
    };
    let proto = any.map(heap).prototype.get_acquire(heap);
    let known = heap.known();
    if proto == known.the_hole.get(heap) || proto == known.null.get(heap) {
        return Ok(None);
    }
    Ok(proto.cast::<FixedArray>(heap).is_none().then_some(proto))
}
