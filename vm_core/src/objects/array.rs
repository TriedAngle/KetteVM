use crate::{
    AtomicMaybeWeakGcSlot, EdgeVisitable, GcSlot, HandleSlice, Header, Heap, HeapObject,
    HeapObjectRaw, MaybeWeak, MaybeWeakStore, ObjectKind, Smi, Tagged, Value, Visitor,
};
use core::alloc::Layout;

#[repr(C)]
pub struct FixedArray<T = Value> {
    pub header: Header,
    pub size: GcSlot<Smi>,
    pub values: [GcSlot<T>; 0],
}

impl<T: 'static> FixedArray<T> {
    pub fn layout_for(len: usize) -> Layout {
        let values_layout = Layout::array::<GcSlot<T>>(len).expect("values layout");
        Layout::new::<Self>()
            .extend(values_layout)
            .expect("array layout")
            .0
    }

    pub fn len(&self) -> usize {
        self.size.to_smi_unchecked().value() as usize
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn data_ptr(&self) -> *mut GcSlot<T> {
        self.values.as_ptr() as *mut GcSlot<T>
    }

    pub fn as_slice(&self) -> &[GcSlot<T>] {
        unsafe { core::slice::from_raw_parts(self.data_ptr(), self.len()) }
    }

    pub fn element_slot(&self, i: usize) -> &GcSlot<T> {
        debug_assert!(i < self.len());
        unsafe { &*self.values.as_ptr().add(i) }
    }

    pub fn at<'a>(&self, heap: &'a Heap, i: usize) -> Tagged<'a, T> {
        self.element_slot(i).get(heap)
    }

    pub fn set<'a>(&self, heap: &Heap, i: usize, v: impl Into<Tagged<'a, T>>)
    where
        T: 'a,
    {
        self.element_slot(i).set(heap, self.tagged(heap), v);
    }
}

impl<T: 'static> HeapObject for FixedArray<T> {
    const KIND: ObjectKind = ObjectKind::FixedArray;
    type Init<'a> = HandleSlice<'a>;

    fn layout_for(config: &Self::Init<'_>) -> Layout {
        Self::layout_for(config.len())
    }

    fn init(&mut self, heap: &Heap, config: &Self::Init<'_>) {
        let host = self.tagged(heap);
        self.header
            .map
            .set(heap, host, heap.known().array_map.get(heap));
        self.size
            .init_tagged(Tagged::<Smi>::from(Smi::new(config.len() as i64)));
        for (i, v) in config.iter().enumerate() {
            // Safety: the caller stages words of the array's element type.
            let v: Tagged<'_, T> = unsafe { v.as_tagged(heap).cast::<T>() };
            self.element_slot(i).set(heap, host, v);
        }
    }

    fn header(&self) -> &Header {
        &self.header
    }

    fn layout(&self) -> Layout {
        Self::layout_for(self.len())
    }
}

/// A `FixedArray<Value>` filled with `the_hole`.
pub struct HoleArrayInit {
    pub len: usize,
}

impl HeapObjectRaw for FixedArray<Value> {
    type RawInit<'a> = HoleArrayInit;

    fn layout_for_raw(config: &Self::RawInit<'_>) -> Layout {
        FixedArray::<Value>::layout_for(config.len)
    }

    fn init_raw_fields(&mut self, heap: &Heap, config: &Self::RawInit<'_>) {
        self.header.map.init(heap.known().array_map.get(heap));
        self.size.init_tagged(Smi::new(config.len as i64).into());
        let fill = heap.known().the_hole.get(heap).raw().to_bits();
        for i in 0..config.len {
            self.element_slot(i).as_raw().store_raw(fill);
        }
    }
}

impl<T: 'static> EdgeVisitable for FixedArray<T> {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        visitor.visit_atomic(self.header.map.as_raw());
        let size = self.size.to_smi().value() as usize;
        for i in 0..size {
            visitor.visit(self.element_slot(i).as_raw());
        }
    }
}

#[repr(C)]
pub struct WeakFixedArray<T = Value> {
    pub header: Header,
    pub size: GcSlot<Smi>,
    pub values: [AtomicMaybeWeakGcSlot<T>; 0],
}

pub struct WeakFixedArrayInit<'a, T = Value> {
    pub values: &'a [Tagged<'a, MaybeWeak<T>>],
}

impl<T: 'static> WeakFixedArray<T> {
    pub fn layout_for(len: usize) -> Layout {
        let values_layout = Layout::array::<AtomicMaybeWeakGcSlot<T>>(len).expect("values layout");
        Layout::new::<Self>()
            .extend(values_layout)
            .expect("weak array layout")
            .0
    }

    #[inline(always)]
    pub fn len(&self) -> usize {
        self.size.to_smi_unchecked().value() as usize
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline(always)]
    pub fn data_ptr(&self) -> *mut AtomicMaybeWeakGcSlot<T> {
        self.values.as_ptr() as *mut AtomicMaybeWeakGcSlot<T>
    }

    #[inline(always)]
    pub fn as_slice(&self) -> &[AtomicMaybeWeakGcSlot<T>] {
        unsafe { core::slice::from_raw_parts(self.data_ptr(), self.len()) }
    }

    #[inline(always)]
    pub fn element_slot(&self, i: usize) -> &AtomicMaybeWeakGcSlot<T> {
        debug_assert!(i < self.len());
        unsafe { &*self.values.as_ptr().add(i) }
    }

    #[inline(always)]
    pub fn get<'a>(&self, heap: &'a Heap, i: usize) -> Tagged<'a, MaybeWeak<T>> {
        self.element_slot(i).get(heap)
    }

    /// Stores a strong or maybe-weak word, taking the barrier for live
    /// references.
    #[inline]
    pub fn set<'a, V>(&self, heap: &Heap, i: usize, v: V)
    where
        V: MaybeWeakStore<'a, T>,
        T: 'a,
    {
        self.element_slot(i).set(heap, self.tagged(heap), v);
    }
}

impl<T: 'static> HeapObject for WeakFixedArray<T> {
    const KIND: ObjectKind = ObjectKind::FixedArray;
    type Init<'a> = WeakFixedArrayInit<'a, T>;

    fn layout_for(config: &Self::Init<'_>) -> Layout {
        Self::layout_for(config.values.len())
    }

    fn init(&mut self, heap: &Heap, config: &Self::Init<'_>) {
        let host = self.tagged(heap);
        self.header.map.init(heap.known().array_map.get(heap));
        self.size
            .set(heap, host, Smi::new(config.values.len() as i64));
        for (i, v) in config.values.iter().enumerate() {
            self.element_slot(i).set(heap, host, *v);
        }
    }

    fn header(&self) -> &Header {
        &self.header
    }

    fn layout(&self) -> Layout {
        Self::layout_for(self.len())
    }
}

impl<T: 'static> EdgeVisitable for WeakFixedArray<T> {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        visitor.visit_atomic(self.header.map.as_raw());
        let size = self.size.to_smi().value() as usize;
        for i in 0..size {
            visitor.visit_atomic(self.element_slot(i).as_raw());
        }
    }
}
