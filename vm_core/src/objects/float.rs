use crate::{
    EdgeVisitable, GcObject, Header, Heap, HeapObject, HeapObjectRaw, ObjectKind, Visitor,
};
use core::alloc::Layout;

#[repr(C)]
pub struct Float {
    pub header: Header,
    pub value: f64,
}

unsafe impl GcObject for Float {
    const KIND_MASK: u64 = 1u64 << (ObjectKind::Float as u64);

    fn header(&self) -> &Header {
        &self.header
    }
}

impl HeapObject for Float {
    const KIND: ObjectKind = ObjectKind::Float;
    type Init<'a> = f64;

    fn layout_for(_config: &Self::Init<'_>) -> Layout {
        Layout::new::<Self>()
    }

    #[inline]
    fn init(&mut self, heap: &Heap, config: &Self::Init<'_>) {
        self.header.map.init_raw(heap.known().float_map.raw());
        self.value = *config;
    }

    fn layout(&self) -> Layout {
        Layout::new::<Self>()
    }
}

impl HeapObjectRaw for Float {
    type RawInit<'a> = f64;

    fn layout_for_raw(_config: &Self::RawInit<'_>) -> Layout {
        Layout::new::<Self>()
    }

    #[inline(always)]
    fn init_raw_fields(&mut self, heap: &Heap, value: &Self::RawInit<'_>) {
        self.header.map.init_raw(heap.known().float_map.raw());
        self.value = *value;
    }
}

impl EdgeVisitable for Float {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        visitor.visit_atomic(self.header.map.as_raw());
    }
}
