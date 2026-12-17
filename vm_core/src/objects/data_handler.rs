use crate::{
    Cell, Dynamic, EdgeVisitable, GcInit, GcSlot, Header, Heap, MaybeWeak, MaybeWeakVal, RefMode,
    RefTypes, Smi, Visitor, gc_object,
};
use core::alloc::Layout;

#[gc_object(custom_visit, layout = Self::layout_for(self.data_len()))]
pub struct DataHandler {
    pub header: Header,
    smi_handler: i32,
    data_len: u32,
    pub validity_cell: GcSlot<MaybeWeak<Cell>>,
    pub data: [GcSlot<MaybeWeak<Dynamic>>; 0],
}

pub struct DataHandlerInit<'a, M: RefTypes> {
    pub smi_handler: Smi,
    pub validity_cell: Option<M::Ref<Cell>>,
    pub data: &'a [M::Ref<Dynamic>],
}

impl DataHandler {
    pub fn layout_for(data_count: usize) -> Layout {
        let data_layout =
            Layout::array::<GcSlot<MaybeWeak<Dynamic>>>(data_count).expect("data layout");
        Layout::new::<Self>()
            .extend(data_layout)
            .expect("data handler layout")
            .0
    }

    #[inline(always)]
    pub fn data_len(&self) -> usize {
        self.data_len as usize
    }

    #[inline(always)]
    pub fn smi_handler(&self) -> Smi {
        Smi::new(self.smi_handler as i64)
    }

    #[inline(always)]
    pub fn is_cell_valid(&self, heap: &Heap) -> bool {
        self.validity_cell
            .get_strong(heap)
            .is_none_or(|c| c.is_valid(heap))
    }

    #[inline]
    fn data_slots(&self) -> &[GcSlot<MaybeWeak<Dynamic>>] {
        let len = self.data_len();
        unsafe { core::slice::from_raw_parts(self.data.as_ptr(), len) }
    }

    #[inline(always)]
    fn data_slot(&self, i: usize) -> &GcSlot<MaybeWeak<Dynamic>> {
        debug_assert!(i < self.data_len());
        unsafe { &*self.data.as_ptr().add(i) }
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

    fn init<'h, const YOUNG: bool>(self, dst: &mut DataHandler, heap: &'h Heap)
    where
        M: RefMode<'h>,
    {
        dst.header
            .map
            .init_value(heap.known().data_handler_map.get(heap));
        let encoded = self.smi_handler.value();
        dst.smi_handler = i32::try_from(encoded).expect("DataHandler smi_handler fits i32");
        dst.data_len = u32::try_from(self.data.len()).expect("DataHandler data_len fits u32");
        let cell = match self.validity_cell {
            Some(cell) => M::get(cell, heap).as_maybe_weak(),
            None => MaybeWeakVal::CLEARED,
        };
        dst.validity_cell.write_init::<YOUNG>(heap, &*dst, cell);
        for (i, value) in self.data.iter().enumerate() {
            dst.data_slot(i)
                .write_init::<YOUNG>(heap, &*dst, M::get(*value, heap).as_weak());
        }
    }
}

impl EdgeVisitable for DataHandler {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        visitor.visit(self.header.map.as_raw());
        visitor.visit(self.validity_cell.as_raw());
        for slot in self.data_slots() {
            visitor.visit(slot.as_raw());
        }
    }
}
