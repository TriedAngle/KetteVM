use crate::{
    EdgeVisitable, GcAlloc, GcAllocRaw, GcObject, Header, Heap, Map, ObjectVtable, Visitor,
    WellKnown,
};
use core::alloc::Layout;

#[repr(C)]
pub struct Float {
    pub header: Header,
    pub value: f64,
}

static FLOAT_VTABLE: ObjectVtable =
    ObjectVtable::leaf::<Float>("Float", Some(Layout::new::<Float>()));

unsafe impl GcObject for Float {
    #[inline(always)]
    fn matches_map(map: &Map) -> bool {
        core::ptr::eq(map.vtable(), &FLOAT_VTABLE)
    }

    fn header(&self) -> &Header {
        &self.header
    }
}

impl GcAlloc for Float {
    type Init<'a> = f64;
    const VTABLE: &'static ObjectVtable = &FLOAT_VTABLE;

    fn layout_for(_config: &Self::Init<'_>) -> Layout {
        Layout::new::<Self>()
    }

    #[inline]
    fn init(&mut self, heap: &Heap, config: &Self::Init<'_>) {
        self.header.map.init_value(heap.known().float_map.get(heap));
        self.value = *config;
    }

    fn layout(&self) -> Layout {
        Layout::new::<Self>()
    }
}

impl GcAllocRaw for Float {
    type RawInit<'a> = (Option<&'a WellKnown>, f64);

    fn layout_for_raw(_config: &Self::RawInit<'_>) -> Layout {
        Layout::new::<Self>()
    }

    #[inline(always)]
    fn init_raw_fields(&mut self, heap: &Heap, &(roots, value): &Self::RawInit<'_>) {
        let map = roots.unwrap_or_else(|| heap.known()).float_map.get(heap);
        self.header.map.init_value(map);
        self.value = value;
    }
}

impl EdgeVisitable for Float {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        visitor.visit_atomic(self.header.map.as_raw());
    }
}
