//! Map transitions and receiver shape updates.

use crate::prototype::Prototype;
use crate::{
    AccessorPair, AccessorPairInit, Compare, Dynamic, ElementsKind, FixedArray, Handle,
    HandleScope, Heap, HeapRef, HoleArrayInit, HoleWeakArrayInit, Map, MapInit, MapKind, Name,
    Object, PartialDescriptor, RawValue, SlotDescriptor, SlotFlags, SlotName, Smi, TransitionArray,
    Value, WeakFixedArray,
};
use core::{hint, sync::atomic::Ordering};

#[repr(i64)]
#[derive(Clone, Copy)]
enum SpecialKey {
    Prototype = -1,
    Elements = -2,
    PreventExtensions = -3,
    Freeze = -4,
    FreezeByRef = -5,
}

#[derive(Clone, Copy)]
pub enum Row<V> {
    Data,
    Accessor { get: V, set: V },
    Native(V),
}

#[derive(Clone, Copy)]
pub enum Edit<N, V> {
    Add {
        name: N,
        flags: SlotFlags,
        row: Row<V>,
    },
    Replace {
        index: usize,
        flags: SlotFlags,
        row: Row<V>,
    },
    Remove {
        index: usize,
    },
    Prototype(V),
    Elements(ElementsKind),
    PreventExtensions,
    Freeze {
        by_ref: bool,
    },
}

impl<N, V> Edit<N, V> {
    #[inline(always)]
    fn plan_slots(&self, source: HeapRef<'_, Map>) -> Slots {
        let old_slot = match self {
            Self::Replace { index, .. } | Self::Remove { index } => {
                let row = source.descriptor(*index);
                (!row.flags().is_accessor()).then(|| row.offset())
            }
            _ => None,
        };
        match self {
            Self::Add { row: Row::Data, .. } | Self::Replace { row: Row::Data, .. } => {
                Slots::Store {
                    offset: old_slot.unwrap_or(source.value_slot_count()),
                }
            }
            _ => old_slot.map_or(Slots::Unchanged, |offset| Slots::Remove { offset }),
        }
    }
}

impl<'h> Row<Value<'h>> {
    #[inline(always)]
    fn matches(self, heap: &Heap, flags: SlotFlags, row: &SlotDescriptor) -> bool {
        if row.flags() != flags {
            return false;
        }
        match self {
            Self::Data => true,
            Self::Native(info) => row.value.get(heap).ptr_eq(info),
            Self::Accessor { get, set } => row
                .value
                .get(heap)
                .cast::<AccessorPair>(heap)
                .is_some_and(|p| p.get.get(heap).ptr_eq(get) && p.set.get(heap).ptr_eq(set)),
        }
    }
}

impl<'s> Edit<Handle<'s, SlotName>, Handle<'s, Dynamic>> {
    #[inline]
    fn get<'h>(self, heap: &'h Heap) -> Edit<Name<'h>, Value<'h>> {
        let map_row = |row: Row<Handle<'s, Dynamic>>| match row {
            Row::Data => Row::Data,
            Row::Accessor { get, set } => Row::Accessor {
                get: get.get(heap),
                set: set.get(heap),
            },
            Row::Native(info) => Row::Native(info.get(heap)),
        };
        match self {
            Self::Add { name, flags, row } => Edit::Add {
                name: name.get(heap),
                flags,
                row: map_row(row),
            },
            Self::Replace { index, flags, row } => Edit::Replace {
                index,
                flags,
                row: map_row(row),
            },
            Self::Remove { index } => Edit::Remove { index },
            Self::Prototype(proto) => Edit::Prototype(proto.get(heap)),
            Self::Elements(kind) => Edit::Elements(kind),
            Self::PreventExtensions => Edit::PreventExtensions,
            Self::Freeze { by_ref } => Edit::Freeze { by_ref },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slots {
    Unchanged,
    Store { offset: usize },
    Remove { offset: usize },
}

#[derive(Clone, Copy)]
pub struct Resolved<M> {
    pub target: M,
    pub slots: Slots,
}

impl Resolved<HeapRef<'_, Map>> {
    #[inline]
    pub fn try_apply(
        self,
        heap: &Heap,
        receiver: HeapRef<'_, Object>,
        value: Option<Value<'_>>,
        propagate: MapKind,
    ) -> bool {
        let old_map = receiver.map(heap);
        match self.slots {
            Slots::Unchanged => {}
            Slots::Store { offset } => {
                let array = receiver.slots(heap);
                if offset >= array.len() {
                    return false;
                }
                array.set(heap, offset, value.expect("store transition needs a value"));
            }
            Slots::Remove { offset } => {
                let used = old_map.value_slot_count();
                let array = receiver.slots(heap);
                for i in offset..used - 1 {
                    array.set(heap, i, array.at(heap, i + 1));
                }
                array.set(heap, used - 1, heap.known().the_hole.get(heap).erase());
            }
        }
        if old_map.is_prototype() {
            self.target.mark_prototype(heap);
        }
        Prototype::invalidate(heap, old_map, propagate);
        receiver.header.set_map(heap, receiver, self.target);
        true
    }
}

pub struct Transition;

impl Transition {
    #[inline(always)]
    pub fn lookup<'h>(
        heap: &'h Heap,
        source: HeapRef<'h, Map>,
        edit: Edit<Name<'h>, Value<'h>>,
    ) -> Option<Resolved<HeapRef<'h, Map>>> {
        let table = source.transition_array(heap)?;
        let count = AppendState::load(table).count();
        let target = find_in_table(heap, source, table, count, edit)?;
        Some(Resolved {
            target,
            slots: edit.plan_slots(source),
        })
    }

    pub fn derive<'s>(
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        source: Handle<'s, Map>,
        edit: Edit<Handle<'s, SlotName>, Handle<'s, Dynamic>>,
    ) -> Resolved<Handle<'s, Map>> {
        let slots = edit.plan_slots(source.get(heap));
        let property_row = match edit {
            Edit::Add { flags, row, .. } | Edit::Replace { flags, row, .. } => {
                let value = match row {
                    Row::Data => {
                        let Slots::Store { offset } = slots else {
                            unreachable!()
                        };
                        scope.handle(Smi::new(offset as i64).into_value())
                    }
                    Row::Accessor { get, set } => heap
                        .alloc_handle(scope, AccessorPairInit { get, set })
                        .erase(),
                    Row::Native(info) => info,
                };
                Some((flags, value))
            }
            _ => None,
        };

        let source_ref = source.get(heap);
        debug_assert!(
            !source_ref.kind().is_frozen()
                || (matches!(edit, Edit::Freeze { by_ref: false })
                    && source_ref.kind().is_by_ref()),
            "frozen maps cannot transition"
        );
        let vtable = source_ref.vtable();
        let mut kind = source_ref.kind();
        let mut prototype = scope.handle(source_ref.prototype.get_acquire(heap));
        let mut rows = Vec::with_capacity(
            source_ref.descriptor_count() + usize::from(matches!(edit, Edit::Add { .. })),
        );
        for (index, row) in source_ref.descriptors().iter().enumerate() {
            if matches!(edit, Edit::Remove { index: removed } if removed == index) {
                continue;
            }
            let (mut flags, value) = match edit {
                Edit::Replace {
                    index: replaced, ..
                } if replaced == index => property_row.unwrap(),
                _ => {
                    let value = if let Slots::Remove { offset } = slots
                        && !row.flags().is_accessor()
                        && row.offset() > offset
                    {
                        scope.handle(Smi::new((row.offset() - 1) as i64).into_value())
                    } else {
                        scope.handle(row.value.get(heap))
                    };
                    (row.flags(), value)
                }
            };
            if matches!(edit, Edit::Freeze { .. }) {
                flags = flags.difference(SlotFlags::WRITABLE | SlotFlags::CONFIGURABLE);
            }
            rows.push((scope.handle(row.name(heap)), flags, value));
        }
        match edit {
            Edit::Add { name, .. } => {
                let (flags, value) = property_row.unwrap();
                rows.push((name, flags, value));
            }
            Edit::Prototype(proto) => {
                prototype = proto;
                kind = kind.difference(MapKind::CALLABLE_PARENT | MapKind::MULTI_PARENT);
                if proto.get(heap).cast::<FixedArray>(heap).is_some() {
                    kind = kind.union(MapKind::MULTI_PARENT);
                }
            }
            Edit::Elements(elements) => kind = kind.with_elements(elements),
            Edit::PreventExtensions => kind = kind.difference(MapKind::EXTENDABLE),
            Edit::Freeze { by_ref } => {
                kind = kind
                    .difference(MapKind::EXTENDABLE | MapKind::BY_REF)
                    .union(MapKind::FROZEN);
                if by_ref {
                    kind = kind.union(MapKind::BY_REF);
                }
            }
            Edit::Replace { .. } | Edit::Remove { .. } => {}
        }
        let target = heap.alloc_handle(
            scope,
            MapInit {
                vtable,
                kind,
                internal_slots: source_ref.internal_slot_count(),
                prototype,
                descriptors: &rows,
            },
        );
        if matches!(edit, Edit::Prototype(_)) {
            target.get(heap).sync_parent_flags(heap);
        }
        Resolved { target, slots }
    }

    pub fn install<'s>(
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        source: Handle<'s, Map>,
        edit: Edit<Handle<'s, SlotName>, Handle<'s, Dynamic>>,
    ) -> Resolved<Handle<'s, Map>> {
        if let Some(hit) = Self::lookup(heap, source.get(heap), edit.get(heap)) {
            if source.get(heap).is_prototype() {
                hit.target.mark_prototype(heap);
            }
            return Resolved {
                target: scope.handle(hit.target),
                slots: hit.slots,
            };
        }
        let candidate = Self::derive(heap, scope, source, edit);
        let child = candidate.target.get(heap);
        child.pred.set_release(heap, child, Some(source.get(heap)));
        let mut spare: Option<Handle<'_, WeakFixedArray>> = None;
        loop {
            let source_ref = source.get(heap);
            let anchored_edit = edit.get(heap);
            let current = source_ref.transition_array(heap);
            let key = edge_key(heap, source_ref, anchored_edit);
            let child = candidate.target.get(heap);
            let mut count = 0;
            if let Some(table) = current {
                let state = AppendState::load(table);
                if state.0 < 0 {
                    hint::spin_loop();
                    continue;
                }
                count = state.count();
                if let Some(winner) = find_in_table(heap, source_ref, table, count, anchored_edit) {
                    if source_ref.is_prototype() {
                        winner.mark_prototype(heap);
                    }
                    return Resolved {
                        target: scope.handle(winner),
                        slots: candidate.slots,
                    };
                }
                if count < table.capacity() {
                    if state.claim(table) {
                        write_entry(heap, table, count, key, child);
                        AppendState::publish(table, count + 1);
                        return candidate;
                    }
                    continue;
                }
            }

            let fresh = spare.map(|h| TransitionArray::new(h.get(heap)));
            let Some(fresh) = fresh.filter(|t| t.capacity() > count) else {
                let capacity = count + 1 + (count / 4).max(1);
                spare = Some(heap.alloc_handle(
                    scope,
                    HoleWeakArrayInit {
                        len: TransitionArray::HEADER + 2 * capacity,
                    },
                ));
                continue;
            };
            let mut live = 0;
            if let Some(old) = current {
                for i in 0..count {
                    let Some(target) = old.target(heap, i) else {
                        continue;
                    };
                    let stored = old.key(heap, i);
                    let stored_key = match stored.to_i64() {
                        Some(n) => Smi::new(n).into_value(),
                        None => stored.as_strong().expect("live edge has a strong key"),
                    };
                    write_entry(heap, fresh, live, stored_key, target);
                    live += 1;
                }
            }
            write_entry(heap, fresh, live, key, child);
            AppendState::publish(fresh, live + 1);
            if source_ref
                .transitions
                .publish(heap, source_ref, current.map(|t| t.array()), fresh.array())
                .is_ok()
            {
                return candidate;
            }
            spare = None;
        }
    }

    pub fn apply(
        heap: &mut Heap,
        scope: &HandleScope<'_>,
        receiver: Handle<'_, Object>,
        resolved: Resolved<Handle<'_, Map>>,
        value: Option<Handle<'_, Dynamic>>,
        propagate: MapKind,
    ) {
        let fast = Resolved {
            target: resolved.target.get(heap),
            slots: resolved.slots,
        };
        if fast.try_apply(
            heap,
            receiver.get(heap),
            value.map(|v| v.get(heap)),
            propagate,
        ) {
            return;
        }
        let Slots::Store { offset } = resolved.slots else {
            unreachable!("only Store transitions can exceed slot capacity");
        };
        let grown = heap.alloc_handle(
            scope,
            HoleArrayInit {
                len: offset + 1 + Map::SLACK_MARGIN,
            },
        );
        let receiver = receiver.get(heap);
        let old_map = receiver.map(heap);
        let old = receiver.slots(heap);
        let new = grown.get(heap);
        for i in 0..old.len() {
            new.set(heap, i, old.at(heap, i));
        }
        new.set(
            heap,
            offset,
            value.expect("store transition needs a value").get(heap),
        );
        receiver.slots.set(heap, receiver, new);
        let target = resolved.target.get(heap);
        if old_map.is_prototype() {
            target.mark_prototype(heap);
        }
        Prototype::invalidate(heap, old_map, propagate);
        receiver.header.set_map(heap, receiver, target);
    }

    pub fn apply_edit<'s>(
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        receiver: Handle<'_, Object>,
        edit: Edit<Handle<'s, SlotName>, Handle<'s, Dynamic>>,
        value: Option<Handle<'_, Dynamic>>,
        propagate: MapKind,
    ) -> Resolved<Handle<'s, Map>> {
        let obj = receiver.get(heap);
        if let Some(hit) = Self::lookup(heap, obj.map(heap), edit.get(heap))
            && hit.try_apply(heap, obj, value.map(|v| v.get(heap)), propagate)
        {
            return Resolved {
                target: scope.handle(hit.target),
                slots: hit.slots,
            };
        }
        let source = scope.handle(receiver.get(heap).map(heap));
        let resolved = Self::install(heap, scope, source, edit);
        Self::apply(heap, scope, receiver, resolved, value, propagate);
        resolved
    }

    pub fn is_compatible_property_descriptor(
        heap: &Heap,
        extensible: bool,
        desc: &PartialDescriptor<'_>,
        current: Option<&PartialDescriptor<'_>>,
    ) -> bool {
        let Some(current) = current else {
            return extensible;
        };
        if current.configurable != Some(false) {
            return true;
        }
        if desc.configurable == Some(true) {
            return false;
        }
        if let Some(e) = desc.enumerable
            && e != current.enumerable.unwrap_or(false)
        {
            return false;
        }
        let cur_is_data = current.is_data_descriptor();
        if !desc.is_generic_descriptor() && desc.is_data_descriptor() != cur_is_data {
            return false;
        }
        let undefined = heap.known().undefined.get(heap).erase();
        if cur_is_data && desc.is_data_descriptor() {
            if current.writable != Some(true) {
                if desc.writable == Some(true) {
                    return false;
                }
                if let Some(v) = desc.value
                    && !Compare::same_value(
                        heap,
                        v.get(heap),
                        current.value.map_or(undefined, |w| w.get(heap)),
                    )
                {
                    return false;
                }
            }
        } else if !cur_is_data && desc.is_accessor_descriptor() {
            if let Some(g) = desc.get
                && !Compare::same_value(
                    heap,
                    g.get(heap),
                    current.get.map_or(undefined, |h| h.get(heap)),
                )
            {
                return false;
            }
            if let Some(s) = desc.set
                && !Compare::same_value(
                    heap,
                    s.get(heap),
                    current.set.map_or(undefined, |h| h.get(heap)),
                )
            {
                return false;
            }
        }
        true
    }
}

#[inline(always)]
fn edge_key<'h>(
    heap: &'h Heap,
    source: HeapRef<'h, Map>,
    edit: Edit<Name<'h>, Value<'h>>,
) -> Value<'h> {
    match edit {
        Edit::Add { name, .. } => name.erase(),
        Edit::Replace { index, .. } | Edit::Remove { index } => {
            source.descriptor(index).name(heap).erase()
        }
        Edit::Prototype(_) => Smi::new(SpecialKey::Prototype as i64).into_value(),
        Edit::Elements(_) => Smi::new(SpecialKey::Elements as i64).into_value(),
        Edit::PreventExtensions => Smi::new(SpecialKey::PreventExtensions as i64).into_value(),
        Edit::Freeze { by_ref: false } => Smi::new(SpecialKey::Freeze as i64).into_value(),
        Edit::Freeze { by_ref: true } => Smi::new(SpecialKey::FreezeByRef as i64).into_value(),
    }
}

#[inline(always)]
fn find_in_table<'h>(
    heap: &'h Heap,
    source: HeapRef<'h, Map>,
    table: TransitionArray<'h>,
    count: usize,
    edit: Edit<Name<'h>, Value<'h>>,
) -> Option<HeapRef<'h, Map>> {
    let key_word = edge_key(heap, source, edit).raw().raw_address_word();
    let rows = source.descriptor_count();
    let array = table.array();
    for i in 0..count {
        let slot = TransitionArray::HEADER + 2 * i;
        if array.get(heap, slot).raw().raw_address_word() != key_word {
            continue;
        }
        let Some(target) = array
            .element_slot(slot + 1)
            .get_strong(heap)
            .and_then(|v| v.cast::<Map>(heap))
        else {
            continue;
        };
        let matches = match edit {
            Edit::Add { flags, row, .. } => {
                target.descriptor_count() == rows + 1
                    && row.matches(heap, flags, target.descriptor(rows))
            }
            Edit::Replace { index, flags, row } => {
                target.descriptor_count() == rows
                    && row.matches(heap, flags, target.descriptor(index))
            }
            Edit::Remove { .. } => target.descriptor_count() == rows - 1,
            Edit::Prototype(proto) => target.prototype.get_acquire(heap).ptr_eq(proto),
            Edit::Elements(kind) => target.kind().elements() == kind,
            Edit::PreventExtensions => !target.kind().is_extendable(),
            Edit::Freeze { by_ref } => {
                target.kind().is_frozen() && target.kind().is_by_ref() == by_ref
            }
        };
        if matches {
            return Some(target);
        }
    }
    None
}

struct AppendState(i64);

impl AppendState {
    const INDEX: usize = TransitionArray::HEADER - 1;

    #[inline(always)]
    fn load(table: TransitionArray<'_>) -> Self {
        let word = table
            .array()
            .element_slot(Self::INDEX)
            .as_raw()
            .load_atomic(Ordering::Acquire);
        debug_assert!(RawValue::from_bits(word).is_smi());
        Self((word as i64) >> 1)
    }

    #[inline(always)]
    fn count(&self) -> usize {
        if self.0 < 0 {
            !self.0 as usize
        } else {
            self.0 as usize
        }
    }

    fn claim(&self, table: TransitionArray<'_>) -> bool {
        debug_assert!(self.0 >= 0);
        table
            .array()
            .element_slot(Self::INDEX)
            .as_raw()
            .compare_exchange(
                Smi::new(self.0).encode().to_bits(),
                Smi::new(!self.0).encode().to_bits(),
                Ordering::AcqRel,
                Ordering::Relaxed,
            )
            .is_ok()
    }

    fn publish(table: TransitionArray<'_>, count: usize) {
        table
            .array()
            .element_slot(Self::INDEX)
            .as_raw()
            .store_atomic(Smi::new(count as i64).encode().to_bits(), Ordering::Release);
    }
}

fn write_entry(
    heap: &Heap,
    table: TransitionArray<'_>,
    index: usize,
    key: Value<'_>,
    target: HeapRef<'_, Map>,
) {
    let array = table.array();
    let slot = TransitionArray::HEADER + 2 * index;
    array.set(heap, slot, key.as_maybe_weak());
    array.set(heap, slot + 1, target.erase().as_weak());
}
