use crate::{EdgeVisitable, GcSlot, Header, Heap, HeapObject, ObjectKind, RuntimeId, Smi, Visitor};
use core::{alloc::Layout, cell::UnsafeCell};

#[repr(C)]
pub struct Code {
    pub header: Header,
    pub size: GcSlot<Smi>,
    /// The runtime whose bytecode this is (see [`RuntimeId`]).
    pub runtime: GcSlot<Smi>,
    pub values: [UnsafeCell<u8>; 0],
}

pub struct CodeInit<'a> {
    pub runtime: RuntimeId,
    pub bytes: &'a [u8],
}

impl Code {
    pub fn layout_for(len: usize) -> Layout {
        let values_layout = Layout::array::<u8>(len).expect("code layout");
        Layout::new::<Self>()
            .extend(values_layout)
            .expect("code layout")
            .0
    }

    /// The runtime whose bytecode this is.
    #[inline(always)]
    pub fn runtime(&self) -> RuntimeId {
        RuntimeId(self.runtime.to_smi_unchecked().value() as u16)
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.size.to_smi_unchecked().value() as usize
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    fn data_ptr(&self) -> *mut u8 {
        UnsafeCell::raw_get(self.values.as_ptr())
    }

    /// The first instruction byte.
    #[inline(always)]
    pub fn as_ptr(&self) -> *const u8 {
        self.data_ptr()
    }

    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        // Safety: `values` has `size` initialized bytes (write-once).
        unsafe { core::slice::from_raw_parts(self.data_ptr(), self.len()) }
    }
}

impl HeapObject for Code {
    const KIND: ObjectKind = ObjectKind::Code;
    type Init<'a> = CodeInit<'a>;

    fn layout_for(config: &Self::Init<'_>) -> Layout {
        Self::layout_for(config.bytes.len())
    }

    fn init(&mut self, heap: &Heap, config: &Self::Init<'_>) {
        let host = self.tagged(heap);
        self.header.map.init(heap.known().code_map.get(heap));
        self.size
            .set(heap, host, Smi::new(config.bytes.len() as i64));
        self.runtime
            .set(heap, host, Smi::new(config.runtime.0 as i64));
        // Safety: `layout_for` reserved `bytes.len()` inline bytes.
        unsafe {
            core::ptr::copy_nonoverlapping(
                config.bytes.as_ptr(),
                self.data_ptr(),
                config.bytes.len(),
            )
        };
    }

    fn header(&self) -> &Header {
        &self.header
    }

    fn layout(&self) -> Layout {
        Self::layout_for(self.len())
    }
}

impl EdgeVisitable for Code {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        visitor.visit_atomic(self.header.map.as_raw());
        visitor.visit(self.size.as_raw());
    }
}
