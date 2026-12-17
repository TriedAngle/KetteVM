use crate::{Alloc, GcInit, Header, Heap, InlineArray, RefMode, Smi, gc_object};
use core::{alloc::Layout, cell::Cell};

// 16-byte aligned so VM-owned C data can store any C aggregate directly.
#[repr(C, align(16))]
#[gc_object(layout = Self::layout_for(self.len()))]
pub struct FixedByteArray {
    pub header: Header,
    pub values: InlineArray<Cell<u8>>,
}

pub struct FixedByteArrayInit<'a>(pub &'a [u8]);

impl FixedByteArray {
    #[inline(always)]
    pub fn layout_for(len: usize) -> Layout {
        InlineArray::<Cell<u8>>::layout_for::<Self>(len)
    }

    #[inline(always)]
    pub fn len(&self) -> usize {
        self.values.len()
    }

    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    #[inline(always)]
    pub fn get(&self, i: usize) -> u8 {
        self.values.at(i).get()
    }

    #[inline(always)]
    pub fn set(&self, i: usize, b: u8) {
        self.values.at(i).set(b);
    }

    #[inline(always)]
    pub fn as_ptr(&self) -> *const u8 {
        self.values.as_ptr().cast()
    }

    #[inline(always)]
    pub fn as_cells(&self) -> &[Cell<u8>] {
        self.values.as_slice()
    }

    #[inline(always)]
    pub fn as_slice(&self) -> &[u8] {
        // Safety: `Cell<u8>` has identical layout to `u8` and callers hold `&self` without concurrent mutation.
        unsafe { core::slice::from_raw_parts(self.as_ptr(), self.len()) }
    }
}

impl<M> GcInit<M> for FixedByteArrayInit<'_> {
    type Target = FixedByteArray;

    #[inline]
    fn layout(&self) -> Layout {
        FixedByteArray::layout_for(self.0.len())
    }

    #[inline]
    fn init<'h, const YOUNG: bool>(self, dst: &mut Alloc<'_, FixedByteArray>, heap: &'h Heap)
    where
        M: RefMode<'h>,
    {
        dst.header
            .map
            .write_init::<YOUNG>(heap, &*dst, heap.known().byte_array_map.get(heap));
        dst.init_inline_with(
            |o| &mut o.values,
            Smi::new(self.0.len() as i64),
            |i| Cell::new(self.0[i]),
        );
    }
}
