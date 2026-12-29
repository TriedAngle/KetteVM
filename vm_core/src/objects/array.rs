use crate::{
    AccessorPair, AccessorPairInit, Alloc, Args, Convert, Dynamic, ElementsKind, Float, GcInit,
    GcObject, GcSlot, GcType, GetRequest, Handle, HandleScope, HandleSlice, Header, Heap,
    HeapObject, HeapRef, InlineArray, Map, MapKind, MaybeWeak, MaybeWeakVal, NumberDictionary,
    NumberDictionaryInit, Object, ObjectInit, PropertyDescriptor, Prototype, ProxyObject, Realm,
    RefMode, RefTypes, Result, SlotFlags, Smi, StringRef, StrongPayload, ThreadState, VM, Value,
    VmError, bail, gc_object,
};
use core::{alloc::Layout, marker::PhantomData};

pub struct Array;

impl Array {
    /// Largest `Array(n)` length whose hole backing store is preallocated eagerly.
    pub const MAX_PREALLOCATE: usize = 32 * 1024;

    /// Parses the single numeric length argument of `Array(n)` / `Array.shared(n)`.
    pub fn parse_length_arg(
        heap: &mut Heap,
        state: &ThreadState,
        args: Args,
    ) -> Result<Option<usize>> {
        if args.len() != 1 {
            return Ok(None);
        }
        let value = args.get(heap, 0);
        let number = if let Some(smi) = Smi::decode(value.raw()) {
            Some(smi.value() as f64)
        } else {
            value.cast::<Float>(heap).map(|f| f.value)
        };
        match number {
            Some(n) => {
                let len = Convert::number_to_uint32(n);
                if len as f64 != n {
                    bail!(heap, state, VmError::IndexOutOfBounds);
                }
                Ok(Some(len as usize))
            }
            None => Ok(None),
        }
    }

    pub fn from_values_with_map<'h>(
        heap: &'h mut Heap,
        scope: &HandleScope<'_>,
        map: Handle<'_, Map>,
        values: HandleSlice<'_>,
    ) -> HeapRef<'h, Object> {
        let mut init = ObjectInit::new(map);
        if !values.is_empty() {
            let elements = heap.alloc_handle(scope, FixedArrayInit::new(values));
            init = init.with_elements(elements, values.len());
        }
        heap.alloc(init)
    }

    pub fn from_values_in_realm<'h>(
        heap: &'h mut Heap,
        scope: &HandleScope<'_>,
        realm: Option<&Realm>,
        values: HandleSlice<'_>,
    ) -> HeapRef<'h, Object> {
        let map = realm
            .expect("array allocation requires an active realm")
            .array_map
            .get_handle(heap, scope);
        Self::from_values_with_map(heap, scope, map, values)
    }
}

#[gc_object(layout = Self::layout_for(self.len()))]
pub struct FixedArray<T: GcType = Dynamic> {
    pub header: Header,
    pub values: InlineArray<GcSlot<T>>,
}

impl<T: GcType> FixedArray<T> {
    #[inline(always)]
    pub fn layout_for(len: usize) -> Layout {
        InlineArray::<GcSlot<T>>::layout_for::<Self>(len)
    }

    #[inline(always)]
    pub fn len(&self) -> usize {
        self.values.len()
    }

    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    #[inline(always)]
    pub fn data_ptr(&self) -> *mut GcSlot<T> {
        self.values.as_mut_ptr()
    }

    #[inline(always)]
    pub fn as_slice(&self) -> &[GcSlot<T>] {
        self.values.as_slice()
    }

    #[inline(always)]
    pub fn element_slot(&self, i: usize) -> &GcSlot<T> {
        self.values.at(i)
    }

    #[inline(always)]
    pub fn at<'a>(&self, heap: &'a Heap, i: usize) -> T::Anchored<'a> {
        self.element_slot(i).get(heap)
    }

    #[inline(always)]
    pub fn set(&self, heap: &Heap, i: usize, v: T::Anchored<'_>) {
        self.element_slot(i).set(heap, self, v);
    }
}

pub struct FixedArrayInit<M: RefTypes> {
    pub values: M::Slice,
}

impl<M: RefTypes> FixedArrayInit<M> {
    #[inline(always)]
    pub fn new(values: M::Slice) -> Self {
        Self { values }
    }
}

impl<M: RefTypes> GcInit<M> for FixedArrayInit<M> {
    type Target = FixedArray<Dynamic>;

    #[inline(always)]
    fn layout(&self) -> Layout {
        FixedArray::<Dynamic>::layout_for(M::slice_len(self.values))
    }

    #[inline(always)]
    fn init<'h, const YOUNG: bool>(self, dst: &mut Alloc<'_, FixedArray<Dynamic>>, heap: &'h Heap)
    where
        M: RefMode<'h>,
    {
        dst.header.map.init_value(heap.known().array_map.get(heap));
        let len = M::slice_len(self.values);
        dst.init_inline_slots::<YOUNG, _, _>(
            heap,
            |o| &mut o.values,
            Smi::new(len as i64),
            |i| M::slice_at(self.values, heap, i),
        );
    }
}

pub struct TypedArrayInit<'a, M: RefTypes, T: GcObject> {
    pub values: &'a [M::Ref<T>],
}

impl<'a, M: RefTypes, T: GcObject> TypedArrayInit<'a, M, T> {
    #[inline(always)]
    pub fn new(values: &'a [M::Ref<T>]) -> Self {
        Self { values }
    }
}

impl<M: RefTypes, T: GcObject> GcInit<M> for TypedArrayInit<'_, M, T> {
    type Target = FixedArray<T>;

    #[inline(always)]
    fn layout(&self) -> Layout {
        FixedArray::<T>::layout_for(self.values.len())
    }

    #[inline(always)]
    fn init<'h, const YOUNG: bool>(self, dst: &mut Alloc<'_, FixedArray<T>>, heap: &'h Heap)
    where
        M: RefMode<'h>,
    {
        dst.header.map.init_value(heap.known().array_map.get(heap));
        dst.init_inline_slots::<YOUNG, _, _>(
            heap,
            |o| &mut o.values,
            Smi::new(self.values.len() as i64),
            |i| M::get(self.values[i], heap),
        );
    }
}

pub struct HoleArrayInit {
    pub len: usize,
}

impl<M> GcInit<M> for HoleArrayInit {
    type Target = FixedArray<Dynamic>;

    #[inline(always)]
    fn layout(&self) -> Layout {
        FixedArray::<Dynamic>::layout_for(self.len)
    }

    #[inline(always)]
    fn init<'h, const YOUNG: bool>(self, dst: &mut Alloc<'_, FixedArray<Dynamic>>, heap: &'h Heap)
    where
        M: RefMode<'h>,
    {
        dst.header.map.init_value(heap.known().array_map.get(heap));
        let fill = heap.known().the_hole.get(heap).erase();
        dst.init_inline_fill::<YOUNG, _>(heap, |o| &mut o.values, self.len, fill);
    }
}

#[gc_object(layout = Self::layout_for(self.len()))]
pub struct WeakFixedArray<T: StrongPayload = Dynamic> {
    pub header: Header,
    pub values: InlineArray<GcSlot<MaybeWeak<T>>>,
}

// Safety: length is immutable after init and every element slot is atomic.
unsafe impl<T: StrongPayload> Send for WeakFixedArray<T> {}
unsafe impl<T: StrongPayload> Sync for WeakFixedArray<T> {}

impl<T: StrongPayload> WeakFixedArray<T> {
    #[inline(always)]
    pub fn layout_for(len: usize) -> Layout {
        InlineArray::<GcSlot<MaybeWeak<T>>>::layout_for::<Self>(len)
    }

    #[inline(always)]
    pub fn len(&self) -> usize {
        self.values.len()
    }

    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    #[inline(always)]
    pub fn data_ptr(&self) -> *mut GcSlot<MaybeWeak<T>> {
        self.values.as_mut_ptr()
    }

    #[inline(always)]
    pub fn as_slice(&self) -> &[GcSlot<MaybeWeak<T>>] {
        self.values.as_slice()
    }

    #[inline(always)]
    pub fn element_slot(&self, i: usize) -> &GcSlot<MaybeWeak<T>> {
        self.values.at(i)
    }

    #[inline(always)]
    pub fn get<'a>(&self, heap: &'a Heap, i: usize) -> MaybeWeakVal<'a, T> {
        self.element_slot(i).get(heap)
    }

    #[inline]
    pub fn set(&self, heap: &Heap, i: usize, v: MaybeWeakVal<'_, T>) {
        self.element_slot(i).set(heap, self, v);
    }
}

pub struct HoleWeakArrayInit {
    pub len: usize,
}

impl<M> GcInit<M> for HoleWeakArrayInit {
    type Target = WeakFixedArray<Dynamic>;

    fn layout(&self) -> Layout {
        WeakFixedArray::<Dynamic>::layout_for(self.len)
    }

    fn init<'h, const YOUNG: bool>(
        self,
        dst: &mut Alloc<'_, WeakFixedArray<Dynamic>>,
        heap: &'h Heap,
    ) where
        M: RefMode<'h>,
    {
        dst.header
            .map
            .init_value(heap.known().weak_array_map.get(heap));
        let fill = heap.known().the_hole.get(heap).erase().as_maybe_weak();
        dst.init_inline_fill::<YOUNG, _>(heap, |o| &mut o.values, self.len, fill);
    }
}

pub struct ClearedWeakArrayInit<T: StrongPayload = Dynamic> {
    pub len: usize,
    _marker: PhantomData<fn() -> T>,
}

impl<T: StrongPayload> ClearedWeakArrayInit<T> {
    #[inline(always)]
    pub fn new(len: usize) -> Self {
        Self {
            len,
            _marker: PhantomData,
        }
    }
}

impl<M, T: StrongPayload> GcInit<M> for ClearedWeakArrayInit<T> {
    type Target = WeakFixedArray<T>;

    fn layout(&self) -> Layout {
        WeakFixedArray::<T>::layout_for(self.len)
    }

    fn init<'h, const YOUNG: bool>(self, dst: &mut Alloc<'_, WeakFixedArray<T>>, heap: &'h Heap)
    where
        M: RefMode<'h>,
    {
        dst.header
            .map
            .init_value(heap.known().weak_array_map.get(heap));
        dst.init_inline_fill::<YOUNG, _>(heap, |o| &mut o.values, self.len, MaybeWeakVal::CLEARED);
    }
}

impl HeapObject {
    #[inline(always)]
    pub fn element_value_array<'h>(&self, heap: &'h Heap, i: usize) -> Option<Value<'h>> {
        let kind = self.map(heap).kind();
        if !kind.is_array() || !kind.is_dense_elements() {
            return None;
        }
        // Safety: `MapKind::ARRAY` is exclusively used by `Object`.
        let obj = unsafe { &*(self as *const HeapObject as *const Object) };
        if i >= obj.length() {
            return None;
        }
        let elements = obj.dense_elements_unchecked(heap);
        if i >= elements.len() {
            return None;
        }
        let v = elements.at(heap, i);
        if kind.is_holey() && v == heap.known().the_hole.get_value(heap) {
            return None;
        }
        Some(v)
    }
}

impl<'h> Value<'h> {
    #[inline(always)]
    pub fn store_array_element_in_place(self, heap: &Heap, i: usize, value: Value<'_>) -> bool {
        let Some(any) = self.as_heap_object() else {
            return false;
        };
        let kind = any.map(heap).kind();
        if !kind.is_array() || !kind.is_dense_elements() || kind.is_frozen() {
            return false;
        }
        // Safety: `MapKind::ARRAY` is exclusively used by `Object`.
        let obj = unsafe { any.cast_unchecked::<Object>() };
        if i >= obj.length() {
            return false;
        }
        let elements = obj.dense_elements_unchecked(heap);
        if i >= elements.len() {
            return false;
        }
        if kind.is_holey() && elements.at(heap, i) == heap.known().the_hole.get_value(heap) {
            return false;
        }
        elements.set(heap, i, value);
        Prototype::element_mutated_kind(heap, obj, kind);
        true
    }
}

impl Object {
    #[inline(always)]
    pub fn is_array_exotic(&self, heap: &Heap) -> bool {
        self.map(heap).kind().is_array()
    }

    #[inline(always)]
    pub fn elements<'h>(&self, heap: &'h Heap) -> Value<'h> {
        self.elements.get(heap)
    }

    #[inline(always)]
    pub fn length(&self) -> usize {
        self.length.to_smi_unchecked().value() as usize
    }

    #[inline(always)]
    fn dense_elements_unchecked<'h>(&self, heap: &'h Heap) -> HeapRef<'h, FixedArray> {
        let raw = self.elements.get(heap);
        debug_assert!(raw.cast::<FixedArray>(heap).is_some());
        unsafe {
            raw.as_heap_object()
                .unwrap_unchecked()
                .cast_unchecked::<FixedArray>()
        }
    }

    #[inline(always)]
    pub fn elements_array_with_kind<'h>(
        &self,
        heap: &'h Heap,
        kind: MapKind,
    ) -> Option<HeapRef<'h, FixedArray>> {
        if !kind.is_receiver() || !kind.is_dense_elements() {
            return None;
        }
        Some(self.dense_elements_unchecked(heap))
    }

    #[inline(always)]
    pub fn elements_array<'h>(&self, heap: &'h Heap) -> Option<HeapRef<'h, FixedArray>> {
        self.elements_array_with_kind(heap, self.map(heap).kind())
    }

    #[inline(always)]
    pub fn element_dictionary<'h>(&self, heap: &'h Heap) -> Option<HeapRef<'h, NumberDictionary>> {
        let kind = self.map(heap).kind();
        if !kind.is_receiver() || !kind.is_dictionary_elements() {
            return None;
        }
        let raw = self.elements.get(heap);
        Some(unsafe {
            raw.as_heap_object()
                .unwrap_unchecked()
                .cast_unchecked::<NumberDictionary>()
        })
    }

    pub fn promote_holey(heap: &mut Heap, scope: &HandleScope<'_>, receiver: &Handle<'_, Object>) {
        let obj = receiver.get(heap);
        if obj.map(heap).kind().elements() != ElementsKind::Packed {
            return;
        }
        Self::promote_elements(heap, scope, *receiver, ElementsKind::Holey);
    }

    #[inline(always)]
    pub fn max_element_index(&self, heap: &Heap) -> usize {
        if self.is_array_exotic(heap) {
            return self.length();
        }
        let kind = self.map(heap).kind();
        if kind.is_dictionary_elements() {
            self.element_dictionary(heap)
                .map_or(0, |dict| dict.capacity())
        } else {
            self.elements_array(heap)
                .map_or(0, |elements| elements.len())
        }
    }

    pub fn element_keys(&self, heap: &Heap) -> Vec<usize> {
        let mut out = Vec::new();
        if let Some(dict) = self.element_dictionary(heap) {
            dict.for_each_entry(heap, |k, _, _| out.push(k));
            out.sort_unstable();
        } else if let Some(elements) = self.elements_array(heap) {
            let hole = heap.known().the_hole.get(heap);
            let bound = self.max_element_index(heap).min(elements.len());
            for i in 0..bound {
                if elements.at(heap, i) != hole {
                    out.push(i);
                }
            }
        }
        out
    }

    #[inline]
    pub fn element_value_array<'h>(&self, heap: &'h Heap, i: usize) -> Option<Value<'h>> {
        let kind = self.map(heap).kind();
        if !kind.is_array() || i >= self.length() {
            return None;
        }
        let elements = self.elements_array_with_kind(heap, kind)?;
        if i >= elements.len() {
            return None;
        }
        let v = elements.at(heap, i);
        if kind.is_holey() && v == heap.known().the_hole.get_value(heap) {
            return None;
        }
        Some(v)
    }

    #[inline(always)]
    pub fn element_value_dense<'h>(&self, heap: &'h Heap, i: usize) -> Option<Value<'h>> {
        let kind = self.map(heap).kind();
        let elements = self.elements_array_with_kind(heap, kind)?;
        if kind.is_holey() {
            if i >= elements.len() {
                return None;
            }
            let v = elements.at(heap, i);
            if v == heap.known().the_hole.get(heap) {
                return None;
            }
            Some(v)
        } else {
            if kind.is_array() {
                if i >= self.length() {
                    return None;
                }
            } else if i >= elements.len() {
                return None;
            }
            Some(elements.at(heap, i))
        }
    }

    #[inline(always)]
    pub fn element_value<'h>(&self, heap: &'h Heap, i: usize) -> Option<Value<'h>> {
        if let Some(v) = self.element_value_dense(heap, i) {
            return Some(v);
        }
        if self.is_array_exotic(heap) && i >= self.length() {
            return None;
        }
        let dict = self.element_dictionary(heap)?;
        let entry = dict.find(heap, i)?;
        if dict.is_accessor_at(heap, entry) {
            return None;
        }
        Some(dict.value_at(heap, entry))
    }

    pub fn store_array_element(
        heap: &mut Heap,
        scope: &HandleScope<'_>,
        receiver: &Handle<'_, Object>,
        i: usize,
        value: &Handle<'_, Dynamic>,
    ) {
        let new_len = i.checked_add(1).expect("element index fits usize");

        let (grows, logical_len, capacity, dictionary, is_array) = {
            let obj = receiver.get(heap);
            let dictionary = obj.element_dictionary(heap).is_some();
            let capacity = obj.elements_array(heap).map(|e| e.len()).unwrap_or(0);
            let is_array = obj.is_array_exotic(heap);
            let logical = if is_array { obj.length() } else { capacity };
            (i >= capacity, logical, capacity, dictionary, is_array)
        };

        if dictionary {
            Self::store_dictionary_element(heap, scope, receiver, i, value);
            return;
        }

        if i > logical_len {
            Self::promote_holey(heap, scope, receiver);
        }

        if grows {
            Self::grow_elements(
                heap,
                scope,
                receiver,
                i,
                value,
                new_len,
                logical_len,
                is_array,
            );
            if !is_array {
                Self::promote_holey(heap, scope, receiver);
            }
        } else {
            if !is_array && new_len < capacity {
                Self::promote_holey(heap, scope, receiver);
            }
            let obj = receiver.get(heap);
            let elements = obj
                .elements_array(heap)
                .expect("dense elements have a backing array");
            elements.set(heap, i, value.get(heap));
            if is_array && i >= obj.length() {
                obj.length.set_smi(Smi::new(new_len as i64));
            }
            Prototype::element_mutated(heap, obj);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn grow_elements(
        heap: &mut Heap,
        scope: &HandleScope<'_>,
        receiver: &Handle<'_, Object>,
        i: usize,
        value: &Handle<'_, Dynamic>,
        new_len: usize,
        logical_len: usize,
        is_array: bool,
    ) {
        let obj = receiver.get(heap);
        let elements = obj
            .elements_array(heap)
            .expect("dense elements have a backing array");
        let (normalize, capacity) = {
            let new_capacity = (new_len + (new_len >> 1) + 16).max(elements.len());
            if i - elements.len() >= 1024 {
                (true, new_capacity)
            } else if new_capacity > 1000 {
                let mut used = 0usize;
                for k in 0..elements.len() {
                    if elements.at(heap, k) != heap.known().the_hole.get(heap) {
                        used += 1;
                    }
                }
                let dict_words =
                    NumberDictionary::compute_capacity(used) * NumberDictionary::ENTRY_SIZE;
                (3 * dict_words <= new_capacity, new_capacity)
            } else {
                (false, new_capacity)
            }
        };
        if normalize {
            Self::normalize_elements(heap, scope, receiver);
            Self::store_dictionary_element(heap, scope, receiver, i, value);
            return;
        }
        let keep = logical_len.min(
            receiver
                .get(heap)
                .elements_array(heap)
                .map(|e| e.len())
                .unwrap_or(0),
        );
        let elements = heap.alloc_handle(scope, HoleArrayInit { len: capacity });
        {
            let obj = receiver.get(heap);
            let old = obj
                .elements_array(heap)
                .expect("dense elements have a backing array");
            let new = elements.get(heap);
            for k in 0..keep {
                new.set(heap, k, old.at(heap, k));
            }
            new.set(heap, i, value.get(heap));
        }
        let obj = receiver.get(heap);
        obj.elements.set(heap, obj, elements.get(heap).erase());
        if is_array && new_len > logical_len {
            obj.length.set_smi(Smi::new(new_len as i64));
        }
        Prototype::element_mutated(heap, obj);
    }

    fn store_dictionary_element(
        heap: &mut Heap,
        scope: &HandleScope<'_>,
        receiver: &Handle<'_, Object>,
        i: usize,
        value: &Handle<'_, Dynamic>,
    ) {
        let new_len = i.checked_add(1).expect("element index fits usize");
        let (dict, length, is_array) = {
            let obj = receiver.get(heap);
            let dict = obj
                .element_dictionary(heap)
                .expect("dictionary elements have a dictionary");
            let is_array = obj.is_array_exotic(heap);
            (scope.handle(dict), obj.length(), is_array)
        };
        let existing = dict
            .get(heap)
            .find(heap, i)
            .map(|entry| (entry, dict.get(heap).details_at(heap, entry)));
        if let Some((entry, details)) = existing {
            if details.is_accessor() || !details.is_writable() {
                return;
            }
            dict.get(heap)
                .set_entry(heap, entry, value.get(heap), details);
        } else {
            let cap_words = dict.get(heap).capacity() * NumberDictionary::ENTRY_SIZE;
            let needed = if is_array {
                new_len.max(length)
            } else {
                new_len.max(dict.get(heap).max_number_key() + 1)
            };
            if dict.get(heap).can_densify() && needed <= cap_words * 2 && needed < (1 << 26) {
                Self::densify_elements(heap, scope, receiver, needed);
                Self::store_array_element(heap, scope, receiver, i, value);
                return;
            }
            let table = NumberDictionary::insert(heap, scope, &dict, i, *value, SlotFlags::DATA);
            let obj = receiver.get(heap);
            if table.get(heap) != dict.get(heap) {
                obj.elements.set(heap, obj, table.get(heap).erase());
            }
        }
        let obj = receiver.get(heap);
        if is_array && i >= length {
            obj.length.set_smi(Smi::new(new_len as i64));
        }
        Prototype::element_mutated(heap, obj);
    }

    pub fn element_own_descriptor<'s>(
        heap: &Heap,
        scope: &'s HandleScope<'_>,
        receiver: HeapRef<'_, Object>,
        i: usize,
    ) -> Option<PropertyDescriptor<'s>> {
        if let Some(v) = receiver.element_value_dense(heap, i) {
            let frozen = receiver.map(heap).kind().is_frozen();
            return Some(PropertyDescriptor::Data {
                value: scope.handle(v),
                writable: !frozen,
                enumerable: true,
                configurable: !frozen,
            });
        }
        let dict = receiver.element_dictionary(heap)?;
        let entry = dict.find(heap, i)?;
        let details = dict.details_at(heap, entry);
        if details.is_accessor() {
            let pair = dict
                .value_at(heap, entry)
                .cast::<AccessorPair>(heap)
                .expect("accessor dictionary entry holds a pair");
            return Some(PropertyDescriptor::Accessor {
                get: scope.handle(pair.get.get(heap)),
                set: scope.handle(pair.set.get(heap)),
                enumerable: details.is_enumerable(),
                configurable: details.is_configurable(),
            });
        }
        Some(PropertyDescriptor::Data {
            value: scope.handle(dict.value_at(heap, entry)),
            writable: details.is_writable(),
            enumerable: details.is_enumerable(),
            configurable: details.is_configurable(),
        })
    }

    pub fn define_element(
        heap: &mut Heap,
        scope: &HandleScope<'_>,
        receiver: Handle<Object>,
        i: usize,
        desc: PropertyDescriptor<'_>,
        existing: Option<&PropertyDescriptor<'_>>,
    ) -> bool {
        let is_array = receiver.get(heap).is_array_exotic(heap);
        let default_attrs = existing.is_none_or(|current| {
            matches!(
                current,
                PropertyDescriptor::Data {
                    writable: true,
                    enumerable: true,
                    configurable: true,
                    ..
                }
            )
        });
        if default_attrs
            && let PropertyDescriptor::Data {
                value,
                writable: true,
                enumerable: true,
                configurable: true,
            } = desc
        {
            Self::store_array_element(heap, scope, &receiver, i, &value);
            return true;
        }
        if receiver.get(heap).map(heap).kind().is_dense_elements() {
            Self::normalize_elements(heap, scope, &receiver);
        }
        let dict = scope.handle(
            receiver
                .get(heap)
                .element_dictionary(heap)
                .expect("dictionary elements have a dictionary"),
        );
        let details = desc.flags();
        let (value, accessor) = match desc {
            PropertyDescriptor::Data { value, .. } => (value, false),
            PropertyDescriptor::Accessor { get, set, .. } => {
                let pair = heap.alloc_handle(scope, AccessorPairInit { get, set });
                (pair.erase(), true)
            }
        };
        let table = NumberDictionary::insert(heap, scope, &dict, i, value, details);
        if accessor {
            table.get(heap).require_slow(heap);
        }
        let obj = receiver.get(heap);
        obj.elements.set(heap, obj, table.get(heap).erase());
        if is_array && i >= obj.length() {
            obj.length.set_smi(Smi::new((i + 1) as i64));
        }
        Prototype::element_mutated(heap, obj);
        true
    }

    pub fn set_array_length(
        heap: &mut Heap,
        scope: &HandleScope<'_>,
        receiver: &Handle<'_, Object>,
        new_len: usize,
    ) -> bool {
        if !receiver.get(heap).is_array_exotic(heap)
            || receiver.get(heap).map(heap).kind().is_frozen()
        {
            return false;
        }
        if new_len > 32 * 1024 * 1024 && receiver.get(heap).map(heap).kind().is_dense_elements() {
            Self::normalize_elements(heap, scope, receiver);
        }
        if let Some(dict) = receiver.get(heap).element_dictionary(heap) {
            let old_len = receiver.get(heap).length();
            if new_len < old_len {
                let mut doomed: Vec<(usize, SlotFlags)> = Vec::new();
                dict.for_each_entry(heap, |k, _, details| {
                    if k >= new_len {
                        doomed.push((k, details));
                    }
                });
                doomed.sort_unstable_by(|a, b| b.0.cmp(&a.0));
                let mut effective = new_len;
                let mut blocked = false;
                for (k, details) in doomed {
                    if !details.is_configurable() {
                        effective = k + 1;
                        blocked = true;
                        break;
                    }
                    dict.delete(heap, k);
                }
                let obj = receiver.get(heap);
                Prototype::element_mutated(heap, obj);
                obj.length.set_smi(Smi::new(effective as i64));
                return !blocked;
            }
            receiver.get(heap).length.set_smi(Smi::new(new_len as i64));
            return true;
        }

        let old_len = receiver.get(heap).length();
        if new_len < old_len {
            let hole = heap.known().the_hole.get(heap).erase();
            if let Some(elements) = receiver.get(heap).elements_array(heap) {
                for i in new_len..old_len.min(elements.len()) {
                    elements.set(heap, i, hole);
                }
            }
            Self::promote_holey(heap, scope, receiver);
            Prototype::element_mutated(heap, receiver.get(heap));
        } else if new_len > old_len {
            Self::promote_holey(heap, scope, receiver);
        }
        receiver.get(heap).length.set_smi(Smi::new(new_len as i64));
        true
    }

    pub fn normalize_elements(
        heap: &mut Heap,
        scope: &HandleScope<'_>,
        receiver: &Handle<'_, Object>,
    ) {
        let obj = receiver.get(heap);
        if obj.map(heap).kind().is_dictionary_elements() {
            return;
        }
        let mut entries: Vec<(usize, Handle<'_, Dynamic>)> = Vec::new();
        if let Some(elements) = obj.elements_array(heap) {
            for k in 0..elements.len() {
                let v = elements.at(heap, k);
                if v != heap.known().the_hole.get(heap) {
                    entries.push((k, scope.handle(v)));
                }
            }
        }
        let mut dict = heap.alloc_handle(
            scope,
            NumberDictionaryInit {
                capacity: NumberDictionary::compute_capacity(entries.len()),
            },
        );
        for (k, v) in &entries {
            dict = NumberDictionary::insert(heap, scope, &dict, *k, *v, SlotFlags::DATA);
        }
        let obj = receiver.get(heap);
        obj.elements.set(heap, obj, dict.get(heap).erase());
        Self::promote_elements(heap, scope, *receiver, ElementsKind::Dictionary);
    }

    fn densify_elements(
        heap: &mut Heap,
        scope: &HandleScope<'_>,
        receiver: &Handle<'_, Object>,
        capacity: usize,
    ) {
        let obj = receiver.get(heap);
        let map = obj.map(heap);
        if !map.kind().is_dictionary_elements() {
            return;
        }
        let mut entries: Vec<(usize, Handle<'_, Dynamic>)> = Vec::new();
        let mut highest = None;
        if let Some(dict) = obj.element_dictionary(heap) {
            dict.for_each_entry(heap, |k, v, _| {
                entries.push((k, scope.handle(v)));
                highest = Some(highest.map_or(k, |h: usize| h.max(k)));
            });
        }
        let capacity = match highest {
            Some(k) => capacity.max(k.saturating_add(1)),
            None => capacity,
        };
        let elements = heap.alloc_handle(scope, HoleArrayInit { len: capacity });
        for (k, v) in &entries {
            elements.get(heap).set(heap, *k, v.get(heap));
        }
        let obj = receiver.get(heap);
        obj.elements.set(heap, obj, elements.get(heap).erase());
        Self::promote_elements(heap, scope, *receiver, ElementsKind::Holey);
    }

    /// `IsArray ( argument )`
    /// [ES 7.2.2](https://tc39.es/ecma262/#sec-isarray)
    /// Follows proxy targets; a revoked proxy yields `None`.
    pub fn is_array(heap: &Heap, value: Value<'_>) -> Option<bool> {
        let mut value = value;
        loop {
            let Some(object) = value.as_heap_object() else {
                return Some(false);
            };
            let object = object.with_map(heap);
            if object.map().kind().is_array() {
                return Some(true);
            }
            let Some(proxy) = object.cast::<ProxyObject>() else {
                return Some(false);
            };
            let (target, handler) = proxy.parts(heap);
            if handler == heap.known().null.get(heap) {
                return None;
            }
            value = target;
        }
    }

    /// `LengthOfArrayLike ( obj )`
    /// [ES 7.3.18](https://tc39.es/ecma262/#sec-lengthofarraylike)
    /// Reads `length` and applies ToLength; arrays and strings take a fast path.
    pub fn length_of_array_like<'a>(
        vm: &'a VM,
        heap: &'a mut Heap,
        state: &'a ThreadState,
        scope: &HandleScope<'_>,
        obj: Handle<'_, Dynamic>,
    ) -> Result<u64> {
        if let Some(o) = obj.get(heap).cast::<Object>(heap)
            && o.is_array_exotic(heap)
        {
            return Ok(o.length() as u64);
        }
        if let Some(s) = StringRef::from_receiver(heap, obj.get(heap)) {
            return Ok(s.len() as u64);
        }
        // TODO: typed-array fast path once [[TypedArrayName]] exists.
        let length_key = heap.known().strings.length.get_handle(heap, scope).erase();
        let length_value = scope.handle(Self::get_property(
            vm,
            heap,
            state,
            GetRequest::new(obj, length_key),
        )?);
        let length = Self::to_numeric(vm, heap, state, length_value)?;
        Ok(length.clamp(0.0, 9_007_199_254_740_991.0) as u64)
    }

    /// `AnythingToArrayLength ( value )`
    /// [ES 10.4.2.4](https://tc39.es/ecma262/#sec-arraysetlength)
    /// ToUint32 and ToNumber applied separately, so an object value's
    /// `valueOf` runs twice; unequal results are a RangeError.
    pub fn anything_to_array_length(
        vm: &VM,
        heap: &mut Heap,
        state: &ThreadState,
        value: Handle<'_, Dynamic>,
    ) -> Result<u32> {
        let new_len = Convert::number_to_uint32(Self::to_numeric(vm, heap, state, value)?);
        let number_len = Self::to_numeric(vm, heap, state, value)?;
        if number_len != new_len as f64 {
            bail!(heap, state, VmError::InvalidArrayLength);
        }
        Ok(new_len)
    }
}
