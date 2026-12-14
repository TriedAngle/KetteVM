use crate::{
    Dynamic, EdgeVisitable, GcAlloc, GcObject, GcSlot, Handle, HandleScope, Header, Heap, HeapRef,
    Map, ObjectVtable, SlotFlags, Smi, Value, Visitor,
};
use bitflags::bitflags;
use core::alloc::Layout;

/// Sparse-array elements backing store: open-addressing hash table keyed by array index.
#[repr(C)]
pub struct NumberDictionary {
    pub header: Header,
    pub capacity: Smi,
    pub nof: GcSlot<Smi>,
    pub nod: GcSlot<Smi>,
    pub flags: GcSlot<Smi>,
    pub entries: [GcSlot<Dynamic>; 0],
}

pub const ENTRY_WORDS: usize = 3;

bitflags! {
    #[derive(Copy, Clone, Debug, PartialEq, Eq)]
    struct DictFlags: i64 {
        const SLOW_ELEMENTS = 1 << 0;
        const ATTRIBUTE_ENTRIES = 1 << 1;
    }
}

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
            Layout::array::<GcSlot<Dynamic>>(capacity * ENTRY_WORDS).expect("entries layout");
        Layout::new::<Self>()
            .extend(entries)
            .expect("dictionary layout")
            .0
    }

    pub fn capacity(&self) -> usize {
        self.capacity.value() as usize
    }

    pub fn nof(&self) -> usize {
        self.nof.to_smi_unchecked().value() as usize
    }

    pub fn nod(&self) -> usize {
        self.nod.to_smi_unchecked().value() as usize
    }

    fn dict_flags(&self) -> DictFlags {
        DictFlags::from_bits_truncate(self.flags.to_smi_unchecked().value())
    }

    pub fn requires_slow_elements(&self) -> bool {
        self.dict_flags().contains(DictFlags::SLOW_ELEMENTS)
    }

    pub fn max_number_key(&self) -> usize {
        (self.flags.to_smi_unchecked().value() >> MAX_KEY_SHIFT) as usize
    }

    pub fn can_densify(&self) -> bool {
        self.dict_flags().is_empty()
    }

    fn set_flag(&self, _heap: &Heap, flag: DictFlags) {
        let flags = self.flags.to_smi_unchecked().value();
        if flags & flag.bits() == 0 {
            self.flags.set_smi(Smi::new(flags | flag.bits()));
        }
    }

    pub fn require_slow(&self, heap: &Heap) {
        if !self.requires_slow_elements() {
            self.set_requires_slow_elements(heap);
        }
    }

    fn set_requires_slow_elements(&self, heap: &Heap) {
        self.set_flag(heap, DictFlags::SLOW_ELEMENTS);
    }

    pub fn note_index(&self, heap: &Heap, index: usize) {
        let flags = self.flags.to_smi_unchecked().value();
        if DictFlags::from_bits_truncate(flags).contains(DictFlags::SLOW_ELEMENTS) {
            return;
        }
        if index > REQUIRES_SLOW_LIMIT {
            self.set_requires_slow_elements(heap);
            return;
        }
        let current = (flags >> MAX_KEY_SHIFT) as usize;
        if index > current {
            let updated = (flags & DictFlags::all().bits()) | ((index as i64) << MAX_KEY_SHIFT);
            self.flags.set_smi(Smi::new(updated));
        }
    }

    fn entry_ptr(&self, entry: usize) -> *mut GcSlot<Dynamic> {
        debug_assert!(entry < self.capacity());
        unsafe { self.entries.as_ptr().add(entry * ENTRY_WORDS) as *mut GcSlot<Dynamic> }
    }

    fn key_slot(&self, entry: usize) -> &GcSlot<Dynamic> {
        unsafe { &*self.entry_ptr(entry) }
    }

    fn value_slot(&self, entry: usize) -> &GcSlot<Dynamic> {
        unsafe { &*self.entry_ptr(entry).add(1) }
    }

    fn details_slot(&self, entry: usize) -> &GcSlot<Dynamic> {
        unsafe { &*self.entry_ptr(entry).add(2) }
    }

    fn entry_slots(&self) -> &[GcSlot<Dynamic>] {
        let len = self.capacity() * ENTRY_WORDS;
        unsafe { core::slice::from_raw_parts(self.entries.as_ptr(), len) }
    }

    fn key_word<'a>(&self, heap: &'a Heap, entry: usize) -> Value<'a> {
        self.key_slot(entry).get(heap)
    }

    pub fn value_at<'a>(&self, heap: &'a Heap, entry: usize) -> Value<'a> {
        self.value_slot(entry).get(heap)
    }

    pub fn details_at(&self, heap: &Heap, entry: usize) -> SlotFlags {
        self.details_slot(entry)
            .get(heap)
            .to_i64()
            .map_or(SlotFlags::DATA, |bits| SlotFlags::new(bits as u64))
    }

    pub fn is_accessor_at(&self, heap: &Heap, entry: usize) -> bool {
        self.details_at(heap, entry).is_accessor()
    }

    pub fn key_at(&self, heap: &Heap, entry: usize) -> Option<usize> {
        let key = self.key_word(heap, entry);
        if key.is_strong_ptr() {
            return None;
        }
        key.to_i64().map(|v| v as usize)
    }

    fn hash(index: usize) -> u32 {
        let h = (index as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        (h >> 32) as u32
    }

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

    pub fn set_in_place(
        &self,
        heap: &Heap,
        index: usize,
        value: Value<'_>,
        details: SlotFlags,
    ) -> bool {
        match self.find(heap, index) {
            Some(entry) => {
                self.set_entry(heap, entry, value, details);
                true
            }
            None => false,
        }
    }

    pub fn set_entry(&self, heap: &Heap, entry: usize, value: Value<'_>, details: SlotFlags) {
        if details != SlotFlags::DATA {
            self.set_flag(heap, DictFlags::ATTRIBUTE_ENTRIES);
        }
        self.value_slot(entry).set(heap, self, value);
        self.details_slot(entry)
            .set(heap, self, Smi::new(details.bits() as i64).into_value());
    }

    pub fn clone_shallow<'s>(
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        original: &Handle<'s, NumberDictionary>,
    ) -> Handle<'s, NumberDictionary> {
        let source = scope.handle(original.get(heap));
        let capacity = source.get(heap).capacity();
        let clone =
            heap.allocate_handle::<NumberDictionary>(NumberDictionaryInit { capacity }, scope);
        let target = clone.get(heap);
        let src = source.get(heap);
        target.nof.set_smi(Smi::new(src.nof() as i64));
        target.nod.set_smi(Smi::new(src.nod() as i64));
        target.flags.set_smi(src.flags.to_smi_unchecked());
        for entry in 0..capacity {
            target
                .key_slot(entry)
                .set(heap, target, src.key_slot(entry).get(heap));
            target
                .value_slot(entry)
                .set(heap, target, src.value_at(heap, entry));
            target.details_slot(entry).set(
                heap,
                target,
                Smi::new(src.details_at(heap, entry).bits() as i64).into_value(),
            );
        }
        clone
    }

    fn rehash_into(&self, heap: &Heap, new: HeapRef<'_, NumberDictionary>) {
        for entry in 0..self.capacity() {
            let Some(index) = self.key_at(heap, entry) else {
                continue;
            };
            let target = new.find_insertion(heap, index);
            new.key_slot(target)
                .set(heap, new, Smi::new(index as i64).into_value());
            new.value_slot(target)
                .set(heap, new, self.value_at(heap, entry));
            new.details_slot(target).set(
                heap,
                new,
                Smi::new(self.details_at(heap, entry).bits() as i64).into_value(),
            );
        }
        new.nof.set_smi(Smi::new(self.nof() as i64));
        new.nod.set_smi(Smi::new(0));
        new.flags.set_smi(self.flags.to_smi_unchecked());
    }

    pub fn ensure_capacity<'s>(
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        dict: &Handle<'s, NumberDictionary>,
    ) -> Handle<'s, NumberDictionary> {
        if dict.get(heap).has_sufficient_capacity(1) {
            return *dict;
        }
        let nof = dict.get(heap).nof();
        let fresh = heap.allocate_handle::<NumberDictionary>(
            NumberDictionaryInit {
                capacity: Self::compute_capacity(nof + 1),
            },
            scope,
        );
        dict.get(heap).rehash_into(heap, fresh.get(heap));
        fresh
    }

    pub fn insert<'s>(
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        dict: &Handle<'s, NumberDictionary>,
        index: usize,
        value: Handle<'_, Dynamic>,
        details: SlotFlags,
    ) -> Handle<'s, NumberDictionary> {
        let current = *dict;
        if current
            .get(heap)
            .set_in_place(heap, index, value.get(heap), details)
        {
            return current;
        }
        let table = Self::ensure_capacity(heap, scope, &current);
        {
            let t = table.get(heap);
            let entry = t.find_insertion(heap, index);
            let reused_tombstone = t.key_word(heap, entry) == heap.known().the_hole.get(heap);
            t.key_slot(entry)
                .set(heap, t, Smi::new(index as i64).into_value());
            t.value_slot(entry).set(heap, t, value.get(heap));
            t.details_slot(entry)
                .set(heap, t, Smi::new(details.bits() as i64).into_value());
            if details != SlotFlags::DATA {
                t.set_flag(heap, DictFlags::ATTRIBUTE_ENTRIES);
            }
            let nof = t.nof() + 1;
            t.nof.set_smi(Smi::new(nof as i64));
            if reused_tombstone {
                t.nod.set_smi(Smi::new((t.nod() - 1) as i64));
            }
        }
        table.get(heap).note_index(heap, index);
        table
    }

    pub fn delete(&self, heap: &Heap, index: usize) -> bool {
        let Some(entry) = self.find(heap, index) else {
            return false;
        };
        let hole = heap.known().the_hole.get(heap).erase();
        self.key_slot(entry).set(heap, self, hole);
        self.value_slot(entry).set(heap, self, hole);
        self.nof.set_smi(Smi::new((self.nof() - 1) as i64));
        self.nod.set_smi(Smi::new((self.nod() + 1) as i64));
        true
    }

    pub fn for_each_entry<'a>(
        &self,
        heap: &'a Heap,
        mut f: impl FnMut(usize, Value<'a>, SlotFlags),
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

static NUMBER_DICTIONARY_VTABLE: ObjectVtable =
    ObjectVtable::new::<NumberDictionary>("NumberDictionary", None);

unsafe impl GcObject for NumberDictionary {
    #[inline(always)]
    fn matches_map(map: &Map) -> bool {
        core::ptr::eq(map.vtable(), &NUMBER_DICTIONARY_VTABLE)
    }

    fn header(&self) -> &Header {
        &self.header
    }
}

impl GcAlloc for NumberDictionary {
    type Init<'a> = NumberDictionaryInit;
    const VTABLE: &'static ObjectVtable = &NUMBER_DICTIONARY_VTABLE;

    fn layout_for(config: &Self::Init<'_>) -> Layout {
        Self::layout_for(config.capacity)
    }

    fn init(&mut self, heap: &Heap, config: &Self::Init<'_>) {
        self.header
            .map
            .init_value(heap.known().number_dictionary_map.get(heap));
        self.capacity = Smi::new(config.capacity as i64);
        self.nof.set_smi(Smi::new(0));
        self.nod.set_smi(Smi::new(0));
        self.flags.set_smi(Smi::new(0));
        let undefined = heap.known().undefined.get(heap).erase();
        for entry in 0..config.capacity {
            self.key_slot(entry).set(heap, &*self, undefined);
            self.value_slot(entry).set(heap, &*self, undefined);
            self.details_slot(entry).set(heap, &*self, undefined);
        }
    }

    fn layout(&self) -> Layout {
        Self::layout_for(self.capacity())
    }
}

impl EdgeVisitable for NumberDictionary {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        visitor.visit_atomic(self.header.map.as_raw());
        for slot in self.entry_slots() {
            visitor.visit(slot.as_raw());
        }
    }
}
