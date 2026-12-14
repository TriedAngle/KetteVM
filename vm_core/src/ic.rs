//! Inline caches driven by `lookup`, `transition`, and `prototype`.

use crate::lookup::{
    Hit, LoadFeedback, Lookup, LookupMode, PropertyHit, PropertyKind, PropertyLocation,
    StoreFeedback,
};
use crate::prototype::{ChainGuard, Prototype};
use crate::stub_cache::StubCache;
use crate::transition::{Resolved, Slots, Transition};
use crate::{
    AccessorPair, DataHandler, DataHandlerInit, DenseString, Dynamic, FeedbackVector, FixedArray,
    Handle, HandleScope, Heap, HeapObject, HeapRef, Key, LanguageMode, Map, MapKind, MaybeWeakVal,
    Name, NativeIndex, Object, Realm, SlotName, Smi, Value, WeakFixedArray, WeakFixedArrayInit,
    WellKnown,
};

use bitflags::bitflags;

const MAX_POLYMORPHIC_ENTRIES: usize = 4;

/// A feedback vector + slot pair (`HeapRef` on probes, `Handle` on updates).
#[derive(Clone, Copy)]
pub struct Site<V> {
    pub vector: V,
    pub slot: usize,
}

macro_rules! handler_kinds {
    ($( $variant:ident = $code:literal => $name:literal ),* $(,)?) => {
        #[repr(u8)]
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum HandlerKind {
            $( $variant = $code, )*
        }

        impl HandlerKind {
            #[inline(always)]
            fn encode(self, payload: i64) -> Smi {
                Smi::new((self as i64) | (payload << 8))
            }

            #[inline(always)]
            fn decode_i64(v: i64) -> Option<(Self, i64)> {
                let kind = match v & 0xff {
                    $( $code => Self::$variant, )*
                    _ => return None,
                };
                Some((kind, v >> 8))
            }

            #[inline(always)]
            fn decode<T>(word: MaybeWeakVal<'_, T>) -> Option<(Self, i64)> {
                Self::decode_i64(word.to_i64()?)
            }
        }

        pub fn handler_kind_name(kind: i64) -> &'static str {
            match kind {
                $( $code => $name, )*
                _ => "unknown",
            }
        }
    };
}

handler_kinds! {
    Field = 0 => "field",
    Slow = 1 => "slow",
    Element = 2 => "element",
    ElementStore = 3 => "element-store",
    IndexedString = 4 => "indexed-string",
    ArrayLength = 5 => "array-length",
    Accessor = 6 => "accessor",
    Setter = 7 => "setter",
    NonExistent = 8 => "non-existent",
    Parent = 9 => "parent",
    NativeSetter = 10 => "native-setter",
    NativeGetter = 11 => "native-getter",
    IndexGet = 12 => "index-get",
    IndexSet = 13 => "index-set",
}

pub struct LoadRecord<'s> {
    pub identity: Handle<'s, Map>,
    pub name: Handle<'s, SlotName>,
    pub feedback: LoadFeedback<'s>,
    pub cache_non_existent: bool,
    pub guard_map: Option<Handle<'s, Map>>,
}

bitflags! {
    #[derive(Copy, Clone, Debug, PartialEq, Eq)]
    struct ElemFlags: i64 {
        const HOLEY = 1 << 0;
        const CLEAN = 1 << 1;
        const STORE_GROW = 1 << 2;
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum StoreKind {
    Set,
    DefineOwn,
}

#[derive(Clone, Copy)]
pub enum StoreOp<'h> {
    Named(StoreKind),
    Keyed { kind: StoreKind, name: Name<'h> },
}

pub enum LoadProbe<'h> {
    Value(Value<'h>),
    Getter(Value<'h>),
    NativeGetter(Value<'h>),
    NotFound,
    Miss,
}

pub enum StoreProbe<'h> {
    Done,
    GrowTransition {
        target: HeapRef<'h, Map>,
        offset: usize,
    },
    Setter(Value<'h>),
    NativeSetter {
        index: NativeIndex,
        info: Value<'h>,
    },
    Miss,
}

enum Handler<'s> {
    Smi(Smi),
    Data(Handle<'s, DataHandler>),
    WeakPair(Handle<'s, AccessorPair>),
    WeakMap(Handle<'s, Map>),
}

impl Handler<'_> {
    fn word<'h>(&self, heap: &'h Heap) -> MaybeWeakVal<'h, Dynamic> {
        match self {
            Self::Smi(s) => MaybeWeakVal::from(*s),
            Self::Data(dh) => dh.get(heap).erase().as_maybe_weak(),
            Self::WeakPair(pair) => pair.get(heap).erase().as_weak(),
            Self::WeakMap(map) => map.get(heap).erase().as_weak(),
        }
    }
}

pub struct InlineCache;

impl InlineCache {
    #[inline(always)]
    pub fn origin<'h>(
        heap: &'h Heap,
        receiver: Value<'h>,
        realm: Option<&'h Realm>,
    ) -> Option<(HeapRef<'h, Map>, HeapRef<'h, HeapObject>)> {
        if let Some(realm) = realm
            && let Some(kind) = receiver.primitive_kind(heap)
        {
            let identity = realm.primitive_identity_map(heap, kind);
            let origin = realm.primitive_prototype(heap, kind)?.as_heap_object()?;
            return Some((identity, origin));
        }
        if let Some(obj) = receiver.as_heap_object() {
            let map = obj.map(heap);
            let kind = map.kind();
            if kind.is_proxy() {
                return None;
            }
            if kind.is_oddball() && receiver.is_nullish(heap) {
                return Some((map, heap.known().object_prototype.get(heap).upcast()));
            }
            return Some((map, obj));
        }
        if receiver.is_smi() {
            let origin = receiver.primitive_prototype(heap)?.as_heap_object()?;
            return Some((heap.known().smi_map.get(heap), origin));
        }
        None
    }

    /// Leaf-safe load IC probe for the inline fast cases (own `Field`,
    /// `ArrayLength`, and guarded prototype `DataHandler::Field` across mono
    /// and up to 4 polymorphic entries). Never makes an out-of-line call.
    #[inline(always)]
    pub fn probe_load_fast<'h>(
        heap: &'h Heap,
        roots: &WellKnown,
        site: Site<HeapRef<'h, FeedbackVector>>,
        receiver: Value<'h>,
    ) -> Option<Value<'h>> {
        let any = receiver.as_heap_object()?;
        let map = any.map(heap);
        let handler = find_load_handler_inline(heap, roots, site, map).ok()?;
        try_load_fast_handler(heap, any, map, handler)
    }

    #[inline(always)]
    pub fn probe_load<'h>(
        heap: &'h Heap,
        site: Site<HeapRef<'h, FeedbackVector>>,
        receiver: Value<'h>,
    ) -> LoadProbe<'h> {
        let Some(any) = receiver.as_heap_object() else {
            return LoadProbe::Miss;
        };
        let map = any.map(heap);
        let handler = match find_load_handler_inline(heap, heap.known(), site, map) {
            Ok(handler) => handler,
            Err(Some(pairs)) => return probe_load_poly_tail(heap, pairs, map, any),
            Err(None) => return LoadProbe::Miss,
        };
        if let Some(value) = try_load_fast_handler(heap, any, map, handler) {
            return LoadProbe::Value(value);
        }
        apply_load_handler(heap, any, handler)
    }

    #[inline(always)]
    pub fn probe_own_field<'h>(
        heap: &'h Heap,
        site: Site<HeapRef<'h, FeedbackVector>>,
        obj: HeapRef<'h, Object>,
    ) -> Option<Value<'h>> {
        let state = site.vector.read_site(heap, site.slot);
        if !state.is_weak_ref_to(obj.map(heap)) {
            return None;
        }
        let v = site.vector.read_site(heap, site.slot + 1).to_i64()?;
        ((v & 0xff) == HandlerKind::Field as i64)
            .then(|| obj.slot(heap, (v >> 8) as usize).get(heap))
    }

    #[cold]
    #[inline(never)]
    pub fn probe_primitive<'h>(
        heap: &'h Heap,
        site: Site<HeapRef<'h, FeedbackVector>>,
        receiver: Value<'h>,
        realm: Option<&'h Realm>,
    ) -> LoadProbe<'h> {
        let Some((identity, start)) = Self::origin(heap, receiver, realm) else {
            return LoadProbe::Miss;
        };
        let Some(handler) = site.vector.probe_handler(heap, site.slot, identity) else {
            return LoadProbe::Miss;
        };
        apply_load_handler(heap, start, handler)
    }

    #[inline]
    pub fn probe_stub_load<'h>(
        heap: &'h Heap,
        receiver: Value<'h>,
        name: Name<'h>,
        realm: Option<&'h Realm>,
    ) -> LoadProbe<'h> {
        let Some((identity, start)) = Self::origin(heap, receiver, realm) else {
            return LoadProbe::Miss;
        };
        let Some(handler) = StubCache::lookup(heap, name, identity) else {
            return LoadProbe::Miss;
        };
        apply_load_handler(heap, start, handler)
    }

    pub fn record_load(
        heap: &mut Heap,
        scope: &HandleScope<'_>,
        site: Site<Handle<'_, FeedbackVector>>,
        record: LoadRecord<'_>,
    ) {
        if matches!(record.feedback, LoadFeedback::NonExistent { .. }) && !record.cache_non_existent
        {
            return;
        }
        let identity = scope.handle(record.identity.get(heap));
        let guard = record
            .guard_map
            .map_or(identity, |m| scope.handle(m.get(heap)));
        let handler = match record.feedback {
            LoadFeedback::Field {
                offset, own: true, ..
            } if record.guard_map.is_none() => {
                Handler::Smi(HandlerKind::Field.encode(offset as i64))
            }
            LoadFeedback::Field { holder, offset, .. } => guarded(
                heap,
                scope,
                &guard,
                HandlerKind::Field.encode(offset as i64),
                &[holder.erase()],
            ),
            LoadFeedback::ArrayLength => Handler::Smi(HandlerKind::ArrayLength.encode(0)),
            LoadFeedback::Accessor { pair, own: true } if record.guard_map.is_none() => {
                Handler::WeakPair(scope.handle(pair.get(heap)))
            }
            LoadFeedback::Accessor { pair, .. } => guarded(
                heap,
                scope,
                &guard,
                HandlerKind::Accessor.encode(0),
                &[pair.erase()],
            ),
            LoadFeedback::NativeGetter { info } => guarded(
                heap,
                scope,
                &guard,
                HandlerKind::NativeGetter.encode(0),
                &[scope.handle(info.get(heap))],
            ),
            LoadFeedback::Parent { holder, slot } => guarded(
                heap,
                scope,
                &guard,
                HandlerKind::Parent.encode(slot as i64),
                &[holder.erase()],
            ),
            LoadFeedback::NonExistent { own_only: true } => {
                Handler::Smi(HandlerKind::NonExistent.encode(0))
            }
            LoadFeedback::NonExistent { own_only: false } => {
                guarded(heap, scope, &guard, HandlerKind::NonExistent.encode(0), &[])
            }
            LoadFeedback::Slow => Handler::Smi(HandlerKind::Slow.encode(0)),
        };
        let word = handler.word(heap);
        if word.is_ptr() || !HandlerKind::decode(word).is_some_and(|(k, _)| k == HandlerKind::Slow)
        {
            StubCache::record(heap, record.name.get(heap), identity.get(heap), word);
        }
        update_site(heap, scope, site, &identity, &handler);
    }

    #[inline(always)]
    pub fn probe_store_fast<'h>(
        heap: &'h Heap,
        site: Site<HeapRef<'h, FeedbackVector>>,
        receiver: Value<'h>,
        value: Value<'h>,
    ) -> bool {
        let Some(any) = receiver.as_heap_object() else {
            return false;
        };
        let map = any.map(heap);
        let state = site.vector.read_site(heap, site.slot);
        let handler = if state.is_weak_ref_to(map) {
            site.vector.read_site(heap, site.slot + 1)
        } else if state.is_weak_ptr() {
            return false;
        } else {
            let Some(pairs) = state
                .as_strong()
                .and_then(|s| s.get_as::<WeakFixedArray>(heap))
            else {
                return false;
            };
            let len = pairs.len();
            if len >= 2 && pairs.get(heap, 0).is_weak_ref_to(map) {
                pairs.get(heap, 1)
            } else if len >= 4 && pairs.get(heap, 2).is_weak_ref_to(map) {
                pairs.get(heap, 3)
            } else if len > 4 {
                return probe_store_fast_poly_tail(heap, pairs, map, any, value);
            } else {
                return false;
            }
        };
        if let Some(v) = handler.to_i64() {
            if (v & 0xff) == HandlerKind::Field as i64 {
                let recv = unsafe { any.cast_unchecked::<Object>() };
                recv.slots(heap).set(heap, (v >> 8) as usize, value);
                return true;
            }
            return false;
        }
        probe_store_fast_transition(heap, any, value, handler)
    }

    pub fn probe_store<'h>(
        heap: &'h Heap,
        site: Site<HeapRef<'h, FeedbackVector>>,
        receiver: Value<'h>,
        value: Value<'h>,
        mode: LanguageMode,
        op: StoreOp<'h>,
    ) -> StoreProbe<'h> {
        let Some(any) = receiver.as_heap_object() else {
            return StoreProbe::Miss;
        };
        let Some(handler) = site.vector.probe_handler(heap, site.slot, any.map(heap)) else {
            return StoreProbe::Miss;
        };
        if let Some(v) = handler.to_i64() {
            if (v & 0xff) == HandlerKind::Field as i64 {
                let recv = unsafe { any.cast_unchecked::<Object>() };
                recv.slots(heap).set(heap, (v >> 8) as usize, value);
                return StoreProbe::Done;
            }
            return StoreProbe::Miss;
        }
        if handler.is_weak_ptr() {
            let Some(strong) = handler.as_strong() else {
                return StoreProbe::Miss;
            };
            if let Some(target) = strong.get_as::<Map>(heap) {
                let (kind, keyed_name) = match op {
                    StoreOp::Named(kind) => (kind, None),
                    StoreOp::Keyed { kind, name } => (kind, Some(name)),
                };
                if kind == StoreKind::Set && !target.is_prototype_validity_cell_valid(heap) {
                    return StoreProbe::Miss;
                }
                if let Some(name) = keyed_name {
                    let count = target.descriptor_count();
                    if count == 0 || target.descriptor(count - 1).name(heap) != name {
                        return StoreProbe::Miss;
                    }
                }
                let Some(offset) = target.value_slot_count().checked_sub(1) else {
                    return StoreProbe::Miss;
                };
                let resolved = Resolved {
                    target,
                    slots: Slots::Store { offset },
                };
                let recv = unsafe { any.cast_unchecked::<Object>() };
                return if resolved.try_apply(heap, recv, Some(value), MapKind::NONE) {
                    StoreProbe::Done
                } else {
                    StoreProbe::GrowTransition { target, offset }
                };
            }
            return probe_store_cold(heap, handler, mode);
        }
        probe_store_cold(heap, handler, mode)
    }

    pub fn record_store(
        heap: &mut Heap,
        scope: &HandleScope<'_>,
        site: Site<Handle<'_, FeedbackVector>>,
        prev_map: Handle<'_, Map>,
        feedback: StoreFeedback<'_>,
    ) {
        let prev_map = scope.handle(prev_map.get(heap));
        let handler = match feedback {
            StoreFeedback::Field { offset } => {
                Handler::Smi(HandlerKind::Field.encode(offset as i64))
            }
            StoreFeedback::Transition { target, .. } => {
                let target = scope.handle(target.get(heap));
                if !target.get(heap).is_prototype()
                    && (target.get(heap).is_prototype_validity_cell_valid(heap)
                        || Prototype::attach_chain_cell(heap, scope, target))
                {
                    Handler::WeakMap(target)
                } else {
                    Handler::Smi(HandlerKind::Slow.encode(0))
                }
            }
            StoreFeedback::Setter { pair, own: true } => {
                Handler::WeakPair(scope.handle(pair.get(heap)))
            }
            StoreFeedback::Setter { pair, own: false } => guarded(
                heap,
                scope,
                &prev_map,
                HandlerKind::Setter.encode(0),
                &[pair.erase()],
            ),
            StoreFeedback::NativeSetter { index, info } => guarded(
                heap,
                scope,
                &prev_map,
                HandlerKind::NativeSetter.encode(index.0 as i64),
                &[scope.handle(info.get(heap))],
            ),
            StoreFeedback::Slow => Handler::Smi(HandlerKind::Slow.encode(0)),
        };
        update_site(heap, scope, site, &prev_map, &handler);
    }

    pub fn apply_grow_transition(
        heap: &mut Heap,
        scope: &HandleScope<'_>,
        receiver: Handle<'_, Dynamic>,
        target: Handle<'_, Map>,
        offset: usize,
        value: Handle<'_, Dynamic>,
    ) {
        let obj = scope.handle(
            receiver
                .get(heap)
                .get_as::<Object>(heap)
                .expect("transition receiver is a Object"),
        );
        Transition::apply(
            heap,
            scope,
            obj,
            Resolved {
                target,
                slots: Slots::Store { offset },
            },
            Some(value),
            MapKind::NONE,
        );
    }

    pub fn record_define_own(
        heap: &mut Heap,
        scope: &HandleScope<'_>,
        site: Site<Handle<'_, FeedbackVector>>,
        receiver: Handle<'_, Dynamic>,
        name: Handle<'_, SlotName>,
        prev_map: Handle<'_, Map>,
    ) {
        let feedback = if let Some(obj) = receiver.get(heap).as_heap_object() {
            let cur_map = obj.map(heap);
            if !cur_map.ptr_eq(prev_map.get(heap)) {
                if let Some(offset) = cur_map.value_slot_count().checked_sub(1)
                    && cur_map.descriptor_count() == prev_map.get(heap).descriptor_count() + 1
                    && let d = cur_map.descriptor(cur_map.descriptor_count() - 1)
                    && d.name(heap) == name.get(heap)
                    && !d.flags().is_accessor()
                {
                    StoreFeedback::Transition {
                        target: scope.handle(cur_map),
                        offset,
                    }
                } else {
                    StoreFeedback::Slow
                }
            } else {
                match Lookup::find(
                    heap,
                    receiver.get(heap),
                    Key::Name(name.get(heap)),
                    LookupMode::Own,
                ) {
                    Hit::Property(PropertyHit {
                        location: PropertyLocation::MapSlot { offset, .. },
                        kind: PropertyKind::Data(_),
                        flags,
                        ..
                    }) if flags.is_writable() => StoreFeedback::Field {
                        offset: offset as usize,
                    },
                    _ => StoreFeedback::Slow,
                }
            }
        } else {
            StoreFeedback::Slow
        };
        Self::record_store(heap, scope, site, prev_map, feedback);
    }

    #[inline]
    pub fn probe_element_load<'h>(
        heap: &'h Heap,
        site: Site<HeapRef<'h, FeedbackVector>>,
        receiver: Value<'h>,
        index: usize,
    ) -> Option<Value<'h>> {
        let any = receiver.as_heap_object()?;
        let map = any.map(heap);
        let handler = site.vector.probe_handler(heap, site.slot, map)?;
        let (kind, payload) = HandlerKind::decode(handler)?;
        let flags = ElemFlags::from_bits_truncate(payload);
        let allow_oob = flags.contains(ElemFlags::CLEAN);
        let holey = flags.contains(ElemFlags::HOLEY);
        match kind {
            HandlerKind::Element => {
                let obj = unsafe { any.cast_unchecked::<Object>() };
                if index < obj.length()
                    && let Some(elements) = obj.elements_array(heap)
                {
                    if !holey {
                        return Some(elements.at(heap, index));
                    }
                    if index < elements.len() {
                        let v = elements.at(heap, index);
                        if v != heap.known().the_hole.get(heap) {
                            return Some(v);
                        }
                    }
                }
            }
            HandlerKind::IndexedString => {
                let s = unsafe { any.cast_unchecked::<DenseString>() };
                if index < s.len() {
                    let cu = s.code_unit(heap, index) as usize;
                    return (cu < 256).then(|| heap.known().latin1_chars.get(heap).at(heap, cu));
                }
            }
            _ => return None,
        }
        (allow_oob && map.is_prototype_validity_cell_valid(heap))
            .then(|| heap.known().undefined.get(heap).erase())
    }

    pub fn record_element_load(
        heap: &mut Heap,
        scope: &HandleScope<'_>,
        site: Site<Handle<'_, FeedbackVector>>,
        receiver: Handle<'_, Dynamic>,
        index: usize,
    ) {
        let recv = receiver.get(heap);
        let Some(any) = recv.as_heap_object() else {
            return;
        };
        let map = scope.handle(any.map(heap));
        let handler = if let Some(s) = recv.get_as::<DenseString>(heap) {
            if index < s.len() && s.code_unit(heap, index) > 0xFF {
                return;
            }
            let proto_map = scope.handle(heap.known().string_prototype.get(heap).map(heap));
            let clean = Prototype::chain_has_no_elements(heap, proto_map.get(heap));
            if index >= s.len() && !clean {
                return;
            }
            let mut payload = ElemFlags::empty();
            if clean {
                proto_map.get(heap).mark_prototype(heap);
                match Prototype::chain_guard(heap, scope, proto_map) {
                    ChainGuard::Empty => {
                        map.get(heap).set_validity_cell_sentinel(heap);
                        payload = ElemFlags::CLEAN;
                    }
                    ChainGuard::Cell(cell) => {
                        map.get(heap).set_validity_cell(heap, cell.get(heap));
                        payload = ElemFlags::CLEAN;
                    }
                    ChainGuard::Uncacheable => {}
                }
            }
            Handler::Smi(HandlerKind::IndexedString.encode(payload.bits()))
        } else if let Some(obj) = any.cast::<Object>(heap)
            && obj.is_array_exotic(heap)
            && map.get(heap).kind().is_dense_elements()
        {
            let holey = map.get(heap).kind().is_holey();
            let hole_miss = holey
                && obj.elements_array(heap).is_some_and(|elements| {
                    index < elements.len()
                        && elements.at(heap, index) == heap.known().the_hole.get(heap)
                });
            let allow_oob = (index >= obj.length() || hole_miss)
                && Prototype::chain_has_no_elements(heap, map.get(heap))
                && Prototype::attach_chain_cell(heap, scope, map);
            let mut payload = ElemFlags::empty();
            if holey {
                payload |= ElemFlags::HOLEY;
            }
            if allow_oob {
                payload |= ElemFlags::CLEAN;
            }
            Handler::Smi(HandlerKind::Element.encode(payload.bits()))
        } else {
            return;
        };
        update_site(heap, scope, site, &map, &handler);
    }

    #[inline]
    pub fn probe_element_store<'h>(
        heap: &'h Heap,
        site: Site<HeapRef<'h, FeedbackVector>>,
        receiver: Value<'h>,
        index: usize,
        value: Value<'h>,
    ) -> Option<Value<'h>> {
        let any = receiver.as_heap_object()?;
        let map = any.map(heap);
        let handler = site.vector.probe_handler(heap, site.slot, map)?;
        let encoded = handler.to_i64()?;
        if (encoded & 0xff) != HandlerKind::ElementStore as i64 {
            return None;
        }
        let obj = unsafe { any.cast_unchecked::<Object>() };
        let payload = encoded >> 8;
        let elements = obj.elements_array(heap)?;
        if index > obj.length() || index >= elements.len() {
            return None;
        }
        let valid_chain = || map.is_prototype_validity_cell_valid(heap);
        let append = index == obj.length();
        let flags = ElemFlags::from_bits_truncate(payload);
        let can_grow = flags.contains(ElemFlags::STORE_GROW);
        if append && (!can_grow || !map.length_writable(heap) || !valid_chain()) {
            return None;
        }
        let holey = flags.contains(ElemFlags::HOLEY);
        let clean = flags.contains(ElemFlags::CLEAN);
        if !append
            && holey
            && elements.at(heap, index) == heap.known().the_hole.get(heap)
            && (!clean || !valid_chain())
        {
            return None;
        }
        elements.set(heap, index, value);
        if append {
            obj.length.set_smi(Smi::new((index + 1) as i64));
        }
        Prototype::invalidate(heap, map, MapKind::NONE);
        Some(value)
    }

    pub fn record_element_store(
        heap: &mut Heap,
        scope: &HandleScope<'_>,
        site: Site<Handle<'_, FeedbackVector>>,
        receiver: Handle<'_, Dynamic>,
        grew: bool,
    ) {
        let Some(obj) = receiver.get(heap).get_as::<Object>(heap) else {
            return;
        };
        if !obj.is_array_exotic(heap) || !obj.map(heap).kind().is_dense_elements() {
            return;
        }
        let map = scope.handle(obj.map(heap));
        let holey = map.get(heap).kind().is_holey();
        let clean = Prototype::chain_has_no_elements(heap, map.get(heap))
            && Prototype::attach_chain_cell(heap, scope, map);
        let mut payload = ElemFlags::empty();
        if holey {
            payload |= ElemFlags::HOLEY;
        }
        if clean {
            payload |= ElemFlags::CLEAN;
            if grew {
                payload |= ElemFlags::STORE_GROW;
            }
        }
        let handler = Handler::Smi(HandlerKind::ElementStore.encode(payload.bits()));
        update_site(heap, scope, site, &map, &handler);
    }

    #[inline]
    pub fn probe_index_method<'h>(
        heap: &'h Heap,
        site: Site<HeapRef<'h, FeedbackVector>>,
        receiver: Value<'h>,
        index: usize,
        is_store: bool,
    ) -> Option<Value<'h>> {
        let any = receiver.as_heap_object()?;
        if let Some(obj) = any.cast::<Object>(heap)
            && obj.element_value(heap, index).is_some()
        {
            return None;
        }
        let handler = site.vector.probe_handler(heap, site.slot, any.map(heap))?;
        if !handler.is_ptr() || handler.is_weak_ptr() {
            return None;
        }
        let dh = handler.as_strong()?.get_as::<DataHandler>(heap)?;
        if !dh.is_cell_valid(heap) {
            return None;
        }
        let expected = if is_store {
            HandlerKind::IndexSet
        } else {
            HandlerKind::IndexGet
        };
        let (kind, offset) = HandlerKind::decode_i64(dh.smi_handler().value())?;
        if kind != expected {
            return None;
        }
        let holder = dh.data(heap, 0).as_strong()?.get_as::<Object>(heap)?;
        Some(holder.slot(heap, offset as usize).get(heap))
    }

    pub fn record_indexed_load(
        heap: &mut Heap,
        scope: &HandleScope<'_>,
        site: Site<Handle<'_, FeedbackVector>>,
        receiver: Handle<'_, Dynamic>,
        index: usize,
    ) {
        let recv = receiver.get(heap);
        let Some(any) = recv.as_heap_object() else {
            return;
        };
        let map = any.map(heap);
        if map.is_type::<DenseString>() || map.kind().is_array() {
            Self::record_element_load(heap, scope, site, receiver, index);
            return;
        }
        let obj = scope.handle(any);
        record_index_method(heap, scope, site, obj, false);
    }

    pub fn record_indexed_store(
        heap: &mut Heap,
        scope: &HandleScope<'_>,
        site: Site<Handle<'_, FeedbackVector>>,
        receiver: Handle<'_, Dynamic>,
    ) {
        let Some(any) = receiver.get(heap).as_heap_object() else {
            return;
        };
        if any.map(heap).kind().is_array() {
            return;
        }
        let obj = scope.handle(any);
        record_index_method(heap, scope, site, obj, true);
    }

    pub fn load_site_value<'h>(
        heap: &'h Heap,
        site: Site<HeapRef<'h, FeedbackVector>>,
    ) -> Option<Value<'h>> {
        let snap = site.vector.read_pair(heap, site.slot);
        if !snap.state.is_weak_ptr() {
            return None;
        }
        let dh = snap.handler.as_strong()?.get_as::<DataHandler>(heap)?;
        match apply_data_handler(heap, dh) {
            LoadProbe::Value(v) | LoadProbe::Getter(v) => Some(v),
            _ => None,
        }
    }
}

#[inline(always)]
fn find_load_handler_inline<'h>(
    heap: &'h Heap,
    roots: &WellKnown,
    site: Site<HeapRef<'h, FeedbackVector>>,
    map: HeapRef<'h, Map>,
) -> Result<MaybeWeakVal<'h, Dynamic>, Option<HeapRef<'h, WeakFixedArray>>> {
    let state = site.vector.read_site(heap, site.slot);
    if state.is_weak_ref_to(map) {
        return Ok(site.vector.read_site(heap, site.slot + 1));
    }
    if state.is_weak_ptr() {
        return Err(None);
    }
    let Some(strong) = state.as_strong() else {
        return Err(None);
    };
    let raw = strong.raw();
    if raw == roots.the_hole.raw() || raw == roots.megamorphic_symbol.raw() {
        return Err(None);
    }
    let Some(obj) = strong.as_heap_object() else {
        return Err(None);
    };
    debug_assert!(obj.is::<WeakFixedArray>(heap));
    // Safety: a strong non-hole, non-megamorphic load-site state is always a `WeakFixedArray`.
    let pairs = unsafe { obj.cast_unchecked::<WeakFixedArray>() };
    let len = pairs.len();
    if len >= 2 && pairs.get(heap, 0).is_weak_ref_to(map) {
        Ok(pairs.get(heap, 1))
    } else if len >= 4 && pairs.get(heap, 2).is_weak_ref_to(map) {
        Ok(pairs.get(heap, 3))
    } else if len >= 6 && pairs.get(heap, 4).is_weak_ref_to(map) {
        Ok(pairs.get(heap, 5))
    } else if len >= 8 && pairs.get(heap, 6).is_weak_ref_to(map) {
        Ok(pairs.get(heap, 7))
    } else if len > 8 {
        Err(Some(pairs))
    } else {
        Err(None)
    }
}

#[inline(always)]
fn try_load_fast_handler<'h>(
    heap: &'h Heap,
    any: HeapRef<'h, HeapObject>,
    map: HeapRef<'h, Map>,
    handler: MaybeWeakVal<'h, Dynamic>,
) -> Option<Value<'h>> {
    if let Some(v) = handler.to_i64() {
        let kind = v & 0xff;
        if kind == HandlerKind::Field as i64 {
            debug_assert!(!map.kind().is_oddball());
            let obj = unsafe { any.cast_unchecked::<Object>() };
            return Some(obj.slot(heap, (v >> 8) as usize).get(heap));
        }
        if kind == HandlerKind::ArrayLength as i64 {
            let obj = unsafe { any.cast_unchecked::<Object>() };
            return Some(obj.length.get_value(heap));
        }
        return None;
    }
    if !handler.is_weak_ptr()
        && let Some(strong) = handler.as_strong().and_then(|v| v.as_heap_object())
    {
        debug_assert!(strong.is::<DataHandler>(heap));
        // Safety: a strong non-Smi load handler is always a `DataHandler`.
        let dh = unsafe { strong.cast_unchecked::<DataHandler>() };
        let v = dh.smi_handler().value();
        if (v & 0xff) == HandlerKind::Field as i64
            && dh.is_cell_valid(heap)
            && let Some(holder_obj) = dh
                .data(heap, 0)
                .as_strong()
                .and_then(|v| v.as_heap_object())
        {
            debug_assert!(holder_obj.is::<Object>(heap));
            // Safety: `HandlerKind::Field` DataHandlers only store `Object` holders.
            let holder = unsafe { holder_obj.cast_unchecked::<Object>() };
            return Some(holder.slot(heap, (v >> 8) as usize).get(heap));
        }
    }
    None
}

#[cold]
#[inline(never)]
fn probe_load_poly_tail<'h>(
    heap: &'h Heap,
    pairs: HeapRef<'h, WeakFixedArray>,
    map: HeapRef<'h, Map>,
    obj: HeapRef<'h, HeapObject>,
) -> LoadProbe<'h> {
    let len = pairs.len();
    let mut i = 8;
    while i + 1 < len {
        if pairs.get(heap, i).is_weak_ref_to(map) {
            return apply_load_handler(heap, obj, pairs.get(heap, i + 1));
        }
        i += 2;
    }
    LoadProbe::Miss
}

#[cold]
#[inline(never)]
fn probe_store_fast_poly_tail<'h>(
    heap: &'h Heap,
    pairs: HeapRef<'h, WeakFixedArray>,
    map: HeapRef<'h, Map>,
    any: HeapRef<'h, HeapObject>,
    value: Value<'h>,
) -> bool {
    let len = pairs.len();
    let mut i = 4;
    while i + 1 < len {
        if pairs.get(heap, i).is_weak_ref_to(map) {
            let handler = pairs.get(heap, i + 1);
            if let Some(v) = handler.to_i64() {
                if (v & 0xff) == HandlerKind::Field as i64 {
                    let recv = unsafe { any.cast_unchecked::<Object>() };
                    recv.slots(heap).set(heap, (v >> 8) as usize, value);
                    return true;
                }
                return false;
            }
            return probe_store_fast_transition(heap, any, value, handler);
        }
        i += 2;
    }
    false
}

#[cold]
#[inline(never)]
fn probe_store_fast_transition<'h>(
    heap: &'h Heap,
    any: HeapRef<'h, HeapObject>,
    value: Value<'h>,
    handler: MaybeWeakVal<'h, Dynamic>,
) -> bool {
    if !handler.is_weak_ptr() {
        return false;
    }
    let Some(target) = handler.as_strong().and_then(|s| s.get_as::<Map>(heap)) else {
        return false;
    };
    if !target.is_prototype_validity_cell_valid(heap) {
        return false;
    }
    let Some(offset) = target.value_slot_count().checked_sub(1) else {
        return false;
    };
    let resolved = Resolved {
        target,
        slots: Slots::Store { offset },
    };
    let recv = unsafe { any.cast_unchecked::<Object>() };
    resolved.try_apply(heap, recv, Some(value), MapKind::NONE)
}

#[cold]
#[inline(never)]
fn probe_store_cold<'h>(
    heap: &'h Heap,
    handler: MaybeWeakVal<'h, Dynamic>,
    mode: LanguageMode,
) -> StoreProbe<'h> {
    if handler.is_weak_ptr() {
        return handler
            .as_strong()
            .and_then(|s| s.get_as::<AccessorPair>(heap))
            .map_or(StoreProbe::Miss, |pair| setter_probe(heap, pair, mode));
    }
    let Some(dh) = handler
        .as_strong()
        .and_then(|v| v.get_as::<DataHandler>(heap))
    else {
        return StoreProbe::Miss;
    };
    if !dh.is_cell_valid(heap) {
        return StoreProbe::Miss;
    }
    match HandlerKind::decode_i64(dh.smi_handler().value()) {
        Some((HandlerKind::Setter, _)) => dh
            .data(heap, 0)
            .as_strong()
            .and_then(|v| v.get_as::<AccessorPair>(heap))
            .map_or(StoreProbe::Miss, |pair| setter_probe(heap, pair, mode)),
        Some((HandlerKind::NativeSetter, payload)) => {
            dh.data(heap, 0)
                .as_strong()
                .map_or(StoreProbe::Miss, |info| StoreProbe::NativeSetter {
                    index: NativeIndex(payload as usize),
                    info,
                })
        }
        _ => StoreProbe::Miss,
    }
}

fn setter_probe<'h>(
    heap: &'h Heap,
    pair: HeapRef<'h, AccessorPair>,
    mode: LanguageMode,
) -> StoreProbe<'h> {
    let setter = pair.set.get(heap);
    if setter == heap.known().undefined.get(heap) {
        if mode.is_strict() {
            StoreProbe::Miss
        } else {
            StoreProbe::Done
        }
    } else {
        StoreProbe::Setter(setter)
    }
}

fn accessor_load_probe<'h>(heap: &'h Heap, pair: HeapRef<'h, AccessorPair>) -> LoadProbe<'h> {
    let getter = pair.get.get(heap);
    if getter == heap.known().undefined.get(heap) {
        LoadProbe::Value(getter)
    } else {
        LoadProbe::Getter(getter)
    }
}

#[inline]
fn apply_data_handler<'h>(heap: &'h Heap, dh: HeapRef<'h, DataHandler>) -> LoadProbe<'h> {
    if !dh.is_cell_valid(heap) {
        return LoadProbe::Miss;
    }
    let Some((kind, payload)) = HandlerKind::decode_i64(dh.smi_handler().value()) else {
        return LoadProbe::Miss;
    };
    match kind {
        HandlerKind::Field => dh
            .data(heap, 0)
            .as_strong()
            .and_then(|v| v.get_as::<Object>(heap))
            .map_or(LoadProbe::Miss, |holder| {
                LoadProbe::Value(holder.slot(heap, payload as usize).get(heap))
            }),
        HandlerKind::Accessor => dh
            .data(heap, 0)
            .as_strong()
            .and_then(|v| v.get_as::<AccessorPair>(heap))
            .map_or(LoadProbe::Miss, |pair| accessor_load_probe(heap, pair)),
        HandlerKind::NativeGetter => dh
            .data(heap, 0)
            .as_strong()
            .map_or(LoadProbe::Miss, LoadProbe::NativeGetter),
        HandlerKind::Parent => dh
            .data(heap, 0)
            .as_strong()
            .and_then(|v| v.get_as::<Object>(heap))
            .and_then(|holder| {
                holder
                    .map(heap)
                    .prototype
                    .get(heap)
                    .get_as::<FixedArray>(heap)
            })
            .map_or(LoadProbe::Miss, |pairs| {
                LoadProbe::Value(pairs.at(heap, payload as usize))
            }),
        HandlerKind::NonExistent => LoadProbe::NotFound,
        _ => LoadProbe::Miss,
    }
}

#[cold]
#[inline(never)]
fn apply_load_handler<'h>(
    heap: &'h Heap,
    receiver: HeapRef<'h, HeapObject>,
    handler: MaybeWeakVal<'h, Dynamic>,
) -> LoadProbe<'h> {
    if !handler.is_ptr() {
        return match HandlerKind::decode(handler) {
            Some((HandlerKind::Field, payload)) => {
                let obj = unsafe { receiver.cast_unchecked::<Object>() };
                LoadProbe::Value(obj.slot(heap, payload as usize).get(heap))
            }
            Some((HandlerKind::ArrayLength, _)) => {
                let obj = unsafe { receiver.cast_unchecked::<Object>() };
                LoadProbe::Value(obj.length.get_value(heap))
            }
            Some((HandlerKind::NonExistent, _)) => LoadProbe::NotFound,
            _ => LoadProbe::Miss,
        };
    }
    if handler.is_weak_ptr() {
        return handler
            .as_strong()
            .and_then(|v| v.get_as::<AccessorPair>(heap))
            .map_or(LoadProbe::Miss, |pair| accessor_load_probe(heap, pair));
    }
    let Some(dh) = handler
        .as_strong()
        .and_then(|v| v.get_as::<DataHandler>(heap))
    else {
        return LoadProbe::Miss;
    };
    apply_data_handler(heap, dh)
}

fn guarded<'s>(
    heap: &mut Heap,
    scope: &'s HandleScope<'_>,
    guard_map: &Handle<'s, Map>,
    smi_handler: Smi,
    data: &[Handle<'s, Dynamic>],
) -> Handler<'s> {
    let cell = match Prototype::chain_guard(heap, scope, *guard_map) {
        ChainGuard::Uncacheable => return Handler::Smi(HandlerKind::Slow.encode(0)),
        ChainGuard::Empty if data.is_empty() => return Handler::Smi(smi_handler),
        ChainGuard::Empty => None,
        ChainGuard::Cell(cell) => Some(cell),
    };
    let dh = heap.allocate_token_enter_heap(DataHandler::layout_for(data.len()), |token, heap| {
        let validity_cell = cell.map(|c| c.get(heap));
        let words: Vec<MaybeWeakVal<'_, Dynamic>> =
            data.iter().map(|w| w.get(heap).as_weak()).collect();
        token.allocate_handle::<DataHandler>(
            DataHandlerInit {
                smi_handler,
                validity_cell,
                data: &words,
            },
            scope,
        )
    });
    Handler::Data(dh)
}

fn update_site(
    heap: &mut Heap,
    scope: &HandleScope<'_>,
    site: Site<Handle<'_, FeedbackVector>>,
    map: &Handle<'_, Map>,
    handler: &Handler<'_>,
) {
    for _ in 0..2 {
        let vec_t = site.vector.get(heap);
        let snap = vec_t.read_pair(heap, site.slot);
        if let Some(current) = snap
            .state
            .is_weak_ptr()
            .then(|| snap.state.as_strong())
            .flatten()
        {
            if current == map.get(heap) {
                if !HandlerKind::decode(snap.handler).is_some_and(|(k, _)| k == HandlerKind::Slow) {
                    vec_t.set_handler_if_mono(heap, site.slot, map.get(heap), handler.word(heap));
                }
                return;
            }
            let arr = heap.allocate_token_enter_heap(
                WeakFixedArray::<Dynamic>::layout_for(4),
                |token, heap| {
                    let snap = site.vector.get(heap).read_pair(heap, site.slot);
                    let Some(old_map) = snap
                        .state
                        .is_weak_ptr()
                        .then(|| snap.state.as_strong())
                        .flatten()
                    else {
                        token.discard_remaining();
                        return None;
                    };
                    let words = [
                        old_map.as_weak(),
                        snap.handler,
                        map.get(heap).erase().as_weak(),
                        handler.word(heap),
                    ];
                    let arr =
                        token.allocate::<WeakFixedArray>(WeakFixedArrayInit { values: &words });
                    token.discard_remaining();
                    Some(scope.handle(arr))
                },
            );
            if let Some(arr) = arr {
                site.vector
                    .get(heap)
                    .set_poly(heap, site.slot, arr.get(heap));
                return;
            }
        } else if let Some(strong) = snap.state.as_strong() {
            if strong == heap.known().megamorphic_symbol.get(heap) {
                return;
            }
            if let Some(pairs) = strong.get_as::<WeakFixedArray>(heap) {
                let pairs = scope.handle(pairs);
                let pairs_t = pairs.get(heap);
                let (mut found, mut live, mut i) = (false, 0usize, 0usize);
                while i + 1 < pairs_t.len() {
                    if let Some(m) = pairs_t.get(heap, i).as_strong() {
                        found |= m == map.get(heap);
                        live += 1;
                    }
                    i += 2;
                }
                if !found && live >= MAX_POLYMORPHIC_ENTRIES {
                    site.vector.get(heap).set_megamorphic(heap, site.slot);
                    return;
                }
                let new_len = 2 * (live + 1);
                let arr = heap.allocate_token_enter_heap(
                    WeakFixedArray::<Dynamic>::layout_for(new_len),
                    |token, heap| {
                        let pairs_t = pairs.get(heap);
                        let mut words = Vec::with_capacity(new_len);
                        let (mut replaced, mut i) = (false, 0usize);
                        while i + 1 < pairs_t.len() {
                            if let Some(m) = pairs_t.get(heap, i).as_strong() {
                                words.push(m.as_weak());
                                if !replaced && m == map.get(heap) {
                                    words.push(handler.word(heap));
                                    replaced = true;
                                } else {
                                    words.push(pairs_t.get(heap, i + 1));
                                }
                            }
                            i += 2;
                        }
                        if !replaced {
                            words.push(map.get(heap).erase().as_weak());
                            words.push(handler.word(heap));
                        }
                        let arr =
                            token.allocate::<WeakFixedArray>(WeakFixedArrayInit { values: &words });
                        token.discard_remaining();
                        scope.handle(arr)
                    },
                );
                site.vector
                    .get(heap)
                    .set_poly(heap, site.slot, arr.get(heap));
                return;
            }
        }
        if site
            .vector
            .get(heap)
            .set_mono(heap, site.slot, map.get(heap), handler.word(heap))
        {
            return;
        }
    }
}

fn record_index_method(
    heap: &mut Heap,
    scope: &HandleScope<'_>,
    site: Site<Handle<'_, FeedbackVector>>,
    obj: Handle<'_, HeapObject>,
    is_store: bool,
) {
    let obj_ref = obj.get(heap);
    let map = scope.handle(obj_ref.map(heap));
    let strings = &heap.known().strings;
    let (name, kind) = if is_store {
        (strings.index_set.get(heap), HandlerKind::IndexSet)
    } else {
        (strings.index_get.get(heap), HandlerKind::IndexGet)
    };
    let Hit::Property(PropertyHit {
        holder,
        location: PropertyLocation::MapSlot { offset, .. },
        kind: PropertyKind::Data(_),
        ..
    }) = Lookup::find(
        heap,
        obj_ref.erase(),
        Key::Name(name),
        LookupMode::Chain { realm: None },
    )
    else {
        return;
    };
    if !holder.map(heap).kind().is_receiver()
        || !Prototype::chain_has_no_elements(heap, map.get(heap))
    {
        return;
    }
    let holder = scope.handle(holder.erase());
    let handler = guarded(heap, scope, &map, kind.encode(offset as i64), &[holder]);
    update_site(heap, scope, site, &map, &handler);
}
