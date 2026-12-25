use crate::{
    CloneError, Cloner, Dynamic, EdgeVisitable, GcObject, GcSlot, Handle, HandleScope, Heap,
    HeapRef, Name, RawCell, RawValue, Ref, Register, RegisterOutcome, Rootable, Smi, SyncState,
    ThreadId, ThreadObject, ThreadState, Tuple, VM, Value, Visitor, WaitKind, WaitResult,
    WaitSource, WakeClaim, WakePortState, sync,
};
use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

struct OuterEntry {
    value: RawCell,
    seq: u64,
}

struct OuterQueue {
    messages: VecDeque<OuterEntry>,
    aliases: Vec<GcSlot<Ref>>,
    waiter: Option<Arc<SyncState>>,
    closed: bool,
}

// Safety: `GcSlot<Ref>` entries are visited on STW GC via `OuterMailbox::visit_edges`.
unsafe impl Send for OuterQueue {}

/// Shared MPSC outer queue lazily allocated on `SyncState`.
pub struct OuterMailbox {
    queue: Mutex<OuterQueue>,
    has_outer: AtomicBool,
    has_aliases: AtomicBool,
    total_len: AtomicUsize,
    next_seq: AtomicU64,
}

impl OuterMailbox {
    pub fn new() -> Self {
        Self {
            queue: Mutex::new(OuterQueue {
                messages: VecDeque::new(),
                aliases: Vec::new(),
                waiter: None,
                closed: false,
            }),
            has_outer: AtomicBool::new(false),
            has_aliases: AtomicBool::new(false),
            total_len: AtomicUsize::new(0),
            next_seq: AtomicU64::new(0),
        }
    }

    #[inline(always)]
    pub fn has_pending(&self) -> bool {
        self.has_outer.load(Ordering::Acquire)
    }

    pub fn len(&self) -> usize {
        self.total_len.load(Ordering::Acquire)
    }

    pub fn next_seq(&self) -> u64 {
        self.next_seq.load(Ordering::Acquire)
    }

    pub fn add_alias(&self, reference: HeapRef<'_, Ref>) {
        let mut q = self.queue.lock().unwrap();
        if q.closed {
            return;
        }
        // Safety: `OuterMailbox` lives on `SyncState` in `ThreadRegistry`,
        // which visits every alias slot on STW GC.
        q.aliases.push(unsafe { GcSlot::from_raw(reference.raw()) });
        self.has_aliases.store(true, Ordering::Release);
    }

    pub fn remove_alias(&self, heap: &Heap, reference: Value<'_>) -> bool {
        if !self.has_aliases.load(Ordering::Acquire) {
            return false;
        }
        let mut q = self.queue.lock().unwrap();
        let Some(pos) = q
            .aliases
            .iter()
            .position(|entry| entry.get_acquire(heap).erase() == reference)
        else {
            return false;
        };
        q.aliases.swap_remove(pos);
        self.has_aliases
            .store(!q.aliases.is_empty(), Ordering::Release);
        true
    }

    pub fn has_alias(&self, heap: &Heap, reference: Value<'_>) -> bool {
        self.has_aliases.load(Ordering::Acquire) && {
            let q = self.queue.lock().unwrap();
            !q.closed
                && q.aliases
                    .iter()
                    .any(|entry| entry.get_acquire(heap).erase() == reference)
        }
    }

    /// # Safety
    /// `value` must be safe to transfer across threads.
    pub unsafe fn push_no_wake(
        &self,
        sync: &SyncState,
        value: Value<'_>,
        alias: Option<(&Heap, Value<'_>)>,
    ) -> (bool, Option<(Arc<SyncState>, Arc<WakePortState>)>) {
        debug_assert!(!value.raw().is_weak_ptr(), "weak value sent to mailbox");
        if alias.is_some() && !self.has_aliases.load(Ordering::Acquire) {
            return (false, None);
        }
        let mut q = self.queue.lock().unwrap();
        // Pair with `SyncState::finish` so a fast-path `mailbox_or_init` cannot miss termination.
        std::sync::atomic::fence(Ordering::SeqCst);
        if q.closed || sync.is_finished() {
            q.closed = true;
            q.aliases.clear();
            self.has_aliases.store(false, Ordering::Release);
            return (false, None);
        }
        if let Some((heap, reference)) = alias {
            let Some(pos) = q
                .aliases
                .iter()
                .position(|entry| entry.get_acquire(heap).erase() == reference)
            else {
                return (false, None);
            };
            q.aliases.swap_remove(pos);
            self.has_aliases
                .store(!q.aliases.is_empty(), Ordering::Release);
        }
        let seq = self.next_seq.load(Ordering::Relaxed);
        self.next_seq.store(seq + 1, Ordering::Release);
        // Safety: `OuterMailbox` lives on `SyncState` in `ThreadRegistry`,
        // which visits every entry on STW GC.
        let cell = unsafe { RawCell::from_word(value.raw().to_bits()) };
        q.messages.push_back(OuterEntry { value: cell, seq });
        self.has_outer.store(true, Ordering::Release);
        self.total_len.fetch_add(1, Ordering::Release);
        let wake_target = q
            .waiter
            .take()
            .and_then(|waiter| match waiter.try_claim_wake() {
                WakeClaim::PushVirtual(port) => Some((waiter, port)),
                WakeClaim::Ignored | WakeClaim::WokenBlocked => None,
            });
        (true, wake_target)
    }

    /// # Safety
    /// `value` must be safe to transfer across threads.
    pub unsafe fn push(
        &self,
        sync: &SyncState,
        value: Value<'_>,
        alias: Option<(&Heap, Value<'_>)>,
    ) -> bool {
        // Safety: caller guarantees `value` is transfer-safe.
        let (queued, wake_target) = unsafe { self.push_no_wake(sync, value, alias) };
        if let Some((waiter, port)) = wake_target {
            port.push_sync(waiter);
        }
        queued
    }

    pub fn clear_waiter(&self) {
        self.queue.lock().unwrap().waiter = None;
    }

    pub fn close(&self) {
        let wake_target = {
            let mut q = self.queue.lock().unwrap();
            q.closed = true;
            q.messages.clear();
            q.aliases.clear();
            self.has_outer.store(false, Ordering::Release);
            self.has_aliases.store(false, Ordering::Release);
            self.total_len.store(0, Ordering::Release);
            q.waiter
                .take()
                .and_then(|waiter| match waiter.try_claim_wake() {
                    WakeClaim::PushVirtual(port) => Some((waiter, port)),
                    WakeClaim::Ignored | WakeClaim::WokenBlocked => None,
                })
        };
        if let Some((waiter, port)) = wake_target {
            port.push_sync(waiter);
        }
    }

    fn dec_len(&self) {
        self.total_len.fetch_sub(1, Ordering::Release);
    }

    pub fn visit_edges(&self, visitor: &mut dyn Visitor) {
        let q = self.queue.lock().unwrap();
        for entry in &q.messages {
            visitor.visit(&entry.value);
        }
        for alias in &q.aliases {
            visitor.visit(alias.as_raw());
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
    scratch: VecDeque<OuterEntry>,
    save: usize,
    marks: Vec<RecvMark>,
    next_mark: usize,
}

impl LocalMailbox {
    pub fn new() -> Self {
        Self {
            inner: VecDeque::new(),
            scratch: VecDeque::new(),
            save: 0,
            marks: Vec::new(),
            next_mark: 0,
        }
    }

    fn drain_scratch(&mut self) {
        self.inner.reserve(self.scratch.len());
        for entry in self.scratch.drain(..) {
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

    fn mark_start(&self, heap: &Heap, reference: Value<'_>) -> Option<usize> {
        let mark = self
            .marks
            .iter()
            .rev()
            .find(|entry| entry.reference.get(heap) == reference)?;
        Some(self.inner.partition_point(|entry| entry.seq < mark.seq))
    }

    pub fn seek_ref(&mut self, heap: &Heap, reference: Value<'_>) -> bool {
        if let Some(pos) = self.mark_start(heap, reference) {
            self.save = pos;
            true
        } else {
            self.save = 0;
            false
        }
    }

    pub fn flush_down(&mut self, heap: &Heap, target: Value<'_>, reference: Value<'_>) -> bool {
        let down = heap.known().atom_down.get(heap).erase();
        let start = self.mark_start(heap, reference).unwrap_or(0);
        let Some(offset) = self.inner.iter().skip(start).position(|entry| {
            let Some(tuple) = entry.value.get(heap).cast::<Tuple>(heap) else {
                return false;
            };
            tuple.len() == 4
                && tuple.at(heap, 0) == down
                && tuple.at(heap, 1) == reference
                && tuple.at(heap, 2) == target
        }) else {
            return false;
        };
        let pos = start + offset;
        self.inner.remove(pos);
        if pos < self.save {
            self.save -= 1;
        } else if self.save > self.inner.len() {
            self.save = 0;
        }
        true
    }
}

impl EdgeVisitable for LocalMailbox {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        debug_assert!(self.scratch.is_empty());
        for entry in &self.inner {
            visitor.visit_root(entry.value.as_cell());
        }
        for mark in &self.marks {
            visitor.visit_root(mark.reference.as_cell());
        }
    }
}

struct MailboxWait;

impl WaitSource for MailboxWait {
    fn cleanup(
        &mut self,
        _vm: &VM,
        _heap: &Heap,
        state: &ThreadState,
        sync: &Arc<SyncState>,
    ) -> bool {
        if let Some(outer) = sync.mailbox() {
            outer.clear_waiter();
        }
        state.drain_mailbox();
        state.mailbox_has_at_save()
    }

    fn try_register(
        &mut self,
        vm: &VM,
        _heap: &Heap,
        state: &ThreadState,
        sync: &Arc<SyncState>,
    ) -> RegisterOutcome {
        let outer = sync.mailbox_or_init();
        loop {
            if state.mailbox_has_at_save() {
                return RegisterOutcome::Ready;
            }
            match state.drain_outer(outer, Some((sync, vm.is_shutdown()))) {
                RegisterOutcome::Ready => continue,
                other => return other,
            }
        }
    }

    fn wait_kind(&self) -> WaitKind {
        WaitKind::Mailbox
    }
}

/// Non-owning send handle to a VM thread's mailbox.
#[derive(Clone)]
pub struct Mailbox {
    id: ThreadId,
    sync: Weak<SyncState>,
}

impl Mailbox {
    pub fn from_sync(sync: &Arc<SyncState>) -> Self {
        Self {
            id: sync.id(),
            sync: Arc::downgrade(sync),
        }
    }

    #[inline(always)]
    pub fn id(&self) -> ThreadId {
        self.id
    }

    pub fn send_ref_to_sync(heap: &Heap, sync: &SyncState, value: impl IntoSharedValue) -> bool {
        let value = value.into_shared_value(heap);
        // Safety: `IntoSharedValue` requires `Send + Sync`.
        unsafe { Self::send_moved_to_sync(sync, value) }
    }

    /// # Safety
    /// `value` must be safe to publish across threads without cloning.
    pub unsafe fn send_moved_to_sync(sync: &SyncState, value: Value<'_>) -> bool {
        if sync.is_finished() {
            return false;
        }
        unsafe { sync.mailbox_or_init().push(sync, value, None) }
    }

    pub fn send_to_sync(
        heap: &mut Heap,
        scope: &HandleScope<'_>,
        sync: &SyncState,
        value: Handle<'_, Dynamic>,
        alias: Option<Handle<'_, Ref>>,
    ) -> Result<bool, CloneError> {
        if sync.is_finished() {
            return Ok(false);
        }
        if let Some(reference) = alias
            && !sync
                .mailbox()
                .is_some_and(|outer| outer.has_alias(heap, reference.get(heap).erase()))
        {
            return Ok(false);
        }
        let raw = value.get(heap);
        let msg = if Cloner::is_by_ref(heap, raw) {
            raw
        } else {
            Cloner::deep(heap, scope, value)?.get(heap)
        };
        let target_alias = alias.map(|r| (&*heap, r.get(heap).erase()));
        Ok(unsafe { sync.mailbox_or_init().push(sync, msg, target_alias) })
    }

    pub fn wait(
        heap: &mut Heap,
        vm: &VM,
        state: &ThreadState,
        timeout: Option<Duration>,
    ) -> WaitResult {
        if !state.has_active_wait() {
            if state.mailbox_has_at_save() {
                return WaitResult::Ready;
            }
            state.drain_mailbox();
            if state.mailbox_has_at_save() {
                return WaitResult::Ready;
            }
        }
        sync::wait_on(vm, heap, state, timeout, &mut MailboxWait)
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
            WaitResult::Ready => state.mailbox_take(heap),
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
                WaitResult::Ready => {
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
                WaitResult::TimedOut
                | WaitResult::Cancelled
                | WaitResult::Closed
                | WaitResult::Shutdown
                | WaitResult::Parked => {
                    state.mailbox_reset();
                    return None;
                }
            }
        }
    }
}

impl ThreadState {
    fn drain_outer(
        &self,
        outer: &OuterMailbox,
        register: Option<(&Arc<SyncState>, bool)>,
    ) -> RegisterOutcome {
        let mut slot = self.mailbox_cell().borrow_mut();
        let outcome = {
            let mut q = outer.queue.lock().unwrap();
            if !q.messages.is_empty() {
                let local = slot.get_or_insert_with(|| Box::new(LocalMailbox::new()));
                core::mem::swap(&mut q.messages, &mut local.scratch);
                outer.has_outer.store(false, Ordering::Release);
                RegisterOutcome::Ready
            } else {
                outer.has_outer.store(false, Ordering::Release);
                match register {
                    Some((waiter, shutdown)) if !q.closed && !shutdown => {
                        q.waiter = Some(Arc::clone(waiter));
                        RegisterOutcome::Registered
                    }
                    _ => RegisterOutcome::Closed,
                }
            }
        };
        if matches!(outcome, RegisterOutcome::Ready) {
            slot.as_deref_mut()
                .expect("local mailbox initialized")
                .drain_scratch();
        }
        outcome
    }

    pub fn drain_mailbox(&self) -> bool {
        self.outer_mailbox()
            .filter(|outer| outer.has_pending())
            .is_some_and(|outer| matches!(self.drain_outer(outer, None), RegisterOutcome::Ready))
    }

    pub fn mailbox_has_at_save(&self) -> bool {
        self.mailbox_cell()
            .borrow()
            .as_deref()
            .is_some_and(LocalMailbox::has_at_save)
    }

    pub fn mailbox_len(&self) -> usize {
        self.outer_mailbox().map_or(0, OuterMailbox::len)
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

    pub fn mailbox_take<'h>(&self, heap: &'h Heap) -> Option<Value<'h>> {
        let value = self
            .mailbox_cell()
            .borrow_mut()
            .as_deref_mut()?
            .take_at_save(heap)?;
        if let Some(outer) = self.outer_mailbox() {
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

    pub fn mailbox_record_mark(&self, reference: Value<'_>) {
        let seq = self.outer_mailbox().map_or(0, OuterMailbox::next_seq);
        let mut slot = self.mailbox_cell().borrow_mut();
        let local = slot.get_or_insert_with(|| Box::new(LocalMailbox::new()));
        local.record_mark(reference, seq);
    }

    pub fn mailbox_seek_ref(&self, heap: &Heap, reference: Value<'_>) -> bool {
        self.drain_mailbox();
        if let Some(local) = self.mailbox_cell().borrow_mut().as_deref_mut() {
            local.seek_ref(heap, reference)
        } else {
            false
        }
    }

    pub fn mailbox_flush_down(&self, heap: &Heap, target: Value<'_>, reference: Value<'_>) -> bool {
        self.drain_mailbox();
        let flushed = self
            .mailbox_cell()
            .borrow_mut()
            .as_deref_mut()
            .is_some_and(|local| local.flush_down(heap, target, reference));
        if flushed && let Some(outer) = self.outer_mailbox() {
            outer.dec_len();
        }
        flushed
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
    fn resolve_sync(self, _vm: &VM, heap: &Heap) -> Option<Arc<SyncState>> {
        self.sync_arc(heap)
    }
}

impl SendTarget for Handle<'_, ThreadObject> {
    fn resolve_sync(self, _vm: &VM, heap: &Heap) -> Option<Arc<SyncState>> {
        self.get(heap).sync_arc(heap)
    }
}

impl SendTarget for Handle<'_, Dynamic> {
    fn resolve_sync(self, _vm: &VM, heap: &Heap) -> Option<Arc<SyncState>> {
        self.get(heap)
            .cast::<ThreadObject>(heap)
            .and_then(|thread| thread.sync_arc(heap))
    }
}
