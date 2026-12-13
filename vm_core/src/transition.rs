//! Map transitions and receiver shape updates.
//!
//! `Transition::lookup` is lock-free and handle-free (`&Heap`).
//! `Transition::install` derives once and appends in place via `AppendState`,
//! or CAS-publishes a replacement table when full. `Transition::apply_edit`,
//! `Transition::apply`, and `Resolved::try_apply` own all receiver slot/map updates.

use crate::prototype::Prototype;
use crate::{
    AccessorPair, Compare, ElementsKind, FixedArray, Handle, HandleScope, Heap, Map, MapInit,
    MapKind, Object, PartialDescriptor, SlotDescriptor, SlotFlags, SlotName, Smi, Tagged,
    TransitionArray, Value, WeakFixedArray,
};
use core::{hint, sync::atomic::Ordering};

#[repr(i64)]
#[derive(Clone, Copy)]
enum SpecialKey {
    Prototype = -1,
    Elements = -2,
    PreventExtensions = -3,
}

/// Map-visible descriptor payload. Data values live on receivers, not maps.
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
}

impl<N, V> Edit<N, V> {
    #[inline(always)]
    fn plan_slots(&self, source: Tagged<'_, Map>) -> Slots {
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

impl<'h> Row<Tagged<'h, Value>> {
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
                .get_as::<AccessorPair>(heap)
                .is_some_and(|p| p.get.get(heap).ptr_eq(get) && p.set.get(heap).ptr_eq(set)),
        }
    }
}

impl<'s> Edit<Handle<'s, SlotName>, Handle<'s, Value>> {
    #[inline]
    fn as_tagged<'h>(self, heap: &'h Heap) -> Edit<Tagged<'h, SlotName>, Tagged<'h, Value>> {
        let map_row = |row: Row<Handle<'s, Value>>| match row {
            Row::Data => Row::Data,
            Row::Accessor { get, set } => Row::Accessor {
                get: get.as_tagged(heap),
                set: set.as_tagged(heap),
            },
            Row::Native(info) => Row::Native(info.as_tagged(heap)),
        };
        match self {
            Self::Add { name, flags, row } => Edit::Add {
                name: name.as_tagged(heap),
                flags,
                row: map_row(row),
            },
            Self::Replace { index, flags, row } => Edit::Replace {
                index,
                flags,
                row: map_row(row),
            },
            Self::Remove { index } => Edit::Remove { index },
            Self::Prototype(proto) => Edit::Prototype(proto.as_tagged(heap)),
            Self::Elements(kind) => Edit::Elements(kind),
            Self::PreventExtensions => Edit::PreventExtensions,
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

impl Resolved<Tagged<'_, Map>> {
    /// Apply a transition without allocating. Returns `false` only when
    /// `Slots::Store` needs more slot capacity.
    #[inline]
    pub fn try_apply(
        self,
        heap: &Heap,
        receiver: Tagged<'_, Object>,
        value: Option<Tagged<'_, Value>>,
        propagate: MapKind,
    ) -> bool {
        let old_map = receiver.map(heap);
        let host = receiver.erase();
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
        Prototype::invalidate(heap, old_map, propagate);
        receiver.header.set_map(heap, host, self.target);
        true
    }
}

pub struct Transition;

impl Transition {
    #[inline(always)]
    pub fn lookup<'h>(
        heap: &'h Heap,
        source: Tagged<'h, Map>,
        edit: Edit<Tagged<'h, SlotName>, Tagged<'h, Value>>,
    ) -> Option<Resolved<Tagged<'h, Map>>> {
        let table = source.transition_array(heap)?;
        let count = AppendState::load(table).count();
        let target = find_in_table(heap, source, table, count, edit)?;
        Some(Resolved {
            target,
            slots: edit.plan_slots(source),
        })
    }

    /// Derive a private target map without publishing a transition edge.
    pub fn derive<'s>(
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        source: Handle<'s, Map>,
        edit: Edit<Handle<'s, SlotName>, Handle<'s, Value>>,
    ) -> Resolved<Handle<'s, Map>> {
        let slots = edit.plan_slots(source.as_tagged(heap));
        let property_row = match edit {
            Edit::Add { flags, row, .. } | Edit::Replace { flags, row, .. } => {
                let value = match row {
                    Row::Data => {
                        let Slots::Store { offset } = slots else {
                            unreachable!()
                        };
                        scope.handle(Smi::new(offset as i64))
                    }
                    Row::Accessor { get, set } => heap
                        .allocate_handle::<AccessorPair>((get, set), scope)
                        .erase(),
                    Row::Native(info) => info,
                };
                Some((flags, value))
            }
            _ => None,
        };

        let source_ref = source.as_tagged(heap);
        let mut kind = source_ref.kind();
        let mut prototype = scope.handle(source_ref.prototype.get(heap));
        let mut rows = Vec::with_capacity(
            source_ref.descriptor_count() + usize::from(matches!(edit, Edit::Add { .. })),
        );
        for (index, row) in source_ref.descriptors().iter().enumerate() {
            if matches!(edit, Edit::Remove { index: removed } if removed == index) {
                continue;
            }
            let (flags, value) = match edit {
                Edit::Replace {
                    index: replaced, ..
                } if replaced == index => property_row.unwrap(),
                _ => {
                    let value = if let Slots::Remove { offset } = slots
                        && !row.flags().is_accessor()
                        && row.offset() > offset
                    {
                        scope.handle(Smi::new((row.offset() - 1) as i64))
                    } else {
                        scope.handle(row.value.get(heap))
                    };
                    (row.flags(), value)
                }
            };
            rows.push((scope.handle(row.name(heap)), flags, value));
        }
        match edit {
            Edit::Add { name, .. } => {
                let (flags, value) = property_row.unwrap();
                rows.push((name, flags, value));
            }
            Edit::Prototype(proto) => {
                prototype = proto;
                kind = kind.without(MapKind::CALLABLE_PARENT.union(MapKind::MULTI_PARENT));
                if proto.as_tagged(heap).get_as::<FixedArray>(heap).is_some() {
                    kind = kind.union(MapKind::MULTI_PARENT);
                }
            }
            Edit::Elements(elements) => kind = kind.with_elements(elements),
            Edit::PreventExtensions => kind = kind.without(MapKind::EXTENDABLE),
            Edit::Replace { .. } | Edit::Remove { .. } => {}
        }
        let used = source_ref.value_slot_count();
        let value_slot_count = match slots {
            Slots::Store { offset } if offset == used => used + 1,
            Slots::Remove { .. } => used - 1,
            _ => used,
        };
        let target = heap.allocate_handle::<Map>(
            MapInit {
                kind,
                prototype,
                value_slot_count,
                descriptors: &rows,
            },
            scope,
        );
        if matches!(edit, Edit::Prototype(_)) {
            target.as_tagged(heap).sync_parent_flags(heap);
        }
        Resolved { target, slots }
    }

    /// Lookup or install `edit` on `source`. Builds at most once; concurrent
    /// writers for the same edit converge on one target map.
    pub fn install<'s>(
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        source: Handle<'s, Map>,
        edit: Edit<Handle<'s, SlotName>, Handle<'s, Value>>,
    ) -> Resolved<Handle<'s, Map>> {
        if let Some(hit) = Self::lookup(heap, source.as_tagged(heap), edit.as_tagged(heap)) {
            return Resolved {
                target: scope.handle(hit.target),
                slots: hit.slots,
            };
        }
        let candidate = Self::derive(heap, scope, source, edit);
        let child = candidate.target.as_tagged(heap);
        child.pred.set(heap, child.erase(), source.as_tagged(heap));
        let mut spare: Option<Handle<'_, WeakFixedArray>> = None;
        loop {
            let source_ref = source.as_tagged(heap);
            let tagged_edit = edit.as_tagged(heap);
            let expected = source_ref.transitions.load_word(heap);
            let current = source_ref.transition_array_from_word(heap, expected);
            let key = edge_key(heap, source_ref, tagged_edit);
            let child = candidate.target.as_tagged(heap);
            let mut count = 0;
            if let Some(table) = current {
                let state = AppendState::load(table);
                if state.0 < 0 {
                    hint::spin_loop();
                    continue;
                }
                count = state.count();
                if let Some(winner) = find_in_table(heap, source_ref, table, count, tagged_edit) {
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

            let fresh = spare.map(|h| TransitionArray::new(h.as_tagged(heap)));
            let Some(fresh) = fresh.filter(|t| t.capacity() > count) else {
                let capacity = count + 1 + (count / 4).max(1);
                spare =
                    Some(scope.handle(
                        heap.allocate_hole_weak_array(TransitionArray::HEADER + 2 * capacity),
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
                        Some(n) => Smi::new(n).into_tagged(),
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
                .publish(heap, source_ref.erase(), expected, fresh.array())
                .is_ok()
            {
                return candidate;
            }
            spare = None;
        }
    }

    /// Apply a resolved transition, growing `receiver.slots` with slack if needed.
    pub fn apply(
        heap: &mut Heap,
        scope: &HandleScope<'_>,
        receiver: Handle<'_, Object>,
        resolved: Resolved<Handle<'_, Map>>,
        value: Option<Handle<'_, Value>>,
        propagate: MapKind,
    ) {
        let fast = Resolved {
            target: resolved.target.as_tagged(heap),
            slots: resolved.slots,
        };
        if fast.try_apply(
            heap,
            receiver.as_tagged(heap),
            value.map(|v| v.as_tagged(heap)),
            propagate,
        ) {
            return;
        }
        let Slots::Store { offset } = resolved.slots else {
            unreachable!("only Store transitions can exceed slot capacity");
        };
        let grown = heap
            .allocate_hole_array(offset + 1 + Map::SLACK_MARGIN)
            .as_handle(scope);
        let receiver = receiver.as_tagged(heap);
        let old_map = receiver.map(heap);
        let old = receiver.slots(heap);
        let new = grown.as_tagged(heap);
        for i in 0..old.len() {
            new.set(heap, i, old.at(heap, i));
        }
        new.set(
            heap,
            offset,
            value
                .expect("store transition needs a value")
                .as_tagged(heap),
        );
        let host = receiver.erase();
        receiver.slots.set(heap, host, new);
        Prototype::invalidate(heap, old_map, propagate);
        receiver
            .header
            .set_map(heap, host, resolved.target.as_tagged(heap));
    }

    /// Lookup + apply in place on `&Heap`, falling back to `install` + `apply`.
    pub fn apply_edit<'s>(
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        receiver: Handle<'_, Object>,
        edit: Edit<Handle<'s, SlotName>, Handle<'s, Value>>,
        value: Option<Handle<'_, Value>>,
        propagate: MapKind,
    ) -> Resolved<Handle<'s, Map>> {
        let obj = receiver.as_tagged(heap);
        if let Some(hit) = Self::lookup(heap, obj.map(heap), edit.as_tagged(heap))
            && hit.try_apply(heap, obj, value.map(|v| v.as_tagged(heap)), propagate)
        {
            return Resolved {
                target: scope.handle(hit.target),
                slots: hit.slots,
            };
        }
        let source = scope.handle(receiver.as_tagged(heap).map(heap));
        let resolved = Self::install(heap, scope, source, edit);
        Self::apply(heap, scope, receiver, resolved, value, propagate);
        resolved
    }

    /// `IsCompatiblePropertyDescriptor ( Extensible, Desc, Current )`
    /// [ES 10.1.6.2](https://tc39.es/ecma262/#sec-iscompatiblepropertydescriptor)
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
                        v.as_tagged(heap),
                        current.value.map_or(undefined, |w| w.as_tagged(heap)),
                    )
                {
                    return false;
                }
            }
        } else if !cur_is_data && desc.is_accessor_descriptor() {
            if let Some(g) = desc.get
                && !Compare::same_value(
                    heap,
                    g.as_tagged(heap),
                    current.get.map_or(undefined, |h| h.as_tagged(heap)),
                )
            {
                return false;
            }
            if let Some(s) = desc.set
                && !Compare::same_value(
                    heap,
                    s.as_tagged(heap),
                    current.set.map_or(undefined, |h| h.as_tagged(heap)),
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
    source: Tagged<'h, Map>,
    edit: Edit<Tagged<'h, SlotName>, Tagged<'h, Value>>,
) -> Tagged<'h, Value> {
    match edit {
        Edit::Add { name, .. } => name.erase(),
        Edit::Replace { index, .. } | Edit::Remove { index } => {
            source.descriptor(index).name(heap).erase()
        }
        Edit::Prototype(_) => Smi::new(SpecialKey::Prototype as i64).into_tagged(),
        Edit::Elements(_) => Smi::new(SpecialKey::Elements as i64).into_tagged(),
        Edit::PreventExtensions => Smi::new(SpecialKey::PreventExtensions as i64).into_tagged(),
    }
}

#[inline(always)]
fn find_in_table<'h>(
    heap: &'h Heap,
    source: Tagged<'h, Map>,
    table: TransitionArray<'h>,
    count: usize,
    edit: Edit<Tagged<'h, SlotName>, Tagged<'h, Value>>,
) -> Option<Tagged<'h, Map>> {
    let key_word = edge_key(heap, source, edit).raw().raw_address_word();
    let rows = source.descriptor_count();
    let array = table.array();
    for i in 0..count {
        let slot = TransitionArray::HEADER + 2 * i;
        if array.element_slot(slot).raw().raw_address_word() != key_word {
            continue;
        }
        let Some(target) = array
            .element_slot(slot + 1)
            .get_strong(heap)
            .and_then(|v| v.get_as::<Map>(heap))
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
            Edit::Prototype(proto) => target.prototype.get(heap).ptr_eq(proto),
            Edit::Elements(kind) => target.kind().elements() == kind,
            Edit::PreventExtensions => !target.kind().is_extendable(),
        };
        if matches {
            return Some(target);
        }
    }
    None
}

// Idle is the nonnegative Smi count expected by STW compaction.
// Bitwise complement (!count) claims slot `count` while preserving `count()`.
struct AppendState(i64);

impl AppendState {
    const INDEX: usize = TransitionArray::HEADER - 1;

    #[inline(always)]
    fn load(table: TransitionArray<'_>) -> Self {
        let word = table
            .array()
            .element_slot(Self::INDEX)
            .load_word(Ordering::Acquire);
        debug_assert!(Value::from_bits(word).is_smi());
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
            .store_word(Smi::new(count as i64).encode().to_bits(), Ordering::Release);
    }
}

fn write_entry(
    heap: &Heap,
    table: TransitionArray<'_>,
    index: usize,
    key: Tagged<'_, Value>,
    target: Tagged<'_, Map>,
) {
    let array = table.array();
    let slot = TransitionArray::HEADER + 2 * index;
    array.set(heap, slot, key);
    array.set(heap, slot + 1, target.erase().as_weak());
}
