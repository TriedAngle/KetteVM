use crate::{
    Cell, Dynamic, EdgeVisitable, GcAlloc, GcObject, GcSlot, Header, Heap, HeapRef, Map, MaybeWeak,
    MaybeWeakVal, ObjectVtable, Smi, Visitor,
};
use core::alloc::Layout;

#[repr(C)]
pub struct DataHandler {
    pub header: Header,
    smi_handler: i32,
    data_len: u32,
    pub validity_cell: GcSlot<MaybeWeak<Cell>>,
    pub data: [GcSlot<MaybeWeak<Dynamic>>; 0],
}

pub struct DataHandlerInit<'a> {
    pub smi_handler: Smi,
    pub validity_cell: Option<HeapRef<'a, Cell>>,
    pub data: &'a [MaybeWeakVal<'a, Dynamic>],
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

    #[inline]
    pub fn validity_cell<'a>(&self, heap: &'a Heap) -> MaybeWeakVal<'a, Cell> {
        self.validity_cell.get(heap)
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

static DATA_HANDLER_VTABLE: ObjectVtable = ObjectVtable::new::<DataHandler>("DataHandler", None);

unsafe impl GcObject for DataHandler {
    #[inline(always)]
    fn matches_map(map: &Map) -> bool {
        core::ptr::eq(map.vtable(), &DATA_HANDLER_VTABLE)
    }

    fn header(&self) -> &Header {
        &self.header
    }
}

impl GcAlloc for DataHandler {
    type Init<'a> = DataHandlerInit<'a>;
    const VTABLE: &'static ObjectVtable = &DATA_HANDLER_VTABLE;

    fn layout_for(config: &Self::Init<'_>) -> Layout {
        Self::layout_for(config.data.len())
    }

    fn init(&mut self, heap: &Heap, config: &Self::Init<'_>) {
        self.header
            .map
            .init_value(heap.known().data_handler_map.get(heap));
        let encoded = config.smi_handler.value();
        self.smi_handler = i32::try_from(encoded).expect("DataHandler smi_handler fits i32");
        self.data_len = u32::try_from(config.data.len()).expect("DataHandler data_len fits u32");
        match config.validity_cell {
            Some(cell) => self.validity_cell.set(heap, &*self, cell.as_maybe_weak()),
            None => self.validity_cell.set(heap, &*self, MaybeWeakVal::CLEARED),
        }
        for (i, value) in config.data.iter().enumerate() {
            self.data_slot(i).set(heap, &*self, *value);
        }
    }

    fn layout(&self) -> Layout {
        Self::layout_for(self.data_len())
    }
}

impl EdgeVisitable for DataHandler {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        visitor.visit_atomic(self.header.map.as_raw());
        visitor.visit(self.validity_cell.as_raw());
        for slot in self.data_slots() {
            visitor.visit(slot.as_raw());
        }
    }
}
