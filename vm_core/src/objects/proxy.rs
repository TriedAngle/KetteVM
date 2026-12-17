use crate::{
    Alloc, Dynamic, GcInit, GcSlot, Header, Heap, Map, RefMode, RefTypes, Smi, Value, gc_object,
};

#[gc_object(hash)]
pub struct ProxyObject {
    pub header: Header,
    pub target: GcSlot,
    pub handler: GcSlot,
    pub identity_hash: GcSlot<Smi>,
}

pub struct ProxyInit<M: RefTypes> {
    pub map: M::Ref<Map>,
    pub target: M::Ref<Dynamic>,
    pub handler: M::Ref<Dynamic>,
}

impl ProxyObject {
    /// Whether the proxy has been revoked (handler nulled).
    pub fn is_revoked(&self, heap: &Heap) -> bool {
        self.handler.get(heap) == heap.known().null.get_value(heap)
    }

    /// (target, handler) anchored to `heap`; caller checks revocation.
    pub fn parts<'a>(&self, heap: &'a Heap) -> (Value<'a>, Value<'a>) {
        (self.target.get(heap), self.handler.get(heap))
    }
}

impl<M: RefTypes> GcInit<M> for ProxyInit<M> {
    type Target = ProxyObject;

    #[inline]
    fn init<'h, const YOUNG: bool>(self, dst: &mut Alloc<'_, ProxyObject>, heap: &'h Heap)
    where
        M: RefMode<'h>,
    {
        dst.header.map.init_value(M::get(self.map, heap));
        dst.target
            .write_init::<YOUNG>(heap, &*dst, M::get(self.target, heap));
        dst.handler
            .write_init::<YOUNG>(heap, &*dst, M::get(self.handler, heap));
        dst.identity_hash.set_smi(Smi::new(0));
    }
}
