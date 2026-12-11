use crate::{EdgeVisitable, Header, Heap, HeapObject, HeapObjectRaw, ObjectKind, Visitor};
use core::{alloc::Layout, cell::Cell};

#[repr(C)]
pub struct Float {
    pub header: Header,
    pub value: Cell<f64>,
}

impl HeapObject for Float {
    const KIND: ObjectKind = ObjectKind::Float;
    type Init<'a> = f64;

    fn layout_for(_config: &Self::Init<'_>) -> Layout {
        Layout::new::<Self>()
    }

    #[inline]
    fn init(&mut self, heap: &Heap, config: &Self::Init<'_>) {
        self.header.map.init(heap.known().float_map.get(heap));
        self.value.set(*config);
    }

    fn header(&self) -> &Header {
        &self.header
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

    #[inline]
    fn init_raw_fields(&mut self, heap: &Heap, value: &Self::RawInit<'_>) {
        self.header.map.init(heap.known().float_map.get(heap));
        self.value.set(*value);
    }
}

impl EdgeVisitable for Float {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        visitor.visit_atomic(self.header.map.as_raw());
    }
}
