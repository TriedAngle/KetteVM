use crate::{
    Alloc, GcInit, GcSlot, Header, Heap, HeapRef, Map, RefMode, WeakFixedArray, gc_object,
};

#[gc_object]
pub struct PrototypeInfo {
    pub header: Header,
    /// Weak dependent maps; RCU-published.
    pub prototype_users: GcSlot<Option<WeakFixedArray<Map>>>,
}

// Safety: all mutable fields on `PrototypeInfo` are atomic slots.
unsafe impl Send for PrototypeInfo {}
unsafe impl Sync for PrototypeInfo {}

pub struct PrototypeInfoInit;

impl PrototypeInfo {
    pub fn prototype_users<'a>(&self, heap: &'a Heap) -> Option<HeapRef<'a, WeakFixedArray<Map>>> {
        self.prototype_users.get_acquire(heap)
    }
}

impl<M> GcInit<M> for PrototypeInfoInit {
    type Target = PrototypeInfo;

    #[inline]
    fn init<'h, const YOUNG: bool>(self, dst: &mut Alloc<'_, PrototypeInfo>, heap: &'h Heap)
    where
        M: RefMode<'h>,
    {
        dst.header
            .map
            .write_init::<YOUNG>(heap, &*dst, heap.known().prototype_info_map.get(heap));
        dst.prototype_users.clear(heap);
    }
}
