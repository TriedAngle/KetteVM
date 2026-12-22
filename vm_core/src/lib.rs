extern crate self as vm_core;

use core::{
    cell::{Cell as StdCell, RefCell},
    marker::PhantomData,
    ops::Deref,
};
use handle::{HandleData, RootRegistry};
use mailbox::{LocalMailbox, OuterMailbox};
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::time::{Duration, Instant};
use std::{
    sync::Arc,
    sync::Condvar,
    sync::Mutex,
    sync::OnceLock,
    sync::Weak,
    sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU32, AtomicUsize, Ordering},
};

pub mod access;
pub mod api;
pub mod bootstrap;
pub mod cloning;
pub mod compare;
pub mod convert;
pub mod errors;
pub mod exotic;
pub mod handle;
pub mod heap;
pub mod ic;
pub mod interner;
pub mod interpreter;
pub mod intrinsics;
#[cfg(feature = "jit")]
pub mod jit;
pub mod language;
pub mod lookup;
pub mod mailbox;
pub mod materialize;
pub mod native;
pub mod objects;
pub mod prototype;
pub mod proxy;
pub mod realm;
pub mod source;
pub mod stack;
pub mod stub_cache;
pub mod threading;
pub mod tools;
pub mod transition;
pub mod value;

pub use objects::descriptor::{PartialDescriptor, PropertyDescriptor};
pub use objects::object::SetApplied;
pub use objects::script_context::GlobalLexicalProbe;
pub use objects::string;

pub use access::{
    AddOwnOutcome, DefineRequest, GetRequest, MissMode, ParentMode, SetRequest, StoreSemantics,
};
pub use api::{
    EntryFn, ErasedRuntimeState, Interpreter, RUNTIME_SLOTS, ResumeFn, Runtime, RuntimeId,
};
pub use bootstrap::{WellKnown, WellKnownStrings};
pub use cloning::{CloneError, Cloner};
pub use compare::Compare;
pub use convert::{Convert, Hint, WrapperKind};
pub use errors::{ErrorKind, Errors, VmError};
pub use handle::{GlobalHandle, Handle, HandleScope, HandleSlice, WeakHandle};

/// Marker indicating a pending guest exception on the current thread.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct Thrown;

impl core::fmt::Display for Thrown {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("uncaught guest exception")
    }
}

impl std::error::Error for Thrown {}

/// Runtime setup failure.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct SetupError;

impl core::fmt::Display for SetupError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("VM runtime setup failed")
    }
}

impl std::error::Error for SetupError {}

/// VM operation result (`Err(Thrown)` signals a pending exception).
pub type Result<T, E = Thrown> = core::result::Result<T, E>;
pub use heap::{EdgeVisitable, GcSlot, GlobalHeap, Heap, Register};
pub use interner::StringInterner;
pub use interpreter::{Acc, Ctx, Ops, Regs, Unwind};
#[cfg(feature = "jit")]
pub use jit::{JIT_CALL_THRESHOLD, JIT_LOOP_THRESHOLD, JitCode, JitEntry, JitEntryState, JitState};
pub use language::LanguageMode;

pub use ic::{InlineCache, LoadProbe, LoadRecord, Site, StoreKind, StoreOp, StoreProbe};
pub use intrinsics::VmCore;
pub use lookup::{
    Hit, LoadFeedback, Lookup, LookupMode, PropertyHit, PropertyKind, PropertyLocation,
    StoreFeedback, StoreOutcome,
};
pub use mailbox::{IntoSharedValue, Mailbox, SendTarget, WaitOutcome};
pub use native::{CallInfo, HostCtx, NativeFn, NativeIndex, NativeRegistry};
pub use objects::{
    AccessorInfo, AccessorInfoInit, AccessorPair, AccessorPairInit, Alloc, ArgumentsCreate, Array,
    Atom, AtomInit, AtomicI64Object, AtomicI64ObjectInit, AtomicRefObject, AtomicRefObjectInit,
    BindingMode, CallHit, CallProbe, CallRecord, CallTarget, CallableInfoInit, CallableInfoObject,
    Cell, CellInit, ClearedWeakArrayInit, Code, CodeInit, ContextInit, ContextObject,
    CustomCallable, CustomClone, CustomHash, DataHandler, DataHandlerInit, DenseString,
    DenseStringInit, Direct, ElementsKind, Encoding, ExternalString, ExternalStringInit,
    FeedbackVector, FeedbackVectorInit, FixedArray, FixedArrayInit, FixedByteArray,
    FixedByteArrayInit, FixedLayout, Float, FloatInit, FunctionData, FunctionDataVal, FunctionKind,
    GcAlloc, GcInit, GlobalLexicalBinding, HandlerEntry, HandlerEntryInit, HandlerTable,
    HandlerTableInit, Hash, Header, HoleArrayInit, HoleWeakArrayInit, INFO_GLOBAL, INFO_MODE_MASK,
    IdentityHash, InlineArray, InlineLen, Key, Map, MapInit, MapKind, NameDictionary,
    NameDictionaryInit, NameToIndexHashTable, NameToIndexHashTableInit, NumberDictionary,
    NumberDictionaryInit, Object, ObjectInit, ObjectVtable, PrototypeInfo, PrototypeInfoInit,
    ProxyInit, ProxyObject, RefMode, RefTypes, Rooted, ScopeFlags, ScopeInfo, ScopeInfoInit,
    ScriptContextTable, ScriptContextTableInit, SiteRead, SlotDescriptor, SlotFlags, StringData,
    StringOwn, StringRef, Symbol, SymbolInit, ThreadKind, ThreadObject, ThreadObjectInit,
    ThreadStatus, TransitionArray, TypedArrayInit, Utf8String, Utf8StringInit, WeakFixedArray,
    gc_object,
};
pub use prototype::{ChainGuard, Prototype};
pub use proxy::Proxy;
pub use realm::{PrimitiveKind, Realm};
pub use source::{SourceFunction, SourceUnit};
pub use stack::{Args, Callee, FrameMeta, MAX_STACK_SLOTS, RUST_STACK_BUDGET, Stack};
pub use tools::{KetteTools, Termination};
pub use transition::{Edit, Resolved, Row, Slots, Transition};
pub use value::{
    Dynamic, GcObject, GcType, HeapObject, HeapRef, IntoRoot, MaybeWeak, MaybeWeakVal, Name,
    PTR_BIT, RawValue, Rootable, STRONG_PTR, SlotName, Smi, StrongPayload, TAG_MASK, TAG_SMI,
    Value, WEAK_BIT, WEAK_PTR, WithMap, Word, WriteHost,
};

pub use heap_api::{
    AllocError, AllocSpace, CellRef, GcHost, HeapBackend, HeapPtr, HeapStats, LocalHeap,
    ObjectAddr, RawCell, SharedHeap, Tlab, TlabKind, Visitor, WriteBarrier,
};

pub type Local<'scope, T> = Handle<'scope, T>;

pub const HANDLE_BLOCK_SIZE: usize = 1024;

/// Smaller initial block since most tasks use few roots.
pub const FIRST_HANDLE_BLOCK_SIZE: usize = 64;

const _: () = {
    use core::mem::size_of;
    assert!(size_of::<RawValue>() == size_of::<Word>());
    assert!(size_of::<Value<'static>>() == size_of::<Word>());
    assert!(size_of::<HeapRef<'static, HeapObject>>() == size_of::<Word>());
    assert!(size_of::<HeapRef<'static, DenseString>>() == size_of::<Word>());
    assert!(size_of::<Name<'static>>() == size_of::<Word>());
    assert!(size_of::<MaybeWeakVal<'static>>() == size_of::<Word>());
    assert!(size_of::<GcSlot>() == size_of::<Word>());
    assert!(size_of::<GcSlot<MaybeWeak>>() == size_of::<Word>());
    assert!(size_of::<GcSlot<Option<FixedArray>>>() == size_of::<Word>());
    assert!(size_of::<GcSlot<Smi>>() == size_of::<Word>());
    assert!(size_of::<GcSlot<DenseString>>() == size_of::<Word>());
    assert!(size_of::<GcSlot<Option<Map>>>() == size_of::<Word>());
    assert!(size_of::<GcSlot<MaybeWeak<Cell>>>() == size_of::<Word>());
    assert!(size_of::<Register>() == size_of::<Word>());
};

struct UninstalledRuntime;

impl EdgeVisitable for UninstalledRuntime {
    fn visit_edges(&self, _visitor: &mut dyn Visitor) {}
}

impl ErasedRuntimeState for UninstalledRuntime {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn id(&self) -> RuntimeId {
        RuntimeId(u16::MAX)
    }

    fn language(&self) -> Option<&'static str> {
        None
    }

    fn realm(&self) -> Option<&Realm> {
        None
    }

    fn compile(
        &self,
        _source: &str,
        _mode: bytecode::SourceMode,
        _source_info: bytecode::SourceInfo,
    ) -> Option<Result<bytecode::Program, bytecode::FrontendError>> {
        None
    }

    fn range_bounds(&self, _heap: &Heap, _value: Value<'_>) -> Option<(i64, i64, bool)> {
        None
    }
}

pub struct SharedVM {
    heap: GlobalHeap,
    known: WellKnown,
    threads: ThreadRegistry,
    interner: StringInterner,
    natives: NativeRegistry,
    // Indexed by RuntimeId.
    runtimes: [Box<dyn ErasedRuntimeState>; RUNTIME_SLOTS],
    installed: [bool; RUNTIME_SLOTS],
    #[cfg(feature = "jit")]
    jit: JitState,
    roots: RootRegistry,
    source_info: AtomicU8,
    units: Mutex<Vec<SourceUnit>>,
    next_unit: AtomicU32,
    // Informational flag; actual cancels live on safepoint nodes.
    shutdown_requested: AtomicBool,
    exit_code: AtomicI32,
    // Notifies host-blocked mutators on thread lifecycle events.
    thread_event_lock: Mutex<()>,
    thread_event: Condvar,
    execute: EntryFn,
    resume: ResumeFn,
}

pub struct VM {
    shared: Arc<SharedVM>,
}

#[derive(Copy, Clone, PartialEq, Eq)]
pub enum ParkRequest {
    Park,
    Retry,
    Yield,
}

#[derive(Default)]
struct ParkState {
    permit: bool,
    blocked: bool,
    parked: bool,
    timed_out: bool,
    // Nested park blocking on the carrier's own stack.
    pinned: bool,
}

/// Atomic root slot for passing a `ThreadObject` across threads.
pub struct ThreadRoot(GcSlot<Option<ThreadObject>>);

// Safety: accessed only atomically while rooted in SyncState/ThreadRegistry.
unsafe impl Send for ThreadRoot {}

impl ThreadRoot {
    pub fn new(_heap: &Heap, thread: HeapRef<'_, ThreadObject>) -> Self {
        Self(unsafe { GcSlot::from_raw(thread.raw()) })
    }

    pub fn load<'h>(&self, heap: &'h Heap) -> Option<HeapRef<'h, ThreadObject>> {
        self.0.get_acquire(heap)
    }

    pub fn as_raw(&self) -> &RawCell {
        self.0.as_raw()
    }
}

// Fast non-cryptographic hash for internal u64 thread IDs.
#[derive(Default)]
struct FxU64Hasher {
    hash: u64,
}

impl Hasher for FxU64Hasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.hash
    }

    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.write_u64(byte as u64);
        }
    }

    #[inline]
    fn write_u64(&mut self, value: u64) {
        self.hash = (self.hash.rotate_left(5) ^ value).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
}

/// Stable identifier of a VM thread (platform or virtual).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct ThreadId(pub u64);

impl ThreadId {
    const BOOTSTRAP: Self = Self(u64::MAX);

    #[inline(always)]
    pub fn as_u64(self) -> u64 {
        self.0
    }
}

type StateMap = HashMap<ThreadId, Arc<TaskSlot>, BuildHasherDefault<FxU64Hasher>>;

#[derive(Default)]
struct ThreadRegistry {
    states: Mutex<StateMap>,
    next_id: AtomicUsize,
    attached: Mutex<HashMap<std::thread::ThreadId, Arc<TaskSlot>>>,
    wake_queue: Mutex<Vec<ThreadRoot>>,
    wake_event: Condvar,
}

impl ThreadRegistry {
    fn next_id(&self) -> ThreadId {
        ThreadId(self.next_id.fetch_add(1, Ordering::Relaxed) as u64)
    }

    fn create_registered(&self, heap: &Heap, id: ThreadId) -> Arc<TaskSlot> {
        let slot = TaskSlot::new(heap, id);
        self.states.lock().unwrap().insert(id, Arc::clone(&slot));
        slot
    }

    fn create_pending(&self, id: ThreadId) -> Arc<TaskSlot> {
        let slot = TaskSlot::pending(id);
        self.states.lock().unwrap().insert(id, Arc::clone(&slot));
        slot
    }

    fn mount_bootstrap(&self) -> MountedTask {
        let zero = Smi::new(0).into_value();
        let slot = TaskSlot::with_fill(zero, zero, ThreadId::BOOTSTRAP);
        self.states
            .lock()
            .unwrap()
            .insert(ThreadId::BOOTSTRAP, Arc::clone(&slot));
        slot.try_mount().expect("fresh bootstrap slot is unmounted")
    }

    fn mount_attached(&self, heap: &Heap) -> MountedTask {
        let tid = std::thread::current().id();
        let slot = {
            let mut attached = self.attached.lock().unwrap();
            match attached.get(&tid) {
                Some(slot) => Arc::clone(slot),
                None => {
                    let id = self.next_id();
                    let slot = self.create_registered(heap, id);
                    attached.insert(tid, Arc::clone(&slot));
                    slot
                }
            }
        };
        slot.try_mount()
            .expect("OS thread is already attached to this VM")
    }

    fn sync_for(&self, id: ThreadId) -> Option<Arc<SyncState>> {
        self.states
            .lock()
            .unwrap()
            .get(&id)
            .map(|slot| Arc::clone(slot.sync()))
    }

    fn try_mount(&self, id: ThreadId) -> Option<MountedTask> {
        let slot = self.states.lock().unwrap().get(&id).cloned()?;
        slot.try_mount()
    }

    fn remove_mounted(&self, task: MountedTask) {
        let id = task.id();
        self.states.lock().unwrap().remove(&id);
        drop(task);
    }

    fn remove_unmounted(&self, id: ThreadId) {
        let mut states = self.states.lock().unwrap();
        if let Some(slot) = states.remove(&id) {
            assert!(
                !slot.is_mounted(),
                "cannot remove a TaskSlot that is still mounted"
            );
        }
    }

    fn push_wake(&self, heap: &Heap, thread: HeapRef<'_, ThreadObject>) {
        let mut queue = self.wake_queue.lock().unwrap();
        queue.push(ThreadRoot::new(heap, thread));
        self.wake_event.notify_all();
    }

    fn wait_wake(&self) {
        let mut queue = self.wake_queue.lock().unwrap();
        while queue.is_empty() {
            queue = self.wake_event.wait(queue).unwrap();
        }
    }

    fn try_take_wake(&self) -> Vec<ThreadRoot> {
        let mut queue = self.wake_queue.lock().unwrap();
        core::mem::take(&mut *queue)
    }

    fn notify_all_mailboxes(&self) {
        let states = self.states.lock().unwrap();
        for slot in states.values() {
            slot.sync().notify_mailbox();
        }
    }

    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        for slot in self.states.lock().unwrap().values() {
            // Safety: called during STW GC.
            unsafe { slot.visit_edges(visitor) };
        }
        for slot in self.wake_queue.lock().unwrap().iter() {
            visitor.visit(slot.as_raw());
        }
    }
}

/// Cross-thread join, park, and mailbox synchronization for a task.
pub struct SyncState {
    id: ThreadId,
    finished: Mutex<bool>,
    finished_flag: AtomicBool,
    finished_event: Condvar,
    interrupted: AtomicBool,
    waiters: Mutex<Vec<ThreadRoot>>,
    park_state: Mutex<ParkState>,
    park_event: Condvar,
    mailbox: OnceLock<OuterMailbox>,
}

impl SyncState {
    fn new(id: ThreadId) -> Self {
        Self {
            id,
            finished: Mutex::new(false),
            finished_flag: AtomicBool::new(false),
            finished_event: Condvar::new(),
            interrupted: AtomicBool::new(false),
            waiters: Mutex::new(Vec::new()),
            park_state: Mutex::new(ParkState::default()),
            park_event: Condvar::new(),
            mailbox: OnceLock::new(),
        }
    }

    pub fn id(&self) -> ThreadId {
        self.id
    }

    pub fn is_finished(&self) -> bool {
        self.finished_flag.load(Ordering::Acquire)
    }

    pub fn is_interrupted(&self) -> bool {
        self.interrupted.load(Ordering::Acquire)
    }

    pub fn set_interrupted(&self, interrupted: bool) {
        self.interrupted.store(interrupted, Ordering::Release);
        if interrupted {
            self.notify_mailbox();
        }
    }

    pub fn mailbox(&self) -> Option<&OuterMailbox> {
        self.mailbox.get()
    }

    pub fn mailbox_or_init(&self) -> &OuterMailbox {
        self.mailbox.get_or_init(OuterMailbox::new)
    }

    pub fn notify_mailbox(&self) {
        if let Some(mailbox) = self.mailbox.get() {
            mailbox.notify_all();
        }
    }

    fn wait_finished(&self, heap: &mut Heap) {
        heap.enter_syscall(|| {
            let mut finished = self.finished.lock().unwrap();
            while !*finished {
                finished = self.finished_event.wait(finished).unwrap();
            }
        });
    }

    fn after_mount(&self) -> bool {
        let mut park = self.park_state.lock().unwrap();
        if !park.blocked {
            return true;
        }
        park.parked = true;
        if park.permit {
            park.permit = false;
            park.blocked = false;
            park.parked = false;
            true
        } else {
            false
        }
    }

    fn pin_park(&self, heap: &mut Heap, request: ParkRequest) {
        if request == ParkRequest::Yield {
            return;
        }
        heap.enter_syscall(|| {
            let mut park = self.park_state.lock().unwrap();
            if !park.blocked {
                return;
            }
            park.pinned = true;
            while park.blocked {
                if park.permit {
                    park.permit = false;
                    park.blocked = false;
                    break;
                }
                park = self.park_event.wait(park).unwrap();
            }
            park.pinned = false;
        });
    }

    fn unpark(&self) -> bool {
        let mut park = self.park_state.lock().unwrap();
        let woke = if park.pinned {
            park.blocked = false;
            park.parked = false;
            park.permit = false;
            park.timed_out = false;
            false
        } else if park.blocked && park.parked {
            park.blocked = false;
            park.parked = false;
            park.timed_out = false;
            true
        } else {
            park.permit = true;
            false
        };
        drop(park);
        self.park_event.notify_one();
        woke
    }

    fn finish(&self) -> Vec<ThreadRoot> {
        let mut finished = self.finished.lock().unwrap();
        *finished = true;
        self.finished_flag.store(true, Ordering::SeqCst);
        self.finished_event.notify_all();
        drop(finished);
        std::sync::atomic::fence(Ordering::SeqCst);
        if let Some(mailbox) = self.mailbox.get() {
            mailbox.close();
        }
        core::mem::take(&mut *self.waiters.lock().unwrap())
    }

    fn try_add_waiter(&self, heap: &Heap, waiter: HeapRef<'_, ThreadObject>) -> bool {
        let finished = self.finished.lock().unwrap();
        if *finished {
            return false;
        }
        self.waiters
            .lock()
            .unwrap()
            .push(ThreadRoot::new(heap, waiter));
        true
    }

    fn park_virtual(&self, thread: HeapRef<'_, ThreadObject>) -> bool {
        let mut park = self.park_state.lock().unwrap();
        park.timed_out = false;
        park.parked = false;
        if park.permit {
            park.permit = false;
            return false;
        }
        park.blocked = true;
        thread.as_ref().set_state(ThreadStatus::Blocked);
        true
    }

    fn park_timed_virtual(&self, heap: &mut Heap, duration: Duration) -> bool {
        let mut park = self.park_state.lock().unwrap();
        park.timed_out = false;
        if park.permit {
            park.permit = false;
            return false;
        }
        if duration.is_zero() {
            park.timed_out = true;
            return true;
        }
        drop(park);
        heap.enter_syscall(|| std::thread::sleep(duration));
        true
    }

    fn wait_platform_park(&self, heap: &mut Heap, timeout: Option<Duration>) -> bool {
        // Do not hold `park_state` across `enter_syscall` to avoid deadlocking with GC/unpark.
        heap.enter_syscall(|| {
            let mut park = self.park_state.lock().unwrap();
            let timed_out = match timeout {
                Some(duration) => {
                    let deadline = Instant::now() + duration;
                    loop {
                        if !park.blocked {
                            break false;
                        }
                        let now = Instant::now();
                        if now >= deadline {
                            park.timed_out = true;
                            park.blocked = false;
                            break true;
                        }
                        let (next, _) = self.park_event.wait_timeout(park, deadline - now).unwrap();
                        park = next;
                    }
                }
                None => {
                    while park.blocked {
                        park = self.park_event.wait(park).unwrap();
                    }
                    false
                }
            };
            park.blocked = false;
            park.parked = false;
            park.permit = false;
            timed_out
        })
    }

    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        for waiter in self.waiters.lock().unwrap().iter() {
            visitor.visit(waiter.as_raw());
        }
        if let Some(mailbox) = self.mailbox.get() {
            mailbox.visit_edges(visitor);
        }
    }
}

/// Registered task slot enforcing single-carrier mounting of `ThreadState`.
struct TaskSlot {
    sync: Arc<SyncState>,
    mounted: AtomicBool,
    state: OnceLock<ThreadState>,
}

// Safety: `state` is exclusively accessed via `MountedTask` (CAS on `mounted`) or STW GC.
unsafe impl Send for TaskSlot {}
unsafe impl Sync for TaskSlot {}

impl TaskSlot {
    fn new(heap: &Heap, id: ThreadId) -> Arc<Self> {
        let the_hole = heap.known().the_hole.get(heap).erase();
        let undefined = heap.known().undefined.get(heap).erase();
        Self::with_fill(the_hole, undefined, id)
    }

    fn pending(id: ThreadId) -> Arc<Self> {
        Arc::new(Self {
            sync: Arc::new(SyncState::new(id)),
            mounted: AtomicBool::new(false),
            state: OnceLock::new(),
        })
    }

    fn with_fill(fill: Value<'_>, undefined: Value<'_>, id: ThreadId) -> Arc<Self> {
        let sync = Arc::new(SyncState::new(id));
        let state = OnceLock::new();
        let _ = state.set(ThreadState::with_fill(fill, undefined, Arc::clone(&sync)));
        Arc::new(Self {
            state,
            sync,
            mounted: AtomicBool::new(false),
        })
    }

    fn id(&self) -> ThreadId {
        self.sync.id()
    }

    fn sync(&self) -> &Arc<SyncState> {
        &self.sync
    }

    fn is_mounted(&self) -> bool {
        self.mounted.load(Ordering::Acquire)
    }

    fn try_mount(self: &Arc<Self>) -> Option<MountedTask> {
        if self.state.get().is_none() {
            return None;
        }
        self.mounted
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()?;
        Some(MountedTask {
            slot: Arc::clone(self),
            _not_send_sync: PhantomData,
        })
    }

    fn mount_or_init(self: &Arc<Self>, heap: &Heap) -> MountedTask {
        self.state.get_or_init(|| {
            let the_hole = heap.known().the_hole.get(heap).erase();
            let undefined = heap.known().undefined.get(heap).erase();
            ThreadState::with_fill(the_hole, undefined, Arc::clone(&self.sync))
        });
        self.try_mount()
            .expect("cannot attach a task slot that is already mounted")
    }

    /// # Safety
    /// Must only be called during STW GC.
    unsafe fn visit_edges(&self, visitor: &mut dyn Visitor) {
        self.sync.visit_edges(visitor);
        if let Some(state) = self.state.get() {
            state.visit_edges(visitor);
        }
    }
}

/// Exclusive mount guard for a `TaskSlot` (pinned to one carrier thread).
struct MountedTask {
    slot: Arc<TaskSlot>,
    _not_send_sync: PhantomData<*mut ()>,
}

impl MountedTask {
    fn id(&self) -> ThreadId {
        self.slot.id()
    }

    fn state(&self) -> &ThreadState {
        self.slot.state.get().expect("mounted task state")
    }
}

impl Deref for MountedTask {
    type Target = ThreadState;

    #[inline(always)]
    fn deref(&self) -> &ThreadState {
        self.state()
    }
}

impl Drop for MountedTask {
    fn drop(&mut self) {
        self.slot.mounted.store(false, Ordering::Release);
    }
}

// Fixed layout keeps hot interpreter fields at stable offsets.
#[repr(C)]
pub struct ThreadState {
    handles: HandleData,
    stack: Stack,
    frame_base: StdCell<usize>,
    acc: Register,
    pending_exception: Register,
    rust_stack_base: StdCell<usize>,
    // 5-slot entries: [closure(weak), fn_map, proto, proto_slot(Smi), initial_map].
    construct_cache: Register<Option<WeakFixedArray>>,
    thread_object: Register<Option<ThreadObject>>,
    sync: Arc<SyncState>,
    resume_pc: StdCell<usize>,
    // Active interpreter recursion depth; depth > 1 pins the carrier on park.
    execute_depth: StdCell<usize>,
    task_base: StdCell<usize>,
    frame_active: StdCell<bool>,
    has_pending_exception: StdCell<bool>,
    // Set when a guest FFI callback throws; re-raised after the C call returns.
    callback_threw: StdCell<bool>,
    termination: StdCell<Option<Termination>>,
    park_request: StdCell<Option<ParkRequest>>,
    park_pending: StdCell<bool>,
    mailbox: RefCell<Option<Box<LocalMailbox>>>,
}

impl ThreadState {
    fn with_fill(fill: Value<'_>, undefined: Value<'_>, sync: Arc<SyncState>) -> Self {
        // Safety: every `ThreadState` lives inside a `TaskSlot` registered in
        // `ThreadRegistry`, which visits it on every STW GC.
        unsafe {
            Self {
                sync,
                handles: HandleData::new(fill),
                stack: Stack::new(undefined),
                park_request: StdCell::new(None),
                frame_base: StdCell::new(0),
                frame_active: StdCell::new(false),
                acc: Register::from_value(undefined),
                pending_exception: Register::from_value(fill),
                has_pending_exception: StdCell::new(false),
                callback_threw: StdCell::new(false),
                termination: StdCell::new(None),
                rust_stack_base: StdCell::new(0),
                resume_pc: StdCell::new(0),
                park_pending: StdCell::new(false),
                execute_depth: StdCell::new(0),
                task_base: StdCell::new(0),
                construct_cache: Register::new_none(),
                thread_object: Register::new_none(),
                mailbox: RefCell::new(None),
            }
        }
    }

    pub fn id(&self) -> ThreadId {
        self.sync.id()
    }

    pub fn sync(&self) -> &SyncState {
        &self.sync
    }

    pub fn mailbox_cell(&self) -> &RefCell<Option<Box<LocalMailbox>>> {
        &self.mailbox
    }

    #[inline(always)]
    pub fn stack(&self) -> &Stack {
        &self.stack
    }

    fn sync_arc(&self) -> Arc<SyncState> {
        Arc::clone(&self.sync)
    }

    /// Publishes a park after yield; returns true if the carrier should resubmit the task.
    pub fn after_mount(&self) -> bool {
        self.sync.after_mount()
    }

    /// Parks the current task until unparked.
    pub fn park(&self, heap: &mut Heap) {
        let is_virtual = match self.thread_object(heap) {
            Some(thread) => thread.is_virtual(heap),
            None => return,
        };
        if !self.is_frame_active() {
            return;
        }
        if !is_virtual {
            self.park_platform(heap, None);
            return;
        }
        let thread = self.thread_object(heap).expect("thread object");
        if self.sync.park_virtual(thread) {
            self.park_request.set(Some(ParkRequest::Park));
        }
    }

    pub fn park_for_retry(&self, heap: &mut Heap) -> bool {
        let Some(thread) = self.thread_object(heap) else {
            return false;
        };
        if !thread.is_virtual(heap) || !self.is_frame_active() {
            return false;
        }
        if self.sync.park_virtual(thread) {
            self.park_request.set(Some(ParkRequest::Retry));
            true
        } else {
            false
        }
    }

    /// Blocks the carrier thread until unpark for a nested (un-unwindable) park.
    pub fn pin_park(&self, heap: &mut Heap, request: ParkRequest) {
        self.sync.pin_park(heap, request);
    }

    #[inline(always)]
    pub fn request_yield(&self) {
        self.park_request.set(Some(ParkRequest::Yield));
    }

    #[inline(always)]
    pub fn take_park_request(&self) -> Option<ParkRequest> {
        self.park_request.take()
    }

    #[inline(always)]
    pub fn resume_pc(&self) -> usize {
        self.resume_pc.get()
    }

    #[inline(always)]
    pub fn set_resume_pc(&self, pc: usize) {
        self.resume_pc.set(pc);
    }

    #[inline(always)]
    pub fn park_pending(&self) -> bool {
        self.park_pending.get()
    }

    #[inline(always)]
    pub fn park_requested(&self) -> bool {
        self.park_request.get().is_some()
    }

    #[inline(always)]
    pub fn set_park_pending(&self, pending: bool) {
        self.park_pending.set(pending);
    }

    #[inline(always)]
    pub fn take_park_pending(&self) -> bool {
        self.park_pending.replace(false)
    }

    #[cold]
    #[inline(never)]
    pub fn suspend_for_park(&self, pc: usize, next_pc: usize, acc: Value<'_>) {
        let resume = if self.take_park_request() == Some(ParkRequest::Retry) {
            pc
        } else {
            next_pc
        };
        self.set_resume_pc(resume);
        self.acc.store(acc);
        self.set_park_pending(true);
    }

    #[inline(always)]
    pub fn enter_execute(&self) {
        self.execute_depth.set(self.execute_depth.get() + 1);
    }

    #[inline(always)]
    pub fn leave_execute(&self) {
        self.execute_depth
            .set(self.execute_depth.get().saturating_sub(1));
    }

    #[inline(always)]
    pub fn execute_depth(&self) -> usize {
        self.execute_depth.get()
    }

    #[inline(always)]
    pub fn task_base(&self) -> usize {
        self.task_base.get()
    }

    #[inline(always)]
    pub fn set_task_base(&self, base: usize) {
        self.task_base.set(base);
    }

    pub fn park_timed(&self, heap: &mut Heap, duration: Duration) -> bool {
        let Some(thread) = self.thread_object(heap) else {
            return false;
        };
        if !self.is_frame_active() {
            return false;
        }
        if !thread.is_virtual(heap) {
            return self.park_platform(heap, Some(duration));
        }
        self.sync.park_timed_virtual(heap, duration)
    }

    fn park_platform(&self, heap: &mut Heap, timeout: Option<Duration>) -> bool {
        {
            let thread = self
                .thread_object(heap)
                .expect("platform park requires a thread object");
            let mut park = self.sync.park_state.lock().unwrap();
            park.timed_out = false;
            if park.permit {
                park.permit = false;
                return false;
            }
            park.blocked = true;
            park.parked = true;
            thread.set_state(ThreadStatus::Blocked);
        }
        self.sync.wait_platform_park(heap, timeout)
    }

    fn finish(&self) -> Vec<ThreadRoot> {
        self.sync.finish()
    }

    #[inline(always)]
    pub fn frame_base(&self) -> usize {
        self.frame_base.get()
    }

    #[inline(always)]
    pub fn set_frame_base(&self, base: usize) {
        self.frame_base.set(base);
    }

    #[inline]
    pub fn runtime<'a>(&self, vm: &'a VM, heap: &Heap) -> &'a dyn ErasedRuntimeState {
        debug_assert!(self.is_frame_active(), "no frame");
        let code = self.stack().frame_header(self.frame_base()).code(heap);
        vm.runtime_by_id(code.as_ref().runtime())
    }

    #[inline(always)]
    pub fn is_frame_active(&self) -> bool {
        self.frame_active.get()
    }

    #[inline(always)]
    pub fn set_frame_active(&self, active: bool) {
        self.frame_active.set(active);
    }

    pub fn acc_slot(&self) -> &Register {
        &self.acc
    }

    #[inline(always)]
    pub fn construct_initial_map<'h>(
        &self,
        heap: &'h Heap,
        closure: HeapRef<'_, Object>,
    ) -> Option<HeapRef<'h, Map>> {
        let t = self.construct_cache.get(heap)?;
        let mask = t.len() / 5 - 1;
        let mut i = ((closure.raw().to_bits() >> 5) as usize) & mask;
        for _ in 0..=mask {
            let base = i * 5;
            let entry = t.get(heap, base);
            let slot = t.element_slot(base);
            if entry.raw().is_weak_ptr() && !slot.is_cleared() {
                if entry.raw().to_bits() == closure.raw().to_bits() | WEAK_PTR {
                    let fn_map = t.get(heap, base + 1);
                    let proto = t.get(heap, base + 2);
                    let offset = Smi::decode(t.get(heap, base + 3).raw())?.value() as usize;
                    let map_now = closure.map(heap);
                    if fn_map.raw() != map_now.raw() {
                        return None;
                    }
                    if closure.slot(heap, offset).get(heap).raw() != proto.raw() {
                        return None;
                    }
                    let initial = t.get(heap, base + 4).as_strong()?.cast::<Map>(heap)?;
                    return Some(initial);
                }
            } else if entry == heap.known().the_hole.get_value(heap) {
                return None;
            } else {
                return None;
            }
            i = (i + 1) & mask;
        }
        None
    }

    pub fn construct_cache_ensure_table(&self, heap: &mut Heap) {
        if self.construct_cache.get(heap).is_some() {
            return;
        }
        self.handle_scope(|_scope| {
            let table = heap.alloc(HoleWeakArrayInit { len: 320 });
            self.construct_cache.set_some(table);
        });
    }

    pub fn construct_cache_insert(
        &self,
        heap: &Heap,
        closure: HeapRef<'_, Object>,
        proto: Value<'_>,
        proto_slot: usize,
        initial_map: HeapRef<'_, Map>,
    ) {
        let the_hole = heap.known().the_hole.get_value(heap);
        let table = self
            .construct_cache
            .get(heap)
            .expect("construct cache table must be ensured");
        let mask = table.len() / 5 - 1;
        let fn_map = closure.map(heap);
        let mut i = ((closure.raw().to_bits() >> 5) as usize) & mask;
        for _ in 0..=mask {
            let base = i * 5;
            let entry = table.get(heap, base);
            let slot = table.element_slot(base);
            let free = entry == the_hole || (entry.raw().is_weak_ptr() && slot.is_cleared());
            if free {
                table.set(heap, base, closure.erase().as_weak());
                table.set(heap, base + 1, fn_map.erase().as_maybe_weak());
                table.set(heap, base + 2, proto.as_maybe_weak());
                table.set(
                    heap,
                    base + 3,
                    MaybeWeakVal::from(Smi::new(proto_slot as i64)),
                );
                table.set(heap, base + 4, initial_map.erase().as_maybe_weak());
                return;
            }
            i = (i + 1) & mask;
        }
    }

    pub fn set_pending_exception<'h>(&self, value: impl Into<Value<'h>>) {
        self.pending_exception.store(value);
        self.has_pending_exception.set(true);
    }

    pub fn has_pending_exception(&self) -> bool {
        self.has_pending_exception.get()
    }

    pub fn clear_pending_exception(&self) {
        self.has_pending_exception.set(false);
    }

    pub fn take_pending_exception_value<'h>(&self, heap: &'h Heap) -> Option<Value<'h>> {
        if self.has_pending_exception.get() {
            self.has_pending_exception.set(false);
            Some(self.pending_exception.get(heap))
        } else {
            None
        }
    }

    #[inline(always)]
    pub fn callback_threw(&self) -> bool {
        self.callback_threw.get()
    }

    #[inline(always)]
    pub fn set_callback_threw(&self) {
        self.callback_threw.set(true);
    }

    #[inline(always)]
    pub fn take_callback_threw(&self) -> bool {
        self.callback_threw.replace(false)
    }

    pub fn thread_object<'h>(&self, heap: &'h Heap) -> Option<HeapRef<'h, ThreadObject>> {
        self.thread_object.get(heap)
    }

    pub fn set_thread_object(&self, object: HeapRef<'_, ThreadObject>) {
        self.thread_object.set_some(object);
    }

    #[inline(always)]
    pub fn rust_stack_exhausted(&self) -> bool {
        let probe = 0u8;
        let here = core::ptr::addr_of!(probe) as usize;
        let base = self.rust_stack_base.get();
        if base == 0 {
            self.rust_stack_base.set(here);
            return false;
        }
        base.saturating_sub(here) > RUST_STACK_BUDGET
    }

    pub fn termination(&self) -> Option<Termination> {
        self.termination.get()
    }

    pub fn set_termination(&self, termination: Termination) {
        self.termination.set(Some(termination));
    }

    pub fn clear_termination(&self) {
        self.termination.set(None);
    }

    pub fn current_context<'h>(&self, heap: &'h Heap) -> Option<Value<'h>> {
        if !self.is_frame_active() {
            return None;
        }
        Some(self.stack.context(heap, self.frame_base()).erase())
    }

    #[inline(always)]
    pub fn handle_scope<'a, R>(&'a self, f: impl for<'s> FnOnce(&'s HandleScope<'a>) -> R) -> R {
        self.handles.scope(f)
    }
}

unsafe impl Send for ThreadState {}

impl SharedVM {
    fn visit_roots(&self, visitor: &mut dyn Visitor) {
        self.interner.visit_edges(visitor);
        self.known.visit_edges(visitor);
        self.heap.iterate_roots(visitor);
        self.roots.visit_roots(visitor);
        for unit in self.units.lock().unwrap().iter() {
            if let Some(callables) = &unit.callables {
                visitor.visit(callables);
            }
        }
        for state in &self.runtimes {
            state.visit_edges(visitor);
        }
        self.threads.visit_edges(visitor);
        #[cfg(feature = "jit")]
        self.jit.visit_roots(visitor);
    }

    fn gc_host(&self) -> GcHost {
        GcHost {
            ctx: self as *const SharedVM as *const (),
            visit_roots: host_visit_roots,
            layout_of: host_layout_of,
            visit_object: host_visit_object,
            compact_transitions: host_compact_transitions,
        }
    }

    fn compact_transitions(&self, arrays: &[usize]) {
        self.heap.clear_stub_cache();
        let hole =
            (self.known.the_hole.as_raw().load_atomic(Ordering::Relaxed) & !TAG_MASK) as usize;
        for &addr in arrays {
            if addr == hole {
                continue;
            }
            let young = |value: RawValue| self.heap.is_young(value);
            unsafe { TransitionArray::compact_at(addr, young) };
        }
    }
}

fn host_visit_roots(ctx: *const (), visitor: &mut dyn Visitor) {
    let shared = unsafe { &*(ctx as *const SharedVM) };
    shared.visit_roots(visitor);
}

fn host_layout_of(addr: ObjectAddr) -> core::alloc::Layout {
    let obj = unsafe { HeapRef::<HeapObject>::from_non_null(addr.cast().as_non_null()) };
    obj.layout()
}

fn host_visit_object(addr: ObjectAddr, visitor: &mut dyn Visitor) {
    let obj = unsafe { HeapRef::<HeapObject>::from_non_null(addr.cast().as_non_null()) };
    obj.visit_edges(visitor)
}

fn host_compact_transitions(ctx: *const (), arrays: &[usize]) {
    let shared = unsafe { &*(ctx as *const SharedVM) };
    shared.compact_transitions(arrays);
}

impl EdgeVisitable for ThreadState {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        self.handles.visit_edges(visitor);
        self.stack.visit_edges(visitor);
        visitor.visit_root(self.acc.as_cell());
        visitor.visit_root(self.pending_exception.as_cell());
        visitor.visit_root(self.construct_cache.as_cell());
        visitor.visit_root(self.thread_object.as_cell());
        if let Some(mailbox) = self.mailbox.borrow().as_deref() {
            mailbox.visit_edges(visitor);
        }
    }
}

pub struct Thread {
    vm: VM,
    heap: Heap,
    task: MountedTask,
}

impl Thread {
    pub fn vm(&self) -> &VM {
        &self.vm
    }

    pub fn heap(&mut self) -> &mut Heap {
        &mut self.heap
    }

    pub fn split(&mut self) -> (&VM, &mut Heap, &ThreadState) {
        (&self.vm, &mut self.heap, &self.task)
    }

    pub fn id(&self) -> ThreadId {
        self.task.id()
    }

    pub fn mailbox(&self) -> Mailbox {
        Mailbox::from_sync(self.vm.clone(), &self.task.sync)
    }

    pub fn mailbox_len(&self) -> usize {
        self.task.mailbox_len()
    }

    #[inline(always)]
    pub fn scope<R>(&mut self, f: impl for<'s> FnOnce(&mut ThreadScope<'_, 's>) -> R) -> R {
        let vm = &self.vm;
        let heap = &mut self.heap;
        let state = &self.task;
        state.handle_scope(|scope| {
            let mut cx = ThreadScope {
                vm,
                heap,
                state,
                scope,
            };
            f(&mut cx)
        })
    }

    pub fn has_pending_exception(&self) -> bool {
        self.task.has_pending_exception()
    }

    pub fn take_pending_exception_with<T>(
        &mut self,
        f: impl for<'s> FnOnce(
            &VM,
            &mut Heap,
            &ThreadState,
            &'s HandleScope<'_>,
            Handle<'s, Dynamic>,
        ) -> T,
    ) -> Option<T> {
        let vm = &self.vm;
        let heap = &mut self.heap;
        let state = &self.task;
        state.handle_scope(|scope| {
            let ex = state.take_pending_exception_value(heap)?;
            let ex = scope.handle(ex);
            Some(f(vm, heap, state, &scope, ex))
        })
    }

    #[inline(always)]
    pub fn handle_scope<R>(
        &mut self,
        f: impl for<'s> FnOnce(&VM, &mut Heap, &ThreadState, &'s HandleScope<'_>) -> R,
    ) -> R {
        self.task
            .handle_scope(|scope| f(&self.vm, &mut self.heap, &self.task, scope))
    }

    fn execute_target(&mut self, runtime: RuntimeId) -> Result<(), Thrown> {
        let vm = &self.vm;
        let heap = &mut self.heap;
        let state = &self.task;
        state.handle_scope(|scope| {
            let object = state.thread_object(heap).ok_or(Thrown)?;
            let target = object.as_ref().target(heap);
            let callable = scope.cast::<Object>(heap, target).ok_or(Thrown)?;
            vm.execute_top(heap, state, callable, HandleSlice::EMPTY, runtime)?;
            Ok(())
        })
    }

    fn finish_and_detach(self) {
        let Thread { vm, heap, task } = self;
        if let Some(object) = task.thread_object(&heap) {
            object.set_state(ThreadStatus::Terminated);
        }
        let waiters = task.finish();
        vm.wake_waiters(&heap, waiters);
        vm.remove_mounted(task);
        vm.notify_thread_event();
        drop(heap);
    }

    pub fn run_program_with<T>(
        &mut self,
        program: bytecode::Program,
        runtime: RuntimeId,
        f: impl for<'s> FnOnce(
            &VM,
            &mut Heap,
            &ThreadState,
            &'s HandleScope<'_>,
            Handle<'s, Dynamic>,
        ) -> T,
    ) -> Result<T, ScriptError> {
        let vm = &self.vm;
        let heap = &mut self.heap;
        let state = &self.task;
        state.handle_scope(|scope| {
            let empty = heap.known().empty_context.get_handle(heap, scope);
            let closure = materialize::Materialize::closure_vm(
                vm, heap, state, scope, &program, runtime, empty, None,
            )
            .0;
            let value = vm
                .execute_top(heap, state, closure, HandleSlice::EMPTY, runtime)
                .map_err(ScriptError::Vm)?;
            let rooted = scope.handle(value);
            Ok(f(vm, heap, state, &scope, rooted))
        })
    }

    pub fn run_program(
        &mut self,
        program: bytecode::Program,
        runtime: RuntimeId,
    ) -> Result<(), ScriptError> {
        self.run_program_with(program, runtime, |_, _, _, _, _| ())
    }

    fn eval_mode_with<R: Runtime, T>(
        &mut self,
        src: &str,
        mode: bytecode::SourceMode,
        f: impl for<'s> FnOnce(
            &VM,
            &mut Heap,
            &ThreadState,
            &'s HandleScope<'_>,
            Handle<'s, Dynamic>,
        ) -> T,
    ) -> Result<T, ScriptError> {
        let program = self
            .vm()
            .runtime::<R>()
            .compile(src, mode, self.vm().source_info())
            .expect("runtime does not provide a compiler")
            .map_err(ScriptError::from_frontend)?;
        self.run_program_with(program, R::ID, f)
    }

    pub fn eval_with<R: Runtime, T>(
        &mut self,
        src: &str,
        f: impl for<'s> FnOnce(
            &VM,
            &mut Heap,
            &ThreadState,
            &'s HandleScope<'_>,
            Handle<'s, Dynamic>,
        ) -> T,
    ) -> Result<T, ScriptError> {
        self.eval_mode_with::<R, T>(src, bytecode::SourceMode::Script, f)
    }

    pub fn eval<R: Runtime>(&mut self, src: &str) -> Result<(), ScriptError> {
        self.eval_with::<R, ()>(src, |_, _, _, _, _| ())
    }

    pub fn eval_file_with<R: Runtime, T>(
        &mut self,
        src: &str,
        f: impl for<'s> FnOnce(
            &VM,
            &mut Heap,
            &ThreadState,
            &'s HandleScope<'_>,
            Handle<'s, Dynamic>,
        ) -> T,
    ) -> Result<T, ScriptError> {
        self.eval_mode_with::<R, T>(src, bytecode::SourceMode::File, f)
    }

    pub fn eval_file<R: Runtime>(&mut self, src: &str) -> Result<(), ScriptError> {
        self.eval_file_with::<R, ()>(src, |_, _, _, _, _| ())
    }

    pub fn eval_repl_with<R: Runtime, T>(
        &mut self,
        src: &str,
        f: impl for<'s> FnOnce(
            &VM,
            &mut Heap,
            &ThreadState,
            &'s HandleScope<'_>,
            Handle<'s, Dynamic>,
        ) -> T,
    ) -> Result<T, ScriptError> {
        self.eval_mode_with::<R, T>(src, bytecode::SourceMode::Repl, f)
    }

    pub fn eval_repl<R: Runtime>(&mut self, src: &str) -> Result<(), ScriptError> {
        self.eval_repl_with::<R, ()>(src, |_, _, _, _, _| ())
    }
}

/// Scoped embedder view over an attached thread's VM, heap, state, and handle scope.
pub struct ThreadScope<'a, 's> {
    vm: &'a VM,
    heap: &'a mut Heap,
    state: &'a ThreadState,
    scope: &'s HandleScope<'a>,
}

impl<'a, 's> ThreadScope<'a, 's> {
    #[inline(always)]
    pub fn vm(&self) -> &'a VM {
        self.vm
    }

    #[inline(always)]
    pub fn heap(&self) -> &Heap {
        self.heap
    }

    #[inline(always)]
    pub fn heap_mut(&mut self) -> &mut Heap {
        self.heap
    }

    #[inline(always)]
    pub fn state(&self) -> &'a ThreadState {
        self.state
    }

    #[inline(always)]
    pub fn handle_scope(&self) -> &'s HandleScope<'a> {
        self.scope
    }

    #[inline]
    pub fn alloc<'b, I: GcInit<Rooted<'b>>>(&mut self, init: I) -> Handle<'s, I::Target> {
        self.heap.alloc_handle(self.scope, init)
    }

    #[inline(always)]
    pub fn id(&self) -> ThreadId {
        self.state.id()
    }

    pub fn mailbox(&self) -> Mailbox {
        Mailbox::from_sync(self.vm.clone(), &self.state.sync)
    }

    pub fn mailbox_len(&self) -> usize {
        self.state.mailbox_len()
    }

    pub fn smi(&self, value: i64) -> Handle<'s, Smi> {
        self.scope.handle(Smi::new(value))
    }

    pub fn string(&mut self, text: &str) -> Handle<'s, DenseString> {
        DenseString::from_utf8(self.heap, self.scope, text)
    }

    /// Allocates a unique reference and records a receive mark at the current mailbox tail.
    pub fn make_ref(&mut self) -> Handle<'s, Symbol> {
        let sym = self
            .heap
            .alloc(SymbolInit::<Rooted<'_>> { description: None });
        self.state.mailbox_record_mark(sym.erase());
        self.scope.handle(sym)
    }

    /// Compiles and evaluates `src` under runtime `R`, rooting the result in this scope.
    pub fn eval<R: Runtime>(&mut self, src: &str) -> Result<Handle<'s, Dynamic>, ScriptError> {
        let program = self
            .vm
            .runtime::<R>()
            .compile(src, bytecode::SourceMode::Script, self.vm.source_info())
            .expect("runtime does not provide a compiler")
            .map_err(ScriptError::from_frontend)?;
        let empty = self
            .heap
            .known()
            .empty_context
            .get_handle(self.heap, self.scope);
        let closure = materialize::Materialize::closure_vm(
            self.vm,
            self.heap,
            self.state,
            self.scope,
            &program,
            R::ID,
            empty,
            None,
        )
        .0;
        let value = self
            .vm
            .execute_top(self.heap, self.state, closure, HandleSlice::EMPTY, R::ID)
            .map_err(ScriptError::Vm)?;
        Ok(self.scope.handle(value))
    }

    /// Calls `callee` with `undefined` as `this` and `args`, rooting the result in this scope.
    pub fn call<R: Runtime>(
        &mut self,
        callee: Handle<'_, Dynamic>,
        args: &[Handle<'_, Dynamic>],
    ) -> Result<Handle<'s, Dynamic>, Thrown> {
        let Some(callable) = self.scope.cast::<Object>(self.heap, callee.get(self.heap)) else {
            return Err(Errors::throw(self.heap, self.state, VmError::NotCallable));
        };
        let mut raw_args = Vec::with_capacity(args.len() + 1);
        raw_args.push(self.heap.known().undefined.get_value(self.heap));
        for arg in args {
            raw_args.push(arg.get(self.heap));
        }
        let staged = self.scope.stage(&raw_args);
        let value = self
            .vm
            .execute_top(self.heap, self.state, callable, staged, R::ID)?;
        Ok(self.scope.handle(value))
    }

    pub fn current_thread(&mut self) -> Handle<'s, ThreadObject> {
        if self.state.thread_object(self.heap).is_none() {
            ThreadObject::create_current(self.vm, self.heap, self.state);
        }
        let object = self
            .state
            .thread_object(self.heap)
            .expect("thread object must exist");
        self.scope.handle(object)
    }

    /// Sends `value` by ref if `Smi`/`MapKind::BY_REF`, otherwise deep-clones it.
    pub fn send<T: Rootable>(
        &mut self,
        target: impl SendTarget,
        value: Handle<'_, T>,
    ) -> Result<bool, CloneError> {
        let Some(sync) = target.resolve_sync(self.vm, self.heap) else {
            return Ok(false);
        };
        Mailbox::send_to_sync(self.heap, self.scope, self.vm, &sync, value.erase())
    }

    /// Zero-copy send for `Send + Sync` values.
    pub fn send_ref(&self, target: impl SendTarget, value: impl IntoSharedValue) -> bool {
        let Some(sync) = target.resolve_sync(self.vm, self.heap) else {
            return false;
        };
        Mailbox::send_ref_to_sync(self.vm, self.heap, &sync, value)
    }

    /// # Safety
    /// Reachable mutable objects must be `Send`, uniquely owned, and unused after this call.
    pub unsafe fn send_moved<T: Rootable>(
        &self,
        target: impl SendTarget,
        value: Handle<'_, T>,
    ) -> bool {
        let Some(sync) = target.resolve_sync(self.vm, self.heap) else {
            return false;
        };
        unsafe {
            Mailbox::send_moved_to_sync(self.vm, self.heap, &sync, value.erase().get(self.heap))
        }
    }

    pub fn try_recv(&mut self) -> Option<Handle<'s, Dynamic>> {
        let value = self.state.try_recv(self.heap)?;
        Some(self.scope.handle(value))
    }

    pub fn recv(&mut self) -> Option<Handle<'s, Dynamic>> {
        let value = Mailbox::recv(self.heap, self.vm, self.state, None)?;
        Some(self.scope.handle(value))
    }

    pub fn recv_timeout(&mut self, timeout: Duration) -> Option<Handle<'s, Dynamic>> {
        let value = Mailbox::recv(self.heap, self.vm, self.state, Some(timeout))?;
        Some(self.scope.handle(value))
    }

    pub fn recv_matching(
        &mut self,
        timeout: Option<Duration>,
        predicate: impl FnMut(&Heap, Value<'_>) -> bool,
    ) -> Option<Handle<'s, Dynamic>> {
        let value = Mailbox::recv_matching(self.heap, self.vm, self.state, timeout, predicate)?;
        Some(self.scope.handle(value))
    }

    pub fn seek_ref<T: Rootable>(&self, reference: Handle<'_, T>) -> bool {
        self.state
            .mailbox_seek_ref(self.heap, reference.erase().get(self.heap))
    }
}

fn execute_top<'h>(
    vm: &'h VM,
    heap: &'h mut Heap,
    state: &'h ThreadState,
    callable: Handle<'_, Object>,
    args: HandleSlice<'_>,
    runtime: RuntimeId,
) -> Result<Value<'h>, Thrown> {
    debug_assert_eq!(state.stack().top(), 0);
    debug_assert!(!state.is_frame_active());
    state.clear_pending_exception();
    state.clear_termination();
    let _ = heap.take_cancel();

    if state.thread_object(heap).is_none() {
        ThreadObject::create_current(vm, heap, state);
    }
    state.handle_scope(|scope| {
        let object = state
            .thread_object(heap)
            .expect("thread object must be installed");
        let object = scope.handle(object);
        debug_assert!(
            !object.get(heap).is_virtual(heap),
            "execute_top runs on a platform thread"
        );
        debug_assert_eq!(object.get(heap).tid(), state.id());
        object.get(heap).set_runtime(runtime);
        object.get(heap).set_state(ThreadStatus::Running);
        state.set_thread_object(object.get(heap));
        let callable = scope.handle(callable.get(heap));
        let runtime_ref = vm.runtime_by_id(runtime);
        let outcome = vm
            .execute(runtime_ref, heap, state, callable, args, None)
            .map(|value| scope.handle(value));
        if state.termination().is_some() {
            state.clear_pending_exception();
            return Ok(vm.known().undefined.get(heap).erase());
        }
        outcome.map(|value| value.get(heap))
    })
}

/// Error returned by [`Thread::eval`].
#[derive(Debug)]
pub enum ScriptError {
    Parse(bytecode::FrontendError),
    Compile(bytecode::FrontendError),
    Vm(Thrown),
}

impl ScriptError {
    fn from_frontend(err: bytecode::FrontendError) -> Self {
        match err.kind {
            bytecode::FrontendErrorKind::Syntax => ScriptError::Parse(err),
            bytecode::FrontendErrorKind::Compile => ScriptError::Compile(err),
        }
    }
}

impl core::fmt::Display for ScriptError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Parse(e) => write!(f, "parse error: {e}"),
            Self::Compile(e) => write!(f, "compile error: {e}"),
            Self::Vm(_) => write!(f, "uncaught exception"),
        }
    }
}

impl std::error::Error for ScriptError {}

impl Clone for VM {
    fn clone(&self) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
        }
    }
}

impl VM {
    pub fn new<B: HeapBackend, I: Interpreter>(config: B::Config) -> Result<Self, AllocError> {
        let heap = GlobalHeap::from_backend::<B>(config)?;
        // Safety: `interner` lives on `SharedVM` and is visited in `SharedVM::visit_roots`.
        let interner = unsafe { StringInterner::new() };
        let shared = Arc::new(SharedVM {
            heap,
            known: WellKnown::default(),
            threads: ThreadRegistry::default(),
            interner,
            natives: NativeRegistry::new(),
            runtimes: std::array::from_fn(|_| {
                Box::new(UninstalledRuntime) as Box<dyn ErasedRuntimeState>
            }),
            installed: [false; RUNTIME_SLOTS],
            #[cfg(feature = "jit")]
            jit: JitState::default(),
            roots: RootRegistry::default(),
            source_info: AtomicU8::new(bytecode::SourceInfo::Lazy.as_u8()),
            units: Mutex::new(Vec::new()),
            next_unit: AtomicU32::new(1),
            shutdown_requested: AtomicBool::new(false),
            exit_code: AtomicI32::new(0),
            thread_event_lock: Mutex::new(()),
            thread_event: Condvar::new(),
            execute: I::EXECUTE,
            resume: I::RESUME,
        });
        shared.heap.set_host(shared.gc_host());
        let mut local = shared.heap.new_local(&shared.known);
        let bootstrap = shared.threads.mount_bootstrap();
        bootstrap.handle_scope(|scope| WellKnown::bootstrap_basics(&mut local, scope));
        bootstrap.handle_scope(|scope| {
            WellKnown::intern_strings(&mut local, &shared.interner, scope);
        });
        bootstrap.handle_scope(|scope| WellKnown::bootstrap(&mut local, scope));
        shared.threads.remove_mounted(bootstrap);
        // Promote bootstrap objects to old generation.
        local.collect_minor();
        Ok(Self { shared })
    }

    pub fn heap(&self) -> &GlobalHeap {
        &self.shared.heap
    }

    pub fn is_shutdown(&self) -> bool {
        self.shared.shutdown_requested.load(Ordering::Acquire)
    }

    pub fn source_info(&self) -> bytecode::SourceInfo {
        bytecode::SourceInfo::from_u8(self.shared.source_info.load(Ordering::Acquire))
    }

    pub fn set_source_info(&self, info: bytecode::SourceInfo) {
        self.shared
            .source_info
            .store(info.as_u8(), Ordering::Release);
    }

    pub fn next_unit_id(&self) -> u32 {
        self.shared.next_unit.fetch_add(1, Ordering::Relaxed)
    }

    pub fn register_unit(&self, unit: SourceUnit) {
        let mut units = self.shared.units.lock().unwrap();
        if let Some(index) = units.iter().position(|existing| existing.name == unit.name) {
            units.remove(index);
        }
        units.push(unit);
    }

    pub fn with_units<R>(&self, f: impl FnOnce(&[SourceUnit]) -> R) -> R {
        let units = self.shared.units.lock().unwrap();
        f(&units)
    }

    pub fn note_shutdown(&self) {
        self.shared
            .shutdown_requested
            .store(true, Ordering::Release);
        self.shared.threads.notify_all_mailboxes();
        self.notify_thread_event();
    }

    pub fn set_exit_code(&self, code: i32) {
        self.shared.exit_code.store(code, Ordering::Release);
    }

    pub fn exit_code(&self) -> i32 {
        self.shared.exit_code.load(Ordering::Acquire)
    }

    pub fn notify_thread_event(&self) {
        let _guard = self.shared.thread_event_lock.lock().unwrap();
        self.shared.thread_event.notify_all();
    }

    /// Waits up to `timeout` for a thread event. Must run inside [`Heap::enter_syscall`].
    pub fn wait_thread_event(&self, timeout: Duration) {
        let guard = self.shared.thread_event_lock.lock().unwrap();
        let _ = self.shared.thread_event.wait_timeout(guard, timeout);
    }

    pub fn known(&self) -> &WellKnown {
        &self.shared.known
    }

    pub fn downgrade(&self) -> Weak<SharedVM> {
        Arc::downgrade(&self.shared)
    }

    pub fn from_shared_weak(shared: &Weak<SharedVM>) -> Option<VM> {
        shared.upgrade().map(|shared| VM { shared })
    }

    pub fn interner(&self) -> &StringInterner {
        &self.shared.interner
    }

    /// Runs a top-level call on a platform thread. `args` uses the `[this, params...]` layout.
    pub fn execute_top<'h>(
        &'h self,
        heap: &'h mut Heap,
        state: &'h ThreadState,
        callable: Handle<'_, Object>,
        args: HandleSlice<'_>,
        runtime: RuntimeId,
    ) -> Result<Value<'h>, Thrown> {
        execute_top(self, heap, state, callable, args, runtime)
    }

    #[inline]
    pub fn execute<'h>(
        &self,
        runtime: &'h dyn ErasedRuntimeState,
        heap: &'h mut Heap,
        state: &'h ThreadState,
        callable: Handle<'_, Object>,
        args: HandleSlice<'_>,
        new_target: Option<Handle<'_, Dynamic>>,
    ) -> Result<Value<'h>> {
        (self.shared.execute)(self, runtime, heap, state, callable, args, new_target)
    }

    pub fn resume<'h>(&'h self, heap: &'h mut Heap, state: &'h ThreadState) -> Result<Value<'h>> {
        (self.shared.resume)(self, heap, state)
    }

    #[inline]
    pub fn native(&self, index: NativeIndex) -> NativeFn {
        self.shared
            .natives
            .get(index)
            .expect("unknown native function index")
    }

    /// Returns `(fn, is_leaf)` for `index`.
    pub fn native_entry(&self, index: NativeIndex) -> (NativeFn, bool) {
        self.shared
            .natives
            .entry(index)
            .expect("unknown native function index")
    }

    pub fn register_native(&mut self, f: NativeFn) -> NativeIndex {
        Arc::get_mut(&mut self.shared)
            .expect("cannot register natives on a shared VM")
            .natives
            .insert(f)
    }

    pub fn register_leaf_native(&mut self, f: NativeFn) -> NativeIndex {
        Arc::get_mut(&mut self.shared)
            .expect("cannot register natives on a shared VM")
            .natives
            .insert_leaf(f)
    }

    pub fn register_methods<const N: usize>(
        &mut self,
        specs: [(&'static str, NativeFn, u32); N],
    ) -> [(&'static str, NativeIndex, u32); N] {
        specs.map(|(name, f, arity)| (name, self.register_native(f), arity))
    }

    pub fn register_leaf_methods<const N: usize>(
        &mut self,
        specs: [(&'static str, NativeFn, u32); N],
    ) -> [(&'static str, NativeIndex, u32); N] {
        specs.map(|(name, f, arity)| (name, self.register_leaf_native(f), arity))
    }

    pub fn create_global_handle<V: IntoRoot>(&self, value: V) -> GlobalHandle<V::Marker>
    where
        V::Marker: Sync,
    {
        GlobalHandle::new(self, value)
    }

    pub fn create_weak_handle<T: GcObject + Sync>(&self, value: HeapRef<'_, T>) -> WeakHandle<T> {
        WeakHandle::new(self, value)
    }

    pub fn attach(&self) -> Thread {
        let heap = self.shared.heap.new_local(&self.shared.known);
        let task = self.shared.threads.mount_attached(&heap);
        Thread {
            vm: self.clone(),
            heap,
            task,
        }
    }

    fn attach_with_slot(&self, slot: Arc<TaskSlot>) -> Thread {
        let heap = self.shared.heap.new_local(&self.shared.known);
        let task = slot.mount_or_init(&heap);
        Thread {
            vm: self.clone(),
            heap,
            task,
        }
    }

    fn next_thread_id(&self) -> ThreadId {
        self.shared.threads.next_id()
    }

    fn create_registered_task(&self, heap: &Heap, id: ThreadId) -> Arc<TaskSlot> {
        self.shared.threads.create_registered(heap, id)
    }

    pub fn sync_for(&self, id: ThreadId) -> Option<Arc<SyncState>> {
        self.shared.threads.sync_for(id)
    }

    pub fn mailbox(&self, id: ThreadId) -> Option<Mailbox> {
        let sync = self.sync_for(id)?;
        Some(Mailbox::from_sync(self.clone(), &sync))
    }

    pub fn send(
        &self,
        heap: &mut Heap,
        scope: &HandleScope<'_>,
        id: ThreadId,
        value: Handle<'_, Dynamic>,
    ) -> Result<bool, CloneError> {
        let Some(sync) = self.sync_for(id) else {
            return Ok(false);
        };
        Mailbox::send_to_sync(heap, scope, self, &sync, value)
    }

    pub fn send_ref(&self, heap: &Heap, id: ThreadId, value: impl IntoSharedValue) -> bool {
        let Some(sync) = self.sync_for(id) else {
            return false;
        };
        Mailbox::send_ref_to_sync(self, heap, &sync, value)
    }

    /// # Safety
    /// Reachable mutable objects must be `Send`, uniquely owned, and unused after this call.
    pub unsafe fn send_moved(&self, heap: &Heap, id: ThreadId, value: Value<'_>) -> bool {
        let Some(sync) = self.sync_for(id) else {
            return false;
        };
        unsafe { Mailbox::send_moved_to_sync(self, heap, &sync, value) }
    }

    pub fn push_wake_thread(&self, heap: &Heap, thread: HeapRef<'_, ThreadObject>) {
        self.shared.threads.push_wake(heap, thread);
    }

    fn try_mount_task(&self, id: ThreadId) -> Option<MountedTask> {
        self.shared.threads.try_mount(id)
    }

    fn wake_waiters(&self, heap: &Heap, waiters: Vec<ThreadRoot>) {
        for slot in waiters {
            if let Some(waiter) = slot.load(heap) {
                waiter.set_state(ThreadStatus::Ready);
                self.shared.threads.push_wake(heap, waiter);
            }
        }
    }

    fn wait_wake(&self) {
        self.shared.threads.wait_wake();
    }

    fn try_take_wake(&self) -> Vec<ThreadRoot> {
        self.shared.threads.try_take_wake()
    }

    fn remove_mounted(&self, task: MountedTask) {
        self.shared.threads.remove_mounted(task);
    }

    fn remove_unmounted(&self, id: ThreadId) {
        self.shared.threads.remove_unmounted(id);
    }

    /// Installs runtime `R` before the VM is shared.
    fn install<R: Runtime>(&mut self) -> Result<(), SetupError> {
        assert!(
            !self.has_runtime::<R>(),
            "a runtime is installed once per VM"
        );
        let mut state = Box::new(R::default());
        R::setup(self, &mut state)?;
        let shared =
            Arc::get_mut(&mut self.shared).expect("cannot install runtimes on a shared VM");
        shared.runtimes[R::ID.0 as usize] = state;
        shared.installed[R::ID.0 as usize] = true;
        Ok(())
    }

    pub fn add<R: Runtime>(mut self) -> Result<Self, SetupError> {
        self.install::<R>()?;
        Ok(self)
    }

    /// Runs a setup installer before the VM is shared.
    pub fn with(
        mut self,
        install: impl FnOnce(&mut Self) -> Result<(), SetupError>,
    ) -> Result<Self, SetupError> {
        install(&mut self)?;
        Ok(self)
    }

    pub fn runtime_by_language(&self, name: &str) -> Option<&dyn ErasedRuntimeState> {
        self.shared
            .runtimes
            .iter()
            .zip(self.shared.installed)
            .find_map(|(rt, installed)| (installed && rt.language() == Some(name)).then_some(&**rt))
    }

    #[inline]
    pub fn has_runtime<R: Runtime>(&self) -> bool {
        self.shared.installed[R::ID.0 as usize]
    }

    #[inline]
    pub fn runtime_by_id(&self, id: RuntimeId) -> &dyn ErasedRuntimeState {
        &*self.shared.runtimes[id.0 as usize]
    }

    #[inline]
    pub fn runtime<R: Runtime>(&self) -> &R {
        self.shared.runtimes[R::ID.0 as usize]
            .as_any()
            .downcast_ref::<R>()
            .expect("runtime not added to this VM")
    }

    /// No-op without the `stress-minor-gc` feature.
    pub fn arm_gc_stress(&self) {
        self.shared.heap.arm_gc_stress();
    }

    pub fn spawn<F, R>(&self, f: F) -> ThreadHandle<R>
    where
        F: FnOnce(&mut Thread) -> R + Send + 'static,
        R: Send + 'static,
    {
        let id = self.next_thread_id();
        let slot = self.shared.threads.create_pending(id);
        let mailbox = Mailbox::from_sync(self.clone(), slot.sync());
        let vm = self.clone();
        let join = std::thread::spawn(move || {
            struct DetachGuard(Option<Thread>);
            impl Drop for DetachGuard {
                fn drop(&mut self) {
                    if let Some(thread) = self.0.take() {
                        thread.finish_and_detach();
                    }
                }
            }
            let thread = vm.attach_with_slot(slot);
            let mut guard = DetachGuard(Some(thread));
            f(guard.0.as_mut().expect("attached thread"))
        });
        ThreadHandle { id, mailbox, join }
    }
}

/// Join handle and mailbox endpoint for a thread created by [`VM::spawn`].
pub struct ThreadHandle<R> {
    id: ThreadId,
    mailbox: Mailbox,
    join: std::thread::JoinHandle<R>,
}

impl<R> ThreadHandle<R> {
    #[inline(always)]
    pub fn id(&self) -> ThreadId {
        self.id
    }

    pub fn mailbox(&self) -> Mailbox {
        self.mailbox.clone()
    }

    pub fn join(self) -> std::thread::Result<R> {
        self.join.join()
    }
}

#[cfg(feature = "jit")]
impl VM {
    pub fn disable_jit(&self) {
        self.shared.jit.disable();
    }

    #[inline(always)]
    pub fn jit(&self) -> &JitState {
        &self.shared.jit
    }

    /// Registers a JIT backend to enable queuing hotness requests.
    pub fn register_jit(&self) -> bool {
        self.shared.jit.register()
    }
}
