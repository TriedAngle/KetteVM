use crate::{
    ContextInit, ContextObject, DenseString, Dynamic, EdgeVisitable, FeedbackVector, GcAlloc,
    GcObject, GcSlot, Handle, HandleScope, HandleSlice, Header, Heap, HeapRef, INFO_GLOBAL, Map,
    MaybeWeakVal, ObjectVtable, Result, SCOPE_DECLARATION, SCOPE_SCRIPT, ScopeInfo, ScopeInfoInit,
    Smi, VM, Value, Visitor, VmError, WriteHost, info_is_immutable, info_is_lexical,
};
use core::alloc::Layout;

const INITIAL_HASH_CAPACITY: usize = 16;

#[repr(C)]
pub struct NameIndexEntry {
    pub name: GcSlot<Dynamic>,
    pub index: GcSlot<Smi>,
}

#[repr(C)]
pub struct NameToIndexHashTable {
    pub header: Header,
    pub capacity: Smi,
    pub count: GcSlot<Smi>,
    pub entries: [NameIndexEntry; 0],
}

pub struct NameToIndexHashTableInit {
    pub capacity: usize,
}

impl NameToIndexHashTable {
    pub fn layout_for(capacity: usize) -> Layout {
        let entries = Layout::array::<NameIndexEntry>(capacity).expect("name index entries");
        Layout::new::<Self>()
            .extend(entries)
            .expect("name index layout")
            .0
    }

    pub fn capacity(&self) -> usize {
        self.capacity.value() as usize
    }

    pub fn count(&self) -> usize {
        self.count.to_smi_unchecked().value() as usize
    }

    #[inline]
    pub fn entry(&self, index: usize) -> &NameIndexEntry {
        debug_assert!(index < self.capacity());
        unsafe { &*self.entries.as_ptr().add(index) }
    }

    fn slot(&self, heap: &Heap, name: Value<'_>) -> Option<usize> {
        let capacity = self.capacity();
        if capacity == 0 {
            return None;
        }
        let hash = name.get_as::<DenseString>(heap)?.hash(heap) as usize;
        let mut index = hash & (capacity - 1);
        for _ in 0..capacity {
            let entry = self.entry(index);
            let key = entry.name.get(heap);
            if key == heap.known().the_hole.get(heap) {
                return None;
            }
            if key == name {
                return Some(index);
            }
            index = (index + 1) & (capacity - 1);
        }
        None
    }

    pub fn lookup(&self, heap: &Heap, name: Value<'_>) -> Option<usize> {
        let index = self.slot(heap, name)?;
        Some(self.entry(index).index.to_smi_unchecked().value() as usize)
    }

    pub fn insert(&self, heap: &Heap, host: impl WriteHost, name: Value<'_>, value: usize) {
        if let Some(index) = self.slot(heap, name) {
            self.entry(index).index.set_smi(Smi::new(value as i64));
            return;
        }
        let capacity = self.capacity();
        debug_assert!(capacity > self.count());
        let hash = name
            .get_as::<DenseString>(heap)
            .expect("script-context names are strings")
            .hash(heap) as usize;
        let mut index = hash & (capacity - 1);
        loop {
            let entry = self.entry(index);
            if entry.name.get(heap) == heap.known().the_hole.get(heap) {
                entry.name.set(heap, host, name);
                entry.index.set_smi(Smi::new(value as i64));
                self.count.set_smi(Smi::new(self.count() as i64 + 1));
                return;
            }
            index = (index + 1) & (capacity - 1);
        }
    }
}

static NAME_TO_INDEX_VTABLE: ObjectVtable =
    ObjectVtable::new::<NameToIndexHashTable>("NameToIndexHashTable", None);

unsafe impl GcObject for NameToIndexHashTable {
    #[inline(always)]
    fn matches_map(map: &Map) -> bool {
        core::ptr::eq(map.vtable(), &NAME_TO_INDEX_VTABLE)
    }

    fn header(&self) -> &Header {
        &self.header
    }
}

impl GcAlloc for NameToIndexHashTable {
    type Init<'a> = NameToIndexHashTableInit;
    const VTABLE: &'static ObjectVtable = &NAME_TO_INDEX_VTABLE;

    fn layout_for(config: &Self::Init<'_>) -> Layout {
        Self::layout_for(config.capacity)
    }

    fn init(&mut self, heap: &Heap, config: &Self::Init<'_>) {
        self.header
            .map
            .init_value(heap.known().name_index_table_map.get(heap));
        self.capacity = Smi::new(config.capacity as i64);
        self.count.set_smi(Smi::new(0));
        let hole = heap.known().the_hole.get(heap).erase();
        for i in 0..config.capacity {
            let entry = self.entry(i);
            entry.name.set(heap, &*self, hole);
            entry.index.set_smi(Smi::new(-1));
        }
    }

    fn layout(&self) -> Layout {
        Self::layout_for(self.capacity())
    }
}

impl EdgeVisitable for NameToIndexHashTable {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        visitor.visit_atomic(self.header.map.as_raw());
        for i in 0..self.capacity() {
            visitor.visit(self.entry(i).name.as_raw());
        }
    }
}

#[repr(C)]
pub struct ScriptContextTable {
    pub header: Header,
    pub capacity: Smi,
    pub length: GcSlot<Smi>,
    pub names: GcSlot<NameToIndexHashTable>,
    pub contexts: [GcSlot<Dynamic>; 0],
}

pub struct ScriptContextTableInit<'a> {
    pub capacity: usize,
    pub names: Handle<'a, NameToIndexHashTable>,
}

#[derive(Clone, Copy)]
pub struct GlobalLexicalBinding<'a> {
    pub context: HeapRef<'a, ContextObject>,
    pub slot_index: usize,
    pub info: i64,
}

#[derive(Clone, Copy)]
pub struct ScriptContextLookup {
    pub context_index: usize,
    pub slot_index: usize,
    pub info: i64,
}

impl ScriptContextTable {
    pub fn layout_for(capacity: usize) -> Layout {
        let contexts = Layout::array::<GcSlot<Dynamic>>(capacity).expect("script contexts");
        Layout::new::<Self>()
            .extend(contexts)
            .expect("script context table layout")
            .0
    }

    pub fn capacity(&self) -> usize {
        self.capacity.value() as usize
    }

    pub fn length(&self) -> usize {
        self.length.to_smi_unchecked().value() as usize
    }

    fn context_slot(&self, index: usize) -> &GcSlot<Dynamic> {
        debug_assert!(index < self.capacity());
        unsafe { &*self.contexts.as_ptr().add(index) }
    }

    pub fn context<'h>(&self, heap: &'h Heap, index: usize) -> HeapRef<'h, ContextObject> {
        self.context_slot(index)
            .get(heap)
            .get_as::<ContextObject>(heap)
            .expect("script context slot holds a context")
    }

    pub fn lookup(&self, heap: &Heap, name: Value<'_>) -> Option<ScriptContextLookup> {
        let context_index = self.names.get(heap).lookup(heap, name)?;
        let context = self.context(heap, context_index);
        let (slot_index, info) = context.scope_info.get(heap).global_slot_index(heap, name)?;
        Some(ScriptContextLookup {
            context_index,
            slot_index,
            info,
        })
    }

    pub fn add<'s>(
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        old: Handle<'_, ScriptContextTable>,
        context: Handle<'_, ContextObject>,
    ) -> Handle<'s, ScriptContextTable> {
        let (old_len, old_capacity) = {
            let old_ref = old.get(heap);
            (old_ref.length(), old_ref.capacity())
        };
        let old_name_count = old.get(heap).names.get(heap).count();
        let lexical: Vec<usize> = {
            let scope_info = context.get(heap).scope_info.get(heap);
            (0..scope_info.local_count())
                .filter(|&i| {
                    let info = scope_info.info(i);
                    info_is_lexical(info) && info & INFO_GLOBAL != 0
                })
                .collect()
        };
        if lexical.is_empty() {
            return scope.handle(old.get(heap));
        }

        let total = old_name_count + lexical.len();
        let mut hash_capacity = INITIAL_HASH_CAPACITY;
        while hash_capacity < total * 2 {
            hash_capacity *= 2;
        }
        let names = heap.allocate_handle::<NameToIndexHashTable>(
            NameToIndexHashTableInit {
                capacity: hash_capacity,
            },
            scope,
        );
        {
            let names_ref = names.get(heap);
            let old_names = old.get(heap).names.get(heap);
            for i in 0..old_names.capacity() {
                let entry = old_names.entry(i);
                let name = entry.name.get(heap);
                if name != heap.known().the_hole.get(heap) {
                    names_ref.insert(
                        heap,
                        names_ref,
                        name,
                        entry.index.to_smi_unchecked().value() as usize,
                    );
                }
            }
        }
        {
            let names_ref = names.get(heap);
            let scope_info = context.get(heap).scope_info.get(heap);
            for &slot in &lexical {
                names_ref.insert(
                    heap,
                    names_ref,
                    scope_info.name(heap, slot).erase(),
                    old_len,
                );
            }
        }

        let capacity = if old_len == old_capacity {
            (old_capacity * 2).max(4)
        } else {
            old_capacity
        };
        let table = heap.allocate_handle::<ScriptContextTable>(
            ScriptContextTableInit { capacity, names },
            scope,
        );
        let table_ref = table.get(heap);
        {
            let old_ref = old.get(heap);
            for i in 0..old_len {
                table_ref
                    .context_slot(i)
                    .set(heap, table_ref, old_ref.context_slot(i).get(heap));
            }
        }
        table_ref
            .context_slot(old_len)
            .set(heap, table_ref, context.get(heap).erase());
        table_ref.length.set_smi(Smi::new((old_len + 1) as i64));
        table
    }
}

static SCRIPT_CONTEXT_TABLE_VTABLE: ObjectVtable =
    ObjectVtable::new::<ScriptContextTable>("ScriptContextTable", None);

unsafe impl GcObject for ScriptContextTable {
    #[inline(always)]
    fn matches_map(map: &Map) -> bool {
        core::ptr::eq(map.vtable(), &SCRIPT_CONTEXT_TABLE_VTABLE)
    }

    fn header(&self) -> &Header {
        &self.header
    }
}

impl GcAlloc for ScriptContextTable {
    type Init<'a> = ScriptContextTableInit<'a>;
    const VTABLE: &'static ObjectVtable = &SCRIPT_CONTEXT_TABLE_VTABLE;

    fn layout_for(config: &Self::Init<'_>) -> Layout {
        Self::layout_for(config.capacity)
    }

    fn init(&mut self, heap: &Heap, config: &Self::Init<'_>) {
        self.header
            .map
            .init_value(heap.known().script_context_table_map.get(heap));
        self.capacity = Smi::new(config.capacity as i64);
        self.length.set_smi(Smi::new(0));
        self.names.set(heap, &*self, config.names.get(heap));
        let hole = heap.known().the_hole.get(heap).erase();
        for i in 0..config.capacity {
            self.context_slot(i).set(heap, &*self, hole);
        }
    }

    fn layout(&self) -> Layout {
        Self::layout_for(self.capacity())
    }
}

impl EdgeVisitable for ScriptContextTable {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        visitor.visit_atomic(self.header.map.as_raw());
        visitor.visit(self.names.as_raw());
        for i in 0..self.capacity() {
            visitor.visit(self.context_slot(i).as_raw());
        }
    }
}

pub fn eval_global_context<'s>(
    vm: &VM,
    heap: &mut Heap,
    scope: &'s HandleScope<'_>,
) -> Handle<'s, ContextObject> {
    let info = heap.allocate_handle::<ScopeInfo>(
        ScopeInfoInit {
            names: HandleSlice::EMPTY,
            infos: &[],
            flags: SCOPE_DECLARATION | SCOPE_SCRIPT,
        },
        scope,
    );
    let outer = vm.known().empty_context.get_handle(heap, scope);
    let slots = vm.known().empty_fixed_array.get_handle(heap, scope);
    heap.allocate_handle::<ContextObject>(
        ContextInit {
            outer: Some(outer),
            slots,
            scope_info: info,
        },
        scope,
    )
}

pub fn global_lexical_get<'a>(
    heap: &'a Heap,
    name: Value<'_>,
) -> Result<Option<(Value<'a>, GlobalLexicalBinding<'a>)>, VmError> {
    global_lexical_get_in(None, heap, name)
}

pub fn global_lexical_get_in<'a>(
    realm_table: Option<HeapRef<'_, ScriptContextTable>>,
    heap: &'a Heap,
    name: Value<'_>,
) -> Result<Option<(Value<'a>, GlobalLexicalBinding<'a>)>, VmError> {
    let table = realm_table.unwrap_or_else(|| heap.known().script_context_table.get(heap));
    let Some(found) = table.lookup(heap, name) else {
        return Ok(None);
    };
    let context = table.context(heap, found.context_index);
    let value = context
        .slots
        .get(heap)
        .element_slot(found.slot_index)
        .get(heap);
    if value == heap.known().the_hole.get(heap) {
        return Err(VmError::UninitializedVariable);
    }
    Ok(Some((
        value,
        GlobalLexicalBinding {
            context,
            slot_index: found.slot_index,
            info: found.info,
        },
    )))
}

pub fn global_lexical_set<'a>(
    heap: &'a Heap,
    name: Value<'_>,
    value: Value<'_>,
) -> Result<Option<GlobalLexicalBinding<'a>>, VmError> {
    global_lexical_set_in(None, heap, name, value)
}

pub fn global_lexical_set_in<'a>(
    realm_table: Option<HeapRef<'_, ScriptContextTable>>,
    heap: &'a Heap,
    name: Value<'_>,
    value: Value<'_>,
) -> Result<Option<GlobalLexicalBinding<'a>>, VmError> {
    let table = realm_table.unwrap_or_else(|| heap.known().script_context_table.get(heap));
    let Some(found) = table.lookup(heap, name) else {
        return Ok(None);
    };
    let context = table.context(heap, found.context_index);
    let slots = context.slots.get(heap);
    let slot = slots.element_slot(found.slot_index);
    if slot.get(heap) == heap.known().the_hole.get(heap) {
        return Err(VmError::UninitializedVariable);
    }
    if info_is_immutable(found.info) {
        return Err(VmError::ConstAssign);
    }
    slot.set(heap, slots, value);
    Ok(Some(GlobalLexicalBinding {
        context,
        slot_index: found.slot_index,
        info: found.info,
    }))
}

const GLOBAL_LEXICAL_TAG: i64 = 11;

pub enum GlobalLexicalProbe<'h> {
    Value(Value<'h>),
    Uninitialized,
}

#[inline]
fn read_global_lexical_site<'h>(
    heap: &'h Heap,
    vector: HeapRef<'h, FeedbackVector>,
    slot: usize,
) -> Option<(HeapRef<'h, ContextObject>, usize, i64)> {
    let context = vector
        .read_site(heap, slot)
        .as_strong()?
        .get_as::<ContextObject>(heap)?;
    let encoded = vector.read_site(heap, slot + 1).to_i64()?;
    if (encoded & 0xff) != GLOBAL_LEXICAL_TAG {
        return None;
    }
    let payload = encoded >> 8;
    Some((
        context,
        (payload & 0xffff_ffff) as usize,
        (payload >> 32) & 0xff,
    ))
}

#[inline]
pub fn probe_global_lexical<'h>(
    heap: &'h Heap,
    vector: HeapRef<'h, FeedbackVector>,
    slot: usize,
) -> Option<GlobalLexicalProbe<'h>> {
    let (context, slot_index, _) = read_global_lexical_site(heap, vector, slot)?;
    let value = context.slots.get(heap).at(heap, slot_index);
    Some(if value == heap.known().the_hole.get(heap) {
        GlobalLexicalProbe::Uninitialized
    } else {
        GlobalLexicalProbe::Value(value)
    })
}

#[inline]
pub fn store_global_lexical<'h>(
    heap: &'h Heap,
    vector: HeapRef<'h, FeedbackVector>,
    slot: usize,
    value: Value<'h>,
) -> Option<Value<'h>> {
    let (context, slot_index, info) = read_global_lexical_site(heap, vector, slot)?;
    let slots = context.slots.get(heap);
    let binding = slots.element_slot(slot_index);
    if binding.get(heap) == heap.known().the_hole.get(heap) || info_is_immutable(info) {
        return None;
    }
    binding.set(heap, slots, value);
    Some(value)
}

pub fn record_global_lexical(
    heap: &Heap,
    vector: HeapRef<'_, FeedbackVector>,
    slot: usize,
    context: HeapRef<'_, ContextObject>,
    slot_index: usize,
    info: i64,
) {
    let payload = (slot_index as i64 & 0xffff_ffff) | ((info & 0xff) << 32);
    let handler = MaybeWeakVal::from(Smi::new(GLOBAL_LEXICAL_TAG | (payload << 8)));
    vector.write_site(heap, slot, |heap, state, handler_slot| {
        handler_slot.set(heap, vector, handler);
        state.set(heap, vector, context.erase().as_maybe_weak());
    });
}
