use crate::{Alloc, GcInit, Header, Heap, InlineArray, RefMode, RuntimeId, Smi, gc_object};
use core::alloc::Layout;

#[gc_object(layout = Self::layout_for(self.len()))]
pub struct Code {
    pub header: Header,
    pub runtime: Smi,
    pub values: InlineArray<u8>,
}

pub struct CodeInit<'a> {
    pub runtime: RuntimeId,
    pub bytes: &'a [u8],
}

impl Code {
    #[inline(always)]
    pub fn layout_for(len: usize) -> Layout {
        InlineArray::<u8>::layout_for::<Self>(len)
    }

    #[inline(always)]
    pub fn runtime(&self) -> RuntimeId {
        RuntimeId(self.runtime.value() as u16)
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.values.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    #[inline(always)]
    pub fn as_ptr(&self) -> *const u8 {
        self.values.as_ptr()
    }

    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        self.values.as_slice()
    }
}

impl<M> GcInit<M> for CodeInit<'_> {
    type Target = Code;

    #[inline]
    fn layout(&self) -> Layout {
        Code::layout_for(self.bytes.len())
    }

    #[inline]
    fn init<'h, const YOUNG: bool>(self, dst: &mut Alloc<'_, Code>, heap: &'h Heap)
    where
        M: RefMode<'h>,
    {
        dst.header
            .map
            .write_init::<YOUNG>(heap, &*dst, heap.known().code_map.get(heap));
        dst.runtime = Smi::new(self.runtime.0 as i64);
        dst.init_inline_copy(|o| &mut o.values, self.bytes);
    }
}
