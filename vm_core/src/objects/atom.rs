use crate::{
    Alloc, DenseString, FixedArray, GcInit, GcSlot, Handle, HandleScope, Header, Heap, HeapRef,
    HoleArrayInit, RefMode, RefTypes, Smi, gc_object,
};

/// A globally interned symbolic name.
#[gc_object(hash)]
pub struct Atom {
    pub header: Header,
    /// The canonical interned name, without the leading `:`.
    pub name: GcSlot<DenseString>,
    /// Stable intern order used by atom switches.
    pub id: Smi,
    pub identity_hash: GcSlot<Smi>,
}

pub struct AtomInit<M: RefTypes> {
    pub name: M::Ref<DenseString>,
    pub id: u32,
}

impl Atom {
    pub fn name<'a>(&self, heap: &'a Heap) -> HeapRef<'a, DenseString> {
        self.name.get_acquire(heap)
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
        let atom = heap.alloc_handle(scope, AtomInit { name, id });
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

impl<M: RefTypes> GcInit<M> for AtomInit<M> {
    type Target = Atom;

    #[inline]
    fn init<'h, const YOUNG: bool>(self, dst: &mut Alloc<'_, Atom>, heap: &'h Heap)
    where
        M: RefMode<'h>,
    {
        dst.header.map.init_value(heap.known().atom_map.get(heap));
        dst.name
            .write_init::<YOUNG>(heap, &*dst, M::get(self.name, heap));
        dst.id = Smi::new(self.id as i64);
        dst.identity_hash.set_smi(Smi::new(0));
    }
}

fn register_atom(
    heap: &mut Heap,
    scope: &HandleScope<'_>,
    name: Handle<'_, DenseString>,
    atom: Handle<'_, Atom>,
) {
    let length = heap.known().atom_registry.get(heap).len();
    let table: Handle<'_, FixedArray> = heap.alloc_handle(scope, HoleArrayInit { len: length + 2 });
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
