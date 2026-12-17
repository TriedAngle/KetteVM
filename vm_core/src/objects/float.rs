use crate::{GcInit, Header, Heap, RefMode, Smi, Value, gc_object};

#[gc_object]
pub struct Float {
    pub header: Header,
    pub value: f64,
}

pub struct FloatInit(pub f64);

impl Float {
    #[inline]
    pub fn from_f64<'h>(heap: &'h mut Heap, f: f64) -> Value<'h> {
        if let Some(s) = Smi::from_f64(f) {
            return s.into_value();
        }
        heap.alloc(FloatInit(f)).erase()
    }
}

impl<M> GcInit<M> for FloatInit {
    type Target = Float;

    #[inline(always)]
    fn init<'h, const YOUNG: bool>(self, dst: &mut Float, heap: &'h Heap)
    where
        M: RefMode<'h>,
    {
        dst.header
            .map
            .write_init::<YOUNG>(heap, &*dst, heap.known().float_map.get(heap));
        dst.value = self.0;
    }
}
