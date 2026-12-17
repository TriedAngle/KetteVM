use crate::{
    Dynamic, Heap, HeapRef, Map, MaybeWeakVal, RawValue, STRONG_PTR, Smi, TAG_MASK, Value,
    WeakFixedArray,
};
use core::sync::atomic::Ordering;

/// Transition table backed by a weak array.
///
/// Layout: `[prototype, side-step, count, key0, target0, ...]`.
#[derive(Clone, Copy)]
pub struct TransitionArray<'a> {
    array: HeapRef<'a, WeakFixedArray>,
}

impl<'a> TransitionArray<'a> {
    const COUNT_INDEX: usize = 2;
    pub const HEADER: usize = 3;

    pub fn new(array: HeapRef<'a, WeakFixedArray>) -> Self {
        Self { array }
    }

    pub fn array(self) -> HeapRef<'a, WeakFixedArray> {
        self.array
    }

    pub fn count(self, _heap: &Heap) -> usize {
        let word = self
            .array
            .element_slot(Self::COUNT_INDEX)
            .load_word(Ordering::Acquire);
        RawValue::from_bits(word).to_i64().unwrap_or(0) as usize
    }

    pub fn capacity(self) -> usize {
        self.array.len().saturating_sub(Self::HEADER) / 2
    }

    pub fn key<'h>(self, heap: &'h Heap, i: usize) -> MaybeWeakVal<'h, Dynamic> {
        self.array
            .element_slot(Self::HEADER + 2 * i)
            .get_relaxed(heap)
    }

    pub fn target<'h>(self, heap: &'h Heap, i: usize) -> Option<HeapRef<'h, Map>> {
        self.array
            .element_slot(Self::HEADER + 2 * i + 1)
            .get_strong(heap)
            .and_then(|target| target.get_as::<Map>(heap))
    }

    fn set_count(self, _heap: &Heap, count: usize) {
        let word = Smi::new(count as i64).encode().to_bits();
        unsafe {
            self.array
                .element_slot(Self::COUNT_INDEX)
                .store_word(word, Ordering::Release);
        }
    }

    /// Append one pair; the caller must have reserved capacity.
    pub fn push(self, heap: &Heap, key: Value<'_>, target: HeapRef<'_, Map>) {
        let index = self.count(heap);
        debug_assert!(index < self.capacity(), "transition array full");
        let key_slot = self.array.element_slot(Self::HEADER + 2 * index);
        let target_slot = self.array.element_slot(Self::HEADER + 2 * index + 1);
        key_slot.set_relaxed(heap, self.array, key.as_maybe_weak());
        target_slot.set_relaxed(heap, self.array, target.erase().as_weak());
        self.set_count(heap, index + 1);
    }

    /// Drop dead weak targets in place during a stop-the-world collection.
    ///
    /// # Safety
    /// `addr` must point at a live transition array while the collector is stopped.
    pub unsafe fn compact_at(addr: usize, is_young: impl Fn(RawValue) -> bool) {
        let array = unsafe { &*(addr as *const WeakFixedArray) };
        let header = Self::HEADER;
        let count = array
            .element_slot(Self::COUNT_INDEX)
            .load_word(Ordering::Acquire);
        let count = RawValue::from_bits(count).to_i64().unwrap_or(0) as usize;
        let capacity = array.len().saturating_sub(header) / 2;
        let count = count.min(capacity);

        let strong =
            |value: RawValue| RawValue::from_bits((value.to_bits() & !TAG_MASK) | STRONG_PTR);
        for i in 0..count {
            let key = array.element_slot(header + 2 * i).raw_relaxed();
            let target = array.element_slot(header + 2 * i + 1).raw_relaxed();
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
            let target = array.element_slot(key_index + 1).raw_relaxed();
            if !target.is_ptr() || target.is_cleared() {
                continue;
            }
            if live != i {
                let key = array.element_slot(key_index).raw_relaxed();
                unsafe {
                    array
                        .element_slot(header + 2 * live)
                        .store_word(key.to_bits(), Ordering::Relaxed);
                    array
                        .element_slot(header + 2 * live + 1)
                        .store_word(target.to_bits(), Ordering::Relaxed);
                }
            }
            live += 1;
        }
        if live == count {
            return;
        }
        for i in live..count {
            unsafe {
                array
                    .element_slot(header + 2 * i)
                    .store_word(0, Ordering::Relaxed);
                array
                    .element_slot(header + 2 * i + 1)
                    .store_word(0, Ordering::Relaxed);
            }
        }
        let word = Smi::new(live as i64).encode().to_bits();
        unsafe {
            array
                .element_slot(Self::COUNT_INDEX)
                .store_word(word, Ordering::Release);
        }
    }
}
