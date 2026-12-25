use crate::{
    Alloc, Dynamic, GcInit, GcSlot, Header, Heap, HeapRef, Object, RefMode, RefTypes, RuntimeId,
    Smi, ThreadId, Value, gc_object,
};
use core::sync::atomic::{AtomicI64, AtomicU16, Ordering};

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

/// Terminal/startup lifecycle (live scheduling state lives on `SyncState`).
#[repr(i64)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ThreadLifecycle {
    New = 0,
    Started = 1,
    Normal = 2,
    Exception = 3,
    Cancelled = 4,
}

impl ThreadLifecycle {
    pub fn from_i64(value: i64) -> Self {
        match value {
            0 => Self::New,
            1 => Self::Started,
            2 => Self::Normal,
            3 => Self::Exception,
            4 => Self::Cancelled,
            _ => unreachable!("invalid thread lifecycle {value}"),
        }
    }

    pub fn is_terminated(self) -> bool {
        matches!(self, Self::Normal | Self::Exception | Self::Cancelled)
    }
}

#[gc_object]
pub struct WakePortObject {
    pub header: Header,
    /// Slot in `WakePortRegistry`, or `-1` when closed.
    pub slot: AtomicI64,
}

pub struct WakePortObjectInit {
    pub slot: usize,
}

impl WakePortObject {
    pub fn slot(&self) -> Option<usize> {
        let value = self.slot.load(Ordering::Acquire);
        (value >= 0).then_some(value as usize)
    }

    pub fn take_slot(&self) -> Option<usize> {
        let value = self.slot.swap(-1, Ordering::AcqRel);
        (value >= 0).then_some(value as usize)
    }
}

impl<M> GcInit<M> for WakePortObjectInit {
    type Target = WakePortObject;

    #[inline]
    fn init<'h, const YOUNG: bool>(self, dst: &mut Alloc<'_, WakePortObject>, heap: &'h Heap)
    where
        M: RefMode<'h>,
    {
        dst.header
            .map
            .init_value(heap.known().wake_port_map.get(heap));
        dst.slot.store(self.slot as i64, Ordering::Release);
    }
}

#[gc_object(base = base)]
pub struct ThreadObject {
    pub base: Object,
    pub tid: ThreadId,
    pub kind: Smi,
    pub target: GcSlot<Dynamic>,
    pub name: GcSlot<Dynamic>,
    pub lifecycle: GcSlot<Smi>,
    runtime: AtomicU16,
    /// Return value when `lifecycle == Normal`, or thrown value when `Exception`.
    pub outcome: GcSlot<Option<Dynamic>>,
    pub wake_port: GcSlot<Option<WakePortObject>>,
}

pub struct ThreadObjectInit<M: RefTypes> {
    pub kind: ThreadKind,
    pub target: M::Ref<Dynamic>,
    pub name: M::Ref<Dynamic>,
    pub lifecycle: ThreadLifecycle,
    pub tid: ThreadId,
}

impl ThreadObject {
    pub fn target<'a>(&self, heap: &'a Heap) -> Value<'a> {
        self.target.get(heap)
    }

    pub fn name<'a>(&self, heap: &'a Heap) -> Value<'a> {
        self.name.get(heap)
    }

    pub fn tid(&self) -> ThreadId {
        self.tid
    }

    pub fn kind(&self) -> ThreadKind {
        ThreadKind::from_i64(self.kind.value())
    }

    pub fn is_virtual(&self) -> bool {
        self.kind() == ThreadKind::Virtual
    }

    pub fn lifecycle(&self) -> ThreadLifecycle {
        ThreadLifecycle::from_i64(self.lifecycle.load_smi_acquire().value())
    }

    pub fn set_lifecycle(&self, lifecycle: ThreadLifecycle) {
        self.lifecycle.set_smi_release(Smi::new(lifecycle as i64));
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

    pub fn result<'a>(&self, heap: &'a Heap) -> Option<Value<'a>> {
        (self.lifecycle() == ThreadLifecycle::Normal)
            .then(|| self.outcome.get_acquire(heap))
            .flatten()
    }

    pub fn exception<'a>(&self, heap: &'a Heap) -> Option<Value<'a>> {
        (self.lifecycle() == ThreadLifecycle::Exception)
            .then(|| self.outcome.get_acquire(heap))
            .flatten()
    }

    pub fn set_outcome(&self, heap: &Heap, value: Value<'_>) {
        self.outcome.set_release(heap, self, Some(value));
    }

    pub fn wake_port<'a>(&self, heap: &'a Heap) -> Option<HeapRef<'a, WakePortObject>> {
        self.wake_port.get_acquire(heap)
    }

    pub fn set_wake_port(&self, heap: &Heap, port: Option<HeapRef<'_, WakePortObject>>) {
        match port {
            Some(port) => self.wake_port.set_release(heap, self, Some(port)),
            None => self.wake_port.clear_release(heap),
        }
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
        dst.tid = self.tid;
        dst.kind = Smi::new(self.kind as i64);
        dst.target
            .write_init::<YOUNG>(heap, &*dst, M::get(self.target, heap));
        dst.name
            .write_init::<YOUNG>(heap, &*dst, M::get(self.name, heap));
        dst.lifecycle.set_smi(Smi::new(self.lifecycle as i64));
        dst.runtime = AtomicU16::new(u16::MAX);
        dst.outcome.clear(heap);
        dst.wake_port.clear(heap);
    }
}
