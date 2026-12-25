use crate::{
    Alloc, Dynamic, GcInit, GcSlot, Header, Heap, RefMode, RefTypes, Value, WriteHost, gc_object,
};
use core::sync::atomic::{AtomicI64, AtomicU32, Ordering};

static NEXT_FUTEX_BUCKET: AtomicU32 = AtomicU32::new(0);

/// A shared 64-bit integer cell.
#[gc_object]
pub struct AtomicI64Object {
    pub header: Header,
    pub value: AtomicI64,
    pub waiters: AtomicU32,
    pub bucket: u32,
}

pub struct AtomicI64ObjectInit {
    pub value: i64,
}

impl AtomicI64Object {
    pub fn value(&self) -> i64 {
        self.value.load(Ordering::SeqCst)
    }
}

impl<M> GcInit<M> for AtomicI64ObjectInit {
    type Target = AtomicI64Object;

    #[inline]
    fn init<'h, const YOUNG: bool>(self, dst: &mut Alloc<'_, AtomicI64Object>, heap: &'h Heap)
    where
        M: RefMode<'h>,
    {
        dst.header
            .map
            .init_value(heap.known().atomic_i64_map.get(heap));
        dst.value.store(self.value, Ordering::SeqCst);
        dst.waiters = AtomicU32::new(0);
        dst.bucket = NEXT_FUTEX_BUCKET.fetch_add(1, Ordering::Relaxed);
    }
}

#[gc_object]
pub struct AtomicRefObject {
    pub header: Header,
    pub value: GcSlot<Dynamic>,
}

pub struct AtomicRefObjectInit<M: RefTypes> {
    pub value: M::Ref<Dynamic>,
}

impl AtomicRefObject {
    pub fn load<'a>(&self, heap: &'a Heap) -> Value<'a> {
        self.value.get_acquire(heap)
    }

    pub fn store(&self, heap: &Heap, host: impl WriteHost, value: Value<'_>) {
        self.value.set_release(heap, host, value);
    }

    pub fn swap<'a>(&self, heap: &'a Heap, host: impl WriteHost, value: Value<'_>) -> Value<'a> {
        self.value.swap(heap, host, value)
    }

    pub fn compare_exchange<'a>(
        &self,
        heap: &'a Heap,
        host: impl WriteHost,
        expected: Value<'_>,
        value: Value<'_>,
    ) -> Value<'a> {
        match self.value.compare_exchange(heap, host, expected, value) {
            Ok(old) | Err(old) => old,
        }
    }
}

impl<M: RefTypes> GcInit<M> for AtomicRefObjectInit<M> {
    type Target = AtomicRefObject;

    #[inline]
    fn init<'h, const YOUNG: bool>(self, dst: &mut Alloc<'_, AtomicRefObject>, heap: &'h Heap)
    where
        M: RefMode<'h>,
    {
        dst.header
            .map
            .init_value(heap.known().atomic_ref_map.get(heap));
        dst.value
            .write_init::<YOUNG>(heap, &*dst, M::get(self.value, heap));
    }
}
