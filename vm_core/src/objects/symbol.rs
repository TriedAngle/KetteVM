use crate::{
    AtomicGcSlot, DenseString, Dynamic, EdgeVisitable, GcAlloc, GcObject, GcSlot, Handle,
    HandleScope, Header, Heap, Map, ObjectVtable, Smi, Value, Visitor,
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

static SYMBOL_VTABLE: ObjectVtable =
    ObjectVtable::new::<Symbol>("Symbol", Some(Layout::new::<Symbol>())).with_hash::<Symbol>();

unsafe impl GcObject for Symbol {
    #[inline(always)]
    fn matches_map(map: &Map) -> bool {
        core::ptr::eq(map.vtable(), &SYMBOL_VTABLE)
    }

    fn header(&self) -> &Header {
        &self.header
    }
}

impl GcAlloc for Symbol {
    type Init<'a> = Handle<'a, Dynamic>;
    const VTABLE: &'static ObjectVtable = &SYMBOL_VTABLE;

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
