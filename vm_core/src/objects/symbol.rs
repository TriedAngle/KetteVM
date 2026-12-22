use crate::{
    Alloc, DenseString, GcInit, GcSlot, Header, Heap, RefMode, RefTypes, Smi, Value, gc_object,
};

#[gc_object(hash)]
pub struct Symbol {
    pub header: Header,
    pub description: GcSlot<Option<DenseString>>,
    pub identity_hash: GcSlot<Smi>,
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Symbol>();
};

pub struct SymbolInit<M: RefTypes> {
    pub description: Option<M::Ref<DenseString>>,
}

impl Symbol {
    pub fn description<'a>(&self, heap: &'a Heap) -> Value<'a> {
        match self.description.get(heap) {
            Some(text) => text.erase(),
            None => heap.known().undefined.get(heap).erase(),
        }
    }
}

impl<M: RefTypes> GcInit<M> for SymbolInit<M> {
    type Target = Symbol;

    #[inline]
    fn init<'h, const YOUNG: bool>(self, dst: &mut Alloc<'_, Symbol>, heap: &'h Heap)
    where
        M: RefMode<'h>,
    {
        let description = self.description.map(|text| M::get(text, heap));
        dst.header.map.init_value(heap.known().symbol_map.get(heap));
        dst.description
            .write_init::<YOUNG>(heap, &*dst, description);
        dst.identity_hash.set_smi(Smi::new(0));
    }
}
