use crate::{Heap, Map, MaybeWeak, STRONG_PTR, Smi, TAG_MASK, Tagged, Value, WeakFixedArray};
use core::sync::atomic::Ordering;

/// Transition table backed by a weak array.
///
/// Layout: `[prototype, side-step, count, key0, target0, ...]`.
/// The first two slots are reserved. Slots past `count` are slack.
#[derive(Clone, Copy)]
pub struct TransitionArray<'a> {
    array: Tagged<'a, WeakFixedArray>,
}

impl<'a> TransitionArray<'a> {
    const COUNT_INDEX: usize = 2;
    pub const HEADER: usize = 3;

    pub fn new(array: Tagged<'a, WeakFixedArray>) -> Self {
        Self { array }
    }

    pub fn array(self) -> Tagged<'a, WeakFixedArray> {
        self.array
    }

    /// Number of occupied transition entries (not the allocation capacity).
    pub fn count(self, heap: &Heap) -> usize {
        let _ = heap;
        let word = self
            .array
            .element_slot(Self::COUNT_INDEX)
            .load_word(Ordering::Acquire);
        Value::from_bits(word).to_i64().unwrap_or(0) as usize
    }

    pub fn capacity(self) -> usize {
        self.array.len().saturating_sub(Self::HEADER) / 2
    }

    pub fn key<'h>(self, heap: &'h Heap, i: usize) -> Tagged<'h, MaybeWeak<Value>> {
        self.array.element_slot(Self::HEADER + 2 * i).get(heap)
    }

    pub fn key_strong<'h>(self, heap: &'h Heap, i: usize) -> Option<Tagged<'h, Value>> {
        self.array
            .element_slot(Self::HEADER + 2 * i)
            .get_strong(heap)
    }

    pub fn target<'h>(self, heap: &'h Heap, i: usize) -> Option<Tagged<'h, Map>> {
        self.array
            .element_slot(Self::HEADER + 2 * i + 1)
            .get_strong(heap)
            .and_then(|target| target.get_as::<Map>(heap))
    }

    fn set_count(self, heap: &Heap, count: usize) {
        let _ = heap;
        let word = Smi::new(count as i64).into_tagged().raw().to_bits();
        self.array
            .element_slot(Self::COUNT_INDEX)
            .store_word(word, Ordering::Release);
    }

    /// Append one pair; the caller must have reserved capacity.
    pub fn push(self, heap: &Heap, key: Tagged<'_, Value>, target: Tagged<'_, Map>) {
        let index = self.count(heap);
        debug_assert!(index < self.capacity(), "transition array full");
        let host = self.array.erase();
        let key_slot = self.array.element_slot(Self::HEADER + 2 * index);
        let target_slot = self.array.element_slot(Self::HEADER + 2 * index + 1);
        key_slot.set(heap, host, key.as_maybe_weak());
        target_slot.set(heap, host, target.erase().as_weak());
        // `set` skips weak values; remember a young target for minor GC.
        heap.write_barrier(host, target_slot.as_raw(), target.erase());
        self.set_count(heap, index + 1);
    }

    /// Drop dead weak targets in place during a stop-the-world collection.
    /// Arrays with young keys or targets are skipped.
    ///
    /// # Safety
    /// `addr` must point at a live transition array while the collector is
    /// stopped.
    pub unsafe fn compact_at(addr: usize, is_young: impl Fn(Value) -> bool) {
        let array = unsafe { &*(addr as *const WeakFixedArray) };
        let header = Self::HEADER;
        let count = array
            .element_slot(Self::COUNT_INDEX)
            .load_word(Ordering::Acquire);
        let count = Value::from_bits(count).to_i64().unwrap_or(0) as usize;
        let capacity = array.len().saturating_sub(header) / 2;
        let count = count.min(capacity);

        let strong = |value: Value| Value::from_bits((value.to_bits() & !TAG_MASK) | STRONG_PTR);
        for i in 0..count {
            let key = array.element_slot(header + 2 * i).raw();
            let target = array.element_slot(header + 2 * i + 1).raw();
            if !target.is_ptr() || target.is_cleared() {
                continue;
            }
            if is_young(strong(target)) {
                return;
            }
            if key.is_ptr() && !key.is_cleared() && is_young(strong(key)) {
                return;
            }
        }

        let mut live = 0;
        for i in 0..count {
            let key_index = header + 2 * i;
            let target = array.element_slot(key_index + 1).raw();
            if !target.is_ptr() || target.is_cleared() {
                continue;
            }
            if live != i {
                let key = array.element_slot(key_index).raw();
                array
                    .element_slot(header + 2 * live)
                    .store_word(key.to_bits(), Ordering::Relaxed);
                array
                    .element_slot(header + 2 * live + 1)
                    .store_word(target.to_bits(), Ordering::Relaxed);
            }
            live += 1;
        }
        if live == count {
            return;
        }
        for i in live..count {
            array
                .element_slot(header + 2 * i)
                .store_word(0, Ordering::Relaxed);
            array
                .element_slot(header + 2 * i + 1)
                .store_word(0, Ordering::Relaxed);
        }
        let word = Smi::new(live as i64).into_tagged().raw().to_bits();
        array
            .element_slot(Self::COUNT_INDEX)
            .store_word(word, Ordering::Release);
    }
}
