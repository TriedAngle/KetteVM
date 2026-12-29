use crate::{
    Alloc, DenseString, EdgeVisitable, FixedArray, GcInit, GcSlot, Header, Heap, HeapRef,
    InlineArray, Object, RefMode, RefTypes, Smi, Value, Visitor, gc_object,
};
use bitflags::bitflags;
use bytecode::HandlerKind;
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
        /// Module top-level context (e.g. `evalFile` package units).
        const MODULE = 1 << 3;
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

    pub fn is_module_context(&self) -> bool {
        self.flags().contains(ScopeFlags::MODULE)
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
                .cast::<DenseString>(heap)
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

const NO_HANDLER_REG: u16 = i16::MIN as u16;

/// layout `[try_start, try_end, handler_pc, meta]`: a half-open bytecode region.
/// `meta` packs `(kind: 2b, const_idx: 24b, reg: 16b)` into one `Smi`.
#[repr(C)]
pub struct HandlerEntry {
    pub try_start: Smi,
    pub try_end: Smi,
    pub handler_pc: Smi,
    pub meta: Smi,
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
    pub kind: HandlerKind,
    pub const_idx: u32,
    pub reg: Option<i32>,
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
        let bits = e.meta.value() as u64;
        let raw_reg = ((bits >> 26) & 0xFFFF) as u16;
        HandlerEntryInit {
            try_start: e.try_start.value() as usize,
            try_end: e.try_end.value() as usize,
            handler_pc: e.handler_pc.value() as usize,
            kind: HandlerKind::from_u8((bits & 0x3) as u8),
            const_idx: ((bits >> 2) & 0xFF_FFFF) as u32,
            reg: (raw_reg != NO_HANDLER_REG).then_some(raw_reg as i16 as i32),
        }
    }

    /// Innermost `Catch` or `Finally` covering `pc` (table is pre-sorted innermost-first).
    pub fn lookup(&self, pc: usize) -> Option<(usize, HandlerKind)> {
        for i in 0..self.len() {
            let e = self.entry(i);
            if e.try_start <= pc
                && pc < e.try_end
                && matches!(e.kind, HandlerKind::Catch | HandlerKind::Finally)
            {
                return Some((e.handler_pc, e.kind));
            }
        }
        None
    }

    /// Innermost `Finally` covering `pc`, skipping regions that also contain `exclude_target`.
    pub fn lookup_finally(&self, pc: usize, exclude_target: Option<usize>) -> Option<usize> {
        for i in 0..self.len() {
            let e = self.entry(i);
            if e.kind == HandlerKind::Finally
                && e.try_start <= pc
                && pc < e.try_end
                && exclude_target.is_none_or(|t| !(e.try_start <= t && t < e.try_end))
            {
                return Some(e.handler_pc);
            }
        }
        None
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
                let raw_reg = e.reg.map_or(NO_HANDLER_REG, |v| (v as i16) as u16) as u64;
                let meta = ((e.kind as u64)
                    | ((e.const_idx as u64 & 0xFF_FFFF) << 2)
                    | (raw_reg << 26)) as i64;
                HandlerEntry {
                    try_start: Smi::new(e.try_start as i64),
                    try_end: Smi::new(e.try_end as i64),
                    handler_pc: Smi::new(e.handler_pc as i64),
                    meta: Smi::new(meta),
                }
            },
        );
    }
}
