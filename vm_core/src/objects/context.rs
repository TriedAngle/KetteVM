use crate::{
    Alloc, DenseString, EdgeVisitable, FixedArray, GcInit, GcSlot, Header, Heap, HeapRef,
    InlineArray, Object, RefMode, RefTypes, Smi, Value, Visitor, gc_object,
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

#[repr(C)]
pub struct ScopeBinding {
    pub name: GcSlot<DenseString>,
    pub info: Smi,
}

impl EdgeVisitable for ScopeBinding {
    #[inline(always)]
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        visitor.visit(self.name.as_raw());
    }
}

#[gc_object(layout = Self::layout_for(self.local_count()))]
pub struct ScopeInfo {
    pub header: Header,
    pub flags: Smi,
    pub bindings: InlineArray<ScopeBinding>,
}

pub struct ScopeInfoInit<'a, M: RefTypes> {
    pub names: M::Slice,
    pub infos: &'a [i64],
    pub flags: i64,
}

impl ScopeInfo {
    #[inline(always)]
    pub fn layout_for(local_count: usize) -> Layout {
        InlineArray::<ScopeBinding>::layout_for::<Self>(local_count)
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
        self.bindings.len()
    }

    pub fn name<'a>(&self, heap: &'a Heap, index: usize) -> HeapRef<'a, DenseString> {
        self.bindings.at(index).name.get(heap)
    }

    pub fn info(&self, index: usize) -> i64 {
        self.bindings.at(index).info.value()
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

impl<M: RefTypes> GcInit<M> for ScopeInfoInit<'_, M> {
    type Target = ScopeInfo;

    fn layout(&self) -> Layout {
        ScopeInfo::layout_for(M::slice_len(self.names))
    }

    fn init<'h, const YOUNG: bool>(self, dst: &mut Alloc<'_, ScopeInfo>, heap: &'h Heap)
    where
        M: RefMode<'h>,
    {
        let count = M::slice_len(self.names);
        debug_assert_eq!(count, self.infos.len());
        dst.header
            .map
            .init_value(heap.known().scope_info_map.get(heap));
        dst.flags = Smi::new(self.flags);
        dst.init_inline_with(
            |o| &mut o.bindings,
            Smi::new(count as i64),
            |i| ScopeBinding {
                // Safety: `ScopeBinding` lives inside `ScopeInfo`, which visits `name`.
                name: unsafe { GcSlot::uninit() },
                info: Smi::new(self.infos[i]),
            },
        );
        for i in 0..count {
            let name = M::slice_at(self.names, heap, i)
                .get_as::<DenseString>(heap)
                .unwrap();
            dst.bindings
                .at(i)
                .name
                .write_init::<YOUNG>(heap, &*dst, name);
        }
    }
}

#[gc_object]
pub struct ContextObject {
    pub header: Header,
    pub outer: GcSlot<Option<ContextObject>>,
    pub slots: GcSlot<FixedArray>,
    pub scope_info: GcSlot<ScopeInfo>,
    /// Lazily created context-extension object for dynamically declared bindings.
    pub extension: GcSlot<Option<Object>>,
}

pub struct ContextInit<M: RefTypes> {
    pub outer: Option<M::Ref<ContextObject>>,
    pub slots: M::Ref<FixedArray>,
    pub scope_info: M::Ref<ScopeInfo>,
}

impl<M: RefTypes> GcInit<M> for ContextInit<M> {
    type Target = ContextObject;

    fn init<'h, const YOUNG: bool>(self, dst: &mut Alloc<'_, ContextObject>, heap: &'h Heap)
    where
        M: RefMode<'h>,
    {
        dst.header
            .map
            .init_value(heap.known().context_map.get(heap));
        dst.outer
            .write_init::<YOUNG>(heap, &*dst, self.outer.map(|o| M::get(o, heap)));
        dst.slots
            .write_init::<YOUNG>(heap, &*dst, M::get(self.slots, heap));
        dst.scope_info
            .write_init::<YOUNG>(heap, &*dst, M::get(self.scope_info, heap));
        dst.extension.clear(heap);
    }
}

/// layout `[range_start, range_end, handler_offset]`: a half-open bytecode region
#[repr(C)]
pub struct HandlerEntry {
    pub try_start: Smi,
    pub try_end: Smi,
    pub handler_pc: Smi,
}

impl EdgeVisitable for HandlerEntry {
    #[inline(always)]
    fn visit_edges(&self, _visitor: &mut dyn Visitor) {}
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

#[gc_object(layout = Self::layout_for(self.len()))]
pub struct HandlerTable {
    pub header: Header,
    pub entries: InlineArray<HandlerEntry>,
}

pub struct HandlerTableInit<'a> {
    pub entries: &'a [HandlerEntryInit],
}

impl HandlerTable {
    #[inline(always)]
    pub fn layout_for(entry_count: usize) -> Layout {
        InlineArray::<HandlerEntry>::layout_for::<Self>(entry_count)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn entry(&self, i: usize) -> HandlerEntryInit {
        let e = self.entries.at(i);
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

impl<M> GcInit<M> for HandlerTableInit<'_> {
    type Target = HandlerTable;

    fn layout(&self) -> Layout {
        HandlerTable::layout_for(self.entries.len())
    }

    fn init<'h, const YOUNG: bool>(self, dst: &mut Alloc<'_, HandlerTable>, heap: &'h Heap)
    where
        M: RefMode<'h>,
    {
        dst.header
            .map
            .init_value(heap.known().handler_table_map.get(heap));
        dst.init_inline_with(
            |o| &mut o.entries,
            Smi::new(self.entries.len() as i64),
            |i| {
                let e = &self.entries[i];
                HandlerEntry {
                    try_start: Smi::new(e.try_start as i64),
                    try_end: Smi::new(e.try_end as i64),
                    handler_pc: Smi::new(e.handler_pc as i64),
                }
            },
        );
    }
}
