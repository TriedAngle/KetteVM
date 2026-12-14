use crate::{
    Atom, Dynamic, EdgeVisitable, GcAlloc, GcObject, GcSlot, Handle, HandleScope, Header, Heap,
    HeapRef, Map, MapInit, MapKind, Name, NumberDictionary, Object, ObjectVtable, SlotFlags,
    SlotName, Smi, StringRef, Value, Visitor,
};
use core::alloc::Layout;

/// Sparse named-property store: open-addressing table keyed by `SlotName`.
/// Entries are `[key | value | details | order]`.
#[repr(C)]
pub struct NameDictionary {
    pub header: Header,
    pub capacity: Smi,
    pub nof: GcSlot<Smi>,
    pub nod: GcSlot<Smi>,
    pub next_order: GcSlot<Smi>,
    pub entries: [GcSlot<Dynamic>; 0],
}

pub const NAME_ENTRY_WORDS: usize = 4;

pub struct NameDictionaryInit {
    pub capacity: usize,
}

impl NameDictionary {
    pub fn layout_for(capacity: usize) -> Layout {
        let entries =
            Layout::array::<GcSlot<Dynamic>>(capacity * NAME_ENTRY_WORDS).expect("entries layout");
        Layout::new::<Self>()
            .extend(entries)
            .expect("name dictionary layout")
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

    fn next_order(&self) -> usize {
        self.next_order.to_smi_unchecked().value() as usize
    }

    fn entry_ptr(&self, entry: usize) -> *mut GcSlot<Dynamic> {
        debug_assert!(entry < self.capacity());
        unsafe { self.entries.as_ptr().add(entry * NAME_ENTRY_WORDS) as *mut GcSlot<Dynamic> }
    }

    fn key_slot(&self, entry: usize) -> &GcSlot<Dynamic> {
        unsafe { &*self.entry_ptr(entry) }
    }

    pub fn value_slot(&self, entry: usize) -> &GcSlot<Dynamic> {
        unsafe { &*self.entry_ptr(entry).add(1) }
    }

    fn details_slot(&self, entry: usize) -> &GcSlot<Dynamic> {
        unsafe { &*self.entry_ptr(entry).add(2) }
    }

    fn order_slot(&self, entry: usize) -> &GcSlot<Dynamic> {
        unsafe { &*self.entry_ptr(entry).add(3) }
    }

    fn entry_slots(&self) -> &[GcSlot<Dynamic>] {
        let len = self.capacity() * NAME_ENTRY_WORDS;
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

    pub fn order_at(&self, heap: &Heap, entry: usize) -> usize {
        self.order_slot(entry).get(heap).to_i64().unwrap_or(0) as usize
    }

    pub fn is_accessor_at(&self, heap: &Heap, entry: usize) -> bool {
        self.details_at(heap, entry).is_accessor()
    }

    pub fn key_at<'a>(&self, heap: &'a Heap, entry: usize) -> Option<Name<'a>> {
        let key = self.key_word(heap, entry);
        if key == heap.known().undefined.get(heap) || key == heap.known().the_hole.get(heap) {
            None
        } else {
            Some(key.as_name())
        }
    }

    fn hash(heap: &Heap, key: Name<'_>) -> u32 {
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
        0
    }

    fn mix(mut h: u64) -> u32 {
        h ^= h >> 33;
        h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
        h ^= h >> 33;
        (h >> 32) as u32
    }

    pub fn find(&self, heap: &Heap, key: Name<'_>) -> Option<usize> {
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

    fn find_insertion(&self, heap: &Heap, key: Name<'_>) -> usize {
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

    pub fn set_entry(&self, heap: &Heap, entry: usize, value: Value<'_>, details: SlotFlags) {
        self.value_slot(entry).set(heap, self, value);
        self.details_slot(entry)
            .set(heap, self, Smi::new(details.bits() as i64).into_value());
    }

    pub fn insert<'s>(
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        dict: &Handle<'s, NameDictionary>,
        key: Handle<'_, SlotName>,
        value: Handle<'_, Dynamic>,
        details: SlotFlags,
    ) -> Handle<'s, NameDictionary> {
        let current = *dict;
        if let Some(entry) = current.get(heap).find(heap, key.get(heap)) {
            current
                .get(heap)
                .set_entry(heap, entry, value.get(heap), details);
            return current;
        }
        let table = Self::ensure_capacity(heap, scope, &current);
        {
            let t = table.get(heap);
            let entry = t.find_insertion(heap, key.get(heap));
            let reused_tombstone = t.key_word(heap, entry) == heap.known().the_hole.get(heap);
            t.key_slot(entry).set(heap, t, key.get(heap).erase());
            t.value_slot(entry).set(heap, t, value.get(heap));
            t.details_slot(entry)
                .set(heap, t, Smi::new(details.bits() as i64).into_value());
            let order = t.next_order();
            t.order_slot(entry)
                .set(heap, t, Smi::new(order as i64).into_value());
            t.next_order.set_smi(Smi::new((order + 1) as i64));
            let nof = t.nof() + 1;
            t.nof.set_smi(Smi::new(nof as i64));
            if reused_tombstone {
                t.nod.set_smi(Smi::new((t.nod() - 1) as i64));
            }
        }
        table
    }

    pub fn delete(&self, heap: &Heap, key: Name<'_>) -> bool {
        let Some(entry) = self.find(heap, key) else {
            return false;
        };
        let hole = heap.known().the_hole.get(heap).erase();
        self.key_slot(entry).set(heap, self, hole);
        self.value_slot(entry).set(heap, self, hole);
        self.details_slot(entry).set(heap, self, hole);
        self.order_slot(entry).set(heap, self, hole);
        self.nof.set_smi(Smi::new((self.nof() - 1) as i64));
        self.nod.set_smi(Smi::new((self.nod() + 1) as i64));
        true
    }

    pub fn for_each_entry<'a>(
        &self,
        heap: &'a Heap,
        mut f: impl FnMut(Name<'a>, Value<'a>, SlotFlags, usize),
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
        let source = scope.handle(original.get(heap));
        let capacity = source.get(heap).capacity();
        let clone = heap.allocate_handle::<NameDictionary>(NameDictionaryInit { capacity }, scope);
        let target = clone.get(heap);
        let src = source.get(heap);
        target.nof.set_smi(Smi::new(src.nof() as i64));
        target.nod.set_smi(Smi::new(src.nod() as i64));
        target.next_order.set_smi(Smi::new(src.next_order() as i64));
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
            target
                .order_slot(entry)
                .set(heap, target, src.order_slot(entry).get(heap));
        }
        clone
    }

    fn rehash_into(&self, heap: &Heap, new: HeapRef<'_, NameDictionary>) {
        for entry in 0..self.capacity() {
            let Some(key) = self.key_at(heap, entry) else {
                continue;
            };
            let target = new.find_insertion(heap, key);
            new.key_slot(target).set(heap, new, key.erase());
            new.value_slot(target)
                .set(heap, new, self.value_at(heap, entry));
            new.details_slot(target).set(
                heap,
                new,
                Smi::new(self.details_at(heap, entry).bits() as i64).into_value(),
            );
            new.order_slot(target).set(
                heap,
                new,
                Smi::new(self.order_at(heap, entry) as i64).into_value(),
            );
        }
        new.nof.set_smi(Smi::new(self.nof() as i64));
        new.nod.set_smi(Smi::new(0));
        new.next_order.set_smi(Smi::new(self.next_order() as i64));
    }

    pub fn ensure_capacity<'s>(
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        dict: &Handle<'s, NameDictionary>,
    ) -> Handle<'s, NameDictionary> {
        if dict.get(heap).has_sufficient_capacity(1) {
            return *dict;
        }
        let nof = dict.get(heap).nof();
        let fresh = heap.allocate_handle::<NameDictionary>(
            NameDictionaryInit {
                capacity: Self::compute_capacity(nof + 1),
            },
            scope,
        );
        dict.get(heap).rehash_into(heap, fresh.get(heap));
        fresh
    }

    pub fn migrate_object<'s>(
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        receiver: Handle<'_, Object>,
    ) -> Handle<'s, Map> {
        let (old_map, vtable, kind, prototype, rows) = {
            let obj = receiver.get(heap);
            let map = obj.map(heap);
            let rows: Vec<(Handle<'_, SlotName>, SlotFlags, Handle<'_, Dynamic>)> = map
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
                map.vtable(),
                map.kind(),
                scope.handle(map.prototype.get(heap)),
                rows,
            )
        };
        let map = heap.allocate_handle::<Map>(
            MapInit {
                vtable,
                kind: kind.union(MapKind::PROPERTIES_DICTIONARY),
                internal_slots: 0,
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
            dict = Self::insert(heap, scope, &dict, *name, *value, *flags);
        }
        let slots = heap.allocate_hole_array(1).as_handle(scope);
        slots.get(heap).set(heap, 0, dict.get(heap).erase());
        let obj = receiver.get(heap);
        obj.slots.set(heap, obj, slots.get(heap));
        obj.header.set_map(heap, obj, map.get(heap));
        old_map
    }
}

static NAME_DICTIONARY_VTABLE: ObjectVtable =
    ObjectVtable::new::<NameDictionary>("NameDictionary", None);

unsafe impl GcObject for NameDictionary {
    #[inline(always)]
    fn matches_map(map: &Map) -> bool {
        core::ptr::eq(map.vtable(), &NAME_DICTIONARY_VTABLE)
    }

    fn header(&self) -> &Header {
        &self.header
    }
}

impl GcAlloc for NameDictionary {
    type Init<'a> = NameDictionaryInit;
    const VTABLE: &'static ObjectVtable = &NAME_DICTIONARY_VTABLE;

    fn layout_for(config: &Self::Init<'_>) -> Layout {
        Self::layout_for(config.capacity)
    }

    fn init(&mut self, heap: &Heap, config: &Self::Init<'_>) {
        self.header
            .map
            .init_value(heap.known().name_dictionary_map.get(heap));
        self.capacity = Smi::new(config.capacity as i64);
        self.nof.set_smi(Smi::new(0));
        self.nod.set_smi(Smi::new(0));
        self.next_order.set_smi(Smi::new(0));
        let undefined = heap.known().undefined.get(heap).erase();
        for entry in 0..config.capacity {
            self.key_slot(entry).set(heap, &*self, undefined);
            self.value_slot(entry).set(heap, &*self, undefined);
            self.details_slot(entry).set(heap, &*self, undefined);
            self.order_slot(entry).set(heap, &*self, undefined);
        }
    }

    fn layout(&self) -> Layout {
        Self::layout_for(self.capacity())
    }
}

impl EdgeVisitable for NameDictionary {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        visitor.visit_atomic(self.header.map.as_raw());
        for slot in self.entry_slots() {
            visitor.visit(slot.as_raw());
        }
    }
}
