use crate::JSRuntime;
use vm_core::{
    Args, Array, CallInfo, Compare, Convert, DenseString, Dynamic, FixedArrayInit, Float, Handle,
    HandleScope, Heap, HeapRef, HoleArrayInit, HostCtx, LanguageMode, Object, ObjectInit,
    Prototype, Result, SlotName, Smi, StoreSemantics, ThreadState, Thrown, VM, Value, VmError,
    bail, extend_lifetime,
};

use crate::register_natives;

register_natives! {
    array -> array_constructor,
    array_values,
    array_push,
    array_pop,
    array_map,
    array_reduce,
    array_for_each,
    array_iterator_next,
    array_iterator_symbol_iterator,
    array_is_array,
    array_join,
    array_to_string,
    array_slice,
    array_sort,
    array_at,
    array_includes,
    array_index_of,
    array_last_index_of,
    array_fill,
    array_reverse,
    array_shift,
    array_unshift,
    array_of,
}

/// Element slots reserved by `new Array()`.
const ARRAY_PREALLOCATE: usize = 4;

/// Largest `new Array(n)` length whose hole store we preallocate.
const ARRAY_MAX_PREALLOCATE: usize = 32 * 1024;

const ARRAY_ITERATOR_KIND_KEY: i64 = 0;
const ARRAY_ITERATOR_KIND_VALUE: i64 = 1;
const ARRAY_ITERATOR_KIND_KEY_VALUE: i64 = 2;

enum IndexedValue<'s> {
    Absent,
    Present(Handle<'s, Dynamic>),
}

/// Get `obj[index]`, using a direct own-element read when possible.
fn get_indexed_value<'s>(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    scope: &'s HandleScope<'_>,
    obj: Handle<'_, Dynamic>,
    index: u64,
) -> Result<IndexedValue<'s>> {
    if let Some(o) = obj.get(heap).as_object(heap)
        && let Some(value) = o.element_value(heap, index as usize)
    {
        return Ok(IndexedValue::Present(scope.handle(value)));
    }
    // TODO: handle the 2^53 max length/key.
    let key = scope.handle(Object::to_property_key(
        vm,
        heap,
        state,
        scope.handle(Smi::new(index as i64).into_value()),
    )?);
    let present = Object::has_property(vm, heap, state, obj, key.erase())?;
    if !present {
        return Ok(IndexedValue::Absent);
    }
    let value = Object::get_property(vm, heap, state, vm_core::GetRequest::new(obj, key.erase()))?;
    Ok(IndexedValue::Present(scope.handle(value)))
}

/// The general `Array` path: resolves a subclass prototype and may collect,
/// so it roots everything in a handle scope.
fn array_constructor_slow<'a>(
    vm: &VM,
    heap: &'a mut Heap,
    state: &ThreadState,
    call: CallInfo<'_>,
    args: Args,
    single_len: Option<usize>,
    plain: bool,
) -> vm_core::Result<Value<'a>> {
    state.handle_scope(|scope| {
        let proto = match call.new_target {
            Some(nt) if !plain => {
                let name = vm
                    .known()
                    .strings
                    .prototype
                    .get_handle(heap, &scope)
                    .erase();
                Some(
                    match Object::get_property(vm, heap, state, vm_core::GetRequest::new(nt, name))
                    {
                        Ok(v) => scope.handle(v),
                        Err(err) => return Err(err),
                    },
                )
            }
            _ => None,
        };
        let proto = proto.and_then(|proto| scope.cast::<Object>(heap, proto.get(heap)));

        let array = match single_len {
            Some(n) => {
                let map = vm.known().js_array_map.get_handle(heap, &scope);
                let array = if n > 0 && n <= ARRAY_MAX_PREALLOCATE {
                    let elements = heap.alloc_handle(&scope, HoleArrayInit { len: n });
                    heap.alloc_handle(&scope, ObjectInit::new(map).with_elements(elements, 0))
                } else {
                    heap.alloc_handle(&scope, ObjectInit::new(map))
                };
                Object::set_array_length(heap, &scope, &array, n);
                array
            }
            None => match args.len() {
                0 => {
                    let map = vm.known().js_array_map.get_handle(heap, &scope);
                    let elements = heap.alloc_handle(
                        &scope,
                        HoleArrayInit {
                            len: ARRAY_PREALLOCATE,
                        },
                    );
                    heap.alloc_handle(&scope, ObjectInit::new(map).with_elements(elements, 0))
                }
                1 => {
                    let one = [args.get(heap, 0)];
                    let staged = scope.stage(&one);
                    Array::from_values(heap, &scope, staged).as_handle(&scope)
                }
                _ => {
                    let staged = scope.stage_values(heap, args.len(), |i, h| args.get(h, i));
                    Array::from_values(heap, &scope, staged).as_handle(&scope)
                }
            },
        };
        if let Some(proto) = proto
            && let Err(err) = Object::set_prototype_ordinary(heap, &scope, array, proto.erase())
        {
            bail!(heap, state, err);
        }
        Ok(array.get(heap).erase())
    })
}

#[cold]
#[inline(never)]
fn alloc_plain_array_slow<'h>(
    heap: &'h mut Heap,
    state: &ThreadState,
    capacity: usize,
    length: usize,
) -> HeapRef<'h, Object> {
    state.handle_scope(|scope| {
        let map = if length == 0 {
            heap.known().js_array_map.get_handle(heap, &scope)
        } else {
            heap.known().holey_array_map.get_handle(heap, &scope)
        };
        let elements = heap.alloc_handle(&scope, HoleArrayInit { len: capacity });
        heap.alloc(ObjectInit::new(map).with_elements(elements, length))
    })
}

/// `Array ( ...values )`
/// [ES 23.1.1.1](https://tc39.es/ecma262/#sec-array-constructor-array)
/// Creates an array from `values`; the prototype comes from `new.target`.
fn array_constructor<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let js = ctx.runtime::<JSRuntime>();
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    // `Array.prototype` is non-writable and non-configurable, so the
    // intrinsic's identity proves the instance map already carries the
    // requested prototype: skip both the `prototype` lookup and the
    // prototype write.
    let array_function = js.known.array_constructor.get(heap).erase();
    let plain = match call.new_target {
        Some(nt) => nt.get(heap).ptr_eq(array_function),
        None => true,
    };

    let single_len = if args.len() == 1 {
        let value = args.get(heap, 0);
        let number = if let Some(smi) = Smi::decode(value.raw()) {
            Some(smi.value() as f64)
        } else {
            value.get_as::<Float>(heap).map(|f| f.value)
        };
        match number {
            Some(n) => {
                let len = Convert::number_to_uint32(n);
                if len as f64 != n {
                    bail!(heap, state, VmError::IndexOutOfBounds);
                }
                Some(len as usize)
            }
            None => None,
        }
    } else {
        None
    };

    let direct = match (args.len(), single_len) {
        (0, _) => Some((ARRAY_PREALLOCATE, 0)),
        (1, Some(len)) if len > 0 && len <= ARRAY_MAX_PREALLOCATE => Some((len, len)),
        _ => None,
    };
    if plain && let Some((capacity, length)) = direct {
        return Ok(heap
            .try_alloc_then_or(
                HoleArrayInit { len: capacity },
                |heap, elements| {
                    let map = if length == 0 {
                        heap.known().js_array_map.get(heap)
                    } else {
                        heap.known().holey_array_map.get(heap)
                    };
                    ObjectInit::new(map).with_elements(elements, length)
                },
                |heap| alloc_plain_array_slow(heap, state, capacity, length),
            )
            .erase());
    }
    array_constructor_slow(vm, heap, state, call, args, single_len, plain)
}

/// `Array.prototype.push ( ...items )`
/// [ES 23.1.3.23](https://tc39.es/ecma262/#sec-array.prototype.push)
/// Appends `items` and returns the new length.
fn array_push<'a>(ctx: HostCtx<'a>, call: CallInfo<'_>, args: Args) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    if let Some(len) = array_push_fast(heap, state, call.receiver, args) {
        return Ok(Smi::new(len as i64).into_value());
    }
    state.handle_scope(|scope| {
        let this = call.receiver;
        let obj = match Convert::to_object(vm, heap, state, &scope, this) {
            Ok(obj) => obj.erase(),
            Err(err) => return Err(err),
        };

        let length_key = vm.known().strings.length.get_handle(heap, &scope).erase();
        let mut length = Object::length_of_array_like(vm, heap, state, &scope, obj)?;
        let arg_count = args.len() as u64;
        if length.saturating_add(arg_count) > (1u64 << 53) - 1 {
            bail!(heap, state, VmError::InvalidOperandType);
        }

        for i in 0..args.len() {
            let item = args.get_handle(heap, i);
            let key = index_key(vm, heap, state, &scope, length)?.erase();
            match Object::set_property(
                vm,
                heap,
                state,
                vm_core::SetRequest {
                    start: obj,
                    receiver: obj,
                    key: key,
                    value: item,
                    semantics: StoreSemantics::Shadow,
                    contextual: false,
                    mode: LanguageMode::Strict,
                },
            ) {
                Ok(_) => {}
                Err(err) => return Err(err),
            }
            length += 1;
        }

        let length_value = scope.handle(Float::from_f64(heap, length as f64));
        match Object::set_property(
            vm,
            heap,
            state,
            vm_core::SetRequest {
                start: obj,
                receiver: obj,
                key: length_key,
                value: length_value,
                semantics: StoreSemantics::Shadow,
                contextual: false,
                mode: LanguageMode::Strict,
            },
        ) {
            Ok(_) => {}
            Err(err) => return Err(err),
        }
        Ok(length_value.get(heap))
    })
}

/// Allocation Free Array push fast path if space is remaining.
/// Returns `None` when the generic `[[Set]]` algorithm is required.
#[inline]
fn array_push_fast(
    heap: &mut Heap,
    state: &ThreadState,
    receiver: Handle<'_, Dynamic>,
    args: Args,
) -> Option<usize> {
    if args.len() != 1 {
        return None;
    }
    let len = {
        let r = receiver.get(heap);
        let obj = r.as_object(heap)?;
        if !obj.as_ref().is_array_exotic(heap) {
            return None;
        }
        let len = obj.as_ref().length();
        // storing the next element would set `length` past 2^32 - 1, which
        // the slow path reports (after the element store) as a RangeError
        if len >= u32::MAX as usize {
            return None;
        }
        if !fast_path_exact(heap, obj, len) {
            return None;
        }
        if let Some(elements) = obj.as_ref().elements_array(heap)
            && len < elements.len()
        {
            let arg = args.get_handle(heap, 0);
            elements.as_ref().set(heap, len, arg.get(heap));
            obj.length.set_smi(Smi::new((len + 1) as i64));
            Prototype::element_mutated(heap, obj);
            return Some(len + 1);
        }
        len
    };
    state.handle_scope(|scope| {
        let obj = receiver.get(heap).as_object(heap)?;
        let receiver_obj = scope.handle(obj);
        let arg = args.get_handle(heap, 0);
        Object::store_array_element(heap, &scope, &receiver_obj, len, &arg);
        Some(len + 1)
    })
}

/// Whether a direct element store matches `Set(obj, index, item, true)`.
#[inline]
fn fast_path_exact(heap: &Heap, obj: HeapRef<'_, Object>, index: usize) -> bool {
    let known = heap.known();
    let kind = obj.map(heap).kind();
    if !kind.is_extendable() || kind.is_prototype() || !obj.map(heap).length_writable(heap) {
        return false;
    }
    let array_proto = known.array_prototype.get(heap);
    let object_proto = known.object_prototype.get(heap);
    obj.prototype(heap) == array_proto.erase()
        && array_proto.prototype(heap) == object_proto.erase()
        && object_proto.prototype(heap) == known.null.get(heap)
        && !has_own_element(heap, array_proto, index)
        && !has_own_element(heap, object_proto, index)
}

#[inline]
fn has_own_element(heap: &Heap, obj: HeapRef<'_, Object>, index: usize) -> bool {
    if let Some(dict) = obj.element_dictionary(heap) {
        dict.find(heap, index).is_some()
    } else if let Some(elements) = obj.elements_array(heap) {
        index < elements.len() && elements.at(heap, index) != heap.known().the_hole.get(heap)
    } else {
        false
    }
}

/// `Array.prototype.pop ( )`
/// [ES 23.1.3.22](https://tc39.es/ecma262/#sec-array.prototype.pop)
/// Removes and returns the last element of an array-like receiver.
fn array_pop<'a>(ctx: HostCtx<'a>, call: CallInfo<'_>, _args: Args) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.handle_scope(|scope| {
        if let Some(v) = array_pop_fast(heap, &scope, call.receiver) {
            return Ok(v.get(heap));
        }

        let receiver = call.receiver;
        let obj = Convert::to_object(vm, heap, state, &scope, receiver)?.erase();

        // LengthOfArrayLike (ES 7.3.18): Get(obj, "length") then ToLength.
        let length_key = vm.known().strings.length.get_handle(heap, &scope).erase();
        let length = Object::length_of_array_like(vm, heap, state, &scope, obj)?;

        if length == 0 {
            let zero = scope.handle(Smi::new(0).into_value());
            Object::set_property(
                vm,
                heap,
                state,
                vm_core::SetRequest {
                    start: obj,
                    receiver: obj,
                    key: length_key,
                    value: zero,
                    semantics: StoreSemantics::Shadow,
                    contextual: false,
                    mode: LanguageMode::Strict,
                },
            )?;
            return Ok(vm.known().undefined.get(heap).erase());
        }

        let new_length = length - 1;
        let new_length_value = scope.handle(Smi::new(new_length as i64).into_value());
        // ToString(newLen), interned: named keys compare by pointer.
        let index =
            scope.handle(Object::to_property_key(vm, heap, state, new_length_value)?.erase());
        let element = scope.handle(Object::get_property(
            vm,
            heap,
            state,
            vm_core::GetRequest::new(obj, index),
        )?);
        if !Object::delete_property(vm, heap, state, obj, index)? {
            bail!(heap, state, VmError::InvalidOperandType);
        }
        Object::set_property(
            vm,
            heap,
            state,
            vm_core::SetRequest {
                start: obj,
                receiver: obj,
                key: length_key,
                value: new_length_value,
                semantics: StoreSemantics::Shadow,
                contextual: false,
                mode: LanguageMode::Strict,
            },
        )?;
        Ok(element.get(heap))
    })
}

/// Direct `pop` for a dense array with a writable length: the last element
/// is a configurable data property, so punching a hole and shrinking the
/// length cannot run user code or allocate. Returns `None` for anything that
/// needs the generic algorithm.
#[inline]
fn array_pop_fast<'s>(
    heap: &Heap,
    scope: &'s HandleScope<'_>,
    receiver: Handle<'_, Dynamic>,
) -> Option<Handle<'s, Dynamic>> {
    let obj = receiver.get(heap).as_object(heap)?;
    if !obj.as_ref().is_array_exotic(heap) || !obj.as_ref().map(heap).length_writable(heap) {
        return None;
    }
    let len = obj.as_ref().length();
    if len == 0 {
        return Some(unsafe { heap.known().undefined.root_handle().erase() });
    }
    let last = len - 1;
    let elements = obj.as_ref().elements_array(heap)?;
    if last >= elements.len() || elements.at(heap, last) == heap.known().the_hole.get(heap).erase()
    {
        return None;
    }
    let value = scope.handle(elements.at(heap, last));
    elements
        .as_ref()
        .set(heap, last, heap.known().the_hole.get(heap).erase());
    obj.length.set_smi(Smi::new(last as i64));
    Prototype::element_mutated(heap, obj);
    Some(value)
}

/// `Array.prototype.values` / `Array.prototype[@@iterator]`
/// [ES 23.1.3.38](https://tc39.es/ecma262/#sec-array.prototype.values)
/// [ES 23.1.3.40](https://tc39.es/ecma262/#sec-array.prototype-@@iterator)
/// Creates an array iterator over the receiver.
fn array_values<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    _args: Args,
) -> vm_core::Result<Value<'a>> {
    let known = &ctx.runtime::<JSRuntime>().known;
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.handle_scope(|scope| {
        let receiver = call.receiver;
        let obj = match Convert::to_object(vm, heap, state, &scope, receiver) {
            Ok(obj) => obj.erase(),
            Err(err) => return Err(err),
        };
        let map = known.array_iterator_map.get_handle(heap, &scope);
        let slots = heap.alloc_handle(
            &scope,
            FixedArrayInit::new(scope.stage(&[
                obj.get(heap),
                Smi::new(0).into_value(),
                Smi::new(ARRAY_ITERATOR_KIND_VALUE).into_value(),
            ])),
        );
        Ok(heap.alloc(ObjectInit::new(map).with_slots(slots)).erase())
    })
}

/// `%ArrayIteratorPrototype%.next ( )`
/// [ES 23.1.5.2.1](https://tc39.es/ecma262/#sec-%arrayiteratorprototype%.next)
/// Advances an array iterator and returns `{ value, done }`.
fn array_iterator_next<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    _args: Args,
) -> vm_core::Result<Value<'a>> {
    let known = &ctx.runtime::<JSRuntime>().known;
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let receiver = call.receiver;
    state.handle_scope(|scope| {
        let Some(iterator) = receiver.get(heap).as_object(heap) else {
            bail!(heap, state, VmError::InvalidOperandType);
        };
        let iterator = scope.handle(iterator);
        if !iterator
            .get(heap)
            .map(heap)
            .ptr_eq(known.array_iterator_map.get(heap))
        {
            bail!(heap, state, VmError::InvalidOperandType);
        }
        let (array, index, kind) = {
            let slots = iterator.get(heap).slots(heap);
            if slots.len() < 3 {
                bail!(heap, state, VmError::InvalidOperandType);
            }
            (
                scope.handle(slots.at(heap, 0)),
                slots.at(heap, 1).raw(),
                slots.at(heap, 2).raw(),
            )
        };
        let undefined = vm.known().undefined.get_handle(heap, &scope).erase();

        let (result, done) = if array.get(heap).ptr_eq(undefined.get(heap)) {
            (undefined, true)
        } else {
            let Some(index) = Smi::decode(index) else {
                bail!(heap, state, VmError::InvalidOperandType);
            };
            let Some(kind) = Smi::decode(kind).map(|s| s.value()) else {
                bail!(heap, state, VmError::InvalidOperandType);
            };
            let index = index.value() as u64;
            let length = Object::length_of_array_like(vm, heap, state, &scope, array)?;
            if index >= length {
                iterator
                    .get(heap)
                    .slots(heap)
                    .set(heap, 0, undefined.get(heap));
                (undefined, true)
            } else {
                iterator.get(heap).slots(heap).set(
                    heap,
                    1,
                    Smi::new((index + 1) as i64).into_value(),
                );
                let index_number = Smi::new(index as i64).into_value();
                let result = match kind {
                    ARRAY_ITERATOR_KIND_KEY => scope.handle(index_number),
                    ARRAY_ITERATOR_KIND_VALUE | ARRAY_ITERATOR_KIND_KEY_VALUE => {
                        let index_key = scope.handle(
                            Object::to_property_key(vm, heap, state, scope.handle(index_number))?
                                .erase(),
                        );
                        let value = match Object::get_property(
                            vm,
                            heap,
                            state,
                            vm_core::GetRequest::new(array, index_key),
                        ) {
                            Ok(v) => scope.handle(v),
                            Err(err) => return Err(err),
                        };
                        if kind == ARRAY_ITERATOR_KIND_VALUE {
                            value
                        } else {
                            let pair = Array::from_values(
                                heap,
                                &scope,
                                scope.stage(&[index_number, value.get(heap)]),
                            )
                            .as_handle(&scope);
                            scope.handle(pair.get(heap).erase())
                        }
                    }
                    _ => bail!(heap, state, VmError::InvalidOperandType),
                };
                (result, false)
            }
        };
        let map = known.iterator_result_map.get_handle(heap, &scope);
        let done_value = scope.handle(if done {
            vm.known().true_object.get(heap).erase()
        } else {
            vm.known().false_object.get(heap).erase()
        });
        let slots = heap.alloc_handle(
            &scope,
            FixedArrayInit::new(scope.stage(&[result.get(heap), done_value.get(heap)])),
        );
        Ok(heap.alloc(ObjectInit::new(map).with_slots(slots)).erase())
    })
}

/// `Iterator.prototype [ %Symbol.iterator% ] ( )`
/// [ES 27.1.3.3.18](https://tc39.es/ecma262/#sec-iterator.prototype-%symbol.iterator%)
/// Returns the receiver.
fn array_iterator_symbol_iterator<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    _args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, .. } = ctx;
    Ok(call.receiver.get(heap))
}

/// `Array.prototype.join ( separator )`
/// [ES 23.1.3.18](https://tc39.es/ecma262/#sec-array.prototype.join)
/// Joins array-like elements with `separator`, using `","` by default.
fn array_join<'a>(ctx: HostCtx<'a>, call: CallInfo<'_>, args: Args) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let receiver = call.receiver;
    let separator = (!args.is_empty()).then(|| args.get_handle(heap, 0));
    join_impl(vm, heap, state, receiver, separator)
}

/// `Array.prototype.map ( callback [ , thisArg ] )`
/// [ES 23.1.3.21](https://tc39.es/ecma262/#sec-array.prototype.map)
/// Maps each present array-like element into a new array.
fn array_map<'a>(ctx: HostCtx<'a>, call: CallInfo<'_>, args: Args) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.handle_scope(|scope| {
        let receiver = call.receiver;
        let obj = match Convert::to_object(vm, heap, state, &scope, receiver) {
            Ok(obj) => obj.erase(),
            Err(err) => return Err(err),
        };
        let len = Object::length_of_array_like(vm, heap, state, &scope, obj)?;
        let callback = args.get_handle(heap, 0);
        if !callback.get(heap).is_callable(heap) {
            bail!(heap, state, VmError::InvalidOperandType);
        }
        // ArrayCreate(ES 23.1.3.33) rejects lengths above 2^32 - 1.
        if len > u32::MAX as u64 {
            bail!(heap, state, VmError::IndexOutOfBounds);
        }
        let this_arg = if args.len() > 1 {
            args.get_handle(heap, 1)
        } else {
            vm.known().undefined.get_handle(heap, &scope).erase()
        };

        // TODO: ArraySpeciesCreate (ES 23.1.3.34) once species is supported.
        let map = vm.known().js_array_map.get_handle(heap, &scope);
        let result = heap.alloc_handle(&scope, ObjectInit::new(map));
        for k in 0..len {
            let value = match get_indexed_value(vm, heap, state, &scope, obj, k) {
                Ok(IndexedValue::Absent) => continue,
                Ok(IndexedValue::Present(value)) => value,
                Err(err) => return Err(err),
            };
            let call_args = scope.stage(&[
                this_arg.get(heap),
                value.get(heap),
                Smi::new(k as i64).into_value(),
                obj.get(heap),
            ]);
            let mapped = match HostCtx::enter(
                vm,
                state.runtime(vm, heap),
                heap,
                state,
                callback,
                call_args,
                None,
            ) {
                Ok(value) => scope.handle(value),
                Err(err) => return Err(err),
            };
            Object::store_array_element(heap, &scope, &result, k as usize, &mapped);
        }
        Object::set_array_length(heap, &scope, &result, len as usize);
        Ok(result.get(heap).erase())
    })
}

/// `Array.prototype.forEach ( callback [ , thisArg ] )`
/// [ES 23.1.3.13](https://tc39.es/ecma262/#sec-array.prototype.foreach)
/// Calls `callback` for each present array-like element.
fn array_for_each<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.handle_scope(|scope| {
        let receiver = call.receiver;
        let obj = match Convert::to_object(vm, heap, state, &scope, receiver) {
            Ok(obj) => obj.erase(),
            Err(err) => return Err(err),
        };
        let len = Object::length_of_array_like(vm, heap, state, &scope, obj)?;
        let callback = args.get_handle(heap, 0);
        if !callback.get(heap).is_callable(heap) {
            bail!(heap, state, VmError::InvalidOperandType);
        }
        let this_arg = if args.len() > 1 {
            args.get_handle(heap, 1)
        } else {
            vm.known().undefined.get_handle(heap, &scope).erase()
        };
        for k in 0..len {
            let value = match get_indexed_value(vm, heap, state, &scope, obj, k) {
                Ok(IndexedValue::Absent) => continue,
                Ok(IndexedValue::Present(value)) => value,
                Err(err) => return Err(err),
            };
            let call_args = scope.stage(&[
                this_arg.get(heap),
                value.get(heap),
                Smi::new(k as i64).into_value(),
                obj.get(heap),
            ]);
            let _ = match HostCtx::enter(
                vm,
                state.runtime(vm, heap),
                heap,
                state,
                callback,
                call_args,
                None,
            ) {
                Ok(value) => scope.handle(value),
                Err(err) => return Err(err),
            };
        }
        Ok(vm.known().undefined.get(heap).erase())
    })
}

/// `Array.prototype.reduce ( callback [ , initialValue ] )`
/// [ES 23.1.3.24](https://tc39.es/ecma262/#sec-array.prototype.reduce)
/// Reduces present array-like elements from left to right.
fn array_reduce<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.handle_scope(|scope| {
        let receiver = call.receiver;
        let obj = match Convert::to_object(vm, heap, state, &scope, receiver) {
            Ok(obj) => obj.erase(),
            Err(err) => return Err(err),
        };
        let len = Object::length_of_array_like(vm, heap, state, &scope, obj)?;
        let callback = args.get_handle(heap, 0);
        if !callback.get(heap).is_callable(heap) {
            bail!(heap, state, VmError::InvalidOperandType);
        }
        let undefined = vm.known().undefined.get_handle(heap, &scope).erase();
        let mut k = 0u64;

        let mut accumulator = if args.len() > 1 {
            scope.handle(args.get_handle(heap, 1).get(heap))
        } else {
            let mut first: Option<Handle<'_, Dynamic>> = None;
            while k < len && first.is_none() {
                match get_indexed_value(vm, heap, state, &scope, obj, k) {
                    Ok(IndexedValue::Absent) => {}
                    Ok(IndexedValue::Present(value)) => first = Some(value),
                    Err(err) => return Err(err),
                }
                k += 1;
            }
            let Some(value) = first else {
                bail!(heap, state, VmError::InvalidOperandType);
            };
            value
        };

        while k < len {
            let value = match get_indexed_value(vm, heap, state, &scope, obj, k) {
                Ok(IndexedValue::Absent) => {
                    k += 1;
                    continue;
                }
                Ok(IndexedValue::Present(value)) => value,
                Err(err) => return Err(err),
            };
            let call_args = scope.stage(&[
                undefined.get(heap),
                accumulator.get(heap),
                value.get(heap),
                Smi::new(k as i64).into_value(),
                obj.get(heap),
            ]);
            let result = match HostCtx::enter(
                vm,
                state.runtime(vm, heap),
                heap,
                state,
                callback,
                call_args,
                None,
            ) {
                Ok(value) => scope.handle(value),
                Err(err) => return Err(err),
            };
            accumulator = result;
            k += 1;
        }
        Ok(accumulator.get(heap))
    })
}

/// `Array.prototype.toString ( )`
/// [ES 23.1.3.36](https://tc39.es/ecma262/#sec-array.prototype.tostring)
/// Calls the receiver's `join`, falling back to `%Object.prototype.toString%`.
fn array_to_string<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    _args: Args,
) -> vm_core::Result<Value<'a>> {
    let known = &ctx.runtime::<JSRuntime>().known;
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let receiver = call.receiver;
    state.handle_scope(|scope| {
        let obj = match Convert::to_object(vm, heap, state, &scope, receiver) {
            Ok(obj) => obj.erase(),
            Err(err) => return Err(err),
        };
        let join_key = known.strings.join.get_handle(heap, &scope).erase();
        let join =
            match Object::get_property(vm, heap, state, vm_core::GetRequest::new(obj, join_key)) {
                Ok(v) => scope.handle(v),
                Err(err) => return Err(err),
            };
        let func = if join.get(heap).is_callable(heap) {
            join
        } else {
            known.object_to_string.get_handle(heap, &scope).erase()
        };
        let call_args = scope.stage(&[obj.get(heap)]);
        match HostCtx::enter(
            vm,
            state.runtime(vm, heap),
            heap,
            state,
            func,
            call_args,
            None,
        ) {
            Ok(value) => Ok(extend_lifetime!(heap, value)),
            Err(err) => Err(err),
        }
    })
}

fn join_impl<'a>(
    vm: &'a VM,
    heap: &'a mut Heap,
    state: &'a ThreadState,
    receiver: Handle<'_, Dynamic>,
    separator: Option<Handle<'_, Dynamic>>,
) -> vm_core::Result<Value<'a>> {
    state.handle_scope(|scope| {
        let obj = match Convert::to_object(vm, heap, state, &scope, receiver) {
            Ok(obj) => obj.erase(),
            Err(err) => return Err(err),
        };

        let length = Object::length_of_array_like(vm, heap, state, &scope, obj)?;

        let sep = match separator {
            Some(h) if h.get(heap) != vm.known().undefined.get(heap) => {
                let s = scope.handle(Object::to_string(vm, heap, state, h)?);
                s.get(heap)
                    .get_as::<DenseString>(heap)
                    .map(|d| d.to_rust_string(heap))
                    .unwrap_or_default()
            }
            _ => ",".to_string(),
        };

        let mut out = String::new();
        for i in 0..length {
            if i > 0 {
                out.push_str(&sep);
            }
            let index = scope.handle(
                Object::to_property_key(
                    vm,
                    heap,
                    state,
                    scope.handle(Smi::new(i as i64).into_value()),
                )?
                .erase(),
            );
            let element =
                match Object::get_property(vm, heap, state, vm_core::GetRequest::new(obj, index)) {
                    Ok(v) => scope.handle(v),
                    Err(err) => return Err(err),
                };
            let element_value = element.get(heap);
            if element_value == vm.known().undefined.get(heap)
                || element_value == vm.known().null.get(heap)
            {
                continue;
            }
            let s = scope.handle(Object::to_string(vm, heap, state, element)?);
            if let Some(d) = s.get(heap).get_as::<DenseString>(heap) {
                out.push_str(&d.to_rust_string(heap));
            }
        }
        Ok(DenseString::from_utf8(heap, &scope, &out).get(heap).erase())
    })
}

/// `Array.isArray ( arg )`
/// [ES 23.1.2.3](https://tc39.es/ecma262/#sec-array.isarray)
/// [ES 7.2.2](https://tc39.es/ecma262/#sec-isarray)
/// Returns true when `arg` is an Array, following Proxy targets.
fn array_is_array<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    let arg = args.get(heap, 0);
    let Some(is_array) = Object::is_array(heap, arg) else {
        bail!(heap, state, VmError::RevokedProxy);
    };
    Ok(Convert::boolean(heap, is_array))
}

/// A `slice` boundary: absent/undefined → `default`, Smi passes straight
/// through, otherwise ToNumber and truncate (NaN → 0).
fn slice_bound(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    arg: Option<Handle<'_, Dynamic>>,
    default: f64,
) -> Result<f64> {
    let Some(h) = arg else {
        return Ok(default);
    };
    let v = h.get(heap);
    if v == vm.known().undefined.get(heap) {
        return Ok(default);
    }
    if let Some(smi) = Smi::decode(v.raw()) {
        return Ok(smi.value() as f64);
    }
    let n = Object::to_numeric(vm, heap, state, h)?;
    Ok(if n.is_nan() { 0.0 } else { n.trunc() })
}

/// `Array.prototype.slice ( start, end )`
/// [ES 23.1.3.28](https://tc39.es/ecma262/#sec-array.prototype.slice)
/// Copies the `[start, end)` range into a new array, preserving holes.
fn array_slice<'a>(ctx: HostCtx<'a>, call: CallInfo<'_>, args: Args) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.handle_scope(|scope| {
        let receiver = call.receiver;
        let obj = match Convert::to_object(vm, heap, state, &scope, receiver) {
            Ok(obj) => obj.erase(),
            Err(err) => return Err(err),
        };
        let len = Object::length_of_array_like(vm, heap, state, &scope, obj)?;
        let len_f = len as f64;

        let start = slice_bound(
            vm,
            heap,
            state,
            (!args.is_empty()).then(|| args.get_handle(heap, 0)),
            0.0,
        )?;
        let end = slice_bound(
            vm,
            heap,
            state,
            (args.len() > 1).then(|| args.get_handle(heap, 1)),
            len_f,
        )?;
        let start = if start < 0.0 {
            (len_f + start).max(0.0)
        } else {
            start.min(len_f)
        };
        let end = if end < 0.0 {
            (len_f + end).max(0.0)
        } else {
            end.min(len_f)
        };
        let count = (end - start).max(0.0) as u64;
        let start = start as u64;
        // ArrayCreate(ES 23.1.3.33) rejects lengths above 2^32 - 1.
        if count > u32::MAX as u64 {
            bail!(heap, state, VmError::IndexOutOfBounds);
        }

        // TODO: ArraySpeciesCreate (ES 23.1.3.34) once species is supported.
        let map = vm.known().js_array_map.get_handle(heap, &scope);
        let result = heap.alloc_handle(&scope, ObjectInit::new(map));
        for n in 0..count {
            let from = start + n;
            // TODO: handle the 2^53 max length/key.
            let from_key = scope.handle(Object::to_property_key(
                vm,
                heap,
                state,
                scope.handle(Smi::new(from as i64).into_value()),
            )?);
            let present = Object::has_property(vm, heap, state, obj, from_key.erase())?;
            if !present {
                continue;
            }
            let value = match Object::get_property(
                vm,
                heap,
                state,
                vm_core::GetRequest::new(obj, from_key.erase()),
            ) {
                Ok(v) => scope.handle(v),
                Err(err) => return Err(err),
            };
            let to_key = scope.handle(Object::to_property_key(
                vm,
                heap,
                state,
                scope.handle(Smi::new(n as i64).into_value()),
            )?);
            let result_value = scope.handle(result.get(heap).erase());
            let key_value = scope.handle(to_key.get(heap).erase());
            match Object::define_property_or_throw(
                vm,
                heap,
                state,
                &scope,
                vm_core::DefineRequest {
                    target: result_value,
                    key: key_value,
                    descriptor: vm_core::PartialDescriptor::data(value),
                },
            ) {
                Ok(()) => {}
                Err(err) => return Err(err),
            }
        }
        Object::set_array_length(heap, &scope, &result, count as usize);
        Ok(result.get(heap).erase())
    })
}

/// `Array.prototype.sort ( comparator )`
/// [ES 23.1.3.30](https://tc39.es/ecma262/#sec-array.prototype.sort)
/// Sorts array-like elements in place with Rust's stable driftsort, keeping holes at the end.
fn array_sort<'a>(ctx: HostCtx<'a>, call: CallInfo<'_>, args: Args) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.handle_scope(|scope| {
        // Comparator validation happens before ToObject (ES step 1).
        let cmpfn = if !args.is_empty() {
            let c = args.get(heap, 0);
            if c != vm.known().undefined.get(heap) {
                if !c.is_callable(heap) {
                    bail!(heap, state, VmError::InvalidOperandType);
                }
                Some(scope.handle(c))
            } else {
                None
            }
        } else {
            None
        };

        let receiver = call.receiver;
        let obj = match Convert::to_object(vm, heap, state, &scope, receiver) {
            Ok(obj) => obj.erase(),
            Err(err) => return Err(err),
        };
        let len = Object::length_of_array_like(vm, heap, state, &scope, obj)?;
        let undefined = vm.known().undefined.get_handle(heap, &scope).erase();

        // SortIndexedProperties with skip-holes: read present values in
        // index order, keeping `undefined` separate so it stays at the end.
        let mut elems: Vec<Handle<'_, Dynamic>> = Vec::new();
        let mut undefined_count = 0usize;
        for i in 0..len {
            // TODO: handle the 2^53 max length/key.
            let key = scope.handle(Object::to_property_key(
                vm,
                heap,
                state,
                scope.handle(Smi::new(i as i64).into_value()),
            )?);
            let present = Object::has_property(vm, heap, state, obj, key.erase())?;
            if !present {
                continue;
            }
            let value = match Object::get_property(
                vm,
                heap,
                state,
                vm_core::GetRequest::new(obj, key.erase()),
            ) {
                Ok(v) => scope.handle(v),
                Err(err) => return Err(err),
            };
            if value.get(heap) == undefined.get(heap) {
                undefined_count += 1;
            } else {
                elems.push(value);
            }
        }

        match &cmpfn {
            None => {
                let all_strings = elems
                    .iter()
                    .all(|h| h.get(heap).get_as::<DenseString>(heap).is_some());
                if all_strings {
                    elems.sort_by(|a, b| cmp_dense_strings(heap, a.get(heap), b.get(heap)));
                } else {
                    // Materialize each ToString once (rooted), then sort the
                    // (value, key) pairs directly by key.
                    let mut pairs: Vec<(Handle<'_, Dynamic>, Handle<'_, Dynamic>)> =
                        Vec::with_capacity(elems.len());
                    for h in elems.iter() {
                        let key = scope.handle(Object::to_string(vm, heap, state, *h)?);
                        pairs.push((*h, key));
                    }
                    pairs.sort_by(|a, b| cmp_dense_strings(heap, a.1.get(heap), b.1.get(heap)));
                    elems = pairs.into_iter().map(|p| p.0).collect();
                }
            }
            Some(cmp) => {
                let threw = core::cell::Cell::new(false);
                elems.sort_by(|a, b| {
                    if threw.get() {
                        return core::cmp::Ordering::Equal;
                    }
                    state.handle_scope(|cscope| {
                        let x = a.get(heap);
                        let y = b.get(heap);
                        let call_args = cscope.stage(&[undefined.get(heap), x, y]);
                        let result = match HostCtx::enter(
                            vm,
                            state.runtime(vm, heap),
                            heap,
                            state,
                            *cmp,
                            call_args,
                            None,
                        ) {
                            Ok(v) => cscope.handle(v),
                            Err(_) => {
                                threw.set(true);
                                return core::cmp::Ordering::Equal;
                            }
                        };
                        match Object::to_numeric(vm, heap, state, result) {
                            Ok(n) => {
                                if n < 0.0 {
                                    core::cmp::Ordering::Less
                                } else if n > 0.0 {
                                    core::cmp::Ordering::Greater
                                } else {
                                    core::cmp::Ordering::Equal
                                }
                            }
                            Err(_) => {
                                threw.set(true);
                                core::cmp::Ordering::Equal
                            }
                        }
                    })
                });
                if threw.get() {
                    return Err(Thrown);
                }
            }
        }

        // undefined values go after all defined values, before holes.
        for _ in 0..undefined_count {
            elems.push(undefined);
        }
        let item_count = elems.len() as u64;

        // Set(O, ToString(j), sortedList[j], true).
        for (j, value) in elems.iter().enumerate() {
            // TODO: handle the 2^53 max length/key.
            let key = scope
                .handle(Object::to_property_key(
                    vm,
                    heap,
                    state,
                    scope.handle(Smi::new(j as i64).into_value()),
                )?)
                .erase();
            match Object::set_property(
                vm,
                heap,
                state,
                vm_core::SetRequest {
                    start: obj,
                    receiver: obj,
                    key: key,
                    value: *value,
                    semantics: StoreSemantics::Shadow,
                    contextual: false,
                    mode: LanguageMode::Strict,
                },
            ) {
                Ok(_) => {}
                Err(err) => return Err(err),
            }
        }

        // Delete the remaining indices so holes are preserved.
        for j in item_count..len {
            // TODO: handle the 2^53 max length/key.
            let key = scope
                .handle(Object::to_property_key(
                    vm,
                    heap,
                    state,
                    scope.handle(Smi::new(j as i64).into_value()),
                )?)
                .erase();
            match Object::delete_property(vm, heap, state, obj, key) {
                Ok(true) => {}
                Ok(false) => {
                    bail!(heap, state, VmError::InvalidOperandType);
                }
                Err(err) => return Err(err),
            }
        }
        Ok(obj.get(heap))
    })
}

/// `Array.prototype.at ( index )`
/// [ES 23.1.3.1](https://tc39.es/ecma262/#sec-array.prototype.at)
/// Element at `index`, counting from the end when negative.
fn array_at<'a>(ctx: HostCtx<'a>, call: CallInfo<'_>, args: Args) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.handle_scope(|scope| {
        let receiver = call.receiver;
        let obj = match Convert::to_object(vm, heap, state, &scope, receiver) {
            Ok(obj) => obj.erase(),
            Err(err) => return Err(err),
        };
        let len = Object::length_of_array_like(vm, heap, state, &scope, obj)?;
        let k = Convert::to_absolute_index(vm, heap, state, args.get_handle(heap, 0), len)?;
        if k < 0.0 || k >= len as f64 {
            return Ok(vm.known().undefined.get(heap).erase());
        }
        let key = match index_key(vm, heap, state, &scope, k as u64) {
            Ok(key) => key,
            Err(err) => return Err(err),
        };
        let value =
            match Object::get_property(vm, heap, state, vm_core::GetRequest::new(obj, key.erase()))
            {
                Ok(value) => scope.handle(value),
                Err(err) => return Err(err),
            };
        Ok(value.get(heap))
    })
}

/// `Array.prototype.includes ( searchElement [ , fromIndex ] )`
/// [ES 23.1.3.16](https://tc39.es/ecma262/#sec-array.prototype.includes)
/// SameValueZero search from `fromIndex`; holes read as `undefined`.
fn array_includes<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.handle_scope(|scope| {
        let receiver = call.receiver;
        let obj = match Convert::to_object(vm, heap, state, &scope, receiver) {
            Ok(obj) => obj.erase(),
            Err(err) => return Err(err),
        };
        let len = Object::length_of_array_like(vm, heap, state, &scope, obj)?;
        if len == 0 {
            return Ok(Convert::boolean(heap, false));
        }
        let search = args.get_handle(heap, 0);
        let len_f = len as f64;
        let mut k = Convert::to_clamped_index(vm, heap, state, args.get_handle(heap, 1), len)?;
        while k < len_f {
            let key = index_key(vm, heap, state, &scope, k as u64)?;
            let value = match Object::get_property(
                vm,
                heap,
                state,
                vm_core::GetRequest::new(obj, key.erase()),
            ) {
                Ok(value) => scope.handle(value),
                Err(err) => return Err(err),
            };
            if Compare::same_value_zero(heap, search.get(heap), value.get(heap)) {
                return Ok(Convert::boolean(heap, true));
            }
            k += 1.0;
        }
        Ok(Convert::boolean(heap, false))
    })
}

/// `Array.prototype.indexOf ( searchElement [ , fromIndex ] )`
/// [ES 23.1.3.17](https://tc39.es/ecma262/#sec-array.prototype.indexOf)
/// Smallest strictly-equal index at or after `fromIndex`, else `-1`.
fn array_index_of<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.handle_scope(|scope| {
        let receiver = call.receiver;
        let obj = match Convert::to_object(vm, heap, state, &scope, receiver) {
            Ok(obj) => obj.erase(),
            Err(err) => return Err(err),
        };
        let len = Object::length_of_array_like(vm, heap, state, &scope, obj)?;
        if len == 0 {
            return Ok(Float::from_f64(heap, -1.0));
        }
        let search = args.get_handle(heap, 0);
        let len_f = len as f64;
        let mut k = Convert::to_clamped_index(vm, heap, state, args.get_handle(heap, 1), len)?;
        while k < len_f {
            let index = k as u64;
            match get_indexed_value(vm, heap, state, &scope, obj, index) {
                Ok(IndexedValue::Absent) => {}
                Ok(IndexedValue::Present(value)) => {
                    if Compare::strict_equal(heap, search.get(heap), value.get(heap)) {
                        return Ok(Float::from_f64(heap, index as f64));
                    }
                }
                Err(err) => return Err(err),
            }
            k += 1.0;
        }
        Ok(Float::from_f64(heap, -1.0))
    })
}

/// `Array.prototype.lastIndexOf ( searchElement [ , fromIndex ] )`
/// [ES 23.1.3.20](https://tc39.es/ecma262/#sec-array.prototype.lastindexof)
/// Largest strictly-equal index at or before `fromIndex`, else `-1`.
fn array_last_index_of<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.handle_scope(|scope| {
        let receiver = call.receiver;
        let obj = match Convert::to_object(vm, heap, state, &scope, receiver) {
            Ok(obj) => obj.erase(),
            Err(err) => return Err(err),
        };
        let len = Object::length_of_array_like(vm, heap, state, &scope, obj)?;
        if len == 0 {
            return Ok(Float::from_f64(heap, -1.0));
        }
        let search = args.get_handle(heap, 0);
        let len_f = len as f64;
        let mut k = if args.len() > 1 {
            let absolute =
                Convert::to_absolute_index(vm, heap, state, args.get_handle(heap, 1), len)?;
            absolute.min(len_f - 1.0)
        } else {
            len_f - 1.0
        };
        while k >= 0.0 {
            let index = k as u64;
            match get_indexed_value(vm, heap, state, &scope, obj, index) {
                Ok(IndexedValue::Absent) => {}
                Ok(IndexedValue::Present(value)) => {
                    if Compare::strict_equal(heap, search.get(heap), value.get(heap)) {
                        return Ok(Float::from_f64(heap, index as f64));
                    }
                }
                Err(err) => return Err(err),
            }
            k -= 1.0;
        }
        Ok(Float::from_f64(heap, -1.0))
    })
}

/// `Array.prototype.fill ( value [ , start [ , end ] ] )`
/// [ES 23.1.3.7](https://tc39.es/ecma262/#sec-array.prototype.fill)
/// Writes `value` over `[start, end)` and returns the receiver.
fn array_fill<'a>(ctx: HostCtx<'a>, call: CallInfo<'_>, args: Args) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.handle_scope(|scope| {
        let receiver = call.receiver;
        let obj = match Convert::to_object(vm, heap, state, &scope, receiver) {
            Ok(obj) => obj.erase(),
            Err(err) => return Err(err),
        };
        let len = Object::length_of_array_like(vm, heap, state, &scope, obj)?;
        let len_f = len as f64;
        let value = args.get_handle(heap, 0);
        let mut k = Convert::to_clamped_index(vm, heap, state, args.get_handle(heap, 1), len)?;
        let end_arg = args.get_handle(heap, 2);
        let final_index = if end_arg.get(heap) == vm.known().undefined.get(heap) {
            len_f
        } else {
            Convert::to_clamped_index(vm, heap, state, end_arg, len)?
        };
        while k < final_index {
            let key = index_key(vm, heap, state, &scope, k as u64)?;
            match Object::set_property(
                vm,
                heap,
                state,
                vm_core::SetRequest {
                    start: obj,
                    receiver: obj,
                    key: key.erase(),
                    value: value,
                    semantics: StoreSemantics::Shadow,
                    contextual: false,
                    mode: LanguageMode::Strict,
                },
            ) {
                Ok(_) => {}
                Err(err) => return Err(err),
            }
            k += 1.0;
        }
        Ok(obj.get(heap))
    })
}

/// `Array.prototype.reverse ( )`
/// [ES 23.1.3.26](https://tc39.es/ecma262/#sec-array.prototype.reverse)
/// Reverses the elements in place, moving holes with them.
fn array_reverse<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    _args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.handle_scope(|scope| {
        let receiver = call.receiver;
        let obj = match Convert::to_object(vm, heap, state, &scope, receiver) {
            Ok(obj) => obj.erase(),
            Err(err) => return Err(err),
        };
        let len = Object::length_of_array_like(vm, heap, state, &scope, obj)?;
        let middle = len / 2;
        let mut lower = 0u64;
        while lower != middle {
            let upper = len - lower - 1;
            let lower_key = index_key(vm, heap, state, &scope, lower)?;
            let upper_key = index_key(vm, heap, state, &scope, upper)?;
            let lower_present = Object::has_property(vm, heap, state, obj, lower_key.erase())?;
            let lower_value = if lower_present {
                match Object::get_property(
                    vm,
                    heap,
                    state,
                    vm_core::GetRequest::new(obj, lower_key.erase()),
                ) {
                    Ok(value) => Some(scope.handle(value)),
                    Err(err) => return Err(err),
                }
            } else {
                None
            };
            let upper_present = Object::has_property(vm, heap, state, obj, upper_key.erase())?;
            let upper_value = if upper_present {
                match Object::get_property(
                    vm,
                    heap,
                    state,
                    vm_core::GetRequest::new(obj, upper_key.erase()),
                ) {
                    Ok(value) => Some(scope.handle(value)),
                    Err(err) => return Err(err),
                }
            } else {
                None
            };
            match (lower_value, upper_value) {
                (Some(lower_value), Some(upper_value)) => {
                    if let Err(_) = Object::set_property(
                        vm,
                        heap,
                        state,
                        vm_core::SetRequest {
                            start: obj,
                            receiver: obj,
                            key: lower_key.erase(),
                            value: upper_value,
                            semantics: StoreSemantics::Shadow,
                            contextual: false,
                            mode: LanguageMode::Strict,
                        },
                    ) {
                        return Err(Thrown);
                    }
                    if let Err(_) = Object::set_property(
                        vm,
                        heap,
                        state,
                        vm_core::SetRequest {
                            start: obj,
                            receiver: obj,
                            key: upper_key.erase(),
                            value: lower_value,
                            semantics: StoreSemantics::Shadow,
                            contextual: false,
                            mode: LanguageMode::Strict,
                        },
                    ) {
                        return Err(Thrown);
                    }
                }
                (None, Some(upper_value)) => {
                    if let Err(_) = Object::set_property(
                        vm,
                        heap,
                        state,
                        vm_core::SetRequest {
                            start: obj,
                            receiver: obj,
                            key: lower_key.erase(),
                            value: upper_value,
                            semantics: StoreSemantics::Shadow,
                            contextual: false,
                            mode: LanguageMode::Strict,
                        },
                    ) {
                        return Err(Thrown);
                    }
                    match Object::delete_property(vm, heap, state, obj, upper_key.erase()) {
                        Ok(true) => {}
                        Ok(false) => bail!(heap, state, VmError::InvalidOperandType),
                        Err(err) => return Err(err),
                    }
                }
                (Some(lower_value), None) => {
                    match Object::delete_property(vm, heap, state, obj, lower_key.erase()) {
                        Ok(true) => {}
                        Ok(false) => bail!(heap, state, VmError::InvalidOperandType),
                        Err(err) => return Err(err),
                    }
                    if let Err(_) = Object::set_property(
                        vm,
                        heap,
                        state,
                        vm_core::SetRequest {
                            start: obj,
                            receiver: obj,
                            key: upper_key.erase(),
                            value: lower_value,
                            semantics: StoreSemantics::Shadow,
                            contextual: false,
                            mode: LanguageMode::Strict,
                        },
                    ) {
                        return Err(Thrown);
                    }
                }
                (None, None) => {}
            }
            lower += 1;
        }
        Ok(obj.get(heap))
    })
}

/// `Array.prototype.shift ( )`
/// [ES 23.1.3.27](https://tc39.es/ecma262/#sec-array.prototype.shift)
/// Removes the first element and shifts the rest down one index.
fn array_shift<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    _args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.handle_scope(|scope| {
        let receiver = call.receiver;
        let obj = match Convert::to_object(vm, heap, state, &scope, receiver) {
            Ok(obj) => obj.erase(),
            Err(err) => return Err(err),
        };
        let len = Object::length_of_array_like(vm, heap, state, &scope, obj)?;
        let length_key = vm.known().strings.length.get_handle(heap, &scope).erase();
        if len == 0 {
            let zero = scope.handle(Float::from_f64(heap, 0.0));
            if let Err(_) = Object::set_property(
                vm,
                heap,
                state,
                vm_core::SetRequest {
                    start: obj,
                    receiver: obj,
                    key: length_key,
                    value: zero,
                    semantics: StoreSemantics::Shadow,
                    contextual: false,
                    mode: LanguageMode::Strict,
                },
            ) {
                return Err(Thrown);
            }
            return Ok(vm.known().undefined.get(heap).erase());
        }
        let first_key = index_key(vm, heap, state, &scope, 0)?;
        let first = match Object::get_property(
            vm,
            heap,
            state,
            vm_core::GetRequest::new(obj, first_key.erase()),
        ) {
            Ok(value) => scope.handle(value),
            Err(err) => return Err(err),
        };
        let mut k = 1u64;
        while k < len {
            let from_key = index_key(vm, heap, state, &scope, k)?;
            let to_key = (index_key(vm, heap, state, &scope, k - 1))?;
            let present = Object::has_property(vm, heap, state, obj, from_key.erase())?;
            if present {
                let value = match Object::get_property(
                    vm,
                    heap,
                    state,
                    vm_core::GetRequest::new(obj, from_key.erase()),
                ) {
                    Ok(value) => scope.handle(value),
                    Err(err) => return Err(err),
                };
                if let Err(_) = Object::set_property(
                    vm,
                    heap,
                    state,
                    vm_core::SetRequest {
                        start: obj,
                        receiver: obj,
                        key: to_key.erase(),
                        value: value,
                        semantics: StoreSemantics::Shadow,
                        contextual: false,
                        mode: LanguageMode::Strict,
                    },
                ) {
                    return Err(Thrown);
                }
            } else {
                match Object::delete_property(vm, heap, state, obj, to_key.erase()) {
                    Ok(true) => {}
                    Ok(false) => bail!(heap, state, VmError::InvalidOperandType),
                    Err(err) => return Err(err),
                }
            }
            k += 1;
        }
        let last_key = (index_key(vm, heap, state, &scope, len - 1))?;
        match Object::delete_property(vm, heap, state, obj, last_key.erase()) {
            Ok(true) => {}
            Ok(false) => bail!(heap, state, VmError::InvalidOperandType),
            Err(err) => return Err(err),
        }
        let new_len = scope.handle(Float::from_f64(heap, (len - 1) as f64));
        if let Err(_) = Object::set_property(
            vm,
            heap,
            state,
            vm_core::SetRequest {
                start: obj,
                receiver: obj,
                key: length_key,
                value: new_len,
                semantics: StoreSemantics::Shadow,
                contextual: false,
                mode: LanguageMode::Strict,
            },
        ) {
            return Err(Thrown);
        }
        Ok(first.get(heap))
    })
}

/// `Array.prototype.unshift ( ...items )`
/// [ES 23.1.3.36](https://tc39.es/ecma262/#sec-array.prototype.unshift)
/// Prepends the arguments and returns the new length.
fn array_unshift<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.handle_scope(|scope| {
        let receiver = call.receiver;
        let obj = match Convert::to_object(vm, heap, state, &scope, receiver) {
            Ok(obj) => obj.erase(),
            Err(err) => return Err(err),
        };
        let len = Object::length_of_array_like(vm, heap, state, &scope, obj)?;
        let arg_count = args.len() as u64;
        if arg_count > 0 {
            if len.saturating_add(arg_count) > (1u64 << 53) - 1 {
                bail!(heap, state, VmError::InvalidOperandType);
            }
            // an array's length store would throw at the end; reject first
            // so a huge sparse receiver is not walked 2^32 times
            if obj
                .get(heap)
                .as_object(heap)
                .is_some_and(|o| o.as_ref().is_array_exotic(heap))
                && len.saturating_add(arg_count) > u32::MAX as u64
            {
                bail!(heap, state, VmError::InvalidArrayLength);
            }
            let mut k = len;
            while k > 0 {
                let from_key = (index_key(vm, heap, state, &scope, k - 1))?;
                let to_key = (index_key(vm, heap, state, &scope, k + arg_count - 1))?;
                let present = Object::has_property(vm, heap, state, obj, from_key.erase())?;
                if present {
                    let value = match Object::get_property(
                        vm,
                        heap,
                        state,
                        vm_core::GetRequest::new(obj, from_key.erase()),
                    ) {
                        Ok(value) => scope.handle(value),
                        Err(err) => return Err(err),
                    };
                    if let Err(_) = Object::set_property(
                        vm,
                        heap,
                        state,
                        vm_core::SetRequest {
                            start: obj,
                            receiver: obj,
                            key: to_key.erase(),
                            value: value,
                            semantics: StoreSemantics::Shadow,
                            contextual: false,
                            mode: LanguageMode::Strict,
                        },
                    ) {
                        return Err(Thrown);
                    }
                } else {
                    match Object::delete_property(vm, heap, state, obj, to_key.erase()) {
                        Ok(true) => {}
                        Ok(false) => bail!(heap, state, VmError::InvalidOperandType),
                        Err(err) => return Err(err),
                    }
                }
                k -= 1;
            }
            for j in 0..arg_count {
                let key = index_key(vm, heap, state, &scope, j)?;
                let item = args.get_handle(heap, j as usize);
                if let Err(_) = Object::set_property(
                    vm,
                    heap,
                    state,
                    vm_core::SetRequest {
                        start: obj,
                        receiver: obj,
                        key: key.erase(),
                        value: item,
                        semantics: StoreSemantics::Shadow,
                        contextual: false,
                        mode: LanguageMode::Strict,
                    },
                ) {
                    return Err(Thrown);
                }
            }
        }
        let new_len = len + arg_count;
        let length_key = vm.known().strings.length.get_handle(heap, &scope).erase();
        let length_value = scope.handle(Float::from_f64(heap, new_len as f64));
        if let Err(_) = Object::set_property(
            vm,
            heap,
            state,
            vm_core::SetRequest {
                start: obj,
                receiver: obj,
                key: length_key,
                value: length_value,
                semantics: StoreSemantics::Shadow,
                contextual: false,
                mode: LanguageMode::Strict,
            },
        ) {
            return Err(Thrown);
        }
        Ok(length_value.get(heap))
    })
}

/// `Array.of ( ...items )`
/// [ES 23.1.2.3](https://tc39.es/ecma262/#sec-array.of)
/// Builds an array (or constructs a subclass instance) from the arguments.
fn array_of<'a>(ctx: HostCtx<'a>, call: CallInfo<'_>, args: Args) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.handle_scope(|scope| {
        let count = args.len() as u64;
        let this = call.receiver;
        let length_value = scope.handle(Float::from_f64(heap, count as f64));
        let is_constructor = this
            .get(heap)
            .as_object(heap)
            .is_some_and(|obj| obj.map(heap).kind().is_constructor());
        let array: Handle<'_, Dynamic> = if is_constructor {
            match Object::construct_forward(vm, heap, state, this, &[length_value], this) {
                Ok(value) => scope.handle(value),
                Err(err) => return Err(err),
            }
        } else {
            // ArrayCreate rejects lengths above 2^32 - 1.
            if count > u32::MAX as u64 {
                bail!(heap, state, VmError::IndexOutOfBounds);
            }
            let map = vm.known().js_array_map.get_handle(heap, &scope);
            heap.alloc_handle(&scope, ObjectInit::new(map)).erase()
        };
        for j in 0..count {
            let key = index_key(vm, heap, state, &scope, j)?;
            let item = scope.handle(args.get_handle(heap, j as usize).get(heap));
            match Object::define_property_or_throw(
                vm,
                heap,
                state,
                &scope,
                vm_core::DefineRequest {
                    target: array,
                    key: key.erase(),
                    descriptor: vm_core::PartialDescriptor::data(item),
                },
            ) {
                Ok(()) => {}
                Err(err) => return Err(err),
            }
        }
        let length_key = vm.known().strings.length.get_handle(heap, &scope).erase();
        if let Err(_) = Object::set_property(
            vm,
            heap,
            state,
            vm_core::SetRequest {
                start: array,
                receiver: array,
                key: length_key,
                value: length_value,
                semantics: StoreSemantics::Shadow,
                contextual: false,
                mode: LanguageMode::Strict,
            },
        ) {
            return Err(Thrown);
        }
        Ok(array.get(heap))
    })
}

/// `ToString(𝔽(index))` as a property key.
fn index_key<'s>(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    scope: &'s HandleScope<'_>,
    index: u64,
) -> Result<Handle<'s, SlotName>> {
    // TODO: handle the 2^53 max length/key.
    let number = scope.handle(Smi::new(index as i64).into_value());
    Ok(scope.handle(Object::to_property_key(vm, heap, state, number)?))
}

/// Lexicographic `DenseString` comparison over UTF-16 code units, in
/// place (no allocation). Non-strings compare equal (the caller only uses
/// this where both sides are known strings).
#[inline]
fn cmp_dense_strings(heap: &Heap, a: Value<'_>, b: Value<'_>) -> core::cmp::Ordering {
    match (a.get_as::<DenseString>(heap), b.get_as::<DenseString>(heap)) {
        (Some(x), Some(y)) => x.as_ref().data(heap).cmp(&y.as_ref().data(heap)),
        _ => core::cmp::Ordering::Equal,
    }
}
