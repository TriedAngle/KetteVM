use crate::{
    AccessorPair, AccessorPairInit, ContextInit, ContextObject, DenseString, Dynamic, Edit,
    Encoding, ExternalString, FixedArray, FixedByteArray, FixedByteArrayInit, Handle, HandleScope,
    Heap, HeapObject, HeapRef, HoleArrayInit, MapKind, NameDictionary, NameDictionaryInit,
    NumberDictionary, NumberDictionaryInit, Object, ObjectInit, Prototype, Row, Smi, Transition,
    Tuple, Utf8String, Value, Word,
};
use std::collections::{HashMap, HashSet};

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct CloneError;

impl core::fmt::Display for CloneError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("value cannot be cloned")
    }
}

impl std::error::Error for CloneError {}

const INDEX_THRESHOLD: usize = 16;

/// Shallow and deep GC object cloner.
pub struct Cloner<'s> {
    entries: Vec<(Handle<'s, Dynamic>, Handle<'s, Dynamic>)>,
    index: HashMap<Word, usize>,
    index_epoch: u64,
}

impl<'s> Cloner<'s> {
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
            index: HashMap::new(),
            index_epoch: u64::MAX,
        }
    }

    #[inline(always)]
    pub fn is_by_ref(heap: &Heap, value: Value<'_>) -> bool {
        let Some(obj) = value.as_heap_object() else {
            return true;
        };
        obj.map(heap).kind().is_by_ref()
    }

    /// Shallow-clones a plain `Object` or `Array`.
    pub fn shallow(
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        receiver: Handle<'_, Dynamic>,
    ) -> Option<Handle<'s, Object>> {
        let source = scope.handle(receiver.get(heap).cast::<Object>(heap)?);
        let kind = source.get(heap).map(heap).kind();
        if kind.is_proxy()
            || kind.is_bound()
            || kind.is_arguments()
            || !kind.is_plain_object_or_array()
        {
            return None;
        }
        let map = scope.handle(source.get(heap).map(heap));
        let length = source.get(heap).length();
        let clone = heap.alloc_handle(
            scope,
            ObjectInit {
                map,
                slots: None,
                elements: None,
                length,
            },
        );
        clone_object_storage(heap, scope, source, clone, None)
            .expect("shallow clone is infallible");
        Some(clone)
    }

    /// Deep-clones `value`, passing `Smi` and `MapKind::BY_REF` values through by reference.
    pub fn deep(
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        value: Handle<'_, Dynamic>,
    ) -> Result<Handle<'s, Dynamic>, CloneError> {
        let raw = value.get(heap);
        if Self::is_by_ref(heap, raw) {
            return Ok(scope.handle(raw));
        }
        Self::new().clone_value(heap, scope, value)
    }

    /// Deep-freezes plain objects, arrays, and tuples reachable from `value`,
    /// promoting every deeply immutable subgraph to `MapKind::BY_REF`.
    pub fn freeze(
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        root: Handle<'_, Dynamic>,
    ) -> Handle<'s, Dynamic> {
        let (nodes, all_by_ref) = collect_freezable(heap, scope, root.get(heap));
        if all_by_ref {
            for node in nodes {
                freeze_node(heap, scope, node, true);
            }
        } else {
            for node in nodes.into_iter().rev() {
                let mut ok = true;
                let can_by_ref =
                    for_each_own_child(heap, node.get(heap), |v| ok &= Self::is_by_ref(heap, v))
                        && ok;
                freeze_node(heap, scope, node, can_by_ref);
            }
        }
        scope.handle(root.get(heap))
    }

    fn lookup(&mut self, heap: &Heap, src: HeapRef<'_, HeapObject>) -> Option<Handle<'s, Dynamic>> {
        let target = src.raw().to_bits();
        if self.entries.len() <= INDEX_THRESHOLD {
            return self
                .entries
                .iter()
                .find(|&&(key, _)| key.raw().to_bits() == target)
                .map(|&(_, dst)| dst);
        }
        let epoch = heap.gc_epoch();
        if self.index_epoch != epoch || self.index.len() != self.entries.len() {
            self.index.clear();
            self.index.reserve(self.entries.len());
            for (i, &(key, _)) in self.entries.iter().enumerate() {
                self.index.insert(key.raw().to_bits(), i);
            }
            self.index_epoch = epoch;
        }
        let &pos = self.index.get(&target)?;
        let (key, dst) = self.entries[pos];
        debug_assert_eq!(key.raw().to_bits(), target);
        Some(dst)
    }

    pub fn record(&mut self, heap: &Heap, src: Handle<'s, Dynamic>, dst: Handle<'s, Dynamic>) {
        let pos = self.entries.len();
        self.entries.push((src, dst));
        let epoch = heap.gc_epoch();
        if self.entries.len() > INDEX_THRESHOLD
            && self.index_epoch == epoch
            && self.index.len() + 1 == self.entries.len()
        {
            self.index.insert(src.raw().to_bits(), pos);
        }
    }

    pub fn clone_value(
        &mut self,
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        value: Handle<'_, Dynamic>,
    ) -> Result<Handle<'s, Dynamic>, CloneError> {
        let raw = value.get(heap);
        if Self::is_by_ref(heap, raw) {
            return Ok(scope.handle(raw));
        }
        let any = raw
            .as_heap_object()
            .expect("non-Smi value is a heap object");
        if let Some(existing) = self.lookup(heap, any) {
            return Ok(existing);
        }
        let with_map = any.with_map(heap);
        if let Some(src) = with_map.cast::<Object>() {
            let src = scope.handle(src);
            return self.clone_object(heap, scope, src);
        }
        if let Some(src) = with_map.cast::<FixedByteArray>() {
            let src = scope.handle(src);
            return self.clone_byte_array(heap, scope, src);
        }
        if let Some(src) = with_map.cast::<FixedArray>() {
            let len = src.len();
            let src = scope.handle(src);
            let cloned = if len == 0 {
                scope.handle(heap.known().empty_fixed_array.get(heap))
            } else {
                heap.alloc_handle(scope, HoleArrayInit { len })
            };
            self.record(heap, src.erase(), cloned.erase());
            fill_fixed_array(heap, scope, src, cloned, Some(self))?;
            return Ok(cloned.erase());
        }
        if let Some(src) = with_map.cast::<ExternalString>() {
            let src = scope.handle(src);
            return self.clone_external_string(heap, scope, src);
        }
        if let Some(src) = with_map.cast::<ContextObject>() {
            let src = scope.handle(src);
            return self.clone_context(heap, scope, src);
        }
        if let Some(src) = with_map.cast::<AccessorPair>() {
            let src = scope.handle(src);
            return self.clone_accessor_pair(heap, scope, src);
        }
        if let Some(clone_fn) = any.custom_clone_deep(heap) {
            let src = scope.handle(any);
            let cloned = unsafe { clone_fn(heap, scope, src, self) }?;
            if self.lookup(heap, src.get(heap)).is_none() {
                self.record(heap, src.erase(), cloned);
            }
            return Ok(cloned);
        }
        Err(CloneError)
    }

    fn clone_byte_array(
        &mut self,
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        src: Handle<'s, FixedByteArray>,
    ) -> Result<Handle<'s, Dynamic>, CloneError> {
        let cloned = {
            let bytes = src.get(heap);
            heap.try_alloc(FixedByteArrayInit(bytes.as_ref().as_slice()))
                .map(|r| scope.handle(r))
        };
        let cloned = match cloned {
            Some(c) => c,
            None => {
                let copy = src.get(heap).as_ref().as_slice().to_vec();
                heap.alloc_handle(scope, FixedByteArrayInit(&copy))
            }
        };
        self.record(heap, src.erase(), cloned.erase());
        Ok(cloned.erase())
    }

    fn clone_external_string(
        &mut self,
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        src: Handle<'s, ExternalString>,
    ) -> Result<Handle<'s, Dynamic>, CloneError> {
        let ext = src.get(heap);
        let cloned = match ext.encoding(heap) {
            Encoding::Latin1 => {
                let bytes = ext.bytes(heap).to_vec();
                DenseString::from_latin1(heap, scope, &bytes).erase()
            }
            Encoding::Utf16 => {
                let units = ext.units(heap).to_vec();
                DenseString::from_units(heap, scope, &units).erase()
            }
            Encoding::Utf8 => {
                let bytes = ext.bytes(heap).to_vec();
                match Utf8String::from_bytes(heap, scope, &bytes) {
                    Some(s) => s.erase(),
                    None => DenseString::from_latin1(heap, scope, &bytes).erase(),
                }
            }
        };
        self.record(heap, src.erase(), cloned);
        Ok(cloned)
    }

    fn clone_context(
        &mut self,
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        src: Handle<'s, ContextObject>,
    ) -> Result<Handle<'s, Dynamic>, CloneError> {
        if is_shared_context(heap, src.get(heap)) {
            return Ok(src.erase());
        }
        let info = scope.handle(src.get(heap).scope_info.get(heap));
        let empty = scope.handle(heap.known().empty_fixed_array.get(heap));
        let cloned = heap.alloc_handle(
            scope,
            ContextInit {
                outer: None,
                slots: empty,
                scope_info: info,
            },
        );
        self.record(heap, src.erase(), cloned.erase());

        if let Some(outer) = src.get(heap).outer.get(heap) {
            let cloned_outer = self.clone_value(heap, scope, scope.handle(outer.erase()))?;
            let outer_ctx = cloned_outer
                .get(heap)
                .cast::<ContextObject>(heap)
                .expect("cloned outer context");
            let c = cloned.get(heap);
            c.outer.set(heap, c, Some(outer_ctx));
        }

        let src_slots = src.get(heap).slots.get(heap);
        if !src_slots.is_empty() {
            let cloned_slots =
                clone_fixed_array_slots(heap, scope, scope.handle(src_slots), Some(self))?;
            let c = cloned.get(heap);
            c.slots.set(heap, c, cloned_slots.get(heap));
        }

        if let Some(ext) = src.get(heap).extension.get(heap) {
            let cloned_ext = self.clone_value(heap, scope, scope.handle(ext.erase()))?;
            let ext_obj = cloned_ext
                .get(heap)
                .cast::<Object>(heap)
                .expect("cloned context extension");
            let c = cloned.get(heap);
            c.extension.set(heap, c, Some(ext_obj));
        }

        Ok(cloned.erase())
    }

    fn clone_accessor_pair(
        &mut self,
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        src: Handle<'s, AccessorPair>,
    ) -> Result<Handle<'s, Dynamic>, CloneError> {
        let undef = scope.handle(heap.known().undefined.get(heap).erase());
        let cloned = heap.alloc_handle(
            scope,
            AccessorPairInit {
                get: undef,
                set: undef,
            },
        );
        self.record(heap, src.erase(), cloned.erase());

        let get = scope.handle(src.get(heap).get.get(heap));
        let cloned_get = self.clone_value(heap, scope, get)?;
        let p = cloned.get(heap);
        p.get.set(heap, p, cloned_get.get(heap));

        let set = scope.handle(src.get(heap).set.get(heap));
        let cloned_set = self.clone_value(heap, scope, set)?;
        let p = cloned.get(heap);
        p.set.set(heap, p, cloned_set.get(heap));

        Ok(cloned.erase())
    }

    fn clone_object(
        &mut self,
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        src: Handle<'s, Object>,
    ) -> Result<Handle<'s, Dynamic>, CloneError> {
        let map_ref = src.get(heap).map(heap);
        let kind = map_ref.kind();
        if !kind.is_plain_object_or_array() || kind.is_arguments() {
            return Err(CloneError);
        }
        let has_script_accessor = (0..map_ref.descriptor_count()).any(|i| {
            let d = map_ref.descriptor(i);
            d.flags().is_accessor() && d.value.get(heap).cast::<AccessorPair>(heap).is_some()
        });
        let map = scope.handle(map_ref);
        let length = src.get(heap).length();
        let clone = heap.alloc_handle(
            scope,
            ObjectInit {
                map,
                slots: None,
                elements: None,
                length,
            },
        );
        self.record(heap, src.erase(), clone.erase());

        if has_script_accessor {
            let mut current_map = map;
            let mut map_changed = false;
            let count = current_map.get(heap).descriptor_count();
            for i in 0..count {
                let (flags, orig_get, orig_set) = {
                    let m = current_map.get(heap);
                    let d = m.descriptor(i);
                    if !d.flags().is_accessor() {
                        continue;
                    }
                    let Some(pair) = d.value.get(heap).cast::<AccessorPair>(heap) else {
                        continue;
                    };
                    (
                        d.flags(),
                        scope.handle(pair.get.get(heap)),
                        scope.handle(pair.set.get(heap)),
                    )
                };
                let cloned_get = self.clone_value(heap, scope, orig_get)?;
                let cloned_set = self.clone_value(heap, scope, orig_set)?;
                if !cloned_get.get(heap).ptr_eq(orig_get.get(heap))
                    || !cloned_set.get(heap).ptr_eq(orig_set.get(heap))
                {
                    current_map = Transition::install(
                        heap,
                        scope,
                        current_map,
                        Edit::Replace {
                            index: i,
                            flags,
                            row: Row::Accessor {
                                get: cloned_get,
                                set: cloned_set,
                            },
                        },
                    )
                    .target;
                    map_changed = true;
                }
            }
            if map_changed {
                let c = clone.get(heap);
                c.header.set_map(heap, c, current_map.get(heap));
            }
        }

        clone_object_storage(heap, scope, src, clone, Some(self))?;
        Ok(clone.erase())
    }
}

impl Default for Cloner<'_> {
    fn default() -> Self {
        Self::new()
    }
}

fn clone_object_storage<'s>(
    heap: &mut Heap,
    scope: &'s HandleScope<'_>,
    src: Handle<'s, Object>,
    dst: Handle<'s, Object>,
    mut cloner: Option<&mut Cloner<'s>>,
) -> Result<(), CloneError> {
    if let Some(dict) = src.get(heap).property_dictionary(heap) {
        let cloned_dict =
            clone_name_dictionary(heap, scope, scope.handle(dict), cloner.as_deref_mut())?;
        let slots = heap.alloc_handle(scope, HoleArrayInit { len: 1 });
        slots.get(heap).set(heap, 0, cloned_dict.get(heap).erase());
        let c = dst.get(heap);
        c.slots.set(heap, c, slots.get(heap));
    } else {
        let src_slots = src.get(heap).slots(heap);
        if !src_slots.is_empty() {
            let cloned_slots = clone_fixed_array_slots(
                heap,
                scope,
                scope.handle(src_slots),
                cloner.as_deref_mut(),
            )?;
            let c = dst.get(heap);
            c.slots.set(heap, c, cloned_slots.get(heap));
        }
    }

    if src.get(heap).map(heap).kind().is_dictionary_elements() {
        if let Some(dict) = src.get(heap).element_dictionary(heap) {
            let cloned_dict =
                clone_number_dictionary(heap, scope, scope.handle(dict), cloner.as_deref_mut())?;
            let c = dst.get(heap);
            c.elements.set(heap, c, cloned_dict.get(heap).erase());
        }
    } else if let Some(elements) = src.get(heap).elements_array(heap)
        && !elements.is_empty()
    {
        let cloned_elems = clone_fixed_array_slots(heap, scope, scope.handle(elements), cloner)?;
        let c = dst.get(heap);
        c.elements.set(heap, c, cloned_elems.get(heap).erase());
    }
    Ok(())
}

fn fill_fixed_array<'s>(
    heap: &mut Heap,
    scope: &'s HandleScope<'_>,
    src: Handle<'s, FixedArray>,
    dst: Handle<'s, FixedArray>,
    mut cloner: Option<&mut Cloner<'s>>,
) -> Result<(), CloneError> {
    let len = src.get(heap).len();
    for i in 0..len {
        let elem = src.get(heap).at(heap, i);
        let value = match cloner.as_deref_mut() {
            Some(c) if !Cloner::is_by_ref(heap, elem) => {
                c.clone_value(heap, scope, scope.handle(elem))?.get(heap)
            }
            _ => elem,
        };
        dst.get(heap).set(heap, i, value);
    }
    Ok(())
}

fn clone_fixed_array_slots<'s>(
    heap: &mut Heap,
    scope: &'s HandleScope<'_>,
    src: Handle<'s, FixedArray>,
    cloner: Option<&mut Cloner<'s>>,
) -> Result<Handle<'s, FixedArray>, CloneError> {
    let len = src.get(heap).len();
    if len == 0 {
        return Ok(scope.handle(heap.known().empty_fixed_array.get(heap)));
    }
    let cloned = heap.alloc_handle(scope, HoleArrayInit { len });
    fill_fixed_array(heap, scope, src, cloned, cloner)?;
    Ok(cloned)
}

fn clone_name_dictionary<'s>(
    heap: &mut Heap,
    scope: &'s HandleScope<'_>,
    src: Handle<'s, NameDictionary>,
    mut cloner: Option<&mut Cloner<'s>>,
) -> Result<Handle<'s, NameDictionary>, CloneError> {
    let capacity = src.get(heap).capacity();
    let cloned = heap.alloc_handle(scope, NameDictionaryInit { capacity });
    {
        let target = cloned.get(heap);
        let source = src.get(heap);
        target.nof.set_smi(Smi::new(source.nof() as i64));
        target.nod.set_smi(Smi::new(source.nod() as i64));
        target
            .next_order
            .set_smi(source.next_order.to_smi_unchecked());
    }
    for entry in 0..capacity {
        let source = src.get(heap);
        let key = source.key_slot(entry).get(heap);
        let details = source.details_slot(entry).get(heap);
        let order = source.order_slot(entry).get(heap);
        let val = source.value_at(heap, entry);
        let has_key = source.key_at(heap, entry).is_some();

        let target = cloned.get(heap);
        target.key_slot(entry).set(heap, target, key);
        target.details_slot(entry).set(heap, target, details);
        target.order_slot(entry).set(heap, target, order);

        let cloned_val = match cloner.as_deref_mut() {
            Some(c) if has_key && !Cloner::is_by_ref(heap, val) => {
                c.clone_value(heap, scope, scope.handle(val))?.get(heap)
            }
            _ => val,
        };
        let target = cloned.get(heap);
        target.value_slot(entry).set(heap, target, cloned_val);
    }
    Ok(cloned)
}

fn clone_number_dictionary<'s>(
    heap: &mut Heap,
    scope: &'s HandleScope<'_>,
    src: Handle<'s, NumberDictionary>,
    mut cloner: Option<&mut Cloner<'s>>,
) -> Result<Handle<'s, NumberDictionary>, CloneError> {
    let capacity = src.get(heap).capacity();
    let cloned = heap.alloc_handle(scope, NumberDictionaryInit { capacity });
    {
        let target = cloned.get(heap);
        let source = src.get(heap);
        target.nof.set_smi(Smi::new(source.nof() as i64));
        target.nod.set_smi(Smi::new(source.nod() as i64));
        target.flags.set_smi(source.flags.to_smi_unchecked());
    }
    for entry in 0..capacity {
        let source = src.get(heap);
        let key = source.key_slot(entry).get(heap);
        let details = source.details_slot(entry).get(heap);
        let val = source.value_at(heap, entry);
        let has_key = source.key_at(heap, entry).is_some();

        let target = cloned.get(heap);
        target.key_slot(entry).set(heap, target, key);
        target.details_slot(entry).set(heap, target, details);

        let cloned_val = match cloner.as_deref_mut() {
            Some(c) if has_key && !Cloner::is_by_ref(heap, val) => {
                c.clone_value(heap, scope, scope.handle(val))?.get(heap)
            }
            _ => val,
        };
        let target = cloned.get(heap);
        target.value_slot(entry).set(heap, target, cloned_val);
    }
    Ok(cloned)
}

/// Visits every own data property, element, or tuple slot of `any`.
/// Returns `false` if `any` has a script accessor (which prevents `BY_REF`).
fn for_each_own_child<'h>(
    heap: &'h Heap,
    any: HeapRef<'h, HeapObject>,
    mut f: impl FnMut(Value<'h>),
) -> bool {
    let with_map = any.with_map(heap);
    if let Some(tuple) = with_map.cast::<Tuple>() {
        for i in 0..tuple.len() {
            f(tuple.at(heap, i));
        }
        return true;
    }
    let Some(obj) = with_map.cast::<Object>() else {
        return false;
    };
    let map = obj.map(heap);
    let mut pure_data = true;
    if let Some(dict) = obj.property_dictionary(heap) {
        dict.for_each_entry(heap, |_, val, details, _| {
            if details.is_accessor() {
                pure_data = false;
            } else {
                f(val);
            }
        });
    } else {
        let slots = obj.slots(heap);
        for d in map.descriptors() {
            if d.flags().is_accessor() {
                if d.value.get(heap).cast::<AccessorPair>(heap).is_some() {
                    pure_data = false;
                }
            } else {
                f(slots.at(heap, d.offset()));
            }
        }
    }
    if let Some(dict) = obj.element_dictionary(heap) {
        dict.for_each_entry(heap, |_, val, details| {
            if details.is_accessor() {
                pure_data = false;
            } else {
                f(val);
            }
        });
    } else if let Some(elements) = obj.elements_array(heap) {
        let hole = heap.known().the_hole.get(heap);
        let bound = obj.max_element_index(heap).min(elements.len());
        for i in 0..bound {
            let elem = elements.at(heap, i);
            if elem != hole {
                f(elem);
            }
        }
    }
    pure_data
}

fn is_shared_context(heap: &Heap, ctx: HeapRef<'_, ContextObject>) -> bool {
    if ctx.ptr_eq(heap.known().empty_context.get(heap)) {
        return true;
    }
    let info = ctx.scope_info.get(heap);
    info.is_script_context() || info.is_repl_context() || info.is_module_context()
}

fn is_freezable_object(heap: &Heap, obj: HeapRef<'_, Object>, kind: MapKind) -> bool {
    if !kind.is_plain_object_or_array() {
        return false;
    }
    let internal = kind.intersection(MapKind::INTERNAL_SLOTS);
    if internal == MapKind::NONE {
        return true;
    }
    if internal != MapKind::CALLABLE {
        return false;
    }
    let Some(info) = obj.as_ref().callable_info(heap) else {
        return false;
    };
    if info.as_ref().native_index(heap).is_some() {
        return true;
    }
    obj.slots(heap)
        .at(heap, 1)
        .cast::<ContextObject>(heap)
        .is_some_and(|ctx| is_shared_context(heap, ctx))
}

fn collect_freezable<'s>(
    heap: &Heap,
    scope: &'s HandleScope<'_>,
    root: Value<'_>,
) -> (Vec<Handle<'s, HeapObject>>, bool) {
    let mut nodes: Vec<Handle<'s, HeapObject>> = Vec::new();
    let mut seen: HashSet<Word> = HashSet::new();
    let mut stack: Vec<Value<'_>> = vec![root];
    let mut all_by_ref = true;

    while let Some(value) = stack.pop() {
        let Some(any) = value.as_heap_object() else {
            continue;
        };
        if !seen.insert(any.raw().to_bits()) {
            continue;
        }
        let with_map = any.with_map(heap);
        if with_map.cast::<Tuple>().is_some() {
            if with_map.map().kind().is_by_ref() {
                continue;
            }
            nodes.push(scope.handle(any));
            for_each_own_child(heap, any, |v| stack.push(v));
            continue;
        }
        if let Some(obj) = with_map.cast::<Object>() {
            let kind = obj.map(heap).kind();
            if kind.is_frozen() || !is_freezable_object(heap, obj, kind) {
                all_by_ref &= kind.is_by_ref();
                continue;
            }
            nodes.push(scope.handle(any));
            all_by_ref &= for_each_own_child(heap, any, |v| stack.push(v));
            continue;
        }
        all_by_ref &= Cloner::is_by_ref(heap, value);
    }

    (nodes, all_by_ref)
}

fn freeze_node(
    heap: &mut Heap,
    scope: &HandleScope<'_>,
    node: Handle<'_, HeapObject>,
    by_ref: bool,
) {
    if let Some(tuple) = node.get(heap).cast::<Tuple>(heap) {
        if by_ref && !node.get(heap).map(heap).kind().is_by_ref() {
            let shared_map = heap.known().tuple_shared_map.get(heap);
            tuple.header.set_map(heap, tuple, shared_map);
        }
        return;
    }
    let Some(obj) = scope.cast::<Object>(heap, node.get(heap).erase()) else {
        return;
    };
    {
        let raw = obj.get(heap);
        if raw.map(heap).kind().is_frozen() {
            return;
        }
        if let Some(dict) = raw.property_dictionary(heap) {
            dict.freeze_entries(heap);
        }
        if let Some(dict) = raw.element_dictionary(heap) {
            dict.freeze_entries(heap);
        }
    }
    let old_map = scope.handle(obj.get(heap).map(heap));
    let target = Transition::install(heap, scope, old_map, Edit::Freeze { by_ref }).target;
    let raw = obj.get(heap);
    Prototype::invalidate(heap, old_map.get(heap), MapKind::NONE);
    raw.header.set_map(heap, raw, target.get(heap));
}
