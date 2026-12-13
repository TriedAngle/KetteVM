use crate::{Heap, Map, MaybeWeak, STRONG_PTR, SlotName, TAG_MASK, Tagged, Value, key_hash};
use structures::TwoLevelCache;

const PRIMARY: usize = 4096;
const SECONDARY: usize = 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Key {
    name: u64,
    map: u64,
}

/// Fixed-size `(name, map) -> handler` cache.
pub struct StubCache {
    table: TwoLevelCache<Key, u64, PRIMARY, SECONDARY>,
}

impl StubCache {
    pub fn new() -> Self {
        Self {
            table: TwoLevelCache::new(),
        }
    }

    pub fn clear(&mut self) {
        self.table.clear();
    }

    pub fn lookup<'a>(
        heap: &'a Heap,
        name: Tagged<'a, SlotName>,
        map: Tagged<'a, Map>,
    ) -> Option<Tagged<'a, MaybeWeak<Value>>> {
        if !is_old(heap, name.erase().raw()) || !is_old(heap, map.erase().raw()) {
            return None;
        }
        let (primary, secondary) = offsets(heap, name, map);
        let key = Key {
            name: name.raw().to_bits(),
            map: map.raw().to_bits(),
        };
        let word = heap
            .stub_cache()
            .lock()
            .unwrap()
            .table
            .get(&key, primary, secondary)?;
        // Safety: cached handler word; the table is cleared at full GC.
        Some(unsafe { Tagged::from_maybe_weak_unchecked(Value::from_bits(word)) })
    }

    pub fn record(
        heap: &Heap,
        name: Tagged<'_, SlotName>,
        map: Tagged<'_, Map>,
        handler: Tagged<'_, MaybeWeak<Value>>,
    ) {
        if !is_old(heap, name.erase().raw())
            || !is_old(heap, map.erase().raw())
            || !is_old(heap, handler.raw())
        {
            return;
        }
        let (primary, secondary) = offsets(heap, name, map);
        let key = Key {
            name: name.raw().to_bits(),
            map: map.raw().to_bits(),
        };
        heap.stub_cache().lock().unwrap().table.insert(
            key,
            handler.raw().to_bits(),
            primary,
            secondary,
        );
    }
}

impl Default for StubCache {
    fn default() -> Self {
        Self::new()
    }
}

fn offsets(heap: &Heap, name: Tagged<'_, SlotName>, map: Tagged<'_, Map>) -> (usize, usize) {
    let name_word = name.raw().to_bits();
    let map_word = map.raw().to_bits();
    let hash = key_hash(heap, name.erase()) as u64;
    let primary = (map_word ^ (map_word >> 12)).wrapping_add(hash) as usize;
    let secondary = name_word.wrapping_add(map_word) as usize;
    let secondary = secondary + (secondary >> 10);
    (primary, secondary)
}

fn is_old(heap: &Heap, value: Value) -> bool {
    if !value.is_ptr() {
        return true;
    }
    let strong = Value::from_bits((value.to_bits() & !TAG_MASK) | STRONG_PTR);
    !heap.is_young(strong)
}
