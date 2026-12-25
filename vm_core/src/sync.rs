use crate::{
    AtomicI64Object, Dynamic, EdgeVisitable, GcSlot, Handle, HandleScope, Heap, HeapRef, MaybeWeak,
    OuterMailbox, ParkRequest, RawValue, ThreadId, ThreadObject, ThreadState, VM, Value, Visitor,
    WEAK_PTR, WakePortObject,
};
use core::{marker::PhantomData, ops::Deref};
use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    sync::{
        Arc, Condvar, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

pub struct MonitorEntry {
    pub watcher: Weak<SyncState>,
    pub reference: GcSlot<Dynamic>,
}

// Safety: `reference` is accessed atomically and visited on STW GC.
unsafe impl Send for MonitorEntry {}

impl MonitorEntry {
    pub fn new(watcher: &Arc<SyncState>, reference: Value<'_>) -> Self {
        Self {
            watcher: Arc::downgrade(watcher),
            // Safety: rooted in `SyncState::watchers`, visited on STW GC.
            reference: unsafe { GcSlot::from_raw(reference.raw()) },
        }
    }
}

/// `Parked` = unmounted virtual (wakes via `WakePort`);
/// `Blocked` = OS or pinned virtual (wakes via `Condvar`).
/// `Running`, `Parking`, `Blocked`, and `Closing` hold exclusive `MountedTask` ownership.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ExecState {
    Runnable,
    Running,
    Parking,
    Parked,
    Blocked,
    Closing,
    Terminated,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum MountOutcome {
    Yielded,
    Parked,
    Terminated,
    Busy,
}

/// Result of attempting to wake a waiter from a wait source.
pub enum WakeClaim {
    Ignored,
    WokenBlocked,
    PushVirtual(Arc<WakePortState>),
}

pub enum WaitKind {
    Futex,
    Mailbox,
    Join(Arc<SyncState>),
    Sleep,
}

/// Wait registration carried by a suspended virtual thread for resume/cancel cleanup.
pub struct ActiveWait {
    pub kind: WaitKind,
    pub deadline: Option<Instant>,
    pub has_timer: bool,
}

pub enum RegisterOutcome {
    Ready,
    Closed,
    Registered,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum WaitResult {
    Ready,
    Parked,
    TimedOut,
    Cancelled,
    Closed,
    Shutdown,
}

pub trait WaitSource {
    /// Cleans up wait registration; returns `true` if already satisfied.
    fn cleanup(&mut self, vm: &VM, heap: &Heap, state: &ThreadState, sync: &Arc<SyncState>)
    -> bool;

    fn try_register(
        &mut self,
        vm: &VM,
        heap: &Heap,
        state: &ThreadState,
        sync: &Arc<SyncState>,
    ) -> RegisterOutcome;

    fn wait_kind(&self) -> WaitKind;
}

/// Central wait driver for mailbox, join, futex, and sleep.
pub fn wait_on(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    timeout: Option<Duration>,
    source: &mut impl WaitSource,
) -> WaitResult {
    let sync = state.sync_arc();

    let deadline = match state.take_active_wait() {
        Some(active) => {
            if active.has_timer {
                vm.timers().cancel(&sync);
            }
            if source.cleanup(vm, heap, state, &sync) {
                return WaitResult::Ready;
            }
            active.deadline
        }
        None => timeout.and_then(|d| Instant::now().checked_add(d)),
    };

    let can_unmount = state.can_unmount(heap);

    loop {
        if vm.is_shutdown() || heap.safepoint_poll() {
            return WaitResult::Shutdown;
        }
        if sync.is_cancelled() {
            return WaitResult::Cancelled;
        }
        if let Some(deadline) = deadline
            && Instant::now() >= deadline
        {
            return WaitResult::TimedOut;
        }
        if !sync.begin_parking() {
            return WaitResult::Cancelled;
        }

        match source.try_register(vm, heap, state, &sync) {
            RegisterOutcome::Ready => {
                sync.abort_parking();
                return WaitResult::Ready;
            }
            RegisterOutcome::Closed => {
                sync.abort_parking();
                return WaitResult::Closed;
            }
            RegisterOutcome::Registered => {}
        }

        if can_unmount {
            let has_timer = match deadline {
                Some(deadline) => vm.timers().register(deadline, Arc::clone(&sync)),
                None => false,
            };
            state.set_active_wait(ActiveWait {
                kind: source.wait_kind(),
                deadline,
                has_timer,
            });
            state.request_retry();
            return WaitResult::Parked;
        }

        let timed_out = sync.wait_blocked(heap, deadline);
        if source.cleanup(vm, heap, state, &sync) {
            return WaitResult::Ready;
        }
        if timed_out {
            return WaitResult::TimedOut;
        }
    }
}

struct SyncInner {
    state: ExecState,
    cancelled: bool,
    wake_port: Option<Arc<WakePortState>>,
}

struct DeathWatchers {
    monitors_closed: bool,
    joiners_closed: bool,
    joiners: Vec<Arc<SyncState>>,
    monitors: Vec<MonitorEntry>,
}

/// Lock order (acyclic):
/// 1. `SyncState::watchers` -> `OuterMailbox` / `FutexTable` / `TimerService`
/// 2. `SyncState::inner`
/// 3. `WakePortState::inner`
pub struct SyncState {
    id: ThreadId,
    inner: Mutex<SyncInner>,
    park_event: Condvar,
    finished_flag: AtomicBool,
    cancelled_flag: AtomicBool,
    watchers: Mutex<DeathWatchers>,
    thread_object: GcSlot<Option<ThreadObject>>,
    mailbox: OnceLock<OuterMailbox>,
    state: OnceLock<ThreadState>,
}

// Safety: `state` is accessed only via exclusive `MountedTask` (guarded by `inner.state`) or STW GC;
// `thread_object` is accessed atomically and visited by STW GC via `ThreadRegistry`.
unsafe impl Send for SyncState {}
unsafe impl Sync for SyncState {}

impl SyncState {
    pub fn new(id: ThreadId, initial_state: ExecState) -> Arc<Self> {
        Arc::new(Self {
            id,
            inner: Mutex::new(SyncInner {
                state: initial_state,
                cancelled: false,
                wake_port: None,
            }),
            park_event: Condvar::new(),
            finished_flag: AtomicBool::new(false),
            cancelled_flag: AtomicBool::new(false),
            watchers: Mutex::new(DeathWatchers {
                monitors_closed: false,
                joiners_closed: false,
                joiners: Vec::new(),
                monitors: Vec::new(),
            }),
            // Safety: visited on every STW GC while registered in `ThreadRegistry`.
            thread_object: unsafe { GcSlot::new_none() },
            mailbox: OnceLock::new(),
            state: OnceLock::new(),
        })
    }

    pub fn with_fill(
        fill: Value<'_>,
        undefined: Value<'_>,
        id: ThreadId,
        initial_state: ExecState,
    ) -> Arc<Self> {
        let sync = Self::new(id, initial_state);
        let _ = sync.state.set(ThreadState::with_fill(
            fill,
            undefined,
            id,
            Arc::downgrade(&sync),
        ));
        sync
    }

    pub fn new_for_heap(heap: &Heap, id: ThreadId, initial_state: ExecState) -> Arc<Self> {
        let the_hole = heap.known().the_hole.get(heap).erase();
        let undefined = heap.known().undefined.get(heap).erase();
        Self::with_fill(the_hole, undefined, id, initial_state)
    }

    pub fn id(&self) -> ThreadId {
        self.id
    }

    pub fn is_mounted(&self) -> bool {
        matches!(
            self.inner.lock().unwrap().state,
            ExecState::Running | ExecState::Parking | ExecState::Blocked | ExecState::Closing
        )
    }

    pub fn try_mount_for_run(self: &Arc<Self>) -> Result<MountedTask, MountOutcome> {
        if self.state.get().is_none() {
            return Err(MountOutcome::Busy);
        }
        let mut inner = self.inner.lock().unwrap();
        match inner.state {
            ExecState::Runnable => {
                inner.state = ExecState::Running;
                Ok(MountedTask::new(Arc::clone(self)))
            }
            ExecState::Closing | ExecState::Terminated => Err(MountOutcome::Terminated),
            ExecState::Running | ExecState::Parking | ExecState::Parked | ExecState::Blocked => {
                Err(MountOutcome::Busy)
            }
        }
    }

    pub fn try_mount_for_close(self: &Arc<Self>) -> Option<MountedTask> {
        if self.state.get().is_none() {
            return None;
        }
        let mut inner = self.inner.lock().unwrap();
        match inner.state {
            ExecState::Runnable | ExecState::Parked => {
                inner.state = ExecState::Closing;
                Some(MountedTask::new(Arc::clone(self)))
            }
            ExecState::Running
            | ExecState::Parking
            | ExecState::Blocked
            | ExecState::Closing
            | ExecState::Terminated => None,
        }
    }

    pub fn mount_or_init(self: &Arc<Self>, heap: &Heap) -> MountedTask {
        self.state.get_or_init(|| {
            let the_hole = heap.known().the_hole.get(heap).erase();
            let undefined = heap.known().undefined.get(heap).erase();
            ThreadState::with_fill(the_hole, undefined, self.id, Arc::downgrade(self))
        });
        self.try_mount_for_run()
            .expect("cannot attach a task that is already mounted")
    }

    fn release_mount_on_drop(&self) {
        let mut inner = self.inner.lock().unwrap();
        match inner.state {
            ExecState::Running | ExecState::Parking | ExecState::Blocked => {
                inner.state = ExecState::Runnable;
            }
            ExecState::Closing => {
                inner.state = ExecState::Terminated;
            }
            ExecState::Runnable | ExecState::Parked | ExecState::Terminated => {}
        }
    }

    pub fn set_thread_object(&self, thread: HeapRef<'_, ThreadObject>) {
        self.thread_object
            .as_raw()
            .store_atomic(thread.raw().to_bits(), Ordering::Release);
    }

    pub fn thread_object<'h>(&self, heap: &'h Heap) -> Option<HeapRef<'h, ThreadObject>> {
        self.thread_object.get_acquire(heap)
    }

    pub fn set_wake_port(self: &Arc<Self>, port: Option<Arc<WakePortState>>) -> bool {
        if let Some(ref p) = port
            && !p.attach(self)
        {
            return false;
        }
        let previous = {
            let mut inner = self.inner.lock().unwrap();
            core::mem::replace(&mut inner.wake_port, port)
        };
        if let Some(old_port) = previous {
            old_port.detach(self);
        }
        true
    }

    pub fn is_finished(&self) -> bool {
        self.finished_flag.load(Ordering::Acquire)
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled_flag.load(Ordering::SeqCst)
    }

    pub fn is_runnable(&self) -> bool {
        self.inner.lock().unwrap().state == ExecState::Runnable
    }

    pub fn mailbox(&self) -> Option<&OuterMailbox> {
        self.mailbox.get()
    }

    pub fn mailbox_or_init(&self) -> &OuterMailbox {
        self.mailbox.get_or_init(OuterMailbox::new)
    }

    pub fn begin_parking(&self) -> bool {
        let mut inner = self.inner.lock().unwrap();
        if inner.cancelled {
            return false;
        }
        inner.state = ExecState::Parking;
        true
    }

    pub fn abort_parking(&self) {
        let mut inner = self.inner.lock().unwrap();
        if matches!(inner.state, ExecState::Parking | ExecState::Runnable) {
            inner.state = ExecState::Running;
        }
    }

    /// Blocks an OS thread or pinned virtual thread until woken or `deadline` expires.
    pub fn wait_blocked(&self, heap: &mut Heap, deadline: Option<Instant>) -> bool {
        heap.enter_syscall(|| {
            let mut inner = self.inner.lock().unwrap();
            if inner.state != ExecState::Parking || inner.cancelled {
                if !matches!(inner.state, ExecState::Closing | ExecState::Terminated) {
                    inner.state = ExecState::Running;
                }
                return false;
            }
            inner.state = ExecState::Blocked;
            let timed_out = match deadline {
                Some(deadline) => loop {
                    if inner.state != ExecState::Blocked {
                        break false;
                    }
                    let now = Instant::now();
                    if now >= deadline {
                        inner.state = ExecState::Running;
                        break true;
                    }
                    let (next, _) = self.park_event.wait_timeout(inner, deadline - now).unwrap();
                    inner = next;
                },
                None => {
                    while inner.state == ExecState::Blocked {
                        inner = self.park_event.wait(inner).unwrap();
                    }
                    false
                }
            };
            if inner.state == ExecState::Runnable {
                inner.state = ExecState::Running;
            }
            timed_out
        })
    }

    fn claim_wake_locked(&self, inner: &mut SyncInner, push_virtual: bool) -> WakeClaim {
        match inner.state {
            ExecState::Parking => {
                inner.state = ExecState::Runnable;
                WakeClaim::WokenBlocked
            }
            ExecState::Parked => {
                inner.state = ExecState::Runnable;
                match push_virtual.then(|| inner.wake_port.clone()).flatten() {
                    Some(port) => WakeClaim::PushVirtual(port),
                    None => WakeClaim::WokenBlocked,
                }
            }
            ExecState::Blocked => {
                inner.state = ExecState::Runnable;
                self.park_event.notify_one();
                WakeClaim::WokenBlocked
            }
            ExecState::Runnable
            | ExecState::Running
            | ExecState::Closing
            | ExecState::Terminated => WakeClaim::Ignored,
        }
    }

    pub fn try_claim_wake(&self) -> WakeClaim {
        let mut inner = self.inner.lock().unwrap();
        self.claim_wake_locked(&mut inner, true)
    }

    pub fn cancel(self: &Arc<Self>, push_to_port: bool) -> bool {
        let claim = {
            let mut inner = self.inner.lock().unwrap();
            inner.cancelled = true;
            self.cancelled_flag.store(true, Ordering::SeqCst);
            self.claim_wake_locked(&mut inner, push_to_port)
        };
        match claim {
            WakeClaim::Ignored => false,
            WakeClaim::WokenBlocked => true,
            WakeClaim::PushVirtual(port) => {
                port.push_sync(Arc::clone(self));
                true
            }
        }
    }

    pub fn try_add_joiner(&self, waiter: Arc<SyncState>) -> bool {
        let mut watchers = self.watchers.lock().unwrap();
        if watchers.joiners_closed || self.is_finished() {
            watchers.joiners_closed = true;
            return false;
        }
        watchers.joiners.push(waiter);
        true
    }

    pub fn remove_joiner(&self, waiter: &Arc<SyncState>) {
        let mut watchers = self.watchers.lock().unwrap();
        if let Some(pos) = watchers
            .joiners
            .iter()
            .position(|entry| Arc::ptr_eq(entry, waiter))
        {
            watchers.joiners.swap_remove(pos);
        }
    }

    pub fn try_add_monitor(&self, entry: MonitorEntry) -> bool {
        let mut watchers = self.watchers.lock().unwrap();
        if watchers.monitors_closed || self.is_finished() {
            watchers.monitors_closed = true;
            return false;
        }
        watchers.monitors.push(entry);
        true
    }

    pub fn remove_monitor(&self, heap: &Heap, reference: Value<'_>) -> bool {
        let mut watchers = self.watchers.lock().unwrap();
        if let Some(pos) = watchers
            .monitors
            .iter()
            .position(|entry| entry.reference.get_acquire(heap) == reference)
        {
            watchers.monitors.swap_remove(pos);
            true
        } else {
            false
        }
    }

    /// Closes monitor registration while keeping entries until delivery commits.
    pub fn snapshot_monitors_for_finish<'s>(
        &self,
        heap: &Heap,
        scope: &'s HandleScope<'_>,
    ) -> Vec<(Weak<SyncState>, Handle<'s, Dynamic>)> {
        let mut watchers = self.watchers.lock().unwrap();
        watchers.monitors_closed = true;
        watchers
            .monitors
            .iter()
            .map(|entry| {
                (
                    entry.watcher.clone(),
                    scope.handle(entry.reference.get_acquire(heap)),
                )
            })
            .collect()
    }

    /// Removes `reference` and pushes `message` under `watchers` to linearize with `demonitor`.
    ///
    /// # Safety
    /// `message` must already be safe to transfer across threads.
    pub unsafe fn deliver_monitor_if_active(
        &self,
        heap: &Heap,
        reference: Value<'_>,
        watcher: &SyncState,
        message: Value<'_>,
    ) {
        let wake_target = {
            let mut watchers = self.watchers.lock().unwrap();
            let Some(pos) = watchers
                .monitors
                .iter()
                .position(|entry| entry.reference.get_acquire(heap) == reference)
            else {
                return;
            };
            watchers.monitors.swap_remove(pos);
            // Safety: `message` is transfer-safe; lock order `watchers -> OuterMailbox -> inner`.
            unsafe { watcher.mailbox_or_init().push_no_wake(watcher, message) }.1
        };
        if let Some((waiter, port)) = wake_target {
            port.push_sync(waiter);
        }
    }

    pub fn finish(&self) {
        {
            let mut inner = self.inner.lock().unwrap();
            inner.state = ExecState::Terminated;
            inner.wake_port = None;
            self.park_event.notify_all();
        }
        self.finished_flag.store(true, Ordering::SeqCst);
        std::sync::atomic::fence(Ordering::SeqCst);
        if let Some(mailbox) = self.mailbox.get() {
            mailbox.close();
        }

        let to_push = {
            let mut watchers = self.watchers.lock().unwrap();
            watchers.monitors_closed = true;
            watchers.joiners_closed = true;
            watchers.monitors.clear();
            let joiners = core::mem::take(&mut watchers.joiners);
            let mut pushes = Vec::new();
            for waiter in joiners {
                if let WakeClaim::PushVirtual(port) = waiter.try_claim_wake() {
                    pushes.push((waiter, port));
                }
            }
            pushes
        };
        for (waiter, port) in to_push {
            port.push_sync(waiter);
        }
    }

    /// # Safety
    /// Must only be called during STW GC.
    pub unsafe fn visit_edges(&self, visitor: &mut dyn Visitor) {
        visitor.visit(self.thread_object.as_raw());
        for entry in &self.watchers.lock().unwrap().monitors {
            visitor.visit(entry.reference.as_raw());
        }
        if let Some(mailbox) = self.mailbox.get() {
            mailbox.visit_edges(visitor);
        }
        if let Some(state) = self.state.get() {
            state.visit_edges(visitor);
        }
    }
}

/// Exclusive mount guard for a task's `ThreadState` (pinned to one carrier thread).
pub struct MountedTask {
    sync: Arc<SyncState>,
    released: bool,
    _not_send_sync: PhantomData<*mut ()>,
}

impl MountedTask {
    fn new(sync: Arc<SyncState>) -> Self {
        Self {
            sync,
            released: false,
            _not_send_sync: PhantomData,
        }
    }

    pub fn id(&self) -> ThreadId {
        self.sync.id()
    }

    pub fn sync(&self) -> &Arc<SyncState> {
        &self.sync
    }

    pub fn state(&self) -> &ThreadState {
        self.sync.state.get().expect("mounted task state")
    }

    /// Atomically unmounts on yield/park, or returns `Err(self)` in `Closing` if the port closed.
    pub fn unmount(mut self, kind: ParkRequest, shutdown: bool) -> Result<MountOutcome, Self> {
        self.reset_rust_stack_base();
        let outcome = {
            let mut inner = self.sync.inner.lock().unwrap();
            if shutdown || inner.wake_port.as_ref().is_some_and(|p| p.is_closed()) {
                inner.state = ExecState::Closing;
                None
            } else {
                let outcome = match kind {
                    ParkRequest::Yield => match inner.state {
                        ExecState::Running | ExecState::Runnable => {
                            inner.state = ExecState::Runnable;
                            MountOutcome::Yielded
                        }
                        ExecState::Closing | ExecState::Terminated => MountOutcome::Terminated,
                        _ => MountOutcome::Yielded,
                    },
                    ParkRequest::Retry => match inner.state {
                        ExecState::Parking => {
                            if inner.cancelled {
                                inner.state = ExecState::Runnable;
                                MountOutcome::Yielded
                            } else {
                                inner.state = ExecState::Parked;
                                MountOutcome::Parked
                            }
                        }
                        ExecState::Runnable => MountOutcome::Yielded,
                        ExecState::Closing | ExecState::Terminated => MountOutcome::Terminated,
                        _ => MountOutcome::Yielded,
                    },
                };
                Some(outcome)
            }
        };
        match outcome {
            Some(outcome) => {
                self.released = true;
                Ok(outcome)
            }
            None => Err(self),
        }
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
        if !self.released {
            self.reset_rust_stack_base();
            self.sync.release_mount_on_drop();
        }
    }
}

struct WakePortInner {
    ready: VecDeque<Arc<SyncState>>,
    closed: bool,
    attached: Vec<Weak<SyncState>>,
    wake_fd: Option<(i32, i32)>,
}

impl WakePortInner {
    fn pop_live(&mut self) -> Option<Arc<SyncState>> {
        while let Some(sync) = self.ready.pop_front() {
            if !sync.is_finished() {
                return Some(sync);
            }
        }
        None
    }
}

/// Native wake inbox connecting VM wakeups to a userspace scheduler.
pub struct WakePortState {
    inner: Mutex<WakePortInner>,
    available: Condvar,
    closed_flag: AtomicBool,
}

impl WakePortState {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(WakePortInner {
                ready: VecDeque::new(),
                closed: false,
                attached: Vec::new(),
                wake_fd: None,
            }),
            available: Condvar::new(),
            closed_flag: AtomicBool::new(false),
        })
    }

    pub fn attach(&self, sync: &Arc<SyncState>) -> bool {
        let mut inner = self.inner.lock().unwrap();
        if inner.closed {
            return false;
        }
        if inner.attached.len() >= 64 {
            inner.attached.retain(|w| w.strong_count() > 0);
        }
        inner.attached.push(Arc::downgrade(sync));
        true
    }

    pub fn detach(&self, sync: &Arc<SyncState>) {
        let mut inner = self.inner.lock().unwrap();
        let ptr = Arc::as_ptr(sync);
        inner
            .attached
            .retain(|w| w.strong_count() > 0 && w.as_ptr() != ptr);
    }

    pub fn push_sync(&self, sync: Arc<SyncState>) -> bool {
        let wake_fd = {
            let mut inner = self.inner.lock().unwrap();
            if inner.closed {
                return false;
            }
            inner.ready.push_back(sync);
            self.available.notify_one();
            inner.wake_fd
        };
        if let Some((poller_fd, wake_fd)) = wake_fd {
            let _ = syscalls::poller::wake(poller_fd, wake_fd);
        }
        true
    }

    pub fn try_take(&self) -> Option<Arc<SyncState>> {
        self.inner.lock().unwrap().pop_live()
    }

    pub fn take(&self, heap: &mut Heap, timeout: Option<Duration>) -> Option<Arc<SyncState>> {
        if let Some(sync) = self.try_take() {
            return Some(sync);
        }
        if timeout == Some(Duration::ZERO) {
            return None;
        }
        let deadline = timeout.and_then(|d| Instant::now().checked_add(d));
        heap.enter_syscall(|| {
            let mut inner = self.inner.lock().unwrap();
            loop {
                if let Some(sync) = inner.pop_live() {
                    return Some(sync);
                }
                if inner.closed {
                    return None;
                }
                match deadline {
                    Some(deadline) => {
                        let now = Instant::now();
                        if now >= deadline {
                            return None;
                        }
                        let (next, _) = self.available.wait_timeout(inner, deadline - now).unwrap();
                        inner = next;
                    }
                    None => inner = self.available.wait(inner).unwrap(),
                }
            }
        })
    }

    pub fn set_wake_fd(&self, poller_fd: i32, wake_fd: i32) {
        self.inner.lock().unwrap().wake_fd = Some((poller_fd, wake_fd));
    }

    pub fn clear_wake_fd(&self) {
        self.inner.lock().unwrap().wake_fd = None;
    }

    pub fn is_closed(&self) -> bool {
        self.closed_flag.load(Ordering::SeqCst)
    }

    pub fn close_and_take_attached(&self) -> Vec<Arc<SyncState>> {
        let (attached, wake_fd) = {
            let mut inner = self.inner.lock().unwrap();
            inner.closed = true;
            self.closed_flag.store(true, Ordering::SeqCst);
            inner.ready.clear();
            let attached = core::mem::take(&mut inner.attached);
            let wake_fd = inner.wake_fd;
            self.available.notify_all();
            (attached, wake_fd)
        };
        if let Some((poller_fd, wake_fd)) = wake_fd {
            let _ = syscalls::poller::wake(poller_fd, wake_fd);
        }
        attached.into_iter().filter_map(|w| w.upgrade()).collect()
    }
}

struct WakePortEntry {
    state: Arc<WakePortState>,
    owner: Option<GcSlot<MaybeWeak<WakePortObject>>>,
}

// Safety: `owner` is visited on every STW GC and only accessed atomically.
unsafe impl Send for WakePortEntry {}

#[derive(Default)]
struct WakePortTable {
    slots: Vec<Option<WakePortEntry>>,
    free: Vec<usize>,
}

/// Slot registry for live `WakePortObject`s; weak owner slots allow GC auto-reaping.
#[derive(Default)]
pub struct WakePortRegistry {
    table: Mutex<WakePortTable>,
}

impl WakePortRegistry {
    pub fn create(&self) -> (usize, Arc<WakePortState>) {
        let port = WakePortState::new();
        let entry = WakePortEntry {
            state: Arc::clone(&port),
            owner: None,
        };
        let mut table = self.table.lock().unwrap();
        let slot = if let Some(slot) = table.free.pop() {
            table.slots[slot] = Some(entry);
            slot
        } else {
            let slot = table.slots.len();
            table.slots.push(Some(entry));
            slot
        };
        (slot, port)
    }

    pub fn bind_owner(&self, slot: usize, owner: HeapRef<'_, WakePortObject>) {
        let mut table = self.table.lock().unwrap();
        if let Some(Some(entry)) = table.slots.get_mut(slot) {
            let weak = RawValue::from_bits(owner.raw().to_bits() | WEAK_PTR);
            // Safety: visited by `WakePortRegistry::visit_edges` during STW GC.
            entry.owner = Some(unsafe { GcSlot::from_raw(weak) });
        }
    }

    pub fn get(&self, slot: usize) -> Option<Arc<WakePortState>> {
        self.table
            .lock()
            .unwrap()
            .slots
            .get(slot)
            .and_then(|entry| entry.as_ref().map(|e| Arc::clone(&e.state)))
    }

    pub fn remove(&self, slot: usize) -> Option<Arc<WakePortState>> {
        let mut table = self.table.lock().unwrap();
        let entry = table.slots.get_mut(slot)?.take()?;
        table.free.push(slot);
        Some(entry.state)
    }

    pub fn take_reaped(&self) -> Vec<Arc<WakePortState>> {
        let mut table = self.table.lock().unwrap();
        let mut dead = Vec::new();
        for slot in 0..table.slots.len() {
            let cleared = table.slots[slot]
                .as_ref()
                .and_then(|e| e.owner.as_ref())
                .is_some_and(GcSlot::is_cleared);
            if cleared && let Some(entry) = table.slots[slot].take() {
                table.free.push(slot);
                dead.push(entry.state);
            }
        }
        dead
    }

    pub fn close_all(&self) {
        let ports: Vec<Arc<WakePortState>> = {
            let table = self.table.lock().unwrap();
            table
                .slots
                .iter()
                .filter_map(|entry| entry.as_ref().map(|e| Arc::clone(&e.state)))
                .collect()
        };
        for port in ports {
            let _ = port.close_and_take_attached();
        }
    }

    pub fn visit_edges(&self, visitor: &mut dyn Visitor) {
        let table = self.table.lock().unwrap();
        for entry in table.slots.iter().flatten() {
            if let Some(owner) = &entry.owner {
                visitor.visit(owner.as_raw());
            }
        }
    }
}

struct TimerInner {
    tree: BTreeSet<(Instant, usize)>,
    entries: HashMap<usize, (Instant, Arc<SyncState>)>,
    started: bool,
    shutdown: bool,
}

/// Lazy timer heap for virtual-thread timed waits, keyed by `Arc::as_ptr(&sync)`.
pub struct TimerService {
    inner: Mutex<TimerInner>,
    event: Condvar,
}

impl TimerService {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(TimerInner {
                tree: BTreeSet::new(),
                entries: HashMap::new(),
                started: false,
                shutdown: false,
            }),
            event: Condvar::new(),
        })
    }

    pub fn register(self: &Arc<Self>, deadline: Instant, sync: Arc<SyncState>) -> bool {
        let key = Arc::as_ptr(&sync) as usize;
        let mut inner = self.inner.lock().unwrap();
        if inner.shutdown || sync.inner.lock().unwrap().state != ExecState::Parking {
            return false;
        }
        if !inner.started {
            inner.started = true;
            let service = Arc::clone(self);
            let _ = std::thread::Builder::new()
                .name("kette-timer".into())
                .spawn(move || service.run());
        }
        if let Some((old_deadline, _)) = inner.entries.insert(key, (deadline, sync)) {
            inner.tree.remove(&(old_deadline, key));
        }
        inner.tree.insert((deadline, key));
        if inner
            .tree
            .first()
            .is_some_and(|&(first, _)| first == deadline)
        {
            self.event.notify_one();
        }
        true
    }

    pub fn cancel(&self, sync: &Arc<SyncState>) {
        let key = Arc::as_ptr(sync) as usize;
        let mut inner = self.inner.lock().unwrap();
        if let Some((deadline, _)) = inner.entries.remove(&key) {
            inner.tree.remove(&(deadline, key));
        }
    }

    pub fn shutdown(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.shutdown = true;
        inner.tree.clear();
        inner.entries.clear();
        self.event.notify_all();
    }

    fn run(self: Arc<Self>) {
        loop {
            let to_push = {
                let mut inner = self.inner.lock().unwrap();
                loop {
                    if inner.shutdown {
                        return;
                    }
                    let Some(&(next_deadline, _)) = inner.tree.first() else {
                        inner = self.event.wait(inner).unwrap();
                        continue;
                    };
                    let now = Instant::now();
                    if next_deadline <= now {
                        break;
                    }
                    let (next, _) = self.event.wait_timeout(inner, next_deadline - now).unwrap();
                    inner = next;
                }

                let now = Instant::now();
                let mut pushes = Vec::new();
                while let Some(&(deadline, key)) = inner.tree.first() {
                    if deadline > now {
                        break;
                    }
                    inner.tree.pop_first();
                    if let Some((_, sync)) = inner.entries.remove(&key)
                        && let WakeClaim::PushVirtual(port) = sync.try_claim_wake()
                    {
                        pushes.push((sync, port));
                    }
                }
                pushes
            };

            for (sync, port) in to_push {
                port.push_sync(sync);
            }
        }
    }
}

struct FutexWaiter {
    target: GcSlot<AtomicI64Object>,
    sync: Arc<SyncState>,
}

// Safety: `target` is only read atomically and visited on every STW GC.
unsafe impl Send for FutexWaiter {}

/// Moving-GC-safe wait table backing `Thread.wait` / `wakeOne` / `wakeAll`.
#[derive(Default)]
pub struct FutexTable {
    waiters: Mutex<Vec<FutexWaiter>>,
    count: AtomicUsize,
}

impl FutexTable {
    pub fn register_if_equal(
        &self,
        target: HeapRef<'_, AtomicI64Object>,
        expected: i64,
        sync: Arc<SyncState>,
    ) -> bool {
        let mut list = self.waiters.lock().unwrap();
        if target.value.load(Ordering::SeqCst) != expected {
            return false;
        }
        list.push(FutexWaiter {
            // Safety: `FutexTable` lives on `SharedVM` and visits all entries on STW GC.
            target: unsafe { GcSlot::from_raw(target.raw()) },
            sync,
        });
        self.count.fetch_add(1, Ordering::SeqCst);
        true
    }

    /// Returns `true` if `sync` was still queued, `false` if already woken.
    pub fn remove_waiter(&self, sync: &Arc<SyncState>) -> bool {
        let mut list = self.waiters.lock().unwrap();
        if let Some(pos) = list.iter().position(|w| Arc::ptr_eq(&w.sync, sync)) {
            list.remove(pos);
            self.count.fetch_sub(1, Ordering::SeqCst);
            true
        } else {
            false
        }
    }

    pub fn wake(
        &self,
        heap: &Heap,
        target: HeapRef<'_, AtomicI64Object>,
        max_count: usize,
    ) -> usize {
        if max_count == 0 || self.count.load(Ordering::SeqCst) == 0 {
            return 0;
        }
        let (woken, to_push) = {
            let mut list = self.waiters.lock().unwrap();
            let mut woken = 0usize;
            let mut pushes = Vec::new();
            let mut idx = 0usize;
            while idx < list.len() && woken < max_count {
                if list[idx].target.get_acquire(heap) == target {
                    let waiter = list.remove(idx);
                    self.count.fetch_sub(1, Ordering::SeqCst);
                    match waiter.sync.try_claim_wake() {
                        WakeClaim::Ignored => {}
                        WakeClaim::WokenBlocked => woken += 1,
                        WakeClaim::PushVirtual(port) => {
                            pushes.push((waiter.sync, port));
                            woken += 1;
                        }
                    }
                } else {
                    idx += 1;
                }
            }
            (woken, pushes)
        };
        for (sync, port) in to_push {
            port.push_sync(sync);
        }
        woken
    }

    pub fn visit_edges(&self, visitor: &mut dyn Visitor) {
        let list = self.waiters.lock().unwrap();
        for waiter in list.iter() {
            visitor.visit(waiter.target.as_raw());
        }
    }
}
