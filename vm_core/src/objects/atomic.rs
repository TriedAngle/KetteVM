use crate::{
    AtomicGcSlot, Dynamic, EdgeVisitable, GcObject, Header, Heap, HeapObject, ObjectKind, RawValue,
    Value, Visitor, Word, WriteHost,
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

unsafe impl GcObject for AtomicI64Object {
    const KIND_MASK: u64 = 1u64 << (ObjectKind::AtomicI64Object as u64);

    fn header(&self) -> &Header {
        &self.header
    }
}

impl HeapObject for AtomicI64Object {
    const KIND: ObjectKind = ObjectKind::AtomicI64Object;
    type Init<'a> = AtomicI64ObjectInit;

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
    pub value: Value<'a>,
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

unsafe impl GcObject for AtomicRefObject {
    const KIND_MASK: u64 = 1u64 << (ObjectKind::AtomicRefObject as u64);

    fn header(&self) -> &Header {
        &self.header
    }
}

impl HeapObject for AtomicRefObject {
    const KIND: ObjectKind = ObjectKind::AtomicRefObject;
    type Init<'a> = AtomicRefObjectInit<'a>;

    fn layout_for(_config: &Self::Init<'_>) -> Layout {
        Layout::new::<Self>()
    }

    fn init(&mut self, heap: &Heap, config: &Self::Init<'_>) {
        self.header
            .map
            .init_value(heap.known().atomic_ref_map.get(heap));
        self.value.init_value(config.value);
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
