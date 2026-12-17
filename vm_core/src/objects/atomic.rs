use crate::{
    AtomicGcSlot, Dynamic, EdgeVisitable, GcAlloc, GcObject, Handle, Header, Heap, Map,
    ObjectVtable, RawValue, Value, Visitor, Word, WriteHost,
};
use core::alloc::Layout;
use core::sync::atomic::{AtomicI64, Ordering};

/// A shared 64-bit integer cell.
#[repr(C)]
pub struct AtomicI64Object {
    pub header: Header,
    pub value: AtomicI64,
}

pub struct AtomicI64ObjectInit {
    pub value: i64,
}

impl AtomicI64Object {
    pub fn value(&self) -> i64 {
        self.value.load(Ordering::SeqCst)
    }
}

static ATOMIC_I64_VTABLE: ObjectVtable = ObjectVtable::leaf::<AtomicI64Object>(
    "AtomicI64Object",
    Some(Layout::new::<AtomicI64Object>()),
);

unsafe impl GcObject for AtomicI64Object {
    #[inline(always)]
    fn matches_map(map: &Map) -> bool {
        core::ptr::eq(map.vtable(), &ATOMIC_I64_VTABLE)
    }

    fn header(&self) -> &Header {
        &self.header
    }
}

impl GcAlloc for AtomicI64Object {
    type Init<'a> = AtomicI64ObjectInit;
    const VTABLE: &'static ObjectVtable = &ATOMIC_I64_VTABLE;

    fn layout_for(_config: &Self::Init<'_>) -> Layout {
        Layout::new::<Self>()
    }

    fn init(&mut self, heap: &Heap, config: &Self::Init<'_>) {
        self.header
            .map
            .init_value(heap.known().atomic_i64_map.get(heap));
        self.value.store(config.value, Ordering::SeqCst);
    }

    fn layout(&self) -> Layout {
        Layout::new::<Self>()
    }
}

impl EdgeVisitable for AtomicI64Object {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        visitor.visit_atomic(self.header.map.as_raw());
    }
}

#[repr(C)]
pub struct AtomicRefObject {
    pub header: Header,
    pub value: AtomicGcSlot<Dynamic>,
}

pub struct AtomicRefObjectInit<'a> {
    pub value: Handle<'a, Dynamic>,
}

impl AtomicRefObject {
    pub fn load<'a>(&self, heap: &'a Heap) -> Value<'a> {
        self.value.get(heap)
    }

    pub fn store(&self, heap: &Heap, host: impl WriteHost, value: Value<'_>) {
        self.value.set(heap, host, value);
    }

    pub fn swap<'a>(&self, heap: &'a Heap, host: impl WriteHost, value: Value<'_>) -> Value<'a> {
        let old = self.value.swap(heap, host, value);
        unsafe { Value::from_raw_unchecked(RawValue::from_bits(old)) }
    }

    pub fn compare_exchange<'a>(
        &self,
        heap: &'a Heap,
        host: impl WriteHost,
        expected: Word,
        value: Value<'_>,
    ) -> Value<'a> {
        let old = match self.value.compare_exchange(heap, host, expected, value) {
            Ok(old) | Err(old) => old,
        };
        unsafe { Value::from_raw_unchecked(RawValue::from_bits(old)) }
    }
}

static ATOMIC_REF_VTABLE: ObjectVtable =
    ObjectVtable::new::<AtomicRefObject>("AtomicRefObject", Some(Layout::new::<AtomicRefObject>()));

unsafe impl GcObject for AtomicRefObject {
    #[inline(always)]
    fn matches_map(map: &Map) -> bool {
        core::ptr::eq(map.vtable(), &ATOMIC_REF_VTABLE)
    }

    fn header(&self) -> &Header {
        &self.header
    }
}

impl GcAlloc for AtomicRefObject {
    type Init<'a> = AtomicRefObjectInit<'a>;
    const VTABLE: &'static ObjectVtable = &ATOMIC_REF_VTABLE;

    fn layout_for(_config: &Self::Init<'_>) -> Layout {
        Layout::new::<Self>()
    }

    fn init(&mut self, heap: &Heap, config: &Self::Init<'_>) {
        self.header
            .map
            .init_value(heap.known().atomic_ref_map.get(heap));
        self.value.init_value(config.value.get(heap));
    }

    fn layout(&self) -> Layout {
        Layout::new::<Self>()
    }
}

impl EdgeVisitable for AtomicRefObject {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        visitor.visit_atomic(self.header.map.as_raw());
        visitor.visit_atomic(self.value.as_raw());
    }
}
