use crate::{
    AtomicGcSlot, DenseString, EdgeVisitable, FixedArray, GcAlloc, GcObject, Handle, HandleScope,
    Header, Heap, HeapRef, Map, ObjectVtable, Smi, Visitor,
};
use core::alloc::Layout;

/// A globally interned symbolic name.
#[repr(C)]
pub struct Atom {
    pub header: Header,
    /// The canonical interned name, without the leading `:`.
    pub name: AtomicGcSlot<DenseString>,
    /// Stable intern order used by atom switches.
    pub id: Smi,
    pub identity_hash: AtomicGcSlot<Smi>,
}

impl Atom {
    pub fn new<'s>(
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        name: Handle<'_, DenseString>,
        id: u32,
    ) -> Handle<'s, Atom> {
        heap.allocate_handle::<Atom>((name, id), scope)
    }

    pub fn name<'a>(&self, heap: &'a Heap) -> HeapRef<'a, DenseString> {
        self.name.get(heap)
    }

    pub fn id(&self) -> u32 {
        self.id.value() as u32
    }

    /// Return the canonical atom for `name`, registering it on first use.
    pub fn intern<'s>(
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        name: Handle<'_, DenseString>,
    ) -> Handle<'s, Atom> {
        let registry = heap.known().atom_registry.get(heap);
        for index in (0..registry.len()).step_by(2) {
            let Some(existing) = registry.at(heap, index).get_as::<DenseString>(heap) else {
                continue;
            };
            if existing.content_eq(heap, name.get(heap)) {
                return registry
                    .at(heap, index + 1)
                    .get_as::<Atom>(heap)
                    .map(|atom| scope.handle(atom))
                    .expect("atom registry pair");
            }
        }
        let id = (registry.len() / 2) as u32;
        let atom = Atom::new(heap, scope, name, id);
        register_atom(heap, scope, name, atom);
        atom
    }

    pub fn intern_str<'s>(
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        name: &str,
    ) -> Handle<'s, Atom> {
        let name = DenseString::from_utf8(heap, scope, name);
        Self::intern(heap, scope, name)
    }
}

static ATOM_VTABLE: ObjectVtable =
    ObjectVtable::new::<Atom>("Atom", Some(Layout::new::<Atom>())).with_hash::<Atom>();

unsafe impl GcObject for Atom {
    #[inline(always)]
    fn matches_map(map: &Map) -> bool {
        core::ptr::eq(map.vtable(), &ATOM_VTABLE)
    }

    fn header(&self) -> &Header {
        &self.header
    }
}

impl GcAlloc for Atom {
    type Init<'a> = (Handle<'a, DenseString>, u32);
    const VTABLE: &'static ObjectVtable = &ATOM_VTABLE;

    fn layout_for(_config: &Self::Init<'_>) -> Layout {
        Layout::new::<Self>()
    }

    fn init(&mut self, heap: &Heap, config: &Self::Init<'_>) {
        self.header
            .map
            .set(heap, &*self, heap.known().atom_map.get(heap));
        self.name.set(heap, &*self, config.0.get(heap));
        self.id = Smi::new(config.1 as i64);
        self.identity_hash.store_smi(Smi::new(0));
    }

    fn layout(&self) -> Layout {
        Layout::new::<Self>()
    }
}

impl EdgeVisitable for Atom {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        visitor.visit_atomic(self.header.map.as_raw());
        visitor.visit_atomic(self.name.as_raw());
    }
}

fn register_atom(
    heap: &mut Heap,
    scope: &HandleScope<'_>,
    name: Handle<'_, DenseString>,
    atom: Handle<'_, Atom>,
) {
    let length = heap.known().atom_registry.get(heap).len();
    let table: Handle<'_, FixedArray> = heap.allocate_hole_array(length + 2).as_handle(scope);
    let registry = heap.known().atom_registry.get(heap);
    for index in 0..length {
        table.get(heap).set(heap, index, registry.at(heap, index));
    }
    table.get(heap).set(heap, length, name.get(heap).erase());
    table
        .get(heap)
        .set(heap, length + 1, atom.get(heap).erase());
    heap.known().atom_registry.init_value(table.get(heap));
}
