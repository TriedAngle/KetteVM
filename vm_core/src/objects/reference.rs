use crate::{Alloc, GcInit, GcSlot, Header, Heap, RefMode, RefTypes, Smi, gc_object};

/// Unique unforgeable reference (for monitors, call correlation, and receive marks).
#[gc_object(hash)]
pub struct Ref {
    pub header: Header,
    pub identity_hash: GcSlot<Smi>,
}

pub struct RefInit;

impl<M: RefTypes> GcInit<M> for RefInit {
    type Target = Ref;

    #[inline]
    fn init<'h, const YOUNG: bool>(self, dst: &mut Alloc<'_, Ref>, heap: &'h Heap)
    where
        M: RefMode<'h>,
    {
        dst.header.map.init_value(heap.known().ref_map.get(heap));
        dst.identity_hash.set_smi(Smi::new(0));
    }
}
