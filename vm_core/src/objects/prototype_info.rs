use crate::{
    AtomicGcSlot, EdgeVisitable, GcAlloc, GcObject, Header, Heap, HeapRef, Map, ObjectVtable,
    Visitor, WeakFixedArray,
};
use core::alloc::Layout;

#[repr(C)]
pub struct PrototypeInfo {
    pub header: Header,
    /// Weak dependent maps; RCU-published.
    pub prototype_users: AtomicGcSlot<Option<WeakFixedArray<Map>>>,
}

// Safety: all mutable fields on `PrototypeInfo` are atomic slots.
unsafe impl Send for PrototypeInfo {}
unsafe impl Sync for PrototypeInfo {}

impl PrototypeInfo {
    pub fn prototype_users<'a>(&self, heap: &'a Heap) -> Option<HeapRef<'a, WeakFixedArray<Map>>> {
        self.prototype_users.get(heap)
    }
}

static PROTOTYPE_INFO_VTABLE: ObjectVtable =
    ObjectVtable::new::<PrototypeInfo>("PrototypeInfo", Some(Layout::new::<PrototypeInfo>()));

unsafe impl GcObject for PrototypeInfo {
    #[inline(always)]
    fn matches_map(map: &Map) -> bool {
        core::ptr::eq(map.vtable(), &PROTOTYPE_INFO_VTABLE)
    }

    fn header(&self) -> &Header {
        &self.header
    }
}

impl GcAlloc for PrototypeInfo {
    type Init<'a> = ();
    const VTABLE: &'static ObjectVtable = &PROTOTYPE_INFO_VTABLE;

    fn layout_for(_config: &Self::Init<'_>) -> Layout {
        Layout::new::<Self>()
    }

    fn init(&mut self, heap: &Heap, _config: &Self::Init<'_>) {
        self.header
            .map
            .init_value(heap.known().prototype_info_map.get(heap));
        self.prototype_users.clear(heap);
    }

    fn layout(&self) -> Layout {
        Layout::new::<Self>()
    }
}

impl EdgeVisitable for PrototypeInfo {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        visitor.visit_atomic(self.header.map.as_raw());
        visitor.visit_atomic(self.prototype_users.as_raw());
    }
}
