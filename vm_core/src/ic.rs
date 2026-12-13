//! Inline caches driven by `lookup`, `transition`, and `prototype`.
//!
//! No property lookups or descriptor scans happen here: slow paths resolve once
//! and pass `LoadFeedback` / `StoreFeedback` to `InlineCache::record_*`.

use crate::lookup::{
    Hit, LoadFeedback, Lookup, LookupMode, PropertyHit, PropertyKind, PropertyLocation,
    StoreFeedback,
};
use crate::prototype::{ChainGuard, Prototype};
use crate::stub_cache::StubCache;
use crate::transition::{Resolved, Slots, Transition};
use crate::{
    AccessorPair, DataHandler, DataHandlerInit, DenseString, FeedbackVector, FixedArray, Handle,
    HandleScope, Heap, Key, LanguageMode, Map, MapKind, MaybeWeak, NativeIndex, Object, Realm,
    SlotName, Smi, Tagged, Value, WeakFixedArray, WeakFixedArrayInit,
};

const MAX_POLYMORPHIC_ENTRIES: usize = 4;

/// A feedback vector + slot pair (`Tagged` on probes, `Handle` on updates).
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
            fn decode<T>(word: Tagged<'_, T>) -> Option<(Self, i64)> {
                let v = word.to_i64()?;
                let kind = match v & 0xff {
                    $( $code => Self::$variant, )*
                    _ => return None,
                };
                Some((kind, v >> 8))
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

const ELEM_HOLEY: i64 = 1 << 0;
const ELEM_CLEAN: i64 = 1 << 1;
const STORE_GROW: i64 = 1 << 2;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum StoreKind {
    Set,
    DefineOwn,
}

#[derive(Clone, Copy)]
pub enum StoreOp<'h> {
    Named(StoreKind),
    Keyed {
        kind: StoreKind,
        name: Tagged<'h, SlotName>,
    },
}

pub enum LoadProbe<'h> {
    Value(Tagged<'h, Value>),
    Getter(Tagged<'h, Value>),
    NativeGetter(Tagged<'h, Value>),
    NotFound,
    Miss,
}

pub enum StoreProbe<'h> {
    Done,
    GrowTransition {
        target: Tagged<'h, Map>,
        offset: usize,
    },
    Setter(Tagged<'h, Value>),
    NativeSetter {
        index: NativeIndex,
        info: Tagged<'h, Value>,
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
    fn word<'h>(&self, heap: &'h Heap) -> Tagged<'h, MaybeWeak<Value>> {
        match self {
            Self::Smi(s) => s.into_tagged().as_maybe_weak(),
            Self::Data(dh) => dh.as_tagged(heap).erase().as_maybe_weak(),
            Self::WeakPair(pair) => pair.as_tagged(heap).erase().as_weak(),
            Self::WeakMap(map) => map.as_tagged(heap).erase().as_weak(),
        }
    }
}

pub struct InlineCache;

impl InlineCache {
    #[inline(always)]
    pub fn origin<'h>(
        heap: &'h Heap,
        receiver: Tagged<'h, Value>,
        realm: Option<&'h Realm>,
    ) -> Option<(Tagged<'h, Map>, Tagged<'h, Object>)> {
        if let Some(realm) = realm
            && let Some(kind) = receiver.primitive_kind(heap)
        {
            let identity = realm.primitive_identity_map(heap, kind);
            let origin = realm.primitive_prototype(heap, kind)?.as_heap_object()?;
            return Some((identity, origin));
        }
        if let Some(obj) = receiver.as_heap_object() {
            let kind = obj.map(heap).kind();
            if kind.is_proxy() {
                return None;
            }
            if kind.is_oddball() && receiver.is_nullish(heap) {
                return Some((obj.map(heap), heap.known().object_prototype.get(heap)));
            }
            return Some((obj.map(heap), obj));
        }
        if receiver.is_smi() {
            let origin = receiver.primitive_prototype(heap)?.as_heap_object()?;
            return Some((heap.known().smi_map.get(heap), origin));
        }
        None
    }

    /// Hot inline load probe: mono and 2-entry poly own-field, array-length,
    /// and guarded prototype-field hits execute inline; deeper poly, accessors,
    /// and primitives run out-of-line.
    #[inline(always)]
    pub fn probe_load<'h>(
        heap: &'h Heap,
        site: Site<Tagged<'h, FeedbackVector>>,
        receiver: Tagged<'h, Value>,
    ) -> LoadProbe<'h> {
        let Some(obj) = receiver.as_heap_object() else {
            return LoadProbe::Miss;
        };
        let map = obj.map(heap);
        let state = site.vector.read_site(heap, site.slot);
        let handler = if state.is_weak_ref_to(map) {
            site.vector.read_site(heap, site.slot + 1)
        } else if state.is_weak_ptr() {
            return LoadProbe::Miss;
        } else {
            let Some(pairs) = state
                .as_strong()
                .and_then(|s| s.get_as::<WeakFixedArray>(heap))
            else {
                return LoadProbe::Miss;
            };
            let len = pairs.len();
            if len >= 2 && pairs.get(heap, 0).is_weak_ref_to(map) {
                pairs.get(heap, 1)
            } else if len >= 4 && pairs.get(heap, 2).is_weak_ref_to(map) {
                pairs.get(heap, 3)
            } else if len > 4 {
                return probe_load_poly_tail(heap, pairs, map, obj);
            } else {
                return LoadProbe::Miss;
            }
        };
        if let Some(v) = handler.to_i64() {
            let kind = v & 0xff;
            if kind == HandlerKind::Field as i64 {
                debug_assert!(!map.kind().is_oddball());
                return LoadProbe::Value(obj.slot(heap, (v >> 8) as usize).get(heap));
            }
            if kind == HandlerKind::ArrayLength as i64 {
                return LoadProbe::Value(obj.length.get(heap).erase());
            }
            return apply_load_handler(heap, obj, handler);
        }
        if !handler.is_weak_ptr()
            && let Some(dh) = handler
                .as_strong()
                .and_then(|s| s.get_as::<DataHandler>(heap))
            && let Some(v) = dh.smi_handler(heap).to_i64()
            && (v & 0xff) == HandlerKind::Field as i64
        {
            if dh.is_cell_valid(heap)
                && let Some(holder) = dh
                    .data(heap, 0)
                    .as_strong()
                    .and_then(|s| s.get_as::<Object>(heap))
            {
                return LoadProbe::Value(holder.slot(heap, (v >> 8) as usize).get(heap));
            }
            return LoadProbe::Miss;
        }
        apply_load_handler(heap, obj, handler)
    }

    /// Minimal monomorphic own-field load probe for global object loads.
    #[inline(always)]
    pub fn probe_own_field<'h>(
        heap: &'h Heap,
        site: Site<Tagged<'h, FeedbackVector>>,
        obj: Tagged<'h, Object>,
    ) -> Option<Tagged<'h, Value>> {
        let state = site.vector.read_site(heap, site.slot);
        if !state.is_weak_ref_to(obj.map(heap)) {
            return None;
        }
        let v = site.vector.read_site(heap, site.slot + 1).to_i64()?;
        ((v & 0xff) == HandlerKind::Field as i64)
            .then(|| obj.slot(heap, (v >> 8) as usize).get(heap))
    }

    /// Out-of-line Smi/primitive receiver probe for primitive & Kette operator sites.
    #[cold]
    #[inline(never)]
    pub fn probe_primitive<'h>(
        heap: &'h Heap,
        site: Site<Tagged<'h, FeedbackVector>>,
        receiver: Tagged<'h, Value>,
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

    /// Megamorphic fallback: probe the global `(name, map) -> handler` stub cache.
    #[cold]
    #[inline(never)]
    pub fn probe_stub_load<'h>(
        heap: &'h Heap,
        receiver: Tagged<'h, Value>,
        name: Tagged<'h, SlotName>,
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

    /// Record a load site and populate the megamorphic stub cache.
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
        let identity = scope.handle(record.identity.as_tagged(heap));
        let guard = record
            .guard_map
            .map_or(identity, |m| scope.handle(m.as_tagged(heap)));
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
                &[scope.handle(holder.as_tagged(heap).erase())],
            ),
            LoadFeedback::ArrayLength => Handler::Smi(HandlerKind::ArrayLength.encode(0)),
            LoadFeedback::Accessor { pair, own: true } if record.guard_map.is_none() => {
                Handler::WeakPair(scope.handle(pair.as_tagged(heap)))
            }
            LoadFeedback::Accessor { pair, .. } => guarded(
                heap,
                scope,
                &guard,
                HandlerKind::Accessor.encode(0),
                &[scope.handle(pair.as_tagged(heap).erase())],
            ),
            LoadFeedback::NativeGetter { info } => guarded(
                heap,
                scope,
                &guard,
                HandlerKind::NativeGetter.encode(0),
                &[scope.handle(info.as_tagged(heap))],
            ),
            LoadFeedback::Parent { holder, slot } => guarded(
                heap,
                scope,
                &guard,
                HandlerKind::Parent.encode(slot as i64),
                &[scope.handle(holder.as_tagged(heap).erase())],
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
            StubCache::record(
                heap,
                record.name.as_tagged(heap),
                identity.as_tagged(heap),
                word,
            );
        }
        update_site(heap, scope, site, &identity, &handler);
    }

    /// Hot inline store probe for named `Set` opcodes: mono and 2-entry poly
    /// own-field overwrites execute inline; in-place transitions and deeper
    /// poly run out-of-line; setters and growing transitions return `false`.
    #[inline(always)]
    pub fn probe_store_fast<'h>(
        heap: &'h Heap,
        site: Site<Tagged<'h, FeedbackVector>>,
        receiver: Tagged<'h, Value>,
        value: Tagged<'h, Value>,
    ) -> bool {
        let Some(recv) = receiver.as_heap_object() else {
            return false;
        };
        let map = recv.map(heap);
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
                return probe_store_fast_poly_tail(heap, pairs, map, recv, value);
            } else {
                return false;
            }
        };
        if let Some(v) = handler.to_i64() {
            if (v & 0xff) == HandlerKind::Field as i64 {
                recv.slot(heap, (v >> 8) as usize)
                    .set(heap, recv.erase(), value);
                return true;
            }
            return false;
        }
        probe_store_fast_transition(heap, recv, value, handler)
    }

    pub fn probe_store<'h>(
        heap: &'h Heap,
        site: Site<Tagged<'h, FeedbackVector>>,
        receiver: Tagged<'h, Value>,
        value: Tagged<'h, Value>,
        mode: LanguageMode,
        op: StoreOp<'h>,
    ) -> StoreProbe<'h> {
        let Some(recv) = receiver.as_heap_object() else {
            return StoreProbe::Miss;
        };
        let Some(handler) = site.vector.probe_handler(heap, site.slot, recv.map(heap)) else {
            return StoreProbe::Miss;
        };
        if let Some(v) = handler.to_i64() {
            if (v & 0xff) == HandlerKind::Field as i64 {
                recv.slot(heap, (v >> 8) as usize)
                    .set(heap, recv.erase(), value);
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
                    if count == 0 || !target.descriptor(count - 1).name(heap).ptr_eq(name) {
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
        let prev_map = scope.handle(prev_map.as_tagged(heap));
        let handler = match feedback {
            StoreFeedback::Field { offset } => {
                Handler::Smi(HandlerKind::Field.encode(offset as i64))
            }
            StoreFeedback::Transition { target, .. } => {
                let target = scope.handle(target.as_tagged(heap));
                if !target.as_tagged(heap).is_prototype()
                    && (target
                        .as_tagged(heap)
                        .is_prototype_validity_cell_valid(heap)
                        || Prototype::attach_chain_cell(heap, scope, target))
                {
                    Handler::WeakMap(target)
                } else {
                    Handler::Smi(HandlerKind::Slow.encode(0))
                }
            }
            StoreFeedback::Setter { pair, own: true } => {
                Handler::WeakPair(scope.handle(pair.as_tagged(heap)))
            }
            StoreFeedback::Setter { pair, own: false } => guarded(
                heap,
                scope,
                &prev_map,
                HandlerKind::Setter.encode(0),
                &[scope.handle(pair.as_tagged(heap).erase())],
            ),
            StoreFeedback::NativeSetter { index, info } => guarded(
                heap,
                scope,
                &prev_map,
                HandlerKind::NativeSetter.encode(index.0 as i64),
                &[scope.handle(info.as_tagged(heap))],
            ),
            StoreFeedback::Slow => Handler::Smi(HandlerKind::Slow.encode(0)),
        };
        update_site(heap, scope, site, &prev_map, &handler);
    }

    /// Apply a cached map transition that needs to grow `receiver.slots`.
    pub fn apply_grow_transition(
        heap: &mut Heap,
        scope: &HandleScope<'_>,
        receiver: Handle<'_, Value>,
        target: Handle<'_, Map>,
        offset: usize,
        value: Handle<'_, Value>,
    ) {
        let obj = scope.handle(
            receiver
                .as_tagged(heap)
                .as_heap_object()
                .expect("transition receiver is an object"),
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

    /// Record a `DefineOwn` store site from `prev_map` and the receiver's post-define shape.
    pub fn record_define_own(
        heap: &mut Heap,
        scope: &HandleScope<'_>,
        site: Site<Handle<'_, FeedbackVector>>,
        receiver: Handle<'_, Value>,
        name: Handle<'_, SlotName>,
        prev_map: Handle<'_, Map>,
    ) {
        let feedback = if let Some(obj) = receiver.as_tagged(heap).as_heap_object() {
            let cur_map = obj.map(heap);
            if !cur_map.ptr_eq(prev_map.as_tagged(heap)) {
                if let Some(offset) = cur_map.value_slot_count().checked_sub(1)
                    && cur_map.descriptor_count() == prev_map.as_tagged(heap).descriptor_count() + 1
                    && let d = cur_map.descriptor(cur_map.descriptor_count() - 1)
                    && d.name(heap).ptr_eq(name.as_tagged(heap))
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
                    receiver.as_tagged(heap),
                    Key::Name(name.as_tagged(heap)),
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
        site: Site<Tagged<'h, FeedbackVector>>,
        receiver: Tagged<'h, Value>,
        index: usize,
    ) -> Option<Tagged<'h, Value>> {
        let obj = receiver.as_heap_object()?;
        let map = obj.map(heap);
        let handler = site.vector.probe_handler(heap, site.slot, map)?;
        let (kind, payload) = HandlerKind::decode(handler)?;
        let allow_oob = payload & ELEM_CLEAN != 0;
        let holey = payload & ELEM_HOLEY != 0;
        match kind {
            HandlerKind::Element => {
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
                let s = receiver.get_as::<DenseString>(heap)?;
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
        receiver: Handle<'_, Value>,
        index: usize,
    ) {
        let recv = receiver.as_tagged(heap);
        let Some(obj) = recv.as_heap_object() else {
            return;
        };
        let map = scope.handle(obj.map(heap));
        let handler = if let Some(s) = recv.get_as::<DenseString>(heap) {
            if index < s.len() && s.code_unit(heap, index) > 0xFF {
                return;
            }
            let proto_map = scope.handle(heap.known().string_prototype.get(heap).map(heap));
            let clean = Prototype::chain_has_no_elements(heap, proto_map.as_tagged(heap));
            if index >= s.len() && !clean {
                return;
            }
            let mut payload = 0;
            if clean {
                proto_map.as_tagged(heap).mark_prototype(heap);
                match Prototype::chain_guard(heap, scope, proto_map) {
                    ChainGuard::Empty => {
                        map.as_tagged(heap).set_validity_cell_sentinel(heap);
                        payload = ELEM_CLEAN;
                    }
                    ChainGuard::Cell(cell) => {
                        map.as_tagged(heap)
                            .set_validity_cell(heap, cell.as_tagged(heap));
                        payload = ELEM_CLEAN;
                    }
                    ChainGuard::Uncacheable => {}
                }
            }
            Handler::Smi(HandlerKind::IndexedString.encode(payload))
        } else if obj.is_array_exotic(heap) && map.as_tagged(heap).kind().is_dense_elements() {
            let holey = map.as_tagged(heap).kind().is_holey();
            let hole_miss = holey
                && obj.elements_array(heap).is_some_and(|elements| {
                    index < elements.len()
                        && elements.at(heap, index) == heap.known().the_hole.get(heap)
                });
            let allow_oob = (index >= obj.length() || hole_miss)
                && Prototype::chain_has_no_elements(heap, map.as_tagged(heap))
                && Prototype::attach_chain_cell(heap, scope, map);
            let payload = (i64::from(holey) * ELEM_HOLEY) | (i64::from(allow_oob) * ELEM_CLEAN);
            Handler::Smi(HandlerKind::Element.encode(payload))
        } else {
            return;
        };
        update_site(heap, scope, site, &map, &handler);
    }

    #[inline]
    pub fn probe_element_store<'h>(
        heap: &'h Heap,
        site: Site<Tagged<'h, FeedbackVector>>,
        receiver: Tagged<'h, Value>,
        index: usize,
        value: Tagged<'h, Value>,
    ) -> Option<Tagged<'h, Value>> {
        let obj = receiver.as_heap_object()?;
        let map = obj.map(heap);
        let handler = site.vector.probe_handler(heap, site.slot, map)?;
        let encoded = handler.to_i64()?;
        if (encoded & 0xff) != HandlerKind::ElementStore as i64 {
            return None;
        }
        let payload = encoded >> 8;
        let elements = obj.elements_array(heap)?;
        if index > obj.length() || index >= elements.len() {
            return None;
        }
        let valid_chain = || map.is_prototype_validity_cell_valid(heap);
        let append = index == obj.length();
        let can_grow = payload & STORE_GROW != 0;
        if append && (!can_grow || !map.length_writable(heap) || !valid_chain()) {
            return None;
        }
        let holey = payload & ELEM_HOLEY != 0;
        let clean = payload & ELEM_CLEAN != 0;
        if !append
            && holey
            && elements.at(heap, index) == heap.known().the_hole.get(heap)
            && (!clean || !valid_chain())
        {
            return None;
        }
        elements.set(heap, index, value);
        if append {
            obj.length
                .set(heap, obj.erase(), Smi::new((index + 1) as i64));
        }
        Prototype::invalidate(heap, map, MapKind::NONE);
        Some(value)
    }

    pub fn record_element_store(
        heap: &mut Heap,
        scope: &HandleScope<'_>,
        site: Site<Handle<'_, FeedbackVector>>,
        receiver: Handle<'_, Value>,
        grew: bool,
    ) {
        let Some(obj) = receiver.as_tagged(heap).as_heap_object() else {
            return;
        };
        if !obj.is_array_exotic(heap) || !obj.map(heap).kind().is_dense_elements() {
            return;
        }
        let map = scope.handle(obj.map(heap));
        let holey = map.as_tagged(heap).kind().is_holey();
        let clean = Prototype::chain_has_no_elements(heap, map.as_tagged(heap))
            && Prototype::attach_chain_cell(heap, scope, map);
        let payload = (i64::from(holey) * ELEM_HOLEY)
            | (i64::from(clean) * ELEM_CLEAN)
            | (i64::from(clean && grew) * STORE_GROW);
        let handler = Handler::Smi(HandlerKind::ElementStore.encode(payload));
        update_site(heap, scope, site, &map, &handler);
    }

    /// Probe a cached Kette custom `[]` or `[]=` index method when `receiver`
    /// has no own element at `index`.
    #[inline]
    pub fn probe_index_method<'h>(
        heap: &'h Heap,
        site: Site<Tagged<'h, FeedbackVector>>,
        receiver: Tagged<'h, Value>,
        index: usize,
        is_store: bool,
    ) -> Option<Tagged<'h, Value>> {
        let obj = receiver.as_heap_object()?;
        if obj.element_value(heap, index).is_some() {
            return None;
        }
        let handler = site.vector.probe_handler(heap, site.slot, obj.map(heap))?;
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
        let (kind, offset) = HandlerKind::decode(dh.smi_handler(heap))?;
        if kind != expected {
            return None;
        }
        let holder = dh.data(heap, 0).as_strong()?.get_as::<Object>(heap)?;
        Some(holder.slot(heap, offset as usize).get(heap))
    }

    /// Record a Kette indexed load site (dense array/string or custom `[]` method).
    pub fn record_indexed_load(
        heap: &mut Heap,
        scope: &HandleScope<'_>,
        site: Site<Handle<'_, FeedbackVector>>,
        receiver: Handle<'_, Value>,
        index: usize,
    ) {
        let recv = receiver.as_tagged(heap);
        let Some(obj) = recv.as_heap_object() else {
            return;
        };
        if recv.get_as::<DenseString>(heap).is_some() || obj.is_array_exotic(heap) {
            Self::record_element_load(heap, scope, site, receiver, index);
            return;
        }
        let obj = scope.handle(obj);
        record_index_method(heap, scope, site, obj, false);
    }

    /// Record a Kette custom `[]=` index store method on a non-array receiver.
    pub fn record_indexed_store(
        heap: &mut Heap,
        scope: &HandleScope<'_>,
        site: Site<Handle<'_, FeedbackVector>>,
        receiver: Handle<'_, Value>,
    ) {
        let Some(obj) = receiver.as_tagged(heap).as_heap_object() else {
            return;
        };
        if obj.is_array_exotic(heap) {
            return;
        }
        let obj = scope.handle(obj);
        record_index_method(heap, scope, site, obj, true);
    }

    /// The method/value reached by a monomorphic named load site (for introspection tools).
    pub fn load_site_value<'h>(
        heap: &'h Heap,
        site: Site<Tagged<'h, FeedbackVector>>,
    ) -> Option<Tagged<'h, Value>> {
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

#[cold]
#[inline(never)]
fn probe_load_poly_tail<'h>(
    heap: &'h Heap,
    pairs: Tagged<'h, WeakFixedArray>,
    map: Tagged<'h, Map>,
    obj: Tagged<'h, Object>,
) -> LoadProbe<'h> {
    let len = pairs.len();
    let mut i = 4;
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
    pairs: Tagged<'h, WeakFixedArray>,
    map: Tagged<'h, Map>,
    recv: Tagged<'h, Object>,
    value: Tagged<'h, Value>,
) -> bool {
    let len = pairs.len();
    let mut i = 4;
    while i + 1 < len {
        if pairs.get(heap, i).is_weak_ref_to(map) {
            let handler = pairs.get(heap, i + 1);
            if let Some(v) = handler.to_i64() {
                if (v & 0xff) == HandlerKind::Field as i64 {
                    recv.slot(heap, (v >> 8) as usize)
                        .set(heap, recv.erase(), value);
                    return true;
                }
                return false;
            }
            return probe_store_fast_transition(heap, recv, value, handler);
        }
        i += 2;
    }
    false
}

#[cold]
#[inline(never)]
fn probe_store_fast_transition<'h>(
    heap: &'h Heap,
    recv: Tagged<'h, Object>,
    value: Tagged<'h, Value>,
    handler: Tagged<'h, MaybeWeak<Value>>,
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
    resolved.try_apply(heap, recv, Some(value), MapKind::NONE)
}

#[cold]
#[inline(never)]
fn probe_store_cold<'h>(
    heap: &'h Heap,
    handler: Tagged<'h, MaybeWeak<Value>>,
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
    match HandlerKind::decode(dh.smi_handler(heap)) {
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
    pair: Tagged<'h, AccessorPair>,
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

fn accessor_load_probe<'h>(heap: &'h Heap, pair: Tagged<'h, AccessorPair>) -> LoadProbe<'h> {
    let getter = pair.get.get(heap);
    if getter == heap.known().undefined.get(heap) {
        LoadProbe::Value(getter)
    } else {
        LoadProbe::Getter(getter)
    }
}

#[inline]
fn apply_data_handler<'h>(heap: &'h Heap, dh: Tagged<'h, DataHandler>) -> LoadProbe<'h> {
    if !dh.is_cell_valid(heap) {
        return LoadProbe::Miss;
    }
    let Some((kind, payload)) = HandlerKind::decode(dh.smi_handler(heap)) else {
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
    receiver: Tagged<'h, Object>,
    handler: Tagged<'h, MaybeWeak<Value>>,
) -> LoadProbe<'h> {
    if !handler.is_ptr() {
        return match HandlerKind::decode(handler) {
            Some((HandlerKind::Field, payload)) => {
                LoadProbe::Value(receiver.slot(heap, payload as usize).get(heap))
            }
            Some((HandlerKind::ArrayLength, _)) => {
                LoadProbe::Value(receiver.length.get(heap).erase())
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
    data: &[Handle<'s, Value>],
) -> Handler<'s> {
    let cell = match Prototype::chain_guard(heap, scope, *guard_map) {
        ChainGuard::Uncacheable => return Handler::Smi(HandlerKind::Slow.encode(0)),
        ChainGuard::Empty if data.is_empty() => return Handler::Smi(smi_handler),
        ChainGuard::Empty => None,
        ChainGuard::Cell(cell) => Some(cell),
    };
    let dh = heap.allocate_token_enter_heap(DataHandler::layout_for(data.len()), |token, heap| {
        let validity_cell = cell.map(|c| c.as_tagged(heap));
        let words: Vec<Tagged<'_, MaybeWeak<Value>>> = data
            .iter()
            .map(|w| w.as_tagged(heap).erase().as_weak())
            .collect();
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
        let vec_t = site.vector.as_tagged(heap);
        let snap = vec_t.read_pair(heap, site.slot);
        if let Some(current) = snap
            .state
            .is_weak_ptr()
            .then(|| snap.state.as_strong())
            .flatten()
        {
            if current.ptr_eq(map.as_tagged(heap)) {
                if !HandlerKind::decode(snap.handler).is_some_and(|(k, _)| k == HandlerKind::Slow) {
                    vec_t.set_handler_if_mono(
                        heap,
                        site.slot,
                        map.as_tagged(heap),
                        handler.word(heap),
                    );
                }
                return;
            }
            let arr = heap.allocate_token_enter_heap(
                WeakFixedArray::<Value>::layout_for(4),
                |token, heap| {
                    let snap = site.vector.as_tagged(heap).read_pair(heap, site.slot);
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
                        map.as_tagged(heap).erase().as_weak(),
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
                    .as_tagged(heap)
                    .set_poly(heap, site.slot, arr.as_tagged(heap));
                return;
            }
        } else if let Some(strong) = snap.state.as_strong() {
            if strong == heap.known().megamorphic_symbol.get(heap) {
                return;
            }
            if let Some(pairs) = strong.get_as::<WeakFixedArray>(heap) {
                let pairs = scope.handle(pairs);
                let pairs_t = pairs.as_tagged(heap);
                let (mut found, mut live, mut i) = (false, 0usize, 0usize);
                while i + 1 < pairs_t.len() {
                    if let Some(m) = pairs_t.get(heap, i).as_strong() {
                        found |= m.ptr_eq(map.as_tagged(heap));
                        live += 1;
                    }
                    i += 2;
                }
                if !found && live >= MAX_POLYMORPHIC_ENTRIES {
                    site.vector.as_tagged(heap).set_megamorphic(heap, site.slot);
                    return;
                }
                let new_len = 2 * (live + 1);
                let arr = heap.allocate_token_enter_heap(
                    WeakFixedArray::<Value>::layout_for(new_len),
                    |token, heap| {
                        let pairs_t = pairs.as_tagged(heap);
                        let mut words = Vec::with_capacity(new_len);
                        let (mut replaced, mut i) = (false, 0usize);
                        while i + 1 < pairs_t.len() {
                            if let Some(m) = pairs_t.get(heap, i).as_strong() {
                                words.push(m.as_weak());
                                if !replaced && m.ptr_eq(map.as_tagged(heap)) {
                                    words.push(handler.word(heap));
                                    replaced = true;
                                } else {
                                    words.push(pairs_t.get(heap, i + 1));
                                }
                            }
                            i += 2;
                        }
                        if !replaced {
                            words.push(map.as_tagged(heap).erase().as_weak());
                            words.push(handler.word(heap));
                        }
                        let arr =
                            token.allocate::<WeakFixedArray>(WeakFixedArrayInit { values: &words });
                        token.discard_remaining();
                        scope.handle(arr)
                    },
                );
                site.vector
                    .as_tagged(heap)
                    .set_poly(heap, site.slot, arr.as_tagged(heap));
                return;
            }
        }
        if site.vector.as_tagged(heap).set_mono(
            heap,
            site.slot,
            map.as_tagged(heap),
            handler.word(heap),
        ) {
            return;
        }
    }
}

fn record_index_method(
    heap: &mut Heap,
    scope: &HandleScope<'_>,
    site: Site<Handle<'_, FeedbackVector>>,
    obj: Handle<'_, Object>,
    is_store: bool,
) {
    let obj_ref = obj.as_tagged(heap);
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
    if !holder.map(heap).kind().kind().is_receiver()
        || !Prototype::chain_has_no_elements(heap, map.as_tagged(heap))
    {
        return;
    }
    let holder = scope.handle(holder.erase());
    let handler = guarded(heap, scope, &map, kind.encode(offset as i64), &[holder]);
    update_site(heap, scope, site, &map, &handler);
}
