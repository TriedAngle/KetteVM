use crate::{
    Alloc, DenseString, Dynamic, GcInit, GcSlot, Header, Heap, RefMode, RefTypes, Smi, Value,
    gc_object,
};

#[gc_object(hash)]
pub struct Symbol {
    pub header: Header,
    /// `[[Description]]`: a String or `undefined`.
    pub description: GcSlot<Dynamic>,
    pub identity_hash: GcSlot<Smi>,
}

pub struct SymbolInit<M: RefTypes> {
    pub description: Option<M::Ref<DenseString>>,
}

impl Symbol {
    pub fn description<'a>(&self, heap: &'a Heap) -> Value<'a> {
        self.description.get(heap)
    }
}

impl<M: RefTypes> GcInit<M> for SymbolInit<M> {
    type Target = Symbol;

    #[inline]
    fn init<'h, const YOUNG: bool>(self, dst: &mut Alloc<'_, Symbol>, heap: &'h Heap)
    where
        M: RefMode<'h>,
    {
        let description = match self.description {
            Some(text) => M::get(text, heap).erase(),
            None => heap.known().undefined.get(heap).erase(),
        };
        dst.header.map.init_value(heap.known().symbol_map.get(heap));
        dst.description
            .write_init::<YOUNG>(heap, &*dst, description);
        dst.identity_hash.set_smi(Smi::new(0));
    }
}
