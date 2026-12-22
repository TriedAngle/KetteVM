use crate::{
    CloneError, Cloner, Dynamic, EdgeVisitable, GcObject, Handle, HandleScope, Heap, HeapRef, Name,
    RawCell, RawValue, Register, Rootable, Smi, SyncState, ThreadId, ThreadObject, ThreadRoot,
    ThreadState, VM, Value, Visitor,
};
use std::{
    collections::VecDeque,
    sync::{
        Arc, Condvar, Mutex, Weak,
        atomic::{AtomicU64, AtomicUsize, Ordering, fence},
    },
    time::{Duration, Instant},
};

/// Outcome of waiting for a message in the current thread's mailbox.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum WaitOutcome {
    Ready,
    /// Virtual thread parked and will retry the wait instruction on resume.
    Parked,
    TimedOut,
    Interrupted,
    Closed,
}

struct OuterEntry {
    value: RawCell,
    seq: u64,
}

struct OuterQueue {
    messages: VecDeque<OuterEntry>,
    waiting_virtual: Option<ThreadRoot>,
    platform_waiting: bool,
    closed: bool,
}

/// Shared MPSC outer queue lazily allocated on `SyncState`.
pub struct OuterMailbox {
    queue: Mutex<OuterQueue>,
    available: Condvar,
    total_len: AtomicUsize,
    next_seq: AtomicU64,
}

impl OuterMailbox {
    pub fn new() -> Self {
        Self {
            queue: Mutex::new(OuterQueue {
                messages: VecDeque::new(),
                waiting_virtual: None,
                platform_waiting: false,
                closed: false,
            }),
            available: Condvar::new(),
            total_len: AtomicUsize::new(0),
            next_seq: AtomicU64::new(0),
        }
    }

    pub fn len(&self) -> usize {
        self.total_len.load(Ordering::Acquire)
    }

    pub fn next_seq(&self) -> u64 {
        self.next_seq.load(Ordering::Acquire)
    }

    /// # Safety
    /// `value` must be safe to transfer across threads.
    pub unsafe fn push(&self, sync: &SyncState, value: Value<'_>) -> (bool, Option<ThreadRoot>) {
        debug_assert!(!value.raw().is_weak_ptr(), "weak value sent to mailbox");
        let word = value.raw().to_bits();
        let (queued, wake_virtual, notify_platform) = {
            let mut q = self.queue.lock().unwrap();
            if q.closed || sync.is_finished() {
                q.closed = true;
                (false, None, false)
            } else {
                let seq = self.next_seq.load(Ordering::Relaxed);
                self.next_seq.store(seq + 1, Ordering::Release);
                // Safety: `OuterMailbox` lives on `SyncState` in `ThreadRegistry`,
                // which visits every entry on STW GC.
                let cell = unsafe { RawCell::from_word(word) };
                q.messages.push_back(OuterEntry { value: cell, seq });
                self.total_len.fetch_add(1, Ordering::Release);
                (true, q.waiting_virtual.take(), q.platform_waiting)
            }
        };
        if notify_platform {
            self.available.notify_one();
        }
        (queued, wake_virtual)
    }

    pub fn notify_all(&self) {
        let _guard = self.queue.lock().unwrap();
        self.available.notify_all();
    }

    pub fn close(&self) {
        {
            let mut q = self.queue.lock().unwrap();
            q.closed = true;
            q.messages.clear();
            q.waiting_virtual = None;
            self.total_len.store(0, Ordering::Release);
        }
        self.available.notify_all();
    }

    fn dec_len(&self) {
        self.total_len.fetch_sub(1, Ordering::Release);
    }

    pub fn visit_edges(&self, visitor: &mut dyn Visitor) {
        let q = self.queue.lock().unwrap();
        for entry in &q.messages {
            visitor.visit(&entry.value);
        }
        if let Some(waiter) = &q.waiting_virtual {
            visitor.visit(waiter.as_raw());
        }
    }
}

const RECV_MARK_SLOTS: usize = 8;

struct LocalEntry {
    value: Register<Dynamic>,
    seq: u64,
}

struct RecvMark {
    reference: Register<Dynamic>,
    seq: u64,
}

/// Private single-consumer inner queue with Erlang-style selective-receive cursor.
pub struct LocalMailbox {
    inner: VecDeque<LocalEntry>,
    save: usize,
    marks: Vec<RecvMark>,
    next_mark: usize,
}

impl LocalMailbox {
    pub fn new() -> Self {
        Self {
            inner: VecDeque::new(),
            save: 0,
            marks: Vec::new(),
            next_mark: 0,
        }
    }

    fn append_outer(&mut self, outer: VecDeque<OuterEntry>) {
        self.inner.reserve(outer.len());
        for entry in outer {
            let raw = RawValue::from_bits(entry.value.load_atomic(Ordering::Acquire));
            // Safety: `LocalMailbox` lives on `ThreadState`, visited on every STW GC,
            // and `OuterMailbox::push` rejects weak pointers.
            let reg = unsafe { Register::from_raw(raw) };
            self.inner.push_back(LocalEntry {
                value: reg,
                seq: entry.seq,
            });
        }
    }

    pub fn has_at_save(&self) -> bool {
        self.save < self.inner.len()
    }

    pub fn peek<'h>(&self, heap: &'h Heap) -> Option<Value<'h>> {
        self.inner.get(self.save).map(|entry| entry.value.get(heap))
    }

    pub fn take_at_save<'h>(&mut self, heap: &'h Heap) -> Option<Value<'h>> {
        let entry = self.inner.remove(self.save)?;
        self.save = 0;
        Some(entry.value.get(heap))
    }

    pub fn skip(&mut self) {
        if self.save < self.inner.len() {
            self.save += 1;
        }
    }

    pub fn reset(&mut self) {
        self.save = 0;
    }

    pub fn record_mark(&mut self, reference: Value<'_>, seq: u64) {
        debug_assert!(!reference.raw().is_weak_ptr(), "weak ref in receive mark");
        // Safety: `LocalMailbox` lives on `ThreadState` and visits `marks` on STW GC.
        let reference = unsafe { Register::from_value(reference) };
        if self.marks.len() < RECV_MARK_SLOTS {
            self.marks.push(RecvMark { reference, seq });
        } else {
            let slot = self.next_mark % RECV_MARK_SLOTS;
            self.marks[slot] = RecvMark { reference, seq };
        }
        self.next_mark = self.next_mark.wrapping_add(1);
    }

    pub fn seek_ref(&mut self, heap: &Heap, reference: Value<'_>) -> bool {
        if let Some(mark) = self
            .marks
            .iter()
            .rev()
            .find(|entry| entry.reference.get(heap) == reference)
        {
            self.save = self.inner.partition_point(|entry| entry.seq < mark.seq);
            true
        } else {
            self.save = 0;
            false
        }
    }
}

impl EdgeVisitable for LocalMailbox {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        for entry in &self.inner {
            visitor.visit_root(entry.value.as_cell());
        }
        for mark in &self.marks {
            visitor.visit_root(mark.reference.as_cell());
        }
    }
}

/// Non-owning send handle to a VM thread's mailbox.
#[derive(Clone)]
pub struct Mailbox {
    vm: VM,
    id: ThreadId,
    sync: Weak<SyncState>,
}

impl Mailbox {
    pub fn from_sync(vm: VM, sync: &Arc<SyncState>) -> Self {
        Self {
            vm,
            id: sync.id(),
            sync: Arc::downgrade(sync),
        }
    }

    #[inline(always)]
    pub fn id(&self) -> ThreadId {
        self.id
    }

    pub fn is_open(&self) -> bool {
        self.sync.upgrade().is_some_and(|sync| !sync.is_finished())
    }

    pub fn len(&self) -> usize {
        self.sync
            .upgrade()
            .and_then(|sync| sync.mailbox().map(OuterMailbox::len))
            .unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Zero-copy send for `Send + Sync` values.
    pub fn send_ref(&self, heap: &Heap, value: impl IntoSharedValue) -> bool {
        let Some(sync) = self.sync.upgrade() else {
            return false;
        };
        Self::send_ref_to_sync(&self.vm, heap, &sync, value)
    }

    /// # Safety
    /// Reachable mutable objects must be `Send`, uniquely owned, and unused after this call.
    pub unsafe fn send_moved(&self, heap: &Heap, value: Value<'_>) -> bool {
        let Some(sync) = self.sync.upgrade() else {
            return false;
        };
        unsafe { Self::send_moved_to_sync(&self.vm, heap, &sync, value) }
    }

    /// Sends `value` by ref if `Smi`/`MapKind::BY_REF`, otherwise deep-clones it.
    pub fn send(
        heap: &mut Heap,
        scope: &HandleScope<'_>,
        mailbox: &Mailbox,
        value: Handle<'_, Dynamic>,
    ) -> Result<bool, CloneError> {
        let Some(sync) = mailbox.sync.upgrade() else {
            return Ok(false);
        };
        Self::send_to_sync(heap, scope, &mailbox.vm, &sync, value)
    }

    pub fn send_ref_to_sync(
        vm: &VM,
        heap: &Heap,
        sync: &SyncState,
        value: impl IntoSharedValue,
    ) -> bool {
        let value = value.into_shared_value(heap);
        // Safety: `IntoSharedValue` requires `Send + Sync`.
        unsafe { Self::send_moved_to_sync(vm, heap, sync, value) }
    }

    /// # Safety
    /// `value` must be safe to publish across threads without cloning.
    pub unsafe fn send_moved_to_sync(
        vm: &VM,
        heap: &Heap,
        sync: &SyncState,
        value: Value<'_>,
    ) -> bool {
        if sync.is_finished() {
            return false;
        }
        let outer = sync.mailbox_or_init();
        // Pair with `SyncState::finish` so a lazily created mailbox cannot stay open on a dead thread.
        fence(Ordering::SeqCst);
        let (queued, wake_virtual) = unsafe { outer.push(sync, value) };
        if let Some(waiter) = wake_virtual
            && let Some(thread) = waiter.load(heap)
        {
            vm.push_wake_thread(heap, thread);
        }
        queued
    }

    pub fn send_to_sync(
        heap: &mut Heap,
        scope: &HandleScope<'_>,
        vm: &VM,
        sync: &SyncState,
        value: Handle<'_, Dynamic>,
    ) -> Result<bool, CloneError> {
        if sync.is_finished() {
            return Ok(false);
        }
        let raw = value.get(heap);
        if Cloner::is_by_ref(heap, raw) {
            return Ok(unsafe { Self::send_moved_to_sync(vm, heap, sync, raw) });
        }
        let cloned = Cloner::deep(heap, scope, value)?;
        Ok(unsafe { Self::send_moved_to_sync(vm, heap, sync, cloned.get(heap)) })
    }

    /// Waits until a message is available at the `save` cursor.
    pub fn wait(
        heap: &mut Heap,
        vm: &VM,
        state: &ThreadState,
        timeout: Option<Duration>,
    ) -> WaitOutcome {
        if state.mailbox_has_at_save() {
            return WaitOutcome::Ready;
        }
        state.drain_mailbox();
        if state.mailbox_has_at_save() {
            return WaitOutcome::Ready;
        }
        if timeout == Some(Duration::ZERO) {
            return WaitOutcome::TimedOut;
        }

        let current_virtual = state
            .thread_object(heap)
            .is_some_and(|thread| thread.is_virtual(heap));
        if timeout.is_none()
            && current_virtual
            && state.execute_depth() <= 1
            && state.is_frame_active()
        {
            return Self::wait_virtual(heap, vm, state);
        }

        Self::wait_platform(heap, vm, state, timeout)
    }

    fn wait_virtual(heap: &mut Heap, vm: &VM, state: &ThreadState) -> WaitOutcome {
        let sync = state.sync();
        let outer = sync.mailbox_or_init();
        loop {
            if vm.is_shutdown() || heap.safepoint_poll() {
                outer.queue.lock().unwrap().waiting_virtual = None;
                return WaitOutcome::Closed;
            }
            let Some(current) = state.thread_object(heap) else {
                outer.queue.lock().unwrap().waiting_virtual = None;
                return WaitOutcome::Closed;
            };
            if sync.is_interrupted() {
                outer.queue.lock().unwrap().waiting_virtual = None;
                return WaitOutcome::Interrupted;
            }
            let drained = {
                let mut q = outer.queue.lock().unwrap();
                q.waiting_virtual = None;
                if !q.messages.is_empty() {
                    Some(core::mem::take(&mut q.messages))
                } else if q.closed {
                    return WaitOutcome::Closed;
                } else {
                    q.waiting_virtual = Some(ThreadRoot::new(heap, current));
                    if state.park_for_retry(heap) {
                        return WaitOutcome::Parked;
                    }
                    q.waiting_virtual = None;
                    None
                }
            };
            if let Some(messages) = drained {
                state.append_outer_messages(messages);
                if state.mailbox_has_at_save() {
                    return WaitOutcome::Ready;
                }
            }
        }
    }

    fn wait_platform(
        heap: &mut Heap,
        vm: &VM,
        state: &ThreadState,
        timeout: Option<Duration>,
    ) -> WaitOutcome {
        enum BlockStep {
            Message,
            TimedOut,
            Closed,
            Interrupted,
        }

        let sync = state.sync();
        let outer = sync.mailbox_or_init();
        let deadline = timeout.map(|duration| Instant::now() + duration);
        loop {
            if vm.is_shutdown() || heap.safepoint_poll() {
                return WaitOutcome::Closed;
            }
            if sync.is_interrupted() {
                return WaitOutcome::Interrupted;
            }
            state.drain_mailbox();
            if state.mailbox_has_at_save() {
                return WaitOutcome::Ready;
            }

            let step = heap.enter_syscall(|| {
                let mut q = outer.queue.lock().unwrap();
                let outcome = loop {
                    if !q.messages.is_empty() {
                        break BlockStep::Message;
                    }
                    if q.closed || vm.is_shutdown() {
                        break BlockStep::Closed;
                    }
                    if sync.is_interrupted() {
                        break BlockStep::Interrupted;
                    }
                    q.platform_waiting = true;
                    match deadline {
                        Some(deadline) => {
                            let now = Instant::now();
                            if now >= deadline {
                                break BlockStep::TimedOut;
                            }
                            let (next, _) =
                                outer.available.wait_timeout(q, deadline - now).unwrap();
                            q = next;
                        }
                        None => {
                            q = outer.available.wait(q).unwrap();
                        }
                    }
                };
                q.platform_waiting = false;
                outcome
            });

            match step {
                BlockStep::Message => continue,
                BlockStep::TimedOut => {
                    state.drain_mailbox();
                    if state.mailbox_has_at_save() {
                        return WaitOutcome::Ready;
                    }
                    return WaitOutcome::TimedOut;
                }
                BlockStep::Closed => return WaitOutcome::Closed,
                BlockStep::Interrupted => return WaitOutcome::Interrupted,
            }
        }
    }

    /// FIFO blocking receive on the current thread.
    pub fn recv<'h>(
        heap: &'h mut Heap,
        vm: &VM,
        state: &ThreadState,
        timeout: Option<Duration>,
    ) -> Option<Value<'h>> {
        state.mailbox_reset();
        match Self::wait(heap, vm, state, timeout) {
            WaitOutcome::Ready => state.mailbox_take(heap),
            _ => None,
        }
    }

    /// Selective receive scanning from the current `save` cursor (honoring `mailbox_seek_ref`).
    pub fn recv_matching<'h>(
        heap: &'h mut Heap,
        vm: &VM,
        state: &ThreadState,
        timeout: Option<Duration>,
        mut predicate: impl FnMut(&Heap, Value<'_>) -> bool,
    ) -> Option<Value<'h>> {
        let deadline = timeout.map(|duration| Instant::now() + duration);
        loop {
            let remaining = deadline.map(|d| d.saturating_duration_since(Instant::now()));
            match Self::wait(heap, vm, state, remaining) {
                WaitOutcome::Ready => {
                    let matched = {
                        let heap_ref = &*heap;
                        let value = state
                            .mailbox_peek(heap_ref)
                            .expect("wait reported a ready message at cursor");
                        predicate(heap_ref, value)
                    };
                    if matched {
                        return state.mailbox_take(heap);
                    }
                    state.mailbox_skip();
                }
                WaitOutcome::TimedOut
                | WaitOutcome::Interrupted
                | WaitOutcome::Closed
                | WaitOutcome::Parked => {
                    state.mailbox_reset();
                    return None;
                }
            }
        }
    }
}

impl ThreadState {
    pub fn drain_mailbox(&self) -> bool {
        let Some(outer) = self.sync().mailbox() else {
            return false;
        };
        let drained = {
            let mut q = outer.queue.lock().unwrap();
            if q.messages.is_empty() {
                return false;
            }
            core::mem::take(&mut q.messages)
        };
        self.append_outer_messages(drained);
        true
    }

    fn append_outer_messages(&self, outer: VecDeque<OuterEntry>) {
        let mut slot = self.mailbox_cell().borrow_mut();
        let local = slot.get_or_insert_with(|| Box::new(LocalMailbox::new()));
        local.append_outer(outer);
    }

    pub fn mailbox_has_at_save(&self) -> bool {
        self.mailbox_cell()
            .borrow()
            .as_deref()
            .is_some_and(LocalMailbox::has_at_save)
    }

    pub fn mailbox_len(&self) -> usize {
        self.sync().mailbox().map_or(0, OuterMailbox::len)
    }

    pub fn try_recv<'h>(&self, heap: &'h Heap) -> Option<Value<'h>> {
        self.mailbox_reset();
        if let Some(value) = self.mailbox_take(heap) {
            return Some(value);
        }
        if self.drain_mailbox() {
            return self.mailbox_take(heap);
        }
        None
    }

    /// Peeks the message at the current `save` cursor (draining `outer` if needed).
    pub fn mailbox_peek<'h>(&self, heap: &'h Heap) -> Option<Value<'h>> {
        if let Some(value) = self
            .mailbox_cell()
            .borrow()
            .as_deref()
            .and_then(|local| local.peek(heap))
        {
            return Some(value);
        }
        if self.drain_mailbox() {
            return self
                .mailbox_cell()
                .borrow()
                .as_deref()
                .and_then(|local| local.peek(heap));
        }
        None
    }

    /// Removes and returns the message at `save`, resetting `save` to 0.
    pub fn mailbox_take<'h>(&self, heap: &'h Heap) -> Option<Value<'h>> {
        let value = self
            .mailbox_cell()
            .borrow_mut()
            .as_deref_mut()?
            .take_at_save(heap)?;
        if let Some(outer) = self.sync().mailbox() {
            outer.dec_len();
        }
        Some(value)
    }

    pub fn mailbox_skip(&self) {
        if let Some(local) = self.mailbox_cell().borrow_mut().as_deref_mut() {
            local.skip();
        }
    }

    pub fn mailbox_reset(&self) {
        if let Some(local) = self.mailbox_cell().borrow_mut().as_deref_mut() {
            local.reset();
        }
    }

    /// Binds `reference` to the current mailbox tail sequence for auto-marked `receive`.
    pub fn mailbox_record_mark(&self, reference: Value<'_>) {
        let seq = self.sync().mailbox().map_or(0, OuterMailbox::next_seq);
        let mut slot = self.mailbox_cell().borrow_mut();
        let local = slot.get_or_insert_with(|| Box::new(LocalMailbox::new()));
        local.record_mark(reference, seq);
    }

    /// Seeks `save` to the mark recorded for `reference`, or resets `save` to 0 if unknown.
    pub fn mailbox_seek_ref(&self, heap: &Heap, reference: Value<'_>) -> bool {
        self.drain_mailbox();
        if let Some(local) = self.mailbox_cell().borrow_mut().as_deref_mut() {
            local.seek_ref(heap, reference)
        } else {
            false
        }
    }
}

/// `Send + Sync` value safe to send across threads by reference.
pub trait IntoSharedValue {
    fn into_shared_value<'h>(self, heap: &'h Heap) -> Value<'h>;
}

impl IntoSharedValue for Smi {
    #[inline(always)]
    fn into_shared_value<'h>(self, _heap: &'h Heap) -> Value<'h> {
        self.into_value()
    }
}

impl IntoSharedValue for Name<'_> {
    #[inline(always)]
    fn into_shared_value<'h>(self, _heap: &'h Heap) -> Value<'h> {
        // Safety: `Name` only contains `Smi`, `DenseString`, `Atom`, or `Symbol`, all immutable.
        unsafe { Value::from_raw_unchecked(self.raw()) }
    }
}

impl<T: GcObject + Send + Sync> IntoSharedValue for HeapRef<'_, T> {
    #[inline(always)]
    fn into_shared_value<'h>(self, _heap: &'h Heap) -> Value<'h> {
        // Safety: caller holds a live `HeapRef` valid under `heap`.
        unsafe { Value::from_raw_unchecked(self.raw()) }
    }
}

impl<T: Rootable + Send + Sync> IntoSharedValue for Handle<'_, T> {
    #[inline(always)]
    fn into_shared_value<'h>(self, heap: &'h Heap) -> Value<'h> {
        self.erase().get(heap)
    }
}

/// Target address accepted by [`ThreadScope`] send methods.
pub trait SendTarget {
    fn resolve_sync(self, vm: &VM, heap: &Heap) -> Option<Arc<SyncState>>;
}

impl SendTarget for ThreadId {
    fn resolve_sync(self, vm: &VM, _heap: &Heap) -> Option<Arc<SyncState>> {
        vm.sync_for(self)
    }
}

impl SendTarget for &Mailbox {
    fn resolve_sync(self, _vm: &VM, _heap: &Heap) -> Option<Arc<SyncState>> {
        self.sync.upgrade()
    }
}

impl SendTarget for HeapRef<'_, ThreadObject> {
    fn resolve_sync(self, vm: &VM, _heap: &Heap) -> Option<Arc<SyncState>> {
        vm.sync_for(self.tid())
    }
}

impl SendTarget for Handle<'_, ThreadObject> {
    fn resolve_sync(self, vm: &VM, heap: &Heap) -> Option<Arc<SyncState>> {
        vm.sync_for(self.get(heap).tid())
    }
}

impl SendTarget for Handle<'_, Dynamic> {
    fn resolve_sync(self, vm: &VM, heap: &Heap) -> Option<Arc<SyncState>> {
        self.get(heap)
            .cast::<ThreadObject>(heap)
            .and_then(|thread| vm.sync_for(thread.tid()))
    }
}
