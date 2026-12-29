//! Allocation-free property lookup (`&Heap`) and IC feedback summaries.

use crate::exotic::ExoticOps;
use crate::{
    AccessorInfo, AccessorPair, Dynamic, FixedArray, Handle, HandleScope, Heap, HeapRef, Key, Map,
    Name, NativeIndex, Object, ProxyObject, Realm, SetApplied, SlotFlags, StringOwn, Value,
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
    Data(Value<'h>),
    Accessor(HeapRef<'h, AccessorPair>),
    Native(HeapRef<'h, AccessorInfo>),
}

#[derive(Clone, Copy)]
pub struct PropertyHit<'h> {
    pub holder: HeapRef<'h, Object>,
    pub location: PropertyLocation,
    pub kind: PropertyKind<'h>,
    pub flags: SlotFlags,
}

pub enum Hit<'h> {
    Miss,
    Property(PropertyHit<'h>),
    StringOwn {
        holder: Value<'h>,
        own: StringOwn,
    },
    Parent {
        holder: HeapRef<'h, Object>,
        slot: usize,
        value: Value<'h>,
    },
    Proxy(HeapRef<'h, ProxyObject>),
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
        info: Handle<'s, Dynamic>,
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
        receiver: Value<'_>,
        identity: HeapRef<'_, Map>,
        key: Name<'_>,
        hit: &Hit<'_>,
    ) -> Self {
        let recv_obj = receiver.cast::<Object>(heap);
        let is_own = |h: HeapRef<'_, Object>| recv_obj.is_some_and(|r| h.ptr_eq(r));
        let cacheable = |h: HeapRef<'_, Object>| h.map(heap).kind().is_receiver();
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
                        r.is_array_exotic(heap) && key == heap.known().strings.length.get(heap)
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
                let proto = identity.prototype.get_acquire(heap);
                let known = heap.known();
                let own_only = !proto.is_strong_ptr()
                    || proto == known.null.get(heap)
                    || proto == known.undefined.get(heap)
                    || proto == known.the_hole.get(heap);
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
        info: Handle<'s, Dynamic>,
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
        start: Value<'h>,
        key: Value<'h>,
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
        start: Value<'h>,
        key: Key<'h>,
        mode: LookupMode<'h>,
    ) -> Hit<'h> {
        walk_chain(heap, start, mode, |holder| probe_holder(heap, holder, &key))
            .unwrap_or(Hit::Miss)
    }
}

#[inline]
fn walk_chain<'h, R>(
    heap: &'h Heap,
    start: Value<'h>,
    mode: LookupMode<'h>,
    mut visit: impl FnMut(Value<'h>) -> Option<R>,
) -> Option<R> {
    let hole = heap.known().the_hole.get(heap);
    let (own_only, realm) = match mode {
        LookupMode::Own => (true, None),
        LookupMode::Chain { realm } => (false, realm),
    };
    let mut current = start;
    loop {
        if current.is_nullish(heap) || current == hole {
            return None;
        }
        if let Some(any) = current.as_heap_object()
            && !any.map(heap).kind().is_receiver()
            && let Some(pairs) = any.cast::<FixedArray>(heap)
        {
            return if own_only {
                None
            } else {
                walk_parent_list(heap, pairs, realm, visit)
            };
        }
        if let Some(result) = visit(current) {
            return Some(result);
        }
        if own_only {
            return None;
        }
        current = next_prototype(heap, current, realm)?;
    }
}

enum Cursor<'h> {
    List {
        pairs: HeapRef<'h, FixedArray>,
        next: usize,
    },
    Parent(Value<'h>),
}

fn walk_parent_list<'h, R>(
    heap: &'h Heap,
    first: HeapRef<'h, FixedArray>,
    realm: Option<&'h Realm>,
    mut visit: impl FnMut(Value<'h>) -> Option<R>,
) -> Option<R> {
    let hole = heap.known().the_hole.get(heap);
    let mut stack = vec![Cursor::List {
        pairs: first,
        next: 1,
    }];
    let on_path = |stack: &[Cursor<'h>], target: Value<'h>| {
        stack.iter().any(|c| match *c {
            Cursor::List { pairs, .. } => pairs == target,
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
            || next_parent == hole
            || next_parent.as_heap_object().is_none()
            || on_path(&stack, next_parent)
        {
            continue;
        }
        if let Some(nested) = next_parent.cast::<FixedArray>(heap) {
            stack.push(Cursor::List {
                pairs: nested,
                next: 1,
            });
            continue;
        }
        stack.push(Cursor::Parent(next_parent));
        let mut current = next_parent;
        while !current.is_nullish(heap) && current != hole {
            if let Some(result) = visit(current) {
                return Some(result);
            }
            let Some(next) = next_prototype(heap, current, realm) else {
                break;
            };
            if let Some(pairs) = next.cast::<FixedArray>(heap) {
                if !on_path(&stack, pairs.erase()) {
                    stack.push(Cursor::List { pairs, next: 1 });
                }
                break;
            }
            current = next;
        }
    }
    None
}

#[inline]
fn next_prototype<'h>(
    heap: &'h Heap,
    holder: Value<'h>,
    realm: Option<&'h Realm>,
) -> Option<Value<'h>> {
    let primitive = match realm {
        Some(realm) => holder
            .primitive_kind(heap)
            .and_then(|kind| realm.primitive_prototype(heap, kind))
            .or_else(|| holder.primitive_prototype(heap)),
        None => holder.primitive_prototype(heap),
    };
    primitive.or_else(|| {
        Some(
            holder
                .as_heap_object()?
                .map(heap)
                .prototype
                .get_acquire(heap),
        )
    })
}

#[inline]
fn probe_holder<'h>(heap: &'h Heap, at: Value<'h>, key: &Key<'h>) -> Option<Hit<'h>> {
    let any = at.as_heap_object()?;
    let kind = any.map(heap).kind();
    let exotic = if kind.is_ordinary_object() {
        None
    } else {
        let ops = ExoticOps::for_exotic_object(heap, any, kind);
        if let Some(probe) = ops.probe_own
            && let Some(hit) = probe(heap, at, key)
        {
            return Some(hit);
        }
        Some(ops)
    };
    let o = any.cast::<Object>(heap)?;
    match *key {
        Key::Element(i) => {
            if let Some(dict) = o.element_dictionary(heap)
                && let Some(entry) = dict.find(heap, i)
            {
                let flags = dict.details_at(heap, entry);
                let kind = if flags.is_accessor() {
                    PropertyKind::Accessor(
                        dict.value_at(heap, entry)
                            .cast::<AccessorPair>(heap)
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
                flags: if o.map(heap).kind().is_frozen() {
                    SlotFlags::ENUMERABLE
                } else {
                    SlotFlags::DATA
                },
            }))
        }
        Key::Name(name) => {
            if o.is_slow_properties(heap) {
                let dict = o
                    .property_dictionary(heap)
                    .expect("slow object has a property dictionary");
                if let Some(entry) = dict.find(heap, name) {
                    let flags = dict.details_at(heap, entry);
                    let kind = if flags.is_accessor() {
                        PropertyKind::Accessor(
                            dict.value_at(heap, entry)
                                .cast::<AccessorPair>(heap)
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
                if d.name(heap) != name {
                    continue;
                }
                let (offset, kind) = if d.flags().is_accessor() {
                    let value = d.value.get(heap);
                    let kind = if let Some(pair) = value.cast::<AccessorPair>(heap) {
                        PropertyKind::Accessor(pair)
                    } else {
                        PropertyKind::Native(
                            value
                                .cast::<AccessorInfo>(heap)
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

impl Value<'_> {
    /// Checks whether `self` matches `ty` by map identity or parent inheritance.
    #[inline]
    pub fn is_type(self, heap: &Heap, ty: Value<'_>, realm: Option<&Realm>) -> bool {
        if self.is_smi() && ty.is_smi() {
            return true;
        }
        let Some(ty_obj) = ty.as_heap_object() else {
            return false;
        };
        let ty_map = ty_obj.map(heap);
        if let Some(v) = self.as_heap_object()
            && v.map(heap).ptr_eq(ty_map)
        {
            return true;
        }
        if !ty_map.is_prototype() {
            return false;
        }
        is_type_parent_chain(heap, self, ty, realm)
    }
}

#[cold]
#[inline(never)]
fn is_type_parent_chain(
    heap: &Heap,
    value: Value<'_>,
    ty: Value<'_>,
    realm: Option<&Realm>,
) -> bool {
    if realm.is_none() && value.is_nullish(heap) {
        return false;
    }
    let Some(start) = next_prototype(heap, value, realm) else {
        return false;
    };
    walk_chain(heap, start, LookupMode::Chain { realm }, |proto| {
        proto.ptr_eq(ty).then_some(())
    })
    .is_some()
}
