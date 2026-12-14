use crate::{
    EdgeVisitable, GcAlloc, GcObject, Header, Heap, Map, ObjectVtable, RuntimeId, Smi, Visitor,
};
use core::alloc::Layout;

#[repr(C)]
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

static CODE_VTABLE: ObjectVtable = ObjectVtable::leaf::<Code>("Code", None);

unsafe impl GcObject for Code {
    #[inline(always)]
    fn matches_map(map: &Map) -> bool {
        core::ptr::eq(map.vtable(), &CODE_VTABLE)
    }

    fn header(&self) -> &Header {
        &self.header
    }
}

impl GcAlloc for Code {
    type Init<'a> = CodeInit<'a>;
    const VTABLE: &'static ObjectVtable = &CODE_VTABLE;

    fn layout_for(config: &Self::Init<'_>) -> Layout {
        Self::layout_for(config.bytes.len())
    }

    fn init(&mut self, heap: &Heap, config: &Self::Init<'_>) {
        self.header.map.init_value(heap.known().code_map.get(heap));
        self.size = Smi::new(config.bytes.len() as i64);
        self.runtime = Smi::new(config.runtime.0 as i64);
        unsafe {
            core::ptr::copy_nonoverlapping(
                config.bytes.as_ptr(),
                self.values.as_mut_ptr(),
                config.bytes.len(),
            )
        };
    }

    fn layout(&self) -> Layout {
        Self::layout_for(self.len())
    }
}

impl EdgeVisitable for Code {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        visitor.visit_atomic(self.header.map.as_raw());
    }
}
