use crate::{
    AtomicMaybeWeakGcSlot, CallTarget, CallableInfoObject, ContextObject, EdgeVisitable,
    FunctionKind, GcSlot, Header, Heap, HeapObject, Map, MaybeWeak, NativeIndex, Object,
    ObjectKind, Smi, Tagged, Value, Visitor, WeakFixedArray,
};
use core::{alloc::Layout, sync::atomic::Ordering};
use structures::seqlock::SeqLock;

pub struct CallHit<'h> {
    pub target: Tagged<'h, Object>,
    pub info: Tagged<'h, CallableInfoObject>,
    pub context: Tagged<'h, ContextObject>,
    pub kind: FunctionKind,
}

pub enum CallProbe<'h> {
    Bytecode(CallHit<'h>),
    Native(NativeIndex),
    Miss,
}

pub enum CallRecord<'h> {
    Bytecode(Tagged<'h, CallableInfoObject>),
    Native(NativeIndex),
}

/// Shared feedback storage. Each site is a `[state, handler]` pair:
/// hole (unset), weak map + handler (mono), strong `WeakFixedArray`
/// (poly), or strong megamorphic sentinel.
///
/// Slots are atomic; pair writes use a per-vector sequence lock.
#[repr(C)]
pub struct FeedbackVector {
    pub header: Header,
    pub length: GcSlot<Smi>,
    seq: SeqLock,
    pub slots: [AtomicMaybeWeakGcSlot; 0],
}

pub struct FeedbackVectorInit {
    pub length: usize,
}

/// A coherent snapshot of one site's `[state, handler]` pair.
#[derive(Clone, Copy)]
pub struct SiteRead<'a> {
    pub state: Tagged<'a, MaybeWeak<Value>>,
    pub handler: Tagged<'a, MaybeWeak<Value>>,
}

impl FeedbackVector {
    pub fn layout_for(len: usize) -> Layout {
        let slots_layout =
            Layout::array::<AtomicMaybeWeakGcSlot>(len).expect("feedback slots layout");
        Layout::new::<Self>()
            .extend(slots_layout)
            .expect("feedback vector layout")
            .0
    }

    #[allow(clippy::len_without_is_empty)]
    #[inline(always)]
    pub fn len(&self) -> usize {
        self.length.to_smi_unchecked().value() as usize
    }

    #[inline(always)]
    fn slot(&self, i: usize) -> &AtomicMaybeWeakGcSlot {
        debug_assert!(i < self.len());
        unsafe { &*self.slots.as_ptr().add(i) }
    }

    /// Returns the current state word.
    #[inline(always)]
    pub fn read_site<'a>(&self, _heap: &'a Heap, slot: usize) -> Tagged<'a, MaybeWeak<Value>> {
        debug_assert!(slot < self.len());
        let word = self.slot(slot).load_word(Ordering::Acquire);
        // Safety: a state slot holds a Smi, the hole, or a maybe-weak word.
        unsafe { Tagged::from_maybe_weak_unchecked(Value::from_bits(word)) }
    }

    /// Returns a coherent `[state, handler]` snapshot.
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
            // Safety: feedback slots hold Smis, the hole, or maybe-weak words.
            state: unsafe { Tagged::from_maybe_weak_unchecked(Value::from_bits(state)) },
            handler: unsafe { Tagged::from_maybe_weak_unchecked(Value::from_bits(handler)) },
        }
    }

    /// Look up `map` in a polymorphic `WeakFixedArray` `[map, handler, ...]` table.
    #[inline(always)]
    pub fn find_poly_handler<'a>(
        heap: &'a Heap,
        state: Tagged<'a, MaybeWeak<Value>>,
        map: Tagged<'a, Map>,
    ) -> Option<Tagged<'a, MaybeWeak<Value>>> {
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

    /// Probe a feedback site for `map` (monomorphic or polymorphic).
    ///
    /// Lock-free: writers publish `handler` (Release) before `state` (Release)
    /// and never transition a live `Mono(A)` directly to `Mono(B)`.
    #[inline(always)]
    pub fn probe_handler<'a>(
        &self,
        heap: &'a Heap,
        slot: usize,
        map: Tagged<'a, Map>,
    ) -> Option<Tagged<'a, MaybeWeak<Value>>> {
        let state = self.read_site(heap, slot);
        if state.is_weak_ref_to(map) {
            return Some(self.read_site(heap, slot + 1));
        }
        if state.is_weak_ptr() {
            return None;
        }
        Self::find_poly_handler(heap, state, map)
    }

    /// Runs `f` with the writer lock held. `f` must not allocate, park, or
    /// panic.
    #[inline]
    pub fn write_site<T>(
        &self,
        heap: &Heap,
        slot: usize,
        f: impl FnOnce(&Heap, &AtomicMaybeWeakGcSlot, &AtomicMaybeWeakGcSlot) -> T,
    ) -> T {
        debug_assert!(slot + 1 < self.len());
        self.seq
            .write(|| f(heap, self.slot(slot), self.slot(slot + 1)))
    }

    /// Transitions an empty (hole or GC-cleared) site to monomorphic `[weak map, handler]`.
    /// Returns `false` if another writer already populated the site.
    pub fn set_mono(
        &self,
        heap: &Heap,
        slot: usize,
        map: Tagged<'_, Map>,
        handler: Tagged<'_, MaybeWeak<Value>>,
    ) -> bool {
        let host = self.tagged(heap);
        let hole = heap.known().the_hole.get(heap).erase();
        self.write_site(heap, slot, |heap, state, handler_slot| {
            let current = state.get_acquire(heap);
            if current.as_strong().is_some_and(|s| s != hole) {
                return false;
            }
            handler_slot.set_release(heap, host, handler);
            state.set_release(heap, host, map.erase().as_weak());
            true
        })
    }

    /// Replaces the handler if the state still refers to `map`.
    ///
    /// Example: a prototype-chain change invalidated the old handler.
    pub fn set_handler_if_mono(
        &self,
        heap: &Heap,
        slot: usize,
        map: Tagged<'_, Map>,
        handler: Tagged<'_, MaybeWeak<Value>>,
    ) -> bool {
        let host = self.tagged(heap);
        self.write_site(heap, slot, |heap, state, handler_slot| {
            if !state.get_acquire(heap).is_weak_ref_to(map.erase()) {
                return false;
            }
            handler_slot.set_release(heap, host, handler);
            true
        })
    }

    /// Publishes an immutable polymorphic pair array.
    pub fn set_poly(&self, heap: &Heap, slot: usize, pairs: Tagged<'_, WeakFixedArray>) {
        debug_assert!(slot < self.len());
        let host = self.tagged(heap);
        self.slot(slot).set_release(heap, host, pairs.erase());
    }

    /// Publishes the megamorphic sentinel.
    pub fn set_megamorphic(&self, heap: &Heap, slot: usize) {
        debug_assert!(slot < self.len());
        let symbol = heap.known().megamorphic_symbol.get(heap);
        let host = self.tagged(heap);
        self.slot(slot).set_release(heap, host, symbol.erase());
    }

    /// A strong map cached for an object-literal site.
    pub fn read_map<'a>(&self, heap: &'a Heap, slot: usize) -> Option<Tagged<'a, Map>> {
        let state = self.read_site(heap, slot);
        state.as_strong()?.get_as::<Map>(heap)
    }

    /// Publish the final shape of a literal site; the create handler clones
    /// it on the next execution.
    pub fn set_map(&self, heap: &Heap, slot: usize, map: Tagged<'_, Map>) {
        let host = self.tagged(heap);
        let hole = heap.known().the_hole.get(heap).erase();
        self.write_site(heap, slot, |heap, state, handler| {
            handler.set_release(heap, host, hole);
            state.set_release(heap, host, map.erase());
        });
    }

    #[inline(always)]
    pub fn probe_call<'h>(
        &self,
        heap: &'h Heap,
        slot: usize,
        callee: Tagged<'h, Value>,
    ) -> CallProbe<'h> {
        let state = self.read_site(heap, slot);
        if !state.is_weak_ptr() {
            if state == heap.known().megamorphic_symbol.get(heap) {
                return probe_call_megamorphic(heap, callee);
            }
            return CallProbe::Miss;
        }
        if !state.is_weak_ref_to(callee) {
            return CallProbe::Miss;
        }
        let Some(target) = callee.as_heap_object() else {
            return CallProbe::Miss;
        };
        let handler = self.read_site(heap, slot + 1);
        if let Some(tag) = handler.to_i64() {
            return if tag & 1 != 0 && target.map(heap).kind().is_callable() {
                CallProbe::Native(NativeIndex((tag >> 1) as usize))
            } else {
                CallProbe::Miss
            };
        }
        let Some(info_word) = handler.as_strong() else {
            return CallProbe::Miss;
        };
        let Some(info) = target.callable_info(heap) else {
            return CallProbe::Miss;
        };
        if !info.erase().ptr_eq(info_word) {
            return CallProbe::Miss;
        }
        let context_word = target.slot(heap, 1).get(heap);
        debug_assert!(context_word.get_as::<ContextObject>(heap).is_some());
        // Safety: every bytecode closure verified by `callable_info` stores its
        // `ContextObject` in slot 1.
        let context: Tagged<'h, ContextObject> = unsafe { context_word.cast() };
        let kind = FunctionKind::decode(((info.descriptor() >> 32) & 0xf) as i64);
        CallProbe::Bytecode(CallHit {
            target,
            info,
            context,
            kind,
        })
    }

    pub fn record_call(
        &self,
        heap: &Heap,
        slot: usize,
        callee: Tagged<'_, Value>,
        record: CallRecord<'_>,
    ) {
        let host = self.tagged(heap);
        let mega = heap.known().megamorphic_symbol.get(heap).erase();
        let payload = match record {
            CallRecord::Native(index) => Smi::new(1 | ((index.0 as i64) << 1))
                .into_tagged()
                .as_maybe_weak(),
            CallRecord::Bytecode(info) => info.erase().as_weak(),
        };
        self.write_site(heap, slot, |heap, state, handler_slot| {
            let cur_state = state.get_acquire(heap);
            if cur_state == mega {
                return;
            }
            let cur_handler = handler_slot.get_acquire(heap);
            let same_target = cur_state.is_weak_ref_to(callee);
            let same_info =
                matches!(record, CallRecord::Bytecode(info) if cur_handler.is_weak_ref_to(info));
            if cur_state.is_weak_ptr()
                && cur_state.as_strong().is_some()
                && !same_target
                && !same_info
            {
                state.set_release(heap, host, mega);
                return;
            }
            handler_slot.set_release(heap, host, payload);
            state.set_release(heap, host, callee.as_weak());
        });
    }
}

#[cold]
#[inline(never)]
fn probe_call_megamorphic<'h>(heap: &'h Heap, callee: Tagged<'h, Value>) -> CallProbe<'h> {
    match callee.call_target(heap) {
        Some(CallTarget::Native(index)) => CallProbe::Native(index),
        Some(CallTarget::Bytecode {
            target,
            info,
            context,
            kind,
        }) => CallProbe::Bytecode(CallHit {
            target,
            info,
            context,
            kind,
        }),
        _ => CallProbe::Miss,
    }
}

impl HeapObject for FeedbackVector {
    const KIND: ObjectKind = ObjectKind::FeedbackVector;
    type Init<'a> = FeedbackVectorInit;

    fn layout_for(config: &Self::Init<'_>) -> Layout {
        Self::layout_for(config.length)
    }

    fn init(&mut self, heap: &Heap, config: &Self::Init<'_>) {
        let host = self.tagged(heap);
        self.seq.reset();
        self.header
            .map
            .init(heap.known().feedback_vector_map.get(heap));
        self.length.set(heap, host, Smi::new(config.length as i64));
        let fill = heap.known().the_hole.get(heap).erase();
        for i in 0..config.length {
            self.slot(i).set(heap, host, fill);
        }
    }

    fn header(&self) -> &Header {
        &self.header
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
