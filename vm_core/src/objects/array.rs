use crate::{
    AtomicGcSlot, Dynamic, EdgeVisitable, GcAlloc, GcAllocRaw, GcObject, GcSlot, GcType,
    HandleSlice, Header, Heap, Map, MaybeWeak, MaybeWeakVal, ObjectVtable, Smi, StrongPayload,
    Visitor,
};
use core::alloc::Layout;

#[repr(C)]
pub struct FixedArray<T: GcType = Dynamic> {
    pub header: Header,
    pub size: Smi,
    pub values: [GcSlot<T>; 0],
}

impl<T: GcType> FixedArray<T> {
    pub fn layout_for(len: usize) -> Layout {
        let values_layout = Layout::array::<GcSlot<T>>(len).expect("values layout");
        Layout::new::<Self>()
            .extend(values_layout)
            .expect("array layout")
            .0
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
    pub fn data_ptr(&self) -> *mut GcSlot<T> {
        self.values.as_ptr() as *mut GcSlot<T>
    }

    #[inline(always)]
    pub fn as_slice(&self) -> &[GcSlot<T>] {
        unsafe { core::slice::from_raw_parts(self.data_ptr(), self.len()) }
    }

    #[inline(always)]
    pub fn element_slot(&self, i: usize) -> &GcSlot<T> {
        debug_assert!(i < self.len());
        unsafe { &*self.values.as_ptr().add(i) }
    }

    #[inline(always)]
    pub fn at<'a>(&self, heap: &'a Heap, i: usize) -> T::Anchored<'a> {
        self.element_slot(i).get(heap)
    }

    #[inline(always)]
    pub fn set(&self, heap: &Heap, i: usize, v: T::Anchored<'_>) {
        self.element_slot(i).set(heap, self, v);
    }
}

static FIXED_ARRAY_VTABLE: ObjectVtable =
    ObjectVtable::new::<FixedArray<Dynamic>>("FixedArray", None);

unsafe impl<T: GcType> GcObject for FixedArray<T> {
    #[inline(always)]
    fn matches_map(map: &Map) -> bool {
        core::ptr::eq(map.vtable(), &FIXED_ARRAY_VTABLE)
    }

    fn header(&self) -> &Header {
        &self.header
    }
}

impl<T: GcType> GcAlloc for FixedArray<T> {
    type Init<'a> = HandleSlice<'a>;
    const VTABLE: &'static ObjectVtable = &FIXED_ARRAY_VTABLE;

    fn layout_for(config: &Self::Init<'_>) -> Layout {
        Self::layout_for(config.len())
    }

    fn init(&mut self, heap: &Heap, config: &Self::Init<'_>) {
        self.header
            .map
            .set(heap, &*self, heap.known().array_map.get(heap));
        self.size = Smi::new(config.len() as i64);
        for (i, v) in config.iter().enumerate() {
            let decoded = unsafe { T::decode(v.raw(), heap) };
            self.element_slot(i).set(heap, &*self, decoded);
        }
    }

    fn layout(&self) -> Layout {
        Self::layout_for(self.len())
    }
}

/// A `FixedArray<Dynamic>` filled with `the_hole`.
pub struct HoleArrayInit {
    pub len: usize,
}

impl GcAllocRaw for FixedArray<Dynamic> {
    type RawInit<'a> = HoleArrayInit;

    fn layout_for_raw(config: &Self::RawInit<'_>) -> Layout {
        FixedArray::<Dynamic>::layout_for(config.len)
    }

    #[inline(always)]
    fn init_raw_fields(&mut self, heap: &Heap, config: &Self::RawInit<'_>) {
        self.header.map.init_raw(heap.known().array_map.raw());
        self.size = Smi::new(config.len as i64);
        let fill = heap.known().the_hole.raw();
        for i in 0..config.len {
            self.element_slot(i).init_raw(fill);
        }
    }
}

impl<T: GcType> EdgeVisitable for FixedArray<T> {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        visitor.visit_atomic(self.header.map.as_raw());
        let size = self.len();
        for i in 0..size {
            visitor.visit(self.element_slot(i).as_raw());
        }
    }
}

#[repr(C)]
pub struct WeakFixedArray<T: StrongPayload = Dynamic> {
    pub header: Header,
    pub size: Smi,
    pub values: [AtomicGcSlot<MaybeWeak<T>>; 0],
}

// Safety: `size` is immutable after init and every element slot is atomic.
unsafe impl<T: StrongPayload> Send for WeakFixedArray<T> {}
unsafe impl<T: StrongPayload> Sync for WeakFixedArray<T> {}

pub struct WeakFixedArrayInit<'a, T: StrongPayload = Dynamic> {
    pub values: &'a [MaybeWeakVal<'a, T>],
}

impl<T: StrongPayload> WeakFixedArray<T> {
    pub fn layout_for(len: usize) -> Layout {
        let values_layout =
            Layout::array::<AtomicGcSlot<MaybeWeak<T>>>(len).expect("values layout");
        Layout::new::<Self>()
            .extend(values_layout)
            .expect("weak array layout")
            .0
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
    pub fn data_ptr(&self) -> *mut AtomicGcSlot<MaybeWeak<T>> {
        self.values.as_ptr() as *mut AtomicGcSlot<MaybeWeak<T>>
    }

    #[inline(always)]
    pub fn as_slice(&self) -> &[AtomicGcSlot<MaybeWeak<T>>] {
        unsafe { core::slice::from_raw_parts(self.data_ptr(), self.len()) }
    }

    #[inline(always)]
    pub fn element_slot(&self, i: usize) -> &AtomicGcSlot<MaybeWeak<T>> {
        debug_assert!(i < self.len());
        unsafe { &*self.values.as_ptr().add(i) }
    }

    #[inline(always)]
    pub fn get<'a>(&self, heap: &'a Heap, i: usize) -> MaybeWeakVal<'a, T> {
        self.element_slot(i).get_relaxed(heap)
    }

    #[inline]
    pub fn set(&self, heap: &Heap, i: usize, v: MaybeWeakVal<'_, T>) {
        self.element_slot(i).set_relaxed(heap, self, v);
    }
}

static WEAK_FIXED_ARRAY_VTABLE: ObjectVtable =
    ObjectVtable::new::<WeakFixedArray<Dynamic>>("WeakFixedArray", None);

unsafe impl<T: StrongPayload> GcObject for WeakFixedArray<T> {
    #[inline(always)]
    fn matches_map(map: &Map) -> bool {
        core::ptr::eq(map.vtable(), &WEAK_FIXED_ARRAY_VTABLE)
    }

    fn header(&self) -> &Header {
        &self.header
    }
}

impl<T: StrongPayload> GcAlloc for WeakFixedArray<T> {
    type Init<'a> = WeakFixedArrayInit<'a, T>;
    const VTABLE: &'static ObjectVtable = &WEAK_FIXED_ARRAY_VTABLE;

    fn layout_for(config: &Self::Init<'_>) -> Layout {
        Self::layout_for(config.values.len())
    }

    fn init(&mut self, heap: &Heap, config: &Self::Init<'_>) {
        self.header
            .map
            .init_value(heap.known().weak_array_map.get(heap));
        self.size = Smi::new(config.values.len() as i64);
        for (i, v) in config.values.iter().enumerate() {
            self.element_slot(i).set_relaxed(heap, &*self, *v);
        }
    }

    fn layout(&self) -> Layout {
        Self::layout_for(self.len())
    }
}

impl<T: StrongPayload> EdgeVisitable for WeakFixedArray<T> {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        visitor.visit_atomic(self.header.map.as_raw());
        let size = self.len();
        for i in 0..size {
            visitor.visit_atomic(self.element_slot(i).as_raw());
        }
    }
}
