use crate::{EdgeVisitable, GcAlloc, GcObject, Header, Heap, Map, ObjectVtable, Smi, Visitor};
use core::{alloc::Layout, cell::UnsafeCell};

#[repr(C)]
pub struct FixedByteArray {
    pub header: Header,
    pub size: Smi,
    pub values: [UnsafeCell<u8>; 0],
}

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

static FIXED_BYTE_ARRAY_VTABLE: ObjectVtable =
    ObjectVtable::leaf::<FixedByteArray>("FixedByteArray", None);

unsafe impl GcObject for FixedByteArray {
    #[inline(always)]
    fn matches_map(map: &Map) -> bool {
        core::ptr::eq(map.vtable(), &FIXED_BYTE_ARRAY_VTABLE)
    }

    fn header(&self) -> &Header {
        &self.header
    }
}

impl GcAlloc for FixedByteArray {
    type Init<'a> = &'a [u8];
    const VTABLE: &'static ObjectVtable = &FIXED_BYTE_ARRAY_VTABLE;

    fn layout_for(config: &Self::Init<'_>) -> Layout {
        Self::layout_for(config.len())
    }

    fn init(&mut self, heap: &Heap, config: &Self::Init<'_>) {
        self.header
            .map
            .init_value(heap.known().byte_array_map.get(heap));
        self.size = Smi::new(config.len() as i64);
        unsafe {
            core::ptr::copy_nonoverlapping(config.as_ptr(), self.data_ptr(), config.len());
        }
    }

    fn layout(&self) -> Layout {
        Self::layout_for(self.len())
    }
}

impl EdgeVisitable for FixedByteArray {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        visitor.visit_atomic(self.header.map.as_raw());
    }
}
