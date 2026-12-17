use crate::{
    AtomicGcSlot, Dynamic, EdgeVisitable, GcAlloc, GcObject, GcSlot, Handle, Header, Heap, Map,
    Object, ObjectVtable, RuntimeId, Smi, Value, Visitor,
};
use core::alloc::Layout;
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
#[repr(C)]
pub struct ThreadObject {
    pub base: Object,
    /// Stable guest id; also the VM thread-state key.
    pub tid: Smi,
    /// Platform or virtual.
    pub kind: Smi,
    pub target: GcSlot<Dynamic>,
    pub name: GcSlot<Dynamic>,
    pub state: AtomicGcSlot<Smi>,
    /// Interrupt flag.
    pub interrupted: AtomicGcSlot<Smi>,
    runtime: AtomicU16,
    pub exception: AtomicGcSlot<Option<Dynamic>>,
}

pub struct ThreadObjectInit<'a> {
    pub kind: ThreadKind,
    pub target: Handle<'a, Dynamic>,
    pub name: Handle<'a, Dynamic>,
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
        self.state.store_smi(Smi::new(state as i64));
    }

    pub fn is_alive(&self, heap: &Heap) -> bool {
        self.state(heap).is_alive()
    }

    pub fn is_interrupted(&self, _heap: &Heap) -> bool {
        self.interrupted.load_smi_acquire().value() != 0
    }

    pub fn set_interrupted(&self, interrupted: bool) {
        self.interrupted.store_smi(Smi::new(interrupted as i64));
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
        self.exception.get(heap)
    }

    pub fn set_exception(&self, heap: &Heap, exception: Value<'_>) {
        self.exception.set(heap, self, Some(exception));
    }

    pub fn clear_exception(&self, heap: &Heap) {
        self.exception.clear(heap);
    }
}

static THREAD_OBJECT_VTABLE: ObjectVtable =
    ObjectVtable::new::<ThreadObject>("ThreadObject", Some(Layout::new::<ThreadObject>()));

unsafe impl GcObject for ThreadObject {
    #[inline(always)]
    fn matches_map(map: &Map) -> bool {
        core::ptr::eq(map.vtable(), &THREAD_OBJECT_VTABLE)
    }

    fn header(&self) -> &Header {
        &self.base.header
    }
}

impl GcAlloc for ThreadObject {
    type Init<'a> = ThreadObjectInit<'a>;
    const VTABLE: &'static ObjectVtable = &THREAD_OBJECT_VTABLE;

    fn layout_for(_config: &Self::Init<'_>) -> Layout {
        Layout::new::<Self>()
    }

    fn init(&mut self, heap: &Heap, config: &Self::Init<'_>) {
        let map = heap.known().thread_object_map.get(heap);
        let empty = heap.known().empty_fixed_array.get(heap);
        self.base.init_fields(heap, map, empty, empty, 0);
        self.tid = Smi::new(config.tid);
        self.kind = Smi::new(config.kind as i64);
        self.target.set(heap, &*self, config.target.get(heap));
        self.name.set(heap, &*self, config.name.get(heap));
        self.state.store_smi(Smi::new(config.state as i64));
        self.interrupted.store_smi(Smi::new(0));
        self.runtime = AtomicU16::new(u16::MAX);
        self.exception = unsafe { AtomicGcSlot::from_raw(heap.known().the_hole.raw()) };
    }

    fn layout(&self) -> Layout {
        Layout::new::<Self>()
    }
}

impl EdgeVisitable for ThreadObject {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        self.base.visit_edges(visitor);
        visitor.visit(self.target.as_raw());
        visitor.visit(self.name.as_raw());
        visitor.visit_atomic(self.exception.as_raw());
    }
}
