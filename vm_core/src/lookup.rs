//! Allocation-free property lookup (`&Heap`) and IC feedback summaries.

use crate::exotic::ExoticOps;
use crate::{
    AccessorInfo, AccessorPair, FixedArray, Handle, HandleScope, Heap, Key, Map, NativeIndex,
    Object, ProxyObject, Realm, SetApplied, SlotFlags, SlotName, StringOwn, Tagged, Value,
};

#[derive(Clone, Copy)]
pub enum LookupMode<'h> {
    Own,
    Chain { realm: Option<&'h Realm> },
}

#[derive(Clone, Copy)]
pub enum PropertyLocation {
    MapSlot { index: u32, offset: u32 },
    Dictionary(usize),
    Element(usize),
}

#[derive(Clone, Copy)]
pub enum PropertyKind<'h> {
    Data(Tagged<'h, Value>),
    Accessor(Tagged<'h, AccessorPair>),
    Native(Tagged<'h, AccessorInfo>),
}

#[derive(Clone, Copy)]
pub struct PropertyHit<'h> {
    pub holder: Tagged<'h, Object>,
    pub location: PropertyLocation,
    pub kind: PropertyKind<'h>,
    pub flags: SlotFlags,
}

pub enum Hit<'h> {
    Miss,
    Property(PropertyHit<'h>),
    StringOwn {
        holder: Tagged<'h, Value>,
        own: StringOwn,
    },
    Parent {
        holder: Tagged<'h, Object>,
        slot: usize,
        value: Tagged<'h, Value>,
    },
    Proxy(Tagged<'h, ProxyObject>),
}

/// Cacheable load summary captured before invoking any getter.
pub enum LoadFeedback<'s> {
    Field {
        holder: Handle<'s, Object>,
        offset: usize,
        own: bool,
    },
    ArrayLength,
    Accessor {
        pair: Handle<'s, AccessorPair>,
        own: bool,
    },
    NativeGetter {
        info: Handle<'s, Value>,
    },
    Parent {
        holder: Handle<'s, Object>,
        slot: usize,
    },
    NonExistent {
        own_only: bool,
    },
    Slow,
}

impl<'s> LoadFeedback<'s> {
    pub fn from_hit(
        heap: &Heap,
        scope: &'s HandleScope<'_>,
        receiver: Tagged<'_, Value>,
        identity: Tagged<'_, Map>,
        key: Tagged<'_, SlotName>,
        hit: &Hit<'_>,
    ) -> Self {
        let recv_obj = receiver.as_heap_object();
        let is_own = |h: Tagged<'_, Object>| recv_obj.is_some_and(|r| h.ptr_eq(r));
        let cacheable = |h: Tagged<'_, Object>| h.map(heap).kind().kind().is_receiver();
        match *hit {
            Hit::Property(p) => match (p.location, p.kind) {
                (PropertyLocation::MapSlot { offset, .. }, PropertyKind::Data(_))
                    if cacheable(p.holder) =>
                {
                    Self::Field {
                        holder: scope.handle(p.holder),
                        offset: offset as usize,
                        own: is_own(p.holder),
                    }
                }
                (PropertyLocation::MapSlot { .. }, PropertyKind::Accessor(pair))
                    if cacheable(p.holder) =>
                {
                    Self::Accessor {
                        pair: scope.handle(pair),
                        own: is_own(p.holder),
                    }
                }
                (_, PropertyKind::Native(_))
                    if recv_obj.is_some_and(|r| {
                        r.is_array_exotic(heap)
                            && key.erase().ptr_eq(heap.known().strings.length.get(heap))
                    }) =>
                {
                    Self::ArrayLength
                }
                (_, PropertyKind::Native(info)) => Self::NativeGetter {
                    info: scope.handle(info.erase()),
                },
                _ => Self::Slow,
            },
            Hit::Parent { holder, slot, .. } if cacheable(holder) => Self::Parent {
                holder: scope.handle(holder),
                slot,
            },
            Hit::Miss => {
                let proto = identity.prototype.get(heap);
                let known = heap.known();
                let own_only = !proto.is_strong_ptr()
                    || proto.ptr_eq(known.null.get(heap).erase())
                    || proto.ptr_eq(known.undefined.get(heap).erase())
                    || proto.ptr_eq(known.the_hole.get(heap).erase());
                Self::NonExistent { own_only }
            }
            _ => Self::Slow,
        }
    }
}

pub enum StoreFeedback<'s> {
    Field {
        offset: usize,
    },
    Transition {
        target: Handle<'s, Map>,
        offset: usize,
    },
    Setter {
        pair: Handle<'s, AccessorPair>,
        own: bool,
    },
    NativeSetter {
        index: NativeIndex,
        info: Handle<'s, Value>,
    },
    Slow,
}

pub struct StoreOutcome<'s> {
    pub applied: SetApplied,
    pub feedback: StoreFeedback<'s>,
}

pub struct Lookup;

impl Lookup {
    #[inline]
    pub fn find_value<'h>(
        heap: &'h Heap,
        start: Tagged<'h, Value>,
        key: Tagged<'h, Value>,
        mode: LookupMode<'h>,
    ) -> Hit<'h> {
        let classified = key
            .classify_key(heap)
            .unwrap_or_else(|| Key::Name(key.as_name()));
        Self::find(heap, start, classified, mode)
    }

    #[inline]
    pub fn find<'h>(
        heap: &'h Heap,
        start: Tagged<'h, Value>,
        key: Key<'h>,
        mode: LookupMode<'h>,
    ) -> Hit<'h> {
        let hole = heap.known().the_hole.get(heap).erase();
        let (own_only, realm) = match mode {
            LookupMode::Own => (true, None),
            LookupMode::Chain { realm } => (false, realm),
        };
        let mut current = start;
        loop {
            if current.is_nullish(heap) || current.ptr_eq(hole) {
                return Hit::Miss;
            }
            if let Some(pairs) = current.get_as::<FixedArray>(heap) {
                return if own_only {
                    Hit::Miss
                } else {
                    find_in_parent_list(heap, pairs, &key, realm)
                };
            }
            if let Some(hit) = probe_holder(heap, current, &key) {
                return hit;
            }
            if own_only {
                return Hit::Miss;
            }
            let Some(next) = next_prototype(heap, current, realm) else {
                return Hit::Miss;
            };
            if let Some(pairs) = next.get_as::<FixedArray>(heap) {
                return find_in_parent_list(heap, pairs, &key, realm);
            }
            current = next;
        }
    }
}

enum Cursor<'h> {
    List {
        pairs: Tagged<'h, FixedArray>,
        next: usize,
    },
    Parent(Tagged<'h, Value>),
}

/// Depth-first search over Self-style multi-parent lists with path cycle guards.
fn find_in_parent_list<'h>(
    heap: &'h Heap,
    first: Tagged<'h, FixedArray>,
    key: &Key<'h>,
    realm: Option<&'h Realm>,
) -> Hit<'h> {
    let hole = heap.known().the_hole.get(heap).erase();
    let mut stack = vec![Cursor::List {
        pairs: first,
        next: 1,
    }];
    let on_path = |stack: &[Cursor<'h>], target: Tagged<'h, Value>| {
        stack.iter().any(|c| match *c {
            Cursor::List { pairs, .. } => pairs.erase().ptr_eq(target),
            Cursor::Parent(value) => value.ptr_eq(target),
        })
    };

    while let Some(top) = stack.last_mut() {
        let next_parent = match top {
            Cursor::Parent(_) => {
                stack.pop();
                continue;
            }
            Cursor::List { pairs, next } => {
                let (pairs, idx) = (*pairs, *next);
                if idx >= pairs.len() {
                    stack.pop();
                    continue;
                }
                *next = idx + 2;
                pairs.at(heap, idx)
            }
        };
        if next_parent.is_nullish(heap)
            || next_parent.ptr_eq(hole)
            || next_parent.as_heap_object().is_none()
            || on_path(&stack, next_parent)
        {
            continue;
        }
        if let Some(nested) = next_parent.get_as::<FixedArray>(heap) {
            stack.push(Cursor::List {
                pairs: nested,
                next: 1,
            });
            continue;
        }
        stack.push(Cursor::Parent(next_parent));
        let mut current = next_parent;
        while !current.is_nullish(heap) && !current.ptr_eq(hole) {
            if let Some(hit) = probe_holder(heap, current, key) {
                return hit;
            }
            let Some(next) = next_prototype(heap, current, realm) else {
                break;
            };
            if let Some(pairs) = next.get_as::<FixedArray>(heap) {
                if !on_path(&stack, pairs.erase()) {
                    stack.push(Cursor::List { pairs, next: 1 });
                }
                break;
            }
            current = next;
        }
    }
    Hit::Miss
}

#[inline]
fn next_prototype<'h>(
    heap: &'h Heap,
    holder: Tagged<'h, Value>,
    realm: Option<&'h Realm>,
) -> Option<Tagged<'h, Value>> {
    let primitive = match realm {
        Some(realm) => holder
            .primitive_kind(heap)
            .and_then(|kind| realm.primitive_prototype(heap, kind))
            .or_else(|| holder.primitive_prototype(heap)),
        None => holder.primitive_prototype(heap),
    };
    primitive.or_else(|| Some(holder.as_heap_object()?.prototype(heap)))
}

#[inline]
fn probe_holder<'h>(heap: &'h Heap, at: Tagged<'h, Value>, key: &Key<'h>) -> Option<Hit<'h>> {
    let o = at.as_heap_object()?;
    let kind = o.map(heap).kind();
    let exotic = if kind.is_ordinary_object() {
        None
    } else {
        let ops = ExoticOps::for_exotic_object(heap, o, kind);
        if let Some(probe) = ops.probe_own
            && let Some(hit) = probe(heap, at, key)
        {
            return Some(hit);
        }
        Some(ops)
    };
    match *key {
        Key::Element(i) => {
            if let Some(dict) = o.element_dictionary(heap)
                && let Some(entry) = dict.find(heap, i)
            {
                let flags = SlotFlags::new(dict.details_at(heap, entry) as u64);
                let kind = if flags.is_accessor() {
                    PropertyKind::Accessor(
                        dict.value_at(heap, entry)
                            .get_as::<AccessorPair>(heap)
                            .expect("accessor dictionary entry holds a pair"),
                    )
                } else {
                    let mapped = exotic
                        .and_then(|ops| ops.read_element)
                        .and_then(|read| read(heap, o, i));
                    PropertyKind::Data(mapped.unwrap_or_else(|| dict.value_at(heap, entry)))
                };
                return Some(Hit::Property(PropertyHit {
                    holder: o,
                    location: PropertyLocation::Element(i),
                    kind,
                    flags,
                }));
            }
            let value = o.element_value(heap, i)?;
            let value = exotic
                .and_then(|ops| ops.read_element)
                .and_then(|read| read(heap, o, i))
                .unwrap_or(value);
            Some(Hit::Property(PropertyHit {
                holder: o,
                location: PropertyLocation::Element(i),
                kind: PropertyKind::Data(value),
                flags: SlotFlags::DATA,
            }))
        }
        Key::Name(name) => {
            if o.is_slow_properties(heap) {
                let dict = o
                    .property_dictionary(heap)
                    .expect("slow object has a property dictionary");
                if let Some(entry) = dict.find(heap, name) {
                    let flags = SlotFlags::new(dict.details_at(heap, entry) as u64);
                    let kind = if flags.is_accessor() {
                        PropertyKind::Accessor(
                            dict.value_at(heap, entry)
                                .get_as::<AccessorPair>(heap)
                                .expect("accessor dictionary entry holds a pair"),
                        )
                    } else {
                        PropertyKind::Data(dict.value_at(heap, entry))
                    };
                    return Some(Hit::Property(PropertyHit {
                        holder: o,
                        location: PropertyLocation::Dictionary(entry),
                        kind,
                        flags,
                    }));
                }
                return o.parent_name(heap, name).map(|(slot, value)| Hit::Parent {
                    holder: o,
                    slot,
                    value,
                });
            }
            for (index, d) in o.map(heap).descriptors().iter().enumerate() {
                if !d.name(heap).ptr_eq(name) {
                    continue;
                }
                let (offset, kind) = if d.flags().is_accessor() {
                    let value = d.value.get(heap);
                    let kind = if let Some(pair) = value.get_as::<AccessorPair>(heap) {
                        PropertyKind::Accessor(pair)
                    } else {
                        PropertyKind::Native(
                            value
                                .get_as::<AccessorInfo>(heap)
                                .expect("accessor descriptor holds a pair or accessor info"),
                        )
                    };
                    (0, kind)
                } else {
                    let offset = d.offset();
                    (
                        offset as u32,
                        PropertyKind::Data(o.slot(heap, offset).get(heap)),
                    )
                };
                return Some(Hit::Property(PropertyHit {
                    holder: o,
                    location: PropertyLocation::MapSlot {
                        index: index as u32,
                        offset,
                    },
                    kind,
                    flags: d.flags(),
                }));
            }
            o.parent_name(heap, name).map(|(slot, value)| Hit::Parent {
                holder: o,
                slot,
                value,
            })
        }
    }
}
