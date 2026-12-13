use crate::{
    Atom, DETAILS_ACCESSOR, DETAILS_DATA, EdgeVisitable, GcSlot, Handle, HandleScope, Header, Heap,
    HeapObject, Map, MapInit, MapKind, NumberDictionary, Object, ObjectKind, SlotFlags, SlotName,
    Smi, StringRef, Tagged, Value, Visitor,
};
use core::alloc::Layout;

/// Sparse named-property store: open-addressing table keyed by `SlotName`.
/// Entries are `[key | value | details | order]`; `order` is the creation
/// sequence used by `[[OwnPropertyKeys]]`, and re-added names move to the end.
#[repr(C)]
pub struct NameDictionary {
    pub header: Header,
    pub capacity: GcSlot<Smi>,
    pub nof: GcSlot<Smi>,
    pub nod: GcSlot<Smi>,
    pub next_order: GcSlot<Smi>,
    pub entries: [GcSlot<Value>; 0],
}

pub const NAME_ENTRY_WORDS: usize = 4;

pub struct NameDictionaryInit {
    pub capacity: usize,
}

impl NameDictionary {
    pub fn layout_for(capacity: usize) -> Layout {
        let entries =
            Layout::array::<GcSlot<Value>>(capacity * NAME_ENTRY_WORDS).expect("entries layout");
        Layout::new::<Self>()
            .extend(entries)
            .expect("name dictionary layout")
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

    fn next_order(&self) -> usize {
        self.next_order.to_smi_unchecked().value() as usize
    }

    fn entry_ptr(&self, entry: usize) -> *mut GcSlot<Value> {
        debug_assert!(entry < self.capacity());
        unsafe { self.entries.as_ptr().add(entry * NAME_ENTRY_WORDS) as *mut GcSlot<Value> }
    }

    fn key_slot(&self, entry: usize) -> &GcSlot<Value> {
        unsafe { &*self.entry_ptr(entry) }
    }

    pub fn value_slot(&self, entry: usize) -> &GcSlot<Value> {
        unsafe { &*self.entry_ptr(entry).add(1) }
    }

    fn details_slot(&self, entry: usize) -> &GcSlot<Value> {
        unsafe { &*self.entry_ptr(entry).add(2) }
    }

    fn order_slot(&self, entry: usize) -> &GcSlot<Value> {
        unsafe { &*self.entry_ptr(entry).add(3) }
    }

    fn entry_slots(&self) -> &[GcSlot<Value>] {
        let len = self.capacity() * NAME_ENTRY_WORDS;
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

    pub fn order_at(&self, heap: &Heap, entry: usize) -> usize {
        self.order_slot(entry).get(heap).to_i64().unwrap_or(0) as usize
    }

    pub fn is_accessor_at(&self, heap: &Heap, entry: usize) -> bool {
        self.details_at(heap, entry) & DETAILS_ACCESSOR != 0
    }

    pub fn key_at<'a>(&self, heap: &'a Heap, entry: usize) -> Option<Tagged<'a, SlotName>> {
        let key = self.key_word(heap, entry);
        if key == heap.known().undefined.get(heap) || key == heap.known().the_hole.get(heap) {
            None
        } else {
            Some(key.as_name())
        }
    }

    fn hash(heap: &Heap, key: Tagged<'_, SlotName>) -> u32 {
        let word = key.erase();
        if let Some(i) = word.to_i64() {
            return Self::mix(i as u64);
        }
        if let Some(s) = StringRef::try_from(heap, word) {
            let hash = match s {
                StringRef::Flat(s) => s.hash(heap),
                StringRef::Utf8(s) => s.hash(heap),
                StringRef::External(s) => s.hash(heap),
            };
            return Self::mix(hash as u64);
        }
        if let Some(atom) = word.get_as::<Atom>(heap) {
            return Self::mix(atom.name(heap).hash(heap) as u64);
        }
        // Symbols compare by identity; one bucket keeps the hash stable.
        0
    }

    fn mix(mut h: u64) -> u32 {
        h ^= h >> 33;
        h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
        h ^= h >> 33;
        (h >> 32) as u32
    }

    /// Probe for `key`; `None` when absent.
    pub fn find(&self, heap: &Heap, key: Tagged<'_, SlotName>) -> Option<usize> {
        let capacity = self.capacity();
        let mask = capacity - 1;
        let mut entry = (Self::hash(heap, key) as usize) & mask;
        let mut step = 1usize;
        loop {
            let word = self.key_word(heap, entry);
            if word == heap.known().undefined.get(heap) {
                return None;
            }
            if word != heap.known().the_hole.get(heap) && word.ptr_eq(key.erase()) {
                return Some(entry);
            }
            entry = (entry + step) & mask;
            step += 1;
        }
    }

    fn find_insertion(&self, heap: &Heap, key: Tagged<'_, SlotName>) -> usize {
        let capacity = self.capacity();
        let mask = capacity - 1;
        let hole = heap.known().the_hole.get(heap);
        let undefined = heap.known().undefined.get(heap);
        let mut entry = (Self::hash(heap, key) as usize) & mask;
        let mut step = 1usize;
        loop {
            let word = self.key_word(heap, entry);
            if word == undefined || word == hole {
                return entry;
            }
            entry = (entry + step) & mask;
            step += 1;
        }
    }

    pub fn compute_capacity(at_least: usize) -> usize {
        NumberDictionary::compute_capacity(at_least)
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

    /// Overwrite the value/details of an existing entry.
    pub fn set_entry(&self, heap: &Heap, entry: usize, value: Tagged<'_, Value>, details: i64) {
        let host = self.tagged(heap);
        self.value_slot(entry).set(heap, host, value);
        self.details_slot(entry)
            .set(heap, host, Smi::new(details).into_tagged());
    }

    /// Insert or overwrite `key`; returns the table to install.
    pub fn insert<'s>(
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        dict: &Handle<'s, NameDictionary>,
        key: Handle<'_, SlotName>,
        value: Handle<'_, Value>,
        details: i64,
    ) -> Handle<'s, NameDictionary> {
        let current = *dict;
        if let Some(entry) = current.as_tagged(heap).find(heap, key.as_tagged(heap)) {
            current
                .as_tagged(heap)
                .set_entry(heap, entry, value.as_tagged(heap), details);
            return current;
        }
        let table = Self::ensure_capacity(heap, scope, &current);
        {
            let t = table.as_tagged(heap);
            let entry = t.find_insertion(heap, key.as_tagged(heap));
            let host = t.tagged(heap);
            let reused_tombstone = t.key_word(heap, entry) == heap.known().the_hole.get(heap);
            t.key_slot(entry)
                .set(heap, host, key.as_tagged(heap).erase());
            t.value_slot(entry).set(heap, host, value.as_tagged(heap));
            t.details_slot(entry)
                .set(heap, host, Smi::new(details).into_tagged());
            let order = t.next_order();
            t.order_slot(entry)
                .set(heap, host, Smi::new(order as i64).into_tagged());
            t.next_order.set(heap, host, Smi::new((order + 1) as i64));
            let nof = t.nof() + 1;
            t.nof.set(heap, host, Smi::new(nof as i64));
            if reused_tombstone {
                t.nod.set(heap, host, Smi::new((t.nod() - 1) as i64));
            }
        }
        table
    }

    /// Remove `key` if present (tombstone; no shrink).
    pub fn delete(&self, heap: &Heap, key: Tagged<'_, SlotName>) -> bool {
        let Some(entry) = self.find(heap, key) else {
            return false;
        };
        let host = self.tagged(heap);
        let hole = heap.known().the_hole.get(heap).erase();
        self.key_slot(entry).set(heap, host, hole);
        self.value_slot(entry).set(heap, host, hole);
        self.details_slot(entry).set(heap, host, hole);
        self.order_slot(entry).set(heap, host, hole);
        self.nof.set(heap, host, Smi::new((self.nof() - 1) as i64));
        self.nod.set(heap, host, Smi::new((self.nod() + 1) as i64));
        true
    }

    /// Iterate live entries in slot order, with their creation order.
    pub fn for_each_entry<'a>(
        &self,
        heap: &'a Heap,
        mut f: impl FnMut(Tagged<'a, SlotName>, Tagged<'a, Value>, i64, usize),
    ) {
        for entry in 0..self.capacity() {
            let Some(key) = self.key_at(heap, entry) else {
                continue;
            };
            f(
                key,
                self.value_at(heap, entry),
                self.details_at(heap, entry),
                self.order_at(heap, entry),
            );
        }
    }

    pub fn clone_shallow<'s>(
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        original: &Handle<'s, NameDictionary>,
    ) -> Handle<'s, NameDictionary> {
        let source = scope.handle(original.as_tagged(heap));
        let capacity = source.as_tagged(heap).capacity();
        let clone = heap.allocate_handle::<NameDictionary>(NameDictionaryInit { capacity }, scope);
        let target = clone.as_tagged(heap);
        let host = target.tagged(heap);
        target
            .nof
            .set(heap, host, Smi::new(source.as_tagged(heap).nof() as i64));
        target
            .nod
            .set(heap, host, Smi::new(source.as_tagged(heap).nod() as i64));
        target.next_order.set(
            heap,
            host,
            Smi::new(source.as_tagged(heap).next_order() as i64),
        );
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
            target.order_slot(entry).set(
                heap,
                host,
                source.as_tagged(heap).order_slot(entry).get(heap),
            );
        }
        clone
    }

    fn rehash_into(&self, heap: &Heap, new: Tagged<'_, NameDictionary>) {
        for entry in 0..self.capacity() {
            let Some(key) = self.key_at(heap, entry) else {
                continue;
            };
            let target = new.find_insertion(heap, key);
            let host = new.tagged(heap);
            new.key_slot(target).set(heap, host, key.erase());
            new.value_slot(target)
                .set(heap, host, self.value_at(heap, entry));
            new.details_slot(target).set(
                heap,
                host,
                Smi::new(self.details_at(heap, entry)).into_tagged(),
            );
            new.order_slot(target).set(
                heap,
                host,
                Smi::new(self.order_at(heap, entry) as i64).into_tagged(),
            );
        }
        let host = new.tagged(heap);
        new.nof.set(heap, host, Smi::new(self.nof() as i64));
        new.nod.set(heap, host, Smi::new(0));
        new.next_order
            .set(heap, host, Smi::new(self.next_order() as i64));
    }

    pub fn ensure_capacity<'s>(
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        dict: &Handle<'s, NameDictionary>,
    ) -> Handle<'s, NameDictionary> {
        if dict.as_tagged(heap).has_sufficient_capacity(1) {
            return *dict;
        }
        let nof = dict.as_tagged(heap).nof();
        let fresh = heap.allocate_handle::<NameDictionary>(
            NameDictionaryInit {
                capacity: Self::compute_capacity(nof + 1),
            },
            scope,
        );
        dict.as_tagged(heap)
            .rehash_into(heap, fresh.as_tagged(heap));
        fresh
    }

    /// Migrate a fast-properties object to a `NameDictionary` backing store.
    /// Returns the old map so the caller can invalidate dependent prototype chains.
    pub fn migrate_object<'s>(
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        receiver: Handle<'_, Object>,
    ) -> Handle<'s, Map> {
        let (old_map, kind, prototype, rows) = {
            let obj = receiver.as_tagged(heap);
            let map = obj.map(heap);
            let rows: Vec<(Handle<'_, SlotName>, SlotFlags, Handle<'_, Value>)> = map
                .descriptors()
                .iter()
                .map(|d| {
                    let value = if d.flags().is_accessor() {
                        d.value.get(heap)
                    } else {
                        obj.slot(heap, d.offset()).get(heap)
                    };
                    (scope.handle(d.name(heap)), d.flags(), scope.handle(value))
                })
                .collect();
            (
                scope.handle(map),
                map.kind(),
                scope.handle(map.prototype.get(heap)),
                rows,
            )
        };
        let map = heap.allocate_handle::<Map>(
            MapInit {
                kind: kind.union(MapKind::PROPERTIES_DICTIONARY),
                value_slot_count: 0,
                descriptors: &[],
                prototype,
            },
            scope,
        );
        let mut dict = heap.allocate_handle::<NameDictionary>(
            NameDictionaryInit {
                capacity: Self::compute_capacity(rows.len()),
            },
            scope,
        );
        for (name, flags, value) in &rows {
            dict = Self::insert(heap, scope, &dict, *name, *value, flags.bits() as i64);
        }
        let slots = heap.allocate_hole_array(1).as_handle(scope);
        slots
            .as_tagged(heap)
            .set(heap, 0, dict.as_tagged(heap).erase());
        let obj = receiver.as_tagged(heap);
        let host = obj.erase();
        obj.slots.set(heap, host, slots.as_tagged(heap));
        obj.header.set_map(heap, host, map.as_tagged(heap));
        old_map
    }
}

impl HeapObject for NameDictionary {
    const KIND: ObjectKind = ObjectKind::NameDictionary;
    type Init<'a> = NameDictionaryInit;

    fn layout_for(config: &Self::Init<'_>) -> Layout {
        Self::layout_for(config.capacity)
    }

    fn init(&mut self, heap: &Heap, config: &Self::Init<'_>) {
        let host = self.tagged(heap);
        self.header
            .map
            .init(heap.known().name_dictionary_map.get(heap));
        self.capacity
            .set(heap, host, Smi::new(config.capacity as i64));
        self.nof.set(heap, host, Smi::new(0));
        self.nod.set(heap, host, Smi::new(0));
        self.next_order.set(heap, host, Smi::new(0));
        let undefined = heap.known().undefined.get(heap).erase();
        for entry in 0..config.capacity {
            self.key_slot(entry).set(heap, host, undefined);
            self.value_slot(entry).set(heap, host, undefined);
            self.details_slot(entry).set(heap, host, undefined);
            self.order_slot(entry).set(heap, host, undefined);
        }
    }

    fn header(&self) -> &Header {
        &self.header
    }

    fn layout(&self) -> Layout {
        Self::layout_for(self.capacity())
    }
}

impl EdgeVisitable for NameDictionary {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        visitor.visit_atomic(self.header.map.as_raw());
        visitor.visit(self.capacity.as_raw());
        visitor.visit(self.nof.as_raw());
        visitor.visit(self.nod.as_raw());
        visitor.visit(self.next_order.as_raw());
        for slot in self.entry_slots() {
            visitor.visit(slot.as_raw());
        }
    }
}
