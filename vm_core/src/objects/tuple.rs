use crate::{
    Alloc, CloneError, Cloner, CustomClone, CustomHash, Dynamic, GcInit, GcSlot, Handle,
    HandleScope, HandleSlice, Hash, Header, Heap, HeapRef, InlineArray, RefMode, RefTypes, Rooted,
    Smi, Value, gc_object,
};
use core::alloc::Layout;

/// Immutable fixed-length tuple; gets `tuple_shared_map` (`BY_REF`) when all elements are `BY_REF`.
#[gc_object(layout = Self::layout_for(self.len()), hash, clone)]
pub struct Tuple {
    pub header: Header,
    pub values: InlineArray<GcSlot<Dynamic>>,
}

impl Tuple {
    #[inline(always)]
    pub fn layout_for(len: usize) -> Layout {
        InlineArray::<GcSlot<Dynamic>>::layout_for::<Self>(len)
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
    pub fn element_slot(&self, i: usize) -> &GcSlot<Dynamic> {
        self.values.at(i)
    }

    #[inline(always)]
    pub fn at<'a>(&self, heap: &'a Heap, i: usize) -> Value<'a> {
        self.element_slot(i).get(heap)
    }

    pub fn from_values<'h>(heap: &'h mut Heap, values: HandleSlice<'_>) -> HeapRef<'h, Tuple> {
        if values.is_empty() {
            return heap.known().empty_tuple.get(heap);
        }
        heap.alloc(TupleInit::new(values))
    }
}

pub struct TupleInit<M: RefTypes> {
    pub values: M::Slice,
}

impl<M: RefTypes> TupleInit<M> {
    #[inline(always)]
    pub fn new(values: M::Slice) -> Self {
        Self { values }
    }
}

impl<M: RefTypes> GcInit<M> for TupleInit<M> {
    type Target = Tuple;

    #[inline(always)]
    fn layout(&self) -> Layout {
        Tuple::layout_for(M::slice_len(self.values))
    }

    #[inline(always)]
    fn init<'h, const YOUNG: bool>(self, dst: &mut Alloc<'_, Tuple>, heap: &'h Heap)
    where
        M: RefMode<'h>,
    {
        let len = M::slice_len(self.values);
        let mut all_by_ref = true;
        for i in 0..len {
            if !Cloner::is_by_ref(heap, M::slice_at(self.values, heap, i)) {
                all_by_ref = false;
                break;
            }
        }
        let map = if all_by_ref {
            heap.known().tuple_shared_map.get(heap)
        } else {
            heap.known().tuple_map.get(heap)
        };
        dst.header.map.init_value(map);
        dst.init_inline_slots::<YOUNG, _, _>(
            heap,
            |t| &mut t.values,
            Smi::new(len as i64),
            |i| M::slice_at(self.values, heap, i),
        );
    }
}

impl CustomHash for Tuple {
    fn custom_hash(&self, heap: &Heap) -> u32 {
        let mut h: u64 = 0x517c_c1b7_2722_0a95 ^ (self.len() as u64);
        for i in 0..self.len() {
            let elem_hash = Hash::key(heap, self.at(heap, i)) as u64;
            h = h.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ elem_hash;
        }
        Hash::mix(h)
    }
}

impl CustomClone for Tuple {
    fn clone_deep<'s>(
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        this: Handle<'_, Self>,
        cloner: &mut Cloner<'s>,
    ) -> Result<Handle<'s, Dynamic>, CloneError> {
        let len = this.get(heap).len();
        if len == 0 {
            return Ok(heap.known().empty_tuple.get_handle(heap, scope).erase());
        }
        let mut cloned_handles = Vec::with_capacity(len);
        for i in 0..len {
            let elem = this.get(heap).at(heap, i);
            let value = if Cloner::is_by_ref(heap, elem) {
                scope.handle(elem)
            } else {
                cloner.clone_value(heap, scope, scope.handle(elem))?
            };
            cloned_handles.push(value);
        }
        let values: Vec<Value<'_>> = cloned_handles.iter().map(|h| h.get(heap)).collect();
        let staged = scope.stage(&values);
        let cloned = heap.alloc_handle(scope, TupleInit::<Rooted<'_>>::new(staged));
        Ok(cloned.erase())
    }
}
