use super::*;
use crate::slow::*;
use crate::utils::*;
#[cfg(feature = "jit")]
use vm_core::interpreter::SAFEPOINT_INTERVAL;
use vm_core::{Array, Atom, Compare, Float, FloatInit, Handle, HoleArrayInit, ObjectInit, Tuple};

#[cfg(not(feature = "fast"))]
use handler_derive::handler_loop_match as handler;
#[cfg(feature = "fast")]
use handler_derive::handler_tail_call as handler;

#[handler(Load)]
pub fn op_load(frame: Frame) {
    let r = frame.signed::<0>();
    frame.set_acc(frame.regs().get(r, frame.ctx().heap()));
    next!()
}

#[handler(Move)]
pub fn op_move(frame: Frame) {
    let dst = frame.signed::<0>();
    let src = frame.signed::<1>();
    let val = frame.regs().get(src, frame.ctx().heap());
    frame.regs().set(dst, val);
    next!()
}

#[handler(LoadSmi)]
pub fn op_load_smi(frame: Frame) {
    let imm = frame.signed::<0>();
    let val = Smi::new(imm as i64).into_value();
    frame.set_acc(val);
    next!()
}

#[handler(LoadZero)]
pub fn op_load_zero(frame: Frame) {
    frame.set_acc(Smi::new(0).into_value());
    next!()
}

#[handler(LoadNull)]
pub fn op_load_null(frame: Frame) {
    let heap = frame.ctx().heap();
    let val = roots.null.get_value(heap);
    frame.set_acc(val);
    next!()
}

#[handler(LoadConstant)]
pub fn op_load_constant(frame: Frame) {
    let heap = frame.ctx().heap();
    let idx = frame.unsigned::<0>();
    let v = frame.regs().frame_header().constants(heap).at(heap, idx);
    frame.set_acc(v);
    next!()
}

#[handler(LoadUndefined)]
pub fn op_load_undefined(frame: Frame) {
    let heap = frame.ctx().heap();
    let v = roots.undefined.get_value(heap);
    frame.set_acc(v);
    next!()
}

#[handler(LoadTrue)]
pub fn op_load_true(frame: Frame) {
    let heap = frame.ctx().heap();
    let v = roots.true_object.get_value(heap);
    frame.set_acc(v);
    next!()
}

#[handler(LoadFalse)]
pub fn op_load_false(frame: Frame) {
    let heap = frame.ctx().heap();
    let v = roots.false_object.get_value(heap);
    frame.set_acc(v);
    next!()
}

#[handler(TestType)]
pub fn op_test_type(frame: Frame) {
    let kind = frame.unsigned::<2>();
    if kind == TestTypeKind::IntoArray as usize {
        let vm = frame.ctx().vm();
        let state = frame.ctx().state();
        let same = state.handle_scope(|scope| {
            let heap = frame.ctx().heap_mut();
            let value = frame.regs().get(frame.signed::<0>(), heap);
            if value
                .as_object(heap)
                .is_some_and(|object| object.is_array_exotic(heap))
            {
                return true;
            }
            let Some(object) = value.as_heap_object() else {
                return false;
            };
            let object = scope.handle(object);
            let name = heap
                .known()
                .strings
                .into_array
                .get_handle(heap, &scope)
                .erase();
            Object::has_property(vm, heap, state, object.erase(), name).unwrap_or(false)
        });
        frame.set_acc(if same {
            roots.true_object.get_value(frame.ctx().heap())
        } else {
            roots.false_object.get_value(frame.ctx().heap())
        });
        next!()
    }
    let heap = frame.ctx().heap();
    let value = frame.regs().get(frame.signed::<0>(), heap);
    let ty = frame.regs().get(frame.signed::<1>(), heap);
    let kind = frame.unsigned::<2>();
    let same = if kind == TestTypeKind::Object as usize {
        value.as_heap_object().is_some()
            && StringRef::try_from(heap, value).is_none()
            && value != roots.null.get_value(heap)
            && value != roots.undefined.get_value(heap)
            && value != roots.true_object.get_value(heap)
            && value != roots.false_object.get_value(heap)
    } else if kind == TestTypeKind::Array as usize {
        value
            .as_object(heap)
            .is_some_and(|object| object.is_array_exotic(heap))
    } else if kind == TestTypeKind::Tuple as usize {
        value.cast::<Tuple>(heap).is_some()
    } else if kind == TestTypeKind::String as usize {
        StringRef::try_from(heap, value).is_some()
    } else if kind == TestTypeKind::Number as usize {
        Smi::decode(value.raw()).is_some() || value.cast::<Float>(heap).is_some()
    } else if kind == TestTypeKind::Boolean as usize {
        value == roots.true_object.get_value(heap) || value == roots.false_object.get_value(heap)
    } else if kind == TestTypeKind::Null as usize {
        value == roots.null.get_value(heap)
    } else if kind == TestTypeKind::Undefined as usize {
        value == roots.undefined.get_value(heap)
    } else if kind == TestTypeKind::Function as usize {
        value.is_callable(heap)
    } else if kind == TestTypeKind::User as usize {
        match (value.as_heap_object(), ty.as_heap_object()) {
            (Some(value), Some(ty)) => value.map(heap).ptr_eq(ty.map(heap)),
            _ => false,
        }
    } else {
        false
    };
    let v = if same {
        roots.true_object.get_value(heap)
    } else {
        roots.false_object.get_value(heap)
    };
    frame.set_acc(v);
    next!()
}

#[handler(LoadLength)]
pub fn op_load_length(frame: Frame) {
    let pc = frame.pc();
    let ctx = frame.ctx();
    let vm = ctx.vm();
    let state = ctx.state();
    let result = state.handle_scope(|scope| -> vm_core::Result<Value<'_>> {
        let heap = ctx.heap_mut();
        let value = frame.regs().get(frame.signed::<0>(), heap);
        if let Some(string) = StringRef::try_from(heap, value) {
            return Ok(Smi::new(string.len() as i64).into_value());
        }
        if let Some(tuple) = value.cast::<Tuple>(heap) {
            return Ok(Smi::new(tuple.len() as i64).into_value());
        }
        let Some(object) = value.as_heap_object() else {
            return Ok(roots.undefined.get_value(heap));
        };
        let object = scope.handle(object);
        if let Some(base) = object.get(heap).cast::<Object>(heap)
            && base.is_array_exotic(heap)
        {
            return Ok(Smi::new(base.length() as i64).into_value());
        }
        let length = heap.known().strings.length.get_handle(heap, &scope).erase();
        if Object::has_property(vm, heap, state, object.erase(), length)? {
            return Object::get_property(vm, heap, state, GetRequest::new(object.erase(), length));
        }
        let size = vm.interner().intern_str(heap, &scope, "size").erase();
        if Object::has_property(vm, heap, state, object.erase(), size)? {
            return Object::get_property(vm, heap, state, GetRequest::new(object.erase(), size));
        }
        Ok(roots.undefined.get_value(heap))
    });
    reenter!(pc, result)
}

#[handler(TailGuard)]
pub fn op_tail_guard(frame: Frame) {
    let heap = frame.ctx().heap();
    let callee = frame.regs().get(frame.signed::<0>(), heap);
    let current = frame.ctx().stack().callable(heap, frame.ctx().frame_base());
    let v = if callee == current {
        roots.true_object.get_value(heap)
    } else {
        roots.false_object.get_value(heap)
    };
    frame.set_acc(v);
    next!()
}

#[handler(LoadHole)]
pub fn op_load_hole(frame: Frame) {
    let heap = frame.ctx().heap();
    let v = roots.the_hole.get_value(heap);
    frame.set_acc(v);
    next!()
}

#[handler(LoadNewTarget)]
pub fn op_load_new_target(frame: Frame) {
    let val = frame.regs().frame_header().new_target(frame.ctx().heap());
    frame.set_acc(val);
    next!()
}

#[handler(LoadContext)]
pub fn op_load_context(frame: Frame) {
    let val = frame
        .regs()
        .frame_header()
        .context(frame.ctx().heap())
        .erase();
    frame.set_acc(val);
    next!()
}

#[handler(LoadCurrentClosure)]
pub fn op_load_current_closure(frame: Frame) {
    let val = frame.regs().frame_header().callable(frame.ctx().heap());
    frame.set_acc(val);
    next!()
}

enum GlobalLoadFast<'a> {
    Value(Value<'a>),
    Getter(Value<'a>),
    Uninitialized,
    Miss,
}

#[cold]
#[inline(never)]
fn global_load_slow<'a>(
    heap: &'a Heap,
    vector: Option<HeapRef<'a, FeedbackVector>>,
    fb_slot: usize,
    global: HeapRef<'a, Object>,
) -> GlobalLoadFast<'a> {
    let Some(vector) = vector else {
        return GlobalLoadFast::Miss;
    };
    let site = Site {
        vector,
        slot: fb_slot,
    };
    match InlineCache::probe_load(heap, site, global.erase()) {
        LoadProbe::Value(v) => return GlobalLoadFast::Value(v),
        LoadProbe::Getter(getter) => return GlobalLoadFast::Getter(getter),
        LoadProbe::NotFound => {
            return GlobalLoadFast::Value(heap.known().undefined.get(heap).erase());
        }
        LoadProbe::NativeGetter(_) | LoadProbe::Miss => {}
    }
    match ScriptContextTable::probe_lexical(heap, vector, fb_slot) {
        Some(GlobalLexicalProbe::Value(v)) => GlobalLoadFast::Value(v),
        Some(GlobalLexicalProbe::Uninitialized) => GlobalLoadFast::Uninitialized,
        None => GlobalLoadFast::Miss,
    }
}

#[handler(LoadGlobal)]
pub fn op_load_global(frame: Frame) {
    let heap = frame.ctx().heap();
    let fb = frame.unsigned::<1>();
    let global = match frame.ctx().realm() {
        Some(realm) => realm.global_object.get(heap),
        None => roots.global_object.get(heap),
    };
    let feedback = frame.regs().frame_header().feedback(heap);
    if let Some(vector) = feedback
        && let Some(v) = InlineCache::probe_own_field(heap, Site { vector, slot: fb }, global)
    {
        frame.set_acc(v);
        next!()
    }
    match global_load_slow(heap, feedback, fb, global) {
        GlobalLoadFast::Value(v) => {
            frame.set_acc(v);
            next!()
        }
        GlobalLoadFast::Getter(getter) => {
            frame.set_acc(getter);
            tail!(slow_global_getter)
        }
        GlobalLoadFast::Uninitialized => {
            let _ = frame.ctx().throw(VmError::UninitializedVariable);
            tail!(throw_dispatch)
        }
        GlobalLoadFast::Miss => {
            tail!(slow_global_load)
        }
    }
}

#[handler(LoadGlobalNoThrow)]
pub fn op_load_global_no_throw(frame: Frame) {
    let heap = frame.ctx().heap();
    let fb = frame.unsigned::<1>();
    let global = match frame.ctx().realm() {
        Some(realm) => realm.global_object.get(heap),
        None => roots.global_object.get(heap),
    };
    let feedback = frame.regs().frame_header().feedback(heap);
    if let Some(vector) = feedback
        && let Some(v) = InlineCache::probe_own_field(heap, Site { vector, slot: fb }, global)
    {
        frame.set_acc(v);
        next!()
    }
    match global_load_slow(heap, feedback, fb, global) {
        GlobalLoadFast::Value(v) => {
            frame.set_acc(v);
            next!()
        }
        GlobalLoadFast::Getter(getter) => {
            frame.set_acc(getter);
            tail!(slow_global_getter)
        }
        GlobalLoadFast::Uninitialized => {
            let _ = frame.ctx().throw(VmError::UninitializedVariable);
            tail!(throw_dispatch)
        }
        GlobalLoadFast::Miss => {
            tail!(slow_global_load_no_throw)
        }
    }
}

#[handler(LoadNamedProperty)]
pub fn op_load_named_property(frame: Frame) {
    let heap = frame.ctx().heap();
    let recv = frame.regs().get(frame.signed::<0>(), heap);
    let fb = frame.unsigned::<2>();
    if let Some(vector) = frame.regs().frame_header().feedback(heap)
        && let Some(v) = InlineCache::probe_load_fast(heap, &roots, Site { vector, slot: fb }, recv)
    {
        frame.set_acc(v);
        next!()
    }
    tail!(slow_named_load_dispatch)
}

#[handler(LoadKeyedProperty)]
pub fn op_load_keyed_property(frame: Frame) {
    let heap = frame.ctx().heap();
    let recv = frame.regs().get(frame.signed::<0>(), heap);
    let fb = frame.unsigned::<1>();
    if let Some(idx) = frame.acc().to_i64()
        && idx >= 0
    {
        if let Some(obj) = recv.as_heap_object()
            && let Some(v) = obj.element_value_array(heap, idx as usize)
        {
            frame.set_acc(v);
            next!()
        }
        if let Some(vector) = frame.regs().frame_header().feedback(heap)
            && let Some(v) =
                InlineCache::probe_element_load(heap, Site { vector, slot: fb }, recv, idx as usize)
        {
            frame.set_acc(v);
            next!()
        }
    }
    tail!(slow_keyed_load)
}

#[handler(LoadOwnSlotOrHole)]
pub fn op_load_own_slot_or_hole(frame: Frame) {
    let heap = frame.ctx().heap();
    let value = frame.regs().get(frame.signed::<0>(), heap);
    let name_idx = frame.unsigned::<1>();
    let name = frame.ctx().constants_ref(heap).at(heap, name_idx).as_name();
    let hole = heap.known().the_hole.get(heap).erase();
    let mut result = hole;
    if let Some(object) = value.as_object(heap) {
        if let Some(dict) = object.property_dictionary(heap) {
            if let Some(entry) = dict.find(heap, name) {
                let details = dict.details_at(heap, entry);
                if details.is_enumerable() && !details.is_accessor() {
                    result = dict.value_at(heap, entry);
                }
            }
        } else {
            for descriptor in object.map(heap).descriptors() {
                if descriptor.name(heap) == name {
                    if descriptor.flags().is_enumerable() && !descriptor.flags().is_accessor() {
                        result = object.slot(heap, descriptor.offset()).get(heap);
                    }
                    break;
                }
            }
        }
    }
    frame.set_acc(result);
    next!()
}

#[handler(OwnSlotCount)]
pub fn op_own_slot_count(frame: Frame) {
    let heap = frame.ctx().heap();
    let value = frame.regs().get(frame.signed::<0>(), heap);
    let count = value
        .as_object(heap)
        .map(|object| {
            if let Some(dict) = object.property_dictionary(heap) {
                let mut count = 0;
                dict.for_each_entry(heap, |name, _, details, _| {
                    if details.is_enumerable()
                        && !details.is_accessor()
                        && name.as_index().is_none()
                    {
                        count += 1;
                    }
                });
                count
            } else {
                object
                    .map(heap)
                    .descriptors()
                    .iter()
                    .filter(|descriptor| {
                        descriptor.flags().is_enumerable()
                            && !descriptor.flags().is_accessor()
                            && descriptor.name(heap).as_index().is_none()
                    })
                    .count()
            }
        })
        .unwrap_or(0);
    frame.set_acc(Smi::new(count as i64).into_value());
    next!()
}

#[handler(LoadIndexed)]
pub fn op_load_indexed(frame: Frame) {
    let mut element_index = None;
    {
        let heap = frame.ctx().heap();
        let recv = frame.regs().get(frame.signed::<0>(), heap);
        let fb = frame.unsigned::<1>();
        if let Some(idx) = frame.acc().to_i64()
            && idx >= 0
        {
            element_index = Some(idx as usize);
            if let Some(tuple) = recv.cast::<Tuple>(heap) {
                let v = if (idx as usize) < tuple.len() {
                    tuple.at(heap, idx as usize)
                } else {
                    roots.undefined.get_value(heap)
                };
                frame.set_acc(v);
                next!()
            }
            if let Some(obj) = recv.as_heap_object()
                && let Some(v) = obj.element_value_array(heap, idx as usize)
            {
                frame.set_acc(v);
                next!()
            }
            if let Some(vector) = frame.regs().frame_header().feedback(heap)
                && let Some(v) = InlineCache::probe_element_load(
                    heap,
                    Site { vector, slot: fb },
                    recv,
                    idx as usize,
                )
            {
                frame.set_acc(v);
                next!()
            }
        }
    }
    if let Some(index) = element_index {
        let pc = frame.pc();
        let vm = frame.ctx().vm();
        let state = frame.ctx().state();
        let fb = frame.unsigned::<1>();
        let v = state.handle_scope(|scope| {
            let heap = frame.ctx().heap();
            let recv = frame.regs().get(frame.signed::<0>(), heap);
            let key = frame.acc();
            let vector = frame.regs().frame_header().feedback(heap)?;
            let method = InlineCache::probe_index_method(
                heap,
                Site { vector, slot: fb },
                recv,
                index,
                false,
            )?;
            let recv = scope.handle(recv);
            let key = scope.handle(key);
            let method = scope.handle(method);
            let heap = frame.ctx().heap_mut();
            Some(call_index_get(vm, heap, state, &scope, recv, key, method))
        });
        if let Some(v) = v {
            reenter!(pc, v)
        }
    }
    tail!(slow_indexed_load)
}

#[handler(LoadIndexedOrHole)]
pub fn op_load_indexed_or_hole(frame: Frame) {
    let heap = frame.ctx().heap();
    let recv = frame.regs().get(frame.signed::<0>(), heap);
    let hole = heap.known().the_hole.get(heap).erase();
    let key = frame.acc();
    let result = if let Some(index) = key.to_i64()
        && index >= 0
        && let Some(tuple) = recv.cast::<Tuple>(heap)
    {
        if (index as usize) < tuple.len() {
            tuple.at(heap, index as usize)
        } else {
            hole
        }
    } else if let Some(index) = key.to_i64()
        && index >= 0
        && let Some(object) = recv.as_object(heap)
    {
        if let Some(value) = object.element_value(heap, index as usize) {
            value
        } else {
            let name = key.as_name();
            let mut found = hole;
            if let Some(dict) = object.property_dictionary(heap) {
                if let Some(entry) = dict.find(heap, name) {
                    let details = dict.details_at(heap, entry);
                    if details.is_enumerable() && !details.is_accessor() {
                        found = dict.value_at(heap, entry);
                    }
                }
            } else {
                for descriptor in object.map(heap).descriptors() {
                    if descriptor.name(heap) == name {
                        if descriptor.flags().is_enumerable() && !descriptor.flags().is_accessor() {
                            found = object.slot(heap, descriptor.offset()).get(heap);
                        }
                        break;
                    }
                }
            }
            found
        }
    } else {
        hole
    };
    frame.set_acc(result);
    next!()
}

#[handler(LoadKeyedPropertyReg)]
pub fn op_load_keyed_property_reg(frame: Frame) {
    let heap = frame.ctx().heap();
    let recv = frame.regs().get(frame.signed::<0>(), heap);
    let key = frame.regs().get(frame.signed::<1>(), heap);
    let fb = frame.unsigned::<2>();
    if let Some(idx) = key.to_i64()
        && idx >= 0
    {
        if let Some(tuple) = recv.cast::<Tuple>(heap) {
            let v = if (idx as usize) < tuple.len() {
                tuple.at(heap, idx as usize)
            } else {
                roots.undefined.get_value(heap)
            };
            frame.set_acc(v);
            next!()
        }
        if let Some(obj) = recv.as_heap_object()
            && let Some(v) = obj.element_value_array(heap, idx as usize)
        {
            frame.set_acc(v);
            next!()
        }
        if let Some(vector) = frame.regs().frame_header().feedback(heap)
            && let Some(v) =
                InlineCache::probe_element_load(heap, Site { vector, slot: fb }, recv, idx as usize)
        {
            frame.set_acc(v);
            next!()
        }
    }
    tail!(slow_keyed_load_reg)
}

#[handler(LoadElementImm)]
pub fn op_load_element_imm(frame: Frame) {
    let heap = frame.ctx().heap();
    let recv = frame.regs().get(frame.signed::<0>(), heap);
    let idx = frame.unsigned::<1>();
    let fb = frame.unsigned::<2>();
    if let Some(tuple) = recv.cast::<Tuple>(heap) {
        let v = if idx < tuple.len() {
            tuple.at(heap, idx)
        } else {
            roots.undefined.get_value(heap)
        };
        frame.set_acc(v);
        next!()
    }
    if let Some(obj) = recv.as_heap_object()
        && let Some(v) = obj.element_value_array(heap, idx)
    {
        frame.set_acc(v);
        next!()
    }
    if let Some(vector) = frame.regs().frame_header().feedback(heap)
        && let Some(v) = InlineCache::probe_element_load(heap, Site { vector, slot: fb }, recv, idx)
    {
        frame.set_acc(v);
        next!()
    }
    tail!(slow_keyed_load_imm)
}

// --- stores ---

#[handler(Store)]
pub fn op_store(frame: Frame) {
    frame.regs().set(frame.signed::<0>(), frame.acc());
    next!()
}

#[handler(StoreNamedProperty)]
pub fn op_store_named_property(frame: Frame) {
    let heap = frame.ctx().heap();
    let recv = frame.regs().get(frame.signed::<0>(), heap);
    let fb_slot = frame.unsigned::<2>();
    if let Some(vector) = frame.regs().frame_header().feedback(heap)
        && InlineCache::probe_store_fast(
            heap,
            &roots,
            Site {
                vector,
                slot: fb_slot,
            },
            recv,
            frame.acc(),
        )
    {
        next!()
    }
    tail!(slow_store_named)
}

#[handler(StoreKeyedProperty)]
pub fn op_store_keyed_property(frame: Frame) {
    let heap = frame.ctx().heap();
    let recv = frame.regs().get(frame.signed::<0>(), heap);
    let key = frame.regs().get(frame.signed::<1>(), heap);
    let fb = frame.unsigned::<2>();
    if let Some(idx) = key.to_i64()
        && idx >= 0
    {
        let idx = idx as usize;
        if recv.store_array_element_in_place(heap, idx, frame.acc()) {
            next!()
        }
        if let Some(vector) = frame.regs().frame_header().feedback(heap)
            && let Some(v) = InlineCache::probe_element_store(
                heap,
                Site { vector, slot: fb },
                recv,
                idx,
                frame.acc(),
            )
        {
            frame.set_acc(v);
            next!()
        }
    }
    tail!(slow_keyed_store)
}

#[handler(StoreIndexed)]
pub fn op_store_indexed(frame: Frame) {
    let mut element_index = None;
    {
        let heap = frame.ctx().heap();
        let recv = frame.regs().get(frame.signed::<0>(), heap);
        let key = frame.regs().get(frame.signed::<1>(), heap);
        let fb = frame.unsigned::<2>();
        if let Some(idx) = key.to_i64()
            && idx >= 0
        {
            let idx = idx as usize;
            element_index = Some(idx);
            if recv.store_array_element_in_place(heap, idx, frame.acc()) {
                next!()
            }
            if let Some(vector) = frame.regs().frame_header().feedback(heap)
                && let Some(v) = InlineCache::probe_element_store(
                    heap,
                    Site { vector, slot: fb },
                    recv,
                    idx,
                    frame.acc(),
                )
            {
                frame.set_acc(v);
                next!()
            }
        }
    }
    if let Some(index) = element_index {
        let pc = frame.pc();
        let vm = frame.ctx().vm();
        let state = frame.ctx().state();
        let fb = frame.unsigned::<2>();
        let v = state.handle_scope(|scope| {
            let heap = frame.ctx().heap();
            let recv = frame.regs().get(frame.signed::<0>(), heap);
            let key = frame.regs().get(frame.signed::<1>(), heap);
            let value = frame.acc();
            let vector = frame.regs().frame_header().feedback(heap)?;
            let method = InlineCache::probe_index_method(
                heap,
                Site { vector, slot: fb },
                recv,
                index,
                true,
            )?;
            let recv = scope.handle(recv);
            let key = scope.handle(key);
            let value = scope.handle(value);
            let method = scope.handle(method);
            let heap = frame.ctx().heap_mut();
            Some(call_index_set(
                vm, heap, state, &scope, recv, key, value, method,
            ))
        });
        if let Some(v) = v {
            reenter!(pc, v)
        }
    }
    tail!(slow_indexed_store)
}

#[handler(StoreKeyedPropertyNoShadow)]
pub fn op_store_keyed_property_no_shadow(frame: Frame) {
    let heap = frame.ctx().heap();
    let recv = frame.regs().get(frame.signed::<0>(), heap);
    let key = frame.regs().get(frame.signed::<1>(), heap);
    let fb = frame.unsigned::<2>();
    if let Some(idx) = key.to_i64()
        && idx >= 0
    {
        let idx = idx as usize;
        if recv.store_array_element_in_place(heap, idx, frame.acc()) {
            next!()
        }
        if let Some(vector) = frame.regs().frame_header().feedback(heap)
            && let Some(v) = InlineCache::probe_element_store(
                heap,
                Site { vector, slot: fb },
                recv,
                idx,
                frame.acc(),
            )
        {
            frame.set_acc(v);
            next!()
        }
    }
    tail!(slow_keyed_store_no_shadow)
}

#[handler(StoreNamedPropertyNoShadow)]
pub fn op_store_named_property_no_shadow(frame: Frame) {
    let heap = frame.ctx().heap();
    let recv = frame.regs().get(frame.signed::<0>(), heap);
    let fb_slot = frame.unsigned::<2>();
    if let Some(vector) = frame.regs().frame_header().feedback(heap)
        && InlineCache::probe_store_fast(
            heap,
            &roots,
            Site {
                vector,
                slot: fb_slot,
            },
            recv,
            frame.acc(),
        )
    {
        next!()
    }
    tail!(slow_store_named_no_shadow)
}

#[handler(StoreGlobal)]
pub fn op_store_global(frame: Frame) {
    let heap = frame.ctx().heap();
    let fb = frame.unsigned::<1>();
    let value = frame.acc();
    let global = match frame.ctx().realm() {
        Some(realm) => realm.global_object.get(heap),
        None => roots.global_object.get(heap),
    }
    .erase();
    if let Some(vector) = frame.regs().frame_header().feedback(heap) {
        if InlineCache::probe_store_fast(heap, &roots, Site { vector, slot: fb }, global, value) {
            frame.set_acc(value);
            next!()
        }
        if let Some(v) = ScriptContextTable::store_lexical(heap, vector, fb, value) {
            frame.set_acc(v);
            next!()
        }
    }
    tail!(slow_store_global)
}

#[handler(AddParent)]
pub fn op_add_parent(frame: Frame) {
    tail!(slow_add_parent)
}

#[handler(DefineNamedOwnProperty)]
pub fn op_define_named_own_property(frame: Frame) {
    let pc = frame.pc();
    let fb = frame.unsigned::<3>();
    let grow = {
        let heap = frame.ctx().heap();
        let recv = frame.regs().get(frame.signed::<0>(), heap);
        match frame.regs().frame_header().feedback(heap).map(|vector| {
            InlineCache::probe_store(
                heap,
                Site { vector, slot: fb },
                recv,
                frame.acc(),
                LanguageMode::Sloppy,
                StoreOp::Named(StoreKind::DefineOwn),
            )
        }) {
            Some(StoreProbe::Done) => {
                next!()
            }
            Some(StoreProbe::GrowTransition { .. }) => true,
            _ => false,
        }
    };
    if grow {
        let state = frame.ctx().state();
        let (done, val) = state.handle_scope(|scope| {
            let value = scope.handle(frame.acc());
            let (recv, target, offset) = {
                let heap = frame.ctx().heap();
                let recv_v = frame.regs().get(frame.signed::<0>(), heap);
                let hit = frame.regs().frame_header().feedback(heap).map(|vector| {
                    InlineCache::probe_store(
                        heap,
                        Site { vector, slot: fb },
                        recv_v,
                        value.get(heap),
                        LanguageMode::Sloppy,
                        StoreOp::Named(StoreKind::DefineOwn),
                    )
                });
                match hit {
                    Some(StoreProbe::Done) => return (true, Acc::set(value.get(heap))),
                    Some(StoreProbe::GrowTransition { target, offset }) => {
                        (scope.handle(recv_v), scope.handle(target), offset)
                    }
                    _ => return (false, Acc::set(value.get(heap))),
                }
            };
            let heap = frame.ctx().heap_mut();
            InlineCache::apply_grow_transition(heap, &scope, recv, target, offset, value);
            (true, Acc::set(value.get(heap)))
        });
        frame.set_acc(val.get(frame.ctx().heap()));
        if done {
            reenter!(pc)
        }
    }
    tail!(slow_define_named_own_property)
}

#[handler(DefineKeyedOwnProperty)]
pub fn op_define_keyed_own_property(frame: Frame) {
    let heap = frame.ctx().heap();
    let recv = frame.regs().get(frame.signed::<0>(), heap);
    let key = frame.regs().get(frame.signed::<1>(), heap);
    let fb = frame.unsigned::<3>();
    if let Some(index) = key.to_i64()
        && index >= 0
        && let Some(vector) = frame.regs().frame_header().feedback(heap)
        && let Some(v) = InlineCache::probe_element_store(
            heap,
            Site { vector, slot: fb },
            recv,
            index as usize,
            frame.acc(),
        )
    {
        frame.set_acc(v);
        next!()
    }
    tail!(slow_define_keyed_own_property)
}

#[handler(StoreInArrayLiteral)]
pub fn op_store_in_array_literal(frame: Frame) {
    let heap = frame.ctx().heap();
    let array = frame.regs().get(frame.signed::<0>(), heap);
    let index = frame.unsigned::<1>();
    let fb = frame.unsigned::<2>();
    if let Some(vector) = frame.regs().frame_header().feedback(heap)
        && let Some(v) = InlineCache::probe_element_store(
            heap,
            Site { vector, slot: fb },
            array,
            index,
            frame.acc(),
        )
    {
        frame.set_acc(v);
        next!()
    }
    tail!(slow_store_in_array_literal)
}

// --- arithmetic ---

#[inline(always)]
fn try_box_number<'h>(heap: &'h Heap, roots: &WellKnown, val: f64) -> Option<Value<'h>> {
    Float::try_box(heap, &roots.float_map, val)
}

#[handler(Add)]
pub fn op_add(frame: Frame) {
    let h = frame.ctx().heap();
    let lhs = frame.regs().get(frame.signed::<0>(), h);
    if let (Some(a), Some(b)) = (lhs.smi_bits(), frame.acc().smi_bits())
        && let Some(sum) = a.checked_add(b)
    {
        frame.set_acc_smi(sum);
        next!()
    }
    let float_map = roots.float_map.get(h);
    if let Some(a) = lhs.as_number_with_map(h, float_map)
        && let Some(b) = frame.acc().as_number_with_map(h, float_map)
    {
        let sum = a + b;
        if let Some(v) = try_box_number(frame.ctx().heap_mut(), &roots, sum) {
            frame.set_acc(v);
            next!()
        }
        frame.set_float(sum);
        tail!(slow_box_number)
    }
    tail!(slow_add)
}

#[handler(Sub)]
pub fn op_sub(frame: Frame) {
    let heap = frame.ctx().heap();
    let lhs = frame.regs().get(frame.signed::<0>(), heap);
    if let (Some(a), Some(b)) = (lhs.smi_bits(), frame.acc().smi_bits())
        && let Some(diff) = a.checked_sub(b)
    {
        frame.set_acc_smi(diff);
        next!()
    }
    let float_map = roots.float_map.get(heap);
    if let Some(a) = lhs.as_number_with_map(heap, float_map)
        && let Some(b) = frame.acc().as_number_with_map(heap, float_map)
    {
        let diff = a - b;
        if let Some(v) = try_box_number(frame.ctx().heap_mut(), &roots, diff) {
            frame.set_acc(v);
            next!()
        }
        frame.set_float(diff);
        tail!(slow_box_number_sub)
    }
    tail!(slow_numeric)
}

#[handler(AddImmediate)]
pub fn op_add_immediate(frame: Frame) {
    let heap = frame.ctx().heap();
    let lhs = frame.regs().get(frame.signed::<0>(), heap);
    let imm = frame.signed::<1>();
    if let Some(bits) = lhs.smi_bits()
        && let Some(sum) = bits.checked_add((imm as i64) << 1)
    {
        frame.set_acc_smi(sum);
        next!()
    }
    tail!(slow_add_immediate)
}

#[handler(SubImmediate)]
pub fn op_sub_immediate(frame: Frame) {
    let heap = frame.ctx().heap();
    let lhs = frame.regs().get(frame.signed::<0>(), heap);
    let imm = frame.signed::<1>();
    if let Some(bits) = lhs.smi_bits()
        && let Some(diff) = bits.checked_sub((imm as i64) << 1)
    {
        frame.set_acc_smi(diff);
        next!()
    }
    tail!(slow_numeric_immediate)
}

#[handler(Mul)]
pub fn op_mul(frame: Frame) {
    let heap = frame.ctx().heap();
    let lhs = frame.regs().get(frame.signed::<0>(), heap);
    if let (Some(a), Some(b)) = (lhs.smi_bits(), frame.acc().smi_bits())
        && let Some(product) = (a >> 1).checked_mul(b)
    {
        frame.set_acc_smi(product);
        next!()
    }
    let float_map = roots.float_map.get(heap);
    if let Some(a) = lhs.as_number_with_map(heap, float_map)
        && let Some(b) = frame.acc().as_number_with_map(heap, float_map)
    {
        let product = a * b;
        if let Some(v) = try_box_number(frame.ctx().heap_mut(), &roots, product) {
            frame.set_acc(v);
            next!()
        }
        frame.set_float(product);
        tail!(slow_box_number_mul)
    }
    tail!(slow_mul)
}

#[handler(Div)]
pub fn op_div(frame: Frame) {
    let heap = frame.ctx().heap();
    let lhs = frame.regs().get(frame.signed::<0>(), heap);
    if let (Some(a), Some(b)) = (lhs.smi_bits(), frame.acc().smi_bits())
        && b != 0
        && a % b == 0
        && let Some(quotient) = a.checked_div(b)
        && let Some(encoded) = quotient.checked_mul(2)
    {
        frame.set_acc_smi(encoded);
        next!()
    }
    let float_map = roots.float_map.get(heap);
    if let Some(a) = lhs.as_number_with_map(heap, float_map)
        && let Some(b) = frame.acc().as_number_with_map(heap, float_map)
    {
        let quotient = a / b;
        if let Some(v) = try_box_number(frame.ctx().heap_mut(), &roots, quotient) {
            frame.set_acc(v);
            next!()
        }
        frame.set_float(quotient);
        tail!(slow_box_number_div)
    }
    tail!(slow_div)
}

#[handler(Mod)]
pub fn op_mod(frame: Frame) {
    let heap = frame.ctx().heap();
    let lhs = frame.regs().get(frame.signed::<0>(), heap);
    if let (Some(a), Some(b)) = (lhs.to_i64(), frame.acc().to_i64())
        && b != 0
    {
        let val = Smi::new(a % b).into_value();
        frame.set_acc(val);
        next!()
    }
    tail!(slow_mod)
}

#[handler(Exp)]
pub fn op_exp(frame: Frame) {
    let _ = frame.signed::<0>();
    tail!(slow_exp)
}

#[handler(Negate)]
pub fn op_negate(frame: Frame) {
    if let Some(bits) = frame.acc().smi_bits()
        && bits != 0
        && let Some(neg) = bits.checked_neg()
    {
        frame.set_acc_smi(neg);
        next!()
    }
    let heap = frame.ctx().heap();
    let float_map = roots.float_map.get(heap);
    if let Some(a) = frame.acc().as_number_with_map(heap, float_map) {
        let neg = -a;
        if let Some(v) = try_box_number(frame.ctx().heap_mut(), &roots, neg) {
            frame.set_acc(v);
            next!()
        }
        frame.set_float(neg);
        tail!(slow_box_number_negate)
    }
    tail!(slow_negate)
}

#[handler(MulImmediate)]
pub fn op_mul_immediate(frame: Frame) {
    let heap = frame.ctx().heap();
    let lhs = frame.regs().get(frame.signed::<0>(), heap);
    let imm = frame.signed::<1>();
    if let Some(bits) = lhs.smi_bits()
        && let Some(product) = (bits >> 1).checked_mul(imm as i64)
        && let Some(encoded) = product.checked_mul(2)
    {
        frame.set_acc_smi(encoded);
        next!()
    }
    tail!(slow_mul_immediate)
}

#[handler(DivImmediate)]
pub fn op_div_immediate(frame: Frame) {
    let heap = frame.ctx().heap();
    let lhs = frame.regs().get(frame.signed::<0>(), heap);
    let imm = frame.signed::<1>();
    if let Some(bits) = lhs.smi_bits() {
        let value = bits >> 1;
        if imm != 0
            && value % imm as i64 == 0
            && let Some(quotient) = value.checked_div(imm as i64)
            && let Some(encoded) = quotient.checked_mul(2)
        {
            frame.set_acc_smi(encoded);
            next!()
        }
    }
    tail!(slow_div_immediate)
}

#[handler(ModImmediate)]
pub fn op_mod_immediate(frame: Frame) {
    let heap = frame.ctx().heap();
    let lhs = frame.regs().get(frame.signed::<0>(), heap);
    let imm = frame.signed::<1>();
    if imm != 0
        && let Some(bits) = lhs.smi_bits()
    {
        frame.set_acc_smi(((bits >> 1) % imm as i64) << 1);
        next!()
    }
    tail!(slow_mod_immediate)
}

#[handler(ExpImmediate)]
pub fn op_exp_immediate(frame: Frame) {
    let _ = (frame.signed::<0>(), frame.signed::<1>());
    tail!(slow_exp_immediate)
}

#[handler(AddLoc)]
pub fn op_add_loc(frame: Frame) {
    let heap = frame.ctx().heap();
    let dst = frame.signed::<0>();
    let src = frame.signed::<1>();
    let lhs = frame.regs().get(dst, heap);
    let rhs = frame.regs().get(src, heap);
    if let (Some(a), Some(b)) = (lhs.smi_bits(), rhs.smi_bits())
        && let Some(sum) = a.checked_add(b)
    {
        let val = Value::from_smi_bits(sum);
        frame.regs().set(dst, val);
        frame.set_acc(val);
        next!()
    }
    let float_map = roots.float_map.get(heap);
    if let Some(a) = lhs.as_number_with_map(heap, float_map)
        && let Some(b) = rhs.as_number_with_map(heap, float_map)
    {
        let sum = a + b;
        if let Some(val) = try_box_number(frame.ctx().heap_mut(), &roots, sum) {
            frame.regs().set(dst, val);
            frame.set_acc(val);
            next!()
        }
        frame.set_float(sum);
        tail!(slow_box_add_loc)
    }
    tail!(slow_add_loc)
}

#[handler(SubLoc)]
pub fn op_sub_loc(frame: Frame) {
    let heap = frame.ctx().heap();
    let dst = frame.signed::<0>();
    let src = frame.signed::<1>();
    let lhs = frame.regs().get(dst, heap);
    let rhs = frame.regs().get(src, heap);
    if let (Some(a), Some(b)) = (lhs.smi_bits(), rhs.smi_bits())
        && let Some(diff) = a.checked_sub(b)
    {
        let val = Value::from_smi_bits(diff);
        frame.regs().set(dst, val);
        frame.set_acc(val);
        next!()
    }
    let float_map = roots.float_map.get(heap);
    if let Some(a) = lhs.as_number_with_map(heap, float_map)
        && let Some(b) = rhs.as_number_with_map(heap, float_map)
    {
        let diff = a - b;
        if let Some(val) = try_box_number(frame.ctx().heap_mut(), &roots, diff) {
            frame.regs().set(dst, val);
            frame.set_acc(val);
            next!()
        }
        frame.set_float(diff);
        tail!(slow_box_sub_loc)
    }
    tail!(slow_sub_loc)
}

// --- bitwise / shifts ---

#[handler(BitwiseOr)]
pub fn op_bitwise_or(frame: Frame) {
    let heap = frame.ctx().heap();
    let lhs = frame.regs().get(frame.signed::<0>(), heap);
    if let (Some(a), Some(b)) = (lhs.to_i64(), frame.acc().to_i64()) {
        let val = Smi::new((a as i32 | b as i32) as i64).into_value();
        frame.set_acc(val);
        next!()
    }
    tail!(slow_bitwise_or)
}

#[handler(BitwiseXor)]
pub fn op_bitwise_xor(frame: Frame) {
    let heap = frame.ctx().heap();
    let lhs = frame.regs().get(frame.signed::<0>(), heap);
    if let (Some(a), Some(b)) = (lhs.to_i64(), frame.acc().to_i64()) {
        let val = Smi::new((a as i32 ^ b as i32) as i64).into_value();
        frame.set_acc(val);
        next!()
    }
    tail!(slow_bitwise_xor)
}

#[handler(BitwiseAnd)]
pub fn op_bitwise_and(frame: Frame) {
    let heap = frame.ctx().heap();
    let lhs = frame.regs().get(frame.signed::<0>(), heap);
    if let (Some(a), Some(b)) = (lhs.to_i64(), frame.acc().to_i64()) {
        let val = Smi::new((a as i32 & b as i32) as i64).into_value();
        frame.set_acc(val);
        next!()
    }
    tail!(slow_bitwise_and)
}

#[handler(ShiftLeft)]
pub fn op_shift_left(frame: Frame) {
    let heap = frame.ctx().heap();
    let lhs = frame.regs().get(frame.signed::<0>(), heap);
    if let (Some(a), Some(b)) = (lhs.to_i64(), frame.acc().to_i64()) {
        let val = Smi::new((a as i32).wrapping_shl(b as u32 & 31) as i64).into_value();
        frame.set_acc(val);
        next!()
    }
    tail!(slow_shift_left)
}

#[handler(ShiftRight)]
pub fn op_shift_right(frame: Frame) {
    let heap = frame.ctx().heap();
    let lhs = frame.regs().get(frame.signed::<0>(), heap);
    if let (Some(a), Some(b)) = (lhs.to_i64(), frame.acc().to_i64()) {
        let val = Smi::new((a as i32).wrapping_shr(b as u32 & 31) as i64).into_value();
        frame.set_acc(val);
        next!()
    }
    tail!(slow_shift_right)
}

#[handler(ShiftRightLogical)]
pub fn op_shift_right_logical(frame: Frame) {
    let heap = frame.ctx().heap();
    let lhs = frame.regs().get(frame.signed::<0>(), heap);
    if let (Some(a), Some(b)) = (lhs.to_i64(), frame.acc().to_i64()) {
        let val = Smi::new((a as u32).wrapping_shr(b as u32 & 31) as i64).into_value();
        frame.set_acc(val);
        next!()
    }
    tail!(slow_shift_right_logical)
}

#[handler(BitwiseOrImmediate)]
pub fn op_bitwise_or_immediate(frame: Frame) {
    let heap = frame.ctx().heap();
    let lhs = frame.regs().get(frame.signed::<0>(), heap);
    let imm = frame.signed::<1>();
    if let Some(a) = lhs.to_i64() {
        let val = Smi::new((a as i32 | imm) as i64).into_value();
        frame.set_acc(val);
        next!()
    }
    tail!(slow_bitwise_or_immediate)
}

#[handler(BitwiseXorImmediate)]
pub fn op_bitwise_xor_immediate(frame: Frame) {
    let heap = frame.ctx().heap();
    let lhs = frame.regs().get(frame.signed::<0>(), heap);
    let imm = frame.signed::<1>();
    if let Some(a) = lhs.to_i64() {
        let val = Smi::new((a as i32 ^ imm) as i64).into_value();
        frame.set_acc(val);
        next!()
    }
    tail!(slow_bitwise_xor_immediate)
}

#[handler(BitwiseAndImmediate)]
pub fn op_bitwise_and_immediate(frame: Frame) {
    let heap = frame.ctx().heap();
    let lhs = frame.regs().get(frame.signed::<0>(), heap);
    let imm = frame.signed::<1>();
    if let Some(a) = lhs.to_i64() {
        let val = Smi::new((a as i32 & imm) as i64).into_value();
        frame.set_acc(val);
        next!()
    }
    tail!(slow_bitwise_and_immediate)
}

#[handler(ShiftLeftImmediate)]
pub fn op_shift_left_immediate(frame: Frame) {
    let heap = frame.ctx().heap();
    let lhs = frame.regs().get(frame.signed::<0>(), heap);
    let imm = frame.signed::<1>();
    if let Some(a) = lhs.to_i64() {
        let val = Smi::new((a as i32).wrapping_shl(imm as u32 & 31) as i64).into_value();
        frame.set_acc(val);
        next!()
    }
    tail!(slow_shift_left_immediate)
}

#[handler(ShiftRightImmediate)]
pub fn op_shift_right_immediate(frame: Frame) {
    let heap = frame.ctx().heap();
    let lhs = frame.regs().get(frame.signed::<0>(), heap);
    let imm = frame.signed::<1>();
    if let Some(a) = lhs.to_i64() {
        let val = Smi::new((a as i32).wrapping_shr(imm as u32 & 31) as i64).into_value();
        frame.set_acc(val);
        next!()
    }
    tail!(slow_shift_right_immediate)
}

#[handler(ShiftRightLogicalImmediate)]
pub fn op_shift_right_logical_immediate(frame: Frame) {
    let heap = frame.ctx().heap();
    let lhs = frame.regs().get(frame.signed::<0>(), heap);
    let imm = frame.signed::<1>();
    if let Some(a) = lhs.to_i64() {
        let val = Smi::new((a as u32).wrapping_shr(imm as u32 & 31) as i64).into_value();
        frame.set_acc(val);
        next!()
    }
    tail!(slow_shift_right_logical_immediate)
}

// --- comparisons ---

#[handler(Equal)]
pub fn op_equal(frame: Frame) {
    let heap = frame.ctx().heap();
    let other = frame.regs().get(frame.signed::<0>(), heap);
    let lhs = frame.acc();
    let eq = if let (Some(a), Some(b)) = (lhs.smi_bits(), other.smi_bits()) {
        a == b
    } else if let Some(eq) = Compare::try_fast_eq(heap, &roots, lhs, other, false) {
        eq
    } else {
        tail!(slow_equal)
    };
    frame.set_acc(if eq {
        roots.true_object.get_value(heap)
    } else {
        roots.false_object.get_value(heap)
    });
    next!()
}

#[handler(LessThan)]
pub fn op_less_than(frame: Frame) {
    let heap = frame.ctx().heap();
    let other = frame.regs().get(frame.signed::<0>(), heap);
    if let (Some(a), Some(b)) = (frame.acc().smi_bits(), other.smi_bits()) {
        frame.set_acc(Convert::boolean(heap, a < b));
        next!()
    }
    tail!(slow_less_than)
}

#[handler(GreaterThan)]
pub fn op_greater_than(frame: Frame) {
    let heap = frame.ctx().heap();
    let other = frame.regs().get(frame.signed::<0>(), heap);
    if let (Some(a), Some(b)) = (frame.acc().smi_bits(), other.smi_bits()) {
        frame.set_acc(Convert::boolean(heap, a > b));
        next!()
    }
    tail!(slow_greater_than)
}

#[handler(LessThanOrEqual)]
pub fn op_less_than_or_equal(frame: Frame) {
    let heap = frame.ctx().heap();
    let other = frame.regs().get(frame.signed::<0>(), heap);
    if let (Some(a), Some(b)) = (frame.acc().smi_bits(), other.smi_bits()) {
        frame.set_acc(Convert::boolean(heap, a <= b));
        next!()
    }
    tail!(slow_less_than_or_equal)
}

#[handler(GreaterThanOrEqual)]
pub fn op_greater_than_or_equal(frame: Frame) {
    let heap = frame.ctx().heap();
    let other = frame.regs().get(frame.signed::<0>(), heap);
    if let (Some(a), Some(b)) = (frame.acc().smi_bits(), other.smi_bits()) {
        frame.set_acc(Convert::boolean(heap, a >= b));
        next!()
    }
    tail!(slow_greater_than_or_equal)
}

#[handler(EqualStrict)]
pub fn op_equal_strict(frame: Frame) {
    let heap = frame.ctx().heap();
    let other = frame.regs().get(frame.signed::<0>(), heap);
    let lhs = frame.acc();
    let eq = if let (Some(a), Some(b)) = (lhs.smi_bits(), other.smi_bits()) {
        a == b
    } else if let Some(eq) = Compare::try_fast_eq(heap, &roots, lhs, other, true) {
        eq
    } else {
        Compare::strict_equal(heap, lhs, other)
    };
    frame.set_acc(if eq {
        roots.true_object.get_value(heap)
    } else {
        roots.false_object.get_value(heap)
    });
    next!()
}

#[handler(TestReferenceEqual)]
pub fn op_test_reference_equal(frame: Frame) {
    let heap = frame.ctx().heap();
    let other = frame.regs().get(frame.signed::<0>(), heap);
    frame.set_acc(Convert::boolean(heap, other == frame.acc()));
    next!()
}

#[handler(TestTypeof)]
pub fn op_test_typeof(frame: Frame) {
    let heap = frame.ctx().heap();
    frame.set_acc(Object::type_of(heap, frame.acc()));
    next!()
}

#[handler(InstanceOf)]
pub fn op_instance_of(frame: Frame) {
    let _ = frame.signed::<0>();
    tail!(slow_instance_of)
}

#[handler(ArraySlice)]
pub fn op_array_slice(frame: Frame) {
    let from = frame.unsigned::<1>() as usize;
    let pc = frame.pc();
    let state = frame.ctx().state();
    let result = state.handle_scope(|scope| {
        let heap = frame.ctx().heap_mut();
        let value = frame.regs().get(frame.signed::<0>(), heap);
        let Some(object) = value.as_object(heap) else {
            return heap.known().the_hole.get(heap).erase();
        };
        if !object.is_array_exotic(heap) {
            return heap.known().the_hole.get(heap).erase();
        }
        let source = scope.handle(object);
        let kind = source.get(heap).map(heap).kind();
        let length = source.get(heap).length();
        let count = length.saturating_sub(from);
        if kind.is_dense_elements() && !kind.is_holey() {
            let mut values: Vec<Handle<'_, Dynamic>> = Vec::with_capacity(count);
            for index in 0..count {
                let value = source
                    .get(heap)
                    .element_value_dense(heap, from + index)
                    .expect("packed array element");
                values.push(scope.handle(value));
            }
            let values = scope.stage_handles(&values);
            return Array::from_values(heap, &scope, values).erase();
        }
        let map = roots.js_array_map.get_handle(heap, &scope);
        let elements = heap.alloc_handle(&scope, HoleArrayInit { len: count });
        let result = heap.alloc_handle(&scope, ObjectInit::new(map).with_elements(elements, 0));
        Object::set_array_length(heap, &scope, &result, count);
        for index in 0..count {
            if let Some(value) = source.get(heap).as_ref().element_value(heap, from + index) {
                let value = scope.handle(value);
                Object::store_array_element(heap, &scope, &result, index, &value);
            }
        }
        result.get(heap).erase()
    });
    frame.set_acc(result);
    reenter!(pc)
}

#[handler(SwitchInt)]
pub fn op_switch_int(frame: Frame) {
    let heap = frame.ctx().heap();
    let value = frame.regs().get(frame.signed::<0>(), heap);
    let table_idx = frame.unsigned::<1>();
    let switch_table = frame.ctx().constants_ref(heap).at(heap, table_idx);
    let switch_table = switch_table.cast::<FixedArray>(heap).expect("switch table");
    let last = switch_table.len() - 1;
    let default = Smi::decode(switch_table.at(heap, last).raw())
        .expect("switch default")
        .value();
    let number = Smi::decode(value.raw()).map(|smi| smi.value()).or_else(|| {
        let number = value.as_number(heap)?;
        if number == 0.0 {
            Some(0)
        } else {
            Smi::from_f64(number).map(|smi| smi.value())
        }
    });
    let offset = match number {
        Some(value) => {
            let min = Smi::decode(switch_table.at(heap, 0).raw())
                .expect("switch min")
                .value();
            let count = switch_table.len() - 2;
            let index = value - min;
            if index >= 0 && (index as usize) < count {
                Smi::decode(switch_table.at(heap, 1 + index as usize).raw())
                    .expect("switch target")
                    .value()
            } else {
                default
            }
        }
        None => default,
    };
    dispatch!(frame.ip().wrapping_offset(offset as isize))
}

#[handler(SwitchAtom)]
pub fn op_switch_atom(frame: Frame) {
    let heap = frame.ctx().heap();
    let value = frame.regs().get(frame.signed::<0>(), heap);
    let table_idx = frame.unsigned::<1>();
    let switch_table = frame.ctx().constants_ref(heap).at(heap, table_idx);
    let switch_table = switch_table
        .cast::<FixedArray>(heap)
        .expect("atom switch table");
    let header = Smi::decode(switch_table.at(heap, 0).raw())
        .expect("atom switch header")
        .value();
    let atom_id = value.cast::<Atom>(heap).as_deref().and_then(Atom::id);
    let offset = if header < 0 {
        let count = Smi::decode(switch_table.at(heap, 1).raw())
            .expect("atom switch count")
            .value() as usize;
        let default = Smi::decode(switch_table.at(heap, 2).raw())
            .expect("atom switch default")
            .value();
        let Some(id) = atom_id else {
            dispatch!(frame.ip().wrapping_offset(default as isize))
        };
        let id = id as i64;
        let mut lo = 0usize;
        let mut hi = count;
        let mut offset = default;
        while lo < hi {
            let mid = (lo + hi) / 2;
            let key = Smi::decode(switch_table.at(heap, 3 + mid * 2).raw())
                .expect("atom switch key")
                .value();
            if key == id {
                offset = Smi::decode(switch_table.at(heap, 4 + mid * 2).raw())
                    .expect("atom switch target")
                    .value();
                break;
            }
            if key < id {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        offset
    } else {
        let default = Smi::decode(switch_table.at(heap, switch_table.len() - 1).raw())
            .expect("atom switch default")
            .value();
        let Some(id) = atom_id else {
            dispatch!(frame.ip().wrapping_offset(default as isize))
        };
        let count = switch_table.len() - 2;
        let index = id as i64 - header;
        if index >= 0 && (index as usize) < count {
            Smi::decode(switch_table.at(heap, 1 + index as usize).raw())
                .expect("atom switch target")
                .value()
        } else {
            default
        }
    };
    dispatch!(frame.ip().wrapping_offset(offset as isize))
}

#[handler(CompareJump)]
pub fn op_compare_jump(frame: Frame) {
    let heap = frame.ctx().heap();
    let other = frame.regs().get(frame.signed::<0>(), heap);
    let kind = frame.unsigned::<1>();
    let off = frame.signed::<2>();
    let cmp = (kind / 2) as u8;
    let falsy_jump = kind % 2 == 1;
    let lhs = frame.acc();
    let taken = if let (Some(a), Some(b)) = (lhs.smi_bits(), other.smi_bits()) {
        match cmp {
            0 | 1 => a == b,
            2 => a < b,
            3 => a <= b,
            4 => a > b,
            _ => a >= b,
        }
    } else if cmp <= 1
        && let Some(eq) = Compare::try_fast_eq(heap, &roots, lhs, other, cmp == 1)
    {
        eq
    } else {
        tail!(slow_compare_jump)
    };
    frame.set_acc(if taken {
        roots.true_object.get_value(heap)
    } else {
        roots.false_object.get_value(heap)
    });
    if taken != falsy_jump {
        dispatch!(frame.ip().wrapping_offset(off as isize))
    }
    next!()
}

// --- locals ---

#[handler(IncLoc)]
pub fn op_inc_loc(frame: Frame) {
    let r = frame.signed::<0>();
    if let Some(bits) = frame.regs().get(r, frame.ctx().heap()).smi_bits() {
        if let Some(new) = bits.checked_add(2) {
            frame.regs().set(r, Value::from_smi_bits(new));
            frame.set_acc_smi(bits);
            next!()
        }
        tail!(slow_inc_loc)
    }
    let heap = frame.ctx().heap();
    let v = frame.regs().get(r, heap);
    if let Some(n) = v.as_number(heap) {
        let new = n + 1.0;
        if let Some(s) = Smi::from_f64(new) {
            frame.regs().set(r, s.into_value());
            frame.set_acc(v);
            next!()
        }
        // acc keeps the old value; park it before the allocating tail
        frame.set_acc(v);
        if let Some(t) = frame.ctx().heap().try_alloc(FloatInit(new)) {
            frame.regs().set(r, t.erase());
            next!()
        }
    }
    tail!(slow_inc_loc)
}

#[handler(DecLoc)]
pub fn op_dec_loc(frame: Frame) {
    let r = frame.signed::<0>();
    if let Some(bits) = frame.regs().get(r, frame.ctx().heap()).smi_bits() {
        if let Some(new) = bits.checked_sub(2) {
            frame.regs().set(r, Value::from_smi_bits(new));
            frame.set_acc_smi(bits);
            next!()
        }
        tail!(slow_dec_loc)
    }
    let heap = frame.ctx().heap();
    let v = frame.regs().get(r, heap);
    if let Some(n) = v.as_number(heap) {
        let new = n - 1.0;
        if let Some(s) = Smi::from_f64(new) {
            frame.regs().set(r, s.into_value());
            frame.set_acc(v);
            next!()
        }
        frame.set_acc(v);
        if let Some(t) = frame.ctx().heap().try_alloc(FloatInit(new)) {
            frame.regs().set(r, t.erase());
            next!()
        }
    }
    tail!(slow_dec_loc)
}

#[handler(Jump)]
pub fn op_jump(frame: Frame) {
    dispatch!(frame.ip().wrapping_offset(frame.signed::<0>() as isize))
}

#[handler(JumpIfTruthy)]
pub fn op_jump_if_truthy(frame: Frame) {
    let off = frame.signed::<0>();
    if frame.acc().is_truthy(frame.ctx().heap()) {
        dispatch!(frame.ip().wrapping_offset(off as isize))
    }
    next!()
}

#[handler(JumpIfFalsy)]
pub fn op_jump_if_falsy(frame: Frame) {
    let off = frame.signed::<0>();
    if !frame.acc().is_truthy(frame.ctx().heap()) {
        dispatch!(frame.ip().wrapping_offset(off as isize))
    }
    next!()
}

#[handler(JumpIfNotUndefined)]
pub fn op_jump_if_not_undefined(frame: Frame) {
    let off = frame.signed::<0>();
    let undefined = roots.undefined.get_value(frame.ctx().heap());
    if frame.acc() != undefined {
        dispatch!(frame.ip().wrapping_offset(off as isize))
    }
    next!()
}

#[handler(JumpIfNullish)]
pub fn op_jump_if_nullish(frame: Frame) {
    let off = frame.signed::<0>();
    let heap = frame.ctx().heap();
    let null = roots.null.get_value(heap);
    let undefined = roots.undefined.get_value(heap);
    let value = frame.acc();
    if value == null || value == undefined {
        dispatch!(frame.ip().wrapping_offset(off as isize))
    }
    next!()
}

#[handler(JumpIfNotNullish)]
pub fn op_jump_if_not_nullish(frame: Frame) {
    let off = frame.signed::<0>();
    let heap = frame.ctx().heap();
    let null = roots.null.get_value(heap);
    let undefined = roots.undefined.get_value(heap);
    let value = frame.acc();
    if value != null && value != undefined {
        dispatch!(frame.ip().wrapping_offset(off as isize))
    }
    next!()
}

#[handler(CallNative)]
pub fn op_call_native(frame: Frame) {
    let pc = frame.pc();
    let rt = frame.unsigned::<0>();
    let base = frame.signed::<1>();
    let count = frame.unsigned::<2>();
    let args = frame
        .ctx()
        .stack()
        .window(frame.ctx().frame_base(), base, count);
    frame.ctx().state().set_host_pc(pc);
    let v = frame.ctx().call_native_direct(NativeIndex(rt), args);
    reenter!(pc, v)
}

#[handler(CreateClosure)]
pub fn op_create_closure(frame: Frame) {
    let pc = frame.pc();
    let base = frame.ctx().frame_base();
    let info_idx = frame.unsigned::<0>();
    let state = frame.ctx().state();
    let realm = frame.ctx().realm();
    let v = state.handle_scope(|scope| -> vm_core::Result<Value<'_>> {
        let heap = frame.ctx().heap_mut();
        let Some(info) = scope.cast::<CallableInfoObject>(
            heap,
            state
                .stack()
                .frame_header(base)
                .constants(heap)
                .at(heap, info_idx),
        ) else {
            bail!(heap, state, VmError::InvalidOperandType);
        };
        let context = scope.handle(state.stack().frame_header(base).context(heap));
        let map = match realm {
            Some(realm) => realm.callable_map.get_handle(heap, scope),
            None => {
                let kind = info.get(heap).function_kind();
                let known = heap.known();
                if kind.is_class_constructor() {
                    known.class_constructor_map.get_handle(heap, scope)
                } else if kind.is_constructible() {
                    known.function_map.get_handle(heap, scope)
                } else {
                    known.non_constructor_function_map.get_handle(heap, scope)
                }
            }
        };
        Ok(Object::create_closure_with_map(heap, scope, info, context, map).erase())
    });
    reenter!(pc, v)
}

#[handler(CreateEmptyArrayLiteral)]
pub fn op_create_empty_array_literal(frame: Frame) {
    let realm = frame.ctx().realm();
    let heap = frame.ctx().heap();
    let map = match realm {
        Some(realm) => realm.array_map.get(heap),
        None => roots.js_array_map.get(heap),
    };
    if let Some(v) = heap.try_alloc(ObjectInit::new(map)) {
        frame.set_acc(v.erase());
        next!()
    }
    let pc = frame.pc();
    let state = frame.ctx().state();
    let v = state.handle_scope(|scope| {
        let heap = frame.ctx().heap_mut();
        let map = match realm {
            Some(realm) => realm.array_map.get_handle(heap, &scope),
            None => roots.js_array_map.get_handle(heap, &scope),
        };
        heap.alloc(ObjectInit::new(map)).erase()
    });
    frame.set_acc(v);
    reenter!(pc)
}

#[handler(CreateSizedArrayLiteral)]
pub fn op_create_sized_array_literal(frame: Frame) {
    let capacity = frame.unsigned::<0>();
    let realm = frame.ctx().realm();
    let heap = frame.ctx().heap();
    let map = match realm {
        Some(realm) => realm.array_map.get(heap),
        None => roots.js_array_map.get(heap),
    };
    let fast = if capacity == 0 {
        heap.try_alloc(ObjectInit::new(map))
    } else {
        heap.try_alloc_then(HoleArrayInit { len: capacity }, |elements| {
            ObjectInit::new(map).with_elements(elements, 0)
        })
    };
    if let Some(v) = fast {
        frame.set_acc(v.erase());
        next!()
    }
    let pc = frame.pc();
    let state = frame.ctx().state();
    let val = state.handle_scope(|scope| {
        let heap = frame.ctx().heap_mut();
        let map = match realm {
            Some(realm) => realm.array_map.get_handle(heap, &scope),
            None => roots.js_array_map.get_handle(heap, &scope),
        };
        let elements = heap.alloc_handle(&scope, HoleArrayInit { len: capacity });
        heap.alloc(ObjectInit::new(map).with_elements(elements, 0))
            .erase()
    });
    frame.set_acc(val);
    reenter!(pc)
}

#[handler(CreateRestParameter)]
pub fn op_create_rest_parameter(frame: Frame) {
    let first = frame.unsigned::<0>() as usize;
    let base = frame.ctx().frame_base();
    let state = frame.ctx().state();
    let pc = frame.pc();
    let val = state.handle_scope(|scope| {
        let heap = frame.ctx().heap_mut();
        let argc = state.stack().argc(base);
        let count = argc.saturating_sub(1).saturating_sub(first);
        let mut values = Vec::with_capacity(count);
        for i in 0..count {
            values.push(scope.handle(state.stack().reg(heap, base, (first + i + 1) as i32)));
        }
        let values = scope.stage_handles(&values);
        Array::from_values(heap, &scope, values).erase()
    });
    frame.set_acc(val);
    reenter!(pc)
}

#[handler(CreateEmptyObjectLiteral)]
pub fn op_create_empty_object_literal(frame: Frame) {
    let realm = frame.ctx().realm();
    let heap = frame.ctx().heap();
    let map = match realm {
        Some(realm) => realm.object_initial_map.get(heap),
        None => roots.object_initial_map.get(heap),
    };
    if let Some(v) = heap.try_alloc(ObjectInit::new(map)) {
        frame.set_acc(v.erase());
        next!()
    }
    let pc = frame.pc();
    let state = frame.ctx().state();
    let val = state.handle_scope(|scope| {
        let heap = frame.ctx().heap_mut();
        let map = match realm {
            Some(realm) => realm.object_initial_map.get_handle(heap, &scope),
            None => roots.object_initial_map.get_handle(heap, &scope),
        };
        heap.alloc(ObjectInit::new(map)).erase()
    });
    frame.set_acc(val);
    reenter!(pc)
}

#[handler(CreateObjectLiteral)]
pub fn op_create_object_literal(frame: Frame) {
    let fb = frame.unsigned::<0>();
    {
        let base = frame.ctx().frame_base();
        let state = frame.ctx().state();
        let heap = frame.ctx().heap();
        if let Some(vector) = state.stack().feedback_handle(heap, base)
            && let Some(map) = vector.get(heap).read_map(heap, fb)
            && let Some(v) = try_alloc_with_slots(heap, map, map.value_slot_count())
        {
            frame.set_acc(v.erase());
            next!()
        }
    }
    // Cold literal site: build the empty object and let the property stores
    // publish the final shape for the next execution.
    let pc = frame.pc();
    let realm = frame.ctx().realm();
    let state = frame.ctx().state();
    let val = state.handle_scope(|scope| {
        let heap = frame.ctx().heap_mut();
        let map = match realm {
            Some(realm) => realm.object_initial_map.get_handle(heap, &scope),
            None => roots.object_initial_map.get_handle(heap, &scope),
        };
        heap.alloc(ObjectInit::new(map)).erase()
    });
    frame.set_acc(val);
    reenter!(pc)
}

#[handler(FinalizeObjectLiteral)]
pub fn op_finalize_object_literal(frame: Frame) {
    let obj_reg = frame.signed::<0>();
    let fb = frame.unsigned::<1>();
    let base = frame.ctx().frame_base();
    let state = frame.ctx().state();
    let heap = frame.ctx().heap();
    if let Some(vector) = state.stack().feedback_handle(heap, base)
        && let Some(obj) = frame.regs().get(obj_reg, heap).as_heap_object()
    {
        let vector = vector.get(heap);
        let map = obj.map(heap);
        if !vector
            .read_map(heap, fb)
            .is_some_and(|cached| cached.ptr_eq(map))
        {
            vector.set_map(heap, fb, map);
        }
    }
    next!()
}

#[handler(CreateBlockContext)]
pub fn op_create_block_context(frame: Frame) {
    tail!(slow_create_block_context)
}

// --- contexts ---

#[handler(LoadContextSlot)]
pub fn op_load_context_slot(frame: Frame) {
    let slot = frame.unsigned::<0>();
    let depth = frame.unsigned::<1>();
    let heap = frame.ctx().heap();
    let mut context = frame.regs().frame_header().context(heap);
    for _ in 0..depth {
        context = match context.as_ref().outer.get(heap) {
            Some(context) => context,
            None => {
                tail!(slow_invalid_load_context_slot)
            }
        };
    }
    let v = context
        .as_ref()
        .slots
        .get(heap)
        .as_ref()
        .element_slot(slot)
        .get(heap);
    frame.set_acc(v);
    next!()
}

#[handler(StoreContextSlot)]
pub fn op_store_context_slot(frame: Frame) {
    let slot = frame.unsigned::<0>();
    let depth = frame.unsigned::<1>();
    let heap = frame.ctx().heap();
    let mut context = frame.regs().frame_header().context(heap);
    for _ in 0..depth {
        context = match context.as_ref().outer.get(heap) {
            Some(context) => context,
            None => {
                tail!(slow_invalid_store_context_slot)
            }
        };
    }
    let value = frame.acc();
    context.slots.get(heap).set(heap, slot, value);
    next!()
}

#[handler(PushContext)]
pub fn op_push_context(frame: Frame) {
    let r = frame.signed::<0>();
    let heap = frame.ctx().heap();
    let header = frame.regs().frame_header();
    let old = header.context(heap).erase();
    frame.regs().set(r, old);
    let Some(new_ctx) = frame.acc().cast::<ContextObject>(heap) else {
        let _ = frame.ctx().throw(VmError::InvalidOperandType);
        tail!(throw_dispatch)
    };
    header.set_context(new_ctx);
    next!()
}

#[handler(PopContext)]
pub fn op_pop_context(frame: Frame) {
    let r = frame.signed::<0>();
    let heap = frame.ctx().heap();
    let Some(context) = frame.regs().get(r, heap).cast::<ContextObject>(heap) else {
        let _ = frame.ctx().throw(VmError::InvalidOperandType);
        tail!(throw_dispatch)
    };
    frame.regs().frame_header().set_context(context);
    next!()
}

#[handler(CreateFunctionContext)]
pub fn op_create_function_context(frame: Frame) {
    let pc = frame.pc();
    let base = frame.ctx().frame_base();
    let scope_idx = frame.unsigned::<0>();
    let vm = frame.ctx().vm();
    let state = frame.ctx().state();
    let v = state.handle_scope(|scope| {
        let heap = frame.ctx().heap_mut();
        let outer = scope.handle(state.stack().frame_header(base).context(heap));
        let Some(scope_info) = scope.cast::<ScopeInfo>(
            heap,
            state
                .stack()
                .frame_header(base)
                .constants(heap)
                .at(heap, scope_idx),
        ) else {
            bail!(heap, state, VmError::InvalidOperandType);
        };
        let count = scope_info.get(heap).local_count();
        let slots = if count == 0 {
            roots.empty_fixed_array.get_handle(heap, &scope)
        } else {
            heap.alloc_handle(&scope, HoleArrayInit { len: count })
        };
        let ctx_obj = heap.alloc(ContextInit {
            outer: Some(outer),
            slots,
            scope_info,
        });
        Ok(ctx_obj.erase())
    });
    reenter!(pc, v)
}

// --- exceptions ---

#[handler(Throw)]
pub fn op_throw(frame: Frame) {
    frame.ctx().state().set_pending_exception(frame.acc());
    tail!(throw_dispatch)
}

#[handler(Signal)]
#[inline(never)]
pub fn op_signal(frame: Frame) {
    let pc = frame.pc();
    let cond = Acc::set(frame.acc());
    match Conditions::start_signal(frame.ctx(), pc, cond) {
        SignalAction::EnterFrame { code_ptr, regs } => {
            enter_frame!(code_ptr, regs)
        }
        SignalAction::Resumed(res) => {
            let val: Result<Value<'_>> = Ok(res.get(frame.ctx().heap()));
            reenter!(pc, val)
        }
        SignalAction::Throw => {
            throw_at!(pc)
        }
    }
}

#[handler(ResumeUnwind)]
#[inline(never)]
pub fn op_resume_unwind(frame: Frame) {
    let val = frame.acc();
    let base = frame.ctx().frame_base();
    if frame.ctx().state().resume_saved_unwind(base, val) {
        tail!(throw_dispatch)
    }
    next!()
}

#[handler(ThrowReferenceErrorIfHole)]
pub fn op_throw_reference_error_if_hole(frame: Frame) {
    let heap = frame.ctx().heap();
    if frame.acc() == roots.the_hole.get_value(heap) {
        let _ = frame.ctx().throw(VmError::UninitializedVariable);
        tail!(throw_dispatch)
    }
    next!()
}

// --- loops & calls ---

#[handler(JumpLoop)]
#[cold]
pub fn op_jump_loop_safepoint(frame: Frame) {
    let target = frame.ip().wrapping_offset(frame.signed::<0>() as isize);
    #[cfg(feature = "jit")]
    if frame.ctx().vm().jit().is_registered()
        && let Some(entry) = frame.ctx().jit_entry()
    {
        frame
            .ctx()
            .vm()
            .jit()
            .note_loop_hits(frame.ctx().heap(), entry, SAFEPOINT_INTERVAL);
    }
    let pc = target as usize - frame.ctx().code_ptr() as usize;
    let fault = frame.pc();
    let state = frame.ctx().state();
    let acc_slot = state.acc_slot();
    acc_slot.store(frame.acc());
    let shutdown = frame.ctx().heap_mut().safepoint_poll();
    frame.ctx().reload_code();
    if shutdown {
        state.set_termination(Termination::Shutdown);
        state.set_pending_exception(roots.undefined.get_value(frame.ctx().heap()));
        throw_at!(fault)
    }
    frame.set_acc(acc_slot.get(frame.ctx().heap()));
    let p = unsafe { frame.ctx().code_ptr().add(pc) };
    let regs = frame.ctx().regs();
    dispatch!(p)
}

#[handler(JumpLoop)]
pub fn op_jump_loop(frame: Frame) {
    let target = frame.ip().wrapping_offset(frame.signed::<0>() as isize);
    if frame.ctx().safepoint_tick() {
        tail!(op_jump_loop_safepoint)
    }
    dispatch!(target)
}

#[handler(Call)]
pub fn op_call(frame: Frame) {
    let pc = frame.pc();
    let callee = frame.regs().get(frame.signed::<0>(), frame.ctx().heap());
    let result = utils::call_window_start::<STRIDE>(
        frame.ctx_ref(),
        frame.regs(),
        roots,
        pc,
        frame.unsigned::<3>(),
        frame.signed::<0>(),
        callee,
        frame.signed::<1>(),
        frame.unsigned::<2>(),
    );
    call_enter!(result, pc)
}

#[handler(CallNoFeedback)]
pub fn op_call_no_feedback(frame: Frame) {
    let pc = frame.pc();
    let callee = frame.regs().get(frame.signed::<0>(), frame.ctx().heap());
    let size = (if STRIDE == 2 { 2 } else { 1 })
        + STRIDE * const { Opcode::CallNoFeedback.operands().len() };
    let staged = frame.ctx().stack().window(
        frame.ctx().frame_base(),
        frame.signed::<1>(),
        frame.unsigned::<2>(),
    );
    let result = utils::resolve_target(
        frame.ctx_ref(),
        roots,
        pc,
        size,
        frame.signed::<0>(),
        callee.call_target(frame.ctx().heap()),
        staged,
    );
    call_enter!(result, pc)
}

macro_rules! call_method_handler {
    ($op:ident, $fast:ident, $slow:ident, $fb_idx:literal, [$($arg_idx:literal),*]) => {
        #[handler($op)]
        #[cold]
        pub fn $slow(frame: Frame) {
            let pc = frame.pc();
            let heap = frame.ctx().heap();
            let callee = frame.regs().get(frame.signed::<0>(), heap);
            let values = [$(frame.regs().get(frame.signed::<$arg_idx>(), heap)),*];
            let result = utils::call_scatter_start::<STRIDE, true>(
                frame.ctx_ref(),
                frame.regs(),
                roots,
                pc,
                frame.unsigned::<$fb_idx>(),
                frame.signed::<0>(),
                callee,
                &values,
            );
            call_enter!(result, pc)
        }

        #[handler($op)]
        pub fn $fast(frame: Frame) {
            let pc = frame.pc();
            let heap = frame.ctx().heap();
            let undefined = roots.undefined.get_value(heap);
            let callee = frame.regs().get(frame.signed::<0>(), heap);
            let values = [$(frame.regs().get(frame.signed::<$arg_idx>(), heap)),*];
            let size = (if STRIDE == 2 { 2 } else { 1 })
                + STRIDE * const { Opcode::$op.operands().len() };
            if let Some((code_ptr, new_regs)) = utils::try_call_scatter_fast(
                frame.ctx_ref(),
                frame.regs(),
                undefined,
                pc,
                size,
                frame.unsigned::<$fb_idx>(),
                callee,
                &values,
            ) {
                enter_frame!(code_ptr, new_regs)
            }
            tail!($slow)
        }
    };
}

call_method_handler!(CallMethod0, op_call_method0, op_call_method0_slow, 2, [1]);
call_method_handler!(
    CallMethod1,
    op_call_method1,
    op_call_method1_slow,
    3,
    [1, 2]
);
call_method_handler!(
    CallMethod2,
    op_call_method2,
    op_call_method2_slow,
    4,
    [1, 2, 3]
);

macro_rules! call_function_handler {
    ($op:ident, $name:ident, $fb_idx:literal, [$($arg_idx:literal),*]) => {
        #[handler($op)]
        pub fn $name(frame: Frame) {
            let pc = frame.pc();
            let heap = frame.ctx().heap();
            let callee = frame.regs().get(frame.signed::<0>(), heap);
            let recv = roots.undefined.get_value(heap);
            let values = [recv $(, frame.regs().get(frame.signed::<$arg_idx>(), heap))*];
            let result = utils::call_scatter_start::<STRIDE, false>(
                frame.ctx_ref(),
                frame.regs(),
                roots,
                pc,
                frame.unsigned::<$fb_idx>(),
                frame.signed::<0>(),
                callee,
                &values,
            );
            call_enter!(result, pc)
        }
    };
}

call_function_handler!(CallFunction0, op_call_function0, 1, []);
call_function_handler!(CallFunction1, op_call_function1, 2, [1]);
call_function_handler!(CallFunction2, op_call_function2, 3, [1, 2]);

#[handler(BinaryOp)]
pub fn op_binary_op(frame: Frame) {
    let pc = frame.pc();
    let size = (if STRIDE == 2 { 2 } else { 1 }) + STRIDE * Opcode::BinaryOp.operands().len();
    let callee_reg = frame.signed::<0>();
    let recv_reg = frame.signed::<1>();
    let arg_reg = frame.signed::<2>();
    let staged = utils::load_operator(
        frame.ctx(),
        frame.regs(),
        recv_reg,
        frame.unsigned::<3>(),
        frame.unsigned::<4>(),
        callee_reg,
    )
    .and_then(|()| {
        let regs = frame.ctx().regs();
        let heap = frame.ctx().heap();
        let callee = regs.get(callee_reg, heap);
        let recv = regs.get(recv_reg, heap);
        let arg = regs.get(arg_reg, heap);
        utils::call_scatter_start_sized::<STRIDE, true, false>(
            frame.ctx_ref(),
            regs,
            roots,
            pc,
            size,
            0,
            callee_reg,
            callee,
            &[recv, arg],
        )
    });
    call_enter!(staged, pc)
}

#[handler(UnaryOp)]
pub fn op_unary_op(frame: Frame) {
    let pc = frame.pc();
    let size = (if STRIDE == 2 { 2 } else { 1 }) + STRIDE * Opcode::UnaryOp.operands().len();
    let callee_reg = frame.signed::<0>();
    let recv_reg = frame.signed::<1>();
    let staged = utils::load_operator(
        frame.ctx(),
        frame.regs(),
        recv_reg,
        frame.unsigned::<2>(),
        frame.unsigned::<3>(),
        callee_reg,
    )
    .and_then(|()| {
        let regs = frame.ctx().regs();
        let heap = frame.ctx().heap();
        let callee = regs.get(callee_reg, heap);
        let recv = regs.get(recv_reg, heap);
        utils::call_scatter_start_sized::<STRIDE, true, false>(
            frame.ctx_ref(),
            regs,
            roots,
            pc,
            size,
            0,
            callee_reg,
            callee,
            &[recv],
        )
    });
    call_enter!(staged, pc)
}

#[handler(Construct)]
pub fn op_construct(frame: Frame) {
    let pc = frame.pc();
    let size =
        (if STRIDE == 2 { 2 } else { 1 }) + STRIDE * const { Opcode::Construct.operands().len() };
    let callee_reg = frame.signed::<0>();
    let args_base = frame.signed::<1>();
    let count = frame.unsigned::<2>();
    match utils::construct_start(
        frame.ctx(),
        pc,
        size,
        frame.regs(),
        callee_reg,
        args_base,
        count,
    ) {
        Ok(ConstructStart::Frame) => {
            let entry = frame.ctx().code_ptr();
            let regs = frame.ctx().regs();
            enter_frame!(entry, regs)
        }
        Ok(ConstructStart::Native(rt)) => {
            frame.ctx().state().set_host_pc(pc);
            let val = utils::construct_native(frame.ctx(), rt, callee_reg, args_base, count);
            reenter!(pc, val)
        }
        Ok(ConstructStart::Slow) => {
            frame.ctx().reload_code();
            let ip = unsafe { frame.ctx().code_ptr().add(pc) };
            let regs = frame.ctx().regs();
            tail!(slow::slow_construct)
        }
        Err(fault) => {
            let _ = utils::throw_fault(frame.ctx(), fault);
            frame.ctx().reload_code();
            throw_at!(pc)
        }
    }
}
