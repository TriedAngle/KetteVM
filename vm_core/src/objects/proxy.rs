use crate::{
    AtomicGcSlot, Dynamic, EdgeVisitable, GcObject, GcSlot, Handle, Header, Heap, HeapObject, Map,
    ObjectKind, Smi, Value, Visitor,
};
use core::alloc::Layout;

#[repr(C)]
pub struct ProxyObject {
    pub header: Header,
    pub target: GcSlot,
    pub handler: GcSlot,
    pub identity_hash: AtomicGcSlot<Smi>,
}

pub struct ProxyInit<'a> {
    pub map: Handle<'a, Map>,
    pub target: Handle<'a, Dynamic>,
    pub handler: Handle<'a, Dynamic>,
}

impl ProxyObject {
    pub fn layout_for() -> Layout {
        Layout::new::<Self>()
    }

    /// Whether the proxy has been revoked (handler nulled).
    pub fn is_revoked(&self, heap: &Heap) -> bool {
        self.handler.raw() == heap.known().null.raw()
    }

    /// (target, handler) anchored to `heap`; caller checks revocation.
    pub fn parts<'a>(&self, heap: &'a Heap) -> (Value<'a>, Value<'a>) {
        (self.target.get(heap), self.handler.get(heap))
    }
}

unsafe impl GcObject for ProxyObject {
    const KIND_MASK: u64 = 1u64 << (ObjectKind::Proxy as u64);

    fn header(&self) -> &Header {
        &self.header
    }
}

impl HeapObject for ProxyObject {
    const KIND: ObjectKind = ObjectKind::Proxy;
    type Init<'a> = ProxyInit<'a>;

    fn layout_for(_config: &Self::Init<'_>) -> Layout {
        Self::layout_for()
    }

    fn init(&mut self, heap: &Heap, config: &Self::Init<'_>) {
        self.header.map.set(heap, &*self, config.map.get(heap));
        self.target.set(heap, &*self, config.target.get(heap));
        self.handler.set(heap, &*self, config.handler.get(heap));
        self.identity_hash.store_smi(Smi::new(0));
    }

    fn layout(&self) -> Layout {
        Self::layout_for()
    }
}

impl EdgeVisitable for ProxyObject {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        visitor.visit_atomic(self.header.map.as_raw());
        visitor.visit(self.target.as_raw());
        visitor.visit(self.handler.as_raw());
    }
}
