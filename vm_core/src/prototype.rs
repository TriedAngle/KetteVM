//! Prototype chain tracking, validity cells, cycle detection, and invalidation.
//!
//! Dependent maps live in `PrototypeInfo.prototype_users` as immutable
//! `WeakFixedArray`s published via CAS (no global lock).

use crate::{
    Cell, CellInit, FixedArray, Handle, HandleScope, Heap, Map, MapKind, Object, ObjectKind,
    PrototypeInfo, Smi, Tagged, Value, WeakFixedArray, WeakFixedArrayInit,
};
use core::sync::atomic::Ordering;

pub struct Prototype;

/// Validity guard for caching across a map's prototype chain.
pub enum ChainGuard<'s> {
    /// Null/empty prototype chain — safe to cache without a validity cell.
    Empty,
    /// Ordinary prototype chain guarded by a shared validity cell.
    Cell(Handle<'s, Cell>),
    /// A `Proxy` or non-trackable object sits on the chain — do not cache.
    Uncacheable,
}

impl Prototype {
    /// Get or create the validity guard for `map`'s prototype chain.
    pub fn chain_guard<'s>(
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        map: Handle<'s, Map>,
    ) -> ChainGuard<'s> {
        let map_ref = map.as_tagged(heap);
        if map_ref.is_multi_parent() {
            return multi_parent_guard(heap, scope, map);
        }
        let holder = if map_ref.is_prototype() {
            map
        } else {
            let proto = map_ref.prototype.get(heap);
            if is_nullish_or_hole(heap, proto) {
                return ChainGuard::Empty;
            }
            let Some(obj) = trackable_prototype(heap, proto) else {
                return ChainGuard::Uncacheable;
            };
            scope.handle(obj.map(heap))
        };
        holder.as_tagged(heap).mark_prototype(heap);
        if holder.as_tagged(heap).is_multi_parent() {
            return multi_parent_guard(heap, scope, holder);
        }
        if !register_single_chain(heap, scope, holder) {
            return ChainGuard::Uncacheable;
        }
        ChainGuard::Cell(publish_valid_cell(heap, scope, holder))
    }

    /// Attach `map`'s chain validity cell (or sentinel for empty chains) onto `map`.
    /// Returns `false` if the chain contains a `Proxy` or non-trackable prototype.
    pub fn attach_chain_cell(
        heap: &mut Heap,
        scope: &HandleScope<'_>,
        map: Handle<'_, Map>,
    ) -> bool {
        let map = scope.handle(map.as_tagged(heap));
        match Self::chain_guard(heap, scope, map) {
            ChainGuard::Empty => {
                map.as_tagged(heap).set_validity_cell_sentinel(heap);
                true
            }
            ChainGuard::Cell(cell) => {
                map.as_tagged(heap)
                    .set_validity_cell(heap, cell.as_tagged(heap));
                true
            }
            ChainGuard::Uncacheable => false,
        }
    }

    /// Register a multi-parent map with every ancestor map in its closure.
    pub fn register_multi_parent(
        heap: &mut Heap,
        scope: &HandleScope<'_>,
        map: Handle<'_, Map>,
    ) -> bool {
        let map = scope.handle(map.as_tagged(heap));
        let mut parents: Vec<Handle<'_, Map>> = Vec::new();
        if !collect_parent_maps(heap, scope, map.as_tagged(heap), &mut parents) {
            return false;
        }
        let mut visited: Vec<usize> = Vec::new();
        let mut i = 0;
        while i < parents.len() {
            let parent = parents[i];
            i += 1;
            let id = parent.as_tagged(heap).raw_addr() as usize;
            if visited.contains(&id) {
                continue;
            }
            visited.push(id);
            parent.as_tagged(heap).mark_prototype(heap);
            let info = get_or_create_info(heap, scope, parent);
            register_user(heap, info, map);
            if !collect_parent_maps(heap, scope, parent.as_tagged(heap), &mut parents) {
                return false;
            }
        }
        true
    }

    /// Invalidate dependent chains and propagate `propagate` flags if non-empty.
    #[inline]
    pub fn invalidate(heap: &Heap, map: Tagged<'_, Map>, propagate: MapKind) {
        if !map.is_prototype() {
            return;
        }
        invalidate_cold(heap, map, propagate);
    }

    #[inline]
    pub fn element_mutated(heap: &Heap, obj: Tagged<'_, Object>) {
        Self::invalidate(heap, obj.map(heap), MapKind::NONE);
    }

    #[inline]
    pub fn element_mutated_kind(heap: &Heap, obj: Tagged<'_, Object>, kind: MapKind) {
        if kind.is_prototype() {
            invalidate_cold(heap, obj.map(heap), MapKind::NONE);
        }
    }

    /// Whether `start` reaches `this` through single or multi-parent chains.
    pub fn has_cycle(heap: &Heap, this: Tagged<'_, Value>, start: Tagged<'_, Value>) -> bool {
        let mut stack = vec![start];
        let mut visited: Vec<usize> = Vec::new();
        while let Some(word) = stack.pop() {
            if is_nullish_or_hole(heap, word) {
                continue;
            }
            if word.ptr_eq(this) {
                return true;
            }
            let id = word.raw_addr() as usize;
            if visited.contains(&id) {
                continue;
            }
            visited.push(id);
            if let Some(pairs) = word.get_as::<FixedArray>(heap) {
                let mut i = 1;
                while i < pairs.len() {
                    stack.push(pairs.at(heap, i));
                    i += 2;
                }
            } else if let Some(obj) = word.as_heap_object() {
                stack.push(obj.prototype(heap));
            }
        }
        false
    }

    /// Whether no prototype reachable from `map` holds indexed elements.
    pub fn chain_has_no_elements(heap: &Heap, map: Tagged<'_, Map>) -> bool {
        fn check(heap: &Heap, word: Tagged<'_, Value>, depth: usize) -> bool {
            if depth == 0 {
                return false;
            }
            if is_nullish_or_hole(heap, word) {
                return true;
            }
            if let Some(pairs) = word.get_as::<FixedArray>(heap) {
                let mut i = 1;
                while i < pairs.len() {
                    if !check(heap, pairs.at(heap, i), depth - 1) {
                        return false;
                    }
                    i += 2;
                }
                return true;
            }
            let Some(obj) = word.get_as::<Object>(heap) else {
                return false;
            };
            let map = obj.map(heap);
            let kind = map.kind();
            if kind.is_proxy() || !matches!(kind.kind(), ObjectKind::Object | ObjectKind::Array) {
                return false;
            }
            if map
                .descriptors()
                .iter()
                .any(|d| d.name(heap).to_i64().is_some())
            {
                return false;
            }
            if !kind.is_dense_elements() {
                return false;
            }
            if let Some(elements) = obj.elements_array(heap) {
                let hole = heap.known().the_hole.get(heap);
                for i in 0..elements.len() {
                    if elements.at(heap, i) != hole {
                        return false;
                    }
                }
            }
            check(heap, map.prototype.get(heap), depth - 1)
        }
        check(heap, map.prototype.get(heap), 64)
    }
}

#[cold]
#[inline(never)]
fn invalidate_cold(heap: &Heap, map: Tagged<'_, Map>, propagate: MapKind) {
    if let Some(cell) = map.published_validity_cell(heap)
        && cell.is_valid(heap)
    {
        cell.clear();
    }
    let mut path = Vec::new();
    walk_dependents(heap, map, &mut path, &mut |user, multi_parent| {
        if let Some(cell) = user.published_validity_cell(heap)
            && cell.is_valid(heap)
        {
            cell.clear();
        }
        if multi_parent && propagate != MapKind::NONE {
            user.mark_flags(propagate, heap);
        }
    });
}

fn is_nullish_or_hole(heap: &Heap, word: Tagged<'_, Value>) -> bool {
    if !word.is_strong_ptr() {
        return true;
    }
    let known = heap.known();
    word.ptr_eq(known.null.get(heap).erase())
        || word.ptr_eq(known.undefined.get(heap).erase())
        || word.ptr_eq(known.the_hole.get(heap).erase())
}

fn trackable_prototype<'h>(heap: &'h Heap, word: Tagged<'h, Value>) -> Option<Tagged<'h, Object>> {
    if is_nullish_or_hole(heap, word) {
        return None;
    }
    let obj = word.get_as::<Object>(heap)?;
    obj.map(heap).kind().kind().is_receiver().then_some(obj)
}

fn publish_valid_cell<'s>(
    heap: &mut Heap,
    scope: &'s HandleScope<'_>,
    holder: Handle<'s, Map>,
) -> Handle<'s, Cell> {
    if let Some(cell) = holder.as_tagged(heap).published_validity_cell(heap)
        && cell.is_valid(heap)
    {
        return cell.as_handle(scope);
    }
    let fresh = heap.allocate_handle::<Cell>(
        CellInit {
            value: Smi::new(1).into_tagged().as_maybe_weak(),
        },
        scope,
    );
    loop {
        let holder_ref = holder.as_tagged(heap);
        let slot = holder_ref.prototype_validity_cell.as_raw();
        let expected = slot.load_atomic(Ordering::Acquire);
        if let Some(cell) = holder_ref.published_validity_cell(heap)
            && cell.raw().to_bits() == expected
            && cell.is_valid(heap)
        {
            return cell.as_handle(scope);
        }
        let fresh_ref = fresh.as_tagged(heap);
        if slot
            .compare_exchange(
                expected,
                fresh_ref.raw().to_bits(),
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
        {
            heap.write_barrier(holder_ref.erase(), slot, fresh_ref.erase());
            return fresh;
        }
    }
}

fn multi_parent_guard<'s>(
    heap: &mut Heap,
    scope: &'s HandleScope<'_>,
    map: Handle<'s, Map>,
) -> ChainGuard<'s> {
    if let Some(cell) = map.as_tagged(heap).published_validity_cell(heap)
        && cell.is_valid(heap)
    {
        return ChainGuard::Cell(cell.as_handle(scope));
    }
    if !Prototype::register_multi_parent(heap, scope, map) {
        return ChainGuard::Uncacheable;
    }
    ChainGuard::Cell(publish_valid_cell(heap, scope, map))
}

fn collect_parent_maps<'s>(
    heap: &Heap,
    scope: &'s HandleScope<'_>,
    map: Tagged<'_, Map>,
    out: &mut Vec<Handle<'s, Map>>,
) -> bool {
    let push_one = |word: Tagged<'_, Value>, out: &mut Vec<Handle<'s, Map>>| -> bool {
        if is_nullish_or_hole(heap, word) {
            return false;
        }
        let Some(obj) = word.as_heap_object() else {
            return false;
        };
        let kind = obj.map(heap).kind();
        if kind.is_proxy() || !kind.kind().is_receiver() {
            return false;
        }
        out.push(scope.handle(obj.map(heap)));
        true
    };
    let proto = map.prototype.get(heap);
    if map.is_multi_parent() {
        let Some(pairs) = proto.get_as::<FixedArray>(heap) else {
            return false;
        };
        let mut i = 1;
        while i < pairs.len() {
            if !push_one(pairs.at(heap, i), out) {
                return false;
            }
            i += 2;
        }
        return true;
    }
    if is_nullish_or_hole(heap, proto) {
        return true;
    }
    push_one(proto, out)
}

fn get_or_create_info<'s>(
    heap: &mut Heap,
    scope: &'s HandleScope<'_>,
    map: Handle<'s, Map>,
) -> Handle<'s, PrototypeInfo> {
    if let Some(info) = map.as_tagged(heap).try_get_prototype_info(heap) {
        return info.as_handle(scope);
    }
    let fresh = heap.allocate_handle::<PrototypeInfo>((), scope);
    loop {
        let map_ref = map.as_tagged(heap);
        let expected = map_ref.prototype_info.load_word(heap);
        if let Some(winner) = map_ref.prototype_info.decode(heap, expected) {
            return winner.as_handle(scope);
        }
        if map_ref
            .prototype_info
            .publish(heap, map_ref.erase(), expected, fresh.as_tagged(heap))
            .is_ok()
        {
            return fresh;
        }
    }
}

fn register_single_chain<'s>(
    heap: &mut Heap,
    scope: &'s HandleScope<'_>,
    holder: Handle<'s, Map>,
) -> bool {
    let mut current = holder;
    let mut visited: Vec<usize> = Vec::new();
    loop {
        let id = current.as_tagged(heap).raw_addr() as usize;
        if visited.contains(&id) {
            return false;
        }
        visited.push(id);
        let proto = current.as_tagged(heap).prototype.get(heap);
        if is_nullish_or_hole(heap, proto) {
            return true;
        }
        if current.as_tagged(heap).is_multi_parent() {
            return Prototype::register_multi_parent(heap, scope, holder);
        }
        let Some(proto_obj) = trackable_prototype(heap, proto) else {
            return false;
        };
        let proto_map = scope.handle(proto_obj.map(heap));
        proto_map.as_tagged(heap).mark_prototype(heap);
        let info = get_or_create_info(heap, scope, proto_map);
        register_user(heap, info, current);
        current = proto_map;
    }
}

/// Lock-free RCU append of weak `child` to `info.prototype_users`.
fn register_user(heap: &mut Heap, info: Handle<'_, PrototypeInfo>, child: Handle<'_, Map>) {
    loop {
        let live = {
            let info_ref = info.as_tagged(heap);
            let child_word = child.as_tagged(heap).erase();
            match info_ref.prototype_users(heap) {
                None => 0,
                Some(users) => {
                    let mut live = 0;
                    for i in 0..users.len() {
                        if let Some(u) = users.get(heap, i).as_strong() {
                            if u.ptr_eq(child_word) {
                                return;
                            }
                            live += 1;
                        }
                    }
                    live
                }
            }
        };
        let published = heap.allocate_token_enter_heap(
            WeakFixedArray::<Value>::layout_for(live + 1),
            |token, heap| {
                let info_ref = info.as_tagged(heap);
                let expected = info_ref.prototype_users.load_word(heap);
                let current = info_ref.prototype_users.decode(heap, expected);
                let child_word = child.as_tagged(heap).erase();
                let mut words = Vec::with_capacity(live + 1);
                if let Some(users) = current {
                    for i in 0..users.len() {
                        if let Some(u) = users.get(heap, i).as_strong() {
                            if u.ptr_eq(child_word) {
                                token.discard_remaining();
                                return true;
                            }
                            if words.len() == live {
                                token.discard_remaining();
                                return false;
                            }
                            words.push(u.as_weak());
                        }
                    }
                }
                words.push(child_word.as_weak());
                let arr = token.allocate::<WeakFixedArray>(WeakFixedArrayInit { values: &words });
                token.discard_remaining();
                info_ref
                    .prototype_users
                    .publish(heap, info_ref.erase(), expected, arr)
                    .is_ok()
            },
        );
        if published {
            return;
        }
    }
}

fn walk_dependents(
    heap: &Heap,
    map: Tagged<'_, Map>,
    path: &mut Vec<usize>,
    visit: &mut impl FnMut(Tagged<'_, Map>, bool),
) {
    let id = map.raw_addr() as usize;
    if path.contains(&id) {
        return;
    }
    let Some(info) = map.try_get_prototype_info(heap) else {
        return;
    };
    let Some(users) = info.prototype_users(heap) else {
        return;
    };
    path.push(id);
    for i in 0..users.len() {
        let Some(user) = users
            .get(heap, i)
            .as_strong()
            .and_then(|v| v.get_as::<Map>(heap))
        else {
            continue;
        };
        let multi = user.is_multi_parent();
        visit(user, multi);
        if !multi {
            walk_dependents(heap, user, path, visit);
        }
    }
    path.pop();
}
