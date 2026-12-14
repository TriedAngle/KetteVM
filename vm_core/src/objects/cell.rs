use crate::{
    AtomicGcSlot, EdgeVisitable, GcObject, Header, Heap, HeapObject, MaybeWeak, MaybeWeakVal,
    ObjectKind, RawValue, Smi, Visitor,
};
use core::{alloc::Layout, sync::atomic::Ordering};

#[repr(C)]
pub struct Cell {
    pub header: Header,
    pub maybe_value: AtomicGcSlot<MaybeWeak<Smi>>,
}

pub struct CellInit<'a> {
    pub value: MaybeWeakVal<'a, Smi>,
}

impl Cell {
    #[inline]
    pub fn is_valid(&self, _heap: &Heap) -> bool {
        !self.maybe_value.is_cleared()
    }

    #[inline]
    pub fn is_cleared(&self) -> bool {
        self.maybe_value.is_cleared()
    }

    pub fn clear(&self) {
        self.maybe_value
            .store_word(RawValue::CLEARED.to_bits(), Ordering::Relaxed);
    }
}

unsafe impl GcObject for Cell {
    const KIND_MASK: u64 = 1u64 << (ObjectKind::Cell as u64);

    fn header(&self) -> &Header {
        &self.header
    }
}

impl HeapObject for Cell {
    const KIND: ObjectKind = ObjectKind::Cell;
    type Init<'a> = CellInit<'a>;

    fn layout_for(_config: &Self::Init<'_>) -> Layout {
        Layout::new::<Self>()
    }

    fn init(&mut self, heap: &Heap, config: &Self::Init<'_>) {
        self.header.map.init_value(heap.known().cell_map.get(heap));
        self.maybe_value.set_relaxed(heap, &*self, config.value);
    }

    fn layout(&self) -> Layout {
        Layout::new::<Self>()
    }
}

impl EdgeVisitable for Cell {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        visitor.visit_atomic(self.header.map.as_raw());
        visitor.visit_atomic(self.maybe_value.as_raw());
    }
}
