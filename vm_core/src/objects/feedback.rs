use crate::{
    AtomicGcSlot, CallableInfoObject, Code, ContextObject, Dynamic, EdgeVisitable, FunctionDataVal,
    GcAlloc, GcObject, Header, Heap, HeapRef, Map, MaybeWeak, MaybeWeakVal, NativeIndex, Object,
    ObjectVtable, RawValue, RuntimeId, Smi, Value, Visitor, WeakFixedArray,
};
use core::{alloc::Layout, sync::atomic::Ordering};
use structures::seqlock::SeqLock;

pub struct CallHit<'h> {
    pub target: HeapRef<'h, Object>,
    pub info: HeapRef<'h, CallableInfoObject>,
    pub context: HeapRef<'h, ContextObject>,
    pub code: HeapRef<'h, Code>,
}

pub enum CallProbe<'h> {
    Bytecode(CallHit<'h>),
    Native(NativeIndex),
    Miss,
}

pub enum CallRecord<'h> {
    Bytecode(HeapRef<'h, CallableInfoObject>),
    Native(NativeIndex),
}

/// Shared feedback storage. Each site is a `[state, handler]` pair:
/// hole (unset), weak map + handler (mono), strong `WeakFixedArray`
/// (poly), or strong megamorphic sentinel.
#[repr(C)]
pub struct FeedbackVector {
    pub header: Header,
    pub length: Smi,
    seq: SeqLock,
    pub slots: [AtomicGcSlot<MaybeWeak<Dynamic>>; 0],
}

pub struct FeedbackVectorInit {
    pub length: usize,
}

#[derive(Clone, Copy)]
pub struct SiteRead<'a> {
    pub state: MaybeWeakVal<'a, Dynamic>,
    pub handler: MaybeWeakVal<'a, Dynamic>,
}

impl FeedbackVector {
    pub fn layout_for(len: usize) -> Layout {
        let slots_layout =
            Layout::array::<AtomicGcSlot<MaybeWeak<Dynamic>>>(len).expect("feedback slots layout");
        Layout::new::<Self>()
            .extend(slots_layout)
            .expect("feedback vector layout")
            .0
    }

    #[allow(clippy::len_without_is_empty)]
    #[inline(always)]
    pub fn len(&self) -> usize {
        self.length.value() as usize
    }

    #[inline(always)]
    fn slot(&self, i: usize) -> &AtomicGcSlot<MaybeWeak<Dynamic>> {
        debug_assert!(i < self.len());
        unsafe { &*self.slots.as_ptr().add(i) }
    }

    #[inline(always)]
    pub fn read_site<'a>(&self, heap: &'a Heap, slot: usize) -> MaybeWeakVal<'a, Dynamic> {
        debug_assert!(slot < self.len());
        self.slot(slot).get(heap)
    }

    #[inline(always)]
    pub fn read_pair<'a>(&self, _heap: &'a Heap, slot: usize) -> SiteRead<'a> {
        debug_assert!(slot + 1 < self.len());
        let (state, handler) = self.seq.read(|| {
            (
                self.slot(slot).load_word(Ordering::Relaxed),
                self.slot(slot + 1).load_word(Ordering::Relaxed),
            )
        });
        SiteRead {
            state: unsafe { MaybeWeakVal::from_raw_unchecked(RawValue::from_bits(state)) },
            handler: unsafe { MaybeWeakVal::from_raw_unchecked(RawValue::from_bits(handler)) },
        }
    }

    #[inline(always)]
    pub fn find_poly_handler<'a>(
        heap: &'a Heap,
        state: MaybeWeakVal<'a, Dynamic>,
        map: HeapRef<'a, Map>,
    ) -> Option<MaybeWeakVal<'a, Dynamic>> {
        let pairs = state.as_strong()?.get_as::<WeakFixedArray>(heap)?;
        let len = pairs.len();
        let mut i = 0;
        while i + 1 < len {
            if pairs.get(heap, i).is_weak_ref_to(map) {
                return Some(pairs.get(heap, i + 1));
            }
            i += 2;
        }
        None
    }

    #[inline(always)]
    pub fn probe_handler<'a>(
        &self,
        heap: &'a Heap,
        slot: usize,
        map: HeapRef<'a, Map>,
    ) -> Option<MaybeWeakVal<'a, Dynamic>> {
        let state = self.read_site(heap, slot);
        if state.is_weak_ref_to(map) {
            return Some(self.read_site(heap, slot + 1));
        }
        if state.is_weak_ptr() {
            return None;
        }
        Self::find_poly_handler(heap, state, map)
    }

    #[inline]
    pub fn write_site<T>(
        &self,
        heap: &Heap,
        slot: usize,
        f: impl FnOnce(&Heap, &AtomicGcSlot<MaybeWeak<Dynamic>>, &AtomicGcSlot<MaybeWeak<Dynamic>>) -> T,
    ) -> T {
        debug_assert!(slot + 1 < self.len());
        self.seq
            .write(|| f(heap, self.slot(slot), self.slot(slot + 1)))
    }

    pub fn set_mono(
        &self,
        heap: &Heap,
        slot: usize,
        map: HeapRef<'_, Map>,
        handler: MaybeWeakVal<'_, Dynamic>,
    ) -> bool {
        let hole = heap.known().the_hole.get(heap);
        self.write_site(heap, slot, |heap, state, handler_slot| {
            let current = state.get(heap);
            if current.as_strong().is_some_and(|s| s != hole) {
                return false;
            }
            handler_slot.set(heap, self, handler);
            state.set(heap, self, map.erase().as_weak());
            true
        })
    }

    pub fn set_handler_if_mono(
        &self,
        heap: &Heap,
        slot: usize,
        map: HeapRef<'_, Map>,
        handler: MaybeWeakVal<'_, Dynamic>,
    ) -> bool {
        self.write_site(heap, slot, |heap, state, handler_slot| {
            if !state.get(heap).is_weak_ref_to(map) {
                return false;
            }
            handler_slot.set(heap, self, handler);
            true
        })
    }

    pub fn set_poly(&self, heap: &Heap, slot: usize, pairs: HeapRef<'_, WeakFixedArray>) {
        debug_assert!(slot < self.len());
        self.slot(slot)
            .set(heap, self, pairs.erase().as_maybe_weak());
    }

    #[inline(always)]
    pub fn is_megamorphic(&self, heap: &Heap, slot: usize) -> bool {
        self.read_site(heap, slot).raw() == heap.known().megamorphic_symbol.raw()
    }

    pub fn set_megamorphic(&self, heap: &Heap, slot: usize) {
        debug_assert!(slot < self.len());
        let symbol = heap.known().megamorphic_symbol.get(heap);
        self.slot(slot)
            .set(heap, self, symbol.erase().as_maybe_weak());
    }

    pub fn read_map<'a>(&self, heap: &'a Heap, slot: usize) -> Option<HeapRef<'a, Map>> {
        self.read_site(heap, slot).as_strong()?.get_as::<Map>(heap)
    }

    pub fn set_map(&self, heap: &Heap, slot: usize, map: HeapRef<'_, Map>) {
        let hole = heap.known().the_hole.get(heap).erase().as_maybe_weak();
        self.write_site(heap, slot, |heap, state, handler| {
            handler.set(heap, self, hole);
            state.set(heap, self, map.erase().as_maybe_weak());
        });
    }

    #[inline(always)]
    pub fn probe_call<'h>(
        &self,
        heap: &'h Heap,
        slot: usize,
        callee: Value<'h>,
        caller_runtime: RuntimeId,
    ) -> CallProbe<'h> {
        let state = self.read_site(heap, slot);
        if !state.is_weak_ptr() {
            if state.raw() == heap.known().megamorphic_symbol.raw() {
                return probe_call_megamorphic(heap, callee, caller_runtime);
            }
            return CallProbe::Miss;
        }
        if !state.is_weak_ref_to(callee) {
            return CallProbe::Miss;
        }
        let Some(any) = callee.as_heap_object() else {
            return CallProbe::Miss;
        };
        // Safety: `record_call` only caches `Object` callables.
        let target = unsafe { any.cast_unchecked::<Object>() };
        let handler = self.read_site(heap, slot + 1);
        if let Some(tag) = handler.to_i64() {
            return if tag & 1 != 0 && target.map(heap).kind().is_callable() {
                CallProbe::Native(NativeIndex((tag >> 1) as usize))
            } else {
                CallProbe::Miss
            };
        }
        let Some(info_obj) = handler.as_strong().and_then(|v| v.as_heap_object()) else {
            return CallProbe::Miss;
        };
        debug_assert!(info_obj.is::<CallableInfoObject>(heap));
        // Safety: `record_call` only caches weak `CallableInfoObject` handlers for
        // same-runtime, non-class-constructor `Object` bytecode closures.
        let info = unsafe { info_obj.cast_unchecked::<CallableInfoObject>() };
        debug_assert!(target.callable_info(heap).is_some_and(|i| i.ptr_eq(info)));
        debug_assert!(!info.function_kind().is_class_constructor());
        let Some(code) = info.code(heap) else {
            return CallProbe::Miss;
        };
        debug_assert_eq!(code.runtime(), caller_runtime);
        let Some(context_obj) = target.slots(heap).at(heap, 1).as_heap_object() else {
            return CallProbe::Miss;
        };
        debug_assert!(context_obj.is::<ContextObject>(heap));
        let context = unsafe { context_obj.cast_unchecked::<ContextObject>() };
        CallProbe::Bytecode(CallHit {
            target,
            info,
            context,
            code,
        })
    }

    pub fn record_call(&self, heap: &Heap, slot: usize, callee: Value<'_>, record: CallRecord<'_>) {
        let mega = heap.known().megamorphic_symbol.get(heap).erase();
        let payload = match record {
            CallRecord::Native(index) => MaybeWeakVal::from(Smi::new(1 | ((index.0 as i64) << 1))),
            CallRecord::Bytecode(info) => info.erase().as_weak(),
        };
        self.write_site(heap, slot, |heap, state, handler_slot| {
            let cur_state = state.get(heap);
            if cur_state == mega {
                return;
            }
            let cur_handler = handler_slot.get(heap);
            let same_target = cur_state.is_weak_ref_to(callee);
            let same_info =
                matches!(record, CallRecord::Bytecode(info) if cur_handler.is_weak_ref_to(info));
            if cur_state.is_weak_ptr()
                && cur_state.as_strong().is_some()
                && !same_target
                && !same_info
            {
                state.set(heap, self, mega.as_maybe_weak());
                return;
            }
            handler_slot.set(heap, self, payload);
            state.set(heap, self, callee.as_weak());
        });
    }
}

/// Fast leaf megamorphic probe for plain same-runtime `Object` callables.
/// Rare cases (proxies, bound functions, callable parents, CValues, class
/// constructors, cross-runtime callees) return `CallProbe::Miss` so cold
/// `call_target_miss` handles them without pulling `bl` calls into hot call handlers.
#[inline(always)]
fn probe_call_megamorphic<'h>(
    heap: &'h Heap,
    callee: Value<'h>,
    caller_runtime: RuntimeId,
) -> CallProbe<'h> {
    let Some(any) = callee.as_heap_object() else {
        return CallProbe::Miss;
    };
    let kind = any.map(heap).kind();
    if !kind.is_callable() || kind.is_proxy() || kind.is_bound() || kind.is_custom_callable() {
        return CallProbe::Miss;
    }
    // Safety: non-proxy, non-custom callables are `Object`-laid-out.
    let target = unsafe { any.cast_unchecked::<Object>() };
    let slots = target.slots(heap);
    let Some(info_obj) = slots.at(heap, 0).as_heap_object() else {
        return CallProbe::Miss;
    };
    debug_assert!(info_obj.is::<CallableInfoObject>(heap));
    let info = unsafe { info_obj.cast_unchecked::<CallableInfoObject>() };
    match info.function_data(heap) {
        FunctionDataVal::Native(index) => CallProbe::Native(index),
        FunctionDataVal::Code(code) => {
            if info.is_class_constructor() || code.runtime() != caller_runtime {
                return CallProbe::Miss;
            }
            let Some(context_obj) = slots.at(heap, 1).as_heap_object() else {
                return CallProbe::Miss;
            };
            debug_assert!(context_obj.is::<ContextObject>(heap));
            let context = unsafe { context_obj.cast_unchecked::<ContextObject>() };
            CallProbe::Bytecode(CallHit {
                target,
                info,
                context,
                code,
            })
        }
    }
}

static FEEDBACK_VECTOR_VTABLE: ObjectVtable =
    ObjectVtable::new::<FeedbackVector>("FeedbackVector", None);

unsafe impl GcObject for FeedbackVector {
    #[inline(always)]
    fn matches_map(map: &Map) -> bool {
        core::ptr::eq(map.vtable(), &FEEDBACK_VECTOR_VTABLE)
    }

    fn header(&self) -> &Header {
        &self.header
    }
}

impl GcAlloc for FeedbackVector {
    type Init<'a> = FeedbackVectorInit;
    const VTABLE: &'static ObjectVtable = &FEEDBACK_VECTOR_VTABLE;

    fn layout_for(config: &Self::Init<'_>) -> Layout {
        Self::layout_for(config.length)
    }

    fn init(&mut self, heap: &Heap, config: &Self::Init<'_>) {
        self.seq.reset();
        self.header
            .map
            .init_value(heap.known().feedback_vector_map.get(heap));
        self.length = Smi::new(config.length as i64);
        let fill = heap.known().the_hole.get(heap).erase().as_maybe_weak();
        for i in 0..config.length {
            self.slot(i).set_relaxed(heap, &*self, fill);
        }
    }

    fn layout(&self) -> Layout {
        Self::layout_for(self.len())
    }
}

impl EdgeVisitable for FeedbackVector {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        visitor.visit_atomic(self.header.map.as_raw());
        for i in 0..self.len() {
            visitor.visit_atomic(self.slot(i).as_raw());
        }
    }
}
