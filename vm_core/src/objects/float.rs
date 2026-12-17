use crate::{Alloc, GcInit, GcSlot, Header, Heap, Map, RefMode, Smi, Value, gc_object};

#[gc_object]
pub struct Float {
    pub header: Header,
    pub value: f64,
}

pub struct FloatInit(pub f64);

struct FastFloatInit<'a>(&'a GcSlot<Map>, f64);

impl<M> GcInit<M> for FastFloatInit<'_> {
    type Target = Float;

    #[inline(always)]
    fn init<'h, const YOUNG: bool>(self, dst: &mut Alloc<'_, Float>, heap: &'h Heap)
    where
        M: RefMode<'h>,
    {
        if YOUNG {
            dst.header.map.init_from(self.0);
        } else {
            dst.header.map.set(heap, &*dst, self.0.get(heap));
        }
        dst.value = self.1;
    }
}

impl Float {
    #[inline]
    pub fn from_f64<'h>(heap: &'h mut Heap, f: f64) -> Value<'h> {
        if let Some(s) = Smi::from_f64(f) {
            return s.into_value();
        }
        heap.alloc(FloatInit(f)).erase()
    }

    #[inline(always)]
    pub fn try_box<'h>(heap: &'h Heap, float_map: &GcSlot<Map>, f: f64) -> Option<Value<'h>> {
        if let Some(s) = Smi::from_f64(f) {
            return Some(s.into_value());
        }
        heap.try_alloc(FastFloatInit(float_map, f))
            .map(|r| r.erase())
    }
}

impl<M> GcInit<M> for FloatInit {
    type Target = Float;

    #[inline(always)]
    fn init<'h, const YOUNG: bool>(self, dst: &mut Alloc<'_, Float>, heap: &'h Heap)
    where
        M: RefMode<'h>,
    {
        if YOUNG {
            dst.header.map.init_from(&heap.known().float_map);
        } else {
            dst.header
                .map
                .set(heap, &*dst, heap.known().float_map.get(heap));
        }
        dst.value = self.0;
    }
}
