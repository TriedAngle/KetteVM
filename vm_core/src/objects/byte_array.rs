use crate::{GcInit, Header, Heap, RefMode, Smi, gc_object};
use core::{alloc::Layout, cell::UnsafeCell};

#[gc_object(leaf, layout = Self::layout_for(self.len()))]
pub struct FixedByteArray {
    pub header: Header,
    pub size: Smi,
    pub values: [UnsafeCell<u8>; 0],
}

pub struct FixedByteArrayInit<'a>(pub &'a [u8]);

impl FixedByteArray {
    pub fn layout_for(len: usize) -> Layout {
        // 16-byte aligned payload so VM-owned C data can store any C aggregate directly.
        let values_layout = Layout::from_size_align(len, 16).expect("values layout");
        let (layout, _) = Layout::new::<Self>()
            .extend(values_layout)
            .expect("bytearray layout");
        layout.pad_to_align()
    }

    #[inline(always)]
    pub fn len(&self) -> usize {
        self.size.value() as usize
    }

    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline(always)]
    fn data_ptr(&self) -> *mut u8 {
        UnsafeCell::raw_get(self.values.as_ptr())
    }

    #[inline(always)]
    pub fn get(&self, i: usize) -> u8 {
        debug_assert!(i < self.len());
        unsafe { *self.data_ptr().add(i) }
    }

    #[inline(always)]
    pub fn set(&self, i: usize, b: u8) {
        debug_assert!(i < self.len());
        unsafe { *self.data_ptr().add(i) = b }
    }

    #[inline(always)]
    pub fn as_ptr(&self) -> *const u8 {
        self.data_ptr()
    }

    #[inline(always)]
    pub fn as_slice(&self) -> &[u8] {
        unsafe { core::slice::from_raw_parts(self.data_ptr(), self.len()) }
    }
}

impl<M> GcInit<M> for FixedByteArrayInit<'_> {
    type Target = FixedByteArray;

    #[inline]
    fn layout(&self) -> Layout {
        FixedByteArray::layout_for(self.0.len())
    }

    #[inline]
    fn init<'h, const YOUNG: bool>(self, dst: &mut FixedByteArray, heap: &'h Heap)
    where
        M: RefMode<'h>,
    {
        dst.header
            .map
            .write_init::<YOUNG>(heap, &*dst, heap.known().byte_array_map.get(heap));
        dst.size = Smi::new(self.0.len() as i64);
        unsafe {
            core::ptr::copy_nonoverlapping(self.0.as_ptr(), dst.data_ptr(), self.0.len());
        }
    }
}
