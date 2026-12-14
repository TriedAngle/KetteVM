use crate::{
    DenseString, Dynamic, EdgeVisitable, FixedArray, GcAlloc, GcObject, GcSlot, Handle,
    HandleSlice, Header, Heap, HeapRef, Map, Object, ObjectVtable, Smi, Value, Visitor,
};
use bitflags::bitflags;
use core::alloc::Layout;

bitflags! {
    #[derive(Debug, Copy, Clone, PartialEq, Eq)]
    pub struct ScopeFlags: i64 {
        /// Variable-declaration environment (`var` hoists here).
        const DECLARATION = 1 << 0;
        /// Script/global environment.
        const SCRIPT = 1 << 1;
        /// REPL entry context.
        const REPL = 1 << 2;
    }
}

#[repr(i64)]
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum BindingMode {
    Var = 0,
    Let = 1,
    Const = 2,
    Class = 3,
}

impl BindingMode {
    #[inline(always)]
    pub const fn from_info(info: i64) -> Self {
        match info & INFO_MODE_MASK {
            1 => Self::Let,
            2 => Self::Const,
            3 => Self::Class,
            _ => Self::Var,
        }
    }

    #[inline(always)]
    pub const fn is_lexical(self) -> bool {
        matches!(self, Self::Let | Self::Const | Self::Class)
    }

    #[inline(always)]
    pub const fn is_immutable(self) -> bool {
        matches!(self, Self::Const)
    }
}

pub const INFO_MODE_MASK: i64 = 0xf;
/// local belongs to the global declarative record
pub const INFO_GLOBAL: i64 = 1 << 4;

pub fn info_is_lexical(info: i64) -> bool {
    BindingMode::from_info(info).is_lexical()
}

pub fn info_is_immutable(info: i64) -> bool {
    BindingMode::from_info(info).is_immutable()
}

#[repr(C)]
pub struct ScopeInfo {
    pub header: Header,
    pub flags: Smi,
    pub local_count: Smi,
    // names[local_count], infos[local_count]
    pub data: [GcSlot<Dynamic>; 0],
}

pub struct ScopeInfoInit<'a> {
    pub names: HandleSlice<'a>,
    pub infos: &'a [i64],
    pub flags: i64,
}

impl ScopeInfo {
    pub fn layout_for(local_count: usize) -> Layout {
        let data = Layout::array::<GcSlot<Dynamic>>(local_count * 2).expect("scope info data");
        Layout::new::<Self>()
            .extend(data)
            .expect("scope info layout")
            .0
    }

    #[inline]
    fn name_slot(&self, index: usize) -> &GcSlot<DenseString> {
        debug_assert!(index < self.local_count());
        unsafe { &*self.data.as_ptr().cast::<GcSlot<DenseString>>().add(index) }
    }

    #[inline]
    fn info_slot(&self, index: usize, count: usize) -> &GcSlot<Smi> {
        debug_assert!(index < count);
        unsafe { &*self.data.as_ptr().cast::<GcSlot<Smi>>().add(count + index) }
    }

    fn data_slots(&self) -> &[GcSlot] {
        let len = self.local_count() * 2;
        unsafe { core::slice::from_raw_parts(self.data.as_ptr(), len) }
    }

    pub fn flags(&self) -> ScopeFlags {
        ScopeFlags::from_bits_truncate(self.flags.value())
    }

    pub fn is_declaration_context(&self) -> bool {
        self.flags().contains(ScopeFlags::DECLARATION)
    }

    pub fn is_script_context(&self) -> bool {
        self.flags().contains(ScopeFlags::SCRIPT)
    }

    pub fn is_repl_context(&self) -> bool {
        self.flags().contains(ScopeFlags::REPL)
    }

    pub fn local_count(&self) -> usize {
        self.local_count.value() as usize
    }

    pub fn name<'a>(&self, heap: &'a Heap, index: usize) -> HeapRef<'a, DenseString> {
        self.name_slot(index).get(heap)
    }

    pub fn info(&self, index: usize) -> i64 {
        let count = self.local_count();
        self.info_slot(index, count).to_smi_unchecked().value()
    }

    pub fn context_slot_index(&self, heap: &Heap, name: Value<'_>) -> Option<(usize, i64)> {
        for i in 0..self.local_count() {
            if self.name(heap, i) == name {
                return Some((i, self.info(i)));
            }
        }
        None
    }

    pub fn global_slot_index(&self, heap: &Heap, name: Value<'_>) -> Option<(usize, i64)> {
        for i in 0..self.local_count() {
            let info = self.info(i);
            if info & INFO_GLOBAL != 0 && self.name(heap, i) == name {
                return Some((i, info));
            }
        }
        None
    }
}

static SCOPE_INFO_VTABLE: ObjectVtable = ObjectVtable::new::<ScopeInfo>("ScopeInfo", None);

unsafe impl GcObject for ScopeInfo {
    #[inline(always)]
    fn matches_map(map: &Map) -> bool {
        core::ptr::eq(map.vtable(), &SCOPE_INFO_VTABLE)
    }

    fn header(&self) -> &Header {
        &self.header
    }
}

impl GcAlloc for ScopeInfo {
    type Init<'a> = ScopeInfoInit<'a>;
    const VTABLE: &'static ObjectVtable = &SCOPE_INFO_VTABLE;

    fn layout_for(config: &Self::Init<'_>) -> Layout {
        Self::layout_for(config.names.len())
    }

    fn init(&mut self, heap: &Heap, config: &Self::Init<'_>) {
        debug_assert_eq!(config.names.len(), config.infos.len());
        self.header
            .map
            .init_value(heap.known().scope_info_map.get(heap));
        self.flags = Smi::new(config.flags);
        let count = config.names.len();
        self.local_count = Smi::new(count as i64);
        for (i, (name, &info)) in config.names.iter().zip(config.infos).enumerate() {
            let name = name.get(heap).get_as::<DenseString>(heap).unwrap();
            self.name_slot(i).set(heap, &*self, name);
            self.info_slot(i, count).set_smi(Smi::new(info));
        }
    }

    fn layout(&self) -> Layout {
        Self::layout_for(self.local_count())
    }
}

impl EdgeVisitable for ScopeInfo {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        visitor.visit_atomic(self.header.map.as_raw());
        for slot in self.data_slots() {
            visitor.visit(slot.as_raw());
        }
    }
}

#[repr(C)]
pub struct ContextObject {
    pub header: Header,
    pub outer: GcSlot<Option<ContextObject>>,
    pub slots: GcSlot<FixedArray>,
    pub scope_info: GcSlot<ScopeInfo>,
    /// Lazily created context-extension object for dynamically declared bindings.
    pub extension: GcSlot<Option<Object>>,
}

pub struct ContextInit<'a> {
    pub outer: Option<Handle<'a, ContextObject>>,
    pub slots: Handle<'a, FixedArray>,
    pub scope_info: Handle<'a, ScopeInfo>,
}

static CONTEXT_OBJECT_VTABLE: ObjectVtable =
    ObjectVtable::new::<ContextObject>("ContextObject", Some(Layout::new::<ContextObject>()));

unsafe impl GcObject for ContextObject {
    #[inline(always)]
    fn matches_map(map: &Map) -> bool {
        core::ptr::eq(map.vtable(), &CONTEXT_OBJECT_VTABLE)
    }

    fn header(&self) -> &Header {
        &self.header
    }
}

impl GcAlloc for ContextObject {
    type Init<'a> = ContextInit<'a>;
    const VTABLE: &'static ObjectVtable = &CONTEXT_OBJECT_VTABLE;

    fn layout_for(_config: &Self::Init<'_>) -> Layout {
        Layout::new::<Self>()
    }

    fn init(&mut self, heap: &Heap, config: &Self::Init<'_>) {
        self.header
            .map
            .init_value(heap.known().context_map.get(heap));
        self.outer
            .set(heap, &*self, config.outer.map(|o| o.get(heap)));
        self.slots.set(heap, &*self, config.slots.get(heap));
        self.scope_info
            .set(heap, &*self, config.scope_info.get(heap));
        self.extension.clear(heap);
    }

    fn layout(&self) -> Layout {
        Layout::new::<Self>()
    }
}

impl EdgeVisitable for ContextObject {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        visitor.visit_atomic(self.header.map.as_raw());
        visitor.visit(self.outer.as_raw());
        visitor.visit(self.slots.as_raw());
        visitor.visit(self.scope_info.as_raw());
        visitor.visit(self.extension.as_raw());
    }
}

/// layout `[range_start, range_end, handler_offset]`: a half-open bytecode region
#[repr(C)]
pub struct HandlerEntry {
    pub try_start: Smi,
    pub try_end: Smi,
    pub handler_pc: Smi,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct HandlerEntryInit {
    pub try_start: usize,
    pub try_end: usize,
    pub handler_pc: usize,
}

impl HandlerEntryInit {
    pub const fn new(try_start: usize, try_end: usize, handler_pc: usize) -> Self {
        Self {
            try_start,
            try_end,
            handler_pc,
        }
    }
}

#[repr(C)]
pub struct HandlerTable {
    pub header: Header,
    pub size: Smi,
    pub entries: [HandlerEntry; 0],
}

pub struct HandlerTableInit<'a> {
    pub entries: &'a [HandlerEntryInit],
}

impl HandlerTable {
    pub fn layout_for(entry_count: usize) -> Layout {
        let entries_layout =
            Layout::array::<HandlerEntry>(entry_count).expect("handler table layout");
        Layout::new::<Self>()
            .extend(entries_layout)
            .expect("handler table layout")
            .0
    }

    pub fn len(&self) -> usize {
        self.size.value() as usize
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn entry_ptr(&self) -> *mut HandlerEntry {
        self.entries.as_ptr() as *mut HandlerEntry
    }

    pub fn entry(&self, i: usize) -> HandlerEntryInit {
        debug_assert!(i < self.len());
        let e = unsafe { &*self.entry_ptr().add(i) };
        HandlerEntryInit {
            try_start: e.try_start.value() as usize,
            try_end: e.try_end.value() as usize,
            handler_pc: e.handler_pc.value() as usize,
        }
    }

    pub fn lookup(&self, pc: usize) -> Option<usize> {
        let mut best: Option<(usize, usize)> = None;
        for i in 0..self.len() {
            let e = self.entry(i);
            if e.try_start <= pc && pc < e.try_end {
                match best {
                    Some((start, _)) if start >= e.try_start => {}
                    _ => best = Some((e.try_start, e.handler_pc)),
                }
            }
        }
        best.map(|(_, handler_pc)| handler_pc)
    }
}

static HANDLER_TABLE_VTABLE: ObjectVtable =
    ObjectVtable::leaf::<HandlerTable>("HandlerTable", None);

unsafe impl GcObject for HandlerTable {
    #[inline(always)]
    fn matches_map(map: &Map) -> bool {
        core::ptr::eq(map.vtable(), &HANDLER_TABLE_VTABLE)
    }

    fn header(&self) -> &Header {
        &self.header
    }
}

impl GcAlloc for HandlerTable {
    type Init<'a> = HandlerTableInit<'a>;
    const VTABLE: &'static ObjectVtable = &HANDLER_TABLE_VTABLE;

    fn layout_for(config: &Self::Init<'_>) -> Layout {
        Self::layout_for(config.entries.len())
    }

    fn init(&mut self, heap: &Heap, config: &Self::Init<'_>) {
        self.header
            .map
            .init_value(heap.known().handler_table_map.get(heap));
        self.size = Smi::new(config.entries.len() as i64);
        for (i, e) in config.entries.iter().enumerate() {
            unsafe {
                self.entry_ptr().add(i).write(HandlerEntry {
                    try_start: Smi::new(e.try_start as i64),
                    try_end: Smi::new(e.try_end as i64),
                    handler_pc: Smi::new(e.handler_pc as i64),
                });
            }
        }
    }

    fn layout(&self) -> Layout {
        Self::layout_for(self.len())
    }
}

impl EdgeVisitable for HandlerTable {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        visitor.visit_atomic(self.header.map.as_raw());
    }
}
