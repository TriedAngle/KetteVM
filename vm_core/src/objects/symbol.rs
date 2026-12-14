use crate::{
    AtomicGcSlot, DenseString, Dynamic, EdgeVisitable, GcObject, GcSlot, Handle, HandleScope,
    Header, Heap, HeapObject, ObjectKind, Smi, Value, Visitor,
};
use core::alloc::Layout;

#[repr(C)]
pub struct Symbol {
    pub header: Header,
    /// `[[Description]]`: a String or `undefined`.
    pub description: GcSlot<Dynamic>,
    pub identity_hash: AtomicGcSlot<Smi>,
}

impl Symbol {
    pub fn new<'s>(
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        description: Option<Handle<'_, DenseString>>,
    ) -> Handle<'s, Symbol> {
        let description = match description {
            Some(text) => text.get(heap).erase(),
            None => heap.known().undefined.get(heap).erase(),
        };
        let description = scope.handle(description);
        heap.allocate_handle::<Symbol>(description, scope)
    }

    pub fn description<'a>(&self, heap: &'a Heap) -> Value<'a> {
        self.description.get(heap)
    }
}

unsafe impl GcObject for Symbol {
    const KIND_MASK: u64 = 1u64 << (ObjectKind::Symbol as u64);

    fn header(&self) -> &Header {
        &self.header
    }
}

impl HeapObject for Symbol {
    const KIND: ObjectKind = ObjectKind::Symbol;
    type Init<'a> = Handle<'a, Dynamic>;

    fn layout_for(_config: &Self::Init<'_>) -> Layout {
        Layout::new::<Self>()
    }

    fn init(&mut self, heap: &Heap, config: &Self::Init<'_>) {
        self.header
            .map
            .set(heap, &*self, heap.known().symbol_map.get(heap));
        self.description.set(heap, &*self, config.get(heap));
        self.identity_hash.store_smi(Smi::new(0));
    }

    fn layout(&self) -> Layout {
        Layout::new::<Self>()
    }
}

impl EdgeVisitable for Symbol {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        visitor.visit_atomic(self.header.map.as_raw());
        visitor.visit(self.description.as_raw());
    }
}
