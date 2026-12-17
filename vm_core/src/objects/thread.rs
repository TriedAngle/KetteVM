use crate::{
    Alloc, Dynamic, GcInit, GcSlot, Heap, Object, RefMode, RefTypes, RuntimeId, Smi, Value,
    gc_object,
};
use core::sync::atomic::{AtomicU16, Ordering};

/// Guest-visible thread kind.
#[repr(i64)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ThreadKind {
    Platform = 0,
    Virtual = 1,
}

impl ThreadKind {
    pub fn from_i64(value: i64) -> Self {
        match value {
            0 => Self::Platform,
            1 => Self::Virtual,
            _ => unreachable!("invalid thread kind {value}"),
        }
    }
}

/// Thread lifecycle state.
#[repr(i64)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ThreadStatus {
    New = 0,
    Ready = 1,
    Running = 2,
    Blocked = 3,
    Terminated = 4,
}

impl ThreadStatus {
    pub fn from_i64(value: i64) -> Self {
        match value {
            0 => Self::New,
            1 => Self::Ready,
            2 => Self::Running,
            3 => Self::Blocked,
            4 => Self::Terminated,
            _ => unreachable!("invalid thread state {value}"),
        }
    }

    pub fn is_alive(self) -> bool {
        matches!(self, Self::Ready | Self::Running | Self::Blocked)
    }
}

/// Guest-facing thread object.
#[gc_object(base = base)]
pub struct ThreadObject {
    pub base: Object,
    /// Stable guest id; also the VM thread-state key.
    pub tid: Smi,
    /// Platform or virtual.
    pub kind: Smi,
    pub target: GcSlot<Dynamic>,
    pub name: GcSlot<Dynamic>,
    pub state: GcSlot<Smi>,
    /// Interrupt flag.
    pub interrupted: GcSlot<Smi>,
    runtime: AtomicU16,
    pub exception: GcSlot<Option<Dynamic>>,
}

pub struct ThreadObjectInit<M: RefTypes> {
    pub kind: ThreadKind,
    pub target: M::Ref<Dynamic>,
    pub name: M::Ref<Dynamic>,
    pub state: ThreadStatus,
    pub tid: i64,
}

impl ThreadObject {
    pub fn target<'a>(&self, heap: &'a Heap) -> Value<'a> {
        self.target.get(heap)
    }

    pub fn name<'a>(&self, heap: &'a Heap) -> Value<'a> {
        self.name.get(heap)
    }

    pub fn tid(&self, _heap: &Heap) -> i64 {
        self.tid.value()
    }

    pub fn kind(&self, _heap: &Heap) -> ThreadKind {
        ThreadKind::from_i64(self.kind.value())
    }

    pub fn is_virtual(&self, heap: &Heap) -> bool {
        self.kind(heap) == ThreadKind::Virtual
    }

    pub fn state(&self, _heap: &Heap) -> ThreadStatus {
        ThreadStatus::from_i64(self.state.load_smi_acquire().value())
    }

    pub fn set_state(&self, state: ThreadStatus) {
        self.state.set_smi_release(Smi::new(state as i64));
    }

    pub fn is_alive(&self, heap: &Heap) -> bool {
        self.state(heap).is_alive()
    }

    pub fn is_interrupted(&self, _heap: &Heap) -> bool {
        self.interrupted.load_smi_acquire().value() != 0
    }

    pub fn set_interrupted(&self, interrupted: bool) {
        self.interrupted
            .set_smi_release(Smi::new(interrupted as i64));
    }

    pub fn runtime(&self) -> Option<RuntimeId> {
        match self.runtime.load(Ordering::Acquire) {
            u16::MAX => None,
            id => Some(RuntimeId(id)),
        }
    }

    pub fn set_runtime(&self, runtime: RuntimeId) {
        self.runtime.store(runtime.0, Ordering::Release);
    }

    pub fn exception<'a>(&self, heap: &'a Heap) -> Option<Value<'a>> {
        self.exception.get_acquire(heap)
    }

    pub fn set_exception(&self, heap: &Heap, exception: Value<'_>) {
        self.exception.set_release(heap, self, Some(exception));
    }

    pub fn clear_exception(&self, heap: &Heap) {
        self.exception.clear_release(heap);
    }
}

impl<M: RefTypes> GcInit<M> for ThreadObjectInit<M> {
    type Target = ThreadObject;

    fn init<'h, const YOUNG: bool>(self, dst: &mut Alloc<'_, ThreadObject>, heap: &'h Heap)
    where
        M: RefMode<'h>,
    {
        let map = heap.known().thread_object_map.get(heap);
        let empty = heap.known().empty_fixed_array.get(heap);
        dst.base.init_fields::<YOUNG>(heap, map, empty, empty, 0);
        dst.tid = Smi::new(self.tid);
        dst.kind = Smi::new(self.kind as i64);
        dst.target
            .write_init::<YOUNG>(heap, &*dst, M::get(self.target, heap));
        dst.name
            .write_init::<YOUNG>(heap, &*dst, M::get(self.name, heap));
        dst.state.set_smi(Smi::new(self.state as i64));
        dst.interrupted.set_smi(Smi::new(0));
        dst.runtime = AtomicU16::new(u16::MAX);
        dst.exception.clear(heap);
    }
}
