use crate::{
    Alloc, Dynamic, GcInit, GcSlot, Header, Heap, HeapRef, Object, RefMode, RefTypes, RuntimeId,
    Smi, SyncState, ThreadId, Value, WakePortState, gc_object,
};
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU16, Ordering};
use std::sync::Arc;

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
    Starting = 5,
}

impl ThreadLifecycle {
    pub fn from_i64(value: i64) -> Self {
        match value {
            0 => Self::New,
            1 => Self::Started,
            2 => Self::Normal,
            3 => Self::Exception,
            4 => Self::Cancelled,
            5 => Self::Starting,
            _ => unreachable!("invalid thread lifecycle {value}"),
        }
    }

    pub fn is_terminated(self) -> bool {
        matches!(self, Self::Normal | Self::Exception | Self::Cancelled)
    }

    pub fn is_unstarted(self) -> bool {
        matches!(self, Self::New | Self::Starting)
    }
}

#[gc_object]
pub struct WakePortObject {
    pub header: Header,
    /// Non-owning pointer to `WakePortState`, kept alive until STW after close.
    state: AtomicPtr<WakePortState>,
}

pub struct WakePortObjectInit {
    pub state: *const WakePortState,
}

impl WakePortObject {
    #[inline(always)]
    pub fn state<'h>(&self, _heap: &'h Heap) -> Option<&'h WakePortState> {
        let ptr = self.state.load(Ordering::Acquire);
        if ptr.is_null() {
            return None;
        }
        // Safety: `ptr` comes from an `Arc<WakePortState>` kept alive in
        // `WakePortRegistry` or its STW-retired list until the next safepoint;
        // holding `&'h Heap` proves no STW pause can run for `'h`.
        Some(unsafe { &*ptr })
    }

    #[inline(always)]
    pub fn state_arc(&self, _heap: &Heap) -> Option<Arc<WakePortState>> {
        let ptr = self.state.load(Ordering::Acquire);
        if ptr.is_null() {
            return None;
        }
        // Safety: same as `state`; strong count is >= 1 until the next STW pause.
        unsafe {
            Arc::increment_strong_count(ptr);
            Some(Arc::from_raw(ptr))
        }
    }

    pub fn take_state_ptr(&self) -> Option<*const WakePortState> {
        let ptr = self.state.swap(ptr::null_mut(), Ordering::AcqRel);
        (!ptr.is_null()).then_some(ptr.cast_const())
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
        dst.state = AtomicPtr::new(self.state.cast_mut());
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
    cancelled: AtomicBool,
    /// Non-owning pointer to `SyncState`, kept alive until STW after finish.
    sync: AtomicPtr<SyncState>,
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

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub fn set_cancelled(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    #[inline(always)]
    pub fn sync<'h>(&self, _heap: &'h Heap) -> Option<&'h SyncState> {
        let ptr = self.sync.load(Ordering::Acquire);
        if ptr.is_null() {
            return None;
        }
        // Safety: `ptr` comes from an `Arc<SyncState>` kept alive in
        // `ThreadRegistry` or its STW-retired list until the next safepoint;
        // holding `&'h Heap` proves no STW pause can run for `'h`.
        Some(unsafe { &*ptr })
    }

    #[inline(always)]
    pub fn sync_arc(&self, _heap: &Heap) -> Option<Arc<SyncState>> {
        let ptr = self.sync.load(Ordering::SeqCst);
        if ptr.is_null() {
            return None;
        }
        // Safety: same as `sync`; strong count is >= 1 until the next STW pause.
        unsafe {
            Arc::increment_strong_count(ptr);
            Some(Arc::from_raw(ptr))
        }
    }

    pub fn set_sync_ptr(&self, sync: &Arc<SyncState>) {
        self.sync
            .store(Arc::as_ptr(sync).cast_mut(), Ordering::SeqCst);
    }

    pub fn clear_sync_ptr(&self) {
        self.sync.store(ptr::null_mut(), Ordering::Release);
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
        dst.cancelled = AtomicBool::new(false);
        dst.sync = AtomicPtr::new(ptr::null_mut());
        dst.outcome.clear(heap);
        dst.wake_port.clear(heap);
    }
}
