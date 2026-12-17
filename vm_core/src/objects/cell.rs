use crate::{
    Alloc, GcInit, GcSlot, Header, Heap, MaybeWeak, MaybeWeakVal, RefMode, Smi, gc_object,
};

#[gc_object]
pub struct Cell {
    pub header: Header,
    pub maybe_value: GcSlot<MaybeWeak<Smi>>,
}

pub struct CellInit {
    pub value: MaybeWeakVal<'static, Smi>,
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
        self.maybe_value.clear_weak();
    }
}

impl<M> GcInit<M> for CellInit {
    type Target = Cell;

    #[inline]
    fn init<'h, const YOUNG: bool>(self, dst: &mut Alloc<'_, Cell>, heap: &'h Heap)
    where
        M: RefMode<'h>,
    {
        dst.header
            .map
            .write_init::<YOUNG>(heap, &*dst, heap.known().cell_map.get(heap));
        dst.maybe_value.set(heap, &*dst, self.value);
    }
}
