use crate::{
    EdgeVisitable, GcSlot, Handle, HandleScope, Header, Heap, HeapObject, ObjectKind, SlotFlags,
    Smi, Tagged, Value, Visitor,
};
use core::alloc::Layout;

/// The sparse-array elements backing store: an open-addressing hash
/// table keyed by array index. FixedArray-shaped, with a three-word
/// header and `[key | value | details]` entries:
///
/// - `key`: a Smi index; `undefined` = never used (probes stop),
///   `the_hole` = deleted (probes continue)
/// - `value`: the element, or the `AccessorPair` for accessor entries
/// - `details`: Smi bit set — kind + attributes (below)
///
/// Capacity is always a power of two (>= 4) with 50% slack; probing is
/// triangular: `first = hash & (cap-1)`, `next = (e + n) & (cap-1)`.
#[repr(C)]
pub struct NumberDictionary {
    pub header: Header,
    pub capacity: GcSlot<Smi>,
    pub nof: GcSlot<Smi>,
    pub nod: GcSlot<Smi>,
    /// bit 0: `requires_slow_elements` (sticky; never densify back).
    /// bit 1: an entry carries non-default attributes (sticky; densifying
    ///        would drop them). Bits 2..: the monotonic maximum element
    ///        index, so densification can size the dense store to keep
    ///        every entry without scanning the table.
    pub flags: GcSlot<Smi>,
    pub entries: [GcSlot<Value>; 0],
}

/// key | value | details
pub const ENTRY_WORDS: usize = 3;

pub const DETAILS_ACCESSOR: i64 = SlotFlags::ACCESSOR.bits() as i64;
pub const DETAILS_WRITABLE: i64 = SlotFlags::WRITABLE.bits() as i64;
pub const DETAILS_CONFIGURABLE: i64 = SlotFlags::CONFIGURABLE.bits() as i64;
pub const DETAILS_ENUMERABLE: i64 = SlotFlags::ENUMERABLE.bits() as i64;
/// Plain data element: writable, enumerable, configurable.
pub const DETAILS_DATA: i64 = DETAILS_WRITABLE | DETAILS_ENUMERABLE | DETAILS_CONFIGURABLE;

const FLAG_SLOW_ELEMENTS: i64 = 1;
const FLAG_ATTRIBUTE_ENTRIES: i64 = 1 << 1;
const FLAG_MASK: i64 = FLAG_SLOW_ELEMENTS | FLAG_ATTRIBUTE_ENTRIES;
const MAX_KEY_SHIFT: i64 = 2;

const REQUIRES_SLOW_LIMIT: usize = (1 << 29) - 1;

pub const MIN_CAPACITY: usize = 4;

pub struct NumberDictionaryInit {
    pub capacity: usize,
}

impl NumberDictionary {
    pub const ENTRY_SIZE: usize = ENTRY_WORDS;

    pub fn layout_for(capacity: usize) -> Layout {
        let entries =
            Layout::array::<GcSlot<Value>>(capacity * ENTRY_WORDS).expect("entries layout");
        Layout::new::<Self>()
            .extend(entries)
            .expect("dictionary layout")
            .0
    }

    pub fn capacity(&self) -> usize {
        self.capacity.to_smi_unchecked().value() as usize
    }

    pub fn nof(&self) -> usize {
        self.nof.to_smi_unchecked().value() as usize
    }

    pub fn nod(&self) -> usize {
        self.nod.to_smi_unchecked().value() as usize
    }

    pub fn requires_slow_elements(&self) -> bool {
        self.flags.to_smi_unchecked().value() & FLAG_SLOW_ELEMENTS != 0
    }

    /// The largest index ever inserted (monotonic). Deletions do not lower it.
    pub fn max_number_key(&self) -> usize {
        (self.flags.to_smi_unchecked().value() >> MAX_KEY_SHIFT) as usize
    }

    /// Whether a dense backing store can represent every entry: no
    /// accessor/large-index entry, and no entry with non-default attributes.
    pub fn can_densify(&self) -> bool {
        self.flags.to_smi_unchecked().value() & FLAG_MASK == 0
    }

    fn set_flag(&self, heap: &Heap, flag: i64) {
        let flags = self.flags.to_smi_unchecked().value();
        if flags & flag == 0 {
            self.flags
                .set(heap, self.tagged(heap), Smi::new(flags | flag));
        }
    }

    /// Force the sticky never-densify bit (accessor elements).
    pub fn require_slow(&self, heap: &Heap) {
        if !self.requires_slow_elements() {
            self.set_requires_slow_elements(heap);
        }
    }

    fn set_requires_slow_elements(&self, heap: &Heap) {
        self.set_flag(heap, FLAG_SLOW_ELEMENTS);
    }

    /// Update the flags after inserting `index`.
    pub fn note_index(&self, heap: &Heap, index: usize) {
        let flags = self.flags.to_smi_unchecked().value();
        if flags & FLAG_SLOW_ELEMENTS != 0 {
            return;
        }
        if index > REQUIRES_SLOW_LIMIT {
            self.set_requires_slow_elements(heap);
            return;
        }
        let current = (flags >> MAX_KEY_SHIFT) as usize;
        if index > current {
            let updated = (flags & FLAG_MASK) | ((index as i64) << MAX_KEY_SHIFT);
            self.flags.set(heap, self.tagged(heap), Smi::new(updated));
        }
    }

    fn entry_ptr(&self, entry: usize) -> *mut GcSlot<Value> {
        debug_assert!(entry < self.capacity());
        unsafe { self.entries.as_ptr().add(entry * ENTRY_WORDS) as *mut GcSlot<Value> }
    }

    fn key_slot(&self, entry: usize) -> &GcSlot<Value> {
        unsafe { &*self.entry_ptr(entry) }
    }

    fn value_slot(&self, entry: usize) -> &GcSlot<Value> {
        unsafe { &*self.entry_ptr(entry).add(1) }
    }

    fn details_slot(&self, entry: usize) -> &GcSlot<Value> {
        unsafe { &*self.entry_ptr(entry).add(2) }
    }

    fn entry_slots(&self) -> &[GcSlot<Value>] {
        let len = self.capacity() * ENTRY_WORDS;
        // Safety: the inline storage holds exactly `capacity * ENTRY_WORDS`
        // slots.
        unsafe { core::slice::from_raw_parts(self.entries.as_ptr(), len) }
    }

    fn key_word<'a>(&self, heap: &'a Heap, entry: usize) -> Tagged<'a, Value> {
        self.key_slot(entry).get(heap)
    }

    pub fn value_at<'a>(&self, heap: &'a Heap, entry: usize) -> Tagged<'a, Value> {
        self.value_slot(entry).get(heap)
    }

    pub fn details_at(&self, heap: &Heap, entry: usize) -> i64 {
        self.details_slot(entry)
            .get(heap)
            .to_i64()
            .unwrap_or(DETAILS_DATA)
    }

    pub fn is_accessor_at(&self, heap: &Heap, entry: usize) -> bool {
        self.details_at(heap, entry) & DETAILS_ACCESSOR != 0
    }

    /// The live key of an entry, if any.
    pub fn key_at(&self, heap: &Heap, entry: usize) -> Option<usize> {
        let key = self.key_word(heap, entry);
        if key.is_strong_ptr() {
            // undefined (never used) or the_hole (deleted) sentinels
            return None;
        }
        key.to_i64().map(|v| v as usize)
    }

    fn hash(index: usize) -> u32 {
        let h = (index as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        (h >> 32) as u32
    }

    /// Probe for `index`; `None` when absent. The table is never full,
    /// so the walk always terminates at a never-used slot.
    pub fn find(&self, heap: &Heap, index: usize) -> Option<usize> {
        let capacity = self.capacity();
        let mask = capacity - 1;
        let mut entry = (Self::hash(index) as usize) & mask;
        let mut step = 1usize;
        loop {
            let key = self.key_word(heap, entry);
            if key == heap.known().undefined.get(heap) {
                return None;
            }
            if key.to_i64().map(|v| v as usize) == Some(index) {
                return Some(entry);
            }
            entry = (entry + step) & mask;
            step += 1;
        }
    }

    /// First never-used or deleted slot on the probe path.
    fn find_insertion(&self, heap: &Heap, index: usize) -> usize {
        let capacity = self.capacity();
        let mask = capacity - 1;
        let hole = heap.known().the_hole.get(heap);
        let undefined = heap.known().undefined.get(heap);
        let mut entry = (Self::hash(index) as usize) & mask;
        let mut step = 1usize;
        loop {
            let key = self.key_word(heap, entry);
            if key == undefined || key == hole {
                return entry;
            }
            entry = (entry + step) & mask;
            step += 1;
        }
    }

    pub fn compute_capacity(at_least: usize) -> usize {
        let raw = at_least + (at_least >> 1);
        raw.max(MIN_CAPACITY).next_power_of_two()
    }

    pub fn has_sufficient_capacity(&self, n: usize) -> bool {
        let nof = self.nof() + n;
        let capacity = self.capacity();
        let nod = self.nod();
        if nof >= capacity || nod > (capacity - nof) / 2 {
            return false;
        }
        let needed_free = nof / 2;
        nof + needed_free <= capacity
    }

    /// Overwrite an existing entry; `false` when `index` is absent.
    pub fn set_in_place(
        &self,
        heap: &Heap,
        index: usize,
        value: Tagged<'_, Value>,
        details: i64,
    ) -> bool {
        match self.find(heap, index) {
            Some(entry) => {
                self.set_entry(heap, entry, value, details);
                true
            }
            None => false,
        }
    }

    /// Overwrite the value/details of an entry the caller already found.
    pub fn set_entry(&self, heap: &Heap, entry: usize, value: Tagged<'_, Value>, details: i64) {
        if details != DETAILS_DATA {
            self.set_flag(heap, FLAG_ATTRIBUTE_ENTRIES);
        }
        let host = self.tagged(heap);
        self.value_slot(entry).set(heap, host, value);
        self.details_slot(entry)
            .set(heap, host, Smi::new(details).into_tagged());
    }

    /// Rehash every live entry into `new` (capacity already set).
    pub fn clone_shallow<'s>(
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        original: &Handle<'s, NumberDictionary>,
    ) -> Handle<'s, NumberDictionary> {
        let source = scope.handle(original.as_tagged(heap));
        let capacity = source.as_tagged(heap).capacity();
        let clone =
            heap.allocate_handle::<NumberDictionary>(NumberDictionaryInit { capacity }, scope);
        let target = clone.as_tagged(heap);
        let host = target.tagged(heap);
        target
            .nof
            .set(heap, host, Smi::new(source.as_tagged(heap).nof() as i64));
        target
            .nod
            .set(heap, host, Smi::new(source.as_tagged(heap).nod() as i64));
        target
            .flags
            .set(heap, host, source.as_tagged(heap).flags.get(heap));
        for entry in 0..capacity {
            target.key_slot(entry).set(
                heap,
                host,
                source.as_tagged(heap).key_slot(entry).get(heap),
            );
            target
                .value_slot(entry)
                .set(heap, host, source.as_tagged(heap).value_at(heap, entry));
            target.details_slot(entry).set(
                heap,
                host,
                Smi::new(source.as_tagged(heap).details_at(heap, entry)).into_tagged(),
            );
        }
        clone
    }

    fn rehash_into(&self, heap: &Heap, new: Tagged<'_, NumberDictionary>) {
        for entry in 0..self.capacity() {
            let Some(index) = self.key_at(heap, entry) else {
                continue;
            };
            let target = new.find_insertion(heap, index);
            let host = new.tagged(heap);
            new.key_slot(target)
                .set(heap, host, Smi::new(index as i64).into_tagged());
            new.value_slot(target)
                .set(heap, host, self.value_at(heap, entry));
            new.details_slot(target).set(
                heap,
                host,
                Smi::new(self.details_at(heap, entry)).into_tagged(),
            );
        }
        let host = new.tagged(heap);
        new.nof.set(heap, host, Smi::new(self.nof() as i64));
        new.nod.set(heap, host, Smi::new(0));
        // data- and attribute-entry flags stay sticky across a rehash
        new.flags.set(
            heap,
            new.tagged(heap),
            Smi::new(self.flags.to_smi_unchecked().value()),
        );
    }

    /// Grow (or same-size de-tombstone) if needed, returning the table
    /// to use: either `dict` itself or a fresh rehashed copy.
    pub fn ensure_capacity<'s>(
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        dict: &Handle<'s, NumberDictionary>,
    ) -> Handle<'s, NumberDictionary> {
        if dict.as_tagged(heap).has_sufficient_capacity(1) {
            return *dict;
        }
        let nof = dict.as_tagged(heap).nof();
        let fresh = heap.allocate_handle::<NumberDictionary>(
            NumberDictionaryInit {
                capacity: Self::compute_capacity(nof + 1),
            },
            scope,
        );
        dict.as_tagged(heap)
            .rehash_into(heap, fresh.as_tagged(heap));
        fresh
    }

    /// Insert or overwrite `index`. Returns the table to install (either
    /// the original or a grown copy).
    pub fn insert<'s>(
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        dict: &Handle<'s, NumberDictionary>,
        index: usize,
        value: Handle<'_, Value>,
        details: i64,
    ) -> Handle<'s, NumberDictionary> {
        let current = *dict;
        if current
            .as_tagged(heap)
            .set_in_place(heap, index, value.as_tagged(heap), details)
        {
            return current;
        }
        let table = Self::ensure_capacity(heap, scope, &current);
        {
            let t = table.as_tagged(heap);
            let entry = t.find_insertion(heap, index);
            let host = t.tagged(heap);
            let reused_tombstone = t.key_word(heap, entry) == heap.known().the_hole.get(heap);
            t.key_slot(entry)
                .set(heap, host, Smi::new(index as i64).into_tagged());
            t.value_slot(entry).set(heap, host, value.as_tagged(heap));
            t.details_slot(entry)
                .set(heap, host, Smi::new(details).into_tagged());
            if details != DETAILS_DATA {
                t.set_flag(heap, FLAG_ATTRIBUTE_ENTRIES);
            }
            let nof = t.nof() + 1;
            t.nof.set(heap, host, Smi::new(nof as i64));
            if reused_tombstone {
                t.nod.set(heap, host, Smi::new((t.nod() - 1) as i64));
            }
        }
        table.as_tagged(heap).note_index(heap, index);
        table
    }

    /// Remove `index` if present (tombstone; no shrink).
    pub fn delete(&self, heap: &Heap, index: usize) -> bool {
        let Some(entry) = self.find(heap, index) else {
            return false;
        };
        let host = self.tagged(heap);
        let hole = heap.known().the_hole.get(heap).erase();
        self.key_slot(entry).set(heap, host, hole);
        self.value_slot(entry).set(heap, host, hole);
        self.nof.set(heap, host, Smi::new((self.nof() - 1) as i64));
        self.nod.set(heap, host, Smi::new((self.nod() + 1) as i64));
        true
    }

    /// Iterate live entries in slot order (NOT index order — callers
    /// that need ascending indices must sort).
    pub fn for_each_entry<'a>(
        &self,
        heap: &'a Heap,
        mut f: impl FnMut(usize, Tagged<'a, Value>, i64),
    ) {
        for entry in 0..self.capacity() {
            let Some(index) = self.key_at(heap, entry) else {
                continue;
            };
            f(
                index,
                self.value_at(heap, entry),
                self.details_at(heap, entry),
            );
        }
    }
}

impl HeapObject for NumberDictionary {
    const KIND: ObjectKind = ObjectKind::NumberDictionary;
    type Init<'a> = NumberDictionaryInit;

    fn layout_for(config: &Self::Init<'_>) -> Layout {
        Self::layout_for(config.capacity)
    }

    fn init(&mut self, heap: &Heap, config: &Self::Init<'_>) {
        let host = self.tagged(heap);
        self.header
            .map
            .init(heap.known().number_dictionary_map.get(heap));
        self.capacity
            .set(heap, host, Smi::new(config.capacity as i64));
        self.nof.set(heap, host, Smi::new(0));
        self.nod.set(heap, host, Smi::new(0));
        self.flags.set(heap, host, Smi::new(0));
        let undefined = heap.known().undefined.get(heap).erase();
        for entry in 0..config.capacity {
            self.key_slot(entry).set(heap, host, undefined);
            self.value_slot(entry).set(heap, host, undefined);
            self.details_slot(entry).set(heap, host, undefined);
        }
    }

    fn header(&self) -> &Header {
        &self.header
    }

    fn layout(&self) -> Layout {
        Self::layout_for(self.capacity())
    }
}

impl EdgeVisitable for NumberDictionary {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        visitor.visit_atomic(self.header.map.as_raw());
        visitor.visit(self.capacity.as_raw());
        visitor.visit(self.nof.as_raw());
        visitor.visit(self.nod.as_raw());
        visitor.visit(self.flags.as_raw());
        for slot in self.entry_slots() {
            visitor.visit(slot.as_raw());
        }
    }
}
