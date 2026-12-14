use crate::{
    AtomicGcSlot, EdgeVisitable, GcAlloc, GcObject, Header, Heap, HeapRef, Map, ObjectVtable, Smi,
    Visitor, WeakFixedArray,
};
use core::alloc::Layout;

#[repr(C)]
pub struct PrototypeInfo {
    pub header: Header,
    /// Weak dependent maps; RCU-published, `users_len` entries are claimed.
    pub prototype_users: AtomicGcSlot<Option<WeakFixedArray>>,
    /// Claimed entries in `prototype_users`, written under the registry lock.
    pub users_len: AtomicGcSlot<Smi>,
    /// This map's slot in its prototype's registry, or `UNREGISTERED`.
    pub registry_slot: AtomicGcSlot<Smi>,
}

// Safety: all mutable fields on `PrototypeInfo` are atomic slots.
unsafe impl Send for PrototypeInfo {}
unsafe impl Sync for PrototypeInfo {}

impl PrototypeInfo {
    pub const UNREGISTERED: i64 = -1;

    pub fn prototype_users<'a>(&self, heap: &'a Heap) -> Option<HeapRef<'a, WeakFixedArray>> {
        self.prototype_users.get(heap)
    }

    pub fn users_len(&self) -> usize {
        self.users_len.load_smi_acquire().value() as usize
    }

    pub fn set_users_len(&self, _heap: &Heap, len: usize) {
        self.users_len.store_smi(Smi::new(len as i64));
    }

    pub fn registry_slot(&self) -> i64 {
        self.registry_slot.load_smi_relaxed().value()
    }

    pub fn set_registry_slot(&self, slot: usize) {
        self.registry_slot.store_smi(Smi::new(slot as i64));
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
        self.users_len.store_smi(Smi::new(0));
        self.registry_slot.store_smi(Smi::new(Self::UNREGISTERED));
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
