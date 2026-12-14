use crate::{
    Cell, Dynamic, EdgeVisitable, GcObject, GcSlot, Header, Heap, HeapObject, HeapRef, Map,
    MaybeWeak, MaybeWeakVal, ObjectKind, Smi, Visitor,
};
use core::alloc::Layout;

#[repr(C)]
pub struct DataHandler {
    pub header: Header,
    pub smi_handler: Smi,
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

    #[inline]
    pub fn data_len(&self) -> usize {
        // Layout/visit callbacks run without a heap borrow; the map cannot move
        // during a GC callback.
        let map = unsafe { &*(self.header.map.raw().raw_addr() as *const Map) };
        map.value_slot_count()
    }

    #[inline]
    pub fn smi_handler(&self) -> Smi {
        self.smi_handler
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

unsafe impl GcObject for DataHandler {
    const KIND_MASK: u64 = 1u64 << (ObjectKind::DataHandler as u64);

    fn header(&self) -> &Header {
        &self.header
    }
}

impl HeapObject for DataHandler {
    const KIND: ObjectKind = ObjectKind::DataHandler;
    type Init<'a> = DataHandlerInit<'a>;

    fn layout_for(config: &Self::Init<'_>) -> Layout {
        Self::layout_for(config.data.len())
    }

    fn init(&mut self, heap: &Heap, config: &Self::Init<'_>) {
        let known = heap.known();
        let map = match config.data.len() {
            0 => known.handler_map_0.get(heap),
            1 => known.handler_map_1.get(heap),
            2 => known.handler_map_2.get(heap),
            3 => known.handler_map_3.get(heap),
            n => panic!("unsupported DataHandler data count {n}"),
        };
        self.header.map.init_value(map);
        self.smi_handler = config.smi_handler;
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
