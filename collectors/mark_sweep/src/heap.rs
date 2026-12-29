use crate::{
    block::ALIGN, block::need_for, chunk::Chunk, chunk::ChunkedHeap, chunk::HEADER_SIZE,
    chunk::Reservation, large::LARGE_HEADER_SIZE, large::LARGE_OBJECT_THRESHOLD, large::LargeSpace,
};
use core::{alloc::Layout, cell::Cell};
use heap_api::{
    AllocError, BARRIER_CHUNK_MASK, CLEARED, CellRef, GcHost, HeapBackend, HeapPtr, HeapStats,
    LocalHeap, ObjectAddr, PAGE_LARGE, PAGE_LARGE_MARKED, PAGE_YOUNG, RawCell, STRONG_PTR,
    SharedHeap, TAG_MASK, Tlab, TlabKind, Visitor, WEAK_PTR, Word, WriteBarrier,
};
use heap_utils::{LocalNode, Safepoint};
use std::{
    sync::Arc, sync::Condvar, sync::Mutex, sync::Weak, sync::atomic::AtomicBool,
    sync::atomic::AtomicU64, sync::atomic::AtomicUsize, sync::atomic::Ordering, thread::JoinHandle,
};

#[derive(Debug, Clone, Copy)]
pub struct MarkSweepConfig {
    pub heap_size: usize,
}

impl Default for MarkSweepConfig {
    fn default() -> Self {
        Self {
            heap_size: 1024 * 1024 * 1024,
        }
    }
}

const FORWARD_TAG: Word = 0b10;
const MIN_YOUNG_CHUNKS: usize = 8;
const MAX_YOUNG_CHUNKS: usize = 64;
const TLAB_MAX: usize = 32 * 1024;
const MIN_GC_THRESHOLD: usize = 8 * 1024 * 1024;
const ASSIST_THREADS: usize = 4;
const PARALLEL_MARK_CHUNKS: usize = 64;
const MARK_BATCH: usize = 32;
const MARK_SPILL: usize = 512;
const MARK_BUF_FLUSH: usize = 64;
const ASSIST_SPINS: usize = 256;
const TRANSIENT_ATTEMPTS: usize = 2;

pub struct MarkSweepState {
    reservation: Reservation,
    heap: ChunkedHeap,
    large: LargeSpace,
    large_threshold: usize,
    safepoint: Safepoint,
    host: Mutex<Option<GcHost>>,
    mark_job: Mutex<Option<Arc<MarkJob>>>,
    mark_buffers: Mutex<Vec<Weak<Mutex<Vec<ObjectAddr>>>>>,
    marking: AtomicBool,
    concurrent_drained: AtomicBool,
    cycles: AtomicUsize,
    minor_cycles: AtomicUsize,
    young_limit: AtomicUsize,
    gc_threshold: AtomicUsize,
    /// Old/promoted/large bytes allocated since the last major mark.
    old_allocated: AtomicUsize,
    pool: Arc<AssistantPool>,
    assistants: Mutex<Vec<JoinHandle<()>>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PoolPhase {
    Idle,
    ConcurrentMark,
    StwMark,
    Sweeping,
}

struct PoolState {
    phase: PoolPhase,
    pause_depth: usize,
    active: usize,
    work_epoch: usize,
    shutdown: bool,
}

struct AssistantPool {
    state: Mutex<PoolState>,
    cond: Condvar,
    paused: AtomicBool,
}

struct WorkerPause<'a> {
    pool: &'a AssistantPool,
    next_phase: Option<PoolPhase>,
}

impl Drop for WorkerPause<'_> {
    fn drop(&mut self) {
        let mut s = self.pool.state.lock().unwrap();
        if let Some(phase) = self.next_phase {
            s.phase = phase;
        }
        s.pause_depth -= 1;
        if s.pause_depth == 0 {
            self.pool.paused.store(false, Ordering::Release);
            if matches!(s.phase, PoolPhase::Sweeping | PoolPhase::ConcurrentMark) {
                s.work_epoch = s.work_epoch.wrapping_add(1);
            }
            self.pool.cond.notify_all();
        }
    }
}

impl AssistantPool {
    fn new() -> Self {
        Self {
            state: Mutex::new(PoolState {
                phase: PoolPhase::Idle,
                pause_depth: 0,
                active: 0,
                work_epoch: 0,
                shutdown: false,
            }),
            cond: Condvar::new(),
            paused: AtomicBool::new(false),
        }
    }

    fn pause(&self) {
        self.paused.store(true, Ordering::Release);
        let mut s = self.state.lock().unwrap();
        s.pause_depth += 1;
        while s.active > 0 {
            s = self.cond.wait(s).unwrap();
        }
    }

    fn set_phase(&self, phase: PoolPhase) {
        self.state.lock().unwrap().phase = phase;
        self.cond.notify_all();
    }

    fn notify_concurrent_work(&self, drained: &AtomicBool) {
        let mut s = self.state.lock().unwrap();
        drained.store(false, Ordering::Release);
        s.work_epoch = s.work_epoch.wrapping_add(1);
        self.cond.notify_all();
    }
}

impl MarkSweepState {
    pub fn new(config: MarkSweepConfig) -> Result<Arc<Self>, AllocError> {
        let heap = ChunkedHeap::new(config.heap_size)?;
        let reservation = heap.reservation();
        let large_threshold =
            LARGE_OBJECT_THRESHOLD.min(heap.chunk_size.saturating_sub(HEADER_SIZE));
        let this = Arc::new(Self {
            reservation,
            heap,
            large: LargeSpace::new(config.heap_size),
            large_threshold,
            safepoint: Safepoint::new(),
            host: Mutex::new(None),
            mark_job: Mutex::new(None),
            mark_buffers: Mutex::new(Vec::new()),
            marking: AtomicBool::new(false),
            concurrent_drained: AtomicBool::new(false),
            cycles: AtomicUsize::new(0),
            minor_cycles: AtomicUsize::new(0),
            young_limit: AtomicUsize::new(MIN_YOUNG_CHUNKS),
            gc_threshold: AtomicUsize::new(MIN_GC_THRESHOLD),
            old_allocated: AtomicUsize::new(0),
            pool: Arc::new(AssistantPool::new()),
            assistants: Mutex::new(Vec::new()),
        });
        let weak = Arc::downgrade(&this);
        this.safepoint.set_work(Arc::new({
            let weak = weak.clone();
            move || {
                if let Some(state) = weak.upgrade()
                    && let Some(job) = state.mark_job.lock().unwrap().clone()
                    && !job.done.load(Ordering::Acquire)
                {
                    join_marking_stw(&job, false);
                }
            }
        }));
        let mut assistants = this.assistants.lock().unwrap();
        for index in 0..ASSIST_THREADS {
            if let Ok(handle) = std::thread::Builder::new()
                .name(format!("mark-sweep-assist-{index}"))
                .spawn({
                    let weak = weak.clone();
                    let pool = Arc::clone(&this.pool);
                    move || assistant_loop(&weak, &pool)
                })
            {
                assistants.push(handle);
            }
        }
        drop(assistants);
        Ok(this)
    }

    #[inline(always)]
    fn is_young_addr(&self, addr: usize) -> bool {
        self.reservation.contains(addr) && self.reservation.header(addr).young()
    }

    fn claim_old_word(&self, word: Word) -> Option<ObjectAddr> {
        claim_old_word(self.reservation, word)
    }

    fn record_remembered(&self, host: Word, slot_addr: usize) {
        if self.reservation.contains(slot_addr) {
            let hdr = self.reservation.header(slot_addr);
            if !hdr.young() {
                hdr.remember(slot_addr);
            }
            return;
        }
        if let Some(page) = self.large.find((host & !TAG_MASK) as usize) {
            page.remember(slot_addr);
        }
    }

    fn flush_mark_buffer(&self, items: &mut Vec<ObjectAddr>) {
        if items.is_empty() {
            return;
        }
        let job = self.mark_job.lock().unwrap().clone();
        if let Some(job) = job {
            job.worklist.lock().unwrap().append(items);
            self.pool.notify_concurrent_work(&self.concurrent_drained);
        } else {
            items.clear();
        }
    }

    fn drain_all_mark_buffers(&self, job: Option<&MarkJob>) {
        let mut buffers = self.mark_buffers.lock().unwrap();
        buffers.retain(|weak| {
            let Some(buf) = weak.upgrade() else {
                return false;
            };
            let mut items = buf.lock().unwrap();
            if !items.is_empty() {
                if let Some(job) = job {
                    job.worklist.lock().unwrap().append(&mut *items);
                } else {
                    items.clear();
                }
            }
            true
        });
    }

    fn pause_workers(&self) -> WorkerPause<'_> {
        self.pool.pause();
        while self.heap.any_sweeping() {
            std::thread::yield_now();
        }
        WorkerPause {
            pool: &self.pool,
            next_phase: None,
        }
    }

    fn finish_pending_stw(&self, host: &GcHost) {
        loop {
            while let Some(chunk) = self.heap.claim_pending() {
                let live = ChunkedHeap::sweep_claimed(&chunk, host);
                self.heap.publish_swept(chunk, live);
            }
            if self.heap.pending_chunks() == 0 && !self.heap.any_sweeping() {
                break;
            }
            std::thread::yield_now();
        }
        if let Some(live) = self.heap.take_completed_live() {
            self.update_threshold(live);
        }
    }

    fn update_threshold(&self, live: usize) {
        let total = live.saturating_add(self.large.live_bytes());
        let threshold = (total * 2)
            .max(MIN_GC_THRESHOLD)
            .min(self.heap.reserve_size());
        self.gc_threshold.store(threshold, Ordering::Relaxed);
        self.old_allocated.store(0, Ordering::Relaxed);
    }

    fn new_mark_job(&self, host: &GcHost) -> Arc<MarkJob> {
        Arc::new(MarkJob {
            reservation: self.reservation,
            host: *host,
            worklist: Mutex::new(Vec::new()),
            weak_cells: Mutex::new(Vec::new()),
            transition_arrays: Mutex::new(Vec::new()),
            roots_scanned: AtomicBool::new(false),
            active: AtomicUsize::new(0),
            done: AtomicBool::new(false),
        })
    }

    fn scan_roots_into(&self, host: &GcHost, job: &MarkJob) {
        let mut scanner = Marker {
            job,
            local: Vec::new(),
        };
        (host.visit_roots)(host.ctx, &mut scanner);
        if !scanner.local.is_empty() {
            job.worklist.lock().unwrap().append(&mut scanner.local);
        }
    }

    fn abort_concurrent_mark_stw(&self) {
        if !self.marking.swap(false, Ordering::AcqRel) {
            return;
        }
        self.concurrent_drained.store(false, Ordering::Release);
        self.drain_all_mark_buffers(None);
        self.heap.set_marking(false);
        self.large.set_marking(false);
        *self.mark_job.lock().unwrap() = None;
    }

    /// STW Start-Mark: finish any lingering sweep, empty nursery, flip
    /// `PAGE_MARKING` on old/large pages, seed roots, and launch concurrent assistants.
    fn start_concurrent_mark(&self, requester: Option<&MarkSweepLocal>) {
        if self.marking.load(Ordering::Acquire) {
            return;
        }
        // Without background assistants, defer to a regular full collection at hard limit.
        if self.assistants.lock().unwrap().is_empty() {
            return;
        }
        let host = self.host();
        let mut pause = self.pause_workers();
        let mut started = false;
        self.safepoint
            .stop_the_world(requester.map(|l| &l.node), || {
                if self.marking.load(Ordering::Acquire) {
                    return;
                }
                self.finish_pending_stw(&host);
                self.collect_minor_stw(&host, false);
                self.heap.promote_young_to_old(false);
                self.heap.clear_marks();
                self.large.clear_marks();
                self.heap.set_marking(true);
                self.large.set_marking(true);
                self.concurrent_drained.store(false, Ordering::Release);
                self.marking.store(true, Ordering::Release);

                let job = self.new_mark_job(&host);
                self.scan_roots_into(&host, &job);
                let empty = job.worklist.lock().unwrap().is_empty();
                *self.mark_job.lock().unwrap() = Some(job);
                if empty {
                    self.concurrent_drained.store(true, Ordering::Release);
                }
                started = true;
            });
        if started {
            pause.next_phase = Some(PoolPhase::ConcurrentMark);
        }
    }

    /// STW Final-Remark: drain per-thread marking buffers, evacuate young
    /// survivors, rescan roots, finish residual marking, settle weak refs,
    /// clear `PAGE_MARKING`, and start concurrent sweeping.
    fn finish_concurrent_mark(&self, requester: Option<&MarkSweepLocal>) {
        if !self.marking.load(Ordering::Acquire) {
            return;
        }
        let host = self.host();
        let mut pause = self.pause_workers();
        let mut finished = false;
        self.safepoint
            .stop_the_world(requester.map(|l| &l.node), || {
                if !self.marking.load(Ordering::Acquire) {
                    return;
                }
                finished = true;
                self.finish_concurrent_mark_in_stw(&host, false);
            });
        if finished {
            self.cycles.fetch_add(1, Ordering::Relaxed);
            pause.next_phase = Some(PoolPhase::Sweeping);
            drop(pause);
            self.sweep_if_no_assistants(&host, requester);
        }
    }

    fn finish_concurrent_mark_in_stw(&self, host: &GcHost, sweep_inline: bool) {
        // Evacuate young survivors while `marking == true` so promoted objects
        // are marked and pushed onto `mark_job`.
        self.collect_minor_stw(host, false);
        let promoted_in_place = self.heap.promote_young_to_old(true);
        let job = self
            .mark_job
            .lock()
            .unwrap()
            .clone()
            .expect("active mark job during remark");
        self.drain_all_mark_buffers(Some(&job));
        if promoted_in_place {
            // Minor evacuation was starved: scan remembered sets so objects in
            // chunks promoted in-place reachable from black old objects are marked.
            let mut scanner = Marker {
                job: &job,
                local: Vec::new(),
            };
            for chunk in &self.heap.dirty_remembered_chunks() {
                for addr in chunk.header().remembered_iter(chunk.object_size()) {
                    let cell = self.reservation.cell(addr);
                    scanner.visit(unsafe { cell.as_ref() });
                }
            }
            for cell in self.large.remembered_slots() {
                scanner.visit(unsafe { cell.as_ref() });
            }
            if !scanner.local.is_empty() {
                job.worklist.lock().unwrap().append(&mut scanner.local);
            }
            self.heap.clear_remembered_sets();
            self.large.clear_remembered();
        }
        self.scan_roots_into(host, &job);
        job.roots_scanned.store(true, Ordering::Release);

        let parallel = job.worklist.lock().unwrap().len() >= MARK_SPILL;
        if parallel {
            self.pool.set_phase(PoolPhase::StwMark);
            self.safepoint.publish_work();
        }
        join_marking_stw(&job, true);
        if parallel {
            self.pool.set_phase(PoolPhase::Idle);
        }
        job.process_weak_references();
        let arrays = std::mem::take(&mut *job.transition_arrays.lock().unwrap());
        (host.compact_transitions)(host.ctx, &arrays);

        self.marking.store(false, Ordering::Release);
        self.concurrent_drained.store(false, Ordering::Release);
        self.heap.set_marking(false);
        self.large.set_marking(false);
        *self.mark_job.lock().unwrap() = None;

        self.old_allocated.store(0, Ordering::Relaxed);
        self.large.sweep();
        self.heap.flag_all_pending();
        if sweep_inline {
            self.finish_pending_stw(host);
        } else if let Some(live) = self.heap.take_completed_live() {
            self.update_threshold(live);
        }
    }

    fn major_collect_stw(&self, host: &GcHost, sweep_inline: bool) {
        self.abort_concurrent_mark_stw();
        while self.heap.any_sweeping() {
            std::thread::yield_now();
        }
        self.heap.promote_young_to_old(false);
        self.old_allocated.store(0, Ordering::Relaxed);
        self.heap.clear_marks();
        self.large.clear_marks();
        let job = self.new_mark_job(host);
        let parallel = self.heap.active_chunks() >= PARALLEL_MARK_CHUNKS;
        *self.mark_job.lock().unwrap() = Some(Arc::clone(&job));
        self.safepoint.publish_work();
        self.scan_roots_into(host, &job);
        job.roots_scanned.store(true, Ordering::Release);
        if parallel {
            self.pool.set_phase(PoolPhase::StwMark);
            self.safepoint.publish_work();
        }
        join_marking_stw(&job, true);
        if parallel {
            self.pool.set_phase(PoolPhase::Idle);
        }
        job.process_weak_references();
        let arrays = std::mem::take(&mut *job.transition_arrays.lock().unwrap());
        (host.compact_transitions)(host.ctx, &arrays);
        *self.mark_job.lock().unwrap() = None;

        self.large.sweep();
        self.heap.flag_all_pending();
        if sweep_inline {
            self.finish_pending_stw(host);
        } else if let Some(live) = self.heap.take_completed_live() {
            self.update_threshold(live);
        }
    }

    fn collect_minor(&self, requester: Option<&MarkSweepLocal>) {
        if self.heap.young_chunks.load(Ordering::Relaxed) == 0 {
            return;
        }
        let host = self.host();
        let mut pause = self.pause_workers();
        let mut full = false;
        self.safepoint
            .stop_the_world(requester.map(|l| &l.node), || {
                full = self.collect_minor_stw(&host, true);
            });
        if full {
            pause.next_phase = Some(PoolPhase::Sweeping);
            drop(pause);
            self.sweep_if_no_assistants(&host, requester);
        }
    }

    /// Evacuate the nursery under STW; returns `true` on fallback full collection.
    fn collect_minor_stw(&self, host: &GcHost, fallback_to_full: bool) -> bool {
        let young = self.heap.young_indices();
        if young.is_empty() {
            return false;
        }
        let marking = self.marking.load(Ordering::Acquire);
        if self.heap.available_chunks() < 2 * young.len() {
            if fallback_to_full {
                if marking {
                    self.finish_concurrent_mark_in_stw(host, false);
                } else {
                    self.major_collect_stw(host, false);
                }
                self.cycles.fetch_add(1, Ordering::Relaxed);
                return true;
            }
            return false;
        }

        let mut job = MinorJob {
            state: self,
            host: *host,
            marking,
            promote: Vec::new(),
            promoted: Vec::new(),
            worklist: Vec::new(),
            weak_cells: Vec::new(),
            survivors: 0,
        };
        (host.visit_roots)(host.ctx, &mut job);
        for chunk in &self.heap.dirty_remembered_chunks() {
            for addr in chunk.header().remembered_iter(chunk.object_size()) {
                let cell = self.reservation.cell(addr);
                job.visit(unsafe { cell.as_ref() });
            }
        }
        for cell in self.large.remembered_slots() {
            job.visit(unsafe { cell.as_ref() });
        }
        while let Some(addr) = job.worklist.pop() {
            (host.visit_object)(addr, &mut job);
        }
        for cell in job.weak_cells {
            let cell = unsafe { cell.as_ref() };
            let word = cell.load_atomic(Ordering::Acquire);
            if word & TAG_MASK == WEAK_PTR && word != CLEARED {
                let addr = (word & !TAG_MASK) as usize;
                if self.is_young_addr(addr) {
                    let hdr = self.reservation.object(addr).header_word();
                    let next = if hdr & TAG_MASK == FORWARD_TAG {
                        (hdr & !TAG_MASK) as Word | WEAK_PTR
                    } else {
                        CLEARED
                    };
                    cell.store_atomic(next, Ordering::Release);
                }
            }
        }

        for (chunk, cursor) in &job.promote {
            self.heap.finish_promotion(chunk, *cursor);
        }
        if marking && !job.promoted.is_empty() {
            // Mark promoted survivors gray so concurrent marking traces any
            // white old-space targets they reference.
            if let Some(mark_job) = self.mark_job.lock().unwrap().as_ref() {
                let mut wl = mark_job.worklist.lock().unwrap();
                for addr in job.promoted {
                    if self.reservation.header(addr.addr()).mark_set(addr.addr()) {
                        wl.push(addr);
                    }
                }
                self.concurrent_drained.store(false, Ordering::Release);
            }
        }
        self.heap.remove_chunks(&young);
        self.heap.clear_remembered_sets();
        self.large.clear_remembered();
        self.old_allocated
            .fetch_add(job.survivors, Ordering::Relaxed);
        let chunk_size = self.heap.chunk_size;
        let survivor_chunks = job.survivors.saturating_mul(2).div_ceil(chunk_size);
        let want = if job.survivors.saturating_mul(4) < young.len().saturating_mul(chunk_size) {
            survivor_chunks.max(young.len().saturating_mul(2))
        } else {
            survivor_chunks
        };
        self.young_limit.store(
            want.clamp(MIN_YOUNG_CHUNKS, MAX_YOUNG_CHUNKS),
            Ordering::Relaxed,
        );
        self.minor_cycles.fetch_add(1, Ordering::Relaxed);
        false
    }

    fn collect(&self, requester: Option<&MarkSweepLocal>) {
        let host = self.host();
        let mut pause = self.pause_workers();
        self.safepoint
            .stop_the_world(requester.map(|l| &l.node), || {
                self.abort_concurrent_mark_stw();
                self.collect_minor_stw(&host, false);
                self.major_collect_stw(&host, false);
            });
        self.cycles.fetch_add(1, Ordering::Relaxed);
        pause.next_phase = Some(PoolPhase::Sweeping);
        drop(pause);
        self.sweep_if_no_assistants(&host, requester);
    }

    fn collect_terminal(
        &self,
        requester: Option<&MarkSweepLocal>,
        layout: Layout,
    ) -> Option<Option<HeapPtr<u8>>> {
        let host = self.host();
        let mut pause = self.pause_workers();
        let (mut executed, mut allocated) = (false, None);
        self.safepoint
            .stop_the_world(requester.map(|l| &l.node), || {
                executed = true;
                self.major_collect_stw(&host, true);
                allocated = self.alloc_old(layout);
            });
        if executed {
            self.cycles.fetch_add(1, Ordering::Relaxed);
            pause.next_phase = Some(PoolPhase::Idle);
            Some(allocated)
        } else {
            None
        }
    }

    fn sweep_if_no_assistants(&self, host: &GcHost, requester: Option<&MarkSweepLocal>) {
        if !self.assistants.lock().unwrap().is_empty() {
            return;
        }
        loop {
            if let Some(local) = requester {
                local.park_if_requested();
            }
            if let Some(chunk) = self.heap.claim_pending() {
                let live = ChunkedHeap::sweep_claimed(&chunk, host);
                self.publish_swept(chunk, live);
            } else if self.heap.pending_chunks() == 0 && !self.heap.any_sweeping() {
                return;
            } else {
                std::thread::yield_now();
            }
        }
    }

    fn publish_swept(&self, chunk: Arc<Chunk>, live: usize) {
        self.heap.publish_swept(chunk, live);
        if let Some(live) = self.heap.take_completed_live() {
            self.update_threshold(live);
        }
    }

    fn alloc_old(&self, layout: Layout) -> Option<HeapPtr<u8>> {
        let host = *self.host.lock().unwrap();
        let marking = self.marking.load(Ordering::Acquire);
        loop {
            let allow_claim = host.is_some() && !self.pool.paused.load(Ordering::Acquire);
            let (ptr, claimed) = self.heap.allocate_old(layout, allow_claim, marking);
            if let Some(live) = self.heap.take_completed_live() {
                self.update_threshold(live);
            }
            if let Some(ptr) = ptr {
                self.old_allocated
                    .fetch_add(layout.size(), Ordering::Relaxed);
                return Some(ptr);
            }
            let chunk = claimed?;
            let live = ChunkedHeap::sweep_claimed(&chunk, &host.expect("host required to sweep"));
            self.publish_swept(chunk, live);
        }
    }

    fn host(&self) -> GcHost {
        (*self.host.lock().unwrap()).expect("host not registered before collection")
    }
}

impl Drop for MarkSweepState {
    fn drop(&mut self) {
        {
            self.pool.state.lock().unwrap().shutdown = true;
            self.pool.cond.notify_all();
        }
        let current = std::thread::current().id();
        for handle in self.assistants.get_mut().unwrap().drain(..) {
            if handle.thread().id() != current {
                let _ = handle.join();
            }
        }
    }
}

fn assistant_loop(state: &Weak<MarkSweepState>, pool: &Arc<AssistantPool>) {
    let mut seen_epoch = 0usize;
    loop {
        let (phase, my_epoch) = {
            let mut s = pool.state.lock().unwrap();
            loop {
                if s.shutdown {
                    return;
                }
                if s.phase == PoolPhase::StwMark {
                    break (PoolPhase::StwMark, s.work_epoch);
                }
                if s.pause_depth == 0
                    && matches!(s.phase, PoolPhase::ConcurrentMark | PoolPhase::Sweeping)
                    && s.work_epoch != seen_epoch
                {
                    s.active += 1;
                    seen_epoch = s.work_epoch;
                    break (s.phase, seen_epoch);
                }
                s = pool.cond.wait(s).unwrap();
            }
        };
        let Some(state) = state.upgrade() else {
            if phase != PoolPhase::StwMark {
                pool.state.lock().unwrap().active -= 1;
                pool.cond.notify_all();
            }
            return;
        };
        match phase {
            PoolPhase::StwMark => {
                if let Some(job) = state.mark_job.lock().unwrap().clone()
                    && !job.done.load(Ordering::Acquire)
                {
                    join_marking_stw(&job, false);
                }
                let mut s = pool.state.lock().unwrap();
                while s.phase == PoolPhase::StwMark && !s.shutdown {
                    s = pool.cond.wait(s).unwrap();
                }
            }
            PoolPhase::ConcurrentMark => {
                let job = state.mark_job.lock().unwrap().clone();
                if let Some(job) = &job {
                    run_concurrent_marking(job, pool);
                }
                let mut s = pool.state.lock().unwrap();
                s.active -= 1;
                if s.active == 0
                    && s.pause_depth == 0
                    && s.phase == PoolPhase::ConcurrentMark
                    && s.work_epoch == my_epoch
                    && let Some(job) = &job
                {
                    if job.worklist.lock().unwrap().is_empty() {
                        state.concurrent_drained.store(true, Ordering::Release);
                    } else {
                        s.work_epoch = s.work_epoch.wrapping_add(1);
                    }
                }
                pool.cond.notify_all();
            }
            PoolPhase::Sweeping => {
                if let Some(host) = *state.host.lock().unwrap() {
                    while !pool.paused.load(Ordering::Acquire) {
                        let Some(chunk) = state.heap.claim_pending() else {
                            break;
                        };
                        let live = ChunkedHeap::sweep_claimed(&chunk, &host);
                        state.publish_swept(chunk, live);
                    }
                }
                pool.state.lock().unwrap().active -= 1;
                pool.cond.notify_all();
            }
            PoolPhase::Idle => {}
        }
    }
}

struct MarkJob {
    reservation: Reservation,
    host: GcHost,
    worklist: Mutex<Vec<ObjectAddr>>,
    weak_cells: Mutex<Vec<CellRef>>,
    transition_arrays: Mutex<Vec<usize>>,
    roots_scanned: AtomicBool,
    active: AtomicUsize,
    done: AtomicBool,
}

#[inline(always)]
fn claim_old_word(reservation: Reservation, word: Word) -> Option<ObjectAddr> {
    if word & TAG_MASK != STRONG_PTR {
        return None;
    }
    let addr = (word & !TAG_MASK) as usize;
    // Safety: every chunk and large page is `CHUNK_SIZE`-aligned with `flags: AtomicU64` at offset 0.
    let flags = unsafe { &*((addr & BARRIER_CHUNK_MASK) as *const AtomicU64) };
    let f = flags.load(Ordering::Relaxed);
    if f & PAGE_YOUNG != 0 {
        return None;
    }
    if f & PAGE_LARGE != 0 {
        debug_assert_eq!(addr, (addr & BARRIER_CHUNK_MASK) + LARGE_HEADER_SIZE);
        if f & PAGE_LARGE_MARKED != 0 {
            return None;
        }
        if flags.fetch_or(PAGE_LARGE_MARKED, Ordering::AcqRel) & PAGE_LARGE_MARKED != 0 {
            return None;
        }
        return Some(unsafe { ObjectAddr::from_addr(addr) });
    }
    debug_assert!(reservation.contains(addr));
    if !reservation.header(addr).mark_set(addr) {
        return None;
    }
    Some(reservation.object(addr))
}

impl MarkJob {
    fn claim_word(&self, word: Word) -> Option<ObjectAddr> {
        claim_old_word(self.reservation, word)
    }

    fn process_weak_references(&self) {
        let cells: Vec<CellRef> = self.weak_cells.lock().unwrap().drain(..).collect();
        for cell in cells {
            let cell = unsafe { cell.as_ref() };
            let word = cell.load_atomic(Ordering::Acquire);
            if word & TAG_MASK == WEAK_PTR && word != CLEARED {
                let addr = (word & !TAG_MASK) as usize;
                let flags = unsafe { &*((addr & BARRIER_CHUNK_MASK) as *const AtomicU64) };
                let marked = if flags.load(Ordering::Acquire) & PAGE_LARGE != 0 {
                    flags.load(Ordering::Acquire) & PAGE_LARGE_MARKED != 0
                } else {
                    self.reservation.contains(addr)
                        && self.reservation.header(addr).mark_is_set(addr)
                };
                if !marked {
                    cell.store_atomic(CLEARED, Ordering::Release);
                }
            }
        }
    }
}

struct Marker<'a> {
    job: &'a MarkJob,
    local: Vec<ObjectAddr>,
}

impl Marker<'_> {
    fn push_claimed(&mut self, addr: ObjectAddr) {
        self.local.push(addr);
        if self.local.len() >= MARK_SPILL {
            let split = self.local.len() / 2;
            self.job
                .worklist
                .lock()
                .unwrap()
                .append(&mut self.local.split_off(split));
        }
    }

    fn visit_word(&mut self, word: Word, cell: &RawCell) {
        let tag = word & TAG_MASK;
        if tag == STRONG_PTR {
            if let Some(addr) = self.job.claim_word(word) {
                self.push_claimed(addr);
            }
        } else if tag == WEAK_PTR && word != CLEARED {
            self.job
                .weak_cells
                .lock()
                .unwrap()
                .push(CellRef::from_ref(cell));
        }
    }
}

impl Visitor for Marker<'_> {
    fn visit(&mut self, cell: &RawCell) {
        self.visit_word(cell.load_atomic(Ordering::Acquire), cell);
    }

    fn visit_map_transitions(&mut self, cell: &RawCell) {
        let word = cell.load_atomic(Ordering::Acquire);
        if word & TAG_MASK == STRONG_PTR {
            self.job
                .transition_arrays
                .lock()
                .unwrap()
                .push((word & !TAG_MASK) as usize);
        }
        self.visit_word(word, cell);
    }

    fn visit_root(&mut self, slot: &Cell<Word>) {
        let word = slot.get();
        debug_assert!(word & TAG_MASK != WEAK_PTR, "weak pointer in root register");
        if let Some(addr) = self.job.claim_word(word) {
            self.push_claimed(addr);
        }
    }
}

fn run_concurrent_marking(job: &MarkJob, pool: &AssistantPool) {
    let mut marker = Marker {
        job,
        local: Vec::new(),
    };
    while !pool.paused.load(Ordering::Acquire) {
        if marker.local.is_empty() {
            let mut worklist = job.worklist.lock().unwrap();
            let take = MARK_BATCH.min(worklist.len());
            if take == 0 {
                break;
            }
            let split = worklist.len() - take;
            marker.local.append(&mut worklist.split_off(split));
        }
        for _ in 0..MARK_BATCH {
            let Some(addr) = marker.local.pop() else {
                break;
            };
            (job.host.visit_object)(addr, &mut marker);
        }
    }
    if !marker.local.is_empty() {
        job.worklist.lock().unwrap().append(&mut marker.local);
    }
}

fn join_marking_stw(job: &MarkJob, persistent: bool) {
    let mut marker = Marker {
        job,
        local: Vec::new(),
    };
    let mut spins = 0;
    job.active.fetch_add(1, Ordering::AcqRel);
    loop {
        if job.done.load(Ordering::Acquire) {
            break;
        }
        if marker.local.is_empty() {
            let mut worklist = job.worklist.lock().unwrap();
            let take = MARK_BATCH.min(worklist.len());
            if take > 0 {
                let split = worklist.len() - take;
                marker.local.append(&mut worklist.split_off(split));
            }
        }
        if marker.local.is_empty() {
            if job.roots_scanned.load(Ordering::Acquire)
                && job.active.load(Ordering::Acquire) == 1
                && job.worklist.lock().unwrap().is_empty()
            {
                job.done.store(true, Ordering::Release);
                break;
            }
            if !persistent && spins >= ASSIST_SPINS {
                break;
            }
            spins += 1;
            std::thread::yield_now();
            continue;
        }
        spins = 0;
        let addr = marker.local.pop().unwrap();
        (job.host.visit_object)(addr, &mut marker);
    }
    job.active.fetch_sub(1, Ordering::Release);
}

struct MinorJob<'a> {
    state: &'a MarkSweepState,
    host: GcHost,
    marking: bool,
    promote: Vec<(Arc<Chunk>, usize)>,
    promoted: Vec<ObjectAddr>,
    worklist: Vec<ObjectAddr>,
    weak_cells: Vec<CellRef>,
    survivors: usize,
}

impl MinorJob<'_> {
    fn evacuate(&mut self, addr: ObjectAddr) -> ObjectAddr {
        let header = addr.header_word();
        if header & TAG_MASK == FORWARD_TAG {
            return self.state.reservation.object((header & !TAG_MASK) as usize);
        }
        if header & TAG_MASK == STRONG_PTR {
            let map_addr = (header & !TAG_MASK) as usize;
            if self.state.reservation.contains(map_addr) {
                let map_header = self.state.reservation.object(map_addr).header_word();
                if map_header & TAG_MASK == FORWARD_TAG {
                    unsafe { addr.set_header_word((map_header & !TAG_MASK) | STRONG_PTR) };
                }
            }
        }
        let layout = (self.host.layout_of)(addr);
        let size = need_for(layout);
        let new: ObjectAddr = if let Some((chunk, cursor)) = self.promote.last_mut()
            && *cursor + size <= chunk.object_size()
        {
            let at = unsafe { chunk.object_base.offset(*cursor) };
            *cursor += size;
            at.cast()
        } else {
            let chunk = self
                .state
                .heap
                .activate_promotion_chunk(self.marking)
                .expect("promotion chunks guaranteed by pre-flight gate");
            let at = chunk.object_base;
            self.promote.push((chunk, size));
            at.cast()
        };
        unsafe {
            core::ptr::copy_nonoverlapping(
                addr.as_non_null().as_ptr().cast::<u8>(),
                new.as_non_null().as_ptr().cast::<u8>(),
                layout.size(),
            );
            addr.set_header_word(new.addr() as Word | FORWARD_TAG);
        }
        let map_word = new.header_word();
        if map_word & TAG_MASK == STRONG_PTR {
            let map_addr = (map_word & !TAG_MASK) as usize;
            if self.state.is_young_addr(map_addr) {
                let promoted_map = self.evacuate(self.state.reservation.object(map_addr));
                unsafe { new.set_header_word(promoted_map.addr() as Word | STRONG_PTR) };
            }
        }
        self.survivors += size;
        if self.marking {
            self.promoted.push(new);
        }
        self.worklist.push(new);
        new
    }

    fn visit_word(&mut self, word: Word, cell: &RawCell) {
        let tag = word & TAG_MASK;
        if tag == STRONG_PTR {
            let addr = (word & !TAG_MASK) as usize;
            if self.state.is_young_addr(addr) {
                let value =
                    self.evacuate(self.state.reservation.object(addr)).addr() as Word | STRONG_PTR;
                cell.store_atomic(value, Ordering::Release);
            }
        } else if tag == WEAK_PTR && word != CLEARED {
            let addr = (word & !TAG_MASK) as usize;
            if self.state.is_young_addr(addr) {
                self.weak_cells.push(CellRef::from_ref(cell));
            }
        }
    }
}

impl Visitor for MinorJob<'_> {
    fn visit(&mut self, cell: &RawCell) {
        self.visit_word(cell.load_atomic(Ordering::Acquire), cell);
    }

    fn visit_root(&mut self, slot: &Cell<Word>) {
        let word = slot.get();
        debug_assert!(word & TAG_MASK != WEAK_PTR, "weak pointer in root register");
        if word & TAG_MASK == STRONG_PTR {
            let addr = (word & !TAG_MASK) as usize;
            if self.state.is_young_addr(addr) {
                let value =
                    self.evacuate(self.state.reservation.object(addr)).addr() as Word | STRONG_PTR;
                slot.set(value);
            }
        }
    }
}

pub struct MarkSweepLocal {
    state: Arc<MarkSweepState>,
    node: LocalNode,
    mark_buf: Arc<Mutex<Vec<ObjectAddr>>>,
}

impl MarkSweepLocal {
    fn new(state: Arc<MarkSweepState>) -> Box<Self> {
        let mark_buf = Arc::new(Mutex::new(Vec::new()));
        state
            .mark_buffers
            .lock()
            .unwrap()
            .push(Arc::downgrade(&mark_buf));
        let local = Box::new(Self {
            state,
            node: LocalNode::detached(),
            mark_buf,
        });
        local.state.safepoint.attach(&local.node);
        local
    }

    fn try_young_tlab(&self, min_size: usize) -> Option<Tlab> {
        let (ptr, len) = self
            .state
            .heap
            .allocate_young_tlab(min_size, min_size.max(TLAB_MAX))?;
        Some(Tlab::with_kind(ptr, len, TlabKind::Young))
    }

    fn maybe_collect(&self) {
        if self.state.heap.young_chunks.load(Ordering::Relaxed)
            >= self.state.young_limit.load(Ordering::Relaxed)
        {
            self.state.collect_minor(Some(self));
        }
        let alloc = self.state.old_allocated.load(Ordering::Relaxed);
        let thresh = self.state.gc_threshold.load(Ordering::Relaxed);
        if self.state.marking.load(Ordering::Acquire) {
            if self.state.concurrent_drained.load(Ordering::Acquire) || alloc >= thresh {
                self.state.finish_concurrent_mark(Some(self));
            }
        } else if alloc >= thresh / 2 {
            self.state.start_concurrent_mark(Some(self));
            if !self.state.marking.load(Ordering::Acquire) && alloc >= thresh {
                self.state.collect(Some(self));
            }
        }
    }

    fn park_if_requested(&self) -> bool {
        (self.state.safepoint.requested() || self.node.cancelled())
            && self.state.safepoint.park_for_collection(&self.node)
    }
}

impl Drop for MarkSweepLocal {
    fn drop(&mut self) {
        {
            let mut buf = self.mark_buf.lock().unwrap();
            self.state.flush_mark_buffer(&mut buf);
        }
        self.state.safepoint.detach(&self.node);
    }
}

impl LocalHeap for MarkSweepLocal {
    fn allocate_slow(&self, min_size: usize) -> Result<Tlab, AllocError> {
        self.park_if_requested();
        let layout = Layout::from_size_align(min_size, ALIGN).expect("allocation layout");
        self.maybe_collect();
        if min_size > self.state.large_threshold {
            for _ in 0..=TRANSIENT_ATTEMPTS {
                let marking = self.state.marking.load(Ordering::Acquire);
                if let Ok(page) = self.state.large.allocate(min_size, marking) {
                    self.state
                        .old_allocated
                        .fetch_add(min_size, Ordering::Relaxed);
                    return Ok(Tlab::with_kind(
                        page.object_base_ptr(),
                        min_size,
                        TlabKind::Large,
                    ));
                }
                self.state.collect(Some(self));
            }
            return Err(AllocError::OutOfMemory(layout));
        }
        if let Some(tlab) = self.try_young_tlab(min_size) {
            return Ok(tlab);
        }
        for _ in 0..TRANSIENT_ATTEMPTS {
            if let Some(ptr) = self.state.alloc_old(layout) {
                return Ok(Tlab::with_kind(ptr, min_size, TlabKind::Old));
            }
            self.maybe_collect();
            self.state.collect(Some(self));
            if let Some(tlab) = self.try_young_tlab(min_size) {
                return Ok(tlab);
            }
        }
        loop {
            if let Some(ptr) = self.state.alloc_old(layout) {
                return Ok(Tlab::with_kind(ptr, min_size, TlabKind::Old));
            }
            match self.state.collect_terminal(Some(self), layout) {
                Some(Some(ptr)) => return Ok(Tlab::with_kind(ptr, min_size, TlabKind::Old)),
                Some(None) => return Err(AllocError::OutOfMemory(layout)),
                None => continue,
            }
        }
    }

    fn allocate_old(&self, min_size: usize) -> Result<Tlab, AllocError> {
        self.park_if_requested();
        let layout = Layout::from_size_align(min_size, ALIGN).expect("allocation layout");
        self.maybe_collect();
        if min_size > self.state.large_threshold {
            for _ in 0..=TRANSIENT_ATTEMPTS {
                let marking = self.state.marking.load(Ordering::Acquire);
                if let Ok(page) = self.state.large.allocate(min_size, marking) {
                    self.state
                        .old_allocated
                        .fetch_add(min_size, Ordering::Relaxed);
                    return Ok(Tlab::with_kind(
                        page.object_base_ptr(),
                        min_size,
                        TlabKind::Large,
                    ));
                }
                self.state.collect(Some(self));
            }
            return Err(AllocError::OutOfMemory(layout));
        }
        for _ in 0..TRANSIENT_ATTEMPTS {
            if let Some(ptr) = self.state.alloc_old(layout) {
                return Ok(Tlab::with_kind(ptr, min_size, TlabKind::Old));
            }
            self.maybe_collect();
            self.state.collect(Some(self));
        }
        loop {
            if let Some(ptr) = self.state.alloc_old(layout) {
                return Ok(Tlab::with_kind(ptr, min_size, TlabKind::Old));
            }
            match self.state.collect_terminal(Some(self), layout) {
                Some(Some(ptr)) => return Ok(Tlab::with_kind(ptr, min_size, TlabKind::Old)),
                Some(None) => return Err(AllocError::OutOfMemory(layout)),
                None => continue,
            }
        }
    }

    fn write_barrier_config(&self) -> WriteBarrier {
        WriteBarrier::chunked()
    }

    fn write_barrier(&self, host: Word, slot: &RawCell, value: Word) {
        let value_addr = (value & !TAG_MASK) as usize;
        if self.state.is_young_addr(value_addr) {
            self.state
                .record_remembered(host, slot as *const RawCell as usize);
            return;
        }
        if !self.state.marking.load(Ordering::Acquire) {
            return;
        }
        let tag = value & TAG_MASK;
        if tag == STRONG_PTR {
            if let Some(addr) = self.state.claim_old_word(value) {
                let mut buf = self.mark_buf.lock().unwrap();
                buf.push(addr);
                if buf.len() >= MARK_BUF_FLUSH {
                    self.state.flush_mark_buffer(&mut buf);
                }
            }
        } else if tag == WEAK_PTR
            && value != CLEARED
            && let Some(job) = self.state.mark_job.lock().unwrap().as_ref()
        {
            job.weak_cells.lock().unwrap().push(CellRef::from_ref(slot));
        }
    }

    fn is_young(&self, value: Word) -> bool {
        self.state.is_young_addr((value & !TAG_MASK) as usize)
    }

    fn collection_requested(&self) -> bool {
        self.state.safepoint.requested() || self.node.cancelled()
    }

    fn park_for_collection(&self) -> bool {
        self.park_if_requested()
    }

    fn take_cancel(&self) -> bool {
        self.node.take_cancelled()
    }

    fn block(&self) -> bool {
        self.state.safepoint.block(&self.node)
    }

    fn unblock(&self) -> bool {
        self.state.safepoint.unblock(&self.node)
    }

    fn cancel_executions(&self, protocol: &dyn Fn()) {
        self.state
            .safepoint
            .cancel_executions(&self.node, || protocol());
    }

    fn force_collect(&self) {
        self.state.collect(Some(self));
    }

    fn collect_minor(&self) {
        self.state.collect_minor(Some(self));
    }

    fn exclusive(&self, work: &mut dyn FnMut()) {
        let _pause = self.state.pause_workers();
        self.state
            .safepoint
            .stop_the_world_exclusive(Some(&self.node), || work());
    }

    fn gc_in_progress(&self) -> bool {
        self.state.safepoint.is_armed()
    }
}

pub struct MarkSweep {
    inner: Arc<MarkSweepState>,
}

impl MarkSweep {
    pub fn new(config: MarkSweepConfig) -> Result<Self, AllocError> {
        Ok(Self {
            inner: MarkSweepState::new(config)?,
        })
    }
}

impl SharedHeap for MarkSweep {
    fn new_local(&self) -> Box<dyn LocalHeap> {
        MarkSweepLocal::new(Arc::clone(&self.inner))
    }

    fn set_host(&self, host: GcHost) {
        *self.inner.host.lock().unwrap() = Some(host);
    }

    fn iterate_roots(&self, _roots: &mut dyn Visitor) {}

    fn should_collect(&self) -> bool {
        false
    }

    fn gc_in_progress(&self) -> bool {
        self.inner.safepoint.is_armed()
    }

    fn force_collect(&self) {
        self.inner.collect(None);
    }

    fn contains(&self, addr: Word) -> bool {
        let addr = addr as usize;
        self.inner.heap.in_heap(addr) || self.inner.large.find(addr).is_some()
    }

    fn is_young(&self, value: Word) -> bool {
        value & TAG_MASK == STRONG_PTR && self.inner.is_young_addr((value & !TAG_MASK) as usize)
    }

    fn stats(&self) -> HeapStats {
        let c = self.inner.heap.stats();
        let l = self.inner.large.stats();
        HeapStats {
            used: c.used + l.used,
            capacity: c.capacity + l.capacity,
            free: c.free + l.free,
        }
    }
}

impl HeapBackend for MarkSweep {
    type Config = MarkSweepConfig;

    fn new(config: Self::Config) -> Result<Self, AllocError> {
        MarkSweep::new(config)
    }

    fn into_shared(self) -> Arc<dyn SharedHeap> {
        Arc::new(self)
    }
}
