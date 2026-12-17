use crate::{GcInit, Header, Heap, RefMode, RuntimeId, Smi, gc_object};
use core::alloc::Layout;

#[gc_object(leaf, layout = Self::layout_for(self.len()))]
pub struct Code {
    pub header: Header,
    pub size: Smi,
    /// The runtime whose bytecode this is (see [`RuntimeId`]).
    pub runtime: Smi,
    pub values: [u8; 0],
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

    #[inline(always)]
    pub fn runtime(&self) -> RuntimeId {
        RuntimeId(self.runtime.value() as u16)
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.size.value() as usize
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline(always)]
    pub fn as_ptr(&self) -> *const u8 {
        self.values.as_ptr()
    }

    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        unsafe { core::slice::from_raw_parts(self.values.as_ptr(), self.len()) }
    }
}

impl<M> GcInit<M> for CodeInit<'_> {
    type Target = Code;

    #[inline]
    fn layout(&self) -> Layout {
        Code::layout_for(self.bytes.len())
    }

    #[inline]
    fn init<'h, const YOUNG: bool>(self, dst: &mut Code, heap: &'h Heap)
    where
        M: RefMode<'h>,
    {
        dst.header
            .map
            .write_init::<YOUNG>(heap, &*dst, heap.known().code_map.get(heap));
        dst.size = Smi::new(self.bytes.len() as i64);
        dst.runtime = Smi::new(self.runtime.0 as i64);
        unsafe {
            core::ptr::copy_nonoverlapping(
                self.bytes.as_ptr(),
                dst.values.as_mut_ptr(),
                self.bytes.len(),
            );
        }
    }
}
