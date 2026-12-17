use crate::{
    Alloc, Cell, Dynamic, GcInit, GcSlot, Header, Heap, InlineArray, InlineLen, MaybeWeak,
    MaybeWeakVal, RefMode, RefTypes, Smi, gc_object,
};
use core::alloc::Layout;

#[repr(C)]
pub struct HandlerMeta {
    pub smi_handler: i32,
    pub data_len: u32,
}

impl InlineLen for HandlerMeta {
    #[inline(always)]
    fn inline_len(&self) -> usize {
        self.data_len as usize
    }
}

#[gc_object(layout = Self::layout_for(self.data_len()))]
pub struct DataHandler {
    pub header: Header,
    pub validity_cell: GcSlot<MaybeWeak<Cell>>,
    pub data: InlineArray<GcSlot<MaybeWeak<Dynamic>>, HandlerMeta>,
}

const _: () = assert!(core::mem::size_of::<DataHandler>() == 24);

pub struct DataHandlerInit<'a, M: RefTypes> {
    pub smi_handler: Smi,
    pub validity_cell: Option<M::Ref<Cell>>,
    pub data: &'a [M::Ref<Dynamic>],
}

impl DataHandler {
    #[inline(always)]
    pub fn layout_for(data_count: usize) -> Layout {
        InlineArray::<GcSlot<MaybeWeak<Dynamic>>, HandlerMeta>::layout_for::<Self>(data_count)
    }

    #[inline(always)]
    pub fn data_len(&self) -> usize {
        self.data.len()
    }

    #[inline(always)]
    pub fn smi_handler(&self) -> Smi {
        Smi::new(self.data.header().smi_handler as i64)
    }

    #[inline(always)]
    pub fn is_cell_valid(&self, heap: &Heap) -> bool {
        self.validity_cell
            .get_strong(heap)
            .is_none_or(|c| c.is_valid(heap))
    }

    #[inline]
    pub fn data_slots(&self) -> &[GcSlot<MaybeWeak<Dynamic>>] {
        self.data.as_slice()
    }

    #[inline(always)]
    pub fn data_slot(&self, i: usize) -> &GcSlot<MaybeWeak<Dynamic>> {
        self.data.at(i)
    }

    #[inline]
    pub fn data<'a>(&self, heap: &'a Heap, i: usize) -> MaybeWeakVal<'a, Dynamic> {
        self.data_slot(i).get(heap)
    }
}

impl<M: RefTypes> GcInit<M> for DataHandlerInit<'_, M> {
    type Target = DataHandler;

    fn layout(&self) -> Layout {
        DataHandler::layout_for(self.data.len())
    }

    fn init<'h, const YOUNG: bool>(self, dst: &mut Alloc<'_, DataHandler>, heap: &'h Heap)
    where
        M: RefMode<'h>,
    {
        dst.header
            .map
            .init_value(heap.known().data_handler_map.get(heap));
        let meta = HandlerMeta {
            smi_handler: i32::try_from(self.smi_handler.value())
                .expect("DataHandler smi_handler fits i32"),
            data_len: u32::try_from(self.data.len()).expect("DataHandler data_len fits u32"),
        };
        let cell = match self.validity_cell {
            Some(cell) => M::get(cell, heap).as_maybe_weak(),
            None => MaybeWeakVal::CLEARED,
        };
        dst.validity_cell.write_init::<YOUNG>(heap, &*dst, cell);
        dst.init_inline_slots::<YOUNG, _, _>(
            heap,
            |o| &mut o.data,
            meta,
            |i| M::get(self.data[i], heap).as_weak(),
        );
    }
}
